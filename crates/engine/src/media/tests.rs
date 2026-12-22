use super::*;

#[test]
fn selection_notices_borrow_the_same_mattes_as_render_facts() {
    let mut session = crate::Session::with_demo();
    let id = session.active().unwrap();
    assert!(session.source_mattes(id).is_none());
    let mattes = std::sync::Arc::new(lightcraft_pipeline::masks::Mattes::default());
    session.media.insert_source(
        id,
        SourceLevel::Thumb,
        DecodedSource::new(
            std::sync::Arc::new(lightcraft_raster::Rgb32f::new(8, 8)),
            Some(lightcraft_pipeline::SourceInfo { mattes: Some(mattes.clone()), ..Default::default() }),
        ),
    );
    assert!(std::ptr::eq(session.source_mattes(id).unwrap(), mattes.as_ref()));
    assert!(std::sync::Arc::ptr_eq(session.source_info(id).mattes.as_ref().unwrap(), &mattes));
}

/// `photo.mattes`: a frontend that draws AI masks itself gets the photo's own mattes and depth. Each matte comes back as the
/// deflated, base64 bytes it is stored in, the depth as the develop `DepthMap`; a photo with none answers an empty list, and
/// asking changes no edit.
#[test]
fn photo_mattes_gives_the_mattes_and_depth_a_source_carries() {
    use base64::Engine as _;
    use lightcraft_pipeline::masks::{MatteKind, Mattes};
    use lightcraft_raster::{Image, Plane};
    let mut s = crate::Session::with_demo();
    let with = s.active().unwrap();
    let without = s.catalog.photos().map(|p| p.id).find(|id| *id != with).unwrap();
    let sky = Image { width: 6, height: 4, data: (0..24u8).map(|i| i * 10).collect() };
    let person = Image { width: 5, height: 3, data: (0..15u8).map(|i| 255 - i * 17).collect() };
    let near = Plane { width: 7, height: 5, data: (0..35).map(|i| i as f32 / 34.0).collect() };
    let mut mattes = Mattes::default();
    mattes.push(MatteKind::Sky, sky.clone());
    mattes.push(MatteKind::Person, person.clone());
    mattes.set_depth(near.clone());
    let carry = |s: &mut crate::Session, mattes: Mattes| {
        let info = lightcraft_pipeline::SourceInfo { mattes: Some(std::sync::Arc::new(mattes)), ..Default::default() };
        let image = std::sync::Arc::new(lightcraft_raster::Rgb32f::new(8, 8));
        s.media.insert_source(with, SourceLevel::Thumb, DecodedSource::new(image, Some(info)));
    };
    carry(&mut s, mattes);
    let edit = s.catalog.photo(with).unwrap().develop.clone();

    let asked = s.execute("photo.mattes", &serde_json::json!({})).unwrap();
    assert_eq!(s.execute("photo.mattes", &serde_json::json!({"id": with.0})).unwrap(), asked, "the active photo, or by id");
    let planes = asked["mattes"].as_array().unwrap();
    assert_eq!(planes.len(), 2, "{asked}");
    for (got, kind, want) in [(&planes[0], MatteKind::Sky, &sky), (&planes[1], MatteKind::Person, &person)] {
        assert_eq!(
            (got["kind"].as_u64(), got["w"].as_u64(), got["h"].as_u64()),
            (Some(u64::from(kind.code())), Some(want.width as u64), Some(want.height as u64))
        );
        let z = base64::engine::general_purpose::STANDARD.decode(got["data"].as_str().unwrap()).unwrap();
        assert_eq!(miniz_oxide::inflate::decompress_to_vec(&z).unwrap(), want.data, "{kind:?}");
    }
    let depth: lightcraft_develop::DepthMap = serde_json::from_value(asked["depth"].clone()).unwrap();
    assert_eq!((depth.w, depth.h), (7, 5));
    let got = depth.nearness().unwrap();
    assert!(got.iter().zip(&near.data).all(|(a, b)| (a - b).abs() <= 0.5 / 255.0 + 1e-6), "{got:?}");
    assert_eq!(s.catalog.photo(with).unwrap().develop, edit, "asking changes no edit");

    // a depth plane larger than a DepthMap holds is box-reduced, aspect kept
    let mut wide = Mattes::default();
    wide.set_depth(Plane { width: 3000, height: 30, data: vec![0.5; 3000 * 30] });
    carry(&mut s, wide);
    let asked = s.execute("photo.mattes", &serde_json::json!({})).unwrap();
    let depth: lightcraft_develop::DepthMap = serde_json::from_value(asked["depth"].clone()).unwrap();
    assert_eq!((depth.w, depth.h), (2048, 20));
    assert!(depth.nearness().unwrap().iter().all(|v| (v - 0.5).abs() < 0.01));
    assert_eq!(asked["mattes"], serde_json::json!([]), "depth alone");

    // a photo whose source has neither
    assert_eq!(s.execute("photo.mattes", &serde_json::json!({"id": without.0})).unwrap(), serde_json::json!({"depth": null, "mattes": []}));
    // a photo that is not there, and no photo at all
    let e = s.execute("photo.mattes", &serde_json::json!({"id": 9999})).unwrap_err().to_string();
    assert!(e.contains("no such photo 9999"), "{e}");
    let e = crate::Session::new().execute("photo.mattes", &serde_json::json!({})).unwrap_err().to_string();
    assert!(e.contains("no photo"), "{e}");
}

/// A loupe job with a display fit returns its image shrunk to the drawn size, aspect kept;
/// a draft, and a render no larger than the drawn size, are left as rendered.
#[test]
fn a_display_fit_shrinks_the_loupe_render_to_the_drawn_size() {
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let plain = s.loupe_job(id, 1024, 1024, true).unwrap().run().rendered.unwrap().image;
    let long = plain.width.max(plain.height);
    assert!(long >= 600, "the demo renders at least 600 px at 1024: {long}");
    let fitted = s.loupe_job(id, 1024, 1024, true).unwrap().with_display_fit(400, 400).run().rendered.unwrap().image;
    assert_eq!(fitted.width.max(fitted.height), 400, "{}x{}", fitted.width, fitted.height);
    let aspect = |i: &Rgba8| i.width as f32 / i.height as f32;
    assert!((aspect(&fitted) - aspect(&plain)).abs() < 0.02, "aspect kept");
    let draft = s.loupe_job(id, 1024, 1024, true).unwrap().draft().with_display_fit(400, 400).run().rendered.unwrap().image;
    assert_eq!(draft.width.max(draft.height), long, "a draft is not shrunk");
    let same = s.loupe_job(id, 1024, 1024, true).unwrap().with_display_fit(plain.width, plain.height).run().rendered.unwrap().image;
    assert_eq!((same.width, same.height), (plain.width, plain.height), "no larger than drawn: left as rendered");
    let a = s.loupe_job(id, 1024, 1024, true).unwrap();
    let b = s.loupe_job(id, 1024, 1024, true).unwrap().with_display_fit(400, 400);
    assert_ne!(a.key, b.key, "the fit is part of the result key");
}

/// An explicit source edge (the user's Preview size): a cached view that covers the drawn size but
/// is smaller than that edge is not the render (a 2560 px view for a 3840 px request drawn at
/// 1920 px); a view that reaches the edge still is.
#[test]
fn a_cached_view_below_an_explicit_source_edge_is_not_used() {
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let job = s.loupe_job(id, 3840, 3840, true).unwrap().with_display_fit(1920, 1920);
    let (cache, key) = job.view_cache.clone().expect("the loupe keeps its view");
    assert!(cache.put_at(job.cache_generation, key, Arc::new(Rgba8::from_fn(2560, 1707, |_, _| [128, 128, 128, 255]))));
    assert!(job.cached_view().is_some(), "without an explicit edge, covering the display fit is enough");
    let explicit = job.clone().with_source_edge(3840);
    assert!(explicit.cached_view().is_none(), "a 2560 px view must not satisfy an explicit 3840 px edge through the display fit");
    assert!(cache.put_at(job.cache_generation, key, Arc::new(Rgba8::from_fn(3840, 2560, |_, _| [128, 128, 128, 255]))));
    assert!(explicit.cached_view().is_some(), "a view that reaches the explicit edge is reused");
}

#[test]
fn renders_know_the_original_size_whichever_level_they_come_from() {
    // issue #960: noise reduction works in the original's pixels, so a grid cell drawn from the
    // 512-px thumbnail level denoises like a scaled-down export
    let p = Photo::new(PhotoId(1), Source::File { path: "/photos/a.ARW".into() }, "a.ARW", "ARW", 6000, 4000, "");
    assert_eq!(source_info(&p).native_long, Some(6000));
    assert_eq!(source_info(&p).native_size, Some((6000, 4000)));
    let decoded = SourceInfo { raw: true, as_shot_temp: 4800.0, ..Default::default() };
    let thumb = DecodedSource::new(Arc::new(Rgb32f::new(8, 8)), Some(decoded.clone()));
    let info = thumb.info_or(source_info(&p));
    // (and the photo's id, which seeds film marks that vary per photo)
    assert_eq!(
        info,
        SourceInfo { native_long: Some(6000), native_size: Some((6000, 4000)), film_salt: lightcraft_pipeline::film::salt_of("1"), ..decoded },
        "the decoder's facts, the catalog's size"
    );
    let unknown = Photo::new(PhotoId(2), Source::File { path: "/photos/b.jpg".into() }, "b.jpg", "JPEG", 0, 0, "");
    assert_eq!(source_info(&unknown).native_long, None);
    assert_eq!(source_info(&unknown).native_size, None);
    assert_eq!(source_info(&Photo::new(PhotoId(3), Source::Demo { scene: 0 }, "d", "ARW", 600, 400, "")).native_long, None);
}

#[test]
fn denoise_mix_is_reserved_before_the_source_enters_the_cache() {
    let mut plain = Rgb32f::new(8, 8);
    plain.data.fill([1.0; 3]);
    let mut source = DecodedSource::new(Arc::new(plain), None);
    source.denoised = Some(Arc::new(Twin::new(Arc::new(Rgb32f::new(8, 8)))));
    let reserved = source.bytes();
    assert!(reserved >= 3 * 8 * 8 * 12);
    assert_eq!(source.image_for(0.5).to_f32().data[0], [0.5; 3]);
    assert_eq!(source.bytes(), reserved, "creating a mix cannot evade the LRU's recorded cost");
    let _ = source.image_for(0.25);
    assert_eq!(source.bytes(), reserved, "changing Amount replaces the reserved mix");
}

