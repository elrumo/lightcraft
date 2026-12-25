//! Estimate the starting look of a raw without a camera colour matrix (Sony ARW, Nikon NEF, Panasonic
//! RW2, Fujifilm RAF, Canon CR2/CR3, Pentax PEF, Samsung SRW, Olympus ORF) from its own JPEG. Colour and luminance are fitted separately; the JPEG supplies correspondences only,
//! never output pixels or a replacement for RAW editing.
//! A global matrix can't follow the camera's hue-dependent rendering (the best matrix rendered a
//! lime shirt olive that the camera kept lime): a hue/saturation table fitted to the residuals
//! (applied like a DNG `ProfileHueSatMap`) corrects that when it also improves the held-out pixels.
use lightcraft_color::{D50, D65, Mat3, REC2020, Xy, bradford, luminance_2020};
use lightcraft_pipeline::CameraMatch;
use lightcraft_pipeline::tone::{CHROMA_N, CameraTone, ToneMap};
use lightcraft_raster::{
    Rgb32f,
    resample::{Filter, fit, resize},
};
use lightcraft_raw::{
    ColorData, RawFormat, RawImage,
    color::CameraTransform,
    profile::{HsvTable, ProfileLook, ToneCurve},
};

mod colour;
mod hue_sat;
mod kept;
mod look_fit;
mod mono;
mod pairs;
pub(crate) use pairs::plausible_matrix;
mod proxy;
mod tone;

#[cfg(test)]
pub(crate) use colour::{PROFILE_PROXY, dng_colour, dng_tone_eligible};
#[cfg(test)]
use colour::{PROXY, starting_colour_at, starting_colour_with};
pub(crate) use colour::{
    camera_matched, correspondence_correction, dng_tone_curve, file_local_look, previewless_tone, starting_colour, starting_colour_at_file_gain,
    starting_colour_tags, with_starting_colour,
};
pub(crate) use hue_sat::HueSat;
#[cfg(test)]
use hue_sat::{MIN_LUMINANCE_KEPT, NO_LUMINANCE_KEPT, fit_hue_sat, hue_saturation, restore_weight};
pub(crate) use kept::with_kept_look;
#[cfg(test)]
pub(crate) use look_fit::fit_preview;
#[cfg(test)]
use look_fit::{
    FIT_PREVIEW_MAX_PIXELS, ProxyFrame, at_most, camera_vignetting_amount, clips_more, correct_vignetting, fit_dng_tone, fit_look, fit_look_with,
    fit_preview_with, measured_colour, sony_dro_off_tone, vignetting_gains, with_dro_off_tone, with_pooled_tone, with_profile_colour,
    without_clipped,
};
pub(crate) use look_fit::{fit_neutral, neutral_pairs};
#[cfg(test)]
use mono::{fit_dark_tone, fit_tone_only, monochrome, monochrome_look, to_prophoto};
#[cfg(test)]
use pairs::{
    Attempt, Pairs, TONE_FITS, ToneExtras, collect_pairs, colour_pair, displayed, fit_attempt, fit_pairs, fit_pairs_ordered, fit_pairs_with,
    fit_partial, fit_partial_on, fit_partial_with, fit_tone_choices, fit_tone_with_shadows, jpeg_clipped, luma, rank_correlation_ties,
    search_ordered,
};
#[cfg(test)]
pub(crate) use proxy::LensGeometry;
#[cfg(test)]
use proxy::{
    Cr3Framing, MIN_PREVIEW_FRACTION, THIN_TOLERANCE, alignment, estimate_cr3_framing, extend_tone, into_lens_geometry, proxies, reference_at,
    samples_from_proxies, sensor_proxy, structure_agrees,
};
pub(crate) use proxy::{colour_key, decode_fits, fit_profile, fit_profile_tone, forget_fits, lens_geometry, profile_samples};
#[cfg(test)]
pub(crate) use proxy::{jpeg_vignetting, sharing_proxies};
#[cfg(test)]
use tone::{HighlightCheck, ToneFit, fit_tone, fit_tone_conditional, highlights};

