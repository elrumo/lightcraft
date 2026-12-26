use super::*;
use crate::{Cfa, DngCompression, DngWriteOptions, Mat3, Opcode, RawData, Rect, decode, probe_info, write_dng_carrying, write_dng_smaller};

const W: usize = 64;
const H: usize = 48;

/// A small Nikon-like raw: a Bayer mosaic with four black levels, white-balance multipliers and no matrices.
fn camera_raw() -> RawImage {
    RawImage {
        format: RawFormat::Nef,
        width: W,
        height: H,
        cpp: 1,
        data: RawData::U16((0..W * H).map(|i| 600 + (i * 7 % 9000) as u16).collect()),
        cfa: Some(Cfa::bayer("RGGB").unwrap()),
        bits: 14,
        black: BlackLevel { repeat_rows: 2, repeat_cols: 2, values: vec![600.1, 601.3, 599.7, 602.9], delta_h: vec![], delta_v: vec![] },
        white: vec![15_892.0],
        active_area: Rect::new(0, 0, W, H),
        crop: Rect::new(2, 2, W - 4, H - 4),
        orientation: crate::Orientation::Rotate90,
        color: ColorData {
            kelvin_presets: KelvinPresets::new([(2500.0, [1.0, 1.0, 3.0]), (5000.0, [1.6, 1.0, 2.0]), (7500.0, [2.0, 1.0, 1.5])]),
            baseline_exposure: 0.35,
            ..Default::default()
        },
        wb_multipliers: Some([1.9, 1.0, 1.4]),
        linearized: false,
        opcodes: Default::default(),
        metadata: crate::Metadata { make: Some("NIKON CORPORATION".into()), model: Some("NIKON Z 6".into()), ..Default::default() },
        lens_metadata: Default::default(),
        pixel_aspect: 1.0,
    }
}

fn record(raw: &RawImage) -> MadeFrom {
    let file = SourceFile { name: "DSC_0001.NEF".into(), size: 25_000_000, hash: "ab12".into(), format: "NEF".into() };
    MadeFrom { look: Some("{\"a\":1}".into()), ..MadeFrom::new(file, raw) }
}

/// The DNG of `raw` with the tags other programs read and `private` (its record) in it.
fn dng(raw: &RawImage, private: Option<Vec<u8>>) -> Vec<u8> {
    let mut written = raw.clone();
    written.color = ColorData {
        illuminant: [21, 0],
        color_matrix: [Some(Mat3([[0.7, -0.1, -0.05], [-0.4, 1.2, 0.2], [-0.1, 0.2, 0.6]])), None],
        as_shot_neutral: Some([0.5, 1.0, 0.7]),
        ..Default::default()
    };
    // (what only other programs are to apply)
    written.opcodes.list3.push(Opcode::FixVignetteRadial { k: [0.2, 0.0, 0.0, 0.0, 0.0], center: [0.5, 0.5] });
    let carry = DngCarry { ifd0: private.into_iter().map(|p| (t::DNG_PRIVATE_DATA, Value::Byte(p))).collect(), ..Default::default() };
    let compression = DngCompression::Lj92 { tile: 32 };
    write_dng_carrying(&written, &DngWriteOptions { compression, ..Default::default() }, &carry).unwrap()
}

#[test]
fn a_dng_with_a_record_is_the_raw_it_was_made_of() {
    let raw = camera_raw();
    let file = dng(&raw, record(&raw).pack());
    assert_eq!(crate::probe(&file), Some(RawFormat::Dng), "still a DNG to whoever asks the file");
    let back = decode(&file).unwrap();
    assert_eq!((back.format, back.color.clone(), back.wb_multipliers), (RawFormat::Nef, raw.color.clone(), raw.wb_multipliers));
    assert_eq!((&back.black, &back.white, &back.data, &back.opcodes.list3), (&raw.black, &raw.white, &raw.data, &raw.opcodes.list3));
    let info = probe_info(&file).unwrap();
    assert_eq!((info.format, info.color, info.wb_multipliers), (RawFormat::Nef, raw.color.clone(), raw.wb_multipliers));
    assert_eq!(made_from(&file), Some(record(&raw)));
    assert_eq!(back.develop(crate::Method::Bilinear).unwrap().data, raw.develop(crate::Method::Bilinear).unwrap().data);

    // the tags other programs read are there all the same
    let as_written = crate::convert::decode_as_written(&file).unwrap();
    assert!(as_written.format == RawFormat::Dng && crate::color::has_matrix(&as_written.color) && as_written.opcodes.list3.len() == 1);
}

/// A Panasonic's two whites are for 3200 K studio tungsten and D55, not A and D65: read as those, its DNG was 2400 K cooler than the
/// raw, and Convert to DNG refused the file.
#[test]
fn a_record_keeps_the_lights_its_whites_are_for() {
    let mut raw = camera_raw();
    let lights = [lightcraft_color::Xy::new(0.4234, 0.3990), lightcraft_color::Xy::new(0.3324, 0.3474)];
    raw.color.kelvin_presets = KelvinPresets::from_neutral_lights(lights, [[1.4, 1.0, 2.6], [2.2, 1.0, 1.6]]);
    assert_ne!(raw.color.kelvin_presets, KelvinPresets::from_neutral_pair([1.4, 1.0, 2.6], [2.2, 1.0, 1.6]));
    assert_eq!(decode(&dng(&raw, record(&raw).pack())).unwrap().color, raw.color);
}

