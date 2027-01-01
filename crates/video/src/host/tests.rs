//! Clips this crate can't decode, given their pictures by a decoder that stands in for the system's.

use std::path::PathBuf;
use std::sync::Mutex;

use super::*;
use crate::testdata::{H, W, clip, undecodable};
use crate::{Clip, Error};

/// The decoder is the process's: these tests take turns with it.
static TURN: Mutex<()> = Mutex::new(());

fn file(tag: &str, data: &[u8]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("lc-video-host-{tag}-{}.mp4", std::process::id()));
    std::fs::write(&path, data).unwrap();
    path
}

/// The questions a decoder was asked: the time and the long edge.
type Asked = Arc<Mutex<Vec<(f64, usize)>>>;

/// Install `picture(seconds, edge)` as the decoder and give every question it is asked. It answers for `mine` only.
fn install(mine: &Path, picture: impl Fn(f64, usize) -> Result<Rgb32f, String> + Send + Sync + 'static) -> Asked {
    let asked: Asked = Arc::default();
    let (seen, mine) = (asked.clone(), mine.to_path_buf());
    set_host_decoder(Some(Arc::new(move |ask: &HostAsk<'_>| {
        if ask.path != mine {
            return Err("not this test's".to_string());
        }
        seen.lock().unwrap().push((ask.seconds, ask.edge));
        // (a log clip is asked for as its signal: this stand-in's is the C-Log3 grey card in a video-range clip's terms)
        if ask.signal { flat((351.0 - 64.0) / 876.0) } else { picture(ask.seconds, ask.edge) }
    })));
    asked
}

fn flat(v: f32) -> Result<Rgb32f, String> {
    Ok(Rgb32f { width: 4, height: 3, data: vec![[v; 3]; 12] })
}

fn near(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

#[test]
fn a_clip_this_build_cannot_decode_gets_its_pictures_from_the_frontend() {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    // 20 pictures, 10 a second, key frames at 0 s and 1 s
    let path = file("pictures", &undecodable(clip(20, 10, 0)));
    let c = Clip::open_path(&path).unwrap();
    let why = Error::Unsupported("10-bit 4:2:2 H.264 video is not supported yet".into());
    assert_eq!((c.info().codec, c.info().format.as_str(), c.info().unsupported.is_some()), ("h264", "10-bit 4:2:2 H.264", true));
    assert_eq!(c.poster(64).unwrap_err(), why, "no decoder: the reason names the format");

    // black before half a second: the poster is the next key frame
    let asked = install(&path, |t, _| flat(if t < 0.5 { 0.0 } else { t as f32 / 4.0 }));
    let (poster, at) = c.poster_timed(64).unwrap();
    assert!(near(at, 1.0) && (poster.data[0][0] - 0.25).abs() < 0.01, "{at} {:?}", poster.data[0]);
    // the picture shown at 0.57 s is the one that appears at 0.5 s, asked for just after it does and never above the clip's size
    asked.lock().unwrap().clear();
    c.frame_at(0.57, 4096).unwrap();
    let (t, edge) = asked.lock().unwrap()[0];
    assert!(t > 0.5 && t < 0.51 && edge == W.max(H), "{t} {edge}");
    // a log clip's is its signal, read with the profile
    let log = Clip::open_path(&path).unwrap().with_log(Some(lightcraft_color::log::LogProfile::CanonLog3));
    let card = log.frame_at(0.57, 64).unwrap().data[0];
    assert!(card.iter().all(|c| (c - 0.18).abs() < 0.002), "{card:?}");
    // a stretch: each picture once, in order, at its own time
    let mut times = Vec::new();
    c.for_each_frame(0.3, 0.7, 64, |t, _| {
        times.push(t);
        Ok(true)
    })
    .unwrap();
    assert!(times.len() == 4 && times.iter().zip([0.3, 0.4, 0.5, 0.6]).all(|(a, b)| near(*a, b)), "{times:?}");
    // the caller's own error is the caller's, not a reason to start over
    let mut calls = 0;
    let stopped = c.for_each_frame(0.0, 2.0, 64, |_, _| {
        calls += 1;
        Err(Error::Io("disk full".into()))
    });
    assert_eq!((stopped, calls), (Err(Error::Io("disk full".into())), 1));

    // a decoder that can't either, or whose picture isn't one, leaves this crate's reason
    install(&path, |_, _| Err("no".into()));
    assert_eq!((c.poster(64).unwrap_err(), c.frame_at(0.0, 64).unwrap_err()), (why.clone(), why.clone()));
    install(&path, |_, _| Ok(Rgb32f { width: 9, height: 9, data: vec![[0.5; 3]; 12] }));
    assert_eq!(c.frame_at(0.0, 64).unwrap_err(), why);
    install(&path, |_, _| flat(f32::NAN));
    assert_eq!(c.frame_at(0.0, 64).unwrap_err(), why);
    set_host_decoder(None);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_frontend_is_asked_only_when_this_crates_decoders_fail() {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let good = clip(20, 10, 2);
    let path = file("own", &good);
    let asked = install(&path, |_, _| flat(0.5));
    let c = Clip::open_path(&path).unwrap();
    c.poster(64).unwrap();
    c.frame_at(1.2, 64).unwrap();
    c.for_each_frame(0.0, 0.5, 64, |_, _| Ok(true)).unwrap();
    assert!(asked.lock().unwrap().is_empty(), "this crate decodes it");

    // a clip whose header says nothing is wrong and whose pictures these decoders fail on (as an interlaced one's)
    let mut damaged = good;
    let mp4 = filmcraft_isobmff::open(&damaged).unwrap();
    let samples: Vec<(usize, usize)> = mp4.tracks.iter().flat_map(|t| &t.samples).map(|s| (s.offset as usize, s.size as usize)).collect();
    for (at, len) in samples {
        damaged[at..at + len].fill(0xFF);
    }
    std::fs::write(&path, &damaged).unwrap();
    let c = Clip::open_path(&path).unwrap();
    assert_eq!(c.info().unsupported, None);
    assert_eq!(c.poster(64).unwrap().data[0], [0.5; 3]);
    assert_eq!(c.frame_at(1.2, 64).unwrap().data[0], [0.5; 3]);
    let mut pictures = 0;
    c.for_each_frame(0.0, 0.5, 64, |_, _| {
        pictures += 1;
        Ok(true)
    })
    .unwrap();
    assert_eq!(pictures, 5);
    set_host_decoder(None);
    let _ = std::fs::remove_file(&path);
}
