//! The develop settings schema. Every field has a neutral default; serde uses `#[serde(default)]` so
//! older/newer files load (unknown fields are ignored, missing fields take defaults). The one
//! exception is `process`: missing means the fork rendering in use when versioning was restored
//! (V5); malformed explicit numbers fall back to V1. Every saved setting records its process.

use lightcraft_color::log::LogProfile;
use lightcraft_geom::{CropGeometry, Homography, Orientation, Point};
use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 1;

/// The rendering process a photo's settings are interpreted by (what Lightroom calls the process
/// version). A change that would alter how existing settings render ships as a new process, so a
/// photo keeps its look until someone updates it (`develop.updateProcess`). See
/// `docs/process-versions.md`.
///
/// Stored as a plain number: one written by a newer LightCraft loads, is kept as it is, and
/// renders with the newest process this build knows ([`ProcessVersion::process`]). Reading is
/// lenient: a whole number from 0 to 2^32 - 1 (also written as `2.0`) is that process; anything
/// else (negative, fractional, too large, text, null, a list…) reads as V1,
/// so a damaged value never costs the rest of the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ProcessVersion(pub u32);

impl<'de> Deserialize<'de> for ProcessVersion {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Whole(u64),
            Number(f64),
            Other(serde::de::IgnoredAny),
        }
        Ok(match Wire::deserialize(d)? {
            Wire::Whole(n) => u32::try_from(n).map_or_else(|_| ProcessVersion::legacy(), ProcessVersion),
            Wire::Number(x) if x.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(&x) => ProcessVersion(x as u32),
            Wire::Number(_) | Wire::Other(_) => ProcessVersion::legacy(),
        })
    }
}

impl ProcessVersion {
    /// The first process: LightCraft's rendering from before process versions existed. Frozen.
    pub const V1: ProcessVersion = Process::V1.version();
    /// The process new photos and Reset get.
    pub const LATEST: ProcessVersion = Process::LATEST.version();

    /// The historical V1 process; also the fallback for a malformed explicit process number.
    pub fn legacy() -> ProcessVersion {
        ProcessVersion::V1
    }

    /// Settings written by this fork while process versions were disabled used its current
    /// rendering. Pin that rendering on load rather than silently reverting them to V1.
    pub fn unversioned() -> ProcessVersion {
        Process::V5.version()
    }

    /// Whether this is the historical V1 process. All versions are serialized explicitly.
    pub fn is_legacy(&self) -> bool {
        *self == ProcessVersion::legacy()
    }

    /// The process this build renders with: the newest one it knows that isn't newer than this
    /// number (a number from a newer LightCraft renders with [`Process::LATEST`]; one below V1,
    /// which no LightCraft writes, with V1).
    pub fn process(self) -> Process {
        Process::ALL.into_iter().rev().find(|p| p.version() <= self).unwrap_or(Process::V1)
    }

    /// A process this build implements.
    pub fn is_known(self) -> bool {
        Process::ALL.iter().any(|p| p.version() == self)
    }

    /// Older than [`Self::LATEST`]: Update to Current Process applies.
    pub fn is_outdated(self) -> bool {
        self < ProcessVersion::LATEST
    }
}

/// A rendering process this build implements. Matches on it are exhaustive, so adding a process
/// makes the compiler point at every stage whose behaviour depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Process {
    /// The rendering of LightCraft before process versions existed (2026-10).
    V1,
    /// Highlights and Shadows keep the local contrast of the tones they move: their edge-aware base
    /// is taken of a fine median of log luminance (issue #632).
    V2,
    /// Sharpening is capture sharpening, as in Lightroom: its Radius is in the original's pixels and
    /// Detail holds back halos on strong edges, instead of a band at 0.18 % of the long edge (about
    /// 10 px on a 24 MP photo) that drew halos at every size, the fitted view included.
    V3,
    /// Dehaze estimates haze from a patch-minimum dark channel, eases in, and never pushes a pixel
    /// below a tenth of its darkest channel (issue #1237); everything else renders as in V3 (upstream's
    /// own "V3" is this process: the fork's V3 is capture sharpening, so a photo already on V3 keeps
    /// the dehaze it was made with).
    V4,
    /// The fork's rendering immediately before process versions were restored. Unversioned
    /// fork settings use this process so restoring versioning does not revert their look.
    V5,
    /// V5, with a raw's tone curve rolling off into white in stops past its last fitted knot, so
    /// highlights the sensor recorded keep their detail when Exposure lifts them (issue #1632;
    /// upstream LightCraft's V5).
    V6,
    /// V6, with colour noise reduction on the linear colour differences R−Y and B−Y, leaving Y alone, with
    /// edge-aware weights from a denoised guide and a brake for isolated colour specks (issue #815;
    /// upstream's V6).
    V7,
    /// V7, with film grain from a stack of crystal layers (after Aurélien Pierre's model): resolution
    /// independent, fading out at black and white; V1 to V7 keep their grain (upstream's V7).
    V8,
    /// V8, with the Highlights/Shadows base taken of log luminance without its fine detail (clamped
    /// between a fine and a 3× wider median), so gaps in dark lettering aren't lifted into bright blocks
    /// (issue #3460; upstream's V8). Upstream's own V3 (pixel-scale sharpening) and V4 (calibrated
    /// Contrast and Blacks) are not in this fork: its V3 capture sharpening and its Lightroom-fitted
    /// Light sliders stay.
    V9,
    /// V9, with the checked Bradford white-balance fallback (`Mat3::IDENTITY` when a source
    /// illuminant's Bradford blue cone response is `<= 0.0`, `craft-libs#587`; upstream's V10).
    /// `ProcessVersion(10)` names no process: a saved 10 renders as V9.
    V11,
    /// V11, with a negative global Texture smoothing less, calibrated against Lightroom exports of real
    /// edits (`lightcraft_pipeline::finish::texture_slider`; upstream's V13). Upstream's V13 also eases
    /// global Shadows and tints less with the Global grading wheel: this fork's Shadows and colour
    /// grading are fitted to Lightroom's exports already, so V14 keeps them as V11 renders them.
    /// `ProcessVersion(12)` and `ProcessVersion(13)` name no process here: a saved 12 or 13 renders as V11.
    V14,
    /// V14, with Heal and Remove spots pinned to the photo on the spot's edge: the correction is a
    /// membrane fill of the log ratio of photo to source, the source's fine detail is matched to its
    /// surroundings, and every spot reads its source at whole pixels
    /// (`lightcraft_pipeline::spots::HealMethod`; upstream's V14).
    V15,
    /// V15, with brush Flow as the coverage a stroke adds per brush radius it travels, as in
    /// Lightroom: a dab adds `1 − (1 − flow)^(distance from the previous dab / radius)`, so a
    /// stroke's strength no longer depends on how densely its dabs lie; V1 to V15 add `flow` per dab.
    V16,
    /// V16, with a brush stroke's edge feathered as one dab's is: a stroke's coverage is its Flow
    /// build-up times the highest falloff of the dabs that reach a point, so overlapping dabs no
    /// longer pile their soft edges up into a hard one; V1 to V16 accumulate each dab's falloff.
    V17,
    /// V17, with Apple ProRAW's tone sliders running in Lightroom's fitted tone chain
    /// (`lightcraft_pipeline::proraw`).
    V18,
    /// V18, with Whites and the parametric curve from a fitted model, and the tone curves applied
    /// hue-preserving: Whites, the parametric and point curve in linear ProPhoto RGB, then the red, green and
    /// blue curves per channel, before the colour stage (`lightcraft_pipeline::curve_stage`,
    /// `docs/curve-stage.md`). Highlights acts relative to the frame's tonal range
    /// (`lightcraft_pipeline::hs_range`, `docs/hs-range.md`); Shadows, Contrast and Blacks stay as V18 renders them.
    V19,
    /// V19 with signed shadow samples retained through RAW joint colour noise reduction.
    V20,
    /// V20, with Exposure on a display-referred source (a JPEG, PNG or TIFF) compressing towards white instead of
    /// clipping: past half of white a brightening gain follows a shoulder that keeps every lighter tone lighter and
    /// puts white on white, and what is already above white grows with the gain, so raising Exposure never darkens
    /// a pixel (`lightcraft_pipeline::finish::expose`, issue #4586); V1 to V20 multiply by the gain.
    /// `ProcessVersion(21)` and `ProcessVersion(22)` name no process: a saved 21 or 22 renders as V20.
    V23,
    /// V23, with an imported camera profile's own tone curve (a `.dcp`'s `ProfileToneCurve`) applied hue preserving
    /// on linear ProPhoto channels, as Adobe applies it, instead of on luminance
    /// (`lightcraft_pipeline::SourceInfo::camera_tone_rgb`, issue #5147); V1 to V23 keep it on luminance.
    V24,
    /// V24, with the vignette's Paint style flattening the corner onto a paint level of its own
    /// (`lightcraft_pipeline::finish::PAINT_LEVEL`) instead of rendering as Color (issue #905); V1 to V24
    /// render Paint like Color.
    V25,
    /// V25 with a positive cone-response floor for Bradford white balance at extreme tint (issue #5615).
    /// `ProcessVersion(26)` names no process and renders as V25 in this build.
    V27,
    /// V27 with the fitted camera chroma constrained along each colour ray (#3865).
    /// `ProcessVersion(28)` is reserved by pull request #5439 and renders as V27 in this build.
    V29,
}

impl Process {
    /// Every process, oldest first (`ProcessVersion(10)` names none and renders as V9; 12 and 13 name none and render
    /// as V11; 21 and 22 name none and render as V20; 26 names none and renders as V25; 28 names none and renders as
    /// V27).
    pub const ALL: [Process; 22] = [
        Process::V1,
        Process::V2,
        Process::V3,
        Process::V4,
        Process::V5,
        Process::V6,
        Process::V7,
        Process::V8,
        Process::V9,
        Process::V11,
        Process::V14,
        Process::V15,
        Process::V16,
        Process::V17,
        Process::V18,
        Process::V19,
        Process::V20,
        Process::V23,
        Process::V24,
        Process::V25,
        Process::V27,
        Process::V29,
    ];
    pub const LATEST: Process = Process::V29;

    pub const fn version(self) -> ProcessVersion {
        match self {
            Process::V1 => ProcessVersion(1),
            Process::V2 => ProcessVersion(2),
            Process::V3 => ProcessVersion(3),
            Process::V4 => ProcessVersion(4),
            Process::V5 => ProcessVersion(5),
            Process::V6 => ProcessVersion(6),
            Process::V7 => ProcessVersion(7),
            Process::V8 => ProcessVersion(8),
            Process::V9 => ProcessVersion(9),
            Process::V11 => ProcessVersion(11),
            Process::V14 => ProcessVersion(14),
            Process::V15 => ProcessVersion(15),
            Process::V16 => ProcessVersion(16),
            Process::V17 => ProcessVersion(17),
            Process::V18 => ProcessVersion(18),
            Process::V19 => ProcessVersion(19),
            Process::V20 => ProcessVersion(20),
            Process::V23 => ProcessVersion(23),
            Process::V24 => ProcessVersion(24),
            Process::V25 => ProcessVersion(25),
            Process::V27 => ProcessVersion(27),
            Process::V29 => ProcessVersion(29),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevelopSettings {
    /// Schema version of this structure (not the rendering process, see `process`).
    pub version: u32,
    /// The rendering process: latest for new settings, fixed V5 for saved settings without
    /// the field, and V1 for malformed explicit process values.
    #[serde(default = "ProcessVersion::unversioned")]
    pub process: ProcessVersion,
    /// Convert Negative: a scanned film negative rendered as a positive, first in the scene-linear
    /// stage (after the geometry stage).
    /// Not written while it is the default, so settings of ordinary photos keep their JSON and
    /// `hash64` (and every cached preview stays valid).
    #[serde(skip_serializing_if = "FilmNegative::is_default")]
    pub film_negative: FilmNegative,
    pub profile: Profile,
    pub treatment: Treatment,
    pub wb: WhiteBalance,
    pub light: Light,
    /// HDR editing: highlights above SDR white, and the SDR rendition derived from them. Not written while it is
    /// the default, so settings without HDR keep their JSON and `hash64` (and every cached preview stays valid).
    #[serde(skip_serializing_if = "Hdr::is_default")]
    pub hdr: Hdr,
    pub curve: ToneCurve,
    pub color: ColorAdj,
    pub mixer: Mixer,
    /// Point Color: up to [`MAX_POINT_COLORS`] sampled colours, each with its own adjustment.
    pub point_colors: Vec<PointColor>,
    pub bw_mix: BwMix,
    pub grading: ColorGrading,
    pub effects: Effects,
    pub vignette: Vignette,
    pub grain: Grain,
    /// Glow: light spread from the photo's bright parts (Effects panel, under Grain). Not written while it is the default,
    /// so settings without a glow keep their JSON and `hash64` (and every cached preview stays valid).
    #[serde(skip_serializing_if = "Glow::is_default")]
    pub glow: Glow,
    /// Blur (Effects panel, under Glow; card #499): a plain, lens or motion blur over the whole photo. Not written while it
    /// is the default, so settings without one keep their JSON and `hash64`.
    #[serde(skip_serializing_if = "Blur::is_default")]
    pub blur: Blur,
    /// Smooth (its own Edit group; card #793): frequency separation over the whole photo, before the masks' own. Not written
    /// while it is the default, so settings without it keep their JSON and `hash64`.
    #[serde(skip_serializing_if = "Smooth::is_default")]
    pub smooth: Smooth,
    /// Film effects: a frame and a stack of film marks over the finished picture. Not written while it is the default.
    #[serde(skip_serializing_if = "Film::is_default")]
    pub film: Film,
    /// Border (Effects panel; card #1008): a border, mat or picture frame round the photo. Not written while it is the default,
    /// so settings without one keep their JSON and `hash64`. A native frontend draws it (this core keeps it and draws the photo plain).
    #[serde(skip_serializing_if = "Border::is_default")]
    pub border: Border,
    /// Gradient Map (Effects panel; card #1134): the photo's tones, black to white, drawn in the colours of a gradient. Not
    /// written while it is the default, so settings without one keep their JSON and `hash64`. A native frontend draws it (this
    /// core keeps it and draws the photo plain).
    #[serde(skip_serializing_if = "GradientMap::is_default")]
    pub gradient_map: GradientMap,
    /// Double exposure: other photos of the library drawn over the finished picture, bottom to top, at most
    /// [`MAX_EXPOSURE_LAYERS`]. They belong to this photo (no copyable group carries them: Copy Settings, presets,
    /// sync-settings and Auto Sync leave them). Not written while there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exposure_layers: Vec<ExposureLayer>,
    pub detail: Detail,
    pub optics: Optics,
    pub geometry: Geometry,
    pub crop: Crop,
    /// Generative Expand's fill: what a model painted past the photo's edges ([`Crop::expand`]).
    /// A picture of this photo, so it is kept out of the copyable groups (Copy Settings, presets,
    /// sync) and dropped when Expand is turned off. Not written while there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expand_fill: Option<crate::segmask::ExpandFill>,
    /// A video clip's own edits (trim, poster frame); `None` for a picture and for a clip left as recorded. Not part of any
    /// copyable group (Copy Settings, presets, sync-settings leave it): it belongs to this clip. Not written while there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoEdit>,
    pub orientation: Orientation,
    pub masks: Vec<Mask>,
    pub spots: Vec<Spot>,
    /// Deblur: areas a model restored detail in, drawn just before the spots; the first [`crate::MAX_DEBLUR`] are read. Pictures
    /// of this photo, so no copyable group carries them (Copy Settings, presets, sync-settings and Auto Sync leave them).
    /// Not written while there are none.
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "crate::deblur::de_list")]
    pub deblur: Vec<crate::Deblur>,
    /// Red eye corrections; the first [`MAX_RED_EYES`] render.
    pub red_eye: Vec<RedEye>,
    pub lens_blur: LensBlur,
    /// Relight: a light placed in the scene by the photo's depth. Not written while it is the default.
    #[serde(skip_serializing_if = "Relight::is_default")]
    pub relight: Relight,
    /// Flash: the look of a xenon flash on the camera, made from the photo's depth. Not written while it is the default.
    #[serde(skip_serializing_if = "Flash::is_default")]
    pub flash: Flash,
    /// Depth Map: the photo drawn as its depth. Not written while it is the default.
    #[serde(skip_serializing_if = "DepthLook::is_default")]
    pub depth_map: DepthLook,
    /// Colorize: colours a model gave a black-and-white photo. A picture of this photo, so no copyable group carries it
    /// (Copy Settings, presets, sync-settings leave it). Not written while it is the default.
    #[serde(skip_serializing_if = "Colorize::is_default")]
    pub colorize: Colorize,
    /// Negative conversion: film turned into a positive before everything else. Not written while it is the default.
    #[serde(skip_serializing_if = "Negative::is_default")]
    pub negative: Negative,
    pub enhance: Enhance,
    /// Camera calibration: shadows tint and primary hue/saturation (applied before tone mapping).
    pub calibration: Calibration,
    /// RGB channel mixer; see [`ChannelMixer`] for where it runs and how it is stored (left out of the JSON while it
    /// is the identity).
    #[serde(skip_serializing_if = "ChannelMixer::is_identity")]
    pub channel_mixer: ChannelMixer,
    /// Section on/off toggles (the "eye" buttons on panel headers): section id → enabled.
    pub disabled_sections: Vec<String>,
}

impl Default for DevelopSettings {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            process: ProcessVersion::LATEST,
            film_negative: FilmNegative::default(),
            profile: Profile::default(),
            treatment: Treatment::Color,
            wb: WhiteBalance::default(),
            light: Light::default(),
            hdr: Hdr::default(),
            curve: ToneCurve::default(),
            color: ColorAdj::default(),
            mixer: Mixer::default(),
            point_colors: Vec::new(),
            bw_mix: BwMix::default(),
            grading: ColorGrading::default(),
            effects: Effects::default(),
            vignette: Vignette::default(),
            grain: Grain::default(),
            glow: Glow::default(),
            blur: Blur::default(),
            smooth: Smooth::default(),
            film: Film::default(),
            border: Border::default(),
            gradient_map: GradientMap::default(),
            exposure_layers: Vec::new(),
            detail: Detail::default(),
            optics: Optics::default(),
            geometry: Geometry::default(),
            crop: Crop::default(),
            expand_fill: None,
            video: None,
            orientation: Orientation::Normal,
            masks: Vec::new(),
            spots: Vec::new(),
            deblur: Vec::new(),
            red_eye: Vec::new(),
            lens_blur: LensBlur::default(),
            relight: Relight::default(),
            flash: Flash::default(),
            depth_map: DepthLook::default(),
            colorize: Colorize::default(),
            negative: Negative::default(),
            enhance: Enhance::default(),
            calibration: Calibration::default(),
            channel_mixer: ChannelMixer::default(),
            disabled_sections: Vec::new(),
        }
    }
}

/// What a video clip is edited with beyond its pictures: the part of it that is kept, the frame that stands for it, whether its sound is kept
/// and how loud, how fast it plays and at what frame rate, and the log profile it was recorded with.
/// Seconds into the clip as recorded; a missing end or start is the clip's own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoEdit {
    /// Where the kept part starts (`None`: at the beginning).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trim_start: Option<f64>,
    /// Where the kept part ends (`None`: at the end).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trim_end: Option<f64>,
    /// The poster frame (`None`: the one the library picks, a key frame about a tenth in).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<f64>,
    /// The clip plays and is exported without its sound. Not written while off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub muted: bool,
    /// How fast the clip plays and is exported, `VideoEdit::SPEEDS` (`None`: as recorded). The trim stays in the clip's own seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    /// Pictures that are not in the clip are made between the ones that are, so a slowed clip plays smoothly (a frontend's frame
    /// interpolation; where there is none the pictures are held). Not written while off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub smooth: bool,
    /// The level of the clip's sound, 0 to 1 (`None`: as recorded).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
    /// Pictures a second the clip plays and is exported at, `VideoEdit::FPS` (`None`: the clip's own): a lower rate holds each picture
    /// longer, the cadence of film.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    /// Each picture is blurred along its motion (a frontend's motion blur; none where there is none). Not written while off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub motion_blur: bool,
    /// How much the camera is steadied, 0 to 100 (`None`: not at all; a frontend's stabilisation): the camera's path through the clip is
    /// measured and smoothed, and each picture is moved onto the smoothed path, zoomed in to hide the edges that uncovers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stabilize: Option<f64>,
    /// How much noise is taken out of the pictures with the pictures around each one, 0 to 100 (`None`: none; a frontend's temporal
    /// noise reduction). Apart from the develop settings' noise reduction, which works within each picture.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denoise: Option<f64>,
    /// The log profile the clip was recorded with (`None`: none, an ordinary picture). Its pictures are then read back to the light of
    /// the scene and developed like a raw's, where exposure, white balance and highlights work on what the camera saw. Part of how
    /// the clip is decoded, as `cover` is: a new one is a new picture for every cache.
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lightcraft_color::log::lenient")]
    pub log: Option<LogProfile>,
}

impl VideoEdit {
    /// The slowest and fastest a clip may play.
    pub const SPEEDS: std::ops::RangeInclusive<f64> = 0.25..=4.0;
    /// The lowest and highest frame rate a clip may be given.
    pub const FPS: std::ops::RangeInclusive<f64> = 1.0..=120.0;
    /// The range of `stabilize` and `denoise`.
    pub const STRENGTH: std::ops::RangeInclusive<f64> = 0.0..=100.0;

    /// Nothing is edited.
    pub fn is_empty(&self) -> bool {
        self.trim_start.is_none()
            && self.trim_end.is_none()
            && self.cover.is_none()
            && !self.muted
            && self.speed.is_none()
            && !self.smooth
            && self.volume.is_none()
            && self.fps.is_none()
            && !self.motion_blur
            && self.stabilize.is_none()
            && self.denoise.is_none()
            && self.log.is_none()
    }

    /// How fast the clip plays: its speed, else 1 (a stored value out of range is held to it).
    pub fn rate(&self) -> f64 {
        self.speed.filter(|s| s.is_finite()).map_or(1.0, |s| s.clamp(*Self::SPEEDS.start(), *Self::SPEEDS.end()))
    }

    /// The level of its sound, 0 to 1: none while muted, else its volume, else 1.
    pub fn level(&self) -> f64 {
        if self.muted {
            return 0.0;
        }
        self.volume.filter(|v| v.is_finite()).map_or(1.0, |v| v.clamp(0.0, 1.0))
    }
}