#[test]
fn a_rewrite_keeps_the_record_and_the_tags() {
    let raw = camera_raw();
    let file = dng(&raw, record(&raw).pack());
    let smaller = write_dng_smaller(&file, DngCompression::Deflate { tile: 32, half: false }).unwrap().bytes;
    assert_eq!(made_from(&smaller), Some(record(&raw)));
    let (was, is) = (crate::convert::decode_as_written(&file).unwrap(), crate::convert::decode_as_written(&smaller).unwrap());
    assert_eq!((is.color, is.opcodes.list3), (was.color, was.opcodes.list3));
    // developed, it isn't a camera's raw any more
    let developed = write_dng_smaller(&file, DngCompression::LossyJpeg { tile: 32, quality: 90, long_edge: None }).unwrap().bytes;
    assert!(made_from(&developed).is_none() && decode(&developed).unwrap().format == RawFormat::Dng);
}

/// Another program's private data, a record of another picture and one that makes no sense: the DNG is the one its tags describe.
#[test]
fn a_dng_without_a_sound_record_is_any_dng() {
    let raw = camera_raw();
    let plain = decode(&dng(&raw, None)).unwrap();
    assert_eq!(plain.format, RawFormat::Dng);
    let with = |change: fn(&mut MadeFrom)| {
        let mut of = record(&raw);
        change(&mut of);
        of.pack()
    };
    let packed = |json: &[u8]| Some([SIGNATURE, &miniz_oxide::deflate::compress_to_vec_zlib(json, 6)].concat());
    let huge = String::from_utf8(serde_json::to_vec(&record(&raw)).unwrap()).unwrap().replace("15892.0", "1e39");
    assert!(huge.contains("1e39"));
    let private: Vec<(&str, Option<Vec<u8>>)> = vec![
        ("another maker's", Some(b"Adobe\0MakN\0\0\0\x04abcd".to_vec())),
        ("nothing but a name", Some(SIGNATURE.to_vec())),
        ("not deflated", Some([SIGNATURE, b"{\"format\":\"Nef\"}"].concat())),
        ("not JSON", packed(b"hello")),
        ("fields missing", packed(b"{\"format\":\"Nef\"}")),
        ("a bomb", packed(&vec![b' '; MAX_JSON + 1])),
        ("a number no float holds", packed(huge.as_bytes())),
        ("another size", with(|of| of.width += 2)),
        ("three samples", with(|of| of.cpp = 3)),
        ("a DNG", with(|of| of.format = RawFormat::Dng)),
        ("no white", with(|of| of.white.clear())),
        ("white of zero", with(|of| of.white = vec![0.0])),
        ("no black", with(|of| of.black.values.clear())),
        ("black of another shape", with(|of| of.black.repeat_rows = usize::MAX)),
        ("black without rows", with(|of| (of.black.repeat_rows, of.black.values) = (0, vec![1.0]))),
        ("black columns", with(|of| of.black.delta_h = vec![1.0; 3])),
        ("negative gains", with(|of| of.wb_multipliers = Some([-1.0, 1.0, 1.0]))),
        ("a neutral of zero", with(|of| of.color.as_shot_neutral = Some([0.0, 1.0, 1.0]))),
        ("a white nowhere", with(|of| of.color.as_shot_white_xy = Some(lightcraft_color::Xy::new(0.0, 0.0)))),
        ("an exposure of 1000 EV", with(|of| of.color.baseline_exposure = 1000.0)),
        ("more opcodes than there are", with(|of| of.own_opcodes = 9)),
    ];
    for (what, private) in private {
        assert!(private.is_some(), "{what}");
        let got = decode(&dng(&raw, private)).unwrap();
        assert_eq!((got.format, &got.color, &got.black, &got.data), (RawFormat::Dng, &plain.color, &plain.black, &plain.data), "{what}");
    }
}

/// Any byte of the record flipped, and the file cut anywhere: an error or a picture, never a panic.
#[test]
fn a_damaged_record_never_panics() {
    let raw = camera_raw();
    let private = record(&raw).pack().unwrap();
    for at in 0..private.len() {
        let mut bad = private.clone();
        bad[at] ^= 0x5a;
        let file = dng(&raw, Some(bad));
        let got = decode(&file).unwrap();
        let _ = (got.develop(crate::Method::Bilinear), got.develop_binned(2, 0.98), crate::color::as_shot_white_xy(&got), probe_info(&file));
    }
    // (numbers changed where the JSON still reads)
    let json = serde_json::to_vec(&record(&raw)).unwrap();
    for at in (0..json.len()).filter(|&i| json[i].is_ascii_digit()) {
        for digit in *b"09-e" {
            let mut bad = json.clone();
            bad[at] = digit;
            let packed = [SIGNATURE, &miniz_oxide::deflate::compress_to_vec_zlib(&bad, 1)].concat();
            let got = decode(&dng(&raw, Some(packed))).unwrap();
            let white = crate::color::as_shot_white_xy(&got);
            let _ = (got.develop(crate::Method::Bilinear), crate::color::camera_transform(&got, white));
        }
    }
    let file = dng(&raw, Some(private));
    for len in (0..file.len()).step_by(61) {
        let _ = (made_from(&file[..len]), decode(&file[..len]));
    }
}
