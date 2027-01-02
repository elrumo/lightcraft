use std::io::Cursor;

use filmcraft_h264enc::{Encoder, EncoderConfig, PacketFormat, Profile, RateControl, YuvFrame};
use filmcraft_isobmff::{AvcConfig, Brand, Mp4Writer, SampleEntry, TrackConfig, WriteSample, WriterOptions};

use crate::info::parse_iso6709;
use crate::yuv::{Color, Frame, Plane, Reading, Shoulder, to_working};
use crate::{Clip, Error, is_video, probe};

use crate::testdata::{H, STEP, W, clip};

/// Mean of the red channel of a picture (linear Rec.2020).
fn mean_red(img: &lightcraft_raster::Rgb32f) -> f32 {
    img.data.iter().map(|p| p[0]).sum::<f32>() / img.data.len() as f32
}

#[test]
fn probe_reads_size_duration_and_codec() {
    let data = clip(20, 10, 0);
    assert!(is_video(&data));
    let info = probe(data).unwrap();
    assert_eq!((info.width, info.height, info.codec), (W as u32, H as u32, "h264"));
    assert!((info.duration - 2.0).abs() < 0.01, "{}", info.duration);
    assert!((info.fps - 10.0).abs() < 0.1, "{}", info.fps);
    assert_eq!((info.frames, info.rotation, info.has_audio, info.hdr), (20, 0, false, false));
    assert_eq!(info.unsupported, None);
}

#[test]
fn a_poster_is_a_key_frame_of_the_right_size_and_not_black() {
    let c = Clip::open(clip(20, 10, 0)).unwrap();
    let img = c.poster(512).unwrap();
    assert_eq!((img.width, img.height), (W, H));
    assert!(mean_red(&img) > 0.005, "{}", mean_red(&img));
}

