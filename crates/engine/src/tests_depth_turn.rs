//! Which way up a photo's own depth comes out: it lies over the photo however the file stored it. The depth of a selfie
//! from an iPhone whose front sensor stands upright (iPhone 17) was drawn on its side: the picture is stored lying down,
//! its depth upright, and the depth was turned like the picture.

use std::path::PathBuf;

use craft_heif::testdata::{Prop, Spec, build};
use serde_json::json;

use crate::Session;

/// The scene, upright at (`u`, `v`): the lower half near (shoulders), the upper half far, and something near in the top
/// left corner, so no turn or mirror of it looks like another.
fn near(u: f32, v: f32) -> bool {
    v > 0.5 || (u < 0.25 && v < 0.25)
}

fn code(u: f32, v: f32) -> u16 {
    if near(u, v) { 240 } else { 16 }
}

/// Sample (`x`, `y`) of the scene stored upright in `w` × `h`.
fn upright(x: u32, y: u32, (w, h): (u32, u32)) -> u16 {
    code((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32)
}

/// Sample (`x`, `y`) of the scene stored lying down in `w` × `h`, to be turned a quarter clockwise (EXIF 6, `irot` 3).
fn lying(x: u32, y: u32, (w, h): (u32, u32)) -> u16 {
    code(1.0 - (y as f32 + 0.5) / h as f32, (x as f32 + 0.5) / w as f32)
}

type Stored = fn(u32, u32, (u32, u32)) -> u16;

/// A photo shown 64 × 96, stored 96 × 64 and turned by the container, with its depth stored as `map` says.
fn heic(size: (u32, u32), map: Stored, own: Vec<Prop>) -> Vec<u8> {
    let depth = |x: u32, y: u32| map(x, y, size);
    build(&Spec { props: vec![Prop::Irot(3)], depth: Some(&depth), depth_size: size, map_props: own, ..Spec::new(96, 64, &|_, _| [120, 128, 128]) })
}

/// A Portrait JPEG stored `photo` pixels with EXIF orientation `exif`: the photo, an MPF index, a disparity JPEG.
fn jpeg(photo: (u32, u32), exif: u16, size: (u32, u32), map: Stored) -> Vec<u8> {
    let encode = |(w, h): (u32, u32), px: &dyn Fn(u32, u32) -> u8, exif: Option<&[u8]>, xmp: Option<&str>| {
        let data = (0..w * h).map(|i| px(i % w, i / w)).map(|v| [v, v, v, 255]).collect();
        let img = lightcraft_raster::Rgba8 { width: w as usize, height: h as usize, data };
        let meta = lightcraft_codecs::EncodeMeta { exif, xmp, ..Default::default() };
        lightcraft_codecs::encode_jpeg(&lightcraft_codecs::EncodeImage::rgba8(&img), 95, Default::default(), &meta).unwrap()
    };
    let mut picture = encode(photo, &|_, _| 120, Some(&lightcraft_codecs::exif::minimal_exif(exif)), None);
    // (the reader only needs the index to be there)
    picture.splice(2..2, [&[0xFF, 0xE2, 0x00, 0x0A][..], b"MPF\0MM\0\0"].concat());
    let xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:apdi="http://ns.apple.com/pixeldatainfo/1.0/"><apdi:AuxiliaryImageType>disparity</apdi:AuxiliaryImageType><apdi:FloatMinValue>0.25</apdi:FloatMinValue><apdi:FloatMaxValue>1.0</apdi:FloatMaxValue><apdi:IntMinValue>0</apdi:IntMinValue><apdi:IntMaxValue>255</apdi:IntMaxValue></rdf:Description></rdf:RDF></x:xmpmeta>"#;
    [picture, encode(size, &|x, y| map(x, y, size) as u8, None, Some(xmp))].concat()
}

/// A session showing the photo in `bytes`, and where its file is.
fn opened(name: &str, bytes: &[u8]) -> (Session, PathBuf) {
    let dir = std::env::temp_dir().join(format!("lc-depth-turn-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [path.to_string_lossy()]})).unwrap();
    let id = r["imported"][0].as_u64().unwrap_or_else(|| panic!("{name}: {r}"));
    s.execute("library.select", &json!({"ids": [id], "active": id})).unwrap();
    (s, dir)
}

#[test]
fn a_photos_own_depth_lies_over_the_photo_however_it_is_stored() {
    let mut files = vec![
        ("photo-jpeg.jpg", jpeg((96, 64), 6, (48, 32), lying)),
        ("selfie-jpeg.jpg", jpeg((96, 64), 6, (32, 48), upright)),
        ("saved-upright.jpg", jpeg((64, 96), 1, (32, 48), upright)),
    ];
    if lightcraft_codecs::Format::Heif.can_decode() {
        files.push(("photo.heic", heic((48, 32), lying, vec![Prop::Irot(3)])));
        files.push(("selfie.heic", heic((32, 48), upright, vec![Prop::Irot(0)])));
        files.push(("selfie-bare.heic", heic((32, 48), upright, vec![])));
    } else {
        lightcraft_testkit::skip!(Feature, "HEIF decoding is off in this build");
    }
    for (name, bytes) in files {
        let (mut s, dir) = opened(name, &bytes);
        // what a frontend that draws the photo itself is given
        let given = s.execute("photo.mattes", &json!({})).unwrap();
        let depth: lightcraft_develop::DepthMap = serde_json::from_value(given["depth"].clone()).unwrap_or_else(|e| panic!("{name}: {e}: {given}"));
        assert_eq!((depth.w, depth.h), (32, 48), "{name}");
        let v = depth.nearness().unwrap();
        // the Depth Map look, drawn here
        let i = s.execute("depthMap.apply", &json!({})).unwrap();
        assert_eq!(i["depth"], "photo", "{name}: {i}");
        let drawn = s.render_now(s.active().unwrap(), 64, 96).unwrap().image;
        assert_eq!((drawn.width, drawn.height), (64, 96), "{name}");
        for (u, w) in [(0.1, 0.1), (0.9, 0.1), (0.5, 0.3), (0.1, 0.4), (0.1, 0.9), (0.9, 0.9), (0.9, 0.7)] {
            let n = v[(w * 48.0) as usize * 32 + (u * 32.0) as usize];
            assert_eq!(n > 0.5, near(u, w), "{name}: nearness {n} at {u}, {w}");
            let p = drawn.data[(w * 96.0) as usize * 64 + (u * 64.0) as usize];
            assert_eq!(p[1] > 128, near(u, w), "{name}: drawn {p:?} at {u}, {w}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// An upright photo whose map lies down, with nothing in the file saying how to turn it: the photo counts as one without
/// depth, so it gets an estimate rather than a depth on its side.
#[test]
fn a_depth_lying_across_its_photo_is_not_used() {
    let mut files = vec![("across.jpg", jpeg((64, 96), 1, (48, 32), lying))];
    if lightcraft_codecs::Format::Heif.can_decode() {
        let depth = |x: u32, y: u32| lying(x, y, (48, 32));
        files.push(("across.heic", build(&Spec { depth: Some(&depth), depth_size: (48, 32), ..Spec::new(64, 96, &|_, _| [120, 128, 128]) })));
    }
    for (name, bytes) in files {
        let (mut s, dir) = opened(name, &bytes);
        assert_eq!(s.execute("photo.mattes", &json!({})).unwrap()["depth"], json!(null), "{name}");
        let e = s.execute("depthMap.apply", &json!({})).unwrap_err().to_string();
        assert!(e.contains(crate::depth::NOT_INSTALLED), "{name}: {e}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
