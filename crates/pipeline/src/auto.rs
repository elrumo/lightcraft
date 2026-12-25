//! Auto tone (a Lightroom-like recipe, see [`auto_tone`]) and auto white balance (grey-world
//! statistics on a proxy).

use lightcraft_color::cct::xy_to_temp_tint;
use lightcraft_color::{REC2020, Xy, bradford, luminance_2020};
use lightcraft_develop::DevelopSettings;
use lightcraft_raster::Rgb32f;
use serde::Serialize;

use crate::SourceInfo;
use crate::local::effective_wb;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct AutoTone {
    pub exposure: f64,
    pub contrast: f64,
    pub highlights: f64,
    pub shadows: f64,
    pub whites: f64,
    pub blacks: f64,
    pub vibrance: f64,
    pub saturation: f64,
}

/// Exposure in EV that Auto adds per EV of the scene's log-average luminance (the slope is negative:
/// darker scenes get more). The slope is Lightroom's: regressing the Exposure its Auto chose on 24
/// raw photos against our own [`scene_log_mean`] of each gives -0.41 EV/EV (r = -0.92).
const EXPOSURE_SLOPE: f64 = -0.41;
/// Exposure for a scene whose log-average luminance is middle grey: fitted, with [`CONTRAST`] and
/// [`VIBRANCE`], so our renders match Lightroom's Auto results on those photos (see [`auto_tone`]).
const EXPOSURE_AT_GREY: f64 = -0.58;
/// Highlights and Shadows are Lightroom's own: the average its Auto chose on the 24 photos (our
/// sliders aim at the same as its). Freeing them as well matched no better on held-out photos and
/// left them poorly determined.
const HIGHLIGHTS: f64 = -66.0;
const SHADOWS: f64 = 52.0;
/// Contrast and Vibrance are fitted: our slider scales differ from Lightroom's, and our base tone is
/// flatter, so Contrast is far above its +6. Whites, Blacks and Saturation stay at 0 (Whites and
/// Blacks made no difference to the match; Lightroom leaves Saturation at about 0).
const CONTRAST: f64 = 68.0;
const VIBRANCE: f64 = 30.0;

/// The valid pixels of a 512 px proxy of `src`, in a row. Auto samples the source before white balance, just as a small
/// render does: matrix products clamp negative channels, so transforming first changes the average in a box. Pixels
/// that aren't finite (a damaged decode) are left out: they get no weight when the proxy is made, and proxy pixels made
/// only of them are dropped. Empty when no pixel is valid.
fn proxy(src: &Rgb32f) -> Rgb32f {
    use lightcraft_raster::resample::{Filter, fit};

    // (fit clamps each axis to at least one, inventing a black pixel for an empty source)
    if src.data.is_empty() {
        return Rgb32f::new(0, 0);
    }
    let img = fit(src, 512, 512, Filter::Box);
    let data = if img.data.iter().flatten().all(|v| v.is_finite()) {
        img.data
    } else {
        // Damaged input only: resample validity with RGB so a bad channel removes
        // exactly one source pixel, not the entire box or just that channel.
        let weighted = src.map(|[r, g, b]| if r.is_finite() && g.is_finite() && b.is_finite() { [r, g, b, 1.0] } else { [0.0; 4] });
        let cells = fit(&weighted, 512, 512, Filter::Box);
        cells.data.iter().filter(|c| c[3] > 1e-6).map(|&[r, g, b, w]| [r / w, g / w, b / w]).collect()
    };
    Rgb32f { width: data.len(), height: 1, data }
}

/// The scene colours the render of `s` starts from, of [`proxy`]'s pixels: white balance, then `gain`, the channel mixer
/// and the calibration primaries. A negative is measured on its positive, which the caller passes
/// ([`crate::negative::positive`]).
fn scene_colours(src: &Rgb32f, info: &SourceInfo, s: &DevelopSettings, gain: f32) -> Rgb32f {
    let mut img = proxy(src);
    if img.data.is_empty() {
        return img;
    }
    // (white balance is per pixel: the valid pixels can be balanced in a row of their own)
    crate::local::white_balance(&mut img, info, s);
    let matrix = crate::colorops::scene_colour_matrix(s);
    img.map_in_place(|p| crate::colorops::calibrate(p.map(|v| v * gain), matrix.as_ref(), 0.0, 1.0));
    img
}

