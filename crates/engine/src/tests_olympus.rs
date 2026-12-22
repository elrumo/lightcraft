//! Olympus / OM System files in the engine: the `.ori` originals OM Digital Solutions writes for its High Res and
//! Pro Capture modes (an ORF container), and what a preview-only ORF imports with. Synthetic containers; the real
//! files are pinned in `crates/raw/tests/it/olympus_samsung_corpus.rs`.

use std::path::PathBuf;

use lightcraft_catalog::MediaKind;
use lightcraft_raw::testdata::OlympusOrf;
use serde_json::json;

use crate::Session;

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-olympus-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A baseline JPEG of `w × h` pixels.
fn jpeg(w: usize, h: usize) -> Vec<u8> {
    use lightcraft_codecs::{ChromaSubsampling, EncodeImage, EncodeMeta, Samples, encode_jpeg};
    let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, 128, 200]).collect();
    encode_jpeg(&EncodeImage::new(w as u32, h as u32, 3, Samples::U8(&px)), 90, ChromaSubsampling::S444, &EncodeMeta::default()).unwrap()
}

/// An Olympus container (the `IIRO` magic) for a `w × h` sensor of `bits`-bit samples whose only strip is `strip`,
/// shot with the camera turned as `orientation` says, with `preview` as its CameraSettings preview and a few Exif
/// fields (ISO 200, 1/125 s, an RGGB colour-filter layout): `lightcraft_raw::testdata::OlympusOrf`.
fn container(w: u32, h: u32, bits: u16, strip: Vec<u8>, orientation: u16, preview: &[u8]) -> Vec<u8> {
    container_framed(w, h, bits, strip, orientation, preview, None)
}

/// [`container`] shot at an aspect ratio other than 4:3: `frame` is the note's `AspectFrame`.
fn container_framed(w: u32, h: u32, bits: u16, strip: Vec<u8>, orientation: u16, preview: &[u8], frame: Option<[u16; 4]>) -> Vec<u8> {
    OlympusOrf { orientation, frame, ..OlympusOrf::new(w, h, bits, strip, preview.to_vec()) }.build()
}

/// A damaged strip of the compressed coding: its header, then far fewer bytes than the sensor's samples need.
fn compressed_strip(seed: u8) -> Vec<u8> {
    [&[0u8, 0, 0, 0, 1, 0, 0][..], &[seed; 57]].concat()
}

#[test]
fn ori_is_an_import_extension_and_a_raw_format() {
    use crate::import::{EXTENSIONS, RAW_EXTENSIONS, accept_list, is_supported};
    assert!(EXTENSIONS.contains(&"ori") && RAW_EXTENSIONS.contains(&"ori"));
    assert!(is_supported(std::path::Path::new("P5048183.ORI")) && is_supported(std::path::Path::new("/card/P5048183.ori")));
    let accept = accept_list();
    assert!(accept.contains(".ori,") && accept.contains(".ORI"), "the web picker offers them: {accept}");
}