/// Convert Negative: the photo is a scan of a film negative (a camera or scanner capture of colour
/// or black-and-white film), rendered as a positive by the film model of `lightcraft-film`. The
/// conversion opens the scene-linear stage, after the geometry stage, and the stages after it edit
/// the positive as usual.
///
/// What belongs to the scan (the film base, each channel's black and white point, the neutral
/// balance) is a whole-scan measurement kept in [`FilmNegative::measured`], so every render of the
/// photo converts with the same numbers. This crate only stores and applies it; the engine's
/// `develop.negative` and `develop.negativePick` measure the scan and switch the conversion on.
/// What belongs to the film is the
/// [`FilmNegative::preset`]; the sliders are the panel's. Without [`FilmNegative::advanced`] the preset
/// and the basic sliders apply; with it the rest apply too.
///
/// Its own group beside [`Negative`], which converts by densities: `contrast`, `base` and `range` mean other things
/// there, and a photo converted with one must keep its look. A photo with both on renders with [`Negative`]
/// (`lightcraft_pipeline::negative`): it is never inverted twice.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilmNegative {
    pub enabled: bool,
    /// The Advanced panel: the film base and gray point picked from the scan, tone, white balance
    /// and colour controls apply. Off, the conversion is the Simple one and those are ignored.
    pub advanced: bool,
    /// The film preset's name (`lightcraft_film::PRESETS`; any spelling, unknown names are
    /// Standard).
    pub preset: String,
    /// Stops.
    pub exposure: f64,
    /// −50..50 (the film model's units, as are the rest).
    pub brightness: f64,
    pub contrast: f64,
    pub temp: f64,
    pub tint: f64,
    pub saturation: f64,
    /// Advanced: the tone profile (`lightcraft_film::Tone` names); empty is the preset's.
    pub tone: String,
    /// Advanced: the colour model (`lightcraft_film::Look` names); empty is the preset's.
    pub look: String,
    /// Advanced: a white-balance preset (`lightcraft_film::WbPreset` names); empty is As Shot.
    pub wb: String,
    pub highlights: f64,
    pub shadows: f64,
    pub whites: f64,
    pub blacks: f64,
    /// −100..100.
    pub fade: f64,
    pub glow: f64,
    /// Stops of scene brightness between black and white (1..10).
    pub range: f64,
    /// Advanced: the film base picked from the unexposed border (linear sRGB, 0..1). Over the
    /// measured base; the measured white point still applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<[f64; 3]>,
    /// Advanced: a scan colour that should come out grey (linear sRGB, 0..1).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gray: Option<[f64; 3]>,
    /// The whole-scan measurement; `None` converts from the film base alone (the picked one in
    /// Advanced, else the preset's typical mask colour).
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "complete_measurement")]
    pub measured: Option<NegativeMeasurement>,
    /// How the measurement balances colour: on (the default), it brings each channel's median to
    /// the common one, which makes a grey scene average and over-corrects a scene dominated by one
    /// colour; off, the black and white points are neutral and the scene keeps its own colour. It
    /// is the choice the stored measurement was made with, so changing it measures again. The
    /// measurement belongs to the scan and applies in Simple too, though only Advanced offers the
    /// choice. Left out of the stored JSON while on.
    #[serde(skip_serializing_if = "is_true")]
    pub measure_neutral: bool,
    /// The share of each edge the measurement leaves out (0..0.45), as the stored measurement was
    /// made with and as every later measurement of the photo is, unless it states another. It
    /// lives here, not in the measurement, so a cleared measurement keeps it. Left out of the
    /// stored JSON at [`DEFAULT_MEASURE_BORDER`].
    #[serde(skip_serializing_if = "is_default_border")]
    pub measure_border: f64,
    /// Advanced: added to the film's colour separation (its pre-saturation), -50..50; 0 keeps the preset's.
    #[serde(skip_serializing_if = "is_zero")]
    pub separation: f64,
    /// Advanced: hue (degrees) of the highlight toning added to the preset's.
    #[serde(skip_serializing_if = "is_zero")]
    pub highlight_hue: f64,
    /// Advanced: strength of that toning (0 adds none).
    #[serde(skip_serializing_if = "is_zero")]
    pub highlight_amount: f64,
    /// Advanced: how far down the tones the highlight toning reaches.
    #[serde(skip_serializing_if = "is_default_reach")]
    pub highlight_reach: f64,
    /// Advanced: hue (degrees) of the shadow toning added to the preset's.
    #[serde(skip_serializing_if = "is_zero")]
    pub shadow_hue: f64,
    /// Advanced: strength of that toning.
    #[serde(skip_serializing_if = "is_zero")]
    pub shadow_amount: f64,
    /// Advanced: how far up the tones the shadow toning reaches.
    #[serde(skip_serializing_if = "is_default_reach")]
    pub shadow_reach: f64,
    /// Advanced: hue (degrees) of the mid-tone balance added to the preset's.
    #[serde(skip_serializing_if = "is_zero")]
    pub mid_hue: f64,
    /// Advanced: strength of the mid-tone balance.
    #[serde(skip_serializing_if = "is_zero")]
    pub mid_amount: f64,
    /// Advanced: roll-off of the highlights into white.
    #[serde(skip_serializing_if = "is_zero")]
    pub highlight_rolloff: f64,
    /// Advanced: roll-off of the shadows into black.
    #[serde(skip_serializing_if = "is_zero")]
    pub shadow_rolloff: f64,
}

/// The border a photo's measurement leaves out until one is stated: 8 % of each edge.
pub const DEFAULT_MEASURE_BORDER: f64 = 0.08;

/// How far the highlight and shadow toning reach until a photo states another (0..100): the film
/// model's own default.
pub const DEFAULT_TONING_REACH: f64 = 30.0;

fn is_default_reach(v: &f64) -> bool {
    *v == DEFAULT_TONING_REACH
}

fn is_default_border(b: &f64) -> bool {
    *b == DEFAULT_MEASURE_BORDER
}

fn is_true(b: &bool) -> bool {
    *b
}

/// A measurement that states all of `base`, `black` and `white` (the balance defaults to none);
/// one that leaves a level out is no measurement, as a missing level would read as an extreme
/// point nobody measured.
fn complete_measurement<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<NegativeMeasurement>, D::Error> {
    #[derive(Deserialize)]
    struct Stated {
        base: Option<[f64; 3]>,
        black: Option<[f64; 3]>,
        white: Option<[f64; 3]>,
        balance: Option<[f64; 3]>,
    }
    let stated = Option::<Stated>::deserialize(d)?;
    Ok(stated.and_then(|m| Some(NegativeMeasurement { base: m.base?, black: m.black?, white: m.white?, balance: m.balance.unwrap_or([1.0; 3]) })))
}

/// Whether `v` reads as a stored measurement, as [`complete_measurement`] reads it: an object with all its levels. One
/// without them (`{}`, say) is no measurement.
pub(crate) fn is_complete_measurement(v: &serde_json::Value) -> bool {
    complete_measurement(v).ok().flatten().is_some()
}

impl Default for FilmNegative {
    fn default() -> Self {
        Self {
            enabled: false,
            advanced: false,
            preset: "Standard".into(),
            exposure: 0.0,
            brightness: 0.0,
            contrast: 0.0,
            temp: 0.0,
            tint: 0.0,
            saturation: 0.0,
            tone: String::new(),
            look: String::new(),
            wb: String::new(),
            highlights: 0.0,
            shadows: 0.0,
            whites: 0.0,
            blacks: 0.0,
            fade: 0.0,
            glow: 0.0,
            range: 3.0,
            base: None,
            gray: None,
            measured: None,
            measure_neutral: true,
            measure_border: DEFAULT_MEASURE_BORDER,
            separation: 0.0,
            highlight_hue: 0.0,
            highlight_amount: 0.0,
            highlight_reach: DEFAULT_TONING_REACH,
            shadow_hue: 0.0,
            shadow_amount: 0.0,
            shadow_reach: DEFAULT_TONING_REACH,
            mid_hue: 0.0,
            mid_amount: 0.0,
            highlight_rolloff: 0.0,
            shadow_rolloff: 0.0,
        }
    }
}

impl Default for NegativeMeasurement {
    /// No measurement: the levels at 0 and the balance neutral (1 = none).
    fn default() -> Self {
        Self { base: [0.0; 3], black: [0.0; 3], white: [0.0; 3], balance: [1.0; 3] }
    }
}

/// A tint hue in degrees brought into 0..360 by going round the circle (400° is 40°, −30° is 330°). A hue
/// already in 0..=360 is kept as it is, so the slider's end stays at 360. Not finite: `default`.
pub(crate) fn wrap_hue(v: f64, default: f64) -> f64 {
    if !v.is_finite() {
        default
    } else if (0.0..=360.0).contains(&v) {
        v
    } else {
        v.rem_euclid(360.0)
    }
}

impl FilmNegative {
    pub fn is_default(&self) -> bool {
        *self == FilmNegative::default()
    }

    /// `self` with every number finite and inside its control's range, and every scan colour in
    /// 0..1 (a value that is not a number becomes the default, as [`controls::ControlSpec::clamp`]
    /// does). Settings read from a file or a client are untrusted until they pass here.
    pub fn sanitized(&self) -> FilmNegative {
        let fit = |v: f64, lo: f64, hi: f64, d: f64| if v.is_finite() { v.clamp(lo, hi) } else { d };
        let unit = |c: [f64; 3]| c.map(|v| fit(v, 0.0, 1.0, 0.0));
        let mut n = self.clone();
        n.exposure = fit(n.exposure, -5.0, 5.0, 0.0);
        for v in [
            &mut n.brightness,
            &mut n.contrast,
            &mut n.temp,
            &mut n.tint,
            &mut n.saturation,
            &mut n.highlights,
            &mut n.shadows,
            &mut n.whites,
            &mut n.blacks,
        ] {
            *v = fit(*v, -50.0, 50.0, 0.0);
        }
        n.fade = fit(n.fade, -100.0, 100.0, 0.0);
        n.glow = fit(n.glow, -100.0, 100.0, 0.0);
        n.range = fit(n.range, 1.0, 10.0, 3.0);
        n.measure_border = fit(n.measure_border, 0.0, 0.45, DEFAULT_MEASURE_BORDER);
        n.separation = fit(n.separation, -50.0, 50.0, 0.0);
        n.highlight_hue = wrap_hue(n.highlight_hue, 0.0);
        n.highlight_amount = fit(n.highlight_amount, 0.0, 100.0, 0.0);
        n.highlight_reach = fit(n.highlight_reach, 0.0, 100.0, DEFAULT_TONING_REACH);
        n.shadow_hue = wrap_hue(n.shadow_hue, 0.0);
        n.shadow_amount = fit(n.shadow_amount, 0.0, 100.0, 0.0);
        n.shadow_reach = fit(n.shadow_reach, 0.0, 100.0, DEFAULT_TONING_REACH);
        n.mid_hue = wrap_hue(n.mid_hue, 0.0);
        n.mid_amount = fit(n.mid_amount, 0.0, 100.0, 0.0);
        n.highlight_rolloff = fit(n.highlight_rolloff, 0.0, 100.0, 0.0);
        n.shadow_rolloff = fit(n.shadow_rolloff, 0.0, 100.0, 0.0);
        n.base = n.base.map(unit);
        n.gray = n.gray.map(unit);
        n.measured = n.measured.map(|m| NegativeMeasurement {
            base: unit(m.base),
            black: unit(m.black),
            white: unit(m.white),
            balance: m.balance.map(|v| fit(v, 0.4, 2.5, 1.0)),
        });
        n
    }
}

/// A scan's measurement for [`FilmNegative`]: scan values in linear sRGB, 0..1, per channel.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NegativeMeasurement {
    /// The film base (unexposed film): scene black.
    pub base: [f64; 3],
    /// The brightest value that still counts as exposed, and the densest: black and white.
    pub black: [f64; 3],
    pub white: [f64; 3],
    /// Per-channel mid-tone gammas that make the scene average grey (1 = none).
    pub balance: [f64; 3],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Treatment {
    #[default]
    Color,
    Bw,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    /// Profile id from the profile registry (e.g. `lc.color`, `lc.vivid`, `lc.mono`).
    pub id: String,
    /// Creative profile amount 0..200 (%).
    pub amount: f64,
    /// Render the raw's own local tone mapping (DNG `ProfileGainTableMap`, Apple ProRAW), as the
    /// camera does. On by default: recent iPhones expose for the highlights and leave the
    /// shadows to the map, so without it a backlit ProRAW renders one to two stops darker than
    /// the iPhone shows it. Off: rendered as Lightroom Classic does, without it. Omitted when on,
    /// so settings saved before the default changed keep their JSON (and hash).
    #[serde(skip_serializing_if = "is_true")]
    pub camera_local_tone: bool,
    /// Fade −100..100, over the finished look: below 0 takes out the black the look lifts, down to deep black at −100,
    /// above 0 lifts the blacks further; the tones from the middle up stay as they are. Not written while 0, so settings
    /// from before it keep their JSON and `hash64`.
    #[serde(skip_serializing_if = "is_zero")]
    pub fade: f64,
}

impl Default for Profile {
    fn default() -> Self {
        Self { id: "lc.color".into(), amount: 100.0, camera_local_tone: true, fade: 0.0 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WbMode {
    #[default]
    AsShot,
    Auto,
    Daylight,
    Cloudy,
    Shade,
    Tungsten,
    Fluorescent,
    Flash,
    Custom,
}

impl WbMode {
    pub const ALL: [WbMode; 9] = [
        WbMode::AsShot,
        WbMode::Auto,
        WbMode::Daylight,
        WbMode::Cloudy,
        WbMode::Shade,
        WbMode::Tungsten,
        WbMode::Fluorescent,
        WbMode::Flash,
        WbMode::Custom,
    ];
    pub fn label(self) -> &'static str {
        match self {
            WbMode::AsShot => "As Shot",
            WbMode::Auto => "Auto",
            WbMode::Daylight => "Daylight",
            WbMode::Cloudy => "Cloudy",
            WbMode::Shade => "Shade",
            WbMode::Tungsten => "Tungsten",
            WbMode::Fluorescent => "Fluorescent",
            WbMode::Flash => "Flash",
            WbMode::Custom => "Custom",
        }
    }
    /// Preset temperature/tint for raw files with a Kelvin scale (K, tint): the CIE daylight series D55 / D65 /
    /// D75 (5503, 6504, 7504 K; CIE 15:2004) for Daylight / Cloudy / Shade, CIE Illuminant A (2856 K) for
    /// Tungsten, a typical cool-white fluorescent (CIE F2, 4230 K, is the lamp; 3800 K with a magenta correction
    /// is what a camera's preset neutralises) and a flash at daylight; the tints are the small magenta
    /// corrections daylight-series whites need above the Planckian locus, as Lightroom's presets of the same
    /// names show them in its panel (observed values, no Adobe data). On the relative scale (rendered files, raws
    /// without matrices) `develop.wb` scales them around 6500 K = as shot.
    pub fn preset(self) -> Option<(f64, f64)> {
        match self {
            WbMode::Daylight => Some((5500.0, 10.0)),
            WbMode::Cloudy => Some((6500.0, 10.0)),
            WbMode::Shade => Some((7500.0, 10.0)),
            WbMode::Tungsten => Some((2850.0, 0.0)),
            WbMode::Fluorescent => Some((3800.0, 21.0)),
            WbMode::Flash => Some((5500.0, 0.0)),
            _ => None,
        }
    }
}

/// Which scale a [`WhiteBalance`]'s `temp` / `tint` were written on.
///
/// Raws whose camera has colour matrices (in the file, or measured for the model) edit white balance in Kelvin;
/// before that, raws without matrices in the file were all edited relative to their as-shot look, where 6500 K / 0
/// means *as shot*. Settings written then carry no scale and keep that meaning (`Legacy`): the pipeline turns them
/// into the same colour change on the Kelvin scale (`lightcraft_pipeline::local::legacy_to_kelvin`), so no photo's
/// look changes. Settings written on the Kelvin scale say so (`Kelvin`). The scale is irrelevant on files the
/// Kelvin scale does not reach (rendered photos, raws without matrices): their values keep the relative meaning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WbScale {
    /// Written before the scale existed, or by a preset / partial JSON without one: relative (6500 K / 0 = as shot)
    /// on a raw developed from a fitted look, Kelvin on a raw whose file carries matrices. Not written.
    #[default]
    Legacy,
    /// Absolute Kelvin and tint, as Lightroom writes them for raws.
    Kelvin,
}

impl WbScale {
    fn is_legacy(&self) -> bool {
        *self == WbScale::Legacy
    }
}

/// White balance. For raw files with colour matrices `temp` is the scene illuminant in Kelvin (`scale` says the
/// values were written on that scale); for rendered files (JPEG etc.) and raws without matrices the image is
/// assumed D65-balanced and `temp`/`tint` are the same model with an "as shot" of 6500 K / 0 (the UI shows a
/// relative −100..100 scale for those, like Lightroom).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WhiteBalance {
    pub mode: WbMode,
    pub temp: f64,
    /// Correction direction: negative adds green, positive adds magenta.
    pub tint: f64,
    /// The scale `temp` / `tint` were written on; left out of the JSON when [`WbScale::Legacy`], so settings
    /// from before it existed read and write unchanged.
    #[serde(skip_serializing_if = "WbScale::is_legacy")]
    pub scale: WbScale,
}