/// A per-pixel step on a picture in half floats ([`crate::media::per_pixel`]) works a strip of rows at a time and gives
/// the step's floats rounded once, the strips' seams included; on floats it is the step itself. A denoise mix of a
/// source in half floats stays in half floats, as does its cost (6 bytes a pixel).
#[test]
fn per_pixel_steps_keep_half_floats_and_their_strips_join_up() {
    use lightcraft_raster::{Rgb16f, SourcePixels};
    let img = Rgb32f::from_fn(37, 150, |x, y| [x as f32 / 9.0, (y as f32 * 0.07).sin(), 0.01 * (x + y) as f32]);
    let step = |p: &mut Rgb32f, y0: usize| {
        for (i, px) in p.data.iter_mut().enumerate() {
            let y = y0 + i / p.width;
            *px = [px[0] * 1.7 + y as f32 * 1e-3, px[1] - 0.2, px[2].sqrt()];
        }
    };
    let half = Rgb16f::from_f32(&img);
    let mut want = half.widen();
    step(&mut want, 0);
    let got = crate::media::per_pixel(&SourcePixels::from(half.clone()), step);
    assert!(got.as_f32().is_none());
    assert_eq!(got.to_f32().data, Rgb16f::from_f32(&want).widen().data);
    let mut floats = img.clone();
    step(&mut floats, 0);
    assert_eq!(crate::media::per_pixel(&SourcePixels::from(img.clone()), step).to_f32().data, floats.data);

    let mut source = DecodedSource::new(half.clone(), None);
    assert_eq!(source.bytes() - DecodedSource::new(Rgb16f::new(1, 1), None).bytes(), (37 * 150 - 1) * 6);
    source.denoised = Some(Arc::new(Twin::new(Rgb16f::from_f32(&Rgb32f::filled(37, 150, [1.0; 3])))));
    let mixed = source.image_for(0.5);
    assert!(mixed.as_f32().is_none());
    let (m, p) = (mixed.to_f32(), half.widen());
    assert!(m.data.iter().zip(&p.data).all(|(m, p)| (0..3).all(|k| (m[k] - (p[k] + 1.0) / 2.0).abs() <= 2e-3 * m[k].abs().max(1.0))));
}

/// Camera Matching (`lc.camera`) develops a source that carries the camera's own look in that look: its matrix
/// on the pixels, its tone curve in place of the source's. Any other profile, and a source without that look,
/// develop the plain picture. A preview's camera-look picture is kept (and counted) while the profile stays.
#[test]
fn camera_matching_develops_the_cameras_own_look() {
    use lightcraft_pipeline::{CameraMatch, profiles::CAMERA, tone::CameraTone};
    let tone = |f: fn(f32) -> f32| {
        CameraTone::new(std::array::from_fn(|i| {
            let x = 0.004 * 1.17f32.powi(i as i32);
            [x, f(x)]
        }))
        .unwrap()
    };
    let (neutral, camera) = (tone(|x| x / (1.0 + x)), tone(|x| (x / (1.0 + x)).sqrt()));
    let m = Arc::new(CameraMatch { start_hue_sat: None, matrix: lightcraft_color::Mat3::diag(2.0, 1.0, 0.5), hue_sat: None, tone: Some(camera) });
    let picture = |edge: usize| {
        let mut p = Rgb32f::new(edge, 2);
        p.data.fill([0.2, 0.3, 0.4]);
        Arc::new(p)
    };
    let edge = SourceLevel::Thumb.max_edge() + 1;
    let info = SourceInfo { raw: true, camera_tone: Some(neutral), camera_match: Some(m.clone()), ..Default::default() };
    let source = DecodedSource::new(picture(edge), Some(info.clone()));
    let base = source.bytes();
    let mut s = DevelopSettings::default();
    let (image, got) = source.develop_input(&s, SourceInfo::default());
    assert!(image.ptr_eq(&source.image) && got.camera_tone == Some(neutral), "Color: the plain picture and tone");
    s.profile.id = CAMERA.into();
    let (image, got) = source.develop_input(&s, SourceInfo::default());
    assert_eq!((image.to_f32().data[0], got.camera_tone), ([0.4, 0.3, 0.2], Some(camera)));
    assert!(image.ptr_eq(&source.develop_input(&s, SourceInfo::default()).0), "made once");
    assert_eq!(source.bytes(), base + edge * 2 * 12, "and counted");
    s.profile.id = "lc.color".into();
    let _ = source.develop_input(&s, SourceInfo::default());
    assert_eq!(source.bytes(), base, "back to Color: the kept picture goes");
    s.profile.id = CAMERA.into();
    // a thumbnail's is made each time, never kept
    let thumb = DecodedSource::new(picture(4), Some(info));
    let (a, b) = (thumb.develop_input(&s, SourceInfo::default()).0, thumb.develop_input(&s, SourceInfo::default()).0);
    assert!(a.to_f32().data[0] == [0.4, 0.3, 0.2] && !a.ptr_eq(&b) && thumb.bytes() == DecodedSource::new(picture(4), None).bytes());
    // a smart preview carries the look too (no decoder facts)
    let proxy = DecodedSource::proxy((*picture(4)).clone(), Some(neutral), Some(m), None);
    assert_eq!(proxy.develop_input(&s, SourceInfo { raw: true, ..Default::default() }).1.camera_tone, Some(camera));
    // a source without it (a JPEG, a raw that starts from the camera's look): Camera Look is Color
    let other = DecodedSource::new(picture(edge), Some(SourceInfo { camera_tone: Some(neutral), ..Default::default() }));
    let (image, got) = other.develop_input(&s, SourceInfo::default());
    assert!(image.ptr_eq(&other.image) && got.camera_tone == Some(neutral));
}

/// `photo.cameraMatch`: a frontend that develops a raw itself gets the camera look the source carries, as JSON that reads back to the
/// same `CameraMatch`; a source without one answers `null`.
#[test]
fn photo_camera_match_gives_the_look_a_source_carries() {
    use lightcraft_pipeline::{CameraMatch, tone::CameraTone};
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let mut picture = Rgb32f::new(64, 48);
    picture.data.fill([0.2, 0.3, 0.4]);
    let table = lightcraft_raw::profile::HsvTable::from_tags(&[2, 2, 1], &[0.0, 1.0, 1.0, 5.0, 0.9, 1.0, -3.0, 1.1, 1.0, 0.0, 1.0, 1.0], 0).unwrap();
    let tone = CameraTone::new(std::array::from_fn(|i| {
        let x = 0.004 * 1.17f32.powi(i as i32);
        [x, x / (1.0 + x)]
    }))
    .unwrap();
    let m = CameraMatch {
        start_hue_sat: Some(table.clone()),
        matrix: lightcraft_color::Mat3::diag(2.0, 1.0, 0.5),
        hue_sat: Some(table),
        tone: Some(tone),
    };
    let info = SourceInfo { raw: true, camera_match: Some(Arc::new(m.clone())), ..Default::default() };
    s.media.insert_source(id, SourceLevel::Preview, DecodedSource::new(Arc::new(picture.clone()), Some(info)));
    let asked = s.execute("photo.cameraMatch", &serde_json::json!({"id": id})).unwrap();
    let read: CameraMatch = serde_json::from_value(asked["match"].clone()).unwrap();
    assert_eq!(read, m, "the look reads back as it was");
    assert_eq!(asked["match"]["matrix"][0][0], 2.0, "a row-major 3 x 3");
    // a source with no such look: null
    s.media.insert_source(id, SourceLevel::Preview, DecodedSource::new(Arc::new(picture), Some(SourceInfo { raw: true, ..Default::default() })));
    assert!(s.execute("photo.cameraMatch", &serde_json::json!({"id": id})).unwrap()["match"].is_null());
    let e = s.execute("photo.cameraMatch", &serde_json::json!({"id": 9999})).unwrap_err().to_string();
    assert!(e.contains("no such photo 9999"), "{e}");
}

/// Generative Expand paints from the picture a render develops (in the camera's look for Camera Matching): the fill
/// is put in at the resample, so one painted from the plain source would show none of that look.
#[test]
fn develop_source_now_is_the_picture_a_render_develops() {
    use lightcraft_pipeline::{CameraMatch, profiles::CAMERA};
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let mut picture = Rgb32f::new(64, 48);
    picture.data.fill([0.2, 0.3, 0.4]);
    let m = Arc::new(CameraMatch { start_hue_sat: None, matrix: lightcraft_color::Mat3::diag(2.0, 1.0, 0.5), hue_sat: None, tone: None });
    let info = SourceInfo { raw: true, camera_match: Some(m), ..Default::default() };
    s.media.insert_source(id, SourceLevel::Preview, DecodedSource::new(Arc::new(picture), Some(info)));
    let (plain, _) = s.develop_source_now(id, SourceLevel::Preview).unwrap();
    assert_eq!(plain.data[0], [0.2, 0.3, 0.4], "Color: the plain picture");
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.profile.id = CAMERA.into();
    s.set_develop(id, d, "Camera Matching").unwrap();
    let (matched, info) = s.develop_source_now(id, SourceLevel::Preview).unwrap();
    assert_eq!(matched.data[0], [0.4, 0.3, 0.2], "Camera Matching: the camera's look on the pixels");
    assert!(info.camera_match.is_some());
}

fn camera_color_with_spare_tables() -> lightcraft_pipeline::CameraColor {
    let table = || lightcraft_raw::profile::HsvTable {
        hue_divisions: 1,
        sat_divisions: 2,
        val_divisions: 1,
        data: {
            let mut data = Vec::with_capacity(128);
            data.extend([[0.0, 1.0, 1.0]; 2]);
            data
        },
        srgb_value: false,
    };
    let mut tags = lightcraft_raw::ColorData::default();
    tags.profile.hue_sat_map = [Some(table()), Some(table())];
    tags.profile.look_table = Some(table());
    lightcraft_pipeline::CameraColor { tags, developed_for: lightcraft_color::D65 }
}