/// A folder holding an ORI and an ORF whose compressed strips are damaged: both import as preview-only raws, shown from the
/// camera's JPEG turned the way the camera was held, with the file's metadata. A sound strip beside them develops.
#[test]
fn a_damaged_compressed_ori_imports_as_a_preview_only_raw_turned_and_described_like_an_orf() {
    let src = temp_dir("ori-compressed");
    // the camera held upright: the container says "rotate 90 degrees clockwise", the JPEG (40 × 30) carries no tag
    std::fs::write(src.join("P5048183.ORI"), container(5220, 3912, 16, compressed_strip(1), 6, &jpeg(40, 30))).unwrap();
    std::fs::write(src.join("P5048184.ORF"), container(5220, 3912, 16, compressed_strip(2), 6, &jpeg(40, 30))).unwrap();
    std::fs::write(src.join("P5048185.ORI"), crate::files::tests::compressed_orf()).unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [src.to_string_lossy()]})).unwrap();
    assert_eq!(r["scanned"], 3, "{r}");
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(3), "{r}");
    let by_name = |name: &str| s.catalog.photos().find(|p| p.file_name == name).unwrap_or_else(|| panic!("{name} not imported")).clone();
    let (ori, orf) = (by_name("P5048183.ORI"), by_name("P5048184.ORF"));
    for p in [&ori, &orf] {
        assert_eq!(p.kind, MediaKind::Raw, "{}", p.file_name);
        assert_eq!((p.width, p.height), (30, 40), "{}: the preview, turned", p.file_name);
        assert!(p.meta.camera.contains("E-M10 Mark II"), "{}: {}", p.file_name, p.meta.camera);
        assert_eq!(p.meta.iso, Some(200), "{}", p.file_name);
        assert!(!p.develops_raw(), "{}: shown from the camera's JPEG", p.file_name);
    }
    assert_eq!(ori.format, "ORI");
    assert_eq!(orf.format, "ORF");
    for p in [&ori, &orf] {
        assert!(p.preview_only.as_deref().is_some_and(|why| why.contains("ORF compressed strip")), "{:?}", p.preview_only);
    }
    let sound = by_name("P5048185.ORI");
    assert_eq!(sound.format, "ORI");
    assert!(sound.develops_raw(), "{:?}", sound.preview_only);
    // the loupe draws it from that JPEG
    let id = ori.id;
    assert!(s.render_job(id, 30, 40, false, true).unwrap().run().rendered.is_ok());
    let _ = std::fs::remove_dir_all(&src);
}

/// An ORI whose strip is one of the uncompressed layouts is developed from its sensor data like an ORF would be: the
/// container, not the extension, decides. It keeps the `ORI` name and, as every Olympus file without colour matrices,
/// edits white balance relative to its as-shot look.
#[test]
fn an_ori_with_an_uncompressed_strip_develops_as_a_raw() {
    let src = temp_dir("ori-uncompressed");
    let (w, h) = (16u32, 8u32);
    let words: Vec<u8> = (0..w * h).flat_map(|i| (((200 + i * 37) % 4000) as u16).to_le_bytes()).collect();
    std::fs::write(src.join("P5048185.ori"), container(w, h, 16, words, 1, &jpeg(40, 30))).unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [src.to_string_lossy()]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(1), "{r}");
    let p = s.catalog.photos().next().unwrap().clone();
    assert_eq!((p.kind, p.format.as_str(), p.preview_only.as_deref()), (MediaKind::Raw, "ORI", None));
    assert_eq!((p.width, p.height), (16, 8), "the sensor's size, not the preview's");
    assert!(p.develops_raw() && p.relative_wb() && p.fitted_look(), "a raw like an ORF: look fitted to its JPEG, relative white balance");
    assert!(s.render_job(p.id, 16, 8, false, true).unwrap().run().rendered.is_ok());
    let _ = std::fs::remove_dir_all(&src);
}

/// A preview-only raw is described in its preview's frame, the one Lightroom's crop edges in a sidecar refer to: the
/// probe says how it is turned, and a sidecar's crop of the stored image's left half lands on the top half of the
/// portrait that shows it (before, the crop was read in the shown frame: the left half of the portrait).
#[test]
fn a_preview_only_raw_has_its_stored_frame_for_lightroom_crops() {
    use crate::media::ProbeInfo;
    use lightcraft_geom::Orientation;
    let landscape = container(5184, 3888, 16, compressed_strip(1), 1, &jpeg(40, 30));
    let portrait = container(5184, 3888, 16, compressed_strip(2), 6, &jpeg(40, 30));
    let probe = |name: &str, bytes: &[u8]| -> ProbeInfo { crate::files::probe_bytes(name, bytes).unwrap() };
    assert_eq!(probe("a.orf", &landscape).orientation, Some(Orientation::Normal));
    let p = probe("b.orf", &portrait);
    assert_eq!((p.width, p.height, p.orientation), (30, 40, Some(Orientation::Rotate90)));
    assert_eq!(p.stored_frame().map(|f| (f.width, f.height)), Some((40.0, 30.0)));

    let src = temp_dir("stored-frame");
    std::fs::write(src.join("b.orf"), &portrait).unwrap();
    let xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:crs="http://ns.adobe.com/camera-raw-settings/1.0/" crs:HasCrop="True" crs:CropLeft="0" crs:CropTop="0" crs:CropRight="0.5" crs:CropBottom="1" crs:CropAngle="0"/></rdf:RDF></x:xmpmeta>"#;
    std::fs::write(src.join("b.xmp"), xmp).unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [src.to_string_lossy()]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(1), "{r}");
    let rect = s.catalog.photos().next().unwrap().develop.crop.geometry.rect;
    let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
    assert!(near(rect.x0, 0.0) && near(rect.x1, 1.0) && near(rect.y0, 0.0) && near(rect.y1, 0.5), "{rect:?}");
    let _ = std::fs::remove_dir_all(&src);

    // a straightened crop is read in the stored frame too: Lightroom turns clockwise, LightCraft's angle is the other way
    let src = temp_dir("stored-frame-angle");
    std::fs::write(src.join("c.orf"), &landscape).unwrap();
    std::fs::write(src.join("c.xmp"), xmp.replace("crs:CropAngle=\"0\"", "crs:CropAngle=\"1.5\"")).unwrap();
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [src.to_string_lossy()]})).unwrap();
    let angle = s.catalog.photos().next().unwrap().develop.crop.geometry.angle;
    assert!(near(angle, -1.5), "{angle}");
    let _ = std::fs::remove_dir_all(&src);
}

