//! Synthetic clips for tests (feature `testdata`): H.264 from FilmCraft's own encoder (and one HEVC stream kept as it is,
//! [`clip_422`]), muxed as MP4 by its muxer.

use std::io::Cursor;

use filmcraft_h264enc::{Encoder, EncoderConfig, PacketFormat, Profile, RateControl, YuvFrame};
use filmcraft_isobmff::{AvcConfig, Brand, HevcConfig, Mp4Writer, SampleEntry, TrackConfig, WriteSample, WriterOptions};

pub const W: usize = 128;
pub const H: usize = 96;
/// Media ticks per picture (the track timescale is ten times as many: 10 pictures a second).
pub const STEP: i64 = 1000;

/// Luma of picture `i` of [`clip`]: a flat grey that brightens by 6 code values each picture.
pub fn grey(i: usize) -> u8 {
    40 + 6 * i as u8
}

/// A `frames`-picture H.264 clip, 128 × 96, 10 pictures a second, every picture a flat grey (see [`grey`]), a key
/// frame every `keyint` pictures, `bframes` B pictures between references. Muxed as MP4.
pub fn clip(frames: usize, keyint: u32, bframes: u8) -> Vec<u8> {
    clip_with(frames, keyint, bframes, grey)
}

/// [`clip`] with picture `i` a flat grey of luma `luma(i)`.
pub fn clip_with(frames: usize, keyint: u32, bframes: u8, luma: impl Fn(usize) -> u8) -> Vec<u8> {
    build(frames, keyint, bframes, flat(luma), false)
}

/// [`clip`] with pictures that have something in them: a diagonal luma ramp that moves, and chroma that changes across and
/// down the picture (a flat grey cannot tell a wrong chroma sample, a mirrored or a turned picture from a right one).
pub fn clip_textured(frames: usize, keyint: u32, bframes: u8) -> Vec<u8> {
    let picture = |i: usize| {
        let y = (0..W * H).map(|p| 40 + ((p % W) * 2 + (p / W) * 3 + i * 5) as u8 % 160).collect();
        let u = (0..W * H / 4).map(|p| 80 + ((p % (W / 2)) * 3) as u8 % 90).collect();
        let v = (0..W * H / 4).map(|p| 70 + ((p / (W / 2)) * 4) as u8 % 100).collect();
        (y, u, v)
    };
    build(frames, keyint, bframes, picture, false)
}

/// A clip of `frames` pictures that looks like log footage: a grey ramp from a tenth of the range to two thirds of it, no black, no white, no colour.
pub fn clip_flat(frames: usize) -> Vec<u8> {
    let picture = |_: usize| ((0..W * H).map(|p| 50 + (p % W) as u8).collect(), vec![128u8; W * H / 4], vec![128u8; W * H / 4]);
    build(frames, 5, 0, picture, false)
}

/// Every picture a flat grey of luma `luma(i)`.
fn flat(luma: impl Fn(usize) -> u8) -> impl Fn(usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    move |i| (vec![luma(i); W * H], vec![128u8; W * H / 4], vec![128u8; W * H / 4])
}

/// [`clip`] with a sound track beside it: 48 kHz AAC "samples" of 1024 frames that are not sound (they are copied, never
/// decoded), one byte each, `n` where `n` counts from 0.
pub fn clip_with_sound(frames: usize, keyint: u32, bframes: u8) -> Vec<u8> {
    build(frames, keyint, bframes, flat(grey), true)
}

/// `data` (one of these clips) with its H.264 marked as the High 4:2:2 profile, which this crate's decoder doesn't take: a stand-in
/// for the clips only a frontend's decoder reads (its pictures are what they were).
pub fn undecodable(mut data: Vec<u8>) -> Vec<u8> {
    // (`avcC`: a version byte, then the profile)
    if let Some(profile) = data.windows(4).position(|w| w == b"avcC").and_then(|at| data.get_mut(at + 5)) {
        *profile = 122;
    }
    data
}

/// The size of [`clip_422`]'s pictures.
pub const W_422: usize = 64;
pub const H_422: usize = 48;