#[test]
fn retained_camera_color_counts_spare_table_capacity() {
    let mut color = camera_color_with_spare_tables();
    let mut points = Vec::with_capacity(64);
    points.extend([[0.0, 0.0], [1.0, 1.0]]);
    color.tags.profile.tone_curve = Some(lightcraft_raw::profile::ToneCurve { points });
    color.tags.kelvin_presets =
        lightcraft_raw::kelvin_presets::KelvinPresets::new([(2500.0, [1.0, 1.0, 3.0]), (4500.0, [2.0, 1.0, 2.0]), (6500.0, [3.0, 1.0, 1.0])]);
    assert!(color.tags.kelvin_presets.is_some());
    let mut source = DecodedSource::new(Arc::new(Rgb32f::new(8, 8)), Some(SourceInfo::default()));
    let before = source.bytes();
    source.info.as_mut().unwrap().camera_color = Some(Arc::new(color));
    let retained = 3 * 128 * std::mem::size_of::<[f32; 3]>()
        + 64 * std::mem::size_of::<[f32; 2]>()
        + 3 * std::mem::size_of::<(f32, [f32; 3])>()
        + std::mem::size_of::<lightcraft_pipeline::CameraColor>();
    assert!(source.bytes() >= before + retained, "retained capacity must count even when only two entries are used");
}

#[test]
fn retained_camera_color_and_local_tone_count_gain_capacity() {
    use lightcraft_raw::gaintable::{GainTableMap, SourcePlacement};
    let map = || {
        let mut gains = Vec::with_capacity(128);
        gains.extend([1.0; 2]);
        GainTableMap {
            points_v: 1,
            points_h: 1,
            points_n: 2,
            spacing_v: 1.0,
            spacing_h: 1.0,
            origin_v: 0.0,
            origin_h: 0.0,
            weights: [0.0, 0.0, 0.0, 1.0, 0.0],
            gamma: 1.0,
            gains,
        }
    };
    let mut color = lightcraft_pipeline::CameraColor { tags: lightcraft_raw::ColorData::default(), developed_for: lightcraft_color::D65 };
    color.tags.profile.gain_table_map = Some(map());
    let mut source = DecodedSource::new(Arc::new(Rgb32f::new(8, 8)), Some(SourceInfo::default()));
    let before = source.bytes();
    let info = source.info.as_mut().unwrap();
    info.camera_color = Some(Arc::new(color));
    info.local_tone = Some(Arc::new(lightcraft_pipeline::local_tone::LocalTone {
        map: map(),
        placement: SourcePlacement { rect: [0.0, 0.0, 1.0, 1.0], orientation: lightcraft_geom::Orientation::Normal },
    }));
    let retained = 2 * 128 * std::mem::size_of::<f32>() + std::mem::size_of::<lightcraft_pipeline::CameraColor>();
    assert_eq!(source.bytes(), before + retained, "both retained gain maps include spare capacity");
}

#[test]
fn retained_camera_color_evicts_the_oldest_thumbnail_source() {
    let color = Arc::new(camera_color_with_spare_tables());
    let source = || {
        let info = SourceInfo { camera_color: Some(color.clone()), ..Default::default() };
        DecodedSource::new(Arc::new(Rgb32f::new(1, 1)), Some(info))
    };
    let mut cache = MediaCache::default();
    cache.set_budget(8 << 10);
    cache.insert_source(PhotoId(1), SourceLevel::Thumb, source());
    assert!(cache.has_source(PhotoId(1), SourceLevel::Thumb), "one camera model fits");
    cache.insert_source(PhotoId(2), SourceLevel::Thumb, source());
    assert!(!cache.has_source(PhotoId(1), SourceLevel::Thumb), "shared models are charged to each source conservatively");
    assert!(cache.has_source(PhotoId(2), SourceLevel::Thumb), "the newest source fits after eviction");
    assert!(cache.held() <= cache.budget());
}

#[test]
fn preview_without_masks_renders_the_global_edits_and_cannot_replace_the_saved_preview() {
    use serde_json::json;
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    s.execute("develop.set", &json!({"values": {"light.exposure": 1.0}})).unwrap();
    let global = s.loupe_job(id, 128, 128, true).unwrap();
    for kind in ["radial", "linear"] {
        s.execute("mask.add", &json!({"kind": kind})).unwrap();
        s.execute("mask.adjust", &json!({"values": {"exposure": -2}})).unwrap();
    }
    let edited = s.loupe_job(id, 128, 128, true).unwrap();
    let preview = edited.clone().without_masks();
    assert_eq!(preview.settings, global.settings);
    assert_ne!(preview.key, edited.key);
    assert!(preview.view_cache.is_none() && preview.cache.is_none());
    let light = |job: RenderJob| job.run().rendered.unwrap().image.data.iter().map(|p| u64::from(p[1])).sum::<u64>();
    assert!(light(preview) > light(edited.clone()), "the darkening masks no longer affect the photo");
    let restored = s.loupe_job(id, 128, 128, true).unwrap();
    assert_eq!(restored.key, edited.key);
    assert_eq!(restored.settings, edited.settings);
}

#[test]
fn preview_without_masks_preserves_the_lens_blur_focus_selection() {
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    s.execute("mask.add", &serde_json::json!({"kind":"linear"})).unwrap();
    s.execute("mask.adjust", &serde_json::json!({"values":{"exposure":-2}})).unwrap();
    let mut settings = (*s.develop_of(id).unwrap()).clone();
    settings.lens_blur.enabled = true;
    settings.lens_blur.amount = 90.0;
    settings.lens_blur.focus_mask = s.active_mask;
    s.set_develop(id, settings, "Focus on the gradient").unwrap();
    let render = |job: RenderJob| job.run().rendered.unwrap().image.data;
    let edited = s.loupe_job(id, 256, 256, true).unwrap();
    let preview = render(edited.clone().without_masks());
    assert!(preview != render(edited), "the local exposure must disappear");

    // Hide the adjustment by hand. The gradient should still define what stays sharp.
    s.execute("mask.visible", &serde_json::json!({"visible":false})).unwrap();
    let global = render(s.loupe_job(id, 256, 256, true).unwrap());
    assert!(preview == global, "hiding adjustments must keep Lens Blur focused on the same pixels");
}

#[test]
fn hidden_grading_wheels_render_neutral_without_touching_the_photo() {
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    s.execute("develop.set", &serde_json::json!({"values": {"grading.shadows.sat": 60, "grading.highlights.sat": 40}})).unwrap();
    let job = s.loupe_job(id, 64, 64, true).unwrap();
    let same = job.clone().with_hidden_grading([false; 3]);
    assert_eq!(same.key, job.key, "nothing hidden: the job is unchanged");
    assert!(same.view_cache.is_some());
    let hidden = job.clone().with_hidden_grading([true, false, false]);
    assert_eq!(hidden.settings.grading.shadows.sat, 0.0);
    assert_eq!(hidden.settings.grading.highlights.sat, 40.0);
    assert_ne!(hidden.key, job.key, "a hidden wheel gets its own result key");
    assert!(hidden.view_cache.is_none() && hidden.cache.is_none(), "never cached as the photo's preview");
    assert_eq!(s.catalog.photo(id).unwrap().develop.grading.shadows.sat, 60.0, "the edit is untouched");
}

#[test]
fn decoder_info_survives_render_jobs_cache_and_eviction() {
    let tone = lightcraft_pipeline::tone::CameraTone::new(std::array::from_fn(|i| {
        let x = 0.01 * (i + 1) as f32;
        [x, (x * 2.0).min(0.9)]
    }))
    .unwrap();
    let info = SourceInfo { raw: true, relative_wb: true, camera_tone: Some(tone), ..Default::default() };
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let mut job = s.render_job(id, 64, 64, false, true).unwrap();
    let loaded_info = info.clone();
    job.source = SourceRef::File {
        path: "synthetic.arw".into(),
        max_edge: 64,
        loader: Some(Arc::new(move |_, _, _| {
            let mut image = Rgb32f::new(64, 64);
            image.data.fill([0.1; 3]);
            Ok((image, loaded_info.clone()))
        })),
        fallback: None,
        denoise: None,
        camera_profile: None,
        outliers: false,
        lens: None,
        reduced: None,
        catalogued: None,
        compact: None,
    };
    job.info = SourceInfo::default(); // Header facts cannot override decoder facts.
    job.settings = Arc::new(DevelopSettings::default());
    let r = job.clone().run();
    assert_eq!(r.loaded.as_ref().unwrap().info.as_ref(), Some(&info));
    let expected = lightcraft_pipeline::render(&r.loaded.as_ref().unwrap().image, &info, &job.settings, &job.request);
    assert_eq!(r.rendered.as_ref().unwrap().image.data, expected.image.data);
    s.accept(&r);
    job.source = s.media.source_ref(s.catalog.photo(id).unwrap(), job.level);
    let again = job.run();
    assert!(again.loaded.is_none());
    assert_eq!(r.rendered.unwrap().image.data, again.rendered.unwrap().image.data);
    s.media.forget(id);
    assert!(s.media.get_source(id, r.level).is_none());
}

