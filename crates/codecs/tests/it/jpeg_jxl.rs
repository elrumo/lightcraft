//! A JPEG repacked as JPEG XL: the same picture, the right way up, and the same JPEG again.

use lightcraft_codecs::*;

const XMP: &str = "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>";

/// A photo-like JPEG with an Exif block of orientation `o` and, with `icc`, a colour profile.
fn jpeg(w: usize, h: usize, o: u16, icc: Option<&[u8]>, sub: ChromaSubsampling) -> (Vec<u8>, Vec<u8>) {
    let data: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .flat_map(|(x, y)| {
            let n = ((x * 7919 + y * 104_729) % 23) as i32 - 11;
            let v = |f: f32| ((f * 255.0) as i32 + n).clamp(0, 255) as u8;
            let (u, t) = (x as f32 / w as f32, y as f32 / h as f32);
            // (no value near the ends: a JPEG decoder cuts what its rounding takes past them, a JPEG XL one keeps it)
            [v(0.2 + 0.6 * u), v(0.2 + 0.6 * t), v((u * 9.0).sin() * 0.3 + 0.5)]
        })
        .collect();
    let mut exif = lightcraft_exif(o);
    exif.extend_from_slice(&[0; 2]);
    let meta = EncodeMeta { icc, exif: Some(&exif), xmp: Some(XMP), ppi: None };
    let img = EncodeImage::new(w as u32, h as u32, 3, Samples::U8(&data));
    (encode_jpeg(&img, 92, sub, &meta).unwrap(), exif)
}

/// A TIFF header, one IFD, one tag: orientation.
fn lightcraft_exif(o: u16) -> Vec<u8> {
    let mut b = b"II*\0\x08\0\0\0\x01\0".to_vec();
    b.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0]);
    b.extend_from_slice(&o.to_le_bytes());
    b.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    b
}

#[test]
fn a_jpeg_is_repacked_and_comes_back_byte_for_byte() {
    let p3 = lightcraft_codecs::icc::write_named(NamedSpace::DisplayP3);
    let sizes = [(640, 480), (333, 217), (256, 128), (97, 1003)];
    for (i, (w, h)) in sizes.into_iter().enumerate() {
        for o in 1..=8u16 {
            for icc in [None, Some(p3.as_slice())] {
                let sub = if i % 2 == 0 { ChromaSubsampling::S420 } else { ChromaSubsampling::S444 };
                let (jpg, exif) = jpeg(w, h, o, icc, sub);
                let what = format!("{w}×{h} orientation {o} icc {}", icc.is_some());
                let jxl = jpeg_to_jxl(&jpg, Some(&exif), Some(XMP), o).unwrap_or_else(|e| panic!("{what}: {e}"));
                assert_eq!(jxl_to_jpeg(&jxl).unwrap(), jpg, "{what}");
                let (a, b) = (decode(&jpg, DecodeOptions::default()).unwrap(), decode(&jxl, DecodeOptions::default()).unwrap());
                assert_eq!(a.orientation, o, "{what}");
                assert_eq!(b.orientation, 1, "{what}: a JPEG XL is decoded upright");
                let sides = if o > 4 { (h as u32, w as u32) } else { (w as u32, h as u32) };
                let header = read_header(&jxl).unwrap();
                assert_eq!((header.width, header.height, header.orientation), (sides.0, sides.1, 1), "{what}: its sides are the picture's");
                assert_eq!((b.source_width, b.source_height), sides, "{what}");
                assert_eq!((b.exif.as_deref(), b.xmp.as_deref()), (Some(exif.as_slice()), Some(XMP)), "{what}");
                let upright = a.into_working().into_oriented(lightcraft_geom::Orientation::from_exif(o));
                let b = b.into_working();
                assert_eq!((upright.width, upright.height), (b.width, b.height), "{what}");
                let off = upright.data.iter().zip(&b.data).flat_map(|(p, q)| (0..3).map(move |c| (p[c] - q[c]).abs())).fold(0f32, f32::max);
                // (a decoder of its own rounds the inverse transform its own way, and has its own chroma filter)
                let bound = if sub == ChromaSubsampling::S444 { 0.03 } else { 0.15 };
                assert!(off < bound, "{what}: largest difference {off}");
            }
        }
    }
}

/// A camera's JPEG: an Exif block as large as a segment can be, an XMP packet of several kilobytes, and a picture that is longer than what a
/// decoder reads at once (it stops at the picture's end, so the packet must come before it).
#[test]
fn a_camera_jpeg_with_large_metadata_is_repacked() {
    let (_, mut exif) = jpeg(16, 16, 6, None, ChromaSubsampling::S444);
    exif.extend((0..65_000u32).map(|i| (i * 7 % 251) as u8));
    let xmp = format!("<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>{}", " ".repeat(12_000));
    let data: Vec<u8> = (0..900 * 700 * 3).map(|i: usize| (i / 400 % 180 + i * 7919 % 41 + 20) as u8).collect();
    let meta = EncodeMeta { icc: None, exif: Some(&exif), xmp: Some(&xmp), ppi: None };
    let jpg = encode_jpeg(&EncodeImage::new(900, 700, 3, Samples::U8(&data)), 95, ChromaSubsampling::S422, &meta).unwrap();
    let jxl = jpeg_to_jxl(&jpg, Some(&exif), Some("<x:xmpmeta>another</x:xmpmeta>"), 6).unwrap();
    assert!(jxl.len() < jpg.len());
    assert_eq!(jxl_to_jpeg(&jxl).unwrap(), jpg);
    let back = decode(&jxl, DecodeOptions::default()).unwrap();
    assert_eq!((back.exif.as_deref(), back.xmp.as_deref().map(str::trim_end)), (Some(exif.as_slice()), Some(xmp.trim_end())));
}

#[test]
fn what_is_not_a_jpeg_is_refused() {
    assert!(jpeg_to_jxl(b"", None, None, 1).is_err());
    assert!(jpeg_to_jxl(b"not a jpeg at all, not even nearly", None, None, 6).is_err());
    let (jpg, _) = jpeg(64, 64, 6, None, ChromaSubsampling::S444);
    for cut in [2, 40, 200, jpg.len() / 2] {
        // (a cut-short JPEG is refused, or given back as it is: never a panic, never another picture)
        if let Ok(jxl) = jpeg_to_jxl(&jpg[..cut], None, None, 6) {
            assert_eq!(jxl_to_jpeg(&jxl).unwrap(), &jpg[..cut]);
        }
    }
    // a JPEG XL that was not made from a JPEG
    let data = vec![90u8; 32 * 32 * 3];
    let plain = encode_jxl(&EncodeImage::new(32, 32, 3, Samples::U8(&data)), &JxlOptions::default(), &EncodeMeta::default()).unwrap();
    assert!(jxl_to_jpeg(&plain).is_err());
}