/// A shot at 3:2, 16:9 or 1:1 holds the whole 4:3 sensor area and its preview, and says which frame the camera's own
/// JPEG was cut to. A preview-only photo takes that frame as its crop, as part of its import look (not an edit, Reset
/// keeps it, the crop tool can widen it) and in the shown frame, turned like the picture. A 4:3 shot, and one whose
/// frame doesn't fit its area, get no crop.
#[test]
fn an_aspect_frame_becomes_the_import_crop_of_a_preview_only_raw() {
    let src = temp_dir("aspect-frame");
    // 16:9 of a 5184 x 3888 area: the rows 484 to 3403
    let wide = [0, 484, 5183, 3403];
    let write = |name: &str, orientation: u16, seed: u8, frame: Option<[u16; 4]>| {
        std::fs::write(src.join(name), container_framed(5184, 3888, 16, compressed_strip(seed), orientation, &jpeg(40, 30), frame)).unwrap();
    };
    write("landscape.orf", 1, 1, Some(wide));
    write("portrait.orf", 6, 2, Some(wide));
    write("four-three.orf", 1, 3, Some([0, 0, 5183, 3887]));
    write("damaged.orf", 1, 4, Some([0, 484, 6000, 3403]));
    write("none.orf", 1, 5, None);
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [src.to_string_lossy()]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(5), "{r}");
    let photo = |name: &str| s.catalog.photos().find(|p| p.file_name == name).unwrap().clone();
    let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
    let (top, bottom) = (484.0 / 3888.0, 3404.0 / 3888.0);

    let p = photo("landscape.orf");
    let r = p.develop.crop.geometry.rect;
    assert!(near(r.x0, 0.0) && near(r.x1, 1.0) && near(r.y0, top) && near(r.y1, bottom), "{r:?}");
    assert!(!p.is_edited(), "an import look, not an edit");
    assert!(p.develop_is(p.import_defaults()));

    // the camera held upright (stored image turned 90 degrees clockwise): the frame's rows become columns
    let p = photo("portrait.orf");
    let r = p.develop.crop.geometry.rect;
    assert!(near(r.y0, 0.0) && near(r.y1, 1.0) && near(r.x0, 1.0 - bottom) && near(r.x1, 1.0 - top), "{r:?}");
    assert!(!p.is_edited());

    for name in ["four-three.orf", "damaged.orf", "none.orf"] {
        let p = photo(name);
        assert_eq!(p.develop.crop.geometry.rect, lightcraft_geom::Rect::UNIT, "{name}");
        assert!(p.import_look.is_none(), "{name}");
    }
    let _ = std::fs::remove_dir_all(&src);
}