/// A read-only render (`photo.vectorscope`) of a raw whose as-shot white the catalog has wrong changes nothing and
/// keeps no source, so the next ordinary render chooses to decode the file again and learns it; once the catalog is
/// right, a read keeps the source it decoded and the next render reuses it.
#[test]
fn a_read_leaves_the_as_shot_white_to_the_next_render() {
    let mut s = crate::Session::new();
    let id = s.catalog.alloc_photo_id();
    let mut p = Photo::new(id, Source::File { path: "/photos/DSC00002.ARW".into() }, "DSC00002.ARW", "ARW", 64, 64, "2026-01-01T00:00:00");
    p.kind = MediaKind::Raw;
    p.meta.camera = "SONY ILCE-7M3".into();
    p.as_shot_wb = Some((6500.0, 0.0));
    p.develop = Arc::new(lightcraft_develop::DevelopSettings::for_raw(6500.0, 0.0));
    s.catalog.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    let decoded = SourceInfo { raw: true, as_shot_temp: 4986.0, as_shot_tint: -2.0, ..Default::default() };
    // each render picks its own source; a file it chose to decode is read through a stand-in decoder
    let render = |s: &mut crate::Session| {
        let mut job = s.render_job(id, 64, 64, false, true).unwrap();
        let info = decoded.clone();
        let SourceRef::File { loader, .. } = &mut job.source else {
            return (false, job.run());
        };
        *loader = Some(Arc::new(move |_, _, _| Ok((Rgb32f::new(64, 64), info.clone()))));
        (true, job.run())
    };
    let (decoded_first, read) = render(&mut s);
    assert!(decoded_first, "the read decodes the file");
    s.cache_source_read_only(&read);
    assert_eq!(s.catalog.photo(id).unwrap().as_shot_wb, Some((6500.0, 0.0)), "a read writes nothing");
    let (decoded_again, shown) = render(&mut s);
    assert!(decoded_again, "the next render finds no kept source and decodes the file");
    s.accept(&shown);
    assert_eq!(s.catalog.photo(id).unwrap().as_shot_wb, Some((4986.0, -2.0)), "and learns the as-shot white");
    s.media.clear_sources();
    let (_, again) = render(&mut s);
    s.cache_source_read_only(&again);
    let (decoded_again, _) = render(&mut s);
    assert!(!decoded_again, "with nothing left to learn, a read keeps its source and the next render reuses it");
}

/// Issue #730: an ILCE-7M3 ARW from an older catalog (white balance relative to the as-shot look, 6500 / 0 as
/// its as-shot white, a Custom value on that scale) renders pixel for pixel as it did once the camera's matrices
/// give it a Kelvin scale; the decode teaches the catalog the real as-shot white (bookkeeping, not an undo step),
/// and the panel then reads As Shot in Kelvin while the stored settings keep their look.
#[test]
fn old_relative_white_balance_on_a_kelvin_camera_keeps_its_look_and_learns_the_as_shot_white() {
    use lightcraft_develop::{WbMode, WbScale};
    let mut s = crate::Session::new();
    let id = s.catalog.alloc_photo_id();
    let mut p = Photo::new(id, Source::File { path: "/photos/DSC00001.ARW".into() }, "DSC00001.ARW", "ARW", 64, 64, "2026-01-01T00:00:00");
    p.kind = MediaKind::Raw;
    p.meta.camera = "SONY ILCE-7M3".into();
    p.as_shot_wb = Some((6500.0, 0.0));
    let mut d = lightcraft_develop::DevelopSettings::for_raw(6500.0, 0.0);
    (d.wb.mode, d.wb.temp, d.wb.tint) = (WbMode::Custom, 5800.0, 3.0);
    assert_eq!(d.wb.scale, WbScale::Legacy);
    p.develop = Arc::new(d.clone());
    s.catalog.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    s.selection.ids = vec![id];
    s.selection.active = Some(id);
    // the catalog's view of the source before the file is read: Kelvin scale, as-shot white not yet known
    let header = s.source_info(id);
    assert!(header.raw && !header.relative_wb && header.legacy_relative_wb);
    assert_eq!((header.as_shot_temp, header.as_shot_tint), (6500.0, 0.0));
    // the decode: what `files::load_bytes` reports for this camera (the as-shot white through its matrices)
    let decoded = SourceInfo { raw: true, legacy_relative_wb: true, as_shot_temp: 4986.0, as_shot_tint: -2.0, ..Default::default() };
    let mut pixels = Rgb32f::new(64, 64);
    for (i, px) in pixels.data.iter_mut().enumerate() {
        let v = (i % 64) as f32 / 64.0;
        *px = [0.05 + 0.6 * v, 0.04 + 0.4 * v, 0.03 + 0.3 * v];
    }
    let mut job = s.render_job(id, 64, 64, false, true).unwrap();
    let (loaded_info, loaded_pixels) = (decoded.clone(), pixels.clone());
    job.source = SourceRef::File {
        path: "/photos/DSC00001.ARW".into(),
        max_edge: 64,
        loader: Some(Arc::new(move |_, _, _| Ok((loaded_pixels.clone(), loaded_info.clone())))),
        fallback: None,
        denoise: None,
        camera_profile: None,
        outliers: false,
        lens: None,
        reduced: None,
        catalogued: None,
        compact: None,
    };
    let undo_before = s.undo.len();
    let request = job.request;
    let mut concurrent = job.clone();
    concurrent.level = SourceLevel::Full;
    let concurrent = concurrent.run();
    let r = job.run();
    let new = r.rendered.as_ref().unwrap().image.data.clone();
    // the old pipeline: the same settings against the relative-scale source facts of an older build
    let old_info = SourceInfo { raw: true, relative_wb: true, as_shot_temp: 6500.0, as_shot_tint: 0.0, ..Default::default() };
    let old = lightcraft_pipeline::render(&pixels, &old_info, &d, &request).image.data;
    assert_eq!(new, old, "the look of an existing edit changed");
    assert_ne!(new, lightcraft_pipeline::render(&pixels, &decoded, &lightcraft_develop::DevelopSettings::for_raw(4986.0, -2.0), &request).image.data);
    // accepting the result records the as-shot white, journaled but not undoable, and the settings are untouched
    s.accept(&r);
    s.accept(&concurrent);
    assert!(s.media.has_source(id, SourceLevel::Full), "learning as-shot WB leaves a concurrent decode current");
    let p = s.catalog.photo(id).unwrap();
    assert_eq!(p.as_shot_wb, Some((4986.0, -2.0)));
    assert_eq!(*p.develop, d);
    assert_eq!(s.undo.len(), undo_before);
    assert!(s.pending_log.iter().any(|op| matches!(op, Op::SetAsShotWb { id: i, wb: Some((4986.0, -2.0)) } if *i == id)));
    assert!(!p.is_edited() || p.develop.wb.mode == WbMode::Custom);
    // the panel reads the white balance in effect in Kelvin: the value the relative edit renders as
    let info = s.source_info(id);
    assert_eq!((info.as_shot_temp, info.as_shot_tint), (4986.0, -2.0));
    let shown = lightcraft_pipeline::local::effective_wb(&info, &d);
    assert_eq!(shown, lightcraft_pipeline::local::legacy_to_kelvin(5800.0, 3.0, (4986.0, -2.0)));
    assert!(shown.0 < 4986.0 && shown.0 > 4000.0, "{shown:?}");
    // accepting again changes nothing more
    let log = s.pending_log.len();
    s.accept(&r);
    assert_eq!(s.pending_log.len(), log);
    // a catalog-only (proxy) render of the same settings before the decode gave the same pixels too
    let proxy = lightcraft_pipeline::render(&pixels, &header, &d, &request).image.data;
    assert_eq!(proxy, old, "a smart preview of an existing edit changed");
}