/// The scene's log-average luminance under the current white balance, channel mixer and calibration, in EV relative to
/// middle grey (the mean of log2(Y / 0.18) over a 512 px proxy, scene-linear, before any tone curve). `None` when no
/// pixel is valid.
pub fn scene_log_mean(src: &Rgb32f, info: &SourceInfo, s: &DevelopSettings) -> Option<f64> {
    let kept = scene_colours(src, info, &s.effective(), 1.0);
    let (mut sum, mut n) = (0f64, 0usize);
    for c in &kept.data {
        let ev = (luminance_2020(*c).max(1e-6) / 0.18).log2();
        if ev.is_finite() {
            sum += ev as f64;
            n += 1;
        }
    }
    (n > 0).then_some(sum / n as f64)
}

/// Auto settings for `src` under the current white balance (ignores current tone values), aiming at
/// what Lightroom's Auto does: the Exposure a scene needs follows its log-average luminance
/// ([`scene_log_mean`], scene-linear, so the rule doesn't depend on the base tone curve), and the
/// other sliders are one fixed recipe. Calibrated black-box against Lightroom's observed behaviour
/// (the values its Auto chose and its exported results) on 24 Sony raw photos, of which 16 have a
/// starting look that Sony's in-camera DRO doesn't brighten. Held out one photo at a time, those 16
/// come out at a median dE76 of 6.4 from Lightroom's Auto results (8.3 unedited; 18.8 with the
/// previous percentile rule, which ended about 16 L* too bright); all 24 at 7.7 (7.9 unedited).
/// Rendered sources (JPEGs) are already toned, so their log-average reads brighter and Auto changes
/// their exposure less. A source without a single valid pixel gets Exposure 0 (and the rest of the
/// recipe).
pub fn auto_tone(src: &Rgb32f, info: &SourceInfo, s: &DevelopSettings) -> AutoTone {
    let exposure = scene_log_mean(src, info, s).map_or(0.0, |m| (EXPOSURE_AT_GREY + EXPOSURE_SLOPE * m).clamp(-2.0, 3.0));
    AutoTone {
        exposure: (exposure * 100.0).round() / 100.0,
        contrast: CONTRAST,
        highlights: HIGHLIGHTS,
        shadows: SHADOWS,
        whites: 0.0,
        blacks: 0.0,
        vibrance: VIBRANCE,
        saturation: 0.0,
    }
}

/// An automatic black & white mix (slider values, red … magenta) for `src` under `s`'s white
/// balance, exposure, channel mixer and calibration: each hue band's colourful pixels are pushed away from the image's mean
/// lightness — bands brighter than average get brighter, darker ones darker — so areas that
/// differ only in colour stay apart in grey. Bands with almost no colourful pixels stay at 0.
pub fn auto_bw_mix(src: &Rgb32f, info: &SourceInfo, s: &DevelopSettings) -> [f64; 8] {
    use lightcraft_color::perceptual::{lab_to_lch, oklab_from_2020};
    // (the exposure once: the scene as the B&W conversion sees it, whose bands weigh by lightness)
    let s = s.effective();
    let img = scene_colours(src, info, &s, 2f32.powf(s.light.exposure as f32));
    let (mut mass, mut sum_l) = ([0f64; 8], [0f64; 8]);
    let (mut all_l, mut n) = (0f64, 0usize);
    for p in &img.data {
        let lch = lab_to_lch(oklab_from_2020(p.map(|v| v.max(0.0))));
        all_l += lch[0] as f64;
        n += 1;
        let k = (lch[1] / 0.2).min(1.0) as f64; // as in the B&W conversion
        if k < 0.05 {
            continue;
        }
        let w = crate::colorops::band_weights(lch[2]);
        for i in 0..8 {
            mass[i] += w[i] as f64 * k;
            sum_l[i] += w[i] as f64 * k * lch[0] as f64;
        }
    }
    if n == 0 {
        return [0.0; 8];
    }
    let mean = all_l / n as f64;
    let total: f64 = mass.iter().sum();
    std::array::from_fn(|i| {
        if total <= 0.0 || mass[i] / total < 0.01 {
            return 0.0;
        }
        let sep = sum_l[i] / mass[i] - mean;
        (sep * 400.0).clamp(-60.0, 60.0).round()
    })
}