/// A raw that decodes (here an uncompressed 16-bit ORF; the same holds for a decoded ORI) takes the aspect frame of a
/// 16:9 shot as its import crop too: the whole 4:3 area is developed, the camera's own JPEG is cut to the frame.
#[test]
fn an_aspect_frame_becomes_the_import_crop_of_a_decoded_raw() {
    let src = temp_dir("aspect-frame-decoded");
    // a 48 x 36 sensor, all of it the valid area; 16:9 is its rows 4 to 30
    let words: Vec<u8> = (0..48u32 * 36).flat_map(|i| (((200 + i * 37) % 4000) as u16).to_le_bytes()).collect();
    let write = |name: &str, orientation: u16, frame: Option<[u16; 4]>| {
        std::fs::write(src.join(name), container_framed(48, 36, 16, words.clone(), orientation, &jpeg(40, 30), frame)).unwrap();
    };
    write("wide.ori", 1, Some([0, 4, 47, 30]));
    write("upright.orf", 8, Some([0, 4, 47, 30]));
    write("four-three.orf", 1, None);
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [src.to_string_lossy()]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(3), "{r}");
    let photo = |name: &str| s.catalog.photos().find(|p| p.file_name == name).unwrap().clone();
    let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
    let (top, bottom) = (4.0 / 36.0, 31.0 / 36.0);

    let p = photo("wide.ori");
    assert!(p.develops_raw() && (p.width, p.height) == (48, 36), "the whole area is developed");
    let r = p.develop.crop.geometry.rect;
    assert!(near(r.x0, 0.0) && near(r.x1, 1.0) && near(r.y0, top) && near(r.y1, bottom), "{r:?}");
    assert!(!p.is_edited());
    let wide_id = p.id;

    // held upright the other way (EXIF 8, a quarter turn anticlockwise): the frame's rows become columns
    let p = photo("upright.orf");
    let r = p.develop.crop.geometry.rect;
    assert!(near(r.y0, 0.0) && near(r.y1, 1.0) && near(r.x0, top) && near(r.x1, bottom), "{r:?}");

    let p = photo("four-three.orf");
    assert_eq!(p.develop.crop.geometry.rect, lightcraft_geom::Rect::UNIT);
    assert!(s.render_job(wide_id, 48, 36, false, true).unwrap().run().rendered.is_ok());
    let _ = std::fs::remove_dir_all(&src);
}

/// A preview-only photo whose raw later decodes (a newer LightCraft reads the file) heals as the decoded raw it is and
/// keeps the aspect crop it was imported with: the healed photo's settings are made afresh with the crop in them. (Its
/// import look is the one it was imported with, as for a photo imported with a default preset: no catalog op sets it, so
/// the photo reads as edited until Reset.)
#[test]
fn a_healed_raw_keeps_its_aspect_crop() {
    let src = temp_dir("aspect-frame-heal");
    let words: Vec<u8> = (0..48u32 * 36).flat_map(|i| (((200 + i * 37) % 4000) as u16).to_le_bytes()).collect();
    let frame = Some([0, 4, 47, 30]);
    let path = src.join("a.orf");
    std::fs::write(&path, container_framed(48, 36, 16, compressed_strip(1), 1, &jpeg(40, 30), frame)).unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [path.to_string_lossy()]})).unwrap();
    let id = lightcraft_catalog::PhotoId(r["imported"][0].as_u64().unwrap());
    assert!(s.catalog.photo(id).unwrap().preview_only.is_some());
    let crop = s.catalog.photo(id).unwrap().develop.crop.geometry.rect;
    assert_ne!(crop, lightcraft_geom::Rect::UNIT);
    // the file now decodes
    std::fs::write(&path, container_framed(48, 36, 16, words, 1, &jpeg(40, 30), frame)).unwrap();
    s.media.forget(id);
    let job = s.loupe_job(id, 48, 36, true).unwrap();
    let r = job.run();
    assert!(r.rendered.is_ok());
    s.accept(&r);
    let p = s.catalog.photo(id).unwrap();
    assert!(p.develops_raw(), "healed");
    assert_eq!(p.develop.crop.geometry.rect, crop, "the frame is still the crop");
    let _ = std::fs::remove_dir_all(&src);
}

/// The E-1 corpus file's twelve `WB_RBLevels<K>` (red and blue gain against green at 256), at `PRESET_KELVIN`.
const E1_TABLE: [[u16; 2]; 12] =
    [[254, 491], [278, 446], [302, 411], [322, 384], [531, 414], [368, 338], [470, 330], [402, 308], [432, 286], [468, 262], [538, 270], [522, 228]];