#[test]
fn a_poster_skips_a_black_start() {
    // pictures 0-9 are black (luma 16), the clip then brightens: the poster must not be the first key frame
    let mut cfg = EncoderConfig::new(W as u32, H as u32, 10, 1);
    cfg.profile = Profile::Baseline;
    cfg.rate = RateControl::Qp(18);
    cfg.keyint = 5;
    cfg.scenecut = false;
    cfg.threads = 1;
    cfg.format = PacketFormat::LengthPrefixed;
    let mut enc = Encoder::new(cfg).unwrap();
    let avcc = AvcConfig::parse(&enc.avcc()).unwrap();
    let mut w = Mp4Writer::new(Cursor::new(Vec::new()), WriterOptions::new(Brand::Mp4)).unwrap();
    let t = w.add_track(TrackConfig::new(SampleEntry::avc(avcc, W as u16, H as u16), 10 * STEP as u32)).unwrap();
    let mut out = Vec::new();
    for i in 0..20 {
        let l = if i < 10 { 16 } else { 150 };
        let (y, u, v) = (vec![l; W * H], vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
        out.extend(enc.encode(&YuvFrame { y: &y, u: &u, v: &v, y_stride: W, uv_stride: W / 2 }, i * STEP).unwrap());
    }
    out.extend(enc.flush());
    for p in &out {
        w.write_sample(t, WriteSample { data: &p.data, duration: STEP as u32, composition_offset: 0, is_sync: p.keyframe }).unwrap();
    }
    let c = Clip::open(w.finish().unwrap().into_inner()).unwrap();
    // 10 % in is picture 2 (black), 25 % picture 5 (black), 50 % picture 10 (bright)
    assert!(mean_red(&c.poster(512).unwrap()) > 0.1);
}

#[test]
fn frame_at_decodes_forward_from_the_key_frame() {
    let c = Clip::open(clip(20, 10, 0)).unwrap();
    let reds: Vec<f32> = [0.0, 0.3, 0.9, 1.0, 1.3, 1.9].iter().map(|t| mean_red(&c.frame_at(*t, 512).unwrap())).collect();
    // each is at a different picture (0, 3, 9, 10, 13, 19) and the clip brightens, so the order is the time order
    assert!(reds.windows(2).all(|w| w[0] < w[1]), "{reds:?}");
}

#[test]
fn frame_at_follows_presentation_order_with_b_pictures() {
    let c = Clip::open(clip(20, 10, 2)).unwrap();
    let reds: Vec<f32> = (0..20).step_by(3).map(|i| mean_red(&c.frame_at(i as f64 / 10.0, 512).unwrap())).collect();
    assert!(reds.windows(2).all(|w| w[0] < w[1]), "{reds:?}");
}

#[test]
fn a_time_outside_the_clip_is_clamped() {
    let c = Clip::open(clip(20, 10, 0)).unwrap();
    let last = mean_red(&c.frame_at(1.9, 512).unwrap());
    assert!((mean_red(&c.frame_at(1e9, 512).unwrap()) - last).abs() < 1e-4);
    assert!((mean_red(&c.frame_at(f64::NAN, 512).unwrap()) - mean_red(&c.frame_at(0.0, 512).unwrap())).abs() < 1e-4);
    assert!(mean_red(&c.frame_at(-5.0, 512).unwrap()) < last);
}

#[test]
fn the_picture_is_reduced_for_a_small_request() {
    let c = Clip::open(clip(10, 10, 0)).unwrap();
    // 128 px long side, asked for at most about 2 × 16 px: reduced by 4
    let img = c.frame_at(0.0, 16).unwrap();
    assert_eq!((img.width, img.height), (W / 4, H / 4));
}

#[test]
fn damaged_files_are_errors_not_panics() {
    let data = clip(20, 10, 2);
    // truncated at every eighth of the file, and with a run of garbage written over the middle
    for cut in (1..8).map(|k| data.len() * k / 8) {
        let part = data[..cut].to_vec();
        if let Ok(c) = Clip::open(part) {
            let _ = c.poster(256);
            let _ = c.frame_at(1.0, 256);
        }
    }
    let mut bad = data.clone();
    let mid = bad.len() / 2;
    for b in &mut bad[mid..mid + 200] {
        *b = 0xA5;
    }
    if let Ok(c) = Clip::open(bad) {
        let _ = c.poster(256);
        let _ = c.frame_at(1.0, 256);
    }
    assert!(matches!(probe(vec![0u8; 100]), Err(Error::Malformed(_) | Error::Io(_))));
    assert!(probe(Vec::new()).is_err());
    assert!(!is_video(b"\xFF\xD8\xFF\xE0\0\x10JFIF\0\x01\x01"));
}

/// The same for the HEVC decoder: every byte of a 4:2:2 clip turned over in its turn, and the file cut at every 64th.
#[cfg(all(feature = "hevc", feature = "encode"))]
#[test]
fn a_damaged_422_clip_is_an_error_not_a_panic() {
    let data = crate::testdata::clip_422();
    let read = |bytes: Vec<u8>| {
        let clip = Clip::open(bytes)?;
        clip.poster(64)?;
        clip.frame_at(0.3, 64)
    };
    let bent = (0..data.len()).map(|i| {
        let mut bad = data.clone();
        bad[i] ^= 0xFF;
        bad
    });
    let cut = (0..data.len()).step_by(64).map(|n| data[..n].to_vec());
    for (n, bytes) in bent.chain(cut).enumerate() {
        // (a panic in the decoder is caught and reported in these words: none is needed)
        if let Err(Error::Malformed(why)) = read(bytes) {
            assert!(!why.starts_with("the video decoder failed while"), "damage {n}: {why}");
        }
    }
}

#[test]
fn only_movie_files_are_videos() {
    assert!(is_video(b"\0\0\0\x20ftypisom\0\0\x02\0"));
    assert!(is_video(b"\0\0\0\x14ftypqt  \0\0\0\0"));
    assert!(is_video(b"\0\0\0\x08wide\0\0\0\x08mdat"));
    // HEIC / AVIF stills and audio files are not
    assert!(!is_video(b"\0\0\0\x18ftypheic\0\0\0\0"));
    assert!(!is_video(b"\0\0\0\x18ftypavif\0\0\0\0"));
    assert!(!is_video(b"\0\0\0\x18ftypM4A \0\0\0\0"));
    assert!(!is_video(b"\0\0"));
}

#[test]
fn iso6709_positions() {
    assert_eq!(parse_iso6709("+48.8584+002.2945+010.000/"), Some((48.8584, 2.2945)));
    assert_eq!(parse_iso6709("-33.8688+151.2093/"), Some((-33.8688, 151.2093)));
    assert_eq!(parse_iso6709("+95.0+002.0/"), None);
    assert_eq!(parse_iso6709("+48.8584"), None);
    assert_eq!(parse_iso6709(""), None);
}

fn frame(w: usize, h: usize, y: u8, c: u8, color: Color) -> Frame {
    Frame {
        width: w,
        height: h,
        chroma_width: w.div_ceil(2),
        chroma_height: h.div_ceil(2),
        bit_depth: 8,
        y: Plane::U8(vec![y; w * h]),
        u: Plane::U8(vec![c; w.div_ceil(2) * h.div_ceil(2)]),
        v: Plane::U8(vec![c; w.div_ceil(2) * h.div_ceil(2)]),
        y_stride: w,
        uv_stride: w.div_ceil(2),
        pts: 0,
        color,
    }
}

#[test]
fn limited_range_black_and_white_map_to_zero_and_one() {
    let color = Color { full_range: false, primaries: 1, transfer: 1, matrix: 1 };
    let black = to_working(&frame(8, 8, 16, 128, color), 64, 0, Reading::Shown(Shoulder::Short)).unwrap();
    let white = to_working(&frame(8, 8, 235, 128, color), 64, 0, Reading::Shown(Shoulder::Short)).unwrap();
    assert!(black.data.iter().all(|p| p.iter().all(|c| c.abs() < 1e-4)));
    // white is (1, 1, 1) in the working space too (white-preserving primaries conversion)
    assert!(white.data.iter().all(|p| p.iter().all(|c| (c - 1.0).abs() < 1e-3)), "{:?}", white.data[0]);
}

#[test]
fn rotation_turns_the_picture() {
    let color = Color { full_range: true, primaries: 1, transfer: 1, matrix: 1 };
    let img = to_working(&frame(8, 4, 100, 128, color), 64, 1, Reading::Shown(Shoulder::Short)).unwrap();
    assert_eq!((img.width, img.height), (4, 8));
}

#[test]
fn a_picture_with_short_planes_is_refused() {
    let mut f = frame(8, 8, 100, 128, Color::UNSPECIFIED);
    f.y = Plane::U8(vec![0; 10]);
    assert!(to_working(&f, 64, 0, Reading::Shown(Shoulder::Short)).is_err());
    let mut g = frame(8, 8, 100, 128, Color::UNSPECIFIED);
    g.width = usize::MAX;
    assert!(to_working(&g, 64, 0, Reading::Shown(Shoulder::Short)).is_err());
    let mut h = frame(8, 8, 100, 128, Color::UNSPECIFIED);
    h.bit_depth = 31;
    assert!(to_working(&h, 64, 0, Reading::Shown(Shoulder::Short)).is_err());
}

/// A camera's 4:2:2 10-bit HEVC gets its pictures from this crate's own decoder: right way up, in the right colours, each at its
/// own time (a sync server has no other decoder to ask).
#[cfg(all(feature = "hevc", feature = "encode"))]
#[test]
fn a_cameras_422_hevc_is_decoded() {
    use crate::testdata::{H_422, W_422, clip_422};

    let clip = Clip::open(clip_422()).unwrap();
    let info = clip.info();
    assert_eq!((info.codec, info.format.as_str(), info.bit_depth), ("hevc", "10-bit 4:2:2 HEVC", 10));
    assert_eq!((info.width, info.height, info.unsupported.clone()), (W_422 as u32, H_422 as u32, None));

    // red over blue, at `signal` of full signal: linear BT.709 there and nothing in the other channels
    let check = |img: &lightcraft_raster::Rgb32f, signal: f32| {
        assert_eq!((img.width, img.height), (W_422, H_422));
        let to_709 = lightcraft_color::WORKING.to_space(&lightcraft_color::SRGB).to_f32();
        let light = lightcraft_color::transfer::srgb_to_linear(signal);
        for (row, want) in [(0, [light, 0.0, 0.0]), (20, [light, 0.0, 0.0]), (27, [0.0, 0.0, light]), (47, [0.0, 0.0, light])] {
            for col in [0, 31, 63] {
                let p = img.data[row * W_422 + col];
                let got = to_709.map(|m| m[0] * p[0] + m[1] * p[1] + m[2] * p[2]);
                assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() < 0.02), "row {row} column {col} at {signal}: {got:?}, not {want:?}");
            }
        }
    };
    check(&clip.poster(64).unwrap(), 0.4);
    check(&clip.frame_at(0.3, 64).unwrap(), 0.85);
    let mut times = Vec::new();
    clip.for_each_frame(0.0, 1.0, 64, |t, img| {
        check(&img, 0.4 + 0.15 * times.len() as f32);
        times.push(t);
        Ok(true)
    })
    .unwrap();
    assert!(times.len() == 4 && times.iter().zip([0.0, 0.1, 0.2, 0.3]).all(|(a, b)| (a - b).abs() < 1e-6), "{times:?}");
}