/// Grey-world white balance weighted towards mid-tone, low-chroma pixels. Returns (temp, tint).
pub fn auto_wb(src: &Rgb32f, info: &SourceInfo) -> (f64, f64) {
    let img = lightcraft_raster::resample::fit(src, 256, 256, lightcraft_raster::resample::Filter::Box);
    let (mut acc, mut wsum) = ([0.0f64; 3], 0.0f64);
    for c in &img.data {
        let y = luminance_2020(*c);
        if !(0.01..=2.0).contains(&y) {
            continue;
        }
        let mx = c[0].max(c[1]).max(c[2]);
        let mn = c[0].min(c[1]).min(c[2]);
        let chroma = (mx - mn) / (mx + 1e-6);
        let w = (1.0 - chroma).powi(2) as f64 * (1.0 - ((y.log2() + 2.5) / 4.0).abs().min(1.0)) as f64;
        for i in 0..3 {
            acc[i] += c[i] as f64 * w;
        }
        wsum += w;
    }
    if wsum <= 0.0 {
        return (info.as_shot_temp, info.as_shot_tint);
    }
    let avg = acc.map(|v| v / wsum);
    // the white that makes `avg` neutral, through the same model the white balance renders with
    // (`local::wb_matrix_for`): the camera's own colour model, else a Bradford adaptation
    let camera = info.camera_color.as_deref().filter(|_| info.raw && !info.relative_wb);
    let seen = match camera.and_then(|cc| lightcraft_raw::color::neutral_white(&cc.tags, cc.developed_for, avg)) {
        Some(white) => white,
        None => {
            let shot = lightcraft_color::cct::temp_tint_to_xy(info.as_shot_temp, info.as_shot_tint);
            Xy::from_xyz(bradford(REC2020.white, shot).apply(REC2020.to_xyz().apply(avg)))
        }
    };
    let (t, tint) = xy_to_temp_tint(seen);
    (t.clamp(2000.0, 50000.0).round(), tint.clamp(-150.0, 150.0).round())
}

/// Temperature/tint currently in effect (for UI display).
pub fn current_wb(info: &SourceInfo, s: &DevelopSettings) -> (f64, f64) {
    effective_wb(info, s)
}

/// Smallest colour cast Auto Fix corrects: a white balance closer than this to the current one
/// (in mireds, and in tint units) is left as it is, so a photo that is already neutral, or one
/// fixed before, keeps its white balance.
const CAST_MIRED: f64 = 8.0;
const CAST_TINT: f64 = 4.0;

