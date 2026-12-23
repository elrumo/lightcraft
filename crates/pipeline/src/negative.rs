//! Negatives turned into positives: a scan or a camera photo of film is converted by the first step of the
//! scene-linear stage, before the camera's local tone mapping, White Balance and Exposure, so every tool after it
//! works forwards on the positive.
//!
//! Two conversions, each with settings of its own:
//! - the Negative group ([`lightcraft_develop::Negative`]): a print through the densities the analysis found
//!   ([`analyse`], [`Params`]);
//! - Convert Negative ([`lightcraft_develop::FilmNegative`]): the film model of [`lightcraft_film`], with its presets
//!   ([`film_params`], [`measure`]).
//!
//! A photo is converted once: with both on, the Negative group's wins ([`enabled`] is then false). The stages ask
//! [`active`] and go through [`apply_in`], [`Pixels`] and [`positive`], which run whichever it is.

use std::borrow::Cow;

use lightcraft_develop::DevelopSettings;
use lightcraft_raster::{Rgb32f, par_rows};

use crate::geometry::Frame;

mod density;
mod film_model;

pub use density::{
    Analysis, BLACK_REACH, BORDER, BW_GAMMA, COLOR_GAMMA, HIGH_PERCENTILE, LOW_PERCENTILE, LUMA, MAX_L, MIN_T, Params, RANGE_LIMITS, WHITE_REACH,
    active as density_active, analyse, analyse_roll, base_at, looks_like,
};
#[cfg(test)]
pub(crate) use film_model::scan_of;
pub use film_model::{
    RollMeasure, SEPARATION_PER_STEP, converter, enabled, film, film_params, gray_overrides_balance, measure, preset_of, scan_colour,
    scan_colour_mean, scan_values, tint_offsets,
};

/// Whether `s` renders a negative as a positive, with either conversion.
pub fn active(s: &DevelopSettings) -> bool {
    density_active(s) || enabled(s)
}

/// What the conversion of `s` depends on, for a cache key; `None` when it converts none.
pub fn key(s: &DevelopSettings) -> Option<String> {
    if density_active(s) { Some(format!("{:?}", s.negative)) } else { enabled(s).then(|| format!("{:?}", s.film_negative)) }
}

#[allow(clippy::large_enum_variant)] // one per render, never in a collection
enum Model {
    Density(Params),
    Film(film_model::Pixels),
}

/// The conversion of `s` one pixel at a time, for stages that read only some of the source's
/// pixels.
pub struct Pixels(Model);

impl Pixels {
    /// `None` when the settings convert no negative.
    pub fn of(s: &DevelopSettings) -> Option<Pixels> {
        if density_active(s) {
            return Some(Pixels(Model::Density(Params::new(&s.negative))));
        }
        film_model::Pixels::of(s).map(|p| Pixels(Model::Film(p)))
    }

    /// `px` (linear Rec.2020, a plain scan) as a positive.
    pub fn convert(&self, px: [f32; 3]) -> [f32; 3] {
        match &self.0 {
            Model::Density(p) if px.iter().all(|v| v.is_finite()) => p.apply(px),
            Model::Density(_) => [0.0; 3],
            Model::Film(p) => p.convert(px),
        }
    }
}

/// Converts `img` (linear Rec.2020, a plain scan) in place when the settings convert a negative.
pub fn apply(img: &mut Rgb32f, s: &DevelopSettings) {
    apply_in(img, s, None);
}

/// [`apply`] for `img` as the output of `frame`: the blank canvas a lens or perspective warp leaves
/// around the photo is not film, so Convert Negative leaves it as the warp made it. Coverage comes from the
/// warp's geometry, as in `local_tone::apply`, not from the pixel values. (The Negative group converts the
/// canvas too, as it always has: photos saved with it keep their pixels.)
pub fn apply_in(img: &mut Rgb32f, s: &DevelopSettings, frame: Option<&Frame>) {
    let Some(pixels) = Pixels::of(s) else { return };
    crate::timed("negative", || {
        let (w, h) = (img.width, img.height);
        let film = matches!(pixels.0, Model::Film(_));
        let cover = frame.filter(|_| film).and_then(|f| f.warp.as_ref().map(|wp| (wp, f.out_to_oriented(w, h))));
        par_rows(&mut img.data, w, |y, row| {
            for (x, px) in row.iter_mut().enumerate() {
                if cover.as_ref().is_some_and(|(wp, o2t)| !wp.covers(o2t, x, y)) {
                    continue;
                }
                *px = pixels.convert(*px);
            }
        });
    });
}

/// The conversion of one source pixel (linear Rec.2020) to the positive the pipeline sees, for a
/// few samples (a picker): the identity while the settings convert no negative.
pub fn pixel_converter(s: &DevelopSettings) -> impl Fn([f32; 3]) -> [f32; 3] + use<> {
    let pixels = Pixels::of(s);
    move |px| pixels.as_ref().map_or(px, |p| p.convert(px))
}

/// `src` as the rest of the pipeline sees it: converted to a positive when the settings convert a
/// negative. For the automatic adjustments (Auto, auto white balance and its selector, the B&W
/// mix), which measure the source directly.
pub fn positive<'a>(src: &'a Rgb32f, s: &DevelopSettings) -> Cow<'a, Rgb32f> {
    if !active(s) {
        return Cow::Borrowed(src);
    }
    let mut img = src.clone();
    apply(&mut img, s);
    Cow::Owned(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_develop::{FilmNegative, Negative};

    #[test]
    fn a_photo_is_converted_once_and_the_negative_group_goes_first() {
        let px = [0.3, 0.2, 0.1];
        let run = |negative: bool, film: bool| {
            let s = DevelopSettings {
                negative: Negative { enabled: negative, ..Negative::default() },
                film_negative: FilmNegative { enabled: film, ..FilmNegative::default() },
                ..DevelopSettings::default()
            };
            assert_eq!(key(&s).is_some(), active(&s));
            assert!(!(density_active(&s) && enabled(&s)));
            pixel_converter(&s)(px)
        };
        assert_eq!(run(false, false), px);
        assert_ne!(run(true, false), run(false, true), "two models");
        assert_eq!(run(true, true), run(true, false));
    }
}