impl Default for WhiteBalance {
    fn default() -> Self {
        // (`Legacy`, like an absent field: a default photo's settings JSON stays what it was; the engine marks the
        // scale when white balance is written on a raw that has one, `lightcraft_pipeline::local::normalize_wb`)
        Self { mode: WbMode::AsShot, temp: 6500.0, tint: 0.0, scale: WbScale::Legacy }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Light {
    pub exposure: f64,
    pub contrast: f64,
    pub highlights: f64,
    pub shadows: f64,
    pub whites: f64,
    pub blacks: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToneCurve {
    pub highlights: f64,
    pub lights: f64,
    pub darks: f64,
    pub shadows: f64,
    /// Region split points (percent), Lightroom defaults 25/50/75.
    pub split_shadows: f64,
    pub split_mid: f64,
    pub split_highlights: f64,
    /// Point curves in 0..1 (identity = empty or [(0,0),(1,1)]).
    pub master: Vec<Point>,
    pub red: Vec<Point>,
    pub green: Vec<Point>,
    pub blue: Vec<Point>,
    /// Refine Saturation 0..100: 100 keeps the saturation a curve produces, lower values pull it
    /// back towards the saturation before the curve (strong contrast curves oversaturate).
    pub refine_saturation: f64,
}

impl Default for ToneCurve {
    fn default() -> Self {
        Self {
            highlights: 0.0,
            lights: 0.0,
            darks: 0.0,
            shadows: 0.0,
            split_shadows: 25.0,
            split_mid: 50.0,
            split_highlights: 75.0,
            master: Vec::new(),
            red: Vec::new(),
            green: Vec::new(),
            blue: Vec::new(),
            refine_saturation: 100.0,
        }
    }
}

impl ToneCurve {
    pub fn point_curve_is_identity(pts: &[Point]) -> bool {
        pts.is_empty() || pts.iter().all(|p| (p.x - p.y).abs() < 1e-9)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorAdj {
    pub vibrance: f64,
    pub saturation: f64,
    /// Density −100..100: colour gets deeper (colourful pixels darker at their chroma, as a denser dye), or thinner below 0;
    /// greys are untouched. Not written while 0, so settings from before it keep their JSON and `hash64`.
    #[serde(skip_serializing_if = "is_zero")]
    pub density: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hsl {
    pub hue: f64,
    pub sat: f64,
    pub lum: f64,
}

/// The 8 colour-mixer bands in Lightroom order.
pub const MIXER_BANDS: [&str; 8] = ["red", "orange", "yellow", "green", "aqua", "blue", "purple", "magenta"];
/// Centre hue of each band in degrees (sRGB-ish HSV hue). Orange, yellow, aqua and blue are fitted
/// to where Lightroom's sliders act (`lightcraft_pipeline::colorops`, the mixer constants).
pub const MIXER_HUES: [f64; 8] = [0.0, 27.0, 49.0, 120.0, 154.0, 231.0, 270.0, 315.0];

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mixer {
    pub red: Hsl,
    pub orange: Hsl,
    pub yellow: Hsl,
    pub green: Hsl,
    pub aqua: Hsl,
    pub blue: Hsl,
    pub purple: Hsl,
    pub magenta: Hsl,
}

impl Mixer {
    pub fn bands(&self) -> [Hsl; 8] {
        [self.red, self.orange, self.yellow, self.green, self.aqua, self.blue, self.purple, self.magenta]
    }
    pub fn is_neutral(&self) -> bool {
        self.bands().iter().all(|b| *b == Hsl::default())
    }
}

/// Most Point Color samples per photo (Lightroom's limit).
pub const MAX_POINT_COLORS: usize = 8;

/// One Point Color sample: a colour picked on the image (OkLCh, at the stage where Point Color
/// applies: after the colour mixer) and the adjustment of the colours around it. The range is a
/// box in OkLCh around the sample, widened by `range` (overall) and the per-axis widths, with a
/// soft edge.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PointColor {
    /// Sampled OkLab lightness (0..1).
    pub lum: f64,
    /// Sampled OkLCh chroma (0..~0.37).
    pub chroma: f64,
    /// Sampled OkLCh hue, degrees.
    pub hue: f64,
    /// Hue shift −100..100 (±~45° at the sample).
    pub hue_shift: f64,
    /// Saturation shift −100..100 (chroma scale).
    pub sat_shift: f64,
    /// Luminance shift −100..100.
    pub lum_shift: f64,
    /// −100 compresses the colour spread within the range towards the sample (evens out e.g.
    /// skin), +100 expands it.
    pub variance: f64,
    /// Overall range 0..100 (scales all three widths).
    pub range: f64,
    pub hue_range: f64,
    pub sat_range: f64,
    pub lum_range: f64,
}

impl Default for PointColor {
    fn default() -> Self {
        Self {
            lum: 0.5,
            chroma: 0.1,
            hue: 0.0,
            hue_shift: 0.0,
            sat_shift: 0.0,
            lum_shift: 0.0,
            variance: 0.0,
            range: 50.0,
            hue_range: 50.0,
            sat_range: 50.0,
            lum_range: 50.0,
        }
    }
}

impl PointColor {
    /// True when the sample changes nothing.
    pub fn is_neutral(&self) -> bool {
        self.hue_shift == 0.0 && self.sat_shift == 0.0 && self.lum_shift == 0.0 && self.variance == 0.0
    }
}

/// B&W mix (used when treatment = Bw): per-band luminance contribution −100..100.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BwMix {
    pub red: f64,
    pub orange: f64,
    pub yellow: f64,
    pub green: f64,
    pub aqua: f64,
    pub blue: f64,
    pub purple: f64,
    pub magenta: f64,
}

impl BwMix {
    pub fn bands(&self) -> [f64; 8] {
        [self.red, self.orange, self.yellow, self.green, self.aqua, self.blue, self.purple, self.magenta]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wheel {
    /// Hue in degrees 0..360.
    pub hue: f64,
    /// Saturation 0..100.
    pub sat: f64,
    /// Luminance −100..100.
    pub lum: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorGrading {
    pub shadows: Wheel,
    pub midtones: Wheel,
    pub highlights: Wheel,
    pub global: Wheel,
    /// 0..100, default 50.
    pub blending: f64,
    /// −100..100.
    pub balance: f64,
}

impl Default for ColorGrading {
    fn default() -> Self {
        Self {
            shadows: Wheel::default(),
            midtones: Wheel::default(),
            highlights: Wheel::default(),
            global: Wheel::default(),
            blending: 50.0,
            balance: 0.0,
        }
    }
}

impl ColorGrading {
    pub fn is_neutral(&self) -> bool {
        [self.shadows, self.midtones, self.highlights, self.global].iter().all(|w| w.sat == 0.0 && w.lum == 0.0)
    }
}

/// Camera calibration (Lightroom Classic's Calibration panel): a green/magenta tint of the shadows,
/// and a hue rotation / saturation scale of each working-space primary (−100..100), i.e. a
/// white-preserving 3×3 matrix applied in scene-linear light before tone mapping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Calibration {
    pub shadows_tint: f64,
    pub red_hue: f64,
    pub red_sat: f64,
    pub green_hue: f64,
    pub green_sat: f64,
    pub blue_hue: f64,
    pub blue_sat: f64,
}

impl Calibration {
    /// (hue, saturation) of the red, green and blue primaries.
    pub fn primaries(&self) -> [(f64, f64); 3] {
        [(self.red_hue, self.red_sat), (self.green_hue, self.green_sat), (self.blue_hue, self.blue_sat)]
    }
    pub fn is_neutral(&self) -> bool {
        *self == Calibration::default()
    }
}

/// One output channel of the [`ChannelMixer`]: how much of the red, green and blue input it takes, in percent.
/// Each field ranges over −200..200 (the `channelMixer.*` controls); 100 is all of that input, 0 none of it, and a
/// negative value subtracts it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MixRow {
    /// Share of the red input, in percent (−200..200).
    pub red: f64,
    /// Share of the green input, in percent (−200..200).
    pub green: f64,
    /// Share of the blue input, in percent (−200..200).
    pub blue: f64,
}

impl Default for MixRow {
    fn default() -> Self {
        MixRow { red: 0.0, green: 0.0, blue: 0.0 }
    }
}

/// RGB channel mixer (issue #2158): each output channel as a weighted sum of the input channels, in percent
/// (−200..200). Mainly for infrared, where it swaps red and blue or pulls down a channel white balance can't reach.
///
/// This is the one place its behaviour is described:
/// - **Working space:** scene-linear Rec.2020, after white balance and Exposure.
/// - **Order:** the mixer matrix is applied before the calibration matrix, and both before the tone map.
/// - **Identity and storage:** the default is the identity (each output 100 % of its own input, 0 % of the others),
///   which leaves the photo as it is. [`DevelopSettings::channel_mixer`] is not serialized while it is the identity,
///   so settings that never used the mixer keep their JSON and `hash64`, and every cached preview stays valid.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelMixer {
    /// The red output channel.
    pub red: MixRow,
    /// The green output channel.
    pub green: MixRow,
    /// The blue output channel.
    pub blue: MixRow,
}

impl Default for ChannelMixer {
    fn default() -> Self {
        ChannelMixer {
            red: MixRow { red: 100.0, ..MixRow::default() },
            green: MixRow { green: 100.0, ..MixRow::default() },
            blue: MixRow { blue: 100.0, ..MixRow::default() },
        }
    }
}

impl ChannelMixer {
    /// Whether this is the default mixer (each output 100 % of its own input), which renders as no mixer at all and
    /// is left out of the stored settings.
    pub fn is_identity(&self) -> bool {
        *self == ChannelMixer::default()
    }
    /// The mixer as a 3×3 matrix of percentages: rows are the red, green and blue outputs; within a row, columns
    /// are the red, green and blue inputs (−200..200; divide by 100 for the linear matrix the pipeline applies).
    pub fn rows(&self) -> [[f64; 3]; 3] {
        [self.red, self.green, self.blue].map(|r| [r.red, r.green, r.blue])
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    pub texture: f64,
    pub clarity: f64,
    pub dehaze: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VignetteStyle {
    #[default]
    HighlightPriority,
    ColorPriority,
    PaintOverlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Vignette {
    pub amount: f64,
    pub midpoint: f64,
    pub roundness: f64,
    pub feather: f64,
    pub highlights: f64,
    pub style: VignetteStyle,
}

impl Default for Vignette {
    fn default() -> Self {
        Self { amount: 0.0, midpoint: 50.0, roundness: 0.0, feather: 50.0, highlights: 0.0, style: VignetteStyle::HighlightPriority }
    }
}

/// What the grain is (`lightcraft_pipeline::finish::grain_apply`): film's grain, a sensor's noise (a part of it each
/// channel's own, strongest in the shadows) or colour noise (coarse blotches of colour that leave the brightness).
/// `Realistic` asks for film grown crystal by crystal in the light of the photo, which a native (non-Rust) frontend's
/// own renderer draws; this renderer draws it as its crystal grain (`docs/grain.md`), of the same strength and width.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GrainStyle {
    #[default]
    Film,
    Digital,
    Color,
    Realistic,
}

impl GrainStyle {
    pub const ALL: [GrainStyle; 4] = [GrainStyle::Film, GrainStyle::Realistic, GrainStyle::Digital, GrainStyle::Color];

    pub fn label(self) -> &'static str {
        match self {
            GrainStyle::Film => "Film Grain",
            GrainStyle::Digital => "Digital Noise",
            GrainStyle::Color => "Color Noise",
            GrainStyle::Realistic => "Realistic Film Grain",
        }
    }

    fn is_film(&self) -> bool {
        *self == GrainStyle::Film
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Grain {
    pub amount: f64,
    pub size: f64,
    pub roughness: f64,
    /// Seed for the procedural grain (stable per photo).
    pub seed: u32,
    /// Not written while it is film's grain, so settings from before the styles keep their JSON and `hash64`.
    #[serde(skip_serializing_if = "GrainStyle::is_film")]
    pub style: GrainStyle,
}

impl Default for Grain {
    fn default() -> Self {
        Self { amount: 0.0, size: 25.0, roughness: 50.0, seed: 0, style: GrainStyle::Film }
    }
}

/// How the glow spreads (`docs/glow.md`): a soft halo round the highlights, a haze over the whole photo, film's warm halo
/// round its brightest lights, light smeared along a line, or long thin streaks from the brightest points.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GlowStyle {
    #[default]
    Bloom,
    Diffusion,
    Halation,
    Motion,
    Streak,
}

impl GlowStyle {
    pub const ALL: [GlowStyle; 5] = [GlowStyle::Bloom, GlowStyle::Diffusion, GlowStyle::Halation, GlowStyle::Motion, GlowStyle::Streak];

    pub fn label(self) -> &'static str {
        match self {
            GlowStyle::Bloom => "Bloom",
            GlowStyle::Diffusion => "Diffusion",
            GlowStyle::Halation => "Halation",
            GlowStyle::Motion => "Motion",
            GlowStyle::Streak => "Streak",
        }
    }

    /// Whether the style spreads its light along a line, which `Glow::angle` turns.
    pub fn directional(self) -> bool {
        matches!(self, GlowStyle::Motion | GlowStyle::Streak)
    }
}

/// Glow (Effects panel): light spread from the photo's bright parts, added in scene-linear light before the tone map, so it
/// rolls off into the highlights as real scattered light does (`lightcraft_pipeline::glow`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Glow {
    /// How strong the glow is, 0..100 (0: none).
    pub amount: f64,
    pub style: GlowStyle,
    /// Which tones glow, 0..100: only the brightest highlights at 0, down into the midtones and shadows at 100.
    pub range: f64,
    /// How far the glow reaches, 0..100.
    pub spread: f64,
    /// The glow's colour, −100 (cool) .. 100 (warm); Halation's runs from yellow-orange to red.
    pub warmth: f64,
    /// The direction of Motion and Streak, degrees −90..90 (0: horizontal).
    pub angle: f64,
    /// Strokes painted where the photo keeps no glow: the picture there is as without it. An erase stroke takes painting
    /// back. Left out of the JSON while empty, so settings without them keep their JSON (and hash).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<BrushStroke>,
    /// How much of the glow shows where no stroke is painted, 0..100 (100: all of it); under a stroke it is less again, by
    /// how much the stroke covers. Left out of the JSON at 100, so settings from before it keep their JSON (and hash).
    #[serde(skip_serializing_if = "is_hundred")]
    pub opacity: f64,
    /// The opacity is how much the strokes take away, not how much glow shows where none is painted: the glow is whole
    /// where nothing is painted, and under a stroke less by the opacity times how much the stroke covers. Left out of the
    /// JSON while off.
    #[serde(rename = "opacityOnStrokes", skip_serializing_if = "std::ops::Not::not")]
    pub opacity_on_strokes: bool,
}

impl Default for Glow {
    fn default() -> Self {
        Self {
            amount: 0.0,
            style: GlowStyle::Bloom,
            range: 50.0,
            spread: 50.0,
            warmth: 0.0,
            angle: 0.0,
            exclude: Vec::new(),
            opacity: 100.0,
            opacity_on_strokes: false,
        }
    }
}

impl Glow {
    /// Whether these are a fresh photo's glow settings (none, nothing changed).
    pub fn is_default(&self) -> bool {
        *self == Glow::default()
    }
}

/// How a blur spreads the picture (`lightcraft_pipeline::blur`): a plain (Gaussian) blur, a lens's disc (bokeh), or a
/// camera moving while the shutter is open: along a line, spinning round a centre, or zooming towards it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BlurStyle {
    #[default]
    Gaussian,
    Lens,
    Motion,
    Spin,
    Zoom,
}

impl BlurStyle {
    pub const ALL: [BlurStyle; 5] = [BlurStyle::Gaussian, BlurStyle::Lens, BlurStyle::Motion, BlurStyle::Spin, BlurStyle::Zoom];

    pub fn label(self) -> &'static str {
        match self {
            BlurStyle::Gaussian => "Gaussian",
            BlurStyle::Lens => "Bokeh",
            BlurStyle::Motion => "Motion",
            BlurStyle::Spin => "Spin",
            BlurStyle::Zoom => "Zoom",
        }
    }

    /// Whether `Blur::angle` turns the style (a line).
    pub fn directional(self) -> bool {
        self == BlurStyle::Motion
    }

    /// Whether the style moves round or towards `Blur::center_x` / `center_y`.
    pub fn centred(self) -> bool {
        matches!(self, BlurStyle::Spin | BlurStyle::Zoom)
    }
}

/// Blur (Effects panel; card #499): the whole photo blurred in scene-linear light after Lens Blur
/// (`lightcraft_pipeline::blur`), sized by the long edge so previews and exports match.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Blur {
    /// How strong the blur is, 0..100 (0: none).
    pub amount: f64,
    pub style: BlurStyle,
    /// Motion's direction, degrees −90..90 (0: horizontal).
    pub angle: f64,
    /// Spin's and Zoom's centre, percent of the framed photo's width and height (50, 50: the middle).
    pub center_x: f64,
    pub center_y: f64,
}

impl Default for Blur {
    fn default() -> Self {
        Self { amount: 0.0, style: BlurStyle::Gaussian, angle: 0.0, center_x: 50.0, center_y: 50.0 }
    }
}

impl Blur {
    /// Whether these are a fresh photo's blur settings (none, nothing changed).
    pub fn is_default(&self) -> bool {
        *self == Blur::default()
    }
}

/// Smooth (frequency separation) over the whole photo, as a mask's Smooth does where the mask selects
/// (`lightcraft_pipeline::smooth`, [`LocalAdjustments::smooth`]): Smooth Tone evens out the tone (light and colour) and keeps
/// the fine detail on top of it, Fine Detail softens or brings out that detail, Detail Size says where one ends and the
/// other starts, as a fraction of the long edge, so previews and exports match.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Smooth {
    /// Smooth Tone, 0..100 (0: none).
    pub tone: f64,
    /// Fine Detail, -100..100 (0: as it is).
    pub detail: f64,
    /// Detail Size, 0..100 (50: about 0.11 % of the long edge, `lightcraft_pipeline::smooth::size_of`).
    pub size: f64,
}

impl Default for Smooth {
    fn default() -> Self {
        Self { tone: 0.0, detail: 0.0, size: 50.0 }
    }
}

impl Smooth {
    /// Whether these are a fresh photo's Smooth settings (nothing changed).
    pub fn is_default(&self) -> bool {
        *self == Smooth::default()
    }
}

/// The longest style id a [`Border`] keeps.
pub const BORDER_STYLE_MAX: usize = 32;

/// A border round the photo (Effects panel; card #1008): a plain border, a mat, a picture frame, with the photo shrunk
/// inside it so the picture keeps its size. A native frontend draws it; this core keeps it (so it syncs, copies and
/// goes in presets and sidecars) and renders the photo plain, as it does a layer's [`LayerStyle`]. The style ids are
/// the frontend's: the core keeps what it is given (letters, digits, `-` and `_`, at most [`BORDER_STYLE_MAX`]), so a
/// newer frontend's styles survive a round trip through an older one. Lengths are fractions of the photo's short edge.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Border {
    /// Which border: `none` (no border), else an id the frontend draws.
    pub style: String,
    /// The border's width, 0..100 (0 to 30 % of the short edge; 30 is about 9 %).
    pub width: f64,
    /// A framed style's share of the width that is the frame's moulding, 0..100 (the rest is the mat).
    pub frame: f64,
    /// The photo's corner radius, 0..100.
    pub corners: f64,
    /// The shadow under the photo, 0..100 (0: none).
    pub shadow: f64,
    /// The mat's, or a plain border's, colour: sRGB, 0..1 each. `None`: the style's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<[f64; 3]>,
}

impl Default for Border {
    fn default() -> Self {
        Self { style: "none".into(), width: 30.0, frame: 50.0, corners: 0.0, shadow: 0.0, color: None }
    }
}

impl Border {
    /// Whether these are a fresh photo's border settings (no border, nothing changed).
    pub fn is_default(&self) -> bool {
        *self == Border::default()
    }

    /// Whether a border is on: a style other than `none`.
    pub fn is_on(&self) -> bool {
        !self.style.is_empty() && self.style != "none"
    }

    /// Brought back to what a file or another device may hold: a style id of letters, digits, `-` and `_` (else `none`),
    /// a colour of finite numbers in 0..1. The sliders are bounded by their controls.
    pub fn sane(&mut self) {
        let ok = !self.style.is_empty()
            && self.style.len() <= BORDER_STYLE_MAX
            && self.style.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !ok {
            self.style = "none".into();
        }
        self.color = self.color.map(|c| c.map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 }));
    }
}

/// The most colours a [`GradientMap`] holds (a frontend reads them all for every pixel, so the work stays bounded).
pub const MAX_GRADIENT_STOPS: usize = 8;
/// The longest blend mode id a [`GradientMap`] keeps.
pub const GRADIENT_BLEND_MAX: usize = 32;

/// One colour of a [`GradientMap`], at the tone it is drawn at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GradientStop {
    /// The tone, 0 (black) .. 1 (white): the photo's lightness as a screen shows it (sRGB encoded).
    pub at: f64,
    /// sRGB, 0..1 each.
    pub color: [f64; 3],
}

/// Gradient Map (Effects panel; card #1134): each pixel takes the colour the gradient has at its lightness, so shadows,
/// midtones and highlights each get a colour of their own. A native frontend draws it over the finished picture; this core
/// keeps it (so it syncs, copies and goes in presets and sidecars) and renders the photo plain, as it does a [`Border`].
/// The blend mode ids are the frontend's, kept as they come (as a border's style is), so a newer frontend's modes survive a
/// round trip through an older one. Between two stops the colours are mixed as sRGB values; before the first and after the
/// last they stay that stop's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GradientMap {
    /// Whether it is drawn. Off, it keeps its gradient.
    pub enabled: bool,
    /// How much of it is laid over the photo, 0..100.
    pub amount: f64,
    /// How it is laid over the photo: `normal`, else an id the frontend draws.
    pub blend: String,
    /// Two to [`MAX_GRADIENT_STOPS`] colours, in the order of their tones.
    pub stops: Vec<GradientStop>,
}

impl Default for GradientMap {
    fn default() -> Self {
        let stop = |v: f64| GradientStop { at: v, color: [v; 3] };
        Self { enabled: false, amount: 100.0, blend: "normal".into(), stops: vec![stop(0.0), stop(1.0)] }
    }
}

impl GradientMap {
    /// Whether these are a fresh photo's settings (off, nothing changed).
    pub fn is_default(&self) -> bool {
        *self == GradientMap::default()
    }

    /// Brought back to what a file or another device may hold: stops of finite numbers in 0..1, in the order of their tones
    /// (two at one tone keep theirs: a hard edge), at most [`MAX_GRADIENT_STOPS`]; fewer than two are no gradient, which
    /// takes the default one. A blend mode id of letters, digits, `-` and `_`, else `normal`. The slider is bounded by its
    /// control.
    pub fn sane(&mut self) {
        let unit = |v: f64| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        self.stops.truncate(MAX_GRADIENT_STOPS);
        for s in &mut self.stops {
            *s = GradientStop { at: unit(s.at), color: s.color.map(unit) };
        }
        self.stops.sort_by(|a, b| a.at.total_cmp(&b.at));
        if self.stops.len() < 2 {
            self.stops = GradientMap::default().stops;
        }
        let ok = !self.blend.is_empty()
            && self.blend.len() <= GRADIENT_BLEND_MAX
            && self.blend.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !ok {
            self.blend = "normal".into();
        }
    }
}

/// The most marks a photo's film effects stack holds (one pass draws them all, so the work per pixel stays bounded).
pub const MAX_FILM_LAYERS: usize = 8;

/// The film a photo sits in (`docs/film-effects.md`): the photo shrinks into the frame's window, the output keeps its size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FilmFrame {
    #[default]
    None,
    /// A 35mm strip with its sprocket holes, along the long edge.
    Strip,
    /// A black border with the ragged edge of a filed-out negative carrier.
    Filed,
    /// An instant print's frame, wider at the bottom.
    Instant,
    /// A Super 8 frame in its gate: rounded corners, one perforation beside it, the next frames' edges past its frame lines.
    Super8,
}

impl FilmFrame {
    pub const ALL: [FilmFrame; 5] = [FilmFrame::None, FilmFrame::Strip, FilmFrame::Filed, FilmFrame::Instant, FilmFrame::Super8];

    pub fn label(self) -> &'static str {
        match self {
            FilmFrame::None => "None",
            FilmFrame::Strip => "35mm Strip",
            FilmFrame::Filed => "Filed Edge",
            FilmFrame::Instant => "Instant",
            FilmFrame::Super8 => "Super 8",
        }
    }
}

/// A frame's base: a 35mm strip's dark slide base or light (amber) negative base; an instant frame's black or white.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FrameTone {
    #[default]
    Dark,
    Light,
}

/// What a film effects layer draws.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FilmKind {
    /// Light fogging the film from an edge or a corner.
    #[default]
    Leak,
    /// A band of leaked light across the frame.
    Streak,
    /// A blown-out film edge with a ragged boundary.
    Burn,
    /// Scanner dust: specks, flecks and hairs.
    Dust,
    /// Long scratches along the film.
    Scratches,
    /// The picture as a negative: inverted, on a colour negative's orange mask.
    Negative,
    /// On a clip: the picture wanders in the gate from frame to frame (`amount` how far, `size` how fast, `texture` how jittery).
    /// This and the kinds down to `Letterbox` are a clip's: drawn on a clip's pictures only, by the picture's time (the core's film
    /// pass when its render has one, `SourceInfo::clip_time`); a photo draws nothing for them (`docs/film-effects.md` → *On a clip*).
    Weave,
    /// On a clip: the exposure flickers (`amount` how much, `size` how fast, `color` how differently each colour does, `texture` how
    /// jittery).
    Flicker,
    /// On a clip: a red glow round bright light, light scattered back through the film (`amount`, `size` its reach, `color` its hue,
    /// `tone` how bright the light must be).
    Halation,
    /// On a clip: a faded print (`amount`, `color` its cast from magenta red to cyan, `tone` lifted blacks, `texture` colour lost).
    Fade,
    /// On a clip: bleach bypass, silver left in the print (`amount`, `texture` how much contrast it adds).
    Bleach,
    /// On a clip: a vignette that breathes (`amount` how dark, `size` how far in, `texture` how much it moves).
    Breathe,
    /// On a clip: Super 8 film round the picture, perforations, frame lines and edge markings (`size` how much film shows, `tone`
    /// a print's black base −100 .. a negative's orange 100, `fibres` the edge markings, `texture` wear: soft gate corners).
    Gauge8,
    /// On a clip: 16 mm film, as `Gauge8`.
    Gauge16,
    /// On a clip: 35 mm film, as `Gauge8`.
    Gauge35,
    /// On a clip: 65/70 mm film, as `Gauge8`.
    Gauge70,
    /// On a clip: black bars to a cinema aspect ratio ([`FilmKind::letterbox_ratio`] of `size`; `amount` the bars' opacity).
    Letterbox,
    /// A shader effect of a native frontend's gallery: [`FilmLayer::shader`] names it, the numeric fields are its sliders in the
    /// order [`FilmKind::fields`] lists (`amount` is the layer's opacity). A frontend that has the effect draws it, one pass a layer,
    /// in stack order, over the picture the pixel loop made; the core's own renderer draws nothing for it.
    Shader,
    /// A kind this build does not know (written by a newer app): kept in the stack so the rest of the photo's edits load, drawn as nothing.
    /// Last, as serde wants the variant an unknown name reads as.
    #[serde(other)]
    Unknown,
}

impl FilmKind {
    /// The film marks the Film panel offers (not the gallery's `Shader`, which has its own panel).
    pub const ALL: [FilmKind; 6] = [FilmKind::Leak, FilmKind::Streak, FilmKind::Burn, FilmKind::Dust, FilmKind::Scratches, FilmKind::Negative];

