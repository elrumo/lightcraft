//! Conversions through the import itself: files made here, and the real raws where they are.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use craft_tiff::{ByteOrder, IfdBuilder, TiffWriter, Value as Tag, tags as t};
use lightcraft_catalog::{Photo, Source};
use lightcraft_codecs::encode::{EncodeImage, EncodeMeta, Samples};
use lightcraft_codecs::{ChromaSubsampling, DecodeOptions, NamedSpace};
use lightcraft_raw::RawData;
use lightcraft_raw::testdata::OlympusOrf;
use serde_json::{Value, json};

use super::{PhotoFormat, WhyKept, set_heic_encoder};
use crate::Session;

/// A folder to import from and a library to import into, removed at the end.
struct Place {
    root: PathBuf,
    s: Session,
}

impl Place {
    fn new(tag: &str) -> Place {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Relaxed);
        let root = std::env::temp_dir().join(format!("lc-convert-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("card")).unwrap();
        let mut s = Session::new().with_fs();
        s.open_library(root.join("library"), false).unwrap();
        Place { root, s }
    }

    fn put(&self, name: &str, bytes: &[u8]) -> String {
        let p = self.root.join("card").join(name);
        std::fs::write(&p, bytes).unwrap();
        p.to_string_lossy().into_owned()
    }

    /// Import the files at `paths` with `convert`, in `mode`.
    fn import(&mut self, paths: &[&str], mode: &str, convert: Value) -> Value {
        self.s.execute("library.import", &json!({"paths": paths, "mode": mode, "organize": "flat", "convert": convert})).unwrap()
    }

    fn photo(&self, r: &Value) -> Photo {
        assert_eq!(r["imported"].as_array().map(Vec::len), Some(1), "{r}");
        (**self.s.catalog.photo(lightcraft_catalog::PhotoId(r["imported"][0].as_u64().unwrap())).unwrap()).clone()
    }

    /// The names in the library's folder of originals.
    fn originals(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.root.join("library/Originals"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        // (the library is closed first: it may still be writing)
        drop(std::mem::take(&mut self.s));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn file(p: &Photo) -> &Path {
    let Source::File { path } = &p.source else { panic!("a photo with a file") };
    Path::new(path)
}

fn reason(r: &Value) -> &str {
    r["unconverted"][0]["reason"].as_str().unwrap_or_else(|| panic!("nothing kept as it was: {r}"))
}

/// An Exif block: camera, date, ISO, aperture, a place, `orientation`.
fn exif(orientation: u16) -> Vec<u8> {
    let mut e = IfdBuilder::new();
    e.set(t::DATE_TIME_ORIGINAL, Tag::Ascii("2025:08:09 10:11:12".into()));
    e.set(0x8827, Tag::Short(vec![400]));
    e.set(t::F_NUMBER, Tag::Rational(vec![(28, 10)]));
    let mut gps = IfdBuilder::new();
    gps.set(1, Tag::Ascii("N".into()));
    gps.set(2, Tag::Rational(vec![(41, 1), (24, 1), (0, 1)]));
    gps.set(3, Tag::Ascii("E".into()));
    gps.set(4, Tag::Rational(vec![(2, 1), (10, 1), (0, 1)]));
    let mut ifd0 = IfdBuilder::new();
    ifd0.set(t::MAKE, Tag::Ascii("Nikon".into()));
    ifd0.set(t::MODEL, Tag::Ascii("Z 6".into()));
    ifd0.set(t::ORIENTATION, Tag::Short(vec![orientation]));
    ifd0.set_child(t::EXIF_IFD, e);
    ifd0.set_child(t::GPS_IFD, gps);
    TiffWriter::new(ByteOrder::Little, false).write(&[ifd0]).unwrap()
}

const XMP: &str = "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description \
    xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmlns:tiff=\"http://ns.adobe.com/tiff/1.0/\" xmp:Rating=\"4\" tiff:Orientation=\"6\"/></rdf:RDF></x:xmpmeta>";

/// A photo-like picture whose four corners differ, `channels` a pixel (the fourth: transparent at the left), with a little grain.
fn pixels(w: usize, h: usize, channels: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * channels);
    for y in 0..h {
        for x in 0..w {
            let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
            let n = ((x * 7919 + y * 104_729) % 17) as f32 / 255.0;
            let c = [0.15 + 0.7 * u + n, 0.15 + 0.6 * v + n, 0.5 + 0.3 * (u * 9.0).sin() * v, if u < 0.2 { 0.0 } else { 1.0 }];
            out.extend(c.iter().take(channels).map(|v| (v * 255.0).clamp(0.0, 255.0) as u8));
        }
    }
    out
}

fn jpeg(orientation: u16, space: Option<NamedSpace>) -> Vec<u8> {
    let (exif, icc) = (exif(orientation), space.map(lightcraft_codecs::icc::write_named));
    let meta = EncodeMeta { icc: icc.as_deref(), exif: Some(&exif), xmp: Some(XMP), ppi: None };
    let px = pixels(480, 320, 3);
    lightcraft_codecs::encode_jpeg(&EncodeImage::new(480, 320, 3, Samples::U8(&px)), 95, ChromaSubsampling::S444, &meta).unwrap()
}

fn png(channels: u8, icc: Option<&[u8]>) -> Vec<u8> {
    let exif = exif(1);
    let px = pixels(300, 200, usize::from(channels));
    lightcraft_codecs::encode_png(
        &EncodeImage::new(300, 200, channels, Samples::U8(&px)),
        &EncodeMeta { icc, exif: Some(&exif), ..Default::default() },
    )
    .unwrap()
}

/// An Olympus raw of `w` × `h` sensor values: a scene in four colours that brightens across the picture, with a sensor's noise.
fn orf(w: u32, h: u32) -> Vec<u8> {
    let word = |i: u32| {
        let (x, y) = (i % w, i / w);
        let light = 200 + x * 1800 / w + y * 700 / h;
        let light = light * [10, 6, 7, 10][(x % 2 + 2 * (y % 2)) as usize] / 10;
        (256 + light + (i * 7919) % 41).to_le_bytes()
    };
    let words: Vec<u8> = (0..w * h).flat_map(|i| word(i).into_iter().take(2)).collect();
    let small = pixels(160, 120, 3);
    let jpeg =
        lightcraft_codecs::encode_jpeg(&EncodeImage::new(160, 120, 3, Samples::U8(&small)), 80, ChromaSubsampling::S420, &EncodeMeta::default())
            .unwrap();
    OlympusOrf { model: "E-1".into(), as_shot: Some([420, 380]), ..OlympusOrf::new(w, h, 16, words, jpeg) }.build()
}

fn sensor(bytes: &[u8]) -> Vec<u16> {
    match lightcraft_raw::decode(bytes).unwrap().data {
        RawData::U16(v) => v,
        RawData::F32(_) => panic!("integer data"),
    }
}

#[test]
fn a_raw_comes_in_as_a_dng_with_the_same_sensor_values() {
    let raw = orf(320, 240);
    for compression in ["uncompressed", "lossless", "jxl"] {
        let mut at = Place::new(&format!("raw-{compression}"));
        let path = at.put("P1010001.ORF", &raw);
        let r = at.import(&[&path], "copy", json!({"raw": "dng", "compression": compression, "allowBigger": true}));
        let p = at.photo(&r);
        assert_eq!((p.format.as_str(), p.file_name.as_str(), at.originals()), ("DNG", "P1010001.dng", vec!["P1010001.dng".to_string()]), "{r}");
        let dng = std::fs::read(file(&p)).unwrap();
        assert_eq!(sensor(&dng), sensor(&raw), "{compression}");
        assert_eq!(std::fs::read(&path).unwrap(), raw, "the source is as it was");
        // the photo is the new file's, and knows the old one
        assert_eq!((p.file_size, p.content_hash.as_deref()), (dng.len() as u64, Some(lightcraft_preview::content_hash(&dng).to_string().as_str())));
        let from = p.converted_from.as_deref().unwrap();
        assert_eq!((from.name.as_str(), from.format.as_str(), from.size), ("P1010001.ORF", "ORF", raw.len() as u64));
        assert_eq!(from.hash, lightcraft_preview::content_hash(&raw).to_string());
        let c = &r["converted"][0];
        assert_eq!((c["from"].as_str(), c["to"].as_str()), (Some(path.as_str()), file(&p).to_str()), "{r}");
        assert_eq!((c["originalSize"].as_u64(), c["size"].as_u64()), (Some(raw.len() as u64), Some(dng.len() as u64)));

        // either of the two, met again, is this photo
        for again in [path.clone(), at.put("other name.dng", &dng)] {
            let r = at.import(&[&again], "copy", json!({"raw": "dng"}));
            assert_eq!((r["imported"].as_array().map(Vec::len), r["duplicates"][0]["existing"].as_u64()), (Some(0), Some(p.id.0)), "{r}");
        }
        assert_eq!(at.originals().len(), 1);
    }
}

#[test]
fn a_lossy_dng_is_smaller_and_close() {
    let raw = orf(512, 384);
    let mut sizes = Vec::new();
    for compression in ["jxlHigh", "jxlMedium", "jxlSmall"] {
        let mut at = Place::new(&format!("lossy-{compression}"));
        let path = at.put("a.orf", &raw);
        let r = at.import(&[&path], "copy", json!({"raw": "dng", "compression": compression, "allowBigger": true}));
        let p = at.photo(&r);
        assert_eq!(p.format, "DNG", "{r}");
        let (a, b) = (sensor(&raw), sensor(&std::fs::read(file(&p)).unwrap()));
        let mean = a.iter().zip(&b).map(|(x, y)| f64::from(x.abs_diff(*y))).sum::<f64>() / a.len() as f64 / 3000.0;
        assert!(mean < 0.01, "{compression}: {mean}");
        sizes.push(p.file_size);
    }
    assert!(sizes.windows(2).all(|w| w[1] < w[0]), "each smaller than the one before: {sizes:?}");
    assert!(sizes[0] < raw.len() as u64, "{sizes:?}");
}

#[test]
fn a_move_leaves_a_converted_original_where_it_was_and_takes_it_along_when_asked() {
    let raw = orf(160, 120);
    let mut at = Place::new("move");
    let path = at.put("a.orf", &raw);
    let r = at.import(&[&path], "move", json!({"raw": "dng", "allowBigger": true}));
    assert_eq!(at.photo(&r).format, "DNG", "{r}");
    assert!(Path::new(&path).is_file(), "the original stays: the library has no copy of it");
    assert_eq!(r["kept"][0]["path"].as_str(), Some(path.as_str()), "{r}");
    assert_eq!(at.originals(), ["a.dng"]);

    let path = at.put("b.orf", &orf(160, 124));
    let r = at.import(&[&path], "move", json!({"raw": "dng", "allowBigger": true, "keepOriginal": true}));
    assert_eq!(at.photo(&r).format, "DNG", "{r}");
    assert!(!Path::new(&path).exists(), "moved, as every file of a move: {r}");
    assert_eq!(at.originals(), ["a.dng", "b.dng", "b.orf"]);
    assert!(r["converted"][0]["original"].as_str().is_some_and(|o| o.ends_with("b.orf")), "{r}");

    let path = at.put("c.orf", &orf(160, 128));
    let r = at.import(&[&path], "copy", json!({"raw": "dng", "allowBigger": true, "keepOriginal": true}));
    assert!(Path::new(&path).is_file());
    assert_eq!((at.photo(&r).format.as_str(), at.originals().len()), ("DNG", 5), "{r}");
}

#[test]
fn what_cannot_be_converted_comes_in_as_it_is_and_says_why() {
    let mut at = Place::new("kept");
    // a raw that can't be decoded: shown from its preview
    let strip = [&[0u8, 0, 0, 0, 1, 0, 0][..], &[3; 57]].concat();
    let px = pixels(640, 480, 3);
    let preview =
        lightcraft_codecs::encode_jpeg(&EncodeImage::new(640, 480, 3, Samples::U8(&px)), 80, ChromaSubsampling::S420, &EncodeMeta::default())
            .unwrap();
    let unreadable = OlympusOrf::new(4096, 3072, 12, strip, preview).build();
    let path = at.put("a.orf", &unreadable);
    let r = at.import(&[&path], "copy", json!({"raw": "dng"}));
    assert_eq!((at.photo(&r).format.as_str(), reason(&r)), ("ORF", "unsupported"), "{r}");

    // a DNG bigger than the raw, unless that is fine
    let small = orf(64, 48);
    let path = at.put("b.orf", &small);
    let r = at.import(&[&path], "copy", json!({"raw": "dng"}));
    let p = at.photo(&r);
    assert_eq!((p.format.as_str(), reason(&r), p.converted_from.is_none()), ("ORF", "bigger", true), "{r}");
    assert_eq!(std::fs::read(file(&p)).unwrap(), small);

    // transparency
    let path = at.put("c.png", &png(4, None));
    let r = at.import(&[&path], "copy", json!({"photos": "jpeg"}));
    assert_eq!((at.photo(&r).format.as_str(), reason(&r)), ("PNG", "transparency"), "{r}");

    // 16 bits
    let deep: Vec<u16> = pixels(300, 200, 3).iter().map(|v| u16::from(*v) * 257).collect();
    let bytes = lightcraft_codecs::encode_png(&EncodeImage::new(300, 200, 3, Samples::U16(&deep)), &EncodeMeta::default()).unwrap();
    let path = at.put("d.png", &bytes);
    let r = at.import(&[&path], "copy", json!({"photos": "jpeg"}));
    assert_eq!((at.photo(&r).format.as_str(), reason(&r)), ("PNG", "bits"), "{r}");

    // colours sRGB and Display P3 don't have
    let red: Vec<u8> = (0..300 * 200).flat_map(|i| [250, 0, (i % 40) as u8]).collect();
    let icc = lightcraft_codecs::icc::write_named(NamedSpace::ProPhoto);
    let img = EncodeImage::new(300, 200, 3, Samples::U8(&red));
    let bytes = lightcraft_codecs::encode_png(&img, &EncodeMeta { icc: Some(&icc), ..Default::default() }).unwrap();
    let path = at.put("e.png", &bytes);
    let r = at.import(&[&path], "copy", json!({"photos": "jxl", "quality": 90, "allowBigger": true}));
    assert_eq!((at.photo(&r).format.as_str(), reason(&r)), ("PNG", "colours"), "{r}");

    // a file that is damaged past its header
    let mut bytes = jpeg(1, None);
    let half = bytes.len() / 2;
    bytes[half..].fill(0xFF);
    bytes.extend([0xFF, 0xD9]);
    let path = at.put("f.jpg", &bytes);
    let r = at.import(&[&path], "copy", json!({"photos": "jxl", "lossless": true}));
    if r["imported"].as_array().is_some_and(|a| a.len() == 1) {
        assert_eq!(std::fs::read(file(&at.photo(&r))).unwrap().len(), bytes.len(), "{r}");
    }

    // passed through without a word: a file in the format already, and files added where they are
    let path = at.put("g.jpg", &jpeg(1, None));
    let r = at.import(&[&path], "copy", json!({"photos": "jpeg", "quality": 10}));
    assert_eq!((at.photo(&r).format.as_str(), r.get("unconverted")), ("JPEG", None), "{r}");
    let path = at.put("h.jpg", &jpeg(3, None));
    let r = at.import(&[&path], "add", json!({"photos": "jxl"}));
    assert_eq!((at.photo(&r).format.as_str(), r.get("unconverted")), ("JPEG", None), "{r}");
}

/// What the converted file says of the photo, and that it shows the same picture the same way up.
fn check_same_photo(p: &Photo, source: &[u8], what: &str) {
    let bytes = std::fs::read(file(p)).unwrap();
    let m = lightcraft_meta::extract(&bytes);
    assert_eq!((m.make.as_deref(), m.model.as_deref(), m.iso, m.f_number), (Some("Nikon"), Some("Z 6"), Some(400), Some(2.8)), "{what}");
    assert_eq!(m.capture_time.map(|d| d.to_iso()).as_deref(), Some("2025-08-09T10:11:12"), "{what}");
    assert!(m.gps.is_some_and(|g| (g.latitude - 41.4).abs() < 1e-6), "{what}");
    assert_eq!(p.captured.as_deref(), Some("2025-08-09T10:11:12"), "{what}");
    // read again from the file alone, it is the photo the import made
    let probed = crate::files::probe_bytes(&p.file_name, &bytes).unwrap();
    assert_eq!((probed.width, probed.height, probed.format.as_str()), (p.width, p.height, p.format.as_str()), "{what}");
    super::picture::same_look(source, &bytes).unwrap_or_else(|e| panic!("{what}: {e:?}"));
}

#[test]
fn a_jpeg_is_repacked_or_encoded_as_jpeg_xl_upright_with_what_it_says() {
    for space in [None, Some(NamedSpace::DisplayP3), Some(NamedSpace::AdobeRgb)] {
        for orientation in [1, 3, 6, 8] {
            let source = jpeg(orientation, space);
            for (how, convert) in [("lossless", json!({"photos": "jxl", "lossless": true})), ("lossy", json!({"photos": "jxl", "quality": 80}))] {
                let what = format!("{how} {space:?} {orientation}");
                let mut at = Place::new(&format!("jxl-{how}-{orientation}-{space:?}"));
                let path = at.put("a.jpg", &source);
                let r = at.import(&[&path], "copy", convert);
                let p = at.photo(&r);
                assert_eq!((p.format.as_str(), p.file_name.as_str()), ("JXL", "a.jxl"), "{what} {r}");
                assert_eq!((p.width, p.height), if orientation > 4 { (320, 480) } else { (480, 320) }, "{what}");
                assert!(p.file_size < source.len() as u64);
                check_same_photo(&p, &source, &what);
                let bytes = std::fs::read(file(&p)).unwrap();
                // (the packet as it was where the JPEG must come out again; else it says how the new picture lies)
                let packet = crate::preset_import::embedded_xmp(&bytes).unwrap_or_default();
                assert_eq!((packet.contains("xmp:Rating=\"4\""), packet == XMP), (true, how == "lossless"), "{what}: {packet}");
                assert_eq!(lightcraft_codecs::jxl_to_jpeg(&bytes).ok().as_deref() == Some(source.as_slice()), how == "lossless", "{what}");
            }
        }
    }
}

#[test]
fn a_picture_becomes_a_jpeg_in_its_own_colours() {
    for (name, icc) in
        [("srgb", None), ("p3", Some(NamedSpace::DisplayP3)), ("adobe", Some(NamedSpace::AdobeRgb)), ("prophoto", Some(NamedSpace::ProPhoto))]
    {
        let icc = icc.map(lightcraft_codecs::icc::write_named);
        let source = png(3, icc.as_deref());
        let mut at = Place::new(&format!("jpeg-{name}"));
        let path = at.put("a.png", &source);
        let r = at.import(&[&path], "copy", json!({"photos": "jpeg", "quality": 92}));
        let p = at.photo(&r);
        assert_eq!(p.format, "JPEG", "{name}: {r}");
        check_same_photo(&p, &source, name);
        let made = lightcraft_codecs::decode(&std::fs::read(file(&p)).unwrap(), DecodeOptions::default()).unwrap();
        assert_eq!(made.icc.as_deref(), icc.as_deref(), "{name}");
    }
}

#[test]
fn a_lossless_jpeg_xl_gives_every_pixel_back() {
    let icc = lightcraft_codecs::icc::write_named(NamedSpace::AdobeRgb);
    let deep: Vec<u16> = (0..300 * 200 * 3).map(|i| ((i * 7919) % 65_536) as u16).collect();
    let deep =
        lightcraft_codecs::encode_png(&EncodeImage::new(300, 200, 3, Samples::U16(&deep)), &EncodeMeta { icc: Some(&icc), ..Default::default() })
            .unwrap();
    for (name, source) in [("8 bits", png(3, None)), ("profile", png(3, Some(&icc))), ("transparent", png(4, None)), ("16 bits", deep)] {
        let mut at = Place::new(&format!("lossless-{name}"));
        let path = at.put("a.png", &source);
        let r = at.import(&[&path], "copy", json!({"photos": "jxl", "lossless": true, "allowBigger": true}));
        let p = at.photo(&r);
        assert_eq!(p.format, "JXL", "{name}: {r}");
        let (a, b) = (&source, &std::fs::read(file(&p)).unwrap());
        let [a, b] = [a, b].map(|b| lightcraft_codecs::decode(b, DecodeOptions::default()).unwrap());
        let off = a.image.data.iter().zip(&b.image.data).flat_map(|(p, q)| (0..3).map(move |c| (p[c] - q[c]).abs())).fold(0f32, f32::max);
        // (less than half a step of the deepest of them)
        assert!(off < 0.4 / 65_535.0, "{name}: {off}");
        assert_eq!(a.alpha.map(|a| a.data), b.alpha.map(|a| a.data), "{name}");
    }
}

#[test]
fn the_hdr_rendition_of_a_jpeg_is_not_lost() {
    use lightcraft_codecs::gainmap::{GainImage, encode_jpeg};
    let px = pixels(320, 240, 3);
    let gain = GainImage { width: 80, height: 60, channels: 1, data: (0..4800).map(|i| (i % 256) as u8).collect() };
    let meta = lightcraft_codecs::gainmap::apple_meta(2.0).unwrap();
    let exif = exif(1);
    let bytes = encode_jpeg(
        &EncodeImage::new(320, 240, 3, Samples::U8(&px)),
        &gain,
        &meta,
        92,
        ChromaSubsampling::S444,
        &EncodeMeta { exif: Some(&exif), ..Default::default() },
    )
    .unwrap();
    for convert in [json!({"photos": "jxl"}), json!({"photos": "jxl", "lossless": true})] {
        let mut at = Place::new("hdr");
        let path = at.put("a.jpg", &bytes);
        let r = at.import(&[&path], "copy", convert);
        let p = at.photo(&r);
        assert_eq!((p.format.as_str(), reason(&r)), ("JPEG", "hdr"), "{r}");
        assert_eq!(std::fs::read(file(&p)).unwrap(), bytes);
    }
}

#[test]
fn a_heic_becomes_a_jpeg_upright() {
    use craft_heif::testdata::{Prop, Spec, build};
    if !lightcraft_codecs::Format::Heif.can_decode() {
        return;
    }
    let photo = |x: u32, y: u32| [((x * 2 + y / 2) % 200 + 30) as u16, 110, (140 + y / 4) as u16];
    let p3 = lightcraft_codecs::icc::write_named(NamedSpace::DisplayP3);
    // (as a phone writes them: the container turns the picture, the Exif says the same)
    let source = build(&Spec { props: vec![Prop::Icc(p3), Prop::Irot(3)], exif: Some(exif(6)), ..Spec::new(192, 128, &photo) });
    for (format, ends) in [("jpeg", "jpg"), ("jxl", "jxl")] {
        let mut at = Place::new(&format!("heic-{format}"));
        let path = at.put("IMG_1.HEIC", &source);
        let r = at.import(&[&path], "copy", json!({"photos": format, "quality": 90, "allowBigger": true}));
        let p = at.photo(&r);
        assert_eq!((p.file_name.as_str(), p.width, p.height), (format!("IMG_1.{ends}").as_str(), 128, 192), "{r}");
        check_same_photo(&p, &source, format);
    }
}

/// An iPhone's HDR photo as a JPEG keeps its HDR rendition; as a JPEG XL it would lose it.
#[test]
fn a_heics_gain_map_goes_into_the_jpeg() {
    use craft_heif::testdata::{Prop, Spec, build};
    if !lightcraft_codecs::Format::Heif.can_decode() {
        return;
    }
    let photo = |x: u32, y: u32| [((x * 2 + y / 2) % 200 + 30) as u16, 120, 130];
    let gain = |x: u32, y: u32| ((x * 3 + y) % 256) as u16;
    let meta = lightcraft_codecs::gainmap::apple_meta(2.0).unwrap();
    let source = build(&Spec {
        props: vec![Prop::Irot(3)],
        exif: Some(exif(6)),
        gain: Some(&gain),
        gain_size: (96, 64),
        // (the item is a version byte and the metadata, without the name a JPEG's segment starts with)
        tmap: Some([&[0][..], &meta.to_iso()[lightcraft_codecs::gainmap::ISO_URN.len()..]].concat()),
        ..Spec::new(192, 128, &photo)
    });
    let own = lightcraft_codecs::gainmap::read(&source).expect("the test file has a gain map");
    let mut at = Place::new("heic-gain");
    let path = at.put("a.heic", &source);
    let r = at.import(&[&path], "copy", json!({"photos": "jpeg", "quality": 95, "allowBigger": true}));
    let p = at.photo(&r);
    assert_eq!(p.format, "JPEG", "{r}");
    check_same_photo(&p, &source, "gain map");
    let made = lightcraft_codecs::gainmap::read(&std::fs::read(file(&p)).unwrap()).expect("the JPEG has one too");
    assert_eq!((made.gain.width, made.gain.height, made.meta.max), (own.gain.width, own.gain.height, own.meta.max));
    let off = made.gain.data.iter().zip(&own.gain.data).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / own.gain.data.len() as f64;
    assert!(off < 4.0, "{off}");

    let mut at = Place::new("heic-gain-jxl");
    let path = at.put("a.heic", &source);
    let r = at.import(&[&path], "copy", json!({"photos": "jxl", "allowBigger": true}));
    assert_eq!((at.photo(&r).format.as_str(), reason(&r)), ("HEIC", "hdr"), "{r}");
}

/// The host's encoder is one for the process: a test that sets it holds this.
fn heic_hook() -> MutexGuard<'static, ()> {
    static HOOK: Mutex<()> = Mutex::new(());
    HOOK.lock().unwrap_or_else(PoisonError::into_inner)
}

#[test]
fn heic_files_are_the_hosts_to_write_and_checked_like_the_others() {
    use craft_heif::testdata::{Prop, Spec, build};
    let _hook = heic_hook();
    set_heic_encoder(None);
    let mut at = Place::new("heic-host");
    let source = jpeg(1, None);
    let path = at.put("a.jpg", &source);
    let params = json!({"paths": [path], "mode": "copy", "organize": "flat", "convert": {"photos": "heic", "allowBigger": true}});
    let e = at.s.execute("library.import", &params).unwrap_err().to_string();
    assert!(e.contains("Apple's encoder"), "{e}");
    assert!(!super::photo_formats().contains(&PhotoFormat::Heic));
    if !lightcraft_codecs::Format::Heif.can_decode() {
        return;
    }

    // a "host" that writes the picture's pixels losslessly, with or without its Exif
    let host = |exif: Option<Vec<u8>>, picture: Vec<u8>| {
        set_heic_encoder(Some(Arc::new(move |from: &Path, to: &Path, quality: u8| {
            assert!(from.is_file() && quality == 85);
            let at = |x: u32, y: u32| {
                let i = (y as usize * 480 + x as usize) * 3;
                [0, 1, 2].map(|c| u16::from(picture.get(i + c).copied().unwrap_or(0)))
            };
            let ycc = |x: u32, y: u32| {
                let [r, g, b] = at(x, y).map(f32::from);
                let l = 0.299 * r + 0.587 * g + 0.114 * b;
                [l, (b - l) / 1.772 + 128.0, (r - l) / 1.402 + 128.0].map(|v| v.round().clamp(0.0, 255.0) as u16)
            };
            let bytes = build(&Spec { exif: exif.clone(), props: vec![Prop::Nclx(1, 13, 6, true)], ..Spec::new(480, 320, &ycc) });
            std::fs::write(to, bytes).map_err(|e| e.to_string())
        })));
    };
    let shown = {
        let d = lightcraft_codecs::decode(&source, DecodeOptions::default()).unwrap().to_srgb8();
        d.data.iter().flat_map(|p| [p[0], p[1], p[2]]).collect::<Vec<u8>>()
    };
    host(Some(exif(1)), shown.clone());
    let r = at.s.execute("library.import", &params).unwrap();
    let p = at.photo(&r);
    assert_eq!((p.format.as_str(), at.originals()), ("HEIC", vec!["a.heic".to_string()]), "{r}");
    check_same_photo(&p, &source, "heic");

    // the host lost the date, or wrote another picture, or nothing
    let mut other = shown.clone();
    other.reverse();
    for (exif, picture, says) in [(None, shown, "lost"), (Some(exif(1)), other, "different")] {
        let mut at = Place::new("heic-host-bad");
        let path = at.put("a.jpg", &source);
        host(exif, picture);
        let r = at.import(&[&path], "copy", json!({"photos": "heic", "allowBigger": true}));
        let p = at.photo(&r);
        assert_eq!((p.format.as_str(), reason(&r), at.originals()), ("JPEG", "failed", vec!["a.jpg".to_string()]), "{r}");
        assert!(r["unconverted"][0]["detail"].as_str().unwrap().contains(says), "{r}");
    }
    set_heic_encoder(None);
}

#[test]
fn a_live_photo_keeps_its_own_still() {
    let mut at = Place::new("live");
    let path = at.put("a.jpg", &jpeg(1, None));
    let clip = at.put("a.mov", b"no clip at all");
    let r =
        at.s.execute("library.import", &json!({"paths": [path], "mode": "copy", "convert": {"photos": "jxl"}, "motions": {path.clone(): clip}}))
            .unwrap();
    assert_eq!((at.photo(&r).format.as_str(), reason(&r)), ("JPEG", "motion"), "{r}");
}

#[test]
fn a_deleted_photo_comes_back_for_its_original_unless_its_file_is_gone() {
    let mut at = Place::new("trash");
    let path = at.put("a.orf", &orf(160, 120));
    let convert = json!({"raw": "dng", "allowBigger": true});
    let r = at.import(&[&path], "copy", convert.clone());
    let p = at.photo(&r);
    at.s.execute("photo.delete", &json!({"ids": [p.id.0]})).unwrap();
    let r = at.import(&[&path], "copy", convert.clone());
    assert_eq!((r["restored"][0].as_u64(), at.originals().len()), (Some(p.id.0), 1), "{r}");
    assert_eq!(at.s.catalog.photo(p.id).unwrap().source, p.source, "it still has the DNG");
    at.s.execute("photo.delete", &json!({"ids": [p.id.0]})).unwrap();
    std::fs::remove_file(file(&p)).unwrap();
    let r = at.import(&[&path], "copy", convert);
    assert_ne!(at.photo(&r).id, p.id, "{r}");
}

#[test]
fn a_cancelled_conversion_imports_nothing_of_that_file() {
    let mut at = Place::new("cancel");
    let path = at.put("a.orf", &orf(160, 120));
    let convert = super::Convert::parse(Some(&json!({"raw": "dng"}))).unwrap();
    let opts = crate::import::ImportOptions { mode: crate::import::ImportMode::Copy, convert, ..Default::default() };
    let mut job = crate::import::ImportJob::new(&mut at.s, opts).unwrap();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let files = job.expand(&[path]);
    // (as a click on ✕ while the raw is decoded would)
    let known = lightcraft_preview::KnownHashes::default();
    let info = crate::files::probe_bytes("a.orf", &std::fs::read(&files[0]).unwrap()).unwrap();
    let dir = at.root.join("library/Originals");
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let one = super::Job {
        path: &files[0],
        info: &info,
        convert,
        dated: false,
        live: false,
        dir: &dir,
        name: None,
        file_bytes: None,
        known: &known,
        cancel: &cancel,
    };
    assert!(matches!(one.run(), Err(super::No::Cancelled)));
    assert!(at.originals().is_empty());
    let prepared = job.prepare_files(files, &cancel);
    let r = crate::import::commit_prepared(&mut at.s, &job.opts, "2026-01-01T00:00:00", prepared).unwrap();
    assert!(r.imported.is_empty() && r.failed.is_empty(), "{r:?}");
}

#[test]
fn wrong_options_are_refused_before_anything_is_imported() {
    let mut at = Place::new("options");
    let path = at.put("a.jpg", &jpeg(1, None));
    for (convert, says) in [
        (json!("dng"), "must be"),
        (json!({"raws": "dng"}), "no `raws`"),
        (json!({"raw": "tiff"}), "keep|dng"),
        (json!({"raw": "dng", "compression": "zip"}), "jxlHigh"),
        (json!({"photos": "avif"}), "keep|heic|jpeg|jxl"),
        (json!({"photos": "jpeg", "quality": 0}), "1 to 100"),
        (json!({"photos": "jpeg", "quality": 101}), "1 to 100"),
        (json!({"photos": "jpeg", "lossless": true}), "lossy"),
        (json!({"photos": "jpeg", "keepOriginal": "yes"}), "true or false"),
    ] {
        let e = at.s.execute("library.import", &json!({"paths": [path], "mode": "copy", "convert": convert})).unwrap_err().to_string();
        assert!(e.contains(says), "{convert}: {e}");
    }
    assert_eq!(at.s.catalog.len(), 0);
    assert!(super::Convert::parse(None).unwrap().is_off() && super::Convert::parse(Some(&json!({}))).unwrap().is_off());
    assert!(super::Convert::parse(Some(&json!({"raw": "keep", "photos": "keep"}))).unwrap().is_off());
}

/// The reasons are words other code reads.
#[test]
fn reasons_are_said_in_one_word() {
    let all =
        [WhyKept::Bigger, WhyKept::Hdr, WhyKept::Transparency, WhyKept::Depth, WhyKept::Bits, WhyKept::Several, WhyKept::Motion, WhyKept::Colours];
    let words: Vec<String> = all.iter().chain(&[WhyKept::Unsupported, WhyKept::Failed]).map(|r| json!(r).as_str().unwrap().to_string()).collect();
    assert_eq!(words, ["bigger", "hdr", "transparency", "depth", "bits", "several", "motion", "colours", "unsupported", "failed"]);
}

/// The raws of the test-raws set (`None` without them): all with `LIGHTCRAFT_ALL_RAWS=1`, which takes minutes and prints the tables of
/// `docs/import-convert.md`; the ones whose name has `LIGHTCRAFT_ONLY_RAW` in it; else the few in `some`.
fn test_raws(some: &[&str]) -> Option<(Vec<String>, bool)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/lightbites-swift/test-raws");
    let only = std::env::var("LIGHTCRAFT_ONLY_RAW").ok();
    let all = std::env::var_os("LIGHTCRAFT_ALL_RAWS").is_some();
    let mut files = crate::import::expand(&[root.to_string_lossy().into_owned()], None, &[]);
    files.retain(|f| {
        !f.to_lowercase().ends_with("dng")
            && match &only {
                Some(o) => f.contains(o.as_str()),
                None => all || some.iter().any(|s| f.ends_with(s)),
            }
    });
    if files.is_empty() {
        lightcraft_testkit::skip!(Corpus, "no raws in apps/lightbites-swift/test-raws");
        return None;
    }
    Some((files, all))
}

/// Real raws as DNGs of each compression: exact where that is promised, close where it isn't, or kept because they got no smaller.
#[test]
fn real_raws_through_the_import() {
    // (a small Bayer raw, and one whose ISO is not in its Exif)
    let Some((files, all)) = test_raws(&["20170902_0047.NEF", "P1010607.RW2"]) else { return };
    let compressions: &[&str] = if all { &["lossless", "jxl", "jxlHigh", "jxlMedium", "jxlSmall"] } else { &["jxl", "jxlSmall"] };
    for f in &files {
        let source = std::fs::read(f).unwrap();
        let own = lightcraft_raw::decode(&source).ok();
        let mut line = format!("{} {:.1} MB", Path::new(f).file_name().unwrap().to_string_lossy(), source.len() as f64 / 1e6);
        for &compression in compressions {
            let mut at = Place::new("real");
            let r = at.import(&[f], "copy", json!({"raw": "dng", "compression": compression}));
            let p = at.photo(&r);
            let bytes = std::fs::read(file(&p)).unwrap();
            let Some(own) = &own else {
                assert_eq!((reason(&r), bytes == source), ("unsupported", true), "{f} {r}");
                line += " kept";
                continue;
            };
            if p.converted_from.is_none() {
                assert_eq!((reason(&r), bytes == source), ("bigger", true), "{f} {compression} {r}");
                line += " bigger";
                continue;
            }
            let back = lightcraft_raw::decode(&bytes).unwrap();
            let (RawData::U16(a), RawData::U16(b)) = (&own.data, &back.data) else { panic!("integer data") };
            let range = f64::from(own.white_at(0));
            let mean = a.iter().zip(b).map(|(x, y)| f64::from(x.abs_diff(*y))).sum::<f64>() / a.len() as f64 / range;
            assert!(if compression == "lossless" || compression == "jxl" { a == b } else { mean < 0.006 }, "{f} {compression}: {mean}");
            line += &format!(" {:.0} % ({:.4})", 100.0 * bytes.len() as f64 / source.len() as f64, mean);
        }
        eprintln!("{line}");
    }
}

/// Where two settings differ, as `path: one, not the other`.
fn differences(at: &str, is: &Value, was: &Value, out: &mut Vec<String>) {
    match (is, was) {
        (Value::Object(a), Value::Object(b)) => {
            for k in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
                differences(&format!("{at}.{k}"), &is[k], &was[k], out);
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            a.iter().zip(b).enumerate().for_each(|(i, (a, b))| differences(&format!("{at}[{i}]"), a, b, out));
        }
        _ if is != was => out.push(format!("{at}: {is:.80}, not {was:.80}")),
        _ => {}
    }
}

/// The picture is the same one too: a raw imported as it is and as a DNG opens with the same settings, sides, camera and lens, and
/// is drawn the same with the look it starts with. Skipped without the raws.
#[test]
fn a_converted_raw_is_drawn_like_the_original() {
    // (a Nikon with its look fitted to its JPEG, one on the Kelvin scale of its camera, a Canon with a neutral look and measured vignetting)
    let Some((files, all)) = test_raws(&["20170902_0047.NEF", "P1010607.RW2", "Canon_EOS_RP_CRAW_ISO_100_crop_nodual.CR3"]) else { return };
    let mut wrong = Vec::new();
    let edge = if all { 1200 } else { 600 };
    for f in &files {
        let name = Path::new(f).file_name().unwrap().to_string_lossy().into_owned();
        let import = |convert: Value| {
            let mut at = Place::new("drawn");
            let r = at.import(&[f], "copy", convert);
            let p = at.photo(&r);
            (at, p, r["unconverted"][0]["reason"].clone())
        };
        let facts = |p: &Photo| {
            json!({
                "sides": [p.width, p.height], "captured": p.captured, "meta": p.meta, "wb": p.as_shot_wb, "develop": *p.develop,
                "look": p.import_look.as_deref(), "lens": p.embedded_lens, "relative": p.relative_wb(), "fitted": p.fitted_look(),
            })
        };
        let draw = |(at, p, _): &mut (Place, Photo, Value)| {
            let drawn = at.s.render_now(p.id, edge, edge).unwrap().image;
            // (a lens correction measured from the camera's JPEG is found by the first decode)
            let lens = at.s.catalog.photo(p.id).unwrap().embedded_lens.clone();
            // what a frontend that develops the file itself asks for to draw it as this engine does
            let asked = ["photo.cameraTone", "photo.localTone", "photo.cameraMatch", "photo.lensProfile"];
            let answers = asked.map(|c| at.s.execute(c, &json!({"id": p.id.0, "decode": true})).unwrap());
            (drawn, json!(lens), json!(answers))
        };
        let mut original = import(Value::Null);
        let (shown, measured, said) = draw(&mut original);
        for compression in ["lossless", "jxl", "jxlHigh", "jxlSmall"] {
            let mut made = import(json!({"raw": "dng", "compression": compression, "allowBigger": true}));
            // (a raw the engine doesn't decode stays the file it is)
            if made.2 == "unsupported" {
                continue;
            }
            if made.1.converted_from.is_none() {
                wrong.push(format!("{name} {compression}: kept, {}", made.2));
                continue;
            }
            let mut differ = Vec::new();
            differences("", &facts(&made.1), &facts(&original.1), &mut differ);
            let (drawn, lens, says) = draw(&mut made);
            let exact = compression == "lossless" || compression == "jxl";
            differences(".lens drawn", &lens, &measured, &mut differ);
            // (how bright and coloured the scene is follows the samples, which a lossy file has nearly)
            if exact {
                differences(".answers", &says, &said, &mut differ);
            }
            wrong.extend(differ.into_iter().map(|d| format!("{name} {compression} {d}")));
            let sides = ((shown.width, shown.height), (drawn.width, drawn.height));
            let off = shown.data.as_flattened().iter().zip(drawn.data.as_flattened()).map(|(x, y)| x.abs_diff(*y));
            let (most, mean) = (off.clone().max().unwrap_or(0), off.map(f64::from).sum::<f64>() / shown.data.as_flattened().len() as f64);
            eprintln!("{name} {compression}: {sides:?} at most {most}, {mean:.4} on average of 255");
            if sides.0 != sides.1 || if exact { most > 1 } else { mean > 1.5 } {
                wrong.push(format!("{name} {compression}: {sides:?} at most {most}, {mean:.4} on average"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Photo > Convert to DNG on a photo of the library (card #1055), edited before: it is drawn as it was, on its camera's white-balance
/// scale, with its virtual copy; undo takes it back to the raw. Skipped without the raws.
#[test]
fn a_raw_converted_in_the_library_is_drawn_as_before() {
    let Some((files, all)) = test_raws(&["20170902_0047.NEF", "P1010607.RW2", "Canon_EOS_RP_CRAW_ISO_100_crop_nodual.CR3"]) else { return };
    let mut wrong = Vec::new();
    let edge = if all { 1200 } else { 600 };
    for f in &files {
        let name = Path::new(f).file_name().unwrap().to_string_lossy().into_owned();
        let mut at = Place::new("in-library");
        let path = at.put(&name, &std::fs::read(f).unwrap());
        let r = at.import(&[&path], "add", Value::Null);
        let id = at.photo(&r).id;
        at.s.execute("develop.set", &json!({"control": "light.contrast", "value": 20})).unwrap();
        let copy = at.s.execute("photo.virtualCopy", &json!({"ids": [id.0]})).unwrap();
        assert!(at.s.catalog.photos().any(|p| p.copy_of == Some(id)), "{copy}");
        let look = |at: &mut Place| {
            let drawn = at.s.render_now(id, edge, edge).unwrap().image;
            let p = at.s.catalog.photo(id).unwrap().clone();
            let says = json!([p.camera_format(), p.relative_wb(), p.fitted_look(), p.as_shot_wb, *p.develop, p.width, p.height, p.embedded_lens]);
            (drawn, says, p)
        };
        let raw = look(&mut at);
        at.s.execute("library.select", &json!({"ids": [id.0]})).unwrap();
        let r = at.s.execute("photo.convertToDng", &json!({})).unwrap();
        if r["skipped"].to_string().contains("unsupported raw variant") {
            // (nothing here decodes it: it stays the raw it is)
            assert_eq!(at.s.catalog.photo(id).unwrap().format, raw.2.format, "{r}");
            continue;
        }
        if r["converted"].as_array().unwrap().is_empty() {
            wrong.push(format!("{name}: {r}"));
            continue;
        }
        let dng = look(&mut at);
        let from = dng.2.converted_from.as_deref().map(|c| (c.name.as_str(), c.format.as_str(), c.size));
        assert_eq!((dng.2.format.as_str(), from), ("DNG", Some((name.as_str(), raw.2.format.as_str(), raw.2.file_size))), "{name}");
        assert!(at.s.catalog.photos().filter(|p| p.copy_of == Some(id)).all(|p| p.converted_from == dng.2.converted_from), "{name}: its copy");
        if raw.1 != dng.1 {
            wrong.push(format!("{name}: {} became {}", raw.1, dng.1));
        }
        let off = raw.0.data.as_flattened().iter().zip(dng.0.data.as_flattened()).map(|(x, y)| x.abs_diff(*y));
        let (most, mean) = (off.clone().max().unwrap_or(0), off.map(f64::from).sum::<f64>() / raw.0.data.as_flattened().len() as f64);
        eprintln!("{name}: at most {most}, {mean:.4} on average of 255");
        if (raw.0.width, raw.0.height) != (dng.0.width, dng.0.height) || most > 1 {
            wrong.push(format!("{name}: at most {most}, {mean:.4} on average"));
        }
        at.s.execute("edit.undo", &json!({})).unwrap();
        let back = at.s.catalog.photo(id).unwrap();
        assert!((back.format == raw.2.format) && back.converted_from.is_none() && back.source == raw.2.source, "{name}: undone");
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What is left when the DNG's record says less: with its fitted look gone or out of date it is fitted again, to its own preview, and is
/// still the raw; with a damaged record it is the DNG its tags describe, as if there were none. Skipped without the raws.
#[test]
fn a_converted_raw_without_its_kept_look_or_its_record() {
    let Some((files, _)) = test_raws(&["20170902_0047.NEF"]) else { return };
    let mut wrong = Vec::new();
    for f in &files {
        let name = Path::new(f).file_name().unwrap().to_string_lossy().into_owned();
        let bytes = std::fs::read(f).unwrap();
        let Ok(raw) = lightcraft_raw::decode(&bytes) else { continue };
        let format = name.rsplit('.').next().unwrap().to_uppercase();
        let file = lightcraft_raw::SourceFile { name: name.clone(), size: bytes.len() as u64, hash: "ab".into(), format };
        let lossless = crate::import::RawTo::Lossless.compression();
        let mut damaged = super::raw::dng_of(raw.clone(), &bytes, None, lossless, None, Some(file.clone())).unwrap();
        let mut carry = lightcraft_raw::DngCarry::from_raw(&bytes, &raw.metadata);
        carry.preview = lightcraft_raw::DngCarry::from_dng(&damaged, &raw.metadata).preview;
        assert!(carry.preview.is_some(), "{name}");
        let written = |raw: &lightcraft_raw::RawImage, carry: &lightcraft_raw::DngCarry| {
            lightcraft_raw::write_dng_carrying(raw, &carry.options(lossless, None), carry).unwrap()
        };
        let mut tagged = raw.clone();
        crate::camera_preview::with_kept_look(&mut tagged, &bytes);
        let plain = written(&tagged, &carry);
        eprintln!("{name}: {} bytes, {} of them the record", damaged.len(), damaged.len().saturating_sub(plain.len()));
        carry.made_from(&lightcraft_raw::MadeFrom::new(file, &raw));
        let refit = written(&raw, &carry);
        let at = damaged.windows(21).position(|w| w == b"LightCraft camera raw").unwrap();
        damaged[at] = b'l';
        let draw = |name: &str, bytes: &[u8]| {
            let mut at = Place::new("record");
            let path = at.put(name, bytes);
            let r = at.import(&[&path], "copy", Value::Null);
            let p = at.photo(&r);
            let image = at.s.render_now(p.id, 600, 600).unwrap().image;
            (image, json!([*p.develop, p.camera_format(), p.converted_from, p.width, p.height]))
        };
        let (original, refit) = (draw(&name, &bytes), draw("refit.dng", &refit));
        let mean = |a: &[u8], b: &[u8]| a.iter().zip(b).map(|(x, y)| f64::from(x.abs_diff(*y))).sum::<f64>() / a.len() as f64;
        let off = mean(original.0.data.as_flattened(), refit.0.data.as_flattened());
        eprintln!("{name}: fitted again, {off:.4} on average of 255");
        if off > 1.5 || refit.1[0] != original.1[0] {
            wrong.push(format!("{name}: fitted again, {off:.4} on average"));
        }
        let (damaged, plain) = (draw("damaged.dng", &damaged), draw("plain.dng", &plain));
        let off = mean(damaged.0.data.as_flattened(), plain.0.data.as_flattened());
        if off > 0.0 || damaged.1 != plain.1 || damaged.1[1] != "DNG" {
            wrong.push(format!("{name}: a damaged record, {off:.4} on average, {} and {}", damaged.1, plain.1));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What the cameras' own JPEGs (the full-size ones raws carry) take as JPEG XL and as smaller JPEGs, and that each looks the same to the
/// check at every quality the app offers. Skipped without the raws.
#[test]
fn camera_jpegs_convert_at_every_quality() {
    let Some((files, all)) = test_raws(&["Canon_EOS_RP_CRAW_ISO_100_crop_nodual.CR3"]) else { return };
    for f in files {
        let Some(jpeg) = crate::files::embedded_jpeg(&f, 8192).map(|j| j.bytes).filter(|b| b.len() > 500_000) else { continue };
        let mut line = format!("{} {:.1} MB:", Path::new(&f).file_name().unwrap().to_string_lossy(), jpeg.len() as f64 / 1e6);
        // (the check is hardest on the lowest quality; the app offers 60 and up)
        let qualities: &[u8] = if all { &[95, 85, 75, 60, 30] } else { &[60] };
        let lossy = qualities.iter().map(|q| json!({"photos": "jxl", "quality": q}));
        for convert in std::iter::once(json!({"photos": "jxl", "lossless": true})).chain(lossy) {
            let what = convert.to_string();
            let mut at = Place::new("camera-jpeg");
            let path = at.put("a.jpg", &jpeg);
            let r = at.import(&[&path], "copy", convert);
            let p = at.photo(&r);
            line += &match p.converted_from {
                Some(_) => format!(" {:.0} %", 100.0 * p.file_size as f64 / jpeg.len() as f64),
                None => format!(" {}", r["unconverted"][0]["detail"].as_str().unwrap_or("?")),
            };
            assert!(p.converted_from.is_some() || reason(&r) == "bigger", "{f} {what}: {r}");
        }
        eprintln!("{line}");
    }
}