/// The version of the camera-look fit: how a raw's colour matrix, hue/saturation table and tone
/// and chroma curves are chosen. Smart previews record it in their header (`look_version`), because
/// they keep the curve and the colour the fit produced; one written by an older version is rebuilt
/// from its original when that is online, and kept as it is while it is offline.
///
/// **Bump this whenever a change makes the fit give a different result for the same file** (the
/// fit, its gates, the fallbacks, the camera profiles' effect on it). Do not bump it for changes
/// that leave the fitted look alone. `RENDER_CACHE_VERSION` covers renders; this covers proxies.
///
/// 1: the fit as of #499's follow-up; 2: Sony DRO (tone curve lowered to Sony's curve without DRO)
/// and the ILCE-7CR profile (#528, #583, #568, #616); 3: the camera JPEG read in the colour space the raw's EXIF
/// states, for every make (#778).
/// 4: a tone curve from black-and-white camera JPEGs (#577).
/// 5: dark JPEG luminance pairs for the camera toe (#1307).
/// 6: the ILCA-99M2 profile.
/// 7: the sensor proxy follows the file's lens warp when the camera JPEG is lens-corrected.
/// 8: the bundled NIKON Z 6_2 profile.
/// 9: the bundled NIKON Z 8 and NIKON D5300 profiles.
/// 10: a DNG `ProfileToneCurve` carries the chroma of a per-channel curve (`files::dng_tone_curve`); from this
/// version every raw's proxy, DNGs too, goes stale on a bump.
/// 11: a CR3 of a model with measured matrices starts from the neutral look, not a fit to its camera JPEG.
/// 12: the EOS R6's neutral look adds its hue/saturation table (`camera_profiles::NEUTRAL_BUNDLED`).
/// 13: that table refitted with pooled pairs in a fixed order (`camera_profiles::in_order`).
/// 14: such a CR3's proxy also carries the look fitted to its camera JPEG (the Camera Matching profile).
/// 15: a CR3's look is fitted to the sensor with the vignetting correction its camera applied to the JPEG
/// (`jpeg_vignetting`, which the render applies too).
/// 16: the median Canon tone for a CR3 without an embedded JPEG (`previewless_tone`).
/// 17: the neutral tone refitted on frames with that vignetting correction ([`NEUTRAL_TONE`]), the EOS R6 table with it.
/// 18: a DNG with a look table and a 1024 px (Lightroom) preview gets its tone fitted too (upstream's look version 10).
/// 19: upstream's look versions 11 and 12: tone curves of low-contrast scenes (range limit 1.2, with the bright-area
/// check for curves under 1.5, #699); a tone-only fallback for near-black scenes with too few colour pairs (#1587); DNG
/// tone fitting uses a lens-corrected proxy when the file carries lens opcodes; validated A7CR distortion, including
/// the lens data stored with each smart preview.
/// 20: a raw whose camera JPEG gives no look starts from its camera's typical colour and a neutral tone at its maker's
/// exposure ([`typical_look`]), not from camera RGB as sRGB with the default tone.
/// 21: a raw whose look is fitted to its camera JPEG starts from that look coloured as Lightroom's camera-matching
/// profiles show it (`hue_sat::lightroom_chroma`), and keeps the fit itself for the Camera Matching profile.
/// 22: an Apple ProRAW (a DNG with a gain table map) gets the Camera Matching profile from its own preview's colour
/// (`look_fit::preview_colour_match`).
/// 23: the chroma curve fitted to the camera JPEG by least squares through its own interpolation, on pixels chosen and
/// weighed by the JPEG's chroma as well as the prediction's, down to display luminance 0.004 (`hue_sat::fit_chroma`).
/// 24: upstream's look version 13: tone curves no steeper than a log-log slope of 4 between knots (#1904); the Canon
/// CR3/CR2 camera JPEG read in the colour space of the Canon maker note (#2654); the sensor proxy of every per-file fit
/// gets the embedded vignetting correction the render applies (Fujifilm RAF; other makes with a lens database), at the
/// position a lens warp samples; the warped candidate's alignment leaves out the pixels outside the sensor.
/// 25: upstream's look version 14: bundled camera profiles also match the Nikon model spellings that differ in case,
/// spacing or the Z8 alias, so previews made without the profile are rebuilt.
/// 26: the Olympus E-1's and Nikon D70's neutral look adds a hue/saturation table, exposure and contrast fitted to
/// Lightroom's default export (`camera_profiles::NEUTRAL_BUNDLED`).
/// 27: the EOS RP's neutral look gets its own table, exposure and contrast the same way.
/// 28: not used, so that a proxy of upstream's look version 28 (below) is not taken for one of this fork's.
/// 29: upstream's look versions 15 to 28: a photo no look fits keeps its camera profile's colour instead of the neutral
/// fallback; a camera profile's pooled tone curve continues a photo's own past what its JPEG showed, only for a look
/// with the profile's colour, and keeps it as it was where its JPEG taught it (`thinned_knots`); a lens database's
/// vignetting correction reaches the sensor proxy only in the share the camera JPEG shows (`camera_vignetting_amount`,
/// ranked within chromaticity classes), not whole, for a DNG's tone fit too, and a CR3 proxy gets the gain where its
/// framed pixels come from; geometry-gated external lens and camera framing for JPEG calibration correspondences; a
/// fitted matrix whose rows aren't led by their own channel is refused (#3973).
/// 30 to 38: not used, so that a proxy of upstream's look versions 30 to 38 is not taken for one of this fork's.
/// 39: upstream's look versions 29 to 38: resolved lens geometry can align a CR3's camera-JPEG colour and tone samples
/// against the existing framing fallback; the bundled NIKON D780, D750 and D90 profiles; the conditional-median tone
/// fallback is refused when its pooling holds more than half a stop of the scene at one level
/// (`tone::MAX_POOLED_STOPS`); a look fitted to the camera JPEG (the Camera Matching profile of a CR3 too) is fitted and
/// rendered at unit gain, without the file's baseline exposure on it (a Fujifilm RAF's `RawExposureBias`, +0.72 EV on an
/// X-T50), so the fit keeps the brightest unclipped pixels; a fitted matrix that tints grey by more than
/// MAX_NEUTRAL_TINT is refitted with the smallest neutral anchor that brings grey back (#5230); a well-measured minority
/// colour may determine the per-photo matrix (#4972); older Nikon NEFs (D70) are fitted with the as-shot white balance
/// the decoder now reads (#6035); highly saturated camera JPEG pixels can be left out of the per-photo tone fit (#4898);
/// the partial look is retried with unclipped bright pairs, with clipping checked in the decoded JPEG's colour space and
/// the retry's holdouts kept out of chroma training (#631); a partial look of a model with measured spectral matrices
/// and no camera profile takes their colour instead of the generic one, and keeps the generic partial look when that
/// misses the gates.
pub const LOOK_VERSION: u32 = 39;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct CameraLook {
    pub matrix: Mat3,
    pub tone: CameraTone,
    /// Hue/saturation correction after `matrix`, in linear ProPhoto RGB (DNG `ProfileHueSatMap`).
    pub hue_sat: Option<HsvTable>,
}

#[cfg(test)]
mod tests;