    /// A clip's kinds, in the order a clip's Film panel offers them (not in [`FilmKind::ALL`]: a photo has no use for them).
    pub const CLIP: [FilmKind; 11] = [
        FilmKind::Weave,
        FilmKind::Flicker,
        FilmKind::Halation,
        FilmKind::Fade,
        FilmKind::Bleach,
        FilmKind::Breathe,
        FilmKind::Gauge8,
        FilmKind::Gauge16,
        FilmKind::Gauge35,
        FilmKind::Gauge70,
        FilmKind::Letterbox,
    ];

    /// Whether this kind is drawn on a clip's pictures only ([`FilmKind::CLIP`]).
    pub fn is_clip(self) -> bool {
        FilmKind::CLIP.contains(&self)
    }

    /// The width over the height a `Letterbox` layer's `size` (0..100) leaves the picture: 1 + size / 50, so 16.5 is 1.33:1,
    /// 33 is 1.66:1, 42.5 is 1.85:1 and 69.5 is 2.39:1.
    pub fn letterbox_ratio(size: f64) -> f64 {
        let size = if size.is_finite() { size.clamp(0.0, 100.0) } else { 0.0 };
        1.0 + size / 50.0
    }

    pub fn label(self) -> &'static str {
        match self {
            FilmKind::Leak => "Light Leak",
            FilmKind::Streak => "Light Streak",
            FilmKind::Burn => "Edge Burn",
            FilmKind::Dust => "Dust",
            FilmKind::Scratches => "Scratches",
            FilmKind::Negative => "Negative",
            FilmKind::Weave => "Gate Weave",
            FilmKind::Flicker => "Flicker",
            FilmKind::Halation => "Halation",
            FilmKind::Fade => "Faded Print",
            FilmKind::Bleach => "Bleach Bypass",
            FilmKind::Breathe => "Breathing Vignette",
            FilmKind::Gauge8 => "Super 8 Film",
            FilmKind::Gauge16 => "16 mm Film",
            FilmKind::Gauge35 => "35 mm Film",
            FilmKind::Gauge70 => "65/70 mm Film",
            FilmKind::Letterbox => "Letterbox",
            FilmKind::Shader => "Effect",
            FilmKind::Unknown => "Unknown",
        }
    }

    /// Whether the core's film pass draws this kind on a photo (a `Shader` is the client's, a clip's kinds are drawn only by a clip
    /// picture's time, an `Unknown` by nobody).
    pub fn is_mark(self) -> bool {
        !matches!(self, FilmKind::Shader | FilmKind::Unknown) && !self.is_clip()
    }

    /// The fields of [`FilmLayer`] this kind uses, in panel order (the others keep their values and draw nothing).
    pub fn fields(self) -> &'static [&'static str] {
        match self {
            FilmKind::Leak => &["amount", "size", "angle", "offset", "color", "texture"],
            FilmKind::Streak => &["amount", "size", "angle", "offset", "color", "texture"],
            FilmKind::Burn => &["amount", "size", "angle", "color", "texture"],
            FilmKind::Dust => &["amount", "size", "fibres", "tone", "texture"],
            FilmKind::Scratches => &["amount", "size", "angle", "tone", "texture"],
            FilmKind::Negative => &["amount", "texture"],
            FilmKind::Weave => &["amount", "size", "texture"],
            FilmKind::Flicker => &["amount", "size", "color", "texture"],
            FilmKind::Halation => &["amount", "size", "color", "tone"],
            FilmKind::Fade => &["amount", "color", "tone", "texture"],
            FilmKind::Bleach => &["amount", "texture"],
            FilmKind::Breathe => &["amount", "size", "texture"],
            FilmKind::Gauge8 | FilmKind::Gauge16 | FilmKind::Gauge35 | FilmKind::Gauge70 => &["size", "tone", "fibres", "texture"],
            FilmKind::Letterbox => &["amount", "size"],
            FilmKind::Shader => &["amount", "size", "angle", "offset", "color", "texture", "tone"],
            FilmKind::Unknown => &[],
        }
    }
}

/// One mark of the film effects stack. The numbers are generic; each kind reads its own ([`FilmKind::fields`]). Angles
/// are degrees counter-clockwise: 0 is the right edge (a horizontal line), 90 the top, −90 the bottom.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilmLayer {
    /// Stable within the photo ([`Film::next_id`]).
    pub id: u32,
    pub kind: FilmKind,
    pub visible: bool,
    /// The layer's own random pattern; mixed with the photo's id while [`Film::vary`] is on.
    pub seed: u32,
    /// Strength (leaks, streaks, burns), how many (dust, scratches) or how far inverted (negative), 0..100.
    pub amount: f64,
    /// Reach, width, depth or size, 0..100.
    pub size: f64,
    /// Where the light comes from (leak, burn) or the line's direction (streak, scratches), −180..180.
    pub angle: f64,
    /// A streak's place across the frame, or a leak's along its edge from where its seed put it, −100..100.
    pub offset: f64,
    /// The leaked light's colour, −100 (magenta red) .. 100 (yellow).
    pub color: f64,
    /// Unevenness (leak, streak), raggedness (burn), softness (dust), breaks (scratches) or the orange mask (negative), 0..100.
    pub texture: f64,
    /// Dust and scratches: −100 dark (a print or slide) .. 100 light (a negative scan).
    pub tone: f64,
    /// Dust: how many hairs among the specks, 0..100.
    pub fibres: f64,
    /// A [`FilmKind::Shader`] layer's effect: the id of one of the frontend's gallery shaders (a frontend that does not have it draws nothing).
    /// Left out of the saved settings when empty, so a photo without gallery effects saves as it always did.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub shader: String,
}

impl Default for FilmLayer {
    fn default() -> Self {
        FilmLayer::new(0, FilmKind::Leak, 0)
    }
}

impl FilmLayer {
    /// A new layer of `kind` with that kind's starting values.
    pub fn new(id: u32, kind: FilmKind, seed: u32) -> FilmLayer {
        let base = FilmLayer {
            id,
            kind,
            visible: true,
            seed,
            amount: 50.0,
            size: 50.0,
            angle: 0.0,
            offset: 0.0,
            color: 0.0,
            texture: 50.0,
            tone: 0.0,
            fibres: 0.0,
            shader: String::new(),
        };
        match kind {
            FilmKind::Leak => FilmLayer { amount: 60.0, size: 45.0, angle: 90.0, ..base },
            FilmKind::Streak => FilmLayer { size: 25.0, ..base },
            FilmKind::Burn => FilmLayer { amount: 80.0, size: 12.0, angle: -90.0, color: 20.0, texture: 60.0, ..base },
            FilmKind::Dust => FilmLayer { amount: 40.0, size: 40.0, tone: 100.0, texture: 30.0, fibres: 25.0, ..base },
            FilmKind::Scratches => FilmLayer { amount: 30.0, size: 20.0, tone: 100.0, ..base },
            FilmKind::Negative => FilmLayer { amount: 100.0, texture: 60.0, ..base },
            FilmKind::Weave => FilmLayer { amount: 30.0, size: 40.0, texture: 30.0, ..base },
            FilmKind::Flicker => FilmLayer { amount: 25.0, size: 60.0, texture: 30.0, ..base },
            FilmKind::Halation => FilmLayer { amount: 40.0, size: 40.0, color: -40.0, ..base },
            FilmKind::Fade => FilmLayer { amount: 35.0, color: -30.0, tone: 30.0, texture: 30.0, ..base },
            FilmKind::Bleach => FilmLayer { amount: 50.0, ..base },
            FilmKind::Breathe => FilmLayer { amount: 40.0, texture: 40.0, ..base },
            FilmKind::Gauge8 | FilmKind::Gauge16 | FilmKind::Gauge35 | FilmKind::Gauge70 => {
                FilmLayer { amount: 100.0, tone: -100.0, fibres: 50.0, texture: 30.0, ..base }
            }
            FilmKind::Letterbox => FilmLayer { amount: 100.0, size: 69.5, ..base },
            FilmKind::Shader | FilmKind::Unknown => FilmLayer { amount: 100.0, ..base },
        }
    }
}

/// Film effects (`docs/film-effects.md`, `lightcraft_pipeline::film`): a frame the photo sits in and a stack of procedural
/// marks drawn over the finished picture, bottom to top.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Film {
    pub frame: FilmFrame,
    pub frame_tone: FrameTone,
    /// Filed edge and instant frame: how wide the border is, 0..100.
    pub border: f64,
    /// 35mm strip: the frame number and arrow along its edge.
    pub markings: bool,
    /// Each photo draws its own marks (the seeds are mixed with the photo's id); off, they are the same on every photo.
    pub vary: bool,
    /// At most [`MAX_FILM_LAYERS`], bottom to top.
    pub layers: Vec<FilmLayer>,
    /// What is written or drawn on an instant frame's bottom strip. Per photo: Copy Settings and presets leave it out
    /// ([`FilmCaption`]). Not written while there is none, so a photo without one saves as it always did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<FilmCaption>,
}

impl Default for Film {
    fn default() -> Self {
        Film { frame: FilmFrame::None, frame_tone: FrameTone::Dark, border: 30.0, markings: true, vary: true, layers: Vec::new(), caption: None }
    }
}

impl Film {
    /// Whether these are a fresh photo's film settings (no frame, no layers, nothing changed).
    pub fn is_default(&self) -> bool {
        *self == Film::default()
    }

    /// The id a new layer takes.
    pub fn next_id(&self) -> u32 {
        self.layers.iter().map(|l| l.id).max().map_or(1, |m| m.saturating_add(1))
    }
}

/// How long a clip keeps one grain and dust pattern: shorter than any frame, so each picture draws its own.
pub const CLIP_GRAIN_PERIOD: f64 = 1.0 / 240.0;
/// How long a clip keeps one set of scratches before they move on.
pub const CLIP_SCRATCH_PERIOD: f64 = 0.5;

/// `seed` mixed with the step of `period` seconds that `seconds` into a clip falls in (a SplitMix64 finaliser), so a clip's grain and
/// marks change from picture to picture as film's do. A native frontend mixes its seeds the same way.
pub fn clip_seed(seed: u32, seconds: f64, period: f64) -> u32 {
    let step = if seconds.is_finite() && period > 0.0 { (seconds.max(0.0) / period).floor().min(f64::from(u32::MAX)) as u64 } else { 0 };
    let mut x = (u64::from(seed) ^ (step << 32) ^ step).wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (x ^ (x >> 31)) as u32
}

impl DevelopSettings {
    /// The settings a clip's picture `seconds` into the clip is drawn with: the grain and the dust drawn anew for each picture, the
    /// scratches every [`CLIP_SCRATCH_PERIOD`], and light leaks, streaks and burns pulsing slowly, each from its own seed. A photo is
    /// drawn with its settings as they are; a native frontend varies its own renderer's the same way.
    pub fn at_clip_time(&self, seconds: f64) -> DevelopSettings {
        let mut s = self.clone();
        s.grain.seed = clip_seed(s.grain.seed, seconds, CLIP_GRAIN_PERIOD);
        for l in &mut s.film.layers {
            match l.kind {
                FilmKind::Dust => l.seed = clip_seed(l.seed, seconds, CLIP_GRAIN_PERIOD),
                FilmKind::Scratches => l.seed = clip_seed(l.seed, seconds, CLIP_SCRATCH_PERIOD),
                FilmKind::Leak | FilmKind::Streak | FilmKind::Burn => l.amount *= clip_pulse(l.seed, seconds),
                _ => {}
            }
        }
        s
    }
}

/// A light leak's strength on a clip `seconds` in, 0.55..1 of its own: a slow wave whose length (2.5..5 s) and phase come from its seed.
pub fn clip_pulse(seed: u32, seconds: f64) -> f64 {
    let t = if seconds.is_finite() { seconds } else { 0.0 };
    let period = 2.5 + f64::from(seed % 1000) / 1000.0 * 2.5;
    let phase = f64::from((seed / 1000) % 1000) / 1000.0;
    0.55 + 0.45 * (0.5 + 0.5 * (std::f64::consts::TAU * (t / period + phase)).sin())
}

/// A smooth wander in −1..1 `seconds` into a clip at `rate` turns a second (value noise between steps hashed by [`clip_seed`]), and
/// a jump each picture at `jitter` (0..1) of it: a gate's weave, a projector's flicker, a vignette's breathing (`FilmKind::CLIP`).
pub fn clip_wander(seed: u32, seconds: f64, rate: f64, jitter: f64) -> f64 {
    let t = if seconds.is_finite() && rate.is_finite() { seconds.max(0.0) * rate.max(0.0) } else { 0.0 };
    let (i, f) = (t.floor(), t - t.floor());
    let unit = |x: u32| f64::from(x) / f64::from(u32::MAX) * 2.0 - 1.0;
    let (a, b) = (unit(clip_seed(seed, i, 1.0)), unit(clip_seed(seed, i + 1.0, 1.0)));
    let smooth = a + (b - a) * (f * f * (3.0 - 2.0 * f));
    let each = unit(clip_seed(seed ^ 0x5bd1_e995, seconds, CLIP_GRAIN_PERIOD));
    let j = if jitter.is_finite() { jitter.clamp(0.0, 1.0) } else { 0.0 };
    smooth * (1.0 - j) + each * j
}

/// The longest caption an instant frame keeps, in characters (a longer one is cut).
pub const MAX_CAPTION_TEXT: usize = 120;
/// The most strokes a caption's sketch keeps.
pub const MAX_CAPTION_STROKES: usize = 200;
/// The most points one stroke keeps, and the most the whole sketch keeps.
pub const MAX_STROKE_POINTS: usize = 2_000;
pub const MAX_CAPTION_POINTS: usize = 20_000;
/// The longest font id a caption keeps (a frontend maps the id to a font it has; one it does not know draws its default).
pub const MAX_CAPTION_FONT: usize = 24;

/// One pen stroke of an instant frame's sketch: points in the bottom strip's own space, `x` and `y` 0..1 from its top left
/// (so the sketch is the same at any size), the third number the pen's pressure, 0..1.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptionStroke {
    /// The ink, sRGB 0..1; none: the caption's automatic ink (dark on a white frame, light on a black one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<[f64; 3]>,
    /// The pen's width at full pressure, as a fraction of the strip's height, 0.002..0.2.
    pub width: f64,
    pub points: Vec<[f64; 3]>,
}

impl Default for CaptionStroke {
    fn default() -> Self {
        CaptionStroke { color: None, width: 0.03, points: Vec::new() }
    }
}

/// What is written or drawn on the bottom strip of an instant frame (card: write or sketch on the Instant frame): a few words in a
/// handwriting-style face and a freehand sketch, both placed in the strip's own units so they look the same in the loupe, a thumbnail and
/// an export. A native frontend draws it (fonts are the device's); this core keeps and bounds it ([`FilmCaption::sane`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilmCaption {
    /// At most [`MAX_CAPTION_TEXT`] characters; `\n` starts a line (about three fit the strip).
    pub text: String,
    pub show_text: bool,
    /// A font the frontend knows by id (`hand` is a handwriting face); a name it does not know draws as `hand`.
    pub font: String,
    /// The type's size as a percent of the strip's height, 5..100; 0: as large as fits.
    pub size: f64,
    /// sRGB 0..1; none: the automatic ink.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<[f64; 3]>,
    /// `left`, `center` or `right`.
    pub align: String,
    /// The writing's tilt in degrees, −15..15, clockwise on the screen as a view's rotation is (the default −1.5 rises a little to the right, as writing does).
    pub tilt: f64,
    pub bold: bool,
    pub show_sketch: bool,
    /// At most [`MAX_CAPTION_STROKES`], bottom to top.
    pub strokes: Vec<CaptionStroke>,
}

impl Default for FilmCaption {
    fn default() -> Self {
        FilmCaption {
            text: String::new(),
            show_text: true,
            font: "hand".into(),
            size: 0.0,
            color: None,
            align: "center".into(),
            tilt: -1.5,
            bold: false,
            show_sketch: true,
            strokes: Vec::new(),
        }
    }
}

impl FilmCaption {
    pub const ALIGNS: [&'static str; 3] = ["left", "center", "right"];

    /// Nothing to draw (no words and no strokes).
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.strokes.is_empty()
    }

    /// `self` brought into range (from a file, another device or an agent any value can arrive): text, font id, strokes and points
    /// capped, numbers finite and in range, points inside the strip.
    pub fn sane(&self) -> FilmCaption {
        let unit = |v: f64, or: f64| if v.is_finite() { v.clamp(0.0, 1.0) } else { or };
        let rgb = |c: Option<[f64; 3]>| c.map(|c| [unit(c[0], 0.0), unit(c[1], 0.0), unit(c[2], 0.0)]);
        let font: String = self.font.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(MAX_CAPTION_FONT).collect();
        let mut budget = MAX_CAPTION_POINTS;
        let mut strokes = Vec::new();
        for s in self.strokes.iter().take(MAX_CAPTION_STROKES) {
            let n = s.points.len().min(MAX_STROKE_POINTS).min(budget);
            if n == 0 {
                continue;
            }
            budget -= n;
            let points = s.points.iter().take(n).map(|p| [unit(p[0], 0.5), unit(p[1], 0.5), unit(p[2], 1.0)]).collect();
            strokes.push(CaptionStroke { color: rgb(s.color), width: if s.width.is_finite() { s.width.clamp(0.002, 0.2) } else { 0.03 }, points });
        }
        FilmCaption {
            text: self.text.chars().filter(|c| !c.is_control() || *c == '\n').take(MAX_CAPTION_TEXT).collect(),
            show_text: self.show_text,
            font: if font.is_empty() { "hand".into() } else { font },
            size: if self.size.is_finite() && self.size > 0.0 { self.size.clamp(5.0, 100.0) } else { 0.0 },
            color: rgb(self.color),
            align: if Self::ALIGNS.contains(&self.align.as_str()) { self.align.clone() } else { "center".into() },
            tilt: if self.tilt.is_finite() { self.tilt.clamp(-15.0, 15.0) } else { 0.0 },
            bold: self.bold,
            show_sketch: self.show_sketch,
            strokes,
        }
    }
}

/// The most photos a double exposure draws over its base (each is one more photo rendered for every picture of it).
pub const MAX_EXPOSURE_LAYERS: usize = 4;

/// The most layers a photo holds: photos (at most [`MAX_EXPOSURE_LAYERS`] of them), words, shapes and drawings.
pub const MAX_LAYERS: usize = 16;

/// How a double exposure's layer mixes with what is under it, on display-encoded values (as an image editor's layer
/// modes do). A name this build does not know (from a newer app) reads as Screen, the double exposure's own mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LayerBlend {
    Normal,
    Multiply,
    Overlay,
    SoftLight,
    Lighten,
    Darken,
    Difference,
    /// Lightens: the layer's light parts show through the base's dark ones (the classic double exposure). Last, as
    /// serde wants the variant an unknown name reads as.
    #[default]
    #[serde(other)]
    Screen,
}

impl LayerBlend {
    pub const ALL: [LayerBlend; 8] = [
        LayerBlend::Normal,
        LayerBlend::Screen,
        LayerBlend::Multiply,
        LayerBlend::Overlay,
        LayerBlend::SoftLight,
        LayerBlend::Lighten,
        LayerBlend::Darken,
        LayerBlend::Difference,
    ];

    pub fn label(self) -> &'static str {
        match self {
            LayerBlend::Normal => "Normal",
            LayerBlend::Screen => "Screen",
            LayerBlend::Multiply => "Multiply",
            LayerBlend::Overlay => "Overlay",
            LayerBlend::SoftLight => "Soft Light",
            LayerBlend::Lighten => "Lighten",
            LayerBlend::Darken => "Darken",
            LayerBlend::Difference => "Difference",
        }
    }
}

/// The longest text a text layer keeps, in characters (a longer one is cut by the commands and by a renderer).
pub const MAX_LAYER_TEXT: usize = 500;

/// The longest font family name a text layer keeps, in characters.
pub const MAX_LAYER_FAMILY: usize = 120;

/// The words of a text layer (card #446): set on lines of their own, aligned to each other, in one colour, in the
/// system font's design or a font family installed on the device (a device without it draws the system font).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerText {
    /// At most [`MAX_LAYER_TEXT`] characters; `\n` starts a line.
    pub text: String,
    /// The system font's design: `system`, `serif`, `rounded` or `mono` (a name this build does not know reads as
    /// `system`), when `family` is empty.
    pub font: String,
    /// A font family installed on the device (`Helvetica Neue`); empty: the system font in `font`'s design. At most
    /// [`MAX_LAYER_FAMILY`] characters.
    pub family: String,
    /// Bold, when `weight` is empty (the first text layers had only this).
    pub bold: bool,
    /// `ultraLight`, `thin`, `light`, `regular`, `medium`, `semibold`, `bold`, `heavy` or `black`; empty: from `bold`.
    pub weight: String,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    /// How the lines line up: `left`, `center`, `right` or `justify` (a name this build does not know reads as `center`).
    pub align: String,
    /// The space added between letters, in thousandths of the type's size, −200..800.
    pub tracking: f64,
    /// The lines' spacing as a multiple of the type's own, 0.5..3.
    pub leading: f64,
    /// sRGB, 0..1 each.
    pub color: [f64; 3],
}

impl Default for LayerText {
    fn default() -> Self {
        LayerText {
            text: String::new(),
            font: "system".into(),
            family: String::new(),
            bold: true,
            weight: String::new(),
            italic: false,
            underline: false,
            strike: false,
            align: "center".into(),
            tracking: 0.0,
            leading: 1.0,
            color: [1.0, 1.0, 1.0],
        }
    }
}

