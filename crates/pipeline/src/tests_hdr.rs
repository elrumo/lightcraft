//! HDR editing: the HDR render ([`OutputDepth::F32Hdr`]) and the SDR rendition every other render uses.

use lightcraft_develop::DevelopSettings;
use lightcraft_raster::Rgb32f;

use crate::{DeepSamples, OutputDepth, RenderRequest, SourceInfo, render};

fn sunset() -> Rgb32f {
    let lib = lightcraft_scenes::demo_library();
    let s = lib.iter().find(|s| s.kind == lightcraft_scenes::Kind::OceanSunset).map(|s| s.render(240, 160));
    s.unwrap_or_else(|| lib[0].render(240, 160))
}

fn raw() -> SourceInfo {
    SourceInfo { raw: true, ..Default::default() }
}

fn hdr_on(max_ev: f64) -> DevelopSettings {
    let mut s = DevelopSettings::default();
    s.hdr.enabled = true;
    s.hdr.max_ev = max_ev;
    s
}

fn deep(src: &Rgb32f, s: &DevelopSettings, depth: OutputDepth) -> Vec<f32> {
    let req = RenderRequest { depth, ..RenderRequest::fit(240, 240) };
    match render(src, &raw(), s, &req).deep.map(|d| d.samples) {
        Some(DeepSamples::F32(v)) => v,
        other => panic!("expected float samples, got {other:?}"),
    }
}

#[test]
fn hdr_render_keeps_highlights_up_to_the_peak() {
    let src = sunset();
    let v = deep(&src, &hdr_on(3.0), OutputDepth::F32Hdr);
    assert!(v.iter().all(|x| x.is_finite() && (0.0..=8.0 + 1e-4).contains(x)));
    let max = v.iter().copied().fold(0.0f32, f32::max);
    assert!(max > 1.5, "the sun should rise above SDR white, max {max}");
    // a smaller headroom limit caps lower
    let v1 = deep(&src, &hdr_on(1.0), OutputDepth::F32Hdr);
    assert!(v1.iter().all(|x| *x <= 2.0 + 1e-4));
}

#[test]
fn hdr_midtones_match_the_sdr_render() {
    let src = sunset();
    let hdr = deep(&src, &hdr_on(3.0), OutputDepth::F32Hdr);
    let sdr = deep(&src, &DevelopSettings::default(), OutputDepth::F32Linear);
    // pixels whose brightest channel is a midtone (bright saturated colours legitimately differ:
    // SDR desaturates them at white, HDR keeps their colour)
    let mut n = 0;
    for (h, s) in hdr.as_chunks::<3>().0.iter().zip(sdr.as_chunks::<3>().0) {
        if s.iter().all(|v| *v < 0.15) {
            for (a, b) in h.iter().zip(s) {
                assert!((a - b).abs() < 2e-3, "{h:?} vs {s:?}");
            }
            n += 1;
        }
    }
    assert!(n > 100, "the scene should have midtones and shadows ({n})");
}

#[test]
fn hdr_keeps_the_camera_tone_curve_in_the_midtones() {
    // A raw with a fitted camera look (brighter midtones than the generic curve): its HDR render
    // used to drop the look and come out more than a stop darker than the SDR render.
    let knots = std::array::from_fn(|i| {
        let x = 0.004 * 1.18f32.powi(i as i32);
        [x, 1.0 - (-2.0 * x).exp()]
    });
    let info = SourceInfo { camera_tone: crate::tone::CameraTone::new(knots), ..raw() };
    let src = sunset();
    let render_at = |s: &DevelopSettings, depth| {
        let req = RenderRequest { depth, ..RenderRequest::fit(240, 240) };
        match render(&src, &info, s, &req).deep.map(|d| d.samples) {
            Some(DeepSamples::F32(v)) => v,
            other => panic!("expected float samples, got {other:?}"),
        }
    };
    let hdr = render_at(&hdr_on(3.0), OutputDepth::F32Hdr);
    let sdr = render_at(&DevelopSettings::default(), OutputDepth::F32Linear);
    let mut n = 0;
    for (h, s) in hdr.as_chunks::<3>().0.iter().zip(sdr.as_chunks::<3>().0) {
        if s.iter().all(|v| *v < 0.4) {
            for (a, b) in h.iter().zip(s) {
                assert!((a - b).abs() < 2e-3, "{h:?} vs {s:?}");
            }
            n += 1;
        }
    }
    assert!(n > 100, "the scene should have midtones and shadows ({n})");
    assert!(hdr.iter().any(|v| *v > 1.0), "highlights go past SDR white");
}

