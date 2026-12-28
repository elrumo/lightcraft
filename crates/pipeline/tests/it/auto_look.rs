//! Auto measures the photo: each slider answers to something the picture shows (`docs/auto.md`).

use lightcraft_develop::{DevelopSettings, WbMode};
use lightcraft_pipeline::{RenderRequest, SourceInfo, auto::AutoTone, auto_look, render};
use lightcraft_raster::Rgb32f;

const W: usize = 240;
const H: usize = 160;

/// A photo `f(x, y)` of positions 0..1, scene-linear.
fn photo(f: impl Fn(f32, f32) -> [f32; 3]) -> Rgb32f {
    Rgb32f::from_fn(W, H, |x, y| f(x as f32 / (W - 1) as f32, y as f32 / (H - 1) as f32))
}

/// Fine texture around 1, so that an area holds something to see.
fn texture(x: f32, y: f32) -> f32 {
    1.0 + 0.35 * (x * 97.0).sin() * (y * 71.0).cos()
}

fn auto_with(src: &Rgb32f, faces: &[[f64; 4]]) -> DevelopSettings {
    auto_look::measured(src, &SourceInfo::default(), &DevelopSettings::default(), faces)
}

fn auto(src: &Rgb32f) -> DevelopSettings {
    auto_with(src, &[])
}

/// Mean 8-bit green of the render inside `[x0, y0, x1, y1]`.
fn lightness(src: &Rgb32f, s: &DevelopSettings, [x0, y0, x1, y1]: [f64; 4]) -> f64 {
    let img = render(src, &SourceInfo::default(), s, &RenderRequest::fit(W, H)).image;
    let (mut sum, mut n) = (0.0, 0.0);
    for y in (y0 * H as f64) as usize..(y1 * H as f64) as usize {
        for x in (x0 * W as f64) as usize..(x1 * W as f64) as usize {
            sum += f64::from(img.get(x, y)[1]);
            n += 1.0;
        }
    }
    sum / n
}

const FACE: [f64; 4] = [0.35, 0.25, 0.6, 0.75];

fn in_face(x: f32, y: f32) -> bool {
    (f64::from(x) - 0.475).hypot((f64::from(y) - 0.5) * 0.67) < 0.12
}

/// A well-exposed ordinary scene: greys and colours from dark to light.
fn ordinary(x: f32, y: f32) -> [f32; 3] {
    let v = (0.012 + 0.75 * x.powf(2.0)) * texture(x, y);
    if y > 0.7 {
        [v * 0.7, v, v * 0.6]
    } else if y > 0.4 {
        [v; 3]
    } else {
        [v, v * 0.8, v * 0.62]
    }
}

#[test]
fn photos_that_differ_get_different_settings() {
    let dark = auto(&photo(|x, y| ordinary(x, y).map(|v| v * 0.12)));
    let normal = auto(&photo(ordinary));
    assert!(dark.light.exposure >= 0.8, "an underexposed photo gets brighter: {:?}", dark.light);
    assert!(normal.light.exposure.abs() <= 0.4, "a photo exposed well is left about as it is: {:?}", normal.light);
}

#[test]
fn a_lit_face_on_black_keeps_its_black() {
    // a flash portrait at night: the frame is nearly all black and is meant to be
    let src = photo(|x, y| if in_face(x, y) { [0.55, 0.4, 0.32].map(|v| v * texture(x, y)) } else { [0.0008; 3] });
    let d = auto_with(&src, &[FACE]);
    assert!(d.light.exposure <= 0.3, "{:?}", d.light);
    assert!(d.light.shadows <= 10.0, "{:?}", d.light);
    let corner = lightness(&src, &d, [0.0, 0.0, 0.15, 0.15]);
    assert!(corner < 16.0, "the background stays black ({corner})");
}

#[test]
fn a_face_in_the_dark_counts_more_than_the_window_behind_it() {
    let src = photo(|x, y| if in_face(x, y) { [0.05, 0.036, 0.029].map(|v| v * texture(x, y)) } else { [0.7 * texture(x, y); 3] });
    let (with, without) = (auto_with(&src, &[FACE]), auto(&src));
    assert!(with.light.exposure > without.light.exposure + 0.3, "{:?} against {:?}", with.light, without.light);
    let inner = [0.43, 0.42, 0.52, 0.58];
    let (before, after) = (lightness(&src, &DevelopSettings::default(), inner), lightness(&src, &with, inner));
    assert!(after > before + 15.0, "the face comes out of the dark ({before} -> {after})");
}