impl LayerText {
    pub const WEIGHTS: [&'static str; 9] = ["ultraLight", "thin", "light", "regular", "medium", "semibold", "bold", "heavy", "black"];
    pub const ALIGNS: [&'static str; 4] = ["left", "center", "right", "justify"];

    /// `self` brought into range: the text cut to [`MAX_LAYER_TEXT`] characters, the family to [`MAX_LAYER_FAMILY`],
    /// names this build knows, numbers in range (from a file or another device any value can arrive).
    pub fn sane(&self) -> LayerText {
        let font = match self.font.as_str() {
            "serif" | "rounded" | "mono" => self.font.clone(),
            _ => "system".into(),
        };
        let weight = if Self::WEIGHTS.contains(&self.weight.as_str()) { self.weight.clone() } else { String::new() };
        let align = if Self::ALIGNS.contains(&self.align.as_str()) { self.align.clone() } else { "center".into() };
        let c = |v: f64| if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 };
        let r = |v: f64, lo: f64, hi: f64, or: f64| if v.is_finite() { v.clamp(lo, hi) } else { or };
        LayerText {
            text: self.text.chars().take(MAX_LAYER_TEXT).collect(),
            font,
            family: self.family.chars().filter(|ch| !ch.is_control()).take(MAX_LAYER_FAMILY).collect(),
            bold: self.bold,
            weight,
            italic: self.italic,
            underline: self.underline,
            strike: self.strike,
            align,
            tracking: r(self.tracking, -200.0, 800.0, 0.0),
            leading: r(self.leading, 0.5, 3.0, 1.0),
            color: [c(self.color[0]), c(self.color[1]), c(self.color[2])],
        }
    }
}

/// The longest drawing a drawing layer keeps: its PencilKit data, base64, in characters (a longer one is not kept).
pub const MAX_LAYER_DRAWING: usize = 4 << 20;

/// The width of a drawing layer's space, in its own units: the frame's width (its height is this over the frame's aspect).
pub const DRAWING_WIDTH: f64 = 1000.0;

/// A shape layer's look (card #446): a rectangle, an ellipse, a line or an arrow, in one colour. At a scale of 100 its
/// box is as wide as the frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerShape {
    /// `rectangle`, `ellipse`, `line` or `arrow` (a name this build does not know reads as `rectangle`).
    pub kind: String,
    /// sRGB, 0..1 each.
    pub color: [f64; 3],
    /// Filled; else an outline. A line and an arrow are strokes either way.
    pub fill: bool,
    /// The outline's or the line's thickness, in percent of the box's width, 0.5..50.
    pub stroke: f64,
    /// A rectangle's or an ellipse's width over its height, 0.05..20 (a line's box is as tall as its stroke).
    pub aspect: f64,
    /// A rectangle's corner radius, in percent of its short side, 0..50.
    pub corner: f64,
}

impl Default for LayerShape {
    fn default() -> Self {
        LayerShape { kind: "rectangle".into(), color: [1.0, 1.0, 1.0], fill: true, stroke: 4.0, aspect: 1.0, corner: 0.0 }
    }
}

impl LayerShape {
    pub const KINDS: [&'static str; 4] = ["rectangle", "ellipse", "line", "arrow"];

    /// `self` brought into range (from a file or another device any value can arrive).
    pub fn sane(&self) -> LayerShape {
        let kind = if Self::KINDS.contains(&self.kind.as_str()) { self.kind.clone() } else { "rectangle".into() };
        let c = |v: f64| if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 };
        let r = |v: f64, lo: f64, hi: f64, or: f64| if v.is_finite() { v.clamp(lo, hi) } else { or };
        LayerShape {
            kind,
            color: [c(self.color[0]), c(self.color[1]), c(self.color[2])],
            fill: self.fill,
            stroke: r(self.stroke, 0.5, 50.0, 4.0),
            aspect: r(self.aspect, 0.05, 20.0, 1.0),
            corner: r(self.corner, 0.0, 50.0, 0.0),
        }
    }
}

/// A layer's dressing: a border round it, a shadow under it, rounded corners and an effect over it (a sticker's cut
/// edge and gloss, a holographic foil's colours). Lengths are in percent of the layer's short side, so a layer looks
/// the same at any size. A native frontend draws it; this core keeps it and draws the layer plain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerStyle {
    /// The border's width, 0..25 (0: none).
    pub border: f64,
    /// sRGB, 0..1 each.
    pub border_color: [f64; 3],
    /// The shadow's strength, 0..100 (0: none).
    pub shadow: f64,
    /// How soft the shadow is, 0..25.
    pub shadow_blur: f64,
    /// Where the shadow falls from the layer, right (`shadow_x`) and down (`shadow_y`), −50..50.
    pub shadow_x: f64,
    pub shadow_y: f64,
    /// The corners' radius, 0..50 (a photo's and a shape's; words and drawings have no corners).
    pub radius: f64,
    /// `none`, `sticker` or `holo` (a name this build does not know reads as `none`).
    pub effect: String,
}

impl Default for LayerStyle {
    fn default() -> Self {
        LayerStyle {
            border: 0.0,
            border_color: [1.0, 1.0, 1.0],
            shadow: 0.0,
            shadow_blur: 4.0,
            shadow_x: 0.0,
            shadow_y: 3.0,
            radius: 0.0,
            effect: "none".into(),
        }
    }
}

impl LayerStyle {
    pub const EFFECTS: [&'static str; 3] = ["none", "sticker", "holo"];

    /// `self` brought into range (from a file or another device any value can arrive).
    pub fn sane(&self) -> LayerStyle {
        let c = |v: f64| if v.is_finite() { v.clamp(0.0, 1.0) } else { 1.0 };
        let r = |v: f64, lo: f64, hi: f64, or: f64| if v.is_finite() { v.clamp(lo, hi) } else { or };
        LayerStyle {
            border: r(self.border, 0.0, 25.0, 0.0),
            border_color: [c(self.border_color[0]), c(self.border_color[1]), c(self.border_color[2])],
            shadow: r(self.shadow, 0.0, 100.0, 0.0),
            shadow_blur: r(self.shadow_blur, 0.0, 25.0, 4.0),
            shadow_x: r(self.shadow_x, -50.0, 50.0, 0.0),
            shadow_y: r(self.shadow_y, -50.0, 50.0, 3.0),
            radius: r(self.radius, 0.0, 50.0, 0.0),
            effect: if Self::EFFECTS.contains(&self.effect.as_str()) { self.effect.clone() } else { "none".into() },
        }
    }

    /// Nothing of it shows: the layer is drawn as it is (and keeps no style).
    pub fn is_plain(&self) -> bool {
        let s = self.sane();
        s.border == 0.0 && s.shadow == 0.0 && s.radius == 0.0 && s.effect == "none"
    }
}

/// What a layer behind the subject is covered by ([`ExposureLayer::behind`]): the photo's subject as a native frontend
/// finds it (`auto`), its people (`people`), or the objects chosen with taps (`objects`: those under the `include`
/// points, without those under the `exclude` points). Points are in the frame the layers are drawn over, 0..1 from its
/// top left, so they hold at any size. `feather` softens the cut-out's edge and `shift` moves it out (positive) or in.
/// A native frontend finds and draws it; this core keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerSubject {
    /// `auto`, `people` or `objects` (a name this build does not know reads as `auto`).
    pub kind: String,
    /// Taps on the objects that cover the layer, at most [`MAX_SUBJECT_POINTS`].
    pub include: Vec<[f64; 2]>,
    /// Taps on what does not cover it, at most [`MAX_SUBJECT_POINTS`].
    pub exclude: Vec<[f64; 2]>,
    /// 0..100.
    pub feather: f64,
    /// −100..100.
    pub shift: f64,
}

/// The most taps of each kind a layer's subject keeps.
pub const MAX_SUBJECT_POINTS: usize = 16;
/// The most characters of a layer's own name.
pub const MAX_LAYER_NAME: usize = 80;

impl Default for LayerSubject {
    fn default() -> Self {
        LayerSubject { kind: "auto".into(), include: Vec::new(), exclude: Vec::new(), feather: 0.0, shift: 0.0 }
    }
}

impl LayerSubject {
    pub const KINDS: [&'static str; 3] = ["auto", "people", "objects"];

    /// `self` brought into range (from a file or another device any value can arrive).
    pub fn sane(&self) -> LayerSubject {
        let points = |list: &[[f64; 2]]| -> Vec<[f64; 2]> {
            list.iter()
                .filter(|p| p[0].is_finite() && p[1].is_finite())
                .take(MAX_SUBJECT_POINTS)
                .map(|p| [p[0].clamp(0.0, 1.0), p[1].clamp(0.0, 1.0)])
                .collect()
        };
        let r = |v: f64, lo: f64, hi: f64| if v.is_finite() { v.clamp(lo, hi) } else { 0.0 };
        LayerSubject {
            kind: if Self::KINDS.contains(&self.kind.as_str()) { self.kind.clone() } else { "auto".into() },
            include: points(&self.include),
            exclude: points(&self.exclude),
            feather: r(self.feather, 0.0, 100.0),
            shift: r(self.shift, -100.0, 100.0),
        }
    }

    /// The subject as a frontend finds it on its own, its edge untouched: a layer keeps none.
    pub fn is_plain(&self) -> bool {
        let s = self.sane();
        s.kind == "auto" && s.include.is_empty() && s.exclude.is_empty() && s.feather == 0.0 && s.shift == 0.0
    }
}

/// A drawing layer's strokes (card #446): an Apple PencilKit drawing (its `dataRepresentation`, base64) in a space
/// [`DRAWING_WIDTH`] units wide over the frame's width. A native frontend draws it; this core keeps it whole.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LayerDrawing {
    /// At most [`MAX_LAYER_DRAWING`] characters of standard base64; empty: no strokes yet.
    pub pencil: String,
    /// The frame's width over its height when it was drawn: the space is [`DRAWING_WIDTH`] by `DRAWING_WIDTH / aspect`.
    pub aspect: f64,
}

impl Default for LayerDrawing {
    fn default() -> Self {
        LayerDrawing { pencil: String::new(), aspect: 1.5 }
    }
}

impl LayerDrawing {
    /// `self` brought into range: a drawing too long, or not base64, is dropped whole (a cut one would not decode).
    pub fn sane(&self) -> LayerDrawing {
        let base64 = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
        let pencil = if self.pencil.len() <= MAX_LAYER_DRAWING && base64(&self.pencil) { self.pencil.clone() } else { String::new() };
        LayerDrawing { pencil, aspect: if self.aspect.is_finite() { self.aspect.clamp(0.05, 20.0) } else { 1.5 } }
    }
}

/// One layer of a double exposure (card #452) or a composite (card #446): another photo of the library, drawn with its
/// own edits over this one's finished picture, or words ([`ExposureLayer::text`]), a shape ([`ExposureLayer::shape`])
/// or a drawing ([`ExposureLayer::drawing`]). Only a photo's id is stored, never its pixels, so the layers stay an edit
/// of the base photo.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExposureLayer {
    /// The library photo drawn (a catalog photo id); 0 for a text layer.
    pub photo: u64,
    /// A text layer's words, drawn instead of a photo: at a scale of 100 its widest line is as wide as the frame. Not
    /// written for a photo layer, so a double exposure keeps its JSON and `hash64`. This core does not draw text: a
    /// native frontend's renderer does (`docs/parity-checklist.md` → LR-EDIT-COMPOSITE).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<LayerText>,
    /// A shape layer's look, drawn instead of a photo by a native frontend (not by this core). Not written for others.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<LayerShape>,
    /// A drawing layer's strokes, drawn instead of a photo by a native frontend (not by this core). Not written for others.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drawing: Option<LayerDrawing>,
    /// Drawn behind the photo's subject (a person, a pet, the main object): the subject covers the layer, as a
    /// magazine's title sits behind a head. Not written while false. This core draws the layer over the subject.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub behind: bool,
    /// The layer's border, shadow, corners and effect, drawn by a native frontend (not by this core). Not written for a
    /// plain layer, so the layers there were keep their JSON and `hash64`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<LayerStyle>,
    /// What covers the layer when it is behind the subject, where that is not the subject a frontend finds on its own.
    /// Not written otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<LayerSubject>,
    /// The name the layer was given (at most [`MAX_LAYER_NAME`] characters); without one a layer is named by what it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// A group's header: this layer draws nothing and is the group of that id (never 0). Its `name`, `visible` (off:
    /// none of its layers show) and `opacity` (of its layers together) are the group's; the rest is not read. Its layers
    /// are the ones just under it in the stack ([`tidy_layers`]). Not written for a layer, so the layers there were keep
    /// their JSON and `hash64`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<u32>,
    /// The group this layer is in (a header's `group`). Groups hold layers, not groups. Not written outside a group.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<u32>,
    /// A photo layer's edits for this double exposure alone (their own layers are never drawn): its picture changes here
    /// and nowhere else. `None`: the photo's own edits in the library, followed as they change, as a linked smart object
    /// is. Not written while linked, so the layers there were keep their JSON and `hash64`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edits: Option<Box<DevelopSettings>>,
    pub visible: bool,
    pub blend: LayerBlend,
    /// 0..100.
    pub opacity: f64,
    /// Where the layer's middle is from the frame's middle, in percent of the frame's width (`x`, right) and height
    /// (`y`, down), −100..100.
    pub x: f64,
    pub y: f64,
    /// 100: the layer just covers the frame (as a fill does); 10..400.
    pub scale: f64,
    /// Degrees, clockwise, about the layer's middle, −180..180.
    pub angle: f64,
}

impl Default for ExposureLayer {
    fn default() -> Self {
        ExposureLayer::new(0)
    }
}

impl ExposureLayer {
    /// A new layer of `photo`: screened over the base, whole, covering the frame.
    pub fn new(photo: u64) -> Self {
        ExposureLayer {
            photo,
            text: None,
            shape: None,
            drawing: None,
            behind: false,
            style: None,
            subject: None,
            name: None,
            group: None,
            parent: None,
            edits: None,
            visible: true,
            blend: LayerBlend::Screen,
            opacity: 100.0,
            x: 0.0,
            y: 0.0,
            scale: 100.0,
            angle: 0.0,
        }
    }

    /// A new text layer: white bold words in the middle, as wide as half the frame, laid over it as they are.
    pub fn text(text: LayerText) -> Self {
        ExposureLayer { text: Some(text.sane()), blend: LayerBlend::Normal, scale: 50.0, ..ExposureLayer::new(0) }
    }

    /// A new shape layer: in the middle, a third of the frame wide, laid over it as it is.
    pub fn shape(shape: LayerShape) -> Self {
        ExposureLayer { shape: Some(shape.sane()), blend: LayerBlend::Normal, scale: 33.0, ..ExposureLayer::new(0) }
    }

    /// A new drawing layer: over the whole frame, as it is.
    pub fn drawing(drawing: LayerDrawing) -> Self {
        ExposureLayer { drawing: Some(drawing.sane()), blend: LayerBlend::Normal, ..ExposureLayer::new(0) }
    }

    /// A new group's header, of id `id`.
    pub fn group(id: u32) -> Self {
        ExposureLayer { group: Some(id.max(1)), blend: LayerBlend::Normal, ..ExposureLayer::new(0) }
    }

    /// It is a group's header (it draws nothing itself).
    pub fn is_group(&self) -> bool {
        self.group.is_some()
    }

    /// It draws a library photo (not words, a shape or a drawing, and not a group's header).
    pub fn is_photo(&self) -> bool {
        self.text.is_none() && self.shape.is_none() && self.drawing.is_none() && self.group.is_none()
    }

    /// `group`, `photo`, `text`, `shape` or `drawing`.
    pub fn kind(&self) -> &'static str {
        if self.group.is_some() {
            "group"
        } else if self.text.is_some() {
            "text"
        } else if self.shape.is_some() {
            "shape"
        } else if self.drawing.is_some() {
            "drawing"
        } else {
            "photo"
        }
    }
}

/// The place of the header of the group `l` is in, among `layers`; `None` outside a group (or in one whose header is gone).
pub fn layer_header(layers: &[ExposureLayer], l: &ExposureLayer) -> Option<usize> {
    let id = l.parent.filter(|_| !l.is_group())?;
    layers.iter().position(|h| h.group == Some(id))
}

/// `l` as it draws among `layers`: hidden when its group is, its opacity times its group's. A renderer that mixes one
/// layer at a time draws this.
// ponytail: the group's opacity is spread over its layers, so where two of them overlap the lower one shows through the
// upper more than a group mixed in as one picture would let it. The Apple renderer mixes the group as one; do the same
// here (keep the picture under the group, mix the result back) if this core's pictures of groups matter.
pub fn layer_in_group(layers: &[ExposureLayer], l: &ExposureLayer) -> ExposureLayer {
    let mut out = l.clone();
    if let Some(h) = layer_header(layers, l).and_then(|i| layers.get(i)) {
        let of = |v: f64| if v.is_finite() { v.clamp(0.0, 100.0) } else { 100.0 };
        out.visible = l.visible && h.visible;
        out.opacity = of(l.opacity) * of(h.opacity) / 100.0;
    }
    out
}

/// The id a new group takes.
pub fn next_group_id(layers: &[ExposureLayer]) -> u32 {
    layers.iter().filter_map(|l| l.group).max().map_or(1, |m| m.saturating_add(1))
}

/// `layers` with every group whole: a group's layers sit just under its header, in the order they had; a header is in
/// no group and its id is its own (a second header of an id takes a new one, and that id's layers stay with the first);
/// a layer whose group has no header is in none. Whatever an edit, a file or another device left, this is a stack the
/// commands and a renderer can read by place. A stack with no groups comes back as it was.
pub fn tidy_layers(layers: &mut Vec<ExposureLayer>) {
    if layers.iter().all(|l| l.group.is_none() && l.parent.is_none()) {
        return;
    }
    // a header is in no group, and a layer whose group has no header is in none
    let known: Vec<u32> = layers.iter().filter_map(|l| l.group).filter(|g| *g != 0).collect();
    for l in layers.iter_mut() {
        if l.group.is_some() || l.parent.is_some_and(|p| !known.contains(&p)) {
            l.parent = None;
        }
    }
    // each header's id is its own (the layers of an id two headers share stay with the first)
    let mut seen: Vec<u32> = Vec::new();
    for i in 0..layers.len() {
        let Some(id) = layers.get(i).and_then(|l| l.group) else { continue };
        let id = if id == 0 || seen.contains(&id) { next_group_id(layers) } else { id };
        seen.push(id);
        if let Some(l) = layers.get_mut(i) {
            l.group = Some(id);
        }
    }
    // a group's layers just under its header (once: ids that still repeat, there being no number left, add nothing twice)
    let mut placed: Vec<u32> = Vec::new();
    let mut out = Vec::with_capacity(layers.len());
    for l in layers.iter().filter(|l| l.parent.is_none()) {
        if let Some(id) = l.group.filter(|id| !placed.contains(id)) {
            placed.push(id);
            out.extend(layers.iter().filter(|m| m.parent == Some(id)).cloned());
        }
        out.push(l.clone());
    }
    *layers = out;
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Detail {
    pub sharpen_amount: f64,
    pub sharpen_radius: f64,
    pub sharpen_detail: f64,
    pub sharpen_masking: f64,
    pub nr_luminance: f64,
    pub nr_detail: f64,
    pub nr_contrast: f64,
    pub nr_color: f64,
    pub nr_color_detail: f64,
    pub nr_color_smoothness: f64,
    /// Replace single outlier photosites (noise spikes far above all their same-colour neighbours) in the
    /// raw mosaic before demosaicing, so they do not become coloured dots (#1345). On for newly imported
    /// raws ([`crate::DevelopSettings::for_raw`]); off for edits saved before it existed, so they look the
    /// same. Raw files only. Omitted when off, so settings saved before it keep their JSON (and hash, and with it
    /// their cached thumbnails).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub nr_outliers: bool,
}

impl Default for Detail {
    /// Lightroom's raw defaults are sharpening 40/1.0/25/0 and colour NR 25/50/50; we use neutral
    /// values for rendered files and apply raw defaults at import time (`DevelopSettings::for_raw`).
    fn default() -> Self {
        Self {
            sharpen_amount: 0.0,
            sharpen_radius: 1.0,
            sharpen_detail: 25.0,
            sharpen_masking: 0.0,
            nr_luminance: 0.0,
            nr_detail: 50.0,
            nr_contrast: 0.0,
            nr_color: 0.0,
            nr_color_detail: 50.0,
            nr_color_smoothness: 50.0,
            nr_outliers: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Optics {
    pub remove_ca: bool,
    pub lens_profile: bool,
    pub profile_distortion: f64,
    pub profile_vignetting: f64,
    pub defringe_purple_amount: f64,
    pub defringe_purple_hue_lo: f64,
    pub defringe_purple_hue_hi: f64,
    pub defringe_green_amount: f64,
    pub defringe_green_hue_lo: f64,
    pub defringe_green_hue_hi: f64,
    pub distortion: f64,
    pub vignetting: f64,
    pub vignetting_midpoint: f64,
    /// Manual lateral chromatic aberration (red/cyan, blue/yellow fringes), −100..100, added to the
    /// automatic estimate when `remove_ca` is on.
    pub ca_red: f64,
    pub ca_blue: f64,
    /// AI Defringe's Amount, 0..100 (docs/ai-defringe.md).
    #[serde(skip_serializing_if = "is_zero")]
    pub ai_defringe: f64,
    /// Whether AI Defringe is on (`None`: on when its Amount is above 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_defringe_on: Option<bool>,
}

impl Optics {
    pub fn ai_defringe_enabled(&self) -> bool {
        self.ai_defringe_on.unwrap_or(self.ai_defringe > 0.0)
    }
}

impl Default for Optics {
    fn default() -> Self {
        Self {
            remove_ca: false,
            lens_profile: false,
            profile_distortion: 100.0,
            profile_vignetting: 100.0,
            defringe_purple_amount: 0.0,
            defringe_purple_hue_lo: 30.0,
            defringe_purple_hue_hi: 70.0,
            defringe_green_amount: 0.0,
            defringe_green_hue_lo: 40.0,
            defringe_green_hue_hi: 60.0,
            distortion: 0.0,
            vignetting: 0.0,
            vignetting_midpoint: 50.0,
            ca_red: 0.0,
            ca_blue: 0.0,
            ai_defringe: 0.0,
            ai_defringe_on: None,
        }
    }
}

/// Detail and local-contrast settings the camera itself recorded in the raw file, on Camera Raw's slider scale: the
/// `camera-raw-defaults` (`crd:`) XMP that Nikon Z bodies write from their Picture Control and noise reduction
/// (issue #6397). Camera/file data like [`EmbeddedLens`], read from the file at import and, when the Import setting
/// asks for it, applied over the camera defaults to make the photo's import look. Nothing is stored on the photo
/// record. `None` fields keep LightCraft's own raw default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CameraDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharpen_amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharpen_radius: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharpen_detail: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharpen_masking: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nr_luminance: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nr_detail: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nr_contrast: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nr_color: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nr_color_detail: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nr_color_smoothness: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clarity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub texture: Option<f64>,
}

impl CameraDetail {
    /// The recorded values over `s`, each kept within its slider's range.
    pub fn apply_to(&self, s: &mut DevelopSettings) {
        let set = |slot: &mut f64, v: Option<f64>, id: &str| {
            if let Some(v) = v.filter(|v| v.is_finite()) {
                *slot = crate::controls::find(id).map_or(v, |c| c.clamp(v));
            }
        };
        let d = &mut s.detail;
        set(&mut d.sharpen_amount, self.sharpen_amount, "detail.sharpenAmount");
        set(&mut d.sharpen_radius, self.sharpen_radius, "detail.sharpenRadius");
        set(&mut d.sharpen_detail, self.sharpen_detail, "detail.sharpenDetail");
        set(&mut d.sharpen_masking, self.sharpen_masking, "detail.sharpenMasking");
        set(&mut d.nr_luminance, self.nr_luminance, "detail.nrLuminance");
        set(&mut d.nr_detail, self.nr_detail, "detail.nrDetail");
        set(&mut d.nr_contrast, self.nr_contrast, "detail.nrContrast");
        set(&mut d.nr_color, self.nr_color, "detail.nrColor");
        set(&mut d.nr_color_detail, self.nr_color_detail, "detail.nrColorDetail");
        set(&mut d.nr_color_smoothness, self.nr_color_smoothness, "detail.nrColorSmoothness");
        set(&mut s.effects.clarity, self.clarity, "effects.clarity");
        set(&mut s.effects.texture, self.texture, "effects.texture");
    }
}

/// Lens corrections embedded in the file, converted to the oriented, default-cropped image: a DNG's `OpcodeList3`
/// (`WarpRectilinear`, `FixVignetteRadial`), or a raw reader's equivalent of the camera's own correction (Panasonic /
/// Leica RW2 distortion, `lightcraft_raw`'s `vendor/rw2.rs`), a lens database profile, or the vignetting a CR3's
/// camera corrected in its JPEG, measured from that JPEG (the engine's `camera_preview::jpeg_vignetting`). This is
/// camera/file data (stored on the photo record, not in the develop
/// settings); "Enable Profile Corrections" applies it, scaled by the profile distortion/vignetting amounts.
/// LightCraft never uses Adobe LCP lens profiles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddedLens {
    pub warp: Option<EmbeddedWarp>,
    pub vignette: Option<EmbeddedVignette>,
    /// Where the correction came from: the file itself, or a lens database looked up by the
    /// lens named in the file (what the Optics panel says is loaded).
    #[serde(skip_serializing_if = "LensSource::is_file")]
    pub source: LensSource,
    /// A DNG 1.6 `WarpRectilinear2` chain (up to [`WARP_STAGES`] stages, in `OpcodeList3` order; each stage warps
    /// the result of the one before it). When any is set, `warp` is `None`: the chain holds every warp opcode.
    pub stages: [Option<EmbeddedWarpStage>; WARP_STAGES],
    /// Where the correction comes from (left out of the catalog for the file's own, so older catalogs read the same).
    #[serde(skip_serializing_if = "LensOrigin::is_file")]
    pub origin: LensOrigin,
}

/// Where an [`EmbeddedLens`] comes from, which decides which one a photo keeps when it could have two: the file's own
/// correction always (a raw with one is never looked up), a lens database profile over a measured vignette, and a
/// newer database's profile over an older one's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LensOrigin {
    /// The file's own correction (DNG opcodes, a camera's tables a raw reader converts), and every correction recorded
    /// before origins were ([`EmbeddedLens::measured`] tells a measured vignette among those).
    #[default]
    File,
    /// The vignetting a camera corrected in its JPEG, measured from that JPEG (Canon CR3s).
    Measured,
    /// A lens database profile: `serial` is the number of the downloaded profile database installed when it was looked
    /// up (0 without one: a folder of the user's).
    Database { serial: u64 },
}

impl LensOrigin {
    pub fn is_file(&self) -> bool {
        *self == LensOrigin::File
    }
}

/// Where an [`EmbeddedLens`] came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LensSource {
    /// The file's own correction (DNG opcodes, a camera's correction a raw reader converts).
    #[default]
    File,
    /// A profile from a lensfun-format lens database, matched by the lens named in the file.
    Database,
    /// A lens database profile the user chose for the photo (issue #1049): kept when the file is read again or the
    /// database is looked up again, and preferred to the file's own correction.
    Chosen,
}