#[test]
fn f32hdr_without_hdr_is_the_sdr_float_render() {
    let src = sunset();
    let s = DevelopSettings::default();
    assert_eq!(deep(&src, &s, OutputDepth::F32Hdr), deep(&src, &s, OutputDepth::F32Linear));
}

#[test]
fn sdr_renders_of_an_hdr_edit_use_the_sdr_rendition() {
    let src = sunset();
    let req = RenderRequest::fit(240, 240);
    // neutral offsets: identical to the edit with HDR off
    let plain = render(&src, &raw(), &DevelopSettings::default(), &req);
    let on = render(&src, &raw(), &hdr_on(3.0), &req);
    assert_eq!(plain.image.data, on.image.data);
    // offsets apply to every SDR render
    let mut s = hdr_on(3.0);
    s.hdr.sdr_brightness = 50.0;
    s.hdr.sdr_highlights = -40.0;
    let brighter = render(&src, &raw(), &s, &req);
    let expect = render(&src, &raw(), &s.sdr_rendition(), &req);
    assert_eq!(brighter.image.data, expect.image.data);
    assert_ne!(brighter.image.data, plain.image.data);
    let r = s.sdr_rendition();
    assert!(!r.hdr.enabled && (r.light.exposure - 0.5).abs() < 1e-9 && r.light.highlights == -40.0);
}

#[test]
fn visualize_hdr_paints_only_what_rises_above_white() {
    use crate::Overlay;
    use crate::visualize::HDR_BANDS;
    let src = sunset();
    let req = RenderRequest { overlay: Overlay::HdrRange, ..RenderRequest::fit(240, 240) };
    let banded = |p: &[u8; 4]| HDR_BANDS.iter().any(|b| (0..3).all(|k| (p[k] as i32 - b[k] as i32).abs() < 70) && p[0] > p[2] + 40);
    let on = render(&src, &raw(), &hdr_on(3.0), &req);
    let n = on.image.data.iter().filter(|p| banded(p)).count();
    assert!(n > 0 && n < on.image.data.len() / 3, "{n} banded pixels");
    // the rest is grey
    assert!(on.image.data.iter().filter(|p| !banded(p)).all(|p| p[0] == p[1] && p[1] == p[2]));
    // HDR off: the overlay draws nothing
    let off = render(&src, &raw(), &DevelopSettings::default(), &req);
    let plain = render(&src, &raw(), &DevelopSettings::default(), &RenderRequest::fit(240, 240));
    assert_eq!(off.image.data, plain.image.data);
}