#[cfg(feature = "encode")]
mod encode {
    use std::io::Cursor;

    use super::*;
    use crate::testdata::clip_with_sound;
    use crate::{EncodeOptions, Mp4Encoder};

    /// 8-bit sRGB of a decoded picture (the working space is linear Rec.2020; a grey is the same grey in any of them).
    fn srgb(img: &lightcraft_raster::Rgb32f) -> lightcraft_raster::Rgba8 {
        let m = lightcraft_color::WORKING.to_space(&lightcraft_color::SRGB).to_f32();
        let mut out = lightcraft_raster::Rgba8::new(img.width, img.height);
        for (o, px) in out.data.iter_mut().zip(&img.data) {
            let q = [0, 1, 2].map(|r| m[r][0] * px[0] + m[r][1] * px[1] + m[r][2] * px[2]);
            let e = lightcraft_color::transfer::encode_srgb8;
            *o = [e(q[0]), e(q[1]), e(q[2]), 255];
        }
        out
    }

    fn opts() -> EncodeOptions {
        EncodeOptions { width: W, height: H, fps: 10.0, crf: 20.0, bframes: 2 }
    }

    #[test]
    fn pictures_in_a_range_come_in_the_order_they_are_shown() {
        let c = Clip::open(clip(20, 10, 2)).unwrap();
        let mut seen = Vec::new();
        c.for_each_frame(0.35, 1.25, 64, |t, img| {
            seen.push((t, mean_red(&img)));
            Ok(true)
        })
        .unwrap();
        // pictures 4 to 12 (0.4 s to 1.2 s)
        assert_eq!(seen.len(), 9, "{seen:?}");
        assert!(seen.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1), "{seen:?}");
        assert!((seen[0].0 - 0.4).abs() < 0.01 && (seen[8].0 - 1.2).abs() < 0.01, "{seen:?}");
        // the caller can stop it
        let mut n = 0;
        c.for_each_frame(0.0, 2.0, 64, |_, _| {
            n += 1;
            Ok(n < 3)
        })
        .unwrap();
        assert_eq!(n, 3);
        // an error from the caller comes back
        assert!(c.for_each_frame(0.0, 2.0, 64, |_, _| Err(Error::Unsupported("no".into()))).is_err());
    }

    #[test]
    fn a_clip_written_again_has_the_same_pictures_and_length() {
        let c = Clip::open(clip(20, 10, 2)).unwrap();
        let mut enc = Mp4Encoder::new(Cursor::new(Vec::new()), opts(), None).unwrap();
        c.for_each_frame(0.0, 2.0, 512, |t, img| enc.push(&srgb(&img), t).map(|()| true)).unwrap();
        let bytes = enc.finish().unwrap().into_inner();
        let info = probe(bytes.clone()).unwrap();
        assert_eq!((info.width, info.height, info.codec, info.frames), (W as u32, H as u32, "h264", 20), "{info:?}");
        assert!((info.duration - 2.0).abs() < 0.05, "{}", info.duration);
        // and the pictures are the same ones, in the same order
        let (a, b) = (Clip::open(bytes).unwrap(), Clip::open(clip(20, 10, 2)).unwrap());
        for t in [0.0, 0.5, 1.0, 1.5, 1.9] {
            let (x, y) = (mean_red(&a.frame_at(t, 64).unwrap()), mean_red(&b.frame_at(t, 64).unwrap()));
            assert!((x - y).abs() < 0.02, "{t}: {x} vs {y}");
        }
    }

    #[test]
    fn a_trimmed_clip_keeps_its_part_and_its_sound() {
        let c = Clip::open(clip_with_sound(20, 10, 2)).unwrap();
        assert!(c.info().has_audio);
        let sound = c.audio_track().expect("a sound track");
        let mut enc = Mp4Encoder::new(Cursor::new(Vec::new()), opts(), Some(&sound)).unwrap();
        c.for_each_frame(0.5, 1.5, 512, |t, img| enc.push(&srgb(&img), t - 0.5).map(|()| true)).unwrap();
        let copied = enc.copy_audio(&c, &sound, 0.5, 1.5).unwrap();
        // a second of 48 kHz in 1024-frame samples
        assert!((45..=48).contains(&copied), "{copied}");
        let bytes = enc.finish().unwrap().into_inner();
        let out = Clip::open(bytes).unwrap();
        let i = out.info();
        assert_eq!(i.frames, 10, "{i:?}");
        assert!((i.duration - 1.0).abs() < 0.06, "{}", i.duration);
        assert!(i.has_audio);
        // it starts at the 5th picture of the original
        let first = mean_red(&out.frame_at(0.0, 64).unwrap());
        let original = mean_red(&c.frame_at(0.5, 64).unwrap());
        assert!((first - original).abs() < 0.02, "{first} vs {original}");
    }

    #[test]
    fn the_encoder_refuses_what_it_cannot_write() {
        for bad in [
            EncodeOptions { width: 127, ..opts() },
            EncodeOptions { height: 0, ..opts() },
            EncodeOptions { fps: 0.0, ..opts() },
            EncodeOptions { fps: f64::NAN, ..opts() },
        ] {
            assert!(Mp4Encoder::new(Cursor::new(Vec::new()), bad, None).is_err(), "{bad:?}");
        }
        let mut enc = Mp4Encoder::new(Cursor::new(Vec::new()), opts(), None).unwrap();
        // a picture of another size, a time that is not one
        assert!(enc.push(&lightcraft_raster::Rgba8::new(64, 48), 0.0).is_err());
        assert!(enc.push(&lightcraft_raster::Rgba8::new(W, H), f64::NAN).is_err());
        assert!(enc.push(&lightcraft_raster::Rgba8::new(W, H), -1.0).is_err());
        // nothing pushed: nothing to finish
        assert!(enc.finish().is_err());
    }

    #[test]
    fn one_picture_is_a_clip() {
        let mut enc = Mp4Encoder::new(Cursor::new(Vec::new()), EncodeOptions { bframes: 0, ..opts() }, None).unwrap();
        enc.push(&lightcraft_raster::Rgba8::from_fn(W, H, |_, _| [200, 100, 50, 255]), 0.0).unwrap();
        let info = probe(enc.finish().unwrap().into_inner()).unwrap();
        assert_eq!(info.frames, 1);
    }
}