impl LensSource {
    pub fn is_file(&self) -> bool {
        *self == LensSource::File
    }

    /// A profile the catalog holds for the photo (looked up in or chosen from a lens database), not the file's own.
    pub fn from_database(&self) -> bool {
        matches!(self, LensSource::Database | LensSource::Chosen)
    }
}

/// Most warp stages an [`EmbeddedLens`] chain keeps.
pub const WARP_STAGES: usize = 3;

/// One DNG `WarpRectilinear2` (or a `WarpRectilinear` in a chain with one): per plane (R, G, B)
/// `[kr0 .. kr14, kt0, kt1, min_valid_radius, max_valid_radius]`. For an output point at offset
/// `d = (p − center) / radius` with `r = |d|` and `f = Σ krₚ·clamp(r, min, max)ᵖ`, the source point is
/// `center + radius · (d·f + tangential(d))`, or `d / f` for the radial part when `reciprocal`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EmbeddedWarpStage {
    pub planes: [[f64; 19]; 3],
    /// Optical centre, normalized to the oriented image (0..1).
    pub center: Point,
    /// Normalisation radius as a fraction of the oriented image's long edge.
    pub radius: f64,
    pub reciprocal: bool,
}

impl EmbeddedLens {
    /// Whether a `WarpRectilinear2` chain is set.
    pub fn has_stages(&self) -> bool {
        self.stages.iter().any(Option::is_some)
    }

    /// Whether this is a vignette measured from the camera's JPEG: by its origin, or for one recorded before origins
    /// were, by its shape (a vignette alone).
    pub fn measured(&self) -> bool {
        match self.origin {
            LensOrigin::Measured => true,
            LensOrigin::File => self.vignette.is_some() && self.warp.is_none() && !self.has_stages(),
            LensOrigin::Database { .. } => false,
        }
    }

    /// Whether a photo that has `self` should take `new` instead, when the file itself has none (a probe or a decode
    /// found `new` in a lens database, or measured it): a database profile replaces a measured vignette and an older
    /// database's profile; nothing replaces the file's own correction or a newer database's profile.
    pub fn superseded_by(&self, new: &EmbeddedLens) -> bool {
        let LensOrigin::Database { serial: new } = new.origin else { return false };
        match self.origin {
            LensOrigin::Database { serial: old } => new > old,
            _ => self.measured(),
        }
    }
}

/// DNG `WarpRectilinear`: per plane (R, G, B) `[kr0, kr1, kr2, kr3, kt0, kt1]`. For an output (corrected) point at
/// offset `d = (p − center) / radius`, the source point is `center + radius · (d·f(r²) + tangential(d))`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EmbeddedWarp {
    pub planes: [[f64; 6]; 3],
    /// Optical centre, normalized to the oriented image (0..1).
    pub center: Point,
    /// Normalisation radius as a fraction of the oriented image's long edge.
    pub radius: f64,
}

/// A DNG gain polynomial or a measured lens database attenuation. The five-element
/// array is the original catalog representation. An older reader must reject the
/// attenuation object even if a deferred upgrade has only written a journal entry.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VignettePolynomial {
    Gain([f64; 5]),
    Attenuation { attenuation: [f64; 3] },
}

// The engine hashes the lens's debug representation into per-photo preview keys. Preserve the
// original array representation for unchanged gain profiles so their previews remain usable.
impl std::fmt::Debug for VignettePolynomial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gain(k) => std::fmt::Debug::fmt(k, f),
            Self::Attenuation { attenuation } => f.debug_struct("Attenuation").field("attenuation", attenuation).finish(),
        }
    }
}

impl From<[f64; 5]> for VignettePolynomial {
    fn from(k: [f64; 5]) -> Self {
        Self::Gain(k)
    }
}

impl Default for VignettePolynomial {
    fn default() -> Self {
        Self::Gain([0.0; 5])
    }
}

impl VignettePolynomial {
    pub fn coefficients(self) -> [f64; 5] {
        match self {
            Self::Gain(k) => k,
            Self::Attenuation { attenuation: [a, b, c] } => [a, b, c, 0.0, 0.0],
        }
    }
}

/// Radial shading polynomial in `r = |p − center| / radius`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EmbeddedVignette {
    pub k: VignettePolynomial,
    pub center: Point,
    pub radius: f64,
}

impl EmbeddedVignette {
    /// The darkest calibrated shading can amplify a sample by at most 20×.
    pub const MIN_ATTENUATION: f64 = 0.05;

