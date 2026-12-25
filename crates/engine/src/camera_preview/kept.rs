//! What a raw opens with, kept in the DNG an import makes of it ([`lightcraft_raw::made_from`]).
//!
//! A raw without colour matrices gets its look from its camera's model and a fit to its camera JPEG ([`decode_fits`]). The DNG is decoded
//! as that raw again, but its JPEG may be a smaller copy, which the fit would answer a shade differently. So the fits go along, and count
//! as long as fitting again would ask the same: the same version of the looks, camera profiles and lens inputs. After that they are fitted
//! to the DNG's own JPEG, as a raw's are.

use serde::{Deserialize, Serialize};

use super::colour::{dng_colour, spectral, vignette_opcode};
use super::proxy::{Fits, decode_fits, lens_geometry, lens_key};
use super::{CameraLook, CameraMatch, LOOK_VERSION, RawFormat, RawImage};

#[derive(Serialize, Deserialize)]
struct Kept {
    version: u32,
    profiles: u64,
    lens_inputs: u64,
    /// The raw takes its camera's measured matrices ([`spectral`]).
    measured: bool,
    look: Option<CameraLook>,
    matched: Option<CameraMatch>,
    lens: Option<lightcraft_develop::EmbeddedLens>,
}

/// [`super::with_starting_colour`] for a DNG that stays the camera's raw here: `raw` gets the colour tags and the vignetting it opens with,
/// for other programs, and the fits they are of come back for its [`lightcraft_raw::MadeFrom::look`]. `None`, and `raw` as it was, for a
/// raw with matrices of its own.
pub(crate) fn with_kept_look(raw: &mut RawImage, bytes: &[u8]) -> Option<String> {
    if lightcraft_raw::color::has_matrix(&raw.color) {
        return None;
    }
    let lens = crate::lens_profiles::for_raw(&raw.info(), || lightcraft_meta::extract(bytes));
    let geometry = lens_geometry(&raw.opcodes.list3);
    // the white the raw shows, decided before measured matrices are filled in
    let scale = crate::files::WbScaleOf::new(raw.format, &raw.color, raw.wb_multipliers, &raw.metadata);
    let white = scale.dng_white(&raw.color, lightcraft_raw::color::as_shot_white_xy(raw));
    // (fitted as the photo opens: without its lens corrections, which the pipeline applies)
    let list3 = raw.opcodes.list3.clone();
    raw.opcodes.list3.retain(|op| !op.is_lens_correction());
    let (_, t, look, matched, fitted) = decode_fits(raw, bytes, geometry.as_ref(), lens, 0);
    raw.opcodes.list3 = list3;
    if lens.is_none()
        && let Some(op) = fitted.and_then(|l| vignette_opcode(raw, l.vignette.as_ref()?))
    {
        raw.opcodes.list3.push(op);
    }
    let measured = lightcraft_raw::color::has_matrix(&raw.color);
    if let Some(tags) = dng_colour(&raw.color, &white, &t, look.as_ref()) {
        raw.color = tags;
    }
    let kept = Kept {
        version: LOOK_VERSION,
        profiles: crate::camera_profiles::cache_key(),
        lens_inputs: lens_key(geometry.as_ref(), lens.as_ref()),
        measured,
        look,
        matched,
        lens: fitted,
    };
    serde_json::to_string(&kept).ok()
}

/// The fits kept in `bytes`, a DNG decoded as the camera's `raw` it was made of, when they are what fitting now would give.
pub(super) fn kept_fits(raw: &mut RawImage, bytes: &[u8], lens_inputs: u64) -> Option<Fits> {
    if raw.format == RawFormat::Dng || lightcraft_raw::probe(bytes) != Some(RawFormat::Dng) || lightcraft_raw::color::has_matrix(&raw.color) {
        return None;
    }
    let kept: Kept = lightcraft_raw::made_from::read_json(lightcraft_raw::made_from(bytes)?.look?.as_bytes())?;
    if (kept.version, kept.profiles, kept.lens_inputs) != (LOOK_VERSION, crate::camera_profiles::cache_key(), lens_inputs) {
        return None;
    }
    // (their tables are looked at as a DNG's are: the file may have been damaged)
    let look = match kept.look {
        Some(l) => {
            let sound = CameraMatch { start_hue_sat: None, matrix: l.matrix, hue_sat: l.hue_sat, tone: Some(l.tone) }.checked()?;
            Some(CameraLook { matrix: sound.matrix, tone: sound.tone?, hue_sat: sound.hue_sat })
        }
        None => None,
    };
    let matched = match kept.matched {
        Some(m) => Some(m.checked()?),
        None => None,
    };
    if kept.measured {
        spectral(raw)?.fill(&mut raw.color);
    }
    let xy = lightcraft_raw::color::as_shot_white_xy(raw);
    let t = lightcraft_raw::color::camera_transform(raw, xy);
    Some(Fits { xy, t, look, matched, lens: kept.lens, color: kept.measured.then(|| raw.color.clone()) })
}