/// A log clip is read back to the light of its scene: the grey card where its camera put it, and highlights above white kept, in either range.
#[test]
fn a_log_clip_is_read_as_scene_light() {
    use lightcraft_color::log::LogProfile;
    let grey = |luma: u8, log| {
        let clip = Clip::open(crate::testdata::clip_with(4, 2, 0, |_| luma)).unwrap().with_log(log);
        let img = clip.frame_at(0.1, 64).unwrap();
        let p = img.get(img.width / 2, img.height / 2);
        assert!((p[0] - p[1]).abs() < 0.01 * p[1].max(0.01) && (p[2] - p[1]).abs() < 0.01 * p[1].max(0.01), "{p:?} is not grey");
        p[1]
    };
    // (the cameras' white papers: 18 % grey at 351, 420 and 433 of 1023 in C-Log3, S-Log3 and V-Log, in 8-bit luma a quarter of it)
    for (log, luma) in [(LogProfile::CanonLog3, 88), (LogProfile::SLog3Cine, 105), (LogProfile::VLog, 108)] {
        let g = grey(luma, Some(log));
        assert!((g - 0.18).abs() < 0.012, "{}: {g}", log.id());
        // (shown as the file has it, the card is darker than it was)
        assert!(grey(luma, None) < 0.16, "{}", log.id());
        // white of the file is far above the scene's white, and the brightest code further still
        let (white, top) = (grey(235, Some(log)), grey(250, Some(log)));
        assert!(white > 4.0 && top > white * 1.2 && top.is_finite(), "{}: {white} {top}", log.id());
    }
}