#[test]
fn hdr_histogram_shows_the_range_above_sdr_white_on_a_fixed_scale() {
    let src = sunset();
    let req = RenderRequest::fit(240, 240);
    // SDR edits, and requests the image's own histogram describes, have none
    assert!(crate::hdr_histogram(&src, &raw(), &DevelopSettings::default(), &req).is_none());
    let mut s = hdr_on(3.0);
    s.light.exposure = 1.0;
    for other in [
        RenderRequest { depth: OutputDepth::U16, ..req },
        RenderRequest { window: Some(crate::PixelWindow { x: 0, y: 0, w: 8, h: 8 }), ..req },
        RenderRequest { proof: Some(crate::Proof::default()), ..req },
        RenderRequest { quality: crate::Quality::Draft, ..req },
    ] {
        assert!(crate::hdr_histogram(&src, &raw(), &s, &other).is_none());
    }
    let h = crate::hdr_histogram(&src, &raw(), &s, &req).expect("an HDR edit's histogram");
    let samples = deep(&src, &s, OutputDepth::F32Hdr);
    let legacy = lightcraft_raster::Histogram::of_hdr(samples.as_chunks::<3>().0, lightcraft_develop::Hdr::MAX_EV_LIMIT as f32);
    assert_eq!(h, legacy);
    let bins = h.hdr.expect("HDR bins");
    assert_eq!(bins.stops, lightcraft_develop::Hdr::MAX_EV_LIMIT as f32, "the whole HDR range");
    assert!(h.above_sdr() > 0.0, "highlights above SDR white: {}", h.above_sdr());
    assert!(h.total > 0);
    // the scale doesn't follow the headroom limit (a damaged one included); the content does
    let highest = |h: &lightcraft_raster::Histogram| h.luma.iter().rposition(|&n| n > 0).unwrap_or(0);
    let top3 = highest(&h);
    s.hdr.max_ev = 1.5;
    let h15 = crate::hdr_histogram(&src, &raw(), &s, &req).unwrap();
    assert_eq!(h15.hdr.unwrap().stops, bins.stops);
    assert!(highest(&h15) < top3, "a lower limit pulls the highlights down: {} vs {top3}", highest(&h15));
    s.hdr.max_ev = f64::NAN;
    assert_eq!(crate::hdr_histogram(&src, &raw(), &s, &req).unwrap().hdr.unwrap().stops, bins.stops);
    // the SDR rendition's own histogram has nothing above white
    assert!(render(&src, &raw(), &hdr_on(3.0), &req).histogram.hdr.is_none());
}

/// Luminance with Rec. 2020 weights (renders into Rec. 2020).
fn luma(p: &[f32; 3]) -> f32 {
    0.2627 * p[0] + 0.678 * p[1] + 0.0593 * p[2]
}

/// Luminance with sRGB weights (renders into sRGB, the default).
fn luma709(p: &[f32; 3]) -> f32 {
    0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]
}