/// A 48 x 36 uncompressed raw of `model` with [`E1_TABLE`] in its maker note and `as_shot` as its gains.
fn with_presets(model: &str, as_shot: [u16; 2], seed: u32) -> Vec<u8> {
    let words: Vec<u8> = (0..48u32 * 36).flat_map(|i| (((200 + i * 37 + seed * 5) % 4000) as u16).to_le_bytes()).collect();
    OlympusOrf { model: model.into(), as_shot: Some(as_shot), presets: Some(E1_TABLE), ..OlympusOrf::new(48, 36, 16, words, jpeg(40, 30)) }.build()
}

/// A body whose maker note holds the camera's own white-balance presets edits white balance in Kelvin: the as-shot gains
/// of a shot at each preset import as that preset's temperature, the photo's scale is Kelvin, and a body without a table
/// (the E-20) keeps the relative scale. A raw shown from its JPEG has no white balance to change, whatever the camera.
#[test]
fn a_body_with_a_preset_table_edits_white_balance_in_kelvin() {
    use lightcraft_develop::WbScale;
    use lightcraft_raw::testdata::PRESET_KELVIN;
    let src = temp_dir("kelvin");
    let daylight: Vec<(usize, u16)> = PRESET_KELVIN.iter().copied().enumerate().filter(|(_, k)| ![4000, 4500, 6600].contains(k)).collect();
    for (slot, k) in &daylight {
        std::fs::write(src.join(format!("e1-{k}.orf")), with_presets("E-1", E1_TABLE[*slot], *slot as u32)).unwrap();
    }
    std::fs::write(src.join("e20.orf"), with_presets("E-20,E-20N,E-20P", E1_TABLE[8], 90)).unwrap();
    std::fs::write(src.join("compressed.orf"), container(5184, 3888, 16, compressed_strip(3), 1, &jpeg(40, 30))).unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [src.to_string_lossy()]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(daylight.len() + 2), "{r}");
    let photo = |name: &str| s.catalog.photos().find(|p| p.file_name == name).unwrap_or_else(|| panic!("{name} not imported")).clone();
    for (_, k) in &daylight {
        let p = photo(&format!("e1-{k}.orf"));
        let want = f64::from(*k);
        assert!(p.develops_raw() && !p.relative_wb(), "{k}");
        assert_eq!(p.as_shot_wb, Some((want, 0.0)), "{k}: the preset's own temperature");
        assert_eq!((p.develop.wb.temp, p.develop.wb.tint, p.develop.wb.scale), (want, 0.0, WbScale::Kelvin), "{k}");
        assert!(!p.is_edited());
    }
    let e20 = photo("e20.orf");
    assert!(e20.develops_raw() && e20.relative_wb(), "no table in the camera's list: relative");
    assert_eq!(e20.as_shot_wb, Some((6500.0, 0.0)));
    assert_eq!(e20.develop.wb.scale, WbScale::Legacy);
    let rendered = photo("compressed.orf");
    assert!(!rendered.develops_raw() && !rendered.relative_wb() && rendered.as_shot_wb.is_none(), "{:?}", rendered.preview_only);
    // the same temperature from the loupe's source, and a render goes through
    let id = photo("e1-5300.orf").id;
    assert!(s.render_job(id, 48, 36, false, true).unwrap().run().rendered.is_ok());
    let _ = std::fs::remove_dir_all(&src);
}