/// A frontend's decoder gives a log clip's signal as recorded; read with the profile it is the scene this crate's own decoder gives.
#[test]
fn a_frontends_signal_of_a_log_clip_is_the_same_scene() {
    use crate::yuv::scene_from_signal;
    use lightcraft_color::log::LogProfile;
    for full_range in [true, false] {
        for (y, u, v) in [(60u8, 128u8, 128u8), (90, 118, 136), (150, 131, 124), (220, 128, 128), (250, 128, 128)] {
            let mut f = frame(8, 8, y, u, Color { full_range, primaries: 1, transfer: 1, matrix: 1 });
            f.v = Plane::U8(vec![v; 16]);
            let scene = to_working(&f, 64, 0, Reading::Scene(LogProfile::CanonLog3)).unwrap();
            let (off, span, chroma) = if full_range { (0.0, 255.0, 255.0) } else { (16.0, 219.0, 224.0) };
            let [yn, pb, pr] = [(f32::from(y) - off) / span, (f32::from(u) - 128.0) / chroma, (f32::from(v) - 128.0) / chroma];
            let signal = [yn + 1.5748 * pr, yn - 0.1873 * pb - 0.4681 * pr, yn + 1.8556 * pb];
            let read =
                scene_from_signal(lightcraft_raster::Rgb32f { width: 8, height: 8, data: vec![signal; 64] }, LogProfile::CanonLog3, full_range);
            for (a, b) in read.get(3, 3).iter().zip(scene.get(3, 3)) {
                assert!((a - b).abs() < 0.005 * b.abs().max(0.05), "{full_range} {y} {u} {v}: {:?} {:?}", read.get(3, 3), scene.get(3, 3));
            }
        }
    }
}