/// Auto Fix: light and colour in one step. The colour cast is neutralised with [`auto_wb`] when it
/// is clear enough (see [`CAST_MIRED`]), then the tone of Auto Settings ([`auto_tone`]) is worked
/// out under that white balance. Applying it again changes nothing: the white balance it chose is
/// within the threshold of itself, and the tone depends only on the pixels and the white balance.
pub fn auto_fix(src: &Rgb32f, info: &SourceInfo, s: &DevelopSettings) -> DevelopSettings {
    let mut d = s.clone();
    // a negative is measured as the positive it converts to, as Auto Settings does
    let src = &*crate::negative::positive(src, s);
    let (temp, tint) = auto_wb(src, info);
    let (now_temp, now_tint) = current_wb(info, s);
    let mired = |t: f64| 1.0e6 / t.max(1.0);
    let cast = (mired(temp) - mired(now_temp)).abs() >= CAST_MIRED || (tint - now_tint).abs() >= CAST_TINT;
    if cast && temp.is_finite() && tint.is_finite() {
        crate::local::normalize_wb(&mut d, info);
        d.wb.mode = lightcraft_develop::WbMode::Auto;
        d.wb.temp = temp.clamp(2000.0, 50000.0);
        d.wb.tint = tint.clamp(-150.0, 150.0);
    }
    let a = auto_tone(src, info, &d);
    d.light.exposure = a.exposure;
    d.light.contrast = a.contrast;
    d.light.highlights = a.highlights;
    d.light.shadows = a.shadows;
    d.light.whites = a.whites;
    d.light.blacks = a.blacks;
    d.color.vibrance = a.vibrance;
    d.color.saturation = a.saturation;
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposure_follows_the_log_average_luminance() {
        let flat = |y: f32| Rgb32f::filled(64, 64, [y; 3]);
        let auto = |img: &Rgb32f| auto_tone(img, &SourceInfo::default(), &DevelopSettings::default());
        let log_mean = |img: &Rgb32f| scene_log_mean(img, &SourceInfo::default(), &DevelopSettings::default()).unwrap();
        // a scene at middle grey gets the exposure at grey; each EV darker adds 0.41 EV
        assert!(log_mean(&flat(0.18)).abs() < 1e-3);
        assert_eq!(auto(&flat(0.18)).exposure, -0.58);
        assert!((auto(&flat(0.18 / 8.0)).exposure - (-0.58 + 3.0 * 0.41)).abs() < 1e-9);
        // darker scenes get more, brighter ones less, within -2..3 EV
        let ramp = |lo: f32, step: f32| Rgb32f::from_fn(64, 64, |x, _| [lo + x as f32 * step; 3]);
        let (dark, bright) = (auto(&ramp(0.01, 0.0003)), auto(&ramp(0.8, 0.01)));
        assert!(dark.exposure > 0.5 && bright.exposure < -1.0, "{dark:?} {bright:?}");
        assert_eq!(auto(&flat(1e-9)).exposure, 3.0);
        assert_eq!(auto(&flat(1e6)).exposure, -2.0);
        // the rest is one recipe
        assert_eq!(
            (dark.contrast, dark.highlights, dark.shadows, dark.whites, dark.blacks, dark.vibrance, dark.saturation),
            (68.0, -66.0, 52.0, 0.0, 0.0, 30.0, 0.0)
        );
        assert_eq!((dark.contrast, dark.shadows), (bright.contrast, bright.shadows));
    }

    #[test]
    fn pixels_that_are_not_finite_are_left_out() {
        let auto = |img: &Rgb32f| auto_tone(img, &SourceInfo::default(), &DevelopSettings::default());
        // half middle grey, half NaN (or infinite): the grey half alone decides, as if the rest weren't there
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let half = Rgb32f::from_fn(64, 64, |x, _| if x < 32 { [0.18; 3] } else { [bad; 3] });
            assert_eq!(auto(&half).exposure, -0.58, "{bad}");
            // also through the resampling of a source larger than the proxy (proxy pixels on the border mix both halves)
            let big = Rgb32f::from_fn(1030, 700, |x, _| if x < 515 { [0.045; 3] } else { [bad; 3] });
            assert!((auto(&big).exposure - (-0.58 + 2.0 * 0.41)).abs() < 1e-9, "{bad}");
            // a few broken pixels scattered over a grey image change nothing
            let speckled = Rgb32f::from_fn(1030, 700, |x, y| if (x * 7 + y * 13) % 97 == 0 { [bad; 3] } else { [0.18; 3] });
            assert_eq!(auto(&speckled).exposure, -0.58, "{bad}");
        }
        // with no valid pixel at all (or none at all) there is nothing to measure: Exposure 0, the recipe as usual
        for img in [Rgb32f::filled(8, 8, [f32::NAN; 3]), Rgb32f::filled(600, 600, [f32::INFINITY; 3]), Rgb32f::new(0, 0)] {
            let a = auto(&img);
            assert_eq!((a.exposure, a.contrast, a.vibrance), (0.0, 68.0, 30.0));
        }
    }

    #[test]
    fn neutral_image_keeps_as_shot_wb() {
        let img = Rgb32f::from_fn(32, 32, |x, y| [0.05 + (x + y) as f32 * 0.004; 3]);
        let (t, tint) = auto_wb(&img, &SourceInfo::default());
        assert!((t - 6500.0).abs() < 150.0, "{t}");
        assert!(tint.abs() < 6.0, "{tint}");
    }

    #[test]
    fn blue_cast_is_corrected_by_higher_temp() {
        // A bluish cast should be neutralised by telling the pipeline the light was bluer (higher K).
        let img = Rgb32f::from_fn(32, 32, |_, _| [0.16, 0.18, 0.24]);
        let (t, _) = auto_wb(&img, &SourceInfo::default());
        assert!(t > 7000.0, "{t}");
        let mut s = DevelopSettings::default();
        s.wb.mode = lightcraft_develop::WbMode::Custom;
        s.wb.temp = t;
        let (t2, tint2) = auto_wb(&img, &SourceInfo::default());
        let _ = (t2, tint2);
        let mut out = img.clone();
        let (tt, ti) = auto_wb(&img, &SourceInfo::default());
        s.wb.temp = tt;
        s.wb.tint = ti;
        crate::local::scene_linear_pre(&mut out, &SourceInfo::default(), &s);
        let c = out.get(0, 0);
        assert!((c[0] - c[2]).abs() < 0.02, "{c:?}");
    }
}