#[test]
fn a_face_outside_the_crop_does_not_count() {
    let src = photo(|x, y| if in_face(x, y) { [0.05, 0.036, 0.029] } else { ordinary(x, y) });
    let mut s = DevelopSettings::default();
    s.crop.geometry.rect = lightcraft_geom::Rect::new(0.62, 0.0, 1.0, 1.0);
    let info = SourceInfo::default();
    assert_eq!(auto_look::measured(&src, &info, &s, &[FACE]), auto_look::measured(&src, &info, &s, &[]));
}

/// A detector looks at the photo as `mask.inputImage` draws it: turned as the photo is, never flipped.
#[test]
fn a_face_is_found_again_in_a_turned_and_a_flipped_photo() {
    let ([x0, y0, x1, y1], dark) = ([0.05, 0.1, 0.3, 0.5], [0.05, 0.036, 0.029]);
    let src = photo(|x, y| if (x0..x1).contains(&f64::from(x)) && (y0..y1).contains(&f64::from(y)) { dark } else { [0.7 * texture(x, y); 3] });
    let light = |s: &DevelopSettings, face: [f64; 4]| auto_look::measured(&src, &SourceInfo::default(), s, &[face]).light;
    let near =
        |a: &lightcraft_develop::Light, b: &lightcraft_develop::Light| (a.exposure - b.exposure).abs() < 0.1 && (a.shadows - b.shadows).abs() <= 5.0;
    let upright = light(&DevelopSettings::default(), [x0, y0, x1, y1]);
    let turned = DevelopSettings { orientation: lightcraft_geom::Orientation::Rotate90, ..Default::default() };
    assert!(near(&light(&turned, [1.0 - y1, x0, 1.0 - y0, x1]), &upright), "the box is of the turned photo");
    assert!(!near(&light(&turned, [x0, y0, x1, y1]), &upright), "the same numbers are another place there");
    let mut flipped = DevelopSettings::default();
    flipped.crop.flip_h = true;
    assert!(near(&light(&flipped, [x0, y0, x1, y1]), &upright), "a flip does not move the box");
    assert!(!near(&light(&flipped, [1.0 - x1, y0, 1.0 - x0, y1]), &upright), "the mirrored box is another place");
}

#[test]
fn highlights_come_down_only_when_they_are_about_to_blow_out() {
    let sky = photo(|x, y| if y < 0.3 { [0.93 + 0.07 * (texture(x, y) - 1.0); 3] } else { ordinary(x, y).map(|v| v * 0.4) });
    assert!(auto(&sky).light.highlights <= -15.0, "{:?}", auto(&sky).light);
    let soft = photo(|x, y| ordinary(x, y).map(|v| (v * 0.6).min(0.45)));
    assert_eq!(auto(&soft).light.highlights, 0.0, "{:?}", auto(&soft).light);
}

#[test]
fn a_flat_photo_gets_contrast_and_a_harsh_one_none() {
    let fog = auto(&photo(|x, y| [0.3 + 0.1 * x * texture(x, y); 3]));
    let harsh = auto(&photo(|x, y| [if x < 0.5 { 0.01 } else { 0.8 } * texture(x, y); 3]));
    assert!(fog.light.contrast >= 10.0 && harsh.light.contrast <= 0.0, "{:?} {:?}", fog.light, harsh.light);
    // and fog stays fog: its darkest tones don't turn black
    let src = photo(|x, y| [0.3 + 0.1 * x * texture(x, y); 3]);
    assert!(lightness(&src, &fog, [0.0, 0.0, 0.1, 1.0]) > 80.0);
}

#[test]
fn vibrance_follows_the_colour_the_photo_has() {
    let tinted = |k: f32| {
        photo(move |x, y| ordinary(x, y).map(|v| v * 0.6)).map(|p| {
            let m = (p[0] + p[1] + p[2]) / 3.0;
            p.map(|v| (m + (v - m) * k).max(0.0))
        })
    };
    let (grey, dull, strong) = (auto(&tinted(0.0)), auto(&tinted(0.6)), auto(&tinted(3.0)));
    assert_eq!(grey.color.vibrance, 0.0, "a photo without colour gets none");
    assert!(dull.color.vibrance > strong.color.vibrance + 5.0, "{} {}", dull.color.vibrance, strong.color.vibrance);
}

/// A room under a light of `cast`: grey and white walls from shade to light, a plant and a wooden floor.
fn under(cast: [f32; 3]) -> Rgb32f {
    photo(move |x, y| {
        let v = (0.012 + 0.6 * x.powf(2.0)) * texture(x, y);
        let p = if y > 0.85 {
            [v * 0.5, v * 0.35, v * 0.22]
        } else if y < 0.15 {
            [v * 0.3, v * 0.5, v * 0.2]
        } else {
            [v; 3]
        };
        std::array::from_fn(|i| p[i] * cast[i])
    })
}