/// An 8-bit log clip's colour, whose codes are spread far apart when it is read, doesn't show their steps in a flat place; a real edge of colour stays.
#[test]
fn a_log_clips_colour_steps_are_smoothed_and_its_edges_kept() {
    use lightcraft_color::log::LogProfile;
    let color = Color { full_range: true, primaries: 1, transfer: 1, matrix: 1 };
    // (a sky between two codes of Cb, as an encoder's rounding scatters it; then a picture half one colour, half another)
    let scene = |u: &dyn Fn(usize, usize) -> u8| {
        let mut f = frame(64, 64, 150, 128, color);
        f.u = Plane::U8((0..32 * 32).map(|i| u(i % 32, i / 32)).collect());
        to_working(&f, 64, 0, Reading::Scene(LogProfile::CanonLog3)).unwrap()
    };
    let spread = |img: &lightcraft_raster::Rgb32f| {
        let blue: Vec<f32> = (16..48).flat_map(|y| (16..48).map(move |x| (x, y))).map(|(x, y)| img.get(x, y)[2]).collect();
        let mean = blue.iter().sum::<f32>() / blue.len() as f32;
        (blue.iter().map(|b| (b - mean).powi(2)).sum::<f32>() / blue.len() as f32).sqrt() / mean
    };
    let sky = spread(&scene(&|x, y| if (x * 7 + y * 13 + x * y) % 5 < 2 { 129 } else { 128 }));
    let step = {
        let (a, b) = (scene(&|_, _| 128).get(32, 32)[2], scene(&|_, _| 129).get(32, 32)[2]);
        (b - a) / a
    };
    assert!(sky < step * 0.2, "{sky} of a step of {step}");
    let edge = scene(&|x, _| if x < 16 { 110 } else { 146 });
    let (flat, other) = (scene(&|_, _| 110), scene(&|_, _| 146));
    assert_eq!((edge.get(31, 32), edge.get(32, 32)), (flat.get(31, 32), other.get(32, 32)));
}