#[cfg(test)]
mod bw_tests {
    use super::*;

    #[test]
    fn auto_bw_mix_pushes_light_and_dark_hues_apart() {
        // left: a light yellow, right: a dark blue (scene-linear Rec. 2020)
        let src = Rgb32f::from_fn(64, 32, |x, _| if x < 32 { [0.55, 0.5, 0.05] } else { [0.01, 0.02, 0.12] });
        let m = auto_bw_mix(&src, &SourceInfo::default(), &DevelopSettings::default());
        let (yellow, blue) = (m[2], m[5]);
        assert!(yellow > 0.0 && blue < 0.0, "{m:?}");
        // an image without colour leaves the mix alone
        let grey = Rgb32f::from_fn(16, 16, |x, _| [x as f32 / 16.0; 3]);
        assert_eq!(auto_bw_mix(&grey, &SourceInfo::default(), &DevelopSettings::default()), [0.0; 8]);
    }
}

#[cfg(test)]
mod tint_tests {
    use super::*;

    #[test]
    fn auto_wb_and_picker_correct_green_with_positive_tint() {
        // The picker delegates a sampled patch to this same auto_wb implementation.
        for (rgb, sign) in [([0.18, 0.24, 0.18], 1.0), ([0.24, 0.18, 0.24], -1.0)] {
            let img = Rgb32f::filled(16, 16, rgb);
            let info = SourceInfo { raw: true, relative_wb: true, ..Default::default() };
            let (temp, tint) = auto_wb(&img, &info);
            assert!(tint * sign > 0.0, "{rgb:?}: temp {temp}, tint {tint}");
            let mut s = DevelopSettings::default();
            s.wb.mode = lightcraft_develop::WbMode::Custom;
            s.wb.temp = temp;
            s.wb.tint = tint;
            let mut corrected = img;
            crate::local::white_balance(&mut corrected, &info, &s);
            let p = corrected.get(0, 0);
            let spread = p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2]);
            assert!(spread < 0.003, "{rgb:?} -> {p:?}");
        }
    }
}

#[cfg(test)]
mod scene_tests {
    use super::*;
    use lightcraft_develop::{MixRow, WbMode};

    fn raw() -> SourceInfo {
        SourceInfo { raw: true, as_shot_temp: 5200.0, ..Default::default() }
    }

    #[test]
    fn empty_input_stays_empty_with_scene_transforms() {
        let info = raw();
        let plain = DevelopSettings::default();
        let mut s = plain.clone();
        s.channel_mixer.green = MixRow { red: 100.0, ..Default::default() };
        for (w, h) in [(0, 0), (0, 5), (5, 0)] {
            let src = Rgb32f::new(w, h);
            assert_eq!(scene_log_mean(&src, &info, &s), None);
            assert_eq!(auto_tone(&src, &info, &s).exposure, 0.0);
            assert_eq!(auto_bw_mix(&src, &info, &s), auto_bw_mix(&src, &info, &plain));
        }
    }