    /// Gain at a squared radius measured in this profile's normalized frame.
    pub fn gain_at_radius_squared(&self, r2: f64) -> f64 {
        let mut value = 1.0;
        let mut power = r2;
        for k in self.k.coefficients() {
            value += k * power;
            power *= r2;
        }
        match self.k {
            VignettePolynomial::Gain(_) => value,
            VignettePolynomial::Attenuation { .. } => 1.0 / value.max(Self::MIN_ATTENUATION),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Upright {
    #[default]
    Off,
    Auto,
    Guided,
    Level,
    Vertical,
    Full,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Geometry {
    pub upright: Upright,
    /// Guided Upright guides, up to 4 line segments, in normalized coordinates of the lens-corrected
    /// (pre-perspective) oriented image.
    pub guides: Vec<(Point, Point)>,
    /// The automatic Upright correction found by analysis for `upright` (Auto/Level/Vertical/Full), as a
    /// homography lens-corrected → transformed in centred coordinates (`(p − centre) / (long edge / 2)`).
    /// Stored so previews and exports use the identical transform; recomputed by `geometry.upright`.
    pub upright_transform: Option<Homography>,
    pub vertical: f64,
    pub horizontal: f64,
    pub rotate: f64,
    pub aspect: f64,
    pub scale: f64,
    pub offset_x: f64,
    pub offset_y: f64,
    pub constrain_crop: bool,
}

impl Default for Geometry {
    fn default() -> Self {
        Self {
            upright: Upright::Off,
            guides: Vec::new(),
            upright_transform: None,
            vertical: 0.0,
            horizontal: 0.0,
            rotate: 0.0,
            aspect: 0.0,
            scale: 100.0,
            offset_x: 0.0,
            offset_y: 0.0,
            constrain_crop: false,
        }
    }
}

impl Geometry {
    pub fn is_identity(&self) -> bool {
        self.upright == Upright::Off
            && self.vertical == 0.0
            && self.horizontal == 0.0
            && self.rotate == 0.0
            && self.aspect == 0.0
            && self.scale == 100.0
            && self.offset_x == 0.0
            && self.offset_y == 0.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Crop {
    pub geometry: CropGeometry,
    /// Locked aspect (w, h); None = free / original.
    pub aspect: Option<(u32, u32)>,
    pub flip_h: bool,
    pub flip_v: bool,
    /// Generative Expand: the crop may reach past the photo's edges (up to
    /// [`lightcraft_geom::EXPAND_MAX`] of its size on each side), and the area there is filled from
    /// [`DevelopSettings::expand_fill`] (neutral until it is generated). Not written while off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub expand: bool,
}

// ---------------------------------------------------------------------------------------------
// Masks and local adjustments

/// The sliders available inside a mask (Lightroom's local adjustments).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalAdjustments {
    pub temp: f64,
    pub tint: f64,
    pub exposure: f64,
    pub contrast: f64,
    pub highlights: f64,
    pub shadows: f64,
    pub whites: f64,
    pub blacks: f64,
    pub texture: f64,
    pub clarity: f64,
    pub dehaze: f64,
    pub hue: f64,
    pub saturation: f64,
    pub sharpness: f64,
    pub noise: f64,
    pub moire: f64,
    pub defringe: f64,
    /// Lens Blur inside the mask, 0..100 (`lightcraft_pipeline::lens_blur`): disc (bokeh) blur
    /// whose radius follows the mask's strength. Omitted while 0, so masks without it keep their
    /// JSON (and hash).
    #[serde(skip_serializing_if = "is_zero")]
    pub lens_blur: f64,
    /// The mask's Lens Blur block switched off (its values kept).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub lens_blur_off: bool,
    /// Blur what the mask leaves out instead of what it selects (the mask's other adjustments
    /// still go where it selects).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub lens_blur_outside: bool,
    /// Brighter bokeh highlights in the mask's blur, 0..100.
    #[serde(skip_serializing_if = "is_zero")]
    pub lens_blur_boost: f64,
    /// How gradually the mask's blur grows away from what stays sharp, 0..100 (0: it follows the
    /// mask's own edge).
    #[serde(skip_serializing_if = "is_zero")]
    pub lens_blur_transition: f64,
    /// Blur inside the mask, 0..100 (`lightcraft_pipeline::blur`, as the photo's Blur with [`BlurStyle`]): what the mask
    /// selects is blurred, its feathered edge less. Omitted while 0 (and the others below while at their defaults), so
    /// masks without it keep their JSON.
    #[serde(skip_serializing_if = "is_zero")]
    pub blur: f64,
    #[serde(skip_serializing_if = "is_default_style")]
    pub blur_style: BlurStyle,
    #[serde(skip_serializing_if = "is_zero")]
    pub blur_angle: f64,
    #[serde(skip_serializing_if = "is_fifty")]
    pub blur_center_x: f64,
    #[serde(skip_serializing_if = "is_fifty")]
    pub blur_center_y: f64,
    /// Smooth Tone, 0..100 (frequency separation, `lightcraft_pipeline::smooth`): what the mask selects has its light and
    /// colour evened out over areas larger than [`Self::smooth_size`], while its fine detail (pores, grain, fabric) is kept.
    /// Omitted while 0 (and the two below while at their defaults), so masks without it keep their JSON.
    #[serde(skip_serializing_if = "is_zero")]
    pub smooth: f64,
    /// Fine Detail, -100..100: the detail smaller than [`Self::smooth_size`] softened (below 0; -100 leaves only the
    /// tone) or brought out (above 0), the tone under it left as it is.
    #[serde(skip_serializing_if = "is_zero")]
    pub smooth_detail: f64,
    /// Detail Size, 0..100 (default 50): where fine detail ends and tone starts.
    #[serde(skip_serializing_if = "is_fifty")]
    pub smooth_size: f64,
    /// Colour overlay (hue degrees, saturation 0..100); sat 0 = none.
    pub color_hue: f64,
    pub color_sat: f64,
    /// Local vignette/grain are not in Lightroom; we keep the struct extensible.
    pub amount: f64,
}

impl Default for LocalAdjustments {
    fn default() -> Self {
        Self {
            temp: 0.0,
            tint: 0.0,
            exposure: 0.0,
            contrast: 0.0,
            highlights: 0.0,
            shadows: 0.0,
            whites: 0.0,
            blacks: 0.0,
            texture: 0.0,
            clarity: 0.0,
            dehaze: 0.0,
            hue: 0.0,
            saturation: 0.0,
            sharpness: 0.0,
            noise: 0.0,
            moire: 0.0,
            defringe: 0.0,
            lens_blur: 0.0,
            lens_blur_off: false,
            lens_blur_outside: false,
            lens_blur_boost: 0.0,
            lens_blur_transition: 0.0,
            blur: 0.0,
            blur_style: BlurStyle::Gaussian,
            blur_angle: 0.0,
            blur_center_x: 50.0,
            blur_center_y: 50.0,
            smooth: 0.0,
            smooth_detail: 0.0,
            smooth_size: 50.0,
            color_hue: 0.0,
            color_sat: 0.0,
            amount: 100.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MaskOp {
    #[default]
    Add,
    Subtract,
    Intersect,
}

/// One brush dab sequence. Coordinates normalized to the uncropped oriented image.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrushStroke {
    pub points: Vec<Point>,
    /// Radius as a fraction of the image's long edge.
    pub size: f64,
    /// 0..100.
    pub feather: f64,
    pub flow: f64,
    pub density: f64,
    pub erase: bool,
    pub auto_mask: bool,
    /// Pen pressure (0..1) at each of `points`, recorded when the brush's pressure switch is on: it scales each dab's
    /// radius and flow. Empty (the default, a mouse or the switch off) is full pressure everywhere; a point past the
    /// end of a shorter list takes the last value.
    #[serde(skip_serializing_if = "Vec::is_empty", serialize_with = "shortest_f32s")]
    pub pressure: Vec<f32>,
    /// Pen tilt (0 upright, 1 flat on the screen) at each of `points`, from a Pencil: a tilted pen paints wider and
    /// softer, like the side of a pencil (`lightcraft_pipeline::masks::tilt_shape`). Empty (the default, a mouse or a pen
    /// held upright) is no tilt; a point past the end of a shorter list takes the last value.
    #[serde(skip_serializing_if = "Vec::is_empty", serialize_with = "shortest_f32s")]
    pub tilt: Vec<f32>,
}

/// `f32`s written as the shortest decimals that read back as themselves, also when the settings go through a
/// `serde_json::Value` first, as the catalog's compact snapshot does (a `Value` widens an `f32` to its `f64` digits: a
/// pressure of 0.2 was stored as 0.20000000298023224, longer, and unlike what a native frontend writes).
fn shortest_f32s<S: serde::Serializer>(v: &[f32], s: S) -> Result<S::Ok, S::Error> {
    s.collect_seq(v.iter().map(|x| x.to_string().parse::<f64>().unwrap_or(f64::from(*x))))
}

impl BrushStroke {
    /// The pressure at point `i` (0..1; 1 without pressure data, a hostile value clamped, NaN as 1).
    pub fn pressure_at(&self, i: usize) -> f32 {
        let p = self.pressure.get(i).or(self.pressure.last()).copied().unwrap_or(1.0);
        if p.is_nan() { 1.0 } else { p.clamp(0.0, 1.0) }
    }

    /// The tilt at point `i` (0..1; 0 without tilt data, a hostile value clamped, NaN as 0).
    pub fn tilt_at(&self, i: usize) -> f32 {
        let t = self.tilt.get(i).or(self.tilt.last()).copied().unwrap_or(0.0);
        if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) }
    }
}

impl Default for BrushStroke {
    fn default() -> Self {
        Self {
            points: Vec::new(),
            size: 0.03,
            feather: 50.0,
            flow: 100.0,
            density: 100.0,
            erase: false,
            auto_mask: false,
            pressure: Vec::new(),
            tilt: Vec::new(),
        }
    }
}

/// Most samples a colour-range mask keeps. It compares every pixel against every sample, so render and export cost
/// is pixels x samples; the interactive sampler stops at 5, and a sidecar, preset or `mask.add` with thousands could
/// stall a render or lose the GPU device (issue #2556).
pub const MAX_COLOR_RANGE_SAMPLES: usize = 64;

/// Deserialize a colour range's samples, keeping the first [`MAX_COLOR_RANGE_SAMPLES`] (the rest are skipped without
/// being stored), however the settings arrive: sidecar, catalog, history, preset or merge.
fn de_color_range_samples<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<[f64; 3]>, D::Error> {
    struct Capped;
    impl<'de> serde::de::Visitor<'de> for Capped {
        type Value = Vec<[f64; 3]>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list of OkLab colours")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<[f64; 3]>, A::Error> {
            let mut out = Vec::new();
            while out.len() < MAX_COLOR_RANGE_SAMPLES {
                match seq.next_element::<[f64; 3]>()? {
                    Some(s) => out.push(s),
                    None => return Ok(out),
                }
            }
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(out)
        }
    }
    d.deserialize_seq(Capped)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MaskShape {
    Brush {
        strokes: Vec<BrushStroke>,
    },
    /// Linear gradient: full effect at `start`, fading to none at `end` (normalized coords).
    Linear {
        start: Point,
        end: Point,
    },
    /// Radial gradient: ellipse centre, radii (normalized to the long edge), rotation (deg), feather 0..100.
    Radial {
        center: Point,
        rx: f64,
        ry: f64,
        angle: f64,
        feather: f64,
        invert: bool,
        /// Roundness 0..100: 100, the ellipse, down to 0, the rectangle around it ([`crate::radial`]). Left out of the
        /// JSON at 100, so an ellipse's settings (and the keys hashed from them) are as before there was one.
        #[serde(default = "hundred", skip_serializing_if = "is_hundred")]
        roundness: f64,
    },
    /// Colour range: sampled OkLab colours (at most [`MAX_COLOR_RANGE_SAMPLES`]) with a refine amount 0..100.
    ColorRange {
        #[serde(deserialize_with = "de_color_range_samples")]
        samples: Vec<[f64; 3]>,
        refine: f64,
    },
    /// Luminance range (0..1 bounds with feathered falloff 0..1).
    LuminanceRange {
        lo: f64,
        hi: f64,
        lo_feather: f64,
        hi_feather: f64,
    },
    /// Depth range: the parts of the photo between depths `lo` and `hi` (0 = nearest, 1 =
    /// farthest, as [`LensBlur`]'s depths over 100) with a feathered falloff 0..0.5. Needs the
    /// photo's depth (its own, or Lens Blur's estimated [`LensBlur::depth`]); selects nothing without.
    DepthRange {
        lo: f64,
        hi: f64,
        feather: f64,
    },
    /// AI / automatic selections, evaluated by a segmenter.
    Subject,
    Sky,
    Background,
    /// One object picked by clicks (SAM 3 point prompts): `hint` holds the clicks that include,
    /// `exclude` the ones that exclude; `seg` the segmentation computed from them.
    Object {
        hint: Vec<Point>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exclude: Vec<Point>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seg: Option<crate::SegMask>,
        /// Zoomed-in passes over parts of the image (higher resolution than `seg`), used
        /// inside their rectangles.
        #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "crate::segmask::de_detail")]
        detail: Vec<crate::SegMask>,
        /// Edge −100..100: below 0 harder (a steeper transition), above 0 softer (feathered).
        #[serde(default, skip_serializing_if = "is_zero")]
        edge: f64,
        /// What a native frontend's people models selected (its People: parts of one person, or of everyone), kept
        /// so a paste can make the selection again on another photo. The core reads only `seg`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        people: Option<PeopleSource>,
    },
    /// Everything a description names ("sky", "the red car": SAM 3 concept prompts); `seg` is
    /// the segmentation computed for it.
    Prompt {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seg: Option<crate::SegMask>,
        #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "crate::segmask::de_detail")]
        detail: Vec<crate::SegMask>,
        /// Edge −100..100, as for `Object`.
        #[serde(default, skip_serializing_if = "is_zero")]
        edge: f64,
    },
    People {
        person: u32,
        parts: Vec<String>,
    },
    Landscape {
        class: String,
    },
}

/// The people an Object selection was made of ([`MaskShape::Object`]'s `people`): a frontend's own names for the
/// parts (`hair`, `face`…), at most [`PeopleSource::MAX_PARTS`], and the person, counted from the left (`None`: everyone).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeopleSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<u32>,
    pub parts: Vec<String>,
}

impl PeopleSource {
    pub const MAX_PARTS: usize = 32;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MaskComponent {
    /// A name given in the Masking panel (Rename); `None` shows the shape's kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub op: MaskOp,
    #[serde(default)]
    pub invert: bool,
    pub shape: MaskShape,
    /// A drawn part that follows the photo's depth ([`crate::depth_follow`]); `None`, and left out of the JSON, for the
    /// plain shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<crate::DepthFollow>,
}

impl MaskComponent {
    /// How it follows the photo's depth and the point it takes that depth at, when it does: a drawn shape with something
    /// on ([`crate::DepthFollow::active`]).
    pub fn follows(&self) -> Option<(crate::DepthFollow, Point)> {
        let d = self.depth.filter(|d| d.active() && crate::depth_follow::can_follow(&self.shape))?;
        let at = d.at.or_else(|| crate::mask_handles::pin(&self.shape))?;
        (at.x.is_finite() && at.y.is_finite()).then_some((d, at))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mask {
    pub id: u32,
    pub name: String,
    pub visible: bool,
    pub invert: bool,
    pub components: Vec<MaskComponent>,
    pub adjust: LocalAdjustments,
    /// Refine Edges 0..100: the mask's edges snap to the photo's (guided filter).
    #[serde(skip_serializing_if = "is_zero")]
    pub refine: f64,
    /// Shift Edge −100..100: the whole mask's edge moves out (it grows, above 0) or in (it shrinks, below 0), up to
    /// [`Mask::SHIFT_MAX`] of the long edge. After Refine Edges.
    #[serde(skip_serializing_if = "is_zero")]
    pub shift: f64,
    /// Feather 0..100: the whole mask's edges soften (a blur of up to [`Mask::FEATHER_MAX`] of the long edge). After
    /// Shift Edge.
    #[serde(skip_serializing_if = "is_zero")]
    pub feather: f64,
    /// Where its coordinates (gradients, brush strokes, AI selections) live: `true`, on the photo as
    /// shot (user orientation, before lens corrections, Upright and Transform), so the mask stays
    /// on the same content whatever those do; `false`, a mask from before that, on the corrected
    /// frame. Read as `false` when absent; [`Mask::default`] (every new mask) is `true`, and an
    /// edit converts an old one (`lightcraft_pipeline::mask_space::attach`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub on_photo: bool,
    /// On a clip, the mask follows what is under it from frame to frame: a native frontend tracks that area through
    /// the clip and moves the mask's gradients and strokes with it (an AI selection follows its subject on a clip
    /// whether or not this is set). Nothing on a photo, and nothing the core's own renderer draws.
    #[serde(default, skip_serializing_if = "is_false")]
    pub follow: bool,
}

impl Mask {
    /// How far Shift Edge at ±100 moves the edge, as a fraction of the output's long edge.
    pub const SHIFT_MAX: f64 = 0.03;
    /// The blur (Gaussian sigma) of Feather at 100, as a fraction of the output's long edge.
    pub const FEATHER_MAX: f64 = 0.04;

    /// Whether the mask's alpha is worked on as a whole after its parts are combined (Refine Edges, Shift Edge,
    /// Feather): a pass over the whole plane that only the CPU renderer has.
    pub fn edits_edges(&self) -> bool {
        self.refine > 0.0 || self.shift != 0.0 || self.feather > 0.0
    }

    /// Whether the mask selects the inverse of its first part (what Invert Mask shows): that part inverted, or, on a
    /// mask that carries the mask-level flag, not.
    pub fn inverted(&self) -> bool {
        self.invert != self.components.first().is_some_and(|c| c.invert)
    }

    /// Invert Mask: what the mask selects turns inside out in its parts, so a part added or painted later adds to or
    /// takes from what the photo shows (as in Lightroom), not the area before the inversion. A mask that carries the
    /// mask-level flag (or has no parts) drops it instead.
    pub fn invert_visible(&mut self) {
        if self.invert || self.components.is_empty() {
            self.invert = !self.invert;
        } else {
            self.invert_parts();
        }
    }

    /// The mask-level invert flag moved into the parts, the mask showing the same: before a part is added or painted
    /// into, so the new part acts on what the photo shows.
    pub fn fold_invert(&mut self) {
        if self.invert && !self.components.is_empty() {
            self.invert = false;
            self.invert_parts();
        }
    }

    /// The parts rewritten to select the inverse (De Morgan): the first part inverts, a later Add becomes a Subtract
    /// and a Subtract an Add, an Intersect an Add of its inverse; exact on hard edges, close where soft parts overlap.
    /// Shift Edge changes sign (growing the inverse is shrinking the mask); Refine Edges and Feather are symmetric.
    fn invert_parts(&mut self) {
        for (k, c) in self.components.iter_mut().enumerate() {
            match (k, c.op) {
                (0, _) => c.invert = !c.invert,
                (_, MaskOp::Add) => c.op = MaskOp::Subtract,
                (_, MaskOp::Subtract) => c.op = MaskOp::Add,
                (_, MaskOp::Intersect) => {
                    c.op = MaskOp::Add;
                    c.invert = !c.invert;
                }
            }
        }
        self.shift = -self.shift;
    }
}

fn hundred() -> f64 {
    100.0
}

fn is_fifty(v: &f64) -> bool {
    *v == 50.0
}

fn is_default_style(v: &BlurStyle) -> bool {
    *v == BlurStyle::Gaussian
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl Default for Mask {
    fn default() -> Self {
        Self {
            id: 0,
            name: "Mask 1".into(),
            visible: true,
            invert: false,
            components: Vec::new(),
            adjust: LocalAdjustments::default(),
            refine: 0.0,
            shift: 0.0,
            feather: 0.0,
            on_photo: true,
            follow: false,
        }
    }
}

impl DevelopSettings {
    /// Calls `f` for every segmentation grid stored in these settings (the `seg` and `detail`
    /// of Object and Prompt mask shapes).
    pub fn visit_seg_masks(&self, f: &mut impl FnMut(&crate::SegMask)) {
        for mask in &self.masks {
            for component in &mask.components {
                visit_shape(&component.shape, f);
            }
        }
    }

    /// [`DevelopSettings::visit_seg_masks`] with mutable access (resolving references into a
    /// snapshot's grid table).
    pub fn visit_seg_masks_mut(&mut self, f: &mut impl FnMut(&mut crate::SegMask)) {
        for mask in &mut self.masks {
            for component in &mut mask.components {
                visit_shape_mut(&mut component.shape, f);
            }
        }
    }
}

impl DevelopSettings {
    /// Calls `f` with every large text a snapshot keeps once however many History steps hold it, and its reference into the
    /// snapshot's table: the segmentation grids of the masks, and the pictures and shapes of Deblur.
    pub fn visit_shared_data(&self, f: &mut impl FnMut(&std::sync::Arc<str>, Option<u32>)) {
        self.visit_seg_masks(&mut |m| f(&m.data, m.grid));
        for d in &self.deblur {
            if let Some(m) = &d.shape {
                f(&m.data, m.grid);
            }
            if let Some(p) = &d.fill {
                f(&p.data, p.grid);
            }
            if let Some(p) = &d.detail {
                f(&p.data, p.grid);
            }
        }
    }

    /// [`DevelopSettings::visit_shared_data`] with mutable access (resolving references into a snapshot's table).
    pub fn visit_shared_data_mut(&mut self, f: &mut impl FnMut(&mut std::sync::Arc<str>, &mut Option<u32>)) {
        self.visit_seg_masks_mut(&mut |m| f(&mut m.data, &mut m.grid));
        for d in &mut self.deblur {
            if let Some(m) = &mut d.shape {
                f(&mut m.data, &mut m.grid);
            }
            if let Some(p) = &mut d.fill {
                f(&mut p.data, &mut p.grid);
            }
            if let Some(p) = &mut d.detail {
                f(&mut p.data, &mut p.grid);
            }
        }
    }
}

fn visit_shape(shape: &MaskShape, f: &mut impl FnMut(&crate::SegMask)) {
    match shape {
        MaskShape::Object { seg, detail, .. } => {
            if let Some(seg) = seg {
                f(seg);
            }
            for d in detail {
                f(d);
            }
        }
        MaskShape::Prompt { seg, detail, .. } => {
            if let Some(seg) = seg {
                f(seg);
            }
            for d in detail {
                f(d);
            }
        }
        _ => {}
    }
}

fn visit_shape_mut(shape: &mut MaskShape, f: &mut impl FnMut(&mut crate::SegMask)) {
    match shape {
        MaskShape::Object { seg, detail, .. } => {
            if let Some(seg) = seg.as_mut() {
                f(seg);
            }
            for d in detail {
                f(d);
            }
        }
        MaskShape::Prompt { seg, detail, .. } => {
            if let Some(seg) = seg.as_mut() {
                f(seg);
            }
            for d in detail {
                f(d);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Heal / remove / red eye

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpotMode {
    #[default]
    Remove,
    Heal,
    Clone,
    /// Content-aware: the spot is rebuilt from patches of its surroundings (no single source).
    Fill,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Spot {
    pub mode: SpotMode,
    /// Target: a single point (circle spot) or a brushed path. Normalized coords.
    pub points: Vec<Point>,
    /// Radius as a fraction of the long edge.
    pub size: f64,
    pub feather: f64,
    pub opacity: f64,
    /// Source offset (normalized) from the target; None = auto (content-aware remove).
    pub source_offset: Option<Point>,
    /// AI Remove (Remove ▸ Generative AI): what the model painted under the stroke (Remove spots only). Without it a
    /// Remove spot is filled with texture from around it when it renders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fill: Option<crate::segmask::SpotFill>,
    /// Tap to Remove: the object that was tapped (a stored segmentation over its box) is the spot's area, in place of a
    /// stroke along `points`, which then hold the object's centre and the corners of its box (for its pin and the render
    /// window). `size` is how far past the object's edge the spot reaches. Spots with a shape belong to this photo and are
    /// left behind by Copy Settings.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<crate::segmask::SegMask>,
}

impl Default for Spot {
    fn default() -> Self {
        Self { mode: SpotMode::Remove, points: Vec::new(), size: 0.02, feather: 50.0, opacity: 100.0, source_offset: None, fill: None, shape: None }
    }
}

/// Most red eye / pet eye corrections a photo renders. Every output pixel goes through every eye, so render cost is
/// pixels x eyes; a sidecar, preset or agent with thousands could stall a render for hours (issue #2556).
pub const MAX_RED_EYES: usize = 64;

/// A red eye / pet eye correction: the user's ellipse (centre normalized, radii as fractions of
/// the long edge); the pupil inside it is found automatically.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RedEye {
    pub center: Point,
    pub rx: f64,
    pub ry: f64,
    /// 0..100 (50 = the detected pupil).
    pub pupil_size: f64,
    /// 0..100.
    pub darken: f64,
    pub pet: bool,
    /// Pet eye catchlight: offset of its centre from the pupil centre, in pupil radii.
    #[serde(default)]
    pub catchlight: Option<Point>,
}

impl Default for RedEye {
    fn default() -> Self {
        Self { center: Point::new(0.5, 0.5), rx: 0.02, ry: 0.015, pupil_size: 50.0, darken: 50.0, pet: false, catchlight: None }
    }
}

/// Lens Blur: a shallow depth of field made from the photo's depth (its own depth map, or one
/// estimated by the depth model and kept in [`LensBlur::depth`]). Depths are 0 (the nearest part
/// of the photo) to 100 (the farthest), linear in inverse distance, as blur grows in a lens.
/// Upstream LightCraft's fields (`focus_mask`, `transition`, `shape`, `area`: focus from a mask or a
/// fixed shape, without depth) are kept so its settings load and round-trip; its `focus_strokes` and
/// `blur_strokes` read into [`LensBlur::focus`] and [`LensBlur::blur`].
///
/// The fields added after the first four are left out of the JSON while at their defaults, so
/// settings saved before them (and the preview-cache keys hashed from them) don't change.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LensBlur {
    pub enabled: bool,
    /// Blur strength, 0–100.
    pub amount: f64,
    /// Depth of the middle of the range kept sharp, 0–100.
    pub focal_distance: f64,
    /// Width of the range kept sharp, 0–100.
    pub focal_range: f64,
    /// How much brighter out-of-focus highlights bloom, 0–100.
    #[serde(skip_serializing_if = "is_zero")]
    pub boost: f64,
    #[serde(skip_serializing_if = "Bokeh::is_default")]
    pub bokeh: Bokeh,
    /// The depth the model estimated, for a photo without depth data of its own. A picture of this
    /// photo, so copied and synced settings leave it behind ([`crate::extract_groups`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<crate::DepthMap>,
    /// Refine: strokes painted where the photo should be sharp: its depth there is pulled into the
    /// focal range. An erase stroke takes painting back.
    #[serde(skip_serializing_if = "Vec::is_empty", alias = "focus_strokes")]
    pub focus: Vec<BrushStroke>,
    /// Refine: strokes painted where the photo should be blurred: its depth there is pushed to the
    /// end of the range farthest from the focal range.
    #[serde(skip_serializing_if = "Vec::is_empty", alias = "blur_strokes")]
    pub blur: Vec<BrushStroke>,
    /// The id of the mask whose selection stays in focus (any mask, shown or hidden); `None`, or a
    /// mask that no longer exists: the photo's subject.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_mask: Option<u32>,
    /// How gradually the blur grows away from what is in focus, 0..100: 0 a sharp cut at the
    /// focus's edge, higher a longer ramp (a stand-in for depth until there is a depth map).
    /// Omitted at its default, so settings without it keep their JSON (and hash).
    #[serde(skip_serializing_if = "LensBlur::is_default_transition")]
    pub transition: f64,
    /// What stays in focus without a focus mask: the subject estimate, or a fixed shape in the
    /// middle of the framing. Omitted while automatic.
    #[serde(skip_serializing_if = "FocusShape::is_auto")]
    pub shape: FocusShape,
    /// Where a fixed shape sits and how large it is, once moved or resized on the photo; `None`:
    /// the shape's preset, in the middle of the crop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<FocusArea>,
}

/// A fixed focus shape on the photo: an upright ellipse.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FocusArea {
    /// Normalized (uncropped, oriented) photo coordinates, as mask shapes.
    pub center: Point,
    /// Half-width and half-height, in units of the photo's long edge.
    pub rx: f64,
    pub ry: f64,
}

impl FocusArea {
    /// Smallest and largest radius (long-edge units).
    pub const MIN_RADIUS: f64 = 0.02;
    pub const MAX_RADIUS: f64 = 1.0;

    /// Usable values: finite, the radii within range, the centre no farther than a photo's width
    /// outside it. A hostile value falls back to the middle and the default size.
    pub fn sanitized(self) -> FocusArea {
        let r = |v: f64, d: f64| if v.is_finite() { v.clamp(Self::MIN_RADIUS, Self::MAX_RADIUS) } else { d };
        let c = |v: f64| if v.is_finite() { v.clamp(-1.0, 2.0) } else { 0.5 };
        FocusArea { center: Point::new(c(self.center.x), c(self.center.y)), rx: r(self.rx, 0.22), ry: r(self.ry, 0.22) }
    }
}

impl LensBlur {
    /// The fixed focus shape in effect, if any: the moved / resized [`LensBlur::area`], else the
    /// shape's preset centred on `crop_center`. `None` for [`FocusShape::Auto`].
    pub fn focus_area(&self, crop_center: Point) -> Option<FocusArea> {
        let (rx, ry) = self.shape.radii()?;
        Some(self.area.unwrap_or(FocusArea { center: crop_center, rx, ry }).sanitized())
    }
}

/// The focus area [`LensBlur`] uses when no mask says what is in focus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FocusShape {
    /// A circle.
    Round,
    /// An oval lying down (landscape).
    Wide,
    /// An oval standing up (portrait).
    Tall,
    /// The photo's subject, estimated (person mattes, else a saliency heuristic). Also what a
    /// shape this build doesn't know reads as (so it is last: serde's `other`).
    #[default]
    #[serde(other)]
    Auto,
}

impl FocusShape {
    pub const ALL: [FocusShape; 4] = [FocusShape::Auto, FocusShape::Round, FocusShape::Wide, FocusShape::Tall];

    /// Whether this is the default (Auto: no fixed shape), for skipping it in the JSON.
    fn is_auto(&self) -> bool {
        *self == FocusShape::Auto
    }

    /// The fixed shape's half-width and half-height, in units of the photo's long edge; `None`
    /// for [`FocusShape::Auto`].
    pub fn radii(self) -> Option<(f64, f64)> {
        match self {
            FocusShape::Auto => None,
            FocusShape::Round => Some((0.22, 0.22)),
            FocusShape::Wide => Some((0.32, 0.17)),
            FocusShape::Tall => Some((0.17, 0.32)),
        }
    }

    /// The name shown on the shape's button (translated by the UI).
    pub fn label(self) -> &'static str {
        match self {
            FocusShape::Auto => "Auto",
            FocusShape::Round => "Round",
            FocusShape::Wide => "Horizontal",
            FocusShape::Tall => "Vertical",
        }
    }
}

impl LensBlur {
    /// [`LensBlur::transition`]'s default.
    pub const DEFAULT_TRANSITION: f64 = 50.0;

    /// Whether `v` is [`Self::DEFAULT_TRANSITION`], for skipping it in the JSON.
    fn is_default_transition(v: &f64) -> bool {
        *v == Self::DEFAULT_TRANSITION
    }
}

impl Default for LensBlur {
    /// Off, with the default Transition, round bokeh and everything else empty.
    fn default() -> Self {
        Self {
            enabled: false,
            amount: 0.0,
            focal_distance: 0.0,
            focal_range: 0.0,
            boost: 0.0,
            bokeh: Bokeh::Circle,
            depth: None,
            focus: Vec::new(),
            blur: Vec::new(),
            focus_mask: None,
            transition: Self::DEFAULT_TRANSITION,
            shape: FocusShape::Auto,
            area: None,
        }
    }
}

impl LensBlur {
    /// The settings Lens Blur starts with when it is first applied to a photo: focus on what the
    /// caller chose, a moderate blur with round bokeh.
    pub fn applied(focal_distance: f64) -> LensBlur {
        LensBlur {
            enabled: true,
            amount: 50.0,
            focal_distance: focal_distance.clamp(0.0, 100.0),
            focal_range: 15.0,
            boost: 50.0,
            ..LensBlur::default()
        }
    }

    /// Whether a render blurs anything (with depth to blur by).
    pub fn active(&self) -> bool {
        self.enabled && self.amount > 0.0
    }

    /// The sharp range, `[near, far]` depths (0–100).
    pub fn focus_bounds(&self) -> [f64; 2] {
        let (c, r) = (self.focal_distance.clamp(0.0, 100.0), self.focal_range.clamp(0.0, 100.0) / 2.0);
        [(c - r).max(0.0), (c + r).min(100.0)]
    }
}

/// The shape out-of-focus highlights take (the lens's aperture).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Bokeh {
    /// A round aperture: even discs.
    #[default]
    Circle,
    /// Discs with bright rims, like soap bubbles (an over-corrected lens).
    Bubble,
    /// A five-bladed aperture: pentagons.
    Blade5,
    /// A mirror lens: rings with a dark centre.
    Ring,
    /// Discs clipped toward the frame's edges (optical vignetting), cat's-eye shaped there.
    CatEye,
}

impl Bokeh {
    pub const ALL: [Bokeh; 5] = [Bokeh::Circle, Bokeh::Bubble, Bokeh::Blade5, Bokeh::Ring, Bokeh::CatEye];

    fn is_default(&self) -> bool {
        *self == Bokeh::Circle
    }

    /// Stable name (commands, JSON).
    pub fn name(self) -> &'static str {
        match self {
            Bokeh::Circle => "circle",
            Bokeh::Bubble => "bubble",
            Bokeh::Blade5 => "blade5",
            Bokeh::Ring => "ring",
            Bokeh::CatEye => "catEye",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Bokeh::Circle => "Circle",
            Bokeh::Bubble => "Bubble",
            Bokeh::Blade5 => "5-Blade",
            Bokeh::Ring => "Ring",
            Bokeh::CatEye => "Cat Eye",
        }
    }

    pub fn parse(s: &str) -> Option<Bokeh> {
        Bokeh::ALL.into_iter().find(|b| b.name() == s)
    }
}

/// Relight: a light added to the photo's scene and placed in it by the photo's depth (its own depth
/// map, or the estimate Lens Blur keeps in [`LensBlur::depth`]). The surface the depth describes is
/// lit by a point light: shapes turned toward it brighten, those turned away and those in the shadow
/// another part of the scene casts keep the photo's own light, scaled by Ambient.
///
/// The light's place is in normalized image coordinates, as masks and spots use (it may be past the
/// frame's edges, for a light off to one side), and its distance runs from the back of the scene (0)
/// through its nearest part (50) to well in front of it (100). Left out of the JSON while it is the
/// default, so settings without it keep their JSON and `hash64` (and every cached preview stays valid).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Relight {
    pub enabled: bool,
    /// Where the light is, across (0 the left edge, 1 the right) and down (0 the top, 1 the bottom).
    pub x: f64,
    pub y: f64,
    /// How far in front of the scene the light is, 0–100 (0 at its back, 50 at its nearest part, 100 far out in
    /// front of it).
    pub distance: f64,
    /// How bright the light is, 0–100.
    pub brightness: f64,
    /// How far the light reaches before it fades, 0–100.
    pub spread: f64,
    /// How the light wraps around shapes and how soft the shadows' edges are, 0–100.
    pub softness: f64,
    /// How dark the shadows the light casts are, 0–100.
    pub shadows: f64,
    /// Glossy highlights where a surface reflects the light toward the camera, 0–100.
    pub shine: f64,
    /// How strongly the depth's shapes turn toward or away from the light, 0–100 (0: flat).
    pub surface: f64,
    /// How much of the photo's own light is kept, 0–100 (100: all of it, the new light only adds).
    pub ambient: f64,
    /// The light's colour, display-encoded sRGB 0–1 (white by default).
    pub color: [f64; 3],
    /// The depths the light reaches, 0 (the nearest part of the photo) to 100 (the farthest), as Lens Blur's: what lies
    /// nearer than `near` or farther than `far` keeps the photo's own light (a soft edge past each end). Left out of the
    /// JSON while they span the whole scene, so settings saved before them keep their JSON.
    #[serde(skip_serializing_if = "is_zero")]
    pub near: f64,
    #[serde(skip_serializing_if = "is_hundred")]
    pub far: f64,
    /// The surface model's normals for this photo (Estimate Surface), which shade it in place of the
    /// depth's slope: a picture of this photo, so copies leave it behind, and Reset keeps it. Lighting
    /// still casts its shadows through the depth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normals: Option<crate::NormalMap>,
    /// How much the surface's material shapes the light, 0–100: 0 treats every surface alike (Relight as it was); more
    /// lets metal and glass keep a sharp, tinted highlight, cloth and skin a broad faint one, and sky no light at all,
    /// by the photo's [`Relight::material`]. Left out of the JSON at 0.
    #[serde(skip_serializing_if = "is_zero")]
    pub materials: f64,
    /// What each part of this photo is made of (the material model's answer, [`crate::MaterialMap`]): a picture of this
    /// photo, so copies leave it behind, and Reset keeps it. Nothing changes while Materials is 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub material: Option<crate::MaterialMap>,
}

impl Default for Relight {
    fn default() -> Self {
        Self {
            enabled: false,
            x: 0.3,
            y: 0.25,
            distance: 70.0,
            brightness: 50.0,
            spread: 50.0,
            softness: 30.0,
            shadows: 60.0,
            shine: 0.0,
            surface: 50.0,
            ambient: 60.0,
            color: [1.0, 1.0, 1.0],
            near: 0.0,
            far: 100.0,
            normals: None,
            materials: 0.0,
            material: None,
        }
    }
}

fn is_hundred(v: &f64) -> bool {
    *v == 100.0
}

impl Relight {
    /// Whether these are the default settings (off, nothing changed).
    pub fn is_default(&self) -> bool {
        *self == Relight::default()
    }

    /// Whether a render lights anything (with depth to light by).
    pub fn active(&self) -> bool {
        self.enabled && (self.brightness > 0.0 || self.ambient < 100.0)
    }
}

/// Flash: the look of a photo taken with a xenon flash on the camera, made from the photo's depth (its own depth map,
/// or the estimate Lens Blur keeps in [`LensBlur::depth`]). The flash lights what is near the lens and dies off with
/// the inverse square of the distance, so the background goes dark; surfaces facing the lens glint, the beam is
/// brightest in the middle, a hard shadow falls behind the subject, and the unlit part keeps the room's colour.
/// Every number is a slider (0 to 100 unless said), so a preset is a set of them. Left out of the JSON while it is
/// the default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Flash {
    pub enabled: bool,
    /// How hard the flash lights its subject (50: as the photo was lit, 100: twice that).
    pub power: f64,
    /// How fast the flash dies with distance: how deep the scene is, in flash distances.
    pub falloff: f64,
    /// How much of the photo's own light survives where the flash does not reach (100: all of it).
    pub ambient: f64,
    /// The colour of the part the flash does not reach, -100 (cooler) to 100 (warmer, as tungsten).
    pub tint: f64,
    /// The flash's colour temperature, in kelvin, against the photo's own white balance.
    pub temp: f64,
    /// How much the beam falls off toward the corners.
    pub hotspot: f64,
    /// How strongly the depth's slope turns surfaces away from the lens.
    pub surface: f64,
    /// How dark the flash's cast shadow is.
    pub shadow: f64,
    /// How far the flash is from the lens: the size of the shadow's offset.
    pub offset: f64,
    /// Where around the lens the flash sits, in degrees (0 to the right, 90 above).
    pub angle: f64,
    /// Glints where a surface faces the lens.
    pub gloss: f64,
    /// From a soft shoulder (0) to a hard clip (100) in the highlights.
    pub clip: f64,
    /// The S curve after the flash.
    pub contrast: f64,
    /// How much lamps, windows and screens keep their own light.
    pub emit: f64,
    /// Noise in the part the flash does not reach.
    pub grain: f64,
    /// How much of the shade the photo's own light left on what the flash lights is lifted: a flash is a fill, so a well lit person has none on the face.
    pub fill: f64,
    /// The depths the flash reaches, 0 (the nearest part of the photo) to 100 (the farthest), as Lens Blur's. Left out
    /// of the JSON while they span the whole scene.
    #[serde(skip_serializing_if = "is_zero")]
    pub near: f64,
    #[serde(skip_serializing_if = "is_hundred")]
    pub far: f64,
    /// The nearness (0 farthest, 1 nearest) the flash is exposed for; `None`: the near part of the middle of the frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<f64>,
}

impl Default for Flash {
    fn default() -> Self {
        Self {
            enabled: false,
            power: 50.0,
            falloff: 55.0,
            ambient: 47.0,
            tint: 20.0,
            temp: 5600.0,
            hotspot: 35.0,
            surface: 50.0,
            shadow: 50.0,
            offset: 35.0,
            angle: 35.0,
            gloss: 10.0,
            clip: 30.0,
            contrast: 25.0,
            emit: 20.0,
            grain: 20.0,
            fill: 70.0,
            near: 0.0,
            far: 100.0,
            subject: None,
        }
    }
}

impl Flash {
    /// Whether these are the default settings (off, nothing changed).
    pub fn is_default(&self) -> bool {
        *self == Flash::default()
    }

    /// Whether a render flashes anything (with depth to work from).
    pub fn active(&self) -> bool {
        self.enabled && (self.power > 0.0 || self.ambient < 100.0)
    }

    /// The presets of the panel's chips: every slider set at once (the depth range and the subject stay).
    pub const PRESETS: [(&'static str, &'static str); 3] = [("fill", "Fill flash"), ("direct", "Direct flash"), ("night", "Night out")];

    /// `name`'s sliders laid over `self`; `false` when there is no such preset.
    pub fn apply_preset(&mut self, name: &str) -> bool {
        let base = Flash { enabled: self.enabled, near: self.near, far: self.far, subject: self.subject, ..Flash::default() };
        *self = match name {
            "direct" => base,
            "fill" => Flash {
                ambient: 78.0,
                falloff: 35.0,
                hotspot: 15.0,
                shadow: 25.0,
                offset: 25.0,
                gloss: 5.0,
                contrast: 15.0,
                clip: 10.0,
                tint: 10.0,
                emit: 60.0,
                grain: 0.0,
                fill: 85.0,
                ..base
            },
            "night" => Flash {
                power: 60.0,
                ambient: 27.0,
                falloff: 62.0,
                hotspot: 60.0,
                shadow: 70.0,
                offset: 60.0,
                gloss: 35.0,
                contrast: 45.0,
                clip: 70.0,
                tint: 45.0,
                emit: 0.0,
                grain: 45.0,
                fill: 35.0,
                ..base
            },
            _ => return false,
        };
        true
    }
}

/// Colorize: the colours a model (DDColor, run by the frontend) gave a black-and-white photo, laid over it. Each pixel
/// keeps its lightness and takes the colour [`Self::map`] has there at that lightness, as a gain on the white-balanced
/// picture, so White Balance, a print's tone and every colour control after it still act on the result. Left out of the
/// JSON while it is the default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Colorize {
    pub enabled: bool,
    /// How much of the model's colour is laid over the photo, 0–100.
    pub amount: f64,
    /// Neutral Highlights, 0–100: how far the model's colour is held back toward white (100: whites stay white).
    pub highlights: f64,
    /// Neutral Shadows, 0–100: the same toward black.
    pub shadows: f64,
    /// The model that made [`Self::map`] (`ddcolor-tiny`, `ddcolor-large`), for the panel to say.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// The model's colours for this photo; nothing is drawn without them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map: Option<crate::ChromaMap>,
    /// What the colours are laid over: the photo as it is, or its black-and-white version.
    #[serde(skip_serializing_if = "ColorizeBase::is_default")]
    pub base: ColorizeBase,
}

/// What Colorize's colours are laid over. A scan of a black-and-white print is seldom purely grey: `Color` keeps the
/// tint it has (the colours scale with it), `Bw` takes it off first (each pixel is its luminance, by Amount).
/// Either way the black-and-white treatment is not applied to a colorized photo (it would take the colours back off).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorizeBase {
    #[default]
    Color,
    Bw,
}

impl ColorizeBase {
    pub fn is_default(&self) -> bool {
        *self == ColorizeBase::default()
    }
}

impl Default for Colorize {
    fn default() -> Self {
        Self {
            enabled: false,
            amount: 100.0,
            highlights: Self::HIGHLIGHTS,
            shadows: Self::SHADOWS,
            model: String::new(),
            map: None,
            base: ColorizeBase::Color,
        }
    }
}

impl Colorize {
    /// The default Neutral Highlights and Neutral Shadows: chosen on 126 photos made grey and coloured again
    /// (`docs/colorize.md`), where they take the tint off whites and blacks without thinning the colour of the rest.
    pub const HIGHLIGHTS: f64 = 70.0;
    pub const SHADOWS: f64 = 40.0;

    /// Whether these are the default settings (off, no colours stored).
    pub fn is_default(&self) -> bool {
        *self == Colorize::default()
    }

    /// Whether a render colours anything.
    pub fn active(&self) -> bool {
        self.enabled && self.amount > 0.0 && self.map.is_some()
    }
}

/// Negative conversion (`docs/negative-conversion.md`): a scan or a camera photo of film turned into a positive, first of
/// all in the scene-linear picture, so White Balance, Exposure and every tool after it work forwards on the positive.
/// Each channel is divided by the film base (the clear film's own colour, the orange mask of a colour negative, as the
/// picture holds it), taken to density above the base, and mapped back to light between the two clip points:
/// `L = 10^(range · (d - high) / (high - low))`, white at `high`. [`NegativeKind::Slide`] only divides by the light.
/// The base, the clip points and the range are what the analysis found (`negative.auto`, by frame or by roll); the
/// sliders move from there. Left out of the JSON while it is the default.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Negative {
    pub enabled: bool,
    pub kind: NegativeKind,
    /// The film base (or a slide's light) per channel, in the picture's own linear light (Rec. 2020).
    pub base: [f64; 3],
    /// Per channel, the density above the base drawn as black: the shadows' (a negative is thin where the scene was dark).
    pub low: [f64; 3],
    /// Per channel, the density above the base drawn as white: the highlights'.
    pub high: [f64; 3],
    /// How many decades of scene light the positive spans between the clip points (the conversion's base contrast).
    pub range: f64,
    /// Contrast of the conversion, -100–100: the range times 2^(contrast / 100).
    pub contrast: f64,
    /// Shadow clip point, -100–100: positive moves black up the shadows (deeper blacks), negative lifts them.
    pub black: f64,
    /// Highlight clip point, -100–100: positive brings white down the highlights (brighter), negative holds them back.
    pub white: f64,
    /// Colour filtration as on an enlarger's head, in CC (1 CC = 0.01 density), -50–50, each toward the second
    /// colour: Cyan to Red, Magenta to Green, Yellow to Blue. Brightness is kept.
    pub cyan_red: f64,
    pub magenta_green: f64,
    pub yellow_blue: f64,
}

/// What [`Negative`] converts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NegativeKind {
    /// A colour negative: each channel on its own.
    #[default]
    Color,
    /// A black-and-white negative: one density, from the base-divided luminance; the positive is grey.
    Bw,
    /// A slide (positive film): only the light's colour is taken out.
    Slide,
}