/// For every tone control, the HDR render and the SDR render of the same edit agree wherever the SDR
/// render is a midtone or darker, and the HDR render is never darker than the SDR one (colour above
/// white legitimately differs: SDR desaturates towards white, HDR keeps it).
#[test]
fn hdr_follows_the_sdr_render_for_every_tone_edit() {
    type Edit = (&'static str, fn(&mut DevelopSettings));
    let edits: [Edit; 12] = [
        ("exposure +1", |s| s.light.exposure = 1.0),
        ("exposure -1", |s| s.light.exposure = -1.0),
        ("contrast +50", |s| s.light.contrast = 50.0),
        ("highlights -80", |s| s.light.highlights = -80.0),
        ("shadows +80", |s| s.light.shadows = 80.0),
        ("whites +60", |s| s.light.whites = 60.0),
        ("whites -60", |s| s.light.whites = -60.0),
        ("blacks -60", |s| s.light.blacks = -60.0),
        ("saturation +60", |s| s.color.saturation = 60.0),
        ("clarity +50", |s| s.effects.clarity = 50.0),
        ("vignette -50", |s| s.vignette.amount = -50.0),
        ("vignette +50", |s| s.vignette.amount = 50.0),
    ];
    let src = sunset();
    for (name, edit) in edits {
        for max_ev in [1.0, 3.0, 5.0] {
            let mut sdr_edit = DevelopSettings::default();
            edit(&mut sdr_edit);
            let mut hdr_edit = sdr_edit.clone();
            hdr_edit.hdr.enabled = true;
            hdr_edit.hdr.max_ev = max_ev;
            let (hdr, sdr) = (deep(&src, &hdr_edit, OutputDepth::F32Hdr), deep(&src, &sdr_edit, OutputDepth::F32Linear));
            let (mut n, mut above) = (0, 0);
            for (h, s) in hdr.as_chunks::<3>().0.iter().zip(sdr.as_chunks::<3>().0) {
                // (Whites on the largest and smallest channels, from process V19, lifts the others of a colour SDR clips a
                // little more than HDR, which keeps the colour: by 1.7 % of white at most here)
                let slack = if s.iter().any(|v| *v >= 1.0) { 2e-2 } else { 1e-3 };
                assert!(luma709(h) >= luma709(s) - slack, "{name} at {max_ev} EV: HDR {h:?} darker than SDR {s:?}");
                if luma709(s) < 0.3 {
                    assert!((luma709(h) - luma709(s)).abs() < 2e-3, "{name} at {max_ev} EV: {h:?} vs {s:?}");
                    n += 1;
                }
                above += usize::from(h.iter().any(|v| *v > 1.0));
            }
            assert!(n > 100, "{name}: the scene has midtones and shadows ({n})");
            assert!(above > 0 || name == "exposure -1", "{name} at {max_ev} EV: nothing above SDR white");
        }
    }
}

/// A rendered (display-referred) source, a JPEG: an HDR edit renders it as the SDR edit up to white, and
/// what an edit pushes past white (exposure, whites) survives instead of clipping.
#[test]
fn hdr_edit_of_a_display_referred_source_follows_the_sdr_render() {
    let mut src = sunset();
    src.data.iter_mut().for_each(|p| *p = p.map(|v| v.clamp(0.0, 1.0)));
    let jpeg = SourceInfo::default();
    // (Rec. 2020 output: the clamped source is inside that gamut, so no gamut mapping is in the way)
    let req = |depth| RenderRequest { depth, space: crate::OutputSpace::Rec2020, ..RenderRequest::fit(240, 240) };
    let get = |s: &DevelopSettings, d| match render(&src, &jpeg, s, &req(d)).deep.map(|d| d.samples) {
        Some(DeepSamples::F32(v)) => v,
        other => panic!("expected float samples, got {other:?}"),
    };
    for (name, exposure) in [("neutral", 0.0), ("+0.5 EV", 0.5), ("-0.5 EV", -0.5)] {
        let mut sdr_edit = DevelopSettings::default();
        sdr_edit.light.exposure = exposure;
        let mut hdr_edit = sdr_edit.clone();
        hdr_edit.hdr.enabled = true;
        hdr_edit.hdr.max_ev = 3.0;
        let (hdr, sdr) = (get(&hdr_edit, OutputDepth::F32Hdr), get(&sdr_edit, OutputDepth::F32Linear));
        let mut above = 0;
        for (h, s) in hdr.as_chunks::<3>().0.iter().zip(sdr.as_chunks::<3>().0) {
            assert!(luma(h) >= luma(s) - 1e-3, "{name}: HDR {h:?} darker than SDR {s:?}");
            // (from process V23 a raised Exposure compresses what has its largest channel past half of white in SDR,
            // `docs/process-versions.md`)
            if luma(s) < 0.5 && (exposure <= 0.0 || s.iter().all(|v| *v < 0.5)) {
                assert!((luma(h) - luma(s)).abs() < 2e-3, "{name}: {h:?} vs {s:?}");
            }
            above += usize::from(h.iter().any(|v| *v > 1.001));
        }
        assert_eq!(above > 0, exposure > 0.0, "{name}: only an edit that pushes past white has anything above it ({above})");
    }
}

/// A profile made for SDR only (`crs:SupportsHighDynamicRange="False"`) shapes the range up to SDR white: in an HDR
/// render its look's darkening vignette (a Paint Overlay at -100) darkens that part and leaves the excess above it,
/// where an ordinary profile's look darkens the whole value as before.
#[test]
fn an_sdr_only_looks_vignette_keeps_the_hdr_headroom() {
    let (w, h) = (96, 64);
    let mut src = Rgb32f::new(w, h);
    src.data.fill([6.0, 6.0, 6.0]);
    let mut look = DevelopSettings::default();
    look.vignette.amount = -100.0;
    look.vignette.style = lightcraft_develop::VignetteStyle::PaintOverlay;
    let corner_and_centre = |sdr_only: bool| {
        let mut info = raw();
        let reg = crate::imported::Registration { look: Some(crate::profiles::Look::new(&look, true)), sdr_only, ..Default::default() };
        info.profiles.set("test:sdr-only-vignette", reg);
        let mut s = hdr_on(3.0);
        // (V24: before Paint settles on a level of its own, so a corner at -100 goes to black)
        s.process = lightcraft_develop::Process::V24.version();
        s.profile.id = "test:sdr-only-vignette".into();
        s.profile.amount = 100.0;
        let req = RenderRequest { depth: OutputDepth::F32Hdr, ..RenderRequest::fit(w, h) };
        let out = render(&src, &info, &s, &req);
        let (ow, oh) = (out.image.width, out.image.height);
        let Some(DeepSamples::F32(v)) = out.deep.map(|d| d.samples) else { panic!("float samples") };
        let at = |x: usize, y: usize| v[(y * ow + x) * 3];
        (at(0, 0), at(ow / 2, oh / 2))
    };
    let (corner, centre) = corner_and_centre(true);
    assert!(centre > 1.5, "the centre is above SDR white: {centre}");
    assert!(corner < centre, "the vignette darkens: {corner} vs {centre}");
    assert!(corner >= centre - 1.0 - 1e-3, "the excess above SDR white stays: corner {corner}, centre {centre}");
    let (plain_corner, plain_centre) = corner_and_centre(false);
    assert!((plain_centre - centre).abs() < 1e-4, "{plain_centre} vs {centre}");
    assert!(plain_corner < 0.05, "an ordinary look darkens the whole value: {plain_corner}");
}

/// A profile made for SDR only at an Amount that applies none of it (0 % of a look with an Amount) is not in the
/// render: the photo's own darkening vignette darkens the whole HDR value, as with no profile. Before, the profile's
/// being made for SDR only still kept the headroom from the photo's own vignette.
#[test]
fn an_sdr_only_profile_at_no_amount_leaves_the_photos_vignette_alone() {
    let (w, h) = (96, 64);
    let mut src = Rgb32f::new(w, h);
    src.data.fill([6.0, 6.0, 6.0]);
    let mut look = DevelopSettings::default();
    look.light.contrast = 30.0;
    let corner = |profile: Option<(f64, bool)>| {
        let mut info = raw();
        let mut s = hdr_on(3.0);
        s.vignette.amount = -100.0;
        s.vignette.style = lightcraft_develop::VignetteStyle::PaintOverlay;
        s.process = lightcraft_develop::Process::V24.version();
        if let Some((amount, supports_amount)) = profile {
            let reg = crate::imported::Registration {
                look: Some(crate::profiles::Look::new(&look, supports_amount)),
                sdr_only: true,
                ..Default::default()
            };
            info.profiles.set("test:sdr-only-at-zero", reg);
            s.profile.id = "test:sdr-only-at-zero".into();
            s.profile.amount = amount;
        }
        let req = RenderRequest { depth: OutputDepth::F32Hdr, ..RenderRequest::fit(w, h) };
        let out = render(&src, &info, &s, &req);
        let Some(DeepSamples::F32(v)) = out.deep.map(|d| d.samples) else { panic!("float samples") };
        v[0]
    };
    let plain = corner(None);
    assert!(plain < 0.05, "the photo's own vignette darkens the whole value: {plain}");
    let at_zero = corner(Some((0.0, true)));
    assert!((at_zero - plain).abs() < 1e-4, "at 0 % the profile changes nothing: {at_zero} vs {plain}");
    // a profile without an Amount applies at any: the headroom stays
    assert!(corner(Some((0.0, false))) > 0.4, "a profile without an Amount is in the render: the headroom stays");
}

/// A profile made for SDR only whose look is only a master point curve, on a photo with a master curve of its own (which
/// stays: two point curves don't add up), applies nothing: the photo's own darkening vignette darkens the whole HDR
/// value at 100 % as at 0 %. With no curve of its own the look's curve applies, and the headroom stays. Before, the
/// Amount alone decided, and the photo's vignette darkened the highlights less at 100 % although nothing of the look was
/// in the render.
#[test]
fn an_sdr_only_look_the_photos_own_curve_blocks_leaves_the_photos_vignette_alone() {
    let (w, h) = (96, 64);
    let mut src = Rgb32f::new(w, h);
    src.data.fill([6.0, 6.0, 6.0]);
    let mut look = DevelopSettings::default();
    look.curve.master = vec![lightcraft_geom::Point::new(0.0, 0.1), lightcraft_geom::Point::new(1.0, 1.0)];
    let corner = |amount: f64, own_curve: bool| {
        let mut info = raw();
        let reg = crate::imported::Registration { look: Some(crate::profiles::Look::new(&look, true)), sdr_only: true, ..Default::default() };
        info.profiles.set("test:sdr-only-curve", reg);
        let mut s = hdr_on(3.0);
        s.vignette.amount = -100.0;
        s.vignette.style = lightcraft_develop::VignetteStyle::PaintOverlay;
        s.process = lightcraft_develop::Process::V24.version();
        if own_curve {
            s.curve.master = vec![lightcraft_geom::Point::new(0.0, 0.0), lightcraft_geom::Point::new(1.0, 0.9)];
        }
        s.profile.id = "test:sdr-only-curve".into();
        s.profile.amount = amount;
        let req = RenderRequest { depth: OutputDepth::F32Hdr, ..RenderRequest::fit(w, h) };
        let out = render(&src, &info, &s, &req);
        let Some(DeepSamples::F32(v)) = out.deep.map(|d| d.samples) else { panic!("float samples") };
        v[0]
    };
    let (at_zero, at_full) = (corner(0.0, true), corner(100.0, true));
    assert!((at_full - at_zero).abs() < 1e-4, "the look applies nothing: {at_full} vs {at_zero}");
    assert!(corner(100.0, false) > 0.4, "the look's curve applies: the headroom stays");
}

/// A profile made for SDR only whose look is only a master point curve, on a photo whose own master curve is that very
/// curve (as the look gives it at 100 %): the photo's curve stays and the look applies nothing, so the photo's own
/// darkening vignette darkens the whole HDR value at 100 % as at 0 %. Before, the resolved curve equalling the look's
/// counted as the look having applied, and at 100 % the vignette kept the headroom. A look curve that does apply (the
/// photo has no curve of its own) still keeps it.
#[test]
fn an_sdr_only_look_whose_curve_the_photo_already_has_leaves_the_photos_vignette_alone() {
    let (w, h) = (96, 64);
    let mut src = Rgb32f::new(w, h);
    src.data.fill([6.0, 6.0, 6.0]);
    let curve = vec![lightcraft_geom::Point::new(0.0, 0.1), lightcraft_geom::Point::new(1.0, 1.0)];
    let mut look = DevelopSettings::default();
    look.curve.master = curve.clone();
    let render_at = |amount: f64, own_curve: bool| {
        let mut info = raw();
        let reg = crate::imported::Registration { look: Some(crate::profiles::Look::new(&look, true)), sdr_only: true, ..Default::default() };
        info.profiles.set("test:sdr-only-same-curve", reg);
        let mut s = hdr_on(3.0);
        s.vignette.amount = -100.0;
        s.vignette.style = lightcraft_develop::VignetteStyle::PaintOverlay;
        s.process = lightcraft_develop::Process::V24.version();
        if own_curve {
            s.curve.master = curve.clone();
        }
        s.profile.id = "test:sdr-only-same-curve".into();
        s.profile.amount = amount;
        let applied = info.profiles.get(&s.profile.id).unwrap().applied_to(crate::profiles::resolve(&s, &info).1, amount);
        let req = RenderRequest { depth: OutputDepth::F32Hdr, ..RenderRequest::fit(w, h) };
        let out = render(&src, &info, &s, &req);
        let Some(DeepSamples::F32(v)) = out.deep.map(|d| d.samples) else { panic!("float samples") };
        (v[0], applied)
    };
    let ((at_zero, applied_at_zero), (at_full, applied_at_full)) = (render_at(0.0, true), render_at(100.0, true));
    assert!(!applied_at_zero && !applied_at_full, "the photo's own curve stays: the look applied nothing");
    assert!(at_zero < 0.05, "the photo's own vignette darkens the whole value: {at_zero}");
    assert!((at_full - at_zero).abs() < 1e-4, "the vignette is the same at 100 % as at 0 %: {at_full} vs {at_zero}");
    let (applying, applied) = render_at(100.0, false);
    assert!(applied, "a look curve that applies counts");
    assert!(applying > 0.4, "the look's curve applies: the headroom stays ({applying})");
}