/// A loupe job with both caches whose original can't be read, so it renders from the Smart Preview in `dir`.
#[cfg(not(target_arch = "wasm32"))]
fn fallback_job(dir: &std::path::Path) -> RenderJob {
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let path = crate::smart::PreviewPath::new(dir, s.catalog.photo(id).unwrap());
    std::fs::create_dir_all(path.write_path().parent().unwrap()).unwrap();
    let image = Rgb32f::new(64, 64);
    std::fs::write(path.write_path(), crate::smart::encode(&image, None).unwrap()).unwrap();
    let mut job = s.loupe_job(id, 64, 64, true).unwrap();
    job.cache = s.thumb_job(id, 64).unwrap().cache;
    job.source = SourceRef::File {
        path: dir.join("offline.raw").to_string_lossy().into(),
        max_edge: 64,
        loader: None,
        fallback: Some(path),
        denoise: None,
        camera_profile: None,
        outliers: false,
        lens: None,
        reduced: None,
        catalogued: None,
        compact: None,
    };
    job
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_smart_preview_fallback_does_not_replace_the_original_render_cache() {
    let dir = crate::tests::TestDir::new("proxy-fallback-cache");
    let job = fallback_job(&dir);
    let (thumb_cache, thumb_key) = job.cache.clone().unwrap();
    let (view_cache, view_key) = job.view_cache.clone().unwrap();
    let result = job.run();
    assert!(result.rendered.is_ok());
    assert!(result.loaded.unwrap().from_proxy);
    assert!(thumb_cache.get(thumb_key).is_none());
    assert!(view_cache.get(view_key).is_none());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_build_from_a_smart_preview_fallback_keeps_nothing() {
    let dir = crate::tests::TestDir::new("proxy-fallback-build");
    let job = fallback_job(&dir);
    let (thumb_cache, thumb_key) = job.cache.clone().unwrap();
    let (view_cache, view_key) = job.view_cache.clone().unwrap();
    assert!(!crate::cmd::previews::run_photo(vec![job]));
    assert!(thumb_cache.get(thumb_key).is_none());
    assert!(view_cache.get(view_key).is_none());
}

#[test]
fn budget_evicts_least_recently_used_across_caches() {
    let img = |w: usize| Arc::new(Rgb32f::new(w, w));
    let mut m = MediaCache::default();
    let mb = 1 << 20;
    m.set_budget(30 * mb);
    // 3 previews of 12 MB (1000² × 12 B) don't fit 30 MB: the least recently used goes
    m.insert(PhotoId(1), SourceLevel::Preview, img(1000));
    m.insert(PhotoId(2), SourceLevel::Preview, img(1000));
    assert!(m.get(PhotoId(1), SourceLevel::Preview).is_some()); // 1 is now more recent than 2
    m.insert(PhotoId(3), SourceLevel::Preview, img(1000));
    assert!(m.get(PhotoId(2), SourceLevel::Preview).is_none());
    assert!(m.get(PhotoId(1), SourceLevel::Preview).is_some() && m.get(PhotoId(3), SourceLevel::Preview).is_some());
    // a thumbnail source and a rendered preview compete in the same budget
    m.insert(PhotoId(4), SourceLevel::Thumb, img(500));
    m.rendered.put(Hash128(7), Arc::new(lightcraft_raster::Rgba8::new(1000, 1000)));
    assert!(m.held() <= 30 * mb, "{}", m.held());
    // the newest preview (the one on screen) is never evicted, even alone over budget
    m.set_budget(mb);
    assert!(m.get(PhotoId(3), SourceLevel::Preview).is_some());
    assert_eq!(m.usage().1.count, 1);
    assert_eq!(m.usage().0.count, 0);
    assert_eq!(m.rendered.mem_usage().0, 0);
}

// Given Compare zoomed to 1:1 (two photos' originals), both stay decoded; back to one view,
// the least recently used goes, and the budget still evicts them like any source
#[test]
fn full_size_originals_are_kept_up_to_the_capacity() {
    let img = |w: usize| Arc::new(Rgb32f::new(w, w));
    let mut m = MediaCache::default();
    let mb = 1 << 20;
    m.set_budget(100 * mb);
    m.insert(PhotoId(1), SourceLevel::Full, img(1000));
    m.insert(PhotoId(2), SourceLevel::Full, img(1000));
    assert!(!m.has_source(PhotoId(1), SourceLevel::Full), "one original by default");
    m.set_full_capacity(2);
    m.insert(PhotoId(1), SourceLevel::Full, img(1000));
    assert!(m.has_source(PhotoId(1), SourceLevel::Full) && m.has_source(PhotoId(2), SourceLevel::Full));
    assert_eq!(m.usage().2.count, 2);
    // re-inserting a held photo replaces it instead of taking a second place
    m.insert(PhotoId(2), SourceLevel::Full, img(1000));
    assert_eq!(m.usage().2.count, 2);
    // 1 is the least recently used now
    m.set_full_capacity(1);
    assert!(!m.has_source(PhotoId(1), SourceLevel::Full) && m.has_source(PhotoId(2), SourceLevel::Full));
    m.set_full_capacity(0);
    assert_eq!(m.usage().2.count, 1, "never less than one");
    m.set_full_capacity(2);
    m.insert(PhotoId(3), SourceLevel::Full, img(1000));
    m.set_budget(15 * mb);
    assert_eq!(m.usage().2.count, 1, "the budget evicts the older original");
    assert!(m.has_source(PhotoId(3), SourceLevel::Full));
}

// Given the on-screen original alone over the budget, the photo's other sources and its neighbour's stay
// (counted, it evicted them all: each edit decoded the raw again for the thumbnail and the whole-frame render)
#[test]
fn the_on_screen_original_does_not_evict_the_other_sources() {
    let img = |w: usize| Arc::new(Rgb32f::new(w, w));
    let mut m = MediaCache::default();
    let mb = 1 << 20;
    m.set_budget(20 * mb);
    m.set_on_screen(Some(PhotoId(1)));
    m.insert(PhotoId(1), SourceLevel::Preview, img(500));
    m.insert(PhotoId(1), SourceLevel::Thumb, img(200));
    m.insert(PhotoId(1), SourceLevel::Full, img(1500)); // 27 MB
    m.insert(PhotoId(2), SourceLevel::Preview, img(500)); // a prefetched neighbour
    for (id, level) in [(1, SourceLevel::Preview), (1, SourceLevel::Thumb), (1, SourceLevel::Full), (2, SourceLevel::Preview)] {
        assert!(m.has_source(PhotoId(id), level), "{id} {level:?}");
    }
}

// A 64 MP original (797 MB as linear float) is bigger than the default cache share (768 MiB):
// evicted on insert, every pan of a zoomed view decoded the raw again. The original of the photo
// on screen stays, whatever is decoded after it (prefetched neighbours), until another is shown.
#[test]
fn the_original_on_screen_stays_even_over_budget() {
    let img = |w: usize| Arc::new(Rgb32f::new(w, w));
    let mut m = MediaCache::default();
    let mb = 1 << 20;
    m.set_budget(20 * mb);
    m.set_on_screen(Some(PhotoId(1)));
    m.insert(PhotoId(1), SourceLevel::Preview, img(500));
    m.insert(PhotoId(1), SourceLevel::Full, img(1500)); // 27 MB
    assert!(m.has_source(PhotoId(1), SourceLevel::Full));
    m.insert(PhotoId(2), SourceLevel::Preview, img(500)); // a prefetched neighbour
    m.insert(PhotoId(3), SourceLevel::Thumb, img(100));
    assert!(m.has_source(PhotoId(1), SourceLevel::Full));
    m.set_on_screen(Some(PhotoId(2)));
    assert!(!m.has_source(PhotoId(1), SourceLevel::Full));
    assert!(m.held() <= 20 * mb, "{}", m.held());
}

#[test]
fn work_gate_waits_for_room() {
    use crate::memory::WorkGate;
    let g = Arc::new(WorkGate::new(100));
    let a = g.acquire(80);
    // more than fits waits until `a` is released; urgent work never waits
    let urgent = g.acquire_urgent(500);
    assert_eq!(g.usage().0, 580);
    drop(urgent);
    let g2 = g.clone();
    let t = std::thread::spawn(move || {
        let _b = g2.acquire(50);
        g2.usage().0
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(g.usage().0, 80, "the second holder is still waiting");
    drop(a);
    assert_eq!(t.join().unwrap(), 50);
    assert_eq!(g.usage().0, 0);
    // a single holder may exceed the limit
    drop(g.acquire(1000));
}

/// Issue #2576: work weighed with saturating maths can ask for `usize::MAX` bytes. Adding to
/// that overflowed (a panic with the gate's mutex held in a debug build, a wrapped count that
/// let everything in for a release one). The count is now exact past `usize::MAX`: later work
/// waits, whichever permit is released first, and even on a gate whose limit is `usize::MAX`.
#[test]
fn work_gate_counts_past_usize_max_instead_of_overflowing() {
    use crate::memory::WorkGate;
    // a holder of one byte, on its own thread; still waiting 50 ms later
    let waiting = |g: &Arc<WorkGate>| {
        let g2 = g.clone();
        let t = std::thread::spawn(move || {
            let _b = g2.acquire(1);
            g2.usage().0
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!t.is_finished(), "the next holder waits");
        t
    };

    // the huge permit released first: the urgent one is still counted
    let g = Arc::new(WorkGate::new(100));
    let huge = g.acquire(usize::MAX);
    let urgent = g.acquire_urgent(101);
    assert_eq!(g.usage().0, usize::MAX, "reported saturated");
    drop(huge);
    assert_eq!(g.usage().0, 101);
    let t = waiting(&g);
    drop(urgent);
    assert_eq!(t.join().unwrap(), 1);
    assert_eq!(g.usage().0, 0);

    // the urgent permit released first
    let huge = g.acquire(usize::MAX);
    drop(g.acquire_urgent(1));
    assert_eq!(g.usage().0, usize::MAX);
    let t = waiting(&g);
    drop(huge);
    assert_eq!(t.join().unwrap(), 1);
    assert_eq!(g.usage().0, 0);

    // a gate without a practical limit is still full when it holds usize::MAX
    let g = Arc::new(WorkGate::new(usize::MAX));
    let huge = g.acquire(usize::MAX);
    let t = waiting(&g);
    drop(huge);
    assert_eq!(t.join().unwrap(), 1);
}

#[test]
fn work_gate_keeps_its_peak() {
    use crate::memory::WorkGate;
    let g = WorkGate::new(100);
    let background = g.acquire(60);
    let (loupe, stand_in) = (g.acquire_urgent(150), g.acquire_urgent(40));
    drop((background, loupe, stand_in));
    drop(g.acquire(30));
    assert_eq!(g.usage().0, 0);
    // the most held at once and by how many, in all and by interactive work, after they are gone
    assert_eq!(g.peak(), (250, 3));
    assert_eq!(g.peak_urgent(), (190, 2));
}

/// An export up to a preview's size reads a picture file at that size, so its memory need counts the fitted pixels or
/// the decode's pass through the whole picture, whichever costs more, not the photo's floats: counted whole, a 2048 px
/// export of a 267 MP JPEG needed 15 GB and a phone refused it at any size. A raw, and a full-size export, count the photo.
#[test]
fn a_small_export_of_a_big_picture_counts_what_its_read_holds() {
    let (w, h) = (20_000u32, 13_336u32);
    let px = w as usize * h as usize;
    let file = |name: &str, format: &str| Photo::new(PhotoId(1), Source::File { path: format!("/photos/{name}") }, name, format, w, h, "");
    let (jpeg, png) = (file("big.jpg", "JPEG"), file("big.png", "PNG"));
    // (a progressive JPEG's coefficients, 3 bytes a pixel, cost more than the 2560 px picture it is fitted to)
    assert_eq!(export_source_pixels(&jpeg, 2048), px * 3 / 56);
    assert_eq!(export_source_pixels(&png, 2048), px * 15 / 56);
    assert_eq!(export_source_pixels(&jpeg, 8000), px, "a full-size read holds the whole picture");
    let mut raw = file("big.ARW", "ARW");
    raw.kind = MediaKind::Raw;
    assert_eq!(export_source_pixels(&raw, 2048), px);
}

#[test]
fn exports_of_at_most_half_the_size_read_a_source_of_about_that_size() {
    let s = crate::Session::with_demo();
    let p = s.catalog.photos().next().unwrap().clone();
    let long = p.width.max(p.height) as usize;
    // a quarter of the size: a source with a 12 % margin; half the size (or a few per cent over: a 4096 px export of
    // a 48 MP photo reads 4032 px, not 8064): the half-size source; well over half, the full size, or more: the whole
    assert_eq!(export_source_edge(&p, long / 4), Some((long as f64 / 4.0 * 1.12).ceil() as usize));
    assert_eq!(export_source_edge(&p, long / 2), Some(long / 2));
    assert_eq!(export_source_edge(&p, long / 2 + long / 50), Some(long / 2));
    assert_eq!(export_source_edge(&p, long * 3 / 5), None);
    assert_eq!(export_source_edge(&p, long), None);
    assert_eq!(export_source_edge(&p, long * 2), None);
    // a crop to half the photo: an export an eighth of the original's size is a quarter of the crop's, so the source
    // needs a quarter of the original (not an eighth), and a quarter-size export is half the crop's, which takes the half-size source
    let mut cropped: Photo = (*p).clone();
    let mut d = (*cropped.develop).clone();
    d.crop.geometry.rect = lightcraft_geom::Rect { x0: 0.0, y0: 0.0, x1: 0.5, y1: 0.5 };
    cropped.develop = Arc::new(d);
    assert_eq!(export_source_edge(&cropped, long / 8), Some((long as f64 / 4.0 * 1.12).ceil() as usize));
    assert_eq!(export_source_edge(&cropped, long / 4), Some(long / 2));
    assert_eq!(export_source_edge(&cropped, long * 3 / 10), None);
}

#[test]
fn a_fujifilm_raf_export_reads_binned_like_a_bayer_raw() {
    // a 39 MP X-Trans sensor on a device that can take 2 GB: its whole sensor (about 2 GB of samples) does not fit, but a
    // 2000 px export reads it binned by 3, and a full-size one (whose source binning would not shrink) reads it whole
    let mut s = crate::Session::with_demo();
    let demo = s.catalog.photos().next().unwrap().clone();
    let mut p: Photo = (*demo).clone();
    p.format = "RAF".to_string();
    p.width = 7728;
    p.height = 5152;
    s.set_export_limit(Some(2 << 30));
    assert!(export_binned_edge(&s, &p, 2000, 2000 * 1333).is_some());
    assert_eq!(export_binned_edge(&s, &p, 7728, 7728 * 5152), None);
    // the block sizes it can take: 2 would promise a read the X-Trans loader does not make, so the half-size need counts the whole
    let half = export_binned_need(&p, 3864, 3864 * 2576);
    assert_eq!(half, crate::memory::export_need(7728 * 5152, 3864 * 2576));
}

#[test]
fn levels_cover_sizes_and_large_exports_use_the_original() {
    assert_eq!(SourceLevel::for_size(256), SourceLevel::Thumb);
    assert_eq!(SourceLevel::for_size(2560), SourceLevel::Preview);
    assert_eq!(SourceLevel::for_size(2561), SourceLevel::Full);
    let mut s = crate::Session::with_demo();
    let p = s.catalog.photos().next().unwrap().clone();
    let long = p.width.max(p.height) as usize;
    assert!(long > 2560, "demo photos are camera-sized");
    // a full-size export reads the source at its native size, not an upscaled preview
    let job = s.render_job(p.id, long, long, false, true).unwrap();
    assert_eq!(job.level, SourceLevel::Full);
    match &job.source {
        SourceRef::Demo { max_edge, .. } => assert_eq!(*max_edge, long),
        _ => panic!("demo source expected"),
    }
    let loupe = s.render_job(p.id, 1600, 1600, false, true).unwrap();
    assert_eq!(loupe.level, SourceLevel::Preview);
    assert_ne!(loupe.key, s.render_job(p.id, 1600, 1600, false, true).unwrap().draft().key);
    // two photos with identical settings and size never share a result key
    let plain: Vec<_> = s.catalog.photos().filter(|p| !p.is_edited()).map(|p| p.id).take(2).collect();
    let (a, b) = (s.render_job(plain[0], 1600, 1600, false, true).unwrap(), s.render_job(plain[1], 1600, 1600, false, true).unwrap());
    assert_ne!(a.key, b.key);
}

// Issue #323: a window of a 1:1 view is its own job: the window's pixels, at the zoom scale,
// from the original, with a key of its own
#[test]
fn region_jobs_render_a_window_of_the_zoomed_frame() {
    use lightcraft_pipeline::PixelWindow;
    let mut s = crate::Session::with_demo();
    let p = s.catalog.photos().next().unwrap().clone();
    let (w, h) = (p.width as usize, p.height as usize);
    assert!(w.max(h) > 2560, "demo photos are camera-sized");
    let win = PixelWindow { x: w / 3, y: h / 3, w: 300, h: 200 };
    let job = s.region_job(p.id, w, h, win, true).unwrap();
    assert_eq!(job.level, SourceLevel::Full, "a 1:1 window reads the original");
    let img = job.run().rendered.unwrap().image;
    assert_eq!((img.width, img.height), (300, 200));
    // other windows, and the whole-frame job, never share a key
    let other = s.region_job(p.id, w, h, PixelWindow { x: win.x + 64, ..win }, true).unwrap();
    let whole = s.render_job(p.id, w, h, false, true).unwrap();
    let again = s.region_job(p.id, w, h, win, true).unwrap();
    assert_ne!(other.key, again.key);
    assert_ne!(whole.key, again.key);
    assert_eq!(s.region_job(p.id, w, h, win, true).unwrap().key, again.key, "the same window keeps its key");
    // a window never writes the photo's view preview or the thumbnail cache
    assert!(again.view_cache.is_none() && again.cache.is_none());
}

// Issue #323: a tight crop shown at its own pixels needs the original, not the 2560 px preview
#[test]
fn a_tight_crop_reads_the_source_level_its_pixels_need() {
    let mut s = crate::Session::with_demo();
    let p = s.catalog.photos().next().unwrap().clone();
    let long = p.width.max(p.height) as usize;
    assert!(long > 2560);
    let id = p.id;
    let mut d = (*s.develop_of(id).unwrap()).clone();
    // the uncropped photo at 1600 px: the preview is plenty
    assert_eq!(s.render_job(id, 1600, 1600, false, true).unwrap().level, SourceLevel::Preview);
    // a crop to 30 % of each side shown 1600 px long needs 1600 / 0.3 px of the source
    d.crop.geometry.rect = lightcraft_geom::Rect { x0: 0.2, y0: 0.2, x1: 0.5, y1: 0.5 };
    s.set_develop(id, d, "Crop").unwrap();
    assert_eq!(s.render_job(id, 1600, 1600, false, true).unwrap().level, SourceLevel::Full);
    // …but with the crop tool open (the whole photo shown) it does not
    assert_eq!(s.render_job(id, 1600, 1600, false, false).unwrap().level, SourceLevel::Preview);
    // and a crop shown small enough still reads the preview
    assert_eq!(s.render_job(id, 600, 600, false, true).unwrap().level, SourceLevel::Preview);
}

// the level follows the photo fitted into the box, not the box: a portrait canvas (an iPad's
// 2,064 x 2,752) shows a landscape photo at the canvas's width, which the preview serves
#[test]
fn the_source_level_follows_the_photo_fitted_into_the_box() {
    let mut s = crate::Session::with_demo();
    let p = s.catalog.photos().find(|p| p.width > p.height && !p.is_edited()).unwrap().clone();
    assert!(p.width > 2700, "demo photos are camera-sized");
    let level = |s: &mut crate::Session, w, h| s.render_job(p.id, w, h, false, true).unwrap().level;
    assert_eq!(level(&mut s, 2400, 4000), SourceLevel::Preview);
    assert_eq!(level(&mut s, 2700, 4000), SourceLevel::Full);
    // turned upright, in a landscape canvas
    let mut d = (*s.develop_of(p.id).unwrap()).clone();
    d.orientation = lightcraft_geom::Orientation::Rotate90;
    s.set_develop(p.id, d, "Rotate").unwrap();
    assert_eq!(level(&mut s, 4000, 2400), SourceLevel::Preview);
    assert_eq!(level(&mut s, 4000, 2700), SourceLevel::Full);
}

// Issue #2555: a turned crop reaching far past the photo (from a sidecar or an agent) is rendered
// bounded to the turned photo, so its source is sized from that bounded crop: shown 1600 px long it
// needs the preview, not the 512 px thumbnail its rect of 1000 photos across asked for
#[test]
fn a_crop_far_past_the_photo_reads_the_source_its_bounded_frame_needs() {
    let mut s = crate::Session::with_demo();
    let id = s.catalog.photos().next().unwrap().id;
    let wild = lightcraft_geom::CropGeometry { rect: lightcraft_geom::Rect::new(0.0, 0.0, 1000.0, 1000.0), angle: 5.0 };
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.crop.geometry = wild;
    s.set_develop(id, d, "Crop").unwrap();
    assert_eq!(s.render_job(id, 1600, 1600, false, true).unwrap().level, SourceLevel::Preview);
    // bounded in the frame the render bounds it in: the photo's own, or turned a quarter
    let p = s.catalog.photo(id).unwrap().clone();
    let (w, h) = (f64::from(p.width), f64::from(p.height));
    assert_ne!(w, h, "a square photo can't tell the two frames apart");
    for orientation in [lightcraft_geom::Orientation::Normal, lightcraft_geom::Orientation::Rotate90] {
        let (ow, oh) = if orientation.swaps_axes() { (h, w) } else { (w, h) };
        let mut d = lightcraft_develop::DevelopSettings { orientation, ..Default::default() };
        d.crop.geometry = wild;
        let r = wild.bounded(ow, oh).rect;
        let expected = (1600.0 * w.max(h) / (r.width() * ow).max(r.height() * oh)) as usize;
        assert_eq!(super::source::source_edge_needed(&p, &d, true, 1600), expected, "{orientation:?}");
    }
}

// …while every crop the crop tools make, turned or not, on a photo shown upright or turned a
// quarter, still asks for exactly the source its own rect needs
#[test]
fn crops_on_the_photo_keep_the_source_size_they_need() {
    use lightcraft_geom::{Orientation, crop_fit_angle};
    let s = crate::Session::with_demo();
    let p = s.catalog.photos().next().unwrap().clone();
    let (w, h) = (f64::from(p.width), f64::from(p.height));
    for orientation in [Orientation::Normal, Orientation::Rotate90] {
        let (ow, oh) = if orientation.swaps_axes() { (h, w) } else { (w, h) };
        for angle in [-45.0, -12.5, 0.0, 7.0, 45.0] {
            for aspect in [None, Some(1.0), Some(3.0), Some(0.25)] {
                let mut d = lightcraft_develop::DevelopSettings { orientation, ..Default::default() };
                d.crop.geometry = crop_fit_angle(ow, oh, angle, aspect);
                // the rect is in the photo as shown, so its pixels are counted in the turned size
                let r = d.crop.geometry.rect;
                let expected = (1600.0 * w.max(h) / (r.width() * ow).max(r.height() * oh)) as usize;
                assert_eq!(super::source::source_edge_needed(&p, &d, true, 1600), expected, "{orientation:?} {angle} {aspect:?}");
            }
        }
    }
    // a square crop of the photo turned a quarter is the photo's short side across: shown 2000 px
    // long it needs more than the 2560 px preview (counted in the unturned size, it asked for 2000)
    let mut d = lightcraft_develop::DevelopSettings { orientation: Orientation::Rotate90, ..Default::default() };
    d.crop.geometry = crop_fit_angle(h, w, 0.0, Some(1.0));
    let needed = super::source::source_edge_needed(&p, &d, true, 2000);
    assert_eq!(needed, (2000.0 * w.max(h) / w.min(h)) as usize);
    assert_eq!(SourceLevel::for_size(needed), SourceLevel::Full, "{needed}");
}

// a window whose spot reads from further away than a render can hold is refused
#[test]
fn a_region_job_is_refused_when_a_spot_reads_beyond_what_fits() {
    use lightcraft_pipeline::PixelWindow;
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let p = s.catalog.photo(id).unwrap().clone();
    let (w, h) = (p.width as usize * 8, p.height as usize * 8);
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.spots.push(lightcraft_develop::Spot {
        points: vec![lightcraft_geom::Point::new(0.2, 0.5)],
        size: 0.01,
        source_offset: Some(lightcraft_geom::Point::new(0.6, 0.0)),
        ..Default::default()
    });
    s.set_develop(id, d, "Spot").unwrap();
    let win = PixelWindow { x: (w as f64 * 0.2) as usize - 100, y: h / 2 - 100, w: 400, h: 300 };
    assert!(s.region_job(id, w, h, win, true).is_none());
    // a window elsewhere is fine
    assert!(s.region_job(id, w, h, PixelWindow { x: 5000, y: 5000, w: 400, h: 300 }, true).is_some());
}

// Issue #323: the Before side of a Before/After view at 1:1 is a window too, of the photo
// without its edits (the crop is kept), with a key of its own
#[test]
fn a_before_window_shows_the_unedited_look() {
    use lightcraft_pipeline::PixelWindow;
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let p = s.catalog.photo(id).unwrap().clone();
    let (w, h) = (p.width as usize, p.height as usize);
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.light.exposure = 2.0;
    s.set_develop(id, d, "Exposure").unwrap();
    let win = PixelWindow { x: w / 3, y: h / 3, w: 200, h: 150 };
    let after = s.region_job(id, w, h, win, true).unwrap();
    let before = s.region_job_before(id, w, h, win, true).unwrap();
    assert_ne!(after.key, before.key);
    let (a, b) = (after.run().rendered.unwrap().image, before.run().rendered.unwrap().image);
    assert_eq!((a.width, a.height), (b.width, b.height));
    let mean = |i: &Rgba8| i.data.iter().map(|p| p[1] as f64).sum::<f64>() / i.data.len() as f64;
    assert!(mean(&a) > mean(&b) + 10.0, "two stops brighter after: {} vs {}", mean(&a), mean(&b));
}

// LR-VIEW-ZOOM: what the loupe shows at 1:1 is what an export at full size writes. A window of
// the zoomed frame (the photo's own pixels) is pixel-for-pixel the export, at the centre and
// at a corner, with tone, colour and detail edits on a camera-sized photo
#[test]
fn one_to_one_window_pixels_are_export_pixels() {
    use lightcraft_pipeline::{OutputDepth, OutputSpace, PixelWindow};
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let p = s.catalog.photo(id).unwrap().clone();
    let (w, h) = (p.width as usize, p.height as usize);
    assert!(w.max(h) > 2560, "larger than the preview cap: {w}×{h}");
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.light.exposure = 0.7;
    d.light.contrast = 25.0;
    d.color.saturation = 20.0;
    s.set_develop(id, d, "Edits").unwrap();
    let export = s.render_export(id, w, h, OutputSpace::Srgb, OutputDepth::U8).unwrap().image;
    assert_eq!((export.width, export.height), (w, h), "a full-size export");
    for win in [PixelWindow { x: w / 2 - 256, y: h / 2 - 256, w: 512, h: 384 }, PixelWindow { x: 0, y: h - 300, w: 400, h: 300 }] {
        let tile = s.region_job(id, w, h, win, true).unwrap().run().rendered.unwrap().image;
        assert_eq!((tile.width, tile.height), (win.w, win.h));
        let mut worst = 0u8;
        for y in 0..win.h {
            for x in 0..win.w {
                let (a, b) = (tile.data[y * win.w + x], export.data[(win.y + y) * w + win.x + x]);
                for k in 0..3 {
                    worst = worst.max(a[k].abs_diff(b[k]));
                }
            }
        }
        assert!(worst <= 1, "window {win:?}: the 1:1 view differs from the export by up to {worst} levels");
    }
}

/// The thumbnail of a photo whose preview-level source is decoded is cut from it: the file (here
/// one nothing can decode) is not read again.
#[test]
fn a_thumbnail_is_cut_from_the_decoded_preview() {
    let mut s = crate::Session::new();
    let p = Photo::new(PhotoId(1), Source::File { path: "/nowhere/a.ARW".into() }, "a.ARW", "ARW", 2400, 1600, "");
    s.catalog.apply(lightcraft_catalog::Op::AddPhoto { photo: Box::new(p.clone()) }).unwrap();
    s.media.insert(p.id, SourceLevel::Preview, Arc::new(Rgb32f::from_fn(2400, 1600, |x, _| [x as f32 / 2400.0, 0.5, 0.25])));
    let job = s.thumb_job(p.id, 512).unwrap();
    assert!(matches!(job.source, SourceRef::Fit { .. }));
    let r = job.run();
    let thumb = r.rendered.as_ref().unwrap();
    assert_eq!((thumb.image.width, thumb.image.height), (512, 341));
    s.accept(&r);
    let cached = s.media.get(p.id, SourceLevel::Thumb).unwrap();
    assert_eq!((cached.width, cached.height), (512, 341), "a thumbnail-sized source is kept, not the preview");
}

#[test]
fn has_source_follows_what_the_session_accepted() {
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let p = s.catalog.photo(id).unwrap().clone();
    let long = p.width.max(p.height) as usize;
    assert!(!s.media.has_source(id, SourceLevel::Full));
    let r = s.render_job(id, long, long, false, true).unwrap().run();
    s.accept(&r);
    assert!(s.media.has_source(id, SourceLevel::Full));
    assert!(!s.media.has_source(id, SourceLevel::Preview));
    assert!(!s.media.has_source(PhotoId(id.0 + 1), SourceLevel::Full));
}

#[test]
fn variant_jobs_have_their_own_keys_and_hit_the_cache() {
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let mine = (*s.develop_of(id).unwrap()).clone();
    let with = |pid: &str| {
        let mut d = mine.clone();
        d.profile.id = pid.into();
        d
    };
    let (a, b) = (with("lc.vivid"), with("lc.bw.sepia"));
    let ja = s.variant_job(id, &a, 128).unwrap();
    let jb = s.variant_job(id, &b, 128).unwrap();
    assert_ne!(ja.key, jb.key, "keys differ per settings");
    assert_eq!(ja.key, s.variant_job(id, &a, 128).unwrap().key, "stable");
    assert_ne!(ja.key, s.variant_job(id, &a, 256).unwrap().key, "and per size");
    assert_ne!(ja.key, s.thumb_job(id, 128).unwrap().key, "not the photo's own thumbnail");
    assert_eq!(ja.level, SourceLevel::Thumb);
    let (cache, ck) = ja.cache.clone().unwrap();
    assert!(cache.get(ck).is_none());
    let r = ja.run();
    s.accept(&r);
    let first = r.rendered.unwrap().image;
    assert!(first.width.max(first.height) <= 128);
    assert!(cache.get(ck).is_some(), "rendered variants are cached");
    assert!(cache.get(jb.cache.as_ref().unwrap().1).is_none());
    // a second job for the same variant is served from the cache, pixel for pixel
    let again = s.variant_job(id, &a, 128).unwrap().run();
    assert!(again.loaded.is_none());
    assert_eq!(again.rendered.unwrap().image.as_bytes(), first.as_bytes());
    let other = jb.run().rendered.unwrap().image;
    assert_ne!(other.as_bytes(), first.as_bytes());
    // the photo's own settings never changed
    assert_eq!(*s.develop_of(id).unwrap(), mine);
    // hover previews: a loupe-sized job with other settings, its own key
    let pv = s.preview_job(id, 800, 600, true, &a).unwrap();
    assert_ne!(pv.key, s.render_job(id, 800, 600, false, true).unwrap().key);
    assert_eq!(*pv.settings, a);
}

/// A 42 MP Sony raw on a phone: an export up to a preview's size is read binned as it always was (its memory check now
/// says so); a bigger one of at most half the photo's size is read binned too when the whole sensor, 2.4 GB, would not fit.
/// With no limit, a fitting export, a bigger-than-half one and a maker that may be X-Trans, the whole sensor as before.
#[test]
fn a_bayer_raw_too_big_to_demosaic_whole_is_read_binned_for_a_half_size_export() {
    fn session_with(name: &str, format: &str, w: u32, h: u32) -> (crate::Session, PhotoId) {
        let mut s = crate::Session::new();
        let p = Photo::new(PhotoId(1), Source::File { path: format!("/nowhere/{name}") }, name, format, w, h, "");
        s.catalog.apply(lightcraft_catalog::Op::AddPhoto { photo: Box::new(p) }).unwrap();
        (s, PhotoId(1))
    }
    let edge_of = |s: &mut crate::Session, id: PhotoId, long: usize| match s
        .export_job(id, long, long, lightcraft_pipeline::OutputSpace::default(), lightcraft_pipeline::OutputDepth::default())
        .unwrap()
        .source
    {
        SourceRef::File { max_edge, .. } => max_edge,
        _ => panic!("the original is read from its file"),
    };
    let (gib, preview) = (1usize << 30, SourceLevel::Preview.max_edge());
    let (mut s, id) = session_with("a.ARW", "ARW", 7952, 5304);
    // no limit (a desktop): a preview's read for a small export, the whole sensor for a big one, as it always was
    assert_eq!(edge_of(&mut s, id, 2048), preview);
    assert_eq!(edge_of(&mut s, id, 3976), usize::MAX);
    // a phone's two budgets: a small export is unchanged; half the size is read at the half-size source
    s.set_export_limit(Some(2 * gib));
    assert_eq!(edge_of(&mut s, id, 2048), preview);
    assert_eq!(edge_of(&mut s, id, 3976), 3976);
    assert_eq!(edge_of(&mut s, id, 3000), (3000f64 * 1.12).ceil() as usize);
    // over half the size there is nothing to bin to; one that fits is left alone
    assert_eq!(edge_of(&mut s, id, 5000), usize::MAX);
    s.set_export_limit(Some(8 * gib));
    assert_eq!(edge_of(&mut s, id, 3976), usize::MAX, "it fits: read as before");
    // a maker that can be X-Trans bins by 3 and up: a 2000 px export is read binned and estimated so; at half the size
    // no block keeps enough of it, so what it needs is the whole sensor's (the loader reads it whole, whatever the edge)
    let (mut raf, rid) = session_with("a.RAF", "RAF", 7952, 5304);
    raf.set_export_limit(Some(2 * gib));
    assert_eq!(edge_of(&mut raf, rid, 2000), preview, "up to a preview's size it is the preview's, as for any raw");
    assert_eq!(edge_of(&mut raf, rid, 2600), (2600f64 * 1.12).ceil() as usize);
    let rp = raf.catalog.photo(rid).unwrap().clone();
    assert!(export_binned_need(&rp, 2912, 2600 * 1733) < gib);
    assert_eq!(export_binned_need(&rp, 3976, 3976 * 2652), crate::memory::export_need(7952 * 5304, 3976 * 2652));
    // the estimate follows what is read: a 2048 px export is about 1 GB binned (2.7 GB whole, which it was said to need);
    // a sensor too small to bin at a preview's size is estimated whole
    let p = s.catalog.photo(id).unwrap().clone();
    let out_px = 2048 * 1365;
    let whole = crate::memory::export_need(7952 * 5304, out_px);
    let binned = export_binned_need(&p, preview, out_px);
    assert!(whole > 2 * gib && binned < gib + gib / 8, "whole {whole}, binned {binned}");
    let small = Photo::new(PhotoId(2), Source::File { path: "/nowhere/b.ARW".into() }, "b.ARW", "ARW", 4000, 3000, "");
    assert_eq!(export_binned_need(&small, preview, out_px), crate::memory::export_need(4000 * 3000, out_px));
}

/// An export rendered in bands (windows of the output with context above and below, cut and stitched) is the whole render
/// within what a window of the whole render is: the stages that read their neighbours agree across the band seams.
#[test]
fn a_banded_export_matches_the_whole_render() {
    use lightcraft_develop::controls;
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let mut job = s.export_job(id, 5000, 5000, lightcraft_pipeline::OutputSpace::default(), lightcraft_pipeline::OutputDepth::default()).unwrap();
    let mut edits = (*job.settings).clone();
    for (control, value) in
        [("effects.clarity", 60.0), ("effects.dehaze", 30.0), ("detail.sharpenAmount", 70.0), ("light.shadows", 50.0), ("effects.texture", 40.0)]
    {
        controls::set(&mut edits, control, value);
    }
    job.settings = Arc::new(edits);
    assert!(render::bandable(&job.settings, &job.request));
    let whole = job.clone().run().rendered.unwrap().image;
    let banded = job.run_banded().rendered.unwrap().image;
    assert_eq!((banded.width, banded.height), (whole.width, whole.height));
    // (a few bands: the output is taller than one band keeps)
    assert!(banded.height > render::band_shape(banded.width, banded.height).0 * 2);
    let (mut max, mut sum) = (0u8, 0f64);
    for (a, b) in whole.data.iter().zip(&banded.data) {
        for k in 0..3 {
            let d = a[k].abs_diff(b[k]);
            max = max.max(d);
            sum += d as f64;
        }
    }
    let mean = sum / (whole.data.len() * 3) as f64;
    assert!(max <= 8 && mean <= 0.3, "banded against whole: max {max}, mean {mean:.3}");
}

/// A 39 MP photo exported at full size on a phone that gives an export two budgets (2 GB): whole it needs 6 GB, in bands
/// well under 2 GB; a picture a band cannot carry (16 bit, HDR, Lens Blur) has no such way.
#[test]
fn a_full_size_export_of_a_big_photo_fits_in_bands() {
    let gib = 1usize << 30;
    let (px, w, h) = (7728usize * 5152, 7728usize, 5152usize);
    let whole = crate::memory::export_need(px, px);
    let banded = crate::memory::export_need_banded(px, px, render::band_pixels(w, h));
    assert!(whole > 5 * gib && banded < 2 * gib, "whole {whole}, banded {banded}");
    let s = lightcraft_develop::DevelopSettings::default();
    assert!(bandable_at(&s, lightcraft_pipeline::OutputDepth::U8));
    assert!(!bandable_at(&s, lightcraft_pipeline::OutputDepth::U16));
    let mut blur = s.clone();
    blur.lens_blur.enabled = true;
    assert!(!bandable_at(&blur, lightcraft_pipeline::OutputDepth::U8));
}

/// AI Remove and Generative Expand give their models the photo in its plain light: the decode without the Camera
/// Matching look, which a render puts on the stored fill as on the photo (`SpotFill::plain`). Before, Remove read the
/// plain decode and stored the fill as if it were in the look's light, and Expand read the source with the look baked in.
#[test]
fn the_models_see_the_photo_without_the_camera_matching_look() {
    use lightcraft_pipeline::{CameraMatch, SourceInfo, profiles::CAMERA};
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let picture = lightcraft_raster::Rgb32f::from_fn(160, 120, |x, y| [0.1 + x as f32 / 300.0, 0.25, 0.1 + y as f32 / 200.0]);
    let look = CameraMatch { start_hue_sat: None, matrix: lightcraft_color::Mat3::diag(2.0, 1.0, 0.5), hue_sat: None, tone: None };
    let info = SourceInfo { raw: true, camera_match: Some(std::sync::Arc::new(look)), ..Default::default() };
    for level in [SourceLevel::Preview, SourceLevel::Full] {
        s.media.insert_source(id, level, DecodedSource::new(std::sync::Arc::new(picture.clone()), Some(info.clone())));
    }
    s.execute("spot.add", &serde_json::json!({"points": [[0.4, 0.5]], "size": 0.05})).unwrap();
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.crop.expand = true;
    d.crop.geometry.rect = lightcraft_geom::Rect::new(-0.2, 0.0, 1.0, 1.0);
    d.crop.geometry.angle = 0.001;
    let mut seen = Vec::new();
    for camera in [false, true] {
        d.profile.id = if camera { CAMERA } else { "lc.color" }.into();
        s.set_develop(id, d.clone(), "profile").unwrap();
        let job = s.erase_job_with(id, &d, 0, crate::erase::Brush::Net(std::sync::Arc::new(Unused))).unwrap();
        let canvas = s.expand_canvas(id, 256, false).unwrap();
        seen.push((job.input().image.data.clone(), canvas.png));
    }
    assert!(seen[0].0 == seen[1].0, "AI Remove's model sees the same picture with Camera Matching and without");
    assert!(seen[0].1 == seen[1].1, "Generative Expand's model sees the same picture with Camera Matching and without");
    // (the render does develop the look: the profile changes the photo)
    let (plain, _) = s.develop_source_now(id, SourceLevel::Preview).unwrap();
    assert_ne!(plain.data[0], picture.data[0]);
}

/// A network that is never asked to paint (the jobs above are only planned).
struct Unused;

impl lightcraft_erase::Painter for Unused {
    fn paint(&self, img: &Rgb32f, _hole: &[bool]) -> lightcraft_erase::Result<Rgb32f> {
        Ok(img.clone())
    }

    fn label(&self) -> &'static str {
        "unused"
    }
}

/// An export develops from a source at least twice its long edge (a 2000 px export of a 6000 px
/// photo from the original, not the 2560 px preview, which for a raw is binned and box-reduced),
/// while on-screen views keep the cheap preview.
#[test]
fn an_export_develops_from_a_source_twice_its_size() {
    use lightcraft_pipeline::{OutputDepth, OutputSpace};
    let mut s = crate::Session::with_demo();
    let id = s.active().unwrap();
    let p = s.catalog.photo(id).unwrap().clone();
    assert!(p.width.max(p.height) >= 6000, "a camera-sized demo: {}×{}", p.width, p.height);
    let job = s.export_job(id, 2000, 2000, OutputSpace::Srgb, OutputDepth::U8).unwrap();
    assert_eq!(job.level, SourceLevel::Full, "2000 px export");
    for edge in [200, 600, 1280, 1281, 2560] {
        let job = s.export_job(id, edge, edge, OutputSpace::Srgb, OutputDepth::U8).unwrap();
        assert!(job.level.max_edge() >= 2 * edge, "{edge} px export from {:?}", job.level);
    }
    assert_eq!(s.render_job(id, 1600, 1600, false, true).unwrap().level, SourceLevel::Preview, "a view keeps the preview");
}

#[test]
fn a_thumbnail_is_cut_from_the_decoded_full_source() {
    let mut s = crate::Session::new();
    let p = Photo::new(PhotoId(1), Source::File { path: "/nowhere/a.ARW".into() }, "a.ARW", "ARW", 2400, 1600, "");
    s.catalog.apply(lightcraft_catalog::Op::AddPhoto { photo: Box::new(p.clone()) }).unwrap();
    s.media.insert(p.id, SourceLevel::Full, Arc::new(Rgb32f::from_fn(2400, 1600, |x, _| [x as f32 / 2400.0, 0.5, 0.25])));
    let job = s.thumb_job(p.id, 512).unwrap();
    assert!(matches!(job.source, SourceRef::Fit { .. }));
    let r = job.run();
    let thumb = r.rendered.as_ref().unwrap();
    assert_eq!((thumb.image.width, thumb.image.height), (512, 341));
    s.accept(&r);
    let cached = s.media.get(p.id, SourceLevel::Thumb).unwrap();
    assert_eq!((cached.width, cached.height), (512, 341), "a thumbnail-sized source is kept, not the full source");
}