impl Default for Negative {
    fn default() -> Self {
        Self {
            enabled: false,
            kind: NegativeKind::Color,
            base: [1.0; 3],
            low: [0.05; 3],
            high: [1.2; 3],
            range: 2.0,
            contrast: 0.0,
            black: 0.0,
            white: 0.0,
            cyan_red: 0.0,
            magenta_green: 0.0,
            yellow_blue: 0.0,
        }
    }
}

impl Negative {
    /// Whether these are the default settings (off, nothing analysed).
    pub fn is_default(&self) -> bool {
        *self == Negative::default()
    }
}

/// The colours a [`DepthLook`] draws depth in, from the farthest part of the photo to the nearest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum DepthPalette {
    /// Black far away to white near by: the classic depth map.
    #[default]
    Gray,
    /// Black through violet, red and orange to a pale yellow.
    Thermal,
    /// Deep navy through teal to a pale mint.
    Ocean,
    /// Blue, cyan, green, yellow, orange, red.
    Spectrum,
    /// Dusk violet through rose and orange to a warm cream.
    Sunset,
    /// The two colours of [`DepthLook::far_color`] and [`DepthLook::near_color`].
    Custom,
}

impl DepthPalette {
    pub const ALL: [DepthPalette; 6] =
        [DepthPalette::Gray, DepthPalette::Thermal, DepthPalette::Ocean, DepthPalette::Spectrum, DepthPalette::Sunset, DepthPalette::Custom];

    /// Stable name (commands, JSON).
    pub fn name(self) -> &'static str {
        match self {
            DepthPalette::Gray => "gray",
            DepthPalette::Thermal => "thermal",
            DepthPalette::Ocean => "ocean",
            DepthPalette::Spectrum => "spectrum",
            DepthPalette::Sunset => "sunset",
            DepthPalette::Custom => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DepthPalette::Gray => "Gray",
            DepthPalette::Thermal => "Thermal",
            DepthPalette::Ocean => "Ocean",
            DepthPalette::Spectrum => "Spectrum",
            DepthPalette::Sunset => "Sunset",
            DepthPalette::Custom => "Custom",
        }
    }

    pub fn parse(s: &str) -> Option<DepthPalette> {
        DepthPalette::ALL.into_iter().find(|p| p.name() == s)
    }

    /// The palette's colour stops, far to near, display-encoded sRGB, evenly spaced (original choices).
    /// `Custom` has none of its own: its two colours are the settings' (these are its placeholder).
    pub fn stops(self) -> &'static [[f32; 3]] {
        match self {
            DepthPalette::Gray | DepthPalette::Custom => &[[0.0, 0.0, 0.0], [1.0, 1.0, 1.0]],
            DepthPalette::Thermal => {
                &[[0.0, 0.0, 0.02], [0.25, 0.02, 0.45], [0.72, 0.1, 0.38], [0.97, 0.42, 0.06], [1.0, 0.82, 0.3], [1.0, 0.98, 0.86]]
            }
            DepthPalette::Ocean => &[[0.02, 0.03, 0.15], [0.0, 0.22, 0.45], [0.0, 0.52, 0.6], [0.35, 0.8, 0.72], [0.9, 0.99, 0.93]],
            DepthPalette::Spectrum => {
                &[[0.2, 0.2, 0.85], [0.1, 0.72, 0.92], [0.28, 0.82, 0.32], [0.98, 0.88, 0.18], [1.0, 0.5, 0.1], [0.86, 0.1, 0.16]]
            }
            DepthPalette::Sunset => &[[0.1, 0.05, 0.25], [0.42, 0.1, 0.5], [0.88, 0.3, 0.42], [1.0, 0.64, 0.34], [1.0, 0.92, 0.72]],
        }
    }
}

/// A palette name from a newer build is read as the default, not refused: one unknown name must not
/// make a photo's whole settings unreadable.
impl From<String> for DepthPalette {
    fn from(s: String) -> Self {
        DepthPalette::parse(&s).unwrap_or_default()
    }
}

impl From<DepthPalette> for String {
    fn from(p: DepthPalette) -> Self {
        p.name().to_string()
    }
}

/// Depth Map: the photo drawn as its depth (its own depth map, or the estimate Lens Blur keeps in
/// [`LensBlur::depth`]) in a palette's colours, in place of its pixels. It is drawn before the
/// tone, colour and effects tools, so they edit it as they edit any photo. Depths are 0 (the nearest
/// part of the photo) to 100 (the farthest), as Lens Blur's. Left out of the JSON while it is the
/// default.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DepthLook {
    pub enabled: bool,
    pub palette: DepthPalette,
    /// The colours of the nearest and the farthest depth of [`DepthPalette::Custom`], display-encoded sRGB 0–1.
    pub near_color: [f64; 3],
    pub far_color: [f64; 3],
    /// The depths the palette spans, 0–100: nearer than `near` is the near end's colour, farther than
    /// `far` the far end's.
    pub near: f64,
    pub far: f64,
    /// Bends how depth runs across the palette, −100–100: up gives more of the palette to the near
    /// depths, down to the far ones.
    pub curve: f64,
    /// Lines along equal depths, 0–100 (0: none; more lines as it rises).
    pub contours: f64,
    /// How much of the photo is replaced by its depth, 0–100.
    pub amount: f64,
    /// The palette runs the other way (its near colour far away).
    pub invert: bool,
}

impl Default for DepthLook {
    fn default() -> Self {
        Self {
            enabled: false,
            palette: DepthPalette::Gray,
            near_color: [1.0, 0.85, 0.55],
            far_color: [0.08, 0.1, 0.3],
            near: 0.0,
            far: 100.0,
            curve: 0.0,
            contours: 0.0,
            amount: 100.0,
            invert: false,
        }
    }
}

impl DepthLook {
    /// Whether these are the default settings (off, nothing changed).
    pub fn is_default(&self) -> bool {
        *self == DepthLook::default()
    }

    /// Whether a render draws depth (with depth to draw).
    pub fn active(&self) -> bool {
        self.enabled && self.amount > 0.0
    }
}

/// The model identity saved with a photo's denoise settings.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DenoiseModelPin {
    pub id: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Enhance {
    pub denoise: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denoise_on: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub denoise_model: Option<DenoiseModelPin>,
    pub raw_details: bool,
    pub super_resolution: bool,
}

impl Enhance {
    /// The smallest Denoise amount that shows as more than 0 (the Amount control shows whole points). A smaller one is
    /// off too, so an export never asks for a denoise the screen shows as none.
    pub const DENOISE_SHOWN: f64 = 0.5;

    pub fn denoise_enabled(&self) -> bool {
        self.denoise_on.unwrap_or(self.denoise >= Self::DENOISE_SHOWN)
    }

    /// Remember the model when denoise is enabled, or when a disabled switch retains a positive amount.
    pub fn needs_denoise_model(&self) -> bool {
        self.denoise_model.is_none() && (self.denoise_enabled() || self.denoise > 0.0)
    }
}

/// HDR editing. When enabled, an HDR render ([`Hdr::peak`]) keeps highlights above SDR white (1.0)
/// up to `2^max_ev`; every SDR render (previews on SDR displays, 8/16-bit exports and a gain map's
/// base image) uses the SDR rendition ([`DevelopSettings::sdr_rendition`]): the same edit with the
/// `sdr_*` offsets applied.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hdr {
    pub enabled: bool,
    /// Headroom limit: stops above SDR white the HDR render may reach.
    pub max_ev: f64,
    /// SDR rendition offsets (−100..100): brightness (±1 EV), then added to the matching sliders.
    pub sdr_brightness: f64,
    pub sdr_contrast: f64,
    pub sdr_highlights: f64,
    pub sdr_shadows: f64,
    pub sdr_whites: f64,
    pub sdr_clarity: f64,
    /// SDR to HDR (0..100): how far an HDR render lifts the highlights of a photo that has no HDR data of its own (a
    /// JPEG, PNG or HEIC without a gain map) above SDR white ([`Hdr::expand_gain`]). Raws and files with a gain map
    /// have real highlights and ignore it. Not written while 0, so HDR edits made before it keep their JSON and
    /// `hash64`.
    #[serde(skip_serializing_if = "is_zero")]
    pub expand: f64,
}

impl Default for Hdr {
    fn default() -> Self {
        Self {
            enabled: false,
            max_ev: Hdr::DEFAULT_MAX_EV,
            sdr_brightness: 0.0,
            sdr_contrast: 0.0,
            sdr_highlights: 0.0,
            sdr_shadows: 0.0,
            sdr_whites: 0.0,
            sdr_clarity: 0.0,
            expand: 0.0,
        }
    }
}

impl Hdr {
    pub const DEFAULT_MAX_EV: f64 = 3.0;
    pub const MAX_EV_LIMIT: f64 = 5.0;
    /// Stops SDR to HDR lifts SDR white by at its full amount (100); the headroom limit still holds the render.
    pub const EXPAND_MAX_EV: f32 = 3.0;
    /// Where SDR to HDR starts lifting, on a 2.2 curve of linear luminance (about a quarter of SDR white).
    const EXPAND_KNEE: f32 = 0.55;

    /// SDR to HDR's amount, 0 to 1: 0 when HDR is off or the stored amount is not a number.
    pub fn expand_amount(&self) -> f32 {
        if !self.enabled || !self.expand.is_finite() {
            return 0.0;
        }
        (self.expand.clamp(0.0, 100.0) / 100.0) as f32
    }

    /// The gain SDR to HDR gives a pixel of linear luminance `y` (SDR white = 1) of a display-referred picture: 1
    /// through the shadows and midtones, then rising in stops with the square of how far the pixel is into the top of
    /// the range (on a 2.2 curve, from 0.55), to `EXPAND_MAX_EV` times the amount at white, so the
    /// brightest parts gain the most and the picture stays monotone. 1 at an amount of 0 and for a `y` that is not a
    /// positive number. A native (non-Rust) renderer draws the same formula.
    pub fn expand_gain(&self, y: f32) -> f32 {
        let amount = self.expand_amount();
        if amount <= 0.0 || y.is_nan() || y <= 0.0 {
            return 1.0;
        }
        let p = y.min(1.0).powf(1.0 / 2.2);
        let t = ((p - Self::EXPAND_KNEE) / (1.0 - Self::EXPAND_KNEE)).clamp(0.0, 1.0);
        (Self::EXPAND_MAX_EV * amount * t * t).exp2()
    }

    /// Whether these are the default HDR settings (HDR off, nothing changed).
    pub fn is_default(&self) -> bool {
        *self == Hdr::default()
    }

    /// Peak linear value of an HDR render relative to SDR white (1.0 when HDR is off). A non-finite headroom
    /// (a damaged file or argument) falls back to the default, so the peak is always finite and at least 1.
    pub fn peak(&self) -> f32 {
        if !self.enabled {
            return 1.0;
        }
        let ev = if self.max_ev.is_finite() { self.max_ev } else { Hdr::DEFAULT_MAX_EV };
        (ev.clamp(0.0, Hdr::MAX_EV_LIMIT) as f32).exp2()
    }
}

impl DevelopSettings {
    /// These settings with profile `id` (at full amount when it is another profile): what a profile
    /// browser's thumbnail shows.
    pub fn with_profile(&self, id: &str) -> DevelopSettings {
        let mut s = self.clone();
        if s.profile.id != id {
            s.profile.id = id.to_string();
            s.profile.amount = 100.0;
        }
        s
    }

    /// The settings an SDR render uses: unchanged when HDR is off; otherwise HDR off and the
    /// SDR rendition offsets applied to exposure, contrast, highlights, shadows, whites, clarity.
    pub fn sdr_rendition(&self) -> std::borrow::Cow<'_, DevelopSettings> {
        if !self.hdr.enabled {
            return std::borrow::Cow::Borrowed(self);
        }
        let h = self.hdr;
        let mut s = self.clone();
        s.hdr.enabled = false;
        let add = |v: f64, d: f64| (v + d).clamp(-100.0, 100.0);
        s.light.exposure = (s.light.exposure + h.sdr_brightness / 100.0).clamp(-5.0, 5.0);
        s.light.contrast = add(s.light.contrast, h.sdr_contrast);
        s.light.highlights = add(s.light.highlights, h.sdr_highlights);
        s.light.shadows = add(s.light.shadows, h.sdr_shadows);
        s.light.whites = add(s.light.whites, h.sdr_whites);
        s.effects.clarity = add(s.effects.clarity, h.sdr_clarity);
        std::borrow::Cow::Owned(s)
    }
}