#[test]
fn a_clear_cast_is_taken_out_and_nothing_else_is() {
    let gap = |src: &Rgb32f, s: &DevelopSettings| {
        let img = render(src, &SourceInfo::default(), s, &RenderRequest::fit(W, H)).image;
        let p = img.get(W * 3 / 4, H * 55 / 100); // a grey of the scene
        (f64::from(p[2]) - f64::from(p[0])).abs() + (f64::from(p[1]) - (f64::from(p[0]) + f64::from(p[2])) / 2.0).abs()
    };
    for cast in [[0.85, 1.0, 1.2], [0.93, 1.05, 0.93]] {
        let src = under(cast);
        let d = auto(&src);
        assert_eq!(d.wb.mode, WbMode::Custom, "cast {cast:?} is seen");
        let (before, after) = (gap(&src, &DevelopSettings::default()), gap(&src, &d));
        assert!(after < 0.6 * before, "cast {cast:?}: {before} -> {after}");
    }
    assert_eq!(auto(&under([1.0; 3])).wb, DevelopSettings::default().wb, "a neutral photo");
    // leaves fill dark, middle and light tones with one shade, but the light on the water between them is white
    let leaves = photo(|x, y| {
        let v = (0.012 + 0.3 * x.powf(2.0)) * texture(x, y);
        if x > 0.85 { [0.7 * texture(x, y); 3] } else { [v * 0.86, v, v * 0.84] }
    });
    assert_eq!(auto(&leaves).wb, DevelopSettings::default().wb, "foliage is not a green light");
    // a sunset: orange light over a blue dusk
    let sunset = photo(|x, y| if y < 0.5 { [0.8, 0.35 + 0.1 * x, 0.08] } else { [0.03, 0.035, 0.06] }.map(|v: f32| v * texture(x, y)));
    assert_eq!(auto(&sunset).wb, DevelopSettings::default().wb, "a sunset keeps its colour");
}

#[test]
fn a_white_balance_somebody_chose_stays() {
    let mut s = DevelopSettings::default();
    s.wb.mode = WbMode::Custom;
    s.wb.temp = 7000.0;
    let d = auto_look::measured(&under([0.85, 1.0, 1.2]), &SourceInfo::default(), &s, &[]);
    assert_eq!(d.wb, s.wb);
}

#[test]
fn auto_again_changes_nothing() {
    for src in [photo(ordinary), under([0.85, 1.0, 1.2]), photo(|x, y| ordinary(x, y).map(|v| v * 0.1))] {
        let once = auto(&src);
        assert_eq!(auto_look::measured(&src, &SourceInfo::default(), &once, &[]), once);
    }
}

#[test]
fn the_look_on_top_and_the_old_values_do_not_matter() {
    let src = photo(ordinary);
    let mut s = DevelopSettings::default();
    s.light.exposure = 2.0;
    s.light.contrast = -40.0;
    s.effects.clarity = 60.0;
    s.vignette.amount = -80.0;
    let info = SourceInfo::default();
    assert_eq!(auto_look::measured(&src, &info, &s, &[]).light, auto(&src).light);
}

#[test]
fn damaged_pixels_and_odd_faces_are_survived() {
    let info = SourceInfo::default();
    let d = DevelopSettings::default();
    for src in [Rgb32f::new(0, 0), Rgb32f::new(0, 5), Rgb32f::filled(8, 8, [f32::NAN; 3]), Rgb32f::filled(600, 600, [f32::INFINITY; 3])] {
        assert_eq!(auto_look::measured_tone(&src, &info, &d, &[FACE]), AutoTone::default());
        assert_eq!(auto_look::clear_cast(&src, &info), None);
    }
    // broken pixels count for nothing
    let clean = photo(ordinary);
    let speckled = Rgb32f::from_fn(W, H, |x, y| if (x * 7 + y * 13) % 97 == 0 { [f32::NAN, 0.2, f32::INFINITY] } else { clean.get(x, y) });
    let (a, b) = (auto(&clean).light, auto(&speckled).light);
    assert!((a.exposure - b.exposure).abs() <= 0.1 && (a.contrast - b.contrast).abs() <= 4.0, "{a:?} {b:?}");
    let odd =
        [[f64::NAN; 4], [f64::INFINITY, 0.0, 1.0, 1.0], [0.5, 0.5, 0.5, 0.5], [1.0, 1.0, 0.0, 0.0], [-9e99, -9e99, 9e99, 9e99], [2.0, 2.0, 3.0, 3.0]];
    for src in [clean, Rgb32f::filled(1, 1, [0.2; 3]), Rgb32f::filled(4000, 1, [0.2; 3]), Rgb32f::filled(3, 3, [1e30, -1e30, 0.0])] {
        let l = auto_with(&src, &odd).light;
        assert!([l.exposure, l.contrast, l.highlights, l.shadows, l.whites, l.blacks].iter().all(|v| v.is_finite()), "{l:?}");
    }
}