    #[test]
    fn auto_tone_measures_the_mixed_scene() {
        let info = raw();
        let src = Rgb32f::from_fn(32, 16, |_, _| [0.4, 0.01, 0.02]);
        let mixed = Rgb32f::from_fn(32, 16, |_, _| [0.4, 0.4, 0.02]);
        let plain = DevelopSettings::default();
        let mut s = plain.clone();
        s.channel_mixer.green = MixRow { red: 100.0, ..Default::default() };
        s.light.exposure = 2.0;
        let expected = auto_tone(&mixed, &info, &plain);
        assert!(expected.exposure < auto_tone(&src, &info, &plain).exposure);
        assert_eq!(auto_tone(&src, &info, &s), expected);
        assert_eq!(scene_log_mean(&src, &info, &s), scene_log_mean(&mixed, &info, &plain));
        s.set_section_enabled("channelMixer", false);
        assert_eq!(auto_tone(&src, &info, &s), auto_tone(&src, &info, &plain));
    }

    #[test]
    fn auto_bw_bins_the_swapped_hues() {
        let info = raw();
        let src = Rgb32f::from_fn(32, 16, |x, _| if x < 16 { [0.8, 0.02, 0.01] } else { [0.01, 0.01, 0.04] });
        let swapped = Rgb32f::from_fn(32, 16, |x, y| {
            let [r, g, b] = src.data[y * 32 + x];
            [b, g, r]
        });
        let plain = DevelopSettings::default();
        let mut s = plain.clone();
        std::mem::swap(&mut s.channel_mixer.red, &mut s.channel_mixer.blue);
        let expected = auto_bw_mix(&swapped, &info, &plain);
        assert_ne!(expected, auto_bw_mix(&src, &info, &plain));
        assert_eq!(auto_bw_mix(&src, &info, &s), expected);
    }

    #[test]
    fn auto_applies_primaries_after_white_balance_once() {
        let info = raw();
        let src = Rgb32f::from_fn(32, 16, |x, _| if x < 16 { [0.7, 0.1, 0.02] } else { [0.02, 0.05, 0.3] });
        let mut s = DevelopSettings::default();
        s.wb.mode = WbMode::Custom;
        s.wb.temp = 7300.0;
        s.calibration.red_hue = 80.0;
        let mut reference = src.clone();
        crate::local::white_balance(&mut reference, &info, &s);
        let m = crate::colorops::calibration_matrix(&s.calibration).unwrap();
        for p in &mut reference.data {
            *p = crate::colorops::calibrate(*p, Some(&m), 0.0, 1.0);
        }
        let plain = DevelopSettings::default();
        assert_eq!(scene_log_mean(&src, &info, &s), scene_log_mean(&reference, &info, &plain));
        assert_eq!(auto_bw_mix(&src, &info, &s), auto_bw_mix(&reference, &info, &plain));
    }

    #[test]
    fn mixed_scene_excludes_invalid_pixels_before_downsampling() {
        let info = raw();
        let mut s = DevelopSettings::default();
        s.channel_mixer.green.red = -100.0;
        let clean = Rgb32f::from_fn(1024, 4, |_, _| [0.4, 0.1, 0.02]);
        let mut damaged = clean.clone();
        for p in damaged.data.iter_mut().step_by(2) {
            p[0] = f32::NAN;
        }
        assert_eq!(scene_log_mean(&damaged, &info, &s), scene_log_mean(&clean, &info, &s));
        damaged.data.fill([f32::NAN; 3]);
        assert_eq!(scene_log_mean(&damaged, &info, &s), None);
    }

    #[test]
    fn auto_uses_camera_white_balance_without_a_colour_mix() {
        let info = SourceInfo { camera_color: Some(crate::tests::camera_color(5200.0, 0.0)), ..raw() };
        let src = Rgb32f::from_fn(32, 16, |x, _| if x < 16 { [0.45, 0.12, 0.02] } else { [0.08, 0.13, 0.37] });
        let mut s = DevelopSettings::default();
        s.wb.mode = WbMode::Custom;
        s.wb.temp = 3200.0;
        let mut reference = src.clone();
        crate::local::white_balance(&mut reference, &info, &s);
        let plain = DevelopSettings::default();
        assert_eq!(scene_log_mean(&src, &info, &s), scene_log_mean(&reference, &info, &plain));
        assert_eq!(auto_tone(&src, &info, &s), auto_tone(&reference, &info, &plain));
        assert_eq!(auto_bw_mix(&src, &info, &s), auto_bw_mix(&reference, &info, &plain));
    }