/// What a mirrorless camera's log and HDR modes write: a 4:2:2 10-bit HEVC clip (Main 4:2:2 10), 64 × 48, four pictures, 10 a
/// second, only the first a key frame. The top half is red and the bottom half blue, from 0.4 to 0.85 of full signal (BT.709,
/// limited range), so a picture given the wrong rows of chroma is told from a right one. The stream is libx265's of a pattern
/// made for this test, in hex: the encoders this workspace has write 4:2:0 only.
pub fn clip_422() -> Vec<u8> {
    const HVCC: &str = "0104080000009d08000000001ef000fcfefafa00000f03a00001001740010c01ffff0408000003009d0800000300001e928090a1000100294201010408000003009d0800000300001eb02083136592aaf2b9a80808082000000300200000030141a2000100064401c171a312";
    const SAMPLES: [&str; 4] = [
        "000000392801af0476595a661662ff93fdfffbc7f65e3c4b1541ca4429d0321ee4c0ea018d81823c143ff9db44692e3aeb1b81b3a05aeb0dfbc2e3cb70",
        "000000360201d0097e10c61db2c6702146c3fffe25c6ffd90f61e259017cb34e20f6dbe609f415d0bf9bf2eb0bf5f51a5f895b2410f046d7c7d3",
        "0000003b0201d011ffd443061d32d270090fef69ac87ff8cafe6ace9d5cfe96988cf5aea28f81684def4158c66d7996660a49a8bf58114cf08f132876e282f",
        "0000003e0201d0189ffdc4301874cb1a402146c3fffdb00fffa7b161edf0c05f2cd388f6dbe609f415d0bf97f2ea3bf5f51a602ef1db3880f1f1e3824dd49c927c64",
    ];
    let bytes = |hex: &str| -> Vec<u8> {
        (0..hex.len()).step_by(2).filter_map(|i| hex.get(i..i + 2)).filter_map(|h| u8::from_str_radix(h, 16).ok()).collect()
    };
    let Ok(hvcc) = HevcConfig::parse(&bytes(HVCC)) else { return Vec::new() };
    let Ok(mut w) = Mp4Writer::new(Cursor::new(Vec::new()), WriterOptions::new(Brand::Mp4)) else { return Vec::new() };
    let Ok(t) = w.add_track(TrackConfig::new(SampleEntry::hevc(hvcc, W_422 as u16, H_422 as u16), 10 * STEP as u32)) else { return Vec::new() };
    for (i, s) in SAMPLES.iter().enumerate() {
        if w.write_sample(t, WriteSample { data: &bytes(s), duration: STEP as u32, composition_offset: 0, is_sync: i == 0 }).is_err() {
            return Vec::new();
        }
    }
    w.finish().map(Cursor::into_inner).unwrap_or_default()
}

fn build(frames: usize, keyint: u32, bframes: u8, picture: impl Fn(usize) -> (Vec<u8>, Vec<u8>, Vec<u8>), sound: bool) -> Vec<u8> {
    let mut cfg = EncoderConfig::new(W as u32, H as u32, 10, 1);
    cfg.profile = if bframes > 0 { Profile::High } else { Profile::Baseline };
    cfg.rate = RateControl::Qp(18);
    cfg.keyint = keyint;
    cfg.bframes = bframes;
    cfg.scenecut = false;
    cfg.threads = 1;
    cfg.format = PacketFormat::LengthPrefixed;
    let Ok(mut enc) = Encoder::new(cfg) else { return Vec::new() };
    let Ok(avcc) = AvcConfig::parse(&enc.avcc()) else { return Vec::new() };
    let mut packets = Vec::new();
    for i in 0..frames {
        let (y, u, v) = picture(i);
        let f = YuvFrame { y: &y, u: &u, v: &v, y_stride: W, uv_stride: W / 2 };
        if let Ok(p) = enc.encode(&f, i as i64 * STEP) {
            packets.extend(p);
        }
    }
    packets.extend(enc.flush());
    let first_pts = packets.iter().map(|p| p.pts).min().unwrap_or(0);
    let first_dts = packets.first().map_or(0, |p| p.dts);
    let Ok(mut w) = Mp4Writer::new(Cursor::new(Vec::new()), WriterOptions::new(Brand::Mp4)) else { return Vec::new() };
    let mut track = TrackConfig::new(SampleEntry::avc(avcc, W as u16, H as u16), 10 * STEP as u32);
    track.media_start = Some(first_pts - first_dts);
    let Ok(t) = w.add_track(track) else { return Vec::new() };
    let a = if sound { w.add_track(TrackConfig::new(SampleEntry::aac(vec![0x11, 0x90], 2, 48_000), 48_000)).ok() } else { None };
    for p in &packets {
        if w.write_sample(t, WriteSample { data: &p.data, duration: STEP as u32, composition_offset: (p.pts - p.dts) as i32, is_sync: p.keyframe })
            .is_err()
        {
            return Vec::new();
        }
    }
    if let Some(a) = a {
        // as long as the pictures: frames / 10 seconds
        for n in 0..(frames * 48_000 / 10 / 1024 + 1) {
            if w.write_sample(a, WriteSample { data: &[n as u8], duration: 1024, composition_offset: 0, is_sync: true }).is_err() {
                return Vec::new();
            }
        }
    }
    w.finish().map(Cursor::into_inner).unwrap_or_default()
}
