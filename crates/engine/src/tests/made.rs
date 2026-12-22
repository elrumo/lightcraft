//! The Type filter's Screenshots and Not from a camera (`library.filter {made}`), over files imported for real.

use std::path::Path;

use serde_json::json;

use crate::Session;

/// A PNG of `w` × `h`, with `exif` (TIFF-structured) when given.
fn write_png(path: &Path, w: usize, h: usize, seed: u8, exif: Option<&[u8]>) {
    let data: Vec<[u8; 4]> = (0..w * h).map(|i| [(i % w) as u8, (i / w) as u8, seed, 255]).collect();
    let img = lightcraft_raster::Rgba8 { width: w, height: h, data };
    let meta = lightcraft_codecs::EncodeMeta { exif, ..Default::default() };
    std::fs::write(path, lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &meta).unwrap()).unwrap();
}

/// Exif naming a camera.
fn camera_exif() -> Vec<u8> {
    use craft_tiff::{ByteOrder, IfdBuilder, TiffWriter, Value};
    let mut ifd0 = IfdBuilder::new();
    ifd0.set(0x010F, Value::Ascii("Apple".into()));
    ifd0.set(0x0110, Value::Ascii("iPhone SE".into()));
    TiffWriter::new(ByteOrder::Little, false).write(&[ifd0]).unwrap()
}

#[test]
fn the_type_filter_finds_screenshots_and_pictures_not_from_a_camera() {
    let src = std::env::temp_dir().join(format!("lc-made-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&src);
    std::fs::create_dir_all(&src).unwrap();
    // an iPhone SE's screenshot as Photos names it, one a Mac named, a graphic, and a camera's PNG at the same screen size
    write_png(&src.join("IMG_0001.PNG"), 640, 1136, 1, None);
    write_png(&src.join("Screenshot 2026-12-19 at 10.00.00.png"), 48, 32, 2, None);
    write_png(&src.join("graphic.png"), 64, 40, 3, None);
    write_png(&src.join("IMG_0002.PNG"), 640, 1136, 4, Some(&camera_exif()));

    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [src.to_string_lossy()]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(4), "{r}");
    let names = |s: &mut Session| {
        let mut v: Vec<String> = s.visible_cloned().iter().map(|id| s.catalog.photo(*id).unwrap().file_name.clone()).collect();
        v.sort();
        v
    };
    assert_eq!(s.catalog.photos().find(|p| p.file_name == "IMG_0002.PNG").unwrap().meta.camera, "Apple iPhone SE", "the camera was read");

    s.execute("library.filter", &json!({"made": "screenshot"})).unwrap();
    assert_eq!(names(&mut s), ["IMG_0001.PNG", "Screenshot 2026-12-19 at 10.00.00.png"]);
    let chips = crate::view::filter_chips(&s.filter, &s.catalog);
    assert_eq!((chips[0].label.as_str(), chips[0].clear.clone()), ("Type: Screenshots", json!({"made": null})));

    s.execute("library.filter", &json!({"made": "noCamera"})).unwrap();
    assert_eq!(names(&mut s), ["IMG_0001.PNG", "Screenshot 2026-12-19 at 10.00.00.png", "graphic.png"]);
    assert_eq!(crate::view::filter_chips(&s.filter, &s.catalog)[0].label, "Type: Not from a camera");

    // a word it doesn't know is refused, not an empty grid; null takes it off
    assert!(s.execute("library.filter", &json!({"made": "selfie"})).is_err());
    s.execute("library.filter", &json!({"made": null})).unwrap();
    assert_eq!(s.visible_cloned().len(), 4);
    assert_eq!(serde_json::to_value(&s.filter).unwrap().get("made"), None, "left out when unset, as filters written before it");
    let _ = std::fs::remove_dir_all(&src);
}