/// Olympus raws of the corpus that decode: their white balance is in Kelvin through the maker note's presets, the header and
/// the decode say the same, and the catalog decides the same from the camera's name. The E-1 file was shot on its 5300 K
/// preset. Skips cleanly without these CC0 files.
#[test]
fn corpus_olympus_raws_edit_white_balance_in_kelvin_through_their_presets() {
    let dir = std::env::var_os("LIGHTCRAFT_CORPUS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus"))
        .join("raw");
    for (name, kelvin) in [
        ("orf-olympus-e1.orf", Some(5300.0)),
        ("orf-olympus-e400.orf", None),
        ("orf-olympus-e-500.orf", None),
        ("orf-olympus-xz2.orf", None),
        ("orf-olympus-pen-f.orf", None),
    ] {
        let Ok(bytes) = std::fs::read(dir.join(name)) else {
            lightcraft_testkit::skip!(Corpus, "{name} absent");
            continue;
        };
        let header = crate::files::probe_bytes(name, &bytes).unwrap();
        let (_, info) = crate::files::load_bytes(&bytes, 400).unwrap();
        assert_eq!(header.as_shot_wb, Some((info.as_shot_temp, info.as_shot_tint)), "{name}");
        assert!(info.raw && !info.relative_wb && info.legacy_relative_wb, "{name}: {info:?}");
        match kelvin {
            Some(k) => assert!(
                (info.as_shot_temp - k).abs() <= 20.0 && info.as_shot_tint.abs() <= 2.0,
                "{name}: {} {}",
                info.as_shot_temp,
                info.as_shot_tint
            ),
            None => assert!(info.as_shot_temp != 6500.0 && (3000.0..8000.0).contains(&info.as_shot_temp), "{name}: {}", info.as_shot_temp),
        }
        assert!(!lightcraft_catalog::relative_wb_camera("ORF", &header.meta.camera), "{}", header.meta.camera);
    }
}

/// A 40 x 30 JPEG of one green that a wide gamut makes more saturated than sRGB does.
fn green_jpeg() -> Vec<u8> {
    use lightcraft_codecs::{ChromaSubsampling, EncodeImage, EncodeMeta, Samples, encode_jpeg};
    let px: Vec<u8> = (0..40 * 30).flat_map(|_| [90u8, 170, 90]).collect();
    encode_jpeg(&EncodeImage::new(40, 30, 3, Samples::U8(&px)), 95, ChromaSubsampling::S444, &EncodeMeta::default()).unwrap()
}

/// A body set to Adobe RGB writes Exif `ColorSpace` "uncalibrated" without the DCF's Interoperability "R03" and no ICC
/// profile in the camera JPEG: the only statement of the space is the maker note's `ColorSpace`. The preview is read in
/// Adobe RGB then (its greens come out more saturated in sRGB than the same pixels read as sRGB), and a file that says sRGB,
/// Pro Photo RGB (no space of ours) or nothing is read as before.
#[test]
fn an_olympus_preview_is_read_in_the_colour_space_the_camera_was_set_to() {
    use lightcraft_raw::PreviewColorSpace;
    let file = |color_space: Option<u16>, exif: Option<u16>| {
        let words: Vec<u8> = (0..48u32 * 36).flat_map(|i| (((200 + i * 37) % 4000) as u16).to_le_bytes()).collect();
        OlympusOrf { color_space, exif_color_space: exif, ..OlympusOrf::new(48, 36, 16, words, green_jpeg()) }.build()
    };
    let green_of = |bytes: &[u8]| {
        let img = crate::files::embedded_preview_srgb(bytes, 64).expect("the camera JPEG shows");
        let px = img.data[img.data.len() / 2];
        (px[0], px[1], px[2])
    };
    let adobe = file(Some(1), Some(0xFFFF));
    let srgb = file(Some(0), Some(1));
    assert_eq!(lightcraft_raw::embedded_preview_color_space(&adobe), Some(PreviewColorSpace::AdobeRgb));
    assert_eq!(lightcraft_raw::embedded_preview_color_space(&srgb), Some(PreviewColorSpace::Srgb));
    let (plain, wide) = (green_of(&srgb), green_of(&adobe));
    assert!((i32::from(plain.0) - 90).abs() <= 3 && (i32::from(plain.1) - 170).abs() <= 3, "read as sRGB it is the JPEG's own pixel: {plain:?}");
    assert!(wide.0 + 15 < plain.0 && wide.2 <= plain.2, "read as Adobe RGB the green is more saturated: {wide:?} against {plain:?}");
    // no statement, one that is not ours, or an Exif one alone: what the JPEG says (sRGB)
    for (maker, exif) in [(None, Some(0xFFFF)), (None, None), (Some(2), Some(0xFFFF)), (Some(7), None)] {
        let bytes = file(maker, exif);
        assert_eq!(lightcraft_raw::embedded_preview_color_space(&bytes), None, "{maker:?} {exif:?}");
        assert_eq!(green_of(&bytes), plain, "{maker:?} {exif:?}");
    }
}