    #[test]
    fn bw_applies_enabled_exposure_once_before_the_composed_matrix() {
        let info = raw();
        let src = Rgb32f::from_fn(32, 16, |x, _| if x < 16 { [0.15, 0.05, 0.02] } else { [0.02, 0.04, 0.14] });
        let mut s = DevelopSettings::default();
        s.wb.mode = WbMode::Custom;
        s.wb.temp = 7100.0;
        s.light.exposure = 1.5;
        s.calibration.red_hue = 60.0;
        std::mem::swap(&mut s.channel_mixer.red, &mut s.channel_mixer.blue);
        for enabled in [true, false] {
            s.set_section_enabled("light", enabled);
            s.set_section_enabled("color", enabled);
            let effective = s.effective();
            let mut reference = src.clone();
            crate::local::white_balance(&mut reference, &info, &effective);
            let gain = 2f32.powf(effective.light.exposure as f32);
            let m = crate::colorops::scene_colour_matrix(&effective);
            for p in &mut reference.data {
                *p = crate::colorops::calibrate(p.map(|v| v * gain), m.as_ref(), 0.0, 1.0);
            }
            assert_eq!(auto_bw_mix(&src, &info, &s), auto_bw_mix(&reference, &info, &DevelopSettings::default()));
        }
    }

    #[test]
    fn auto_samples_before_clamping_mixed_channels() {
        let mut s = DevelopSettings::default();
        s.channel_mixer.green.red = -100.0;
        let src = Rgb32f::from_fn(1024, 4, |x, _| if x % 2 == 0 { [0.5, 0.1, 0.0] } else { [0.0, 0.4, 0.0] });
        let reference = Rgb32f::filled(512, 2, [0.25, 0.0, 0.0]);
        assert_eq!(scene_log_mean(&src, &raw(), &s), scene_log_mean(&reference, &raw(), &DevelopSettings::default()));
    }

    #[test]
    fn bw_excludes_invalid_samples_and_empty_cells() {
        let mut s = DevelopSettings::default();
        std::mem::swap(&mut s.channel_mixer.red, &mut s.channel_mixer.blue);
        let clean = Rgb32f::from_fn(400, 2, |x, _| if x < 200 { [0.15, 0.05, 0.02] } else { [0.02, 0.04, 0.14] });
        let damaged = Rgb32f::from_fn(1024, 4, |x, _| if x >= 800 || x % 2 == 1 { [f32::NAN, 0.4, f32::INFINITY] } else { clean.data[x / 2] });
        let expected = auto_bw_mix(&clean, &raw(), &s);
        assert_ne!(expected, [0.0; 8]);
        assert_eq!(auto_bw_mix(&damaged, &raw(), &s), expected);
        assert_eq!(auto_bw_mix(&Rgb32f::filled(5, 5, [f32::NAN; 3]), &raw(), &s), [0.0; 8]);
    }

    #[test]
    fn neutral_and_disabled_matrices_keep_the_plain_results_bit_for_bit() {
        let src = Rgb32f::from_fn(803, 31, |x, y| [x as f32 / 800.0, 0.01 * y as f32, 0.17]);
        let info = raw();
        let mut plain = DevelopSettings::default();
        plain.light.exposure = 0.75;
        let mut s = plain.clone();
        s.channel_mixer.green.red = 50.0;
        s.calibration.green_hue = 40.0;
        s.set_section_enabled("channelMixer", false);
        s.set_section_enabled("calibration", false);
        assert_eq!(scene_log_mean(&src, &info, &s).map(f64::to_bits), scene_log_mean(&src, &info, &plain).map(f64::to_bits));
        assert_eq!(auto_tone(&src, &info, &s), auto_tone(&src, &info, &plain));
        assert_eq!(auto_bw_mix(&src, &info, &s).map(f64::to_bits), auto_bw_mix(&src, &info, &plain).map(f64::to_bits));
    }
}
