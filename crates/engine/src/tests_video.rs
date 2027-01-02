//! Video clips in the library: import, the Videos filter, and the poster frame that stands for a clip.

use std::path::PathBuf;

use lightcraft_catalog::{MediaKind, PhotoId};
use serde_json::json;

use crate::Session;

fn folder(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-video-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn a_clip_imports_as_a_video_with_its_length_and_a_poster() {
    let dir = folder("import");
    let bytes = lightcraft_video::testdata::clip(20, 10, 2);
    assert!(!bytes.is_empty());
    std::fs::write(dir.join("IMG_0001.MP4"), &bytes).unwrap();
    // (a stray non-media file is left alone)
    std::fs::write(dir.join("notes.txt"), b"hello").unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [dir.to_string_lossy()]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(1), "{r}");
    let id = PhotoId(r["imported"][0].as_u64().unwrap());
    let p = s.catalog.photo(id).unwrap().clone();
    assert_eq!(p.kind, MediaKind::Video);
    assert_eq!((p.width, p.height), (128, 96));
    assert_eq!(p.format, "MP4");
    assert_eq!(p.file_size, bytes.len() as u64);
    assert!(p.duration.is_some_and(|d| (d - 2.0).abs() < 0.01), "{:?}", p.duration);
    // the hash is that of the whole file, however it was read (the copy check and sync dedupe rely on it): the new one
    assert_eq!(p.content_hash.as_deref(), Some(lightcraft_preview::content_hash(&bytes).to_string().as_str()));
    // it is in the Videos filter and not in Photos
    s.execute("library.filter", &json!({"kind": "video"})).unwrap();
    assert_eq!(s.visible(), &[id]);
    s.execute("library.filter", &json!({"kind": "image"})).unwrap();
    assert!(s.visible().is_empty());
    s.execute("library.filter", &json!({})).unwrap();
    // its poster renders like any picture
    assert!(s.render_job(id, 64, 64, false, true).unwrap().run().rendered.is_ok());
}

#[test]
fn a_clip_probed_from_its_bytes_matches_the_one_probed_from_its_file() {
    let dir = folder("probe");
    let bytes = lightcraft_video::testdata::clip(10, 5, 0);
    let path = dir.join("a.mov");
    std::fs::write(&path, &bytes).unwrap();
    let from_bytes = crate::files::probe_bytes("a.mov", &bytes).unwrap();
    let (_, probe) = crate::files::fs_hooks();
    let from_file = probe(&path.to_string_lossy(), &Default::default()).unwrap();
    assert_eq!((from_bytes.kind, from_file.kind), (MediaKind::Video, MediaKind::Video));
    assert_eq!((from_bytes.width, from_bytes.height, from_bytes.duration), (from_file.width, from_file.height, from_file.duration));
    assert_eq!((from_bytes.content_hash, from_bytes.file_size), (from_file.content_hash, from_file.file_size));
    assert_eq!(from_file.format, "MOV");
}

#[test]
fn a_damaged_clip_fails_the_import_with_a_reason_and_the_rest_goes_through() {
    let dir = folder("damaged");
    let good = lightcraft_video::testdata::clip(10, 5, 0);
    std::fs::write(dir.join("good.mp4"), &good).unwrap();
    std::fs::write(dir.join("cut.mp4"), &good[..good.len() / 3]).unwrap();
    std::fs::write(dir.join("junk.mov"), vec![0xA5u8; 4096]).unwrap();
    std::fs::write(dir.join("empty.mp4"), b"").unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [dir.to_string_lossy()]})).unwrap();
    assert_eq!(r["imported"].as_array().map(Vec::len), Some(1), "{r}");
    assert!(r["failed"].as_array().is_some_and(|f| f.len() == 3), "{r}");
    assert_eq!(s.catalog.len(), 1);
}

/// A session holding the clip `IMG_1.MP4` (grey that brightens picture by picture) and a picture `still.png`.
fn with_clip(tag: &str) -> (Session, PhotoId, PhotoId, PathBuf) {
    let dir = folder(tag);
    std::fs::write(dir.join("IMG_1.MP4"), lightcraft_video::testdata::clip(20, 10, 2)).unwrap();
    let img = lightcraft_raster::Rgba8::from_fn(16, 12, |x, y| [(x * 9) as u8, (y * 11) as u8, 7, 255]);
    let png =
        crate::export::encode_image(&img, &crate::export::ExportOptions { format: crate::export::ExportFormat::Png, ..Default::default() }).unwrap();
    std::fs::write(dir.join("still.png"), png).unwrap();
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [dir.to_string_lossy()]})).unwrap();
    let find = |s: &Session, kind| s.catalog.photos().find(|p| p.kind == kind).map(|p| p.id).unwrap();
    let (clip, still) = (find(&s, MediaKind::Video), find(&s, MediaKind::Image));
    (s, clip, still, dir)
}

#[test]
fn video_info_reports_the_clip_and_refuses_a_picture() {
    let (mut s, clip, still, _) = with_clip("info");
    let i = s.execute("video.info", &json!({"id": clip.0})).unwrap();
    assert_eq!((i["width"].as_u64(), i["height"].as_u64(), i["codec"].as_str()), (Some(128), Some(96), Some("h264")), "{i}");
    assert!(i["duration"].as_f64().is_some_and(|d| (d - 2.0).abs() < 0.01), "{i}");
    assert_eq!((i["hasAudio"].as_bool(), i["hdr"].as_bool(), i["unsupported"].is_null()), (Some(false), Some(false), true), "{i}");
    let e = s.execute("video.info", &json!({"id": still.0})).unwrap_err().to_string();
    assert!(e.contains("not a video"), "{e}");
    assert!(s.execute("video.info", &json!({"id": 9999})).is_err());
    // with no `id`, the active photo
    s.selection.ids = vec![clip];
    s.selection.active = Some(clip);
    assert_eq!(s.execute("video.info", &json!({})).unwrap()["photo"], json!(clip.0));
}

#[test]
fn video_frame_returns_the_picture_at_a_time_or_writes_it() {
    use base64::Engine as _;
    let (mut s, clip, _, dir) = with_clip("frame");
    let decode = |r: &serde_json::Value| {
        let bytes = base64::engine::general_purpose::STANDARD.decode(r["png"].as_str().unwrap()).unwrap();
        lightcraft_codecs::decode(&bytes, Default::default()).unwrap().to_srgb8()
    };
    let early = s.execute("video.frame", &json!({"id": clip.0, "time": 0.0})).unwrap();
    let late = s.execute("video.frame", &json!({"id": clip.0, "time": 1.9})).unwrap();
    let (a, b) = (decode(&early), decode(&late));
    assert_eq!((a.width, a.height), (128, 96));
    assert!(b.data[0][0] > a.data[0][0] + 40, "{:?} {:?}", a.data[0], b.data[0]);
    // the poster when no time is given; written to a file when asked
    let path = dir.join("poster.jpg");
    let r = s.execute("video.frame", &json!({"id": clip.0, "maxEdge": 64, "path": path.to_string_lossy()})).unwrap();
    assert_eq!(r["path"], json!(path.to_string_lossy()), "{r}");
    // (and says where in the clip it is, so a frontend drawing the clip paused shows the same picture)
    let at = r["time"].as_f64().unwrap();
    assert!((0.0..2.0).contains(&at), "{r}");
    assert_eq!(early["time"], json!(0.0));
    let jpg = lightcraft_codecs::decode(&std::fs::read(&path).unwrap(), Default::default()).unwrap();
    assert!(jpg.width <= 128 && jpg.width >= 64, "{}", jpg.width);
    // bad parameters are errors
    for bad in [json!({"id": clip.0, "maxEdge": 8}), json!({"id": clip.0, "maxEdge": 99999}), json!({"id": clip.0, "time": "soon"})] {
        assert!(s.execute("video.frame", &bad).is_err(), "{bad}");
    }
}

#[test]
fn a_clips_length_is_in_its_summary_and_its_source_is_its_file() {
    let (mut s, clip, still, dir) = with_clip("source");
    let q = s.execute("catalog.query", &json!({"filter": {}})).unwrap();
    let of = |id: PhotoId| q["photos"].as_array().unwrap().iter().find(|p| p["id"] == json!(id.0)).unwrap().clone();
    assert!(of(clip)["duration"].as_f64().is_some_and(|d| (d - 2.0).abs() < 0.01), "{q}");
    assert!(of(still)["duration"].is_null());
    let r = s.execute("video.source", &json!({"id": clip.0})).unwrap();
    assert_eq!((r["available"].as_bool(), r["remote"].as_bool()), (Some(true), Some(false)), "{r}");
    assert!(r["trimStart"].is_null() && r["trimEnd"].is_null() && r["cover"].is_null(), "{r}");
    s.execute("video.setTrim", &json!({"id": clip.0, "start": 0.5})).unwrap();
    s.execute("video.setCover", &json!({"id": clip.0, "time": 1.0})).unwrap();
    let t = s.execute("video.source", &json!({"id": clip.0})).unwrap();
    assert_eq!((t["trimStart"].as_f64(), t["trimEnd"].is_null(), t["cover"].as_f64()), (Some(0.5), true, Some(1.0)), "{t}");
    s.execute("edit.undo", &json!({})).unwrap();
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(r["path"], json!(dir.join("IMG_1.MP4").to_string_lossy()), "{r}");
    assert!(s.execute("video.source", &json!({"id": still.0})).is_err());
    // the file gone: nothing to play
    std::fs::remove_file(dir.join("IMG_1.MP4")).unwrap();
    let r = s.execute("video.source", &json!({"id": clip.0})).unwrap();
    assert_eq!((r["available"].as_bool(), r["path"].is_null()), (Some(false), true), "{r}");
}

fn mean(img: &lightcraft_raster::Rgba8) -> f64 {
    img.data.iter().map(|p| f64::from(p[0])).sum::<f64>() / img.data.len() as f64
}

#[test]
fn a_clip_is_trimmed_in_one_undo_step() {
    let (mut s, clip, still, _) = with_clip("trim");
    let r = s.execute("video.setTrim", &json!({"id": clip.0, "start": 0.5, "end": 1.5})).unwrap();
    assert_eq!((r["start"].as_f64(), r["end"].as_f64()), (Some(0.5), Some(1.5)), "{r}");
    assert!(r["length"].as_f64().is_some_and(|l| (l - 1.0).abs() < 1e-9), "{r}");
    let i = s.execute("video.info", &json!({"id": clip.0})).unwrap();
    assert_eq!((i["trimStart"].as_f64(), i["trimEnd"].as_f64(), i["cover"].is_null()), (Some(0.5), Some(1.5), true), "{i}");
    assert!(s.catalog.photo(clip).unwrap().is_edited());
    assert_eq!(s.catalog.photo(clip).unwrap().history.last().map(|h| h.label.as_str()), Some("Trim Video"));
    // one end at a time: a key left out stays, null puts that end back
    s.execute("video.setTrim", &json!({"id": clip.0, "end": null})).unwrap();
    let i = s.execute("video.info", &json!({"id": clip.0})).unwrap();
    assert_eq!((i["trimStart"].as_f64(), i["trimEnd"].is_null()), (Some(0.5), true), "{i}");
    s.execute("video.setTrim", &json!({"id": clip.0, "start": 0.7, "end": 1.2})).unwrap();
    let trimmed = |s: &Session| s.develop_of(clip).unwrap().video.map(|v| (v.trim_start, v.trim_end));
    assert_eq!(trimmed(&s), Some((Some(0.7), Some(1.2))));
    // trims in a row are one undo step (a trim bar sends one per drag): one undo takes them all back, redo brings
    // the last one
    let steps = s.undo.len();
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!((trimmed(&s), s.undo.len()), (None, steps - 1));
    assert!(!s.catalog.photo(clip).unwrap().is_edited());
    s.execute("edit.redo", &json!({})).unwrap();
    assert_eq!(trimmed(&s), Some((Some(0.7), Some(1.2))));
    // a trim after the redone one joins it too
    s.execute("video.setTrim", &json!({"id": clip.0, "start": null})).unwrap();
    assert_eq!(s.undo.len(), steps);
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(trimmed(&s), None);
    // anything between (another edit, an undo) starts a new step
    s.execute("video.setTrim", &json!({"id": clip.0, "start": 0.5})).unwrap();
    s.execute("video.setCover", &json!({"id": clip.0, "time": 1.0})).unwrap();
    s.execute("video.setTrim", &json!({"id": clip.0, "end": 1.5})).unwrap();
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(trimmed(&s), Some((Some(0.5), None)));
    s.execute("edit.undo", &json!({})).unwrap();
    s.execute("video.setTrim", &json!({"id": clip.0, "end": 1.6})).unwrap();
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(trimmed(&s), Some((Some(0.5), None)), "the trim before the undo is a step of its own");
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(trimmed(&s), None);
    // refused
    for bad in [
        json!({"id": clip.0}),
        json!({"id": clip.0, "start": -1.0}),
        json!({"id": clip.0, "end": 5.0}),
        json!({"id": clip.0, "start": 1.0, "end": 1.0}),
        json!({"id": clip.0, "start": 1.95}),
        json!({"id": clip.0, "start": "soon"}),
        json!({"id": still.0, "start": 0.5}),
    ] {
        assert!(s.execute("video.setTrim", &bad).is_err(), "{bad}");
    }
    assert!(s.develop_of(clip).unwrap().video.is_none());
}

#[test]
fn a_poster_frame_chosen_replaces_the_librarys_pick_everywhere() {
    let (mut s, clip, still, _) = with_clip("cover");
    let before = mean(&s.render_job(clip, 64, 64, false, true).unwrap().run().rendered.unwrap().image);
    let key_before = crate::media::content_key(s.catalog.photo(clip).unwrap());
    let r = s.execute("video.setCover", &json!({"id": clip.0, "time": 1.9})).unwrap();
    assert_eq!(r["cover"].as_f64(), Some(1.9), "{r}");
    // the clip brightens, so a later frame is a brighter picture; the cache key moved with it
    let after = mean(&s.render_job(clip, 64, 64, false, true).unwrap().run().rendered.unwrap().image);
    assert!(after > before + 30.0, "{before} -> {after}");
    assert_ne!(crate::media::content_key(s.catalog.photo(clip).unwrap()), key_before);
    assert_eq!(s.catalog.photo(clip).unwrap().history.last().map(|h| h.label.as_str()), Some("Set Poster Frame"));
    // it is the clip's own: Copy Settings leaves it behind
    let d = s.develop_of(clip).unwrap();
    assert!(lightcraft_develop::extract_groups(&d, &lightcraft_develop::SettingsGroup::ALL).get("video").is_none());
    // undone, the library's pick is back
    s.execute("edit.undo", &json!({})).unwrap();
    let back = mean(&s.render_job(clip, 64, 64, false, true).unwrap().run().rendered.unwrap().image);
    assert!((back - before).abs() < 1.0, "{before} -> {back}");
    // refused
    for bad in [json!({"id": clip.0}), json!({"id": clip.0, "time": 9.0}), json!({"id": clip.0, "time": -0.1}), json!({"id": still.0, "time": 0.5})] {
        assert!(s.execute("video.setCover", &bad).is_err(), "{bad}");
    }
    s.execute("video.setCover", &json!({"id": clip.0, "time": null})).unwrap();
    assert!(s.develop_of(clip).unwrap().video.is_none());
}

#[test]
fn a_trim_and_a_poster_frame_survive_a_reopen_and_a_peers_older_data() {
    let mut d = lightcraft_develop::DevelopSettings::default();
    // settings without a clip's edits write nothing for them (so every older settings hash stays)
    assert!(!serde_json::to_string(&d).unwrap().contains("video"));
    d.video = Some(lightcraft_develop::VideoEdit { trim_start: Some(1.0), trim_end: None, cover: Some(2.5), ..Default::default() });
    let json = serde_json::to_string(&d).unwrap();
    assert!(json.contains(r#""video":{"trim_start":1.0,"cover":2.5}"#), "{json}");
    assert_eq!(serde_json::from_str::<lightcraft_develop::DevelopSettings>(&json).unwrap(), d);
    // a muted clip says so; an unmuted one writes nothing for it
    d.video = Some(lightcraft_develop::VideoEdit { muted: true, ..Default::default() });
    let json = serde_json::to_string(&d).unwrap();
    assert!(json.contains(r#""video":{"muted":true}"#), "{json}");
    assert_eq!(serde_json::from_str::<lightcraft_develop::DevelopSettings>(&json).unwrap(), d);
    // older data has no such field
    let older = serde_json::to_string(&lightcraft_develop::DevelopSettings::default()).unwrap();
    assert_eq!(serde_json::from_str::<lightcraft_develop::DevelopSettings>(&older).unwrap().video, None);
}

fn clip_mean_red(path: &std::path::Path, t: f64) -> f32 {
    let c = lightcraft_video::Clip::open_path(path).unwrap();
    let img = c.frame_at(t, 64).unwrap();
    img.data.iter().map(|p| p[0]).sum::<f32>() / img.data.len() as f32
}

#[test]
fn a_clip_is_muted_in_one_undo_step_and_exported_without_sound() {
    let (mut s, clip, still, dir) = with_clip("mute");
    let muted = |s: &mut Session| s.execute("video.source", &json!({"id": clip.0})).unwrap()["muted"].as_bool();
    assert_eq!(muted(&mut s), Some(false));
    let r = s.execute("video.setMuted", &json!({"id": clip.0, "muted": true})).unwrap();
    assert_eq!((r["muted"].as_bool(), r["changed"].as_bool()), (Some(true), Some(true)), "{r}");
    assert_eq!(muted(&mut s), Some(true));
    assert_eq!(s.execute("video.info", &json!({"id": clip.0})).unwrap()["muted"].as_bool(), Some(true));
    assert!(s.catalog.photo(clip).unwrap().is_edited());
    assert_eq!(s.catalog.photo(clip).unwrap().history.last().map(|h| h.label.as_str()), Some("Mute Video"));
    // the same again changes nothing and adds no step
    let steps = s.undo.len();
    let r = s.execute("video.setMuted", &json!({"id": clip.0, "muted": true})).unwrap();
    assert_eq!((r["changed"].as_bool(), s.undo.len()), (Some(false), steps), "{r}");
    // muted with a trim: both stay, and the export writes no sound
    s.execute("video.setTrim", &json!({"id": clip.0, "start": 0.5})).unwrap();
    let out = dir.join("muted.mp4");
    let r = s.execute("video.export", &json!({"id": clip.0, "path": out.to_string_lossy(), "wait": true})).unwrap();
    assert_eq!(r["audio"].as_bool(), Some(false), "{r}");
    // undone, then unmuted: nothing of it is left, so the clip is not edited
    s.execute("edit.undo", &json!({})).unwrap();
    s.execute("video.setMuted", &json!({"id": clip.0, "muted": false})).unwrap();
    assert_eq!(muted(&mut s), Some(false));
    assert!(s.develop_of(clip).unwrap().video.is_none());
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(muted(&mut s), Some(true));
    // refused: no value, not a clip
    for bad in [json!({"id": clip.0}), json!({"id": clip.0, "muted": "yes"}), json!({"id": still.0, "muted": true})] {
        assert!(s.execute("video.setMuted", &bad).is_err(), "{bad}");
    }
}

#[test]
fn speed_volume_and_frame_rate_are_undoable_edits_the_export_honours() {
    let dir = folder("timing");
    std::fs::write(dir.join("IMG_1.MP4"), lightcraft_video::testdata::clip_with_sound(20, 10, 2)).unwrap();
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [dir.to_string_lossy()]})).unwrap();
    let clip = s.catalog.photos().find(|p| p.kind == MediaKind::Video).map(|p| p.id).unwrap();
    let source = |s: &mut Session| s.execute("video.source", &json!({"id": clip.0})).unwrap();
    let export = |s: &mut Session, name: &str| {
        let out = dir.join(name);
        s.execute("video.export", &json!({"id": clip.0, "path": out.to_string_lossy(), "wait": true})).unwrap()
    };
    let r = source(&mut s);
    assert_eq!(
        (r["speed"].as_f64(), r["volume"].as_f64(), r["fps"].is_null(), r["smooth"].as_bool(), r["motionBlur"].as_bool()),
        (Some(1.0), Some(1.0), true, Some(false), Some(false)),
        "{r}"
    );
    let plain = export(&mut s, "plain.mp4");
    assert_eq!(plain["audio"].as_bool(), Some(true));
    let whole = plain["seconds"].as_f64().unwrap();
    // twice as fast: one undo step; half as long, every other picture on the clip's own grid, no sound (it is copied: it can't be retimed)
    let r = s.execute("video.setSpeed", &json!({"id": clip.0, "speed": 2.0, "smooth": true})).unwrap();
    assert_eq!((r["speed"].as_f64(), r["smooth"].as_bool(), r["changed"].as_bool()), (Some(2.0), Some(true), Some(true)), "{r}");
    assert_eq!(s.catalog.photo(clip).unwrap().history.last().map(|h| h.label.as_str()), Some("Video Speed"));
    let json = serde_json::to_string(&*s.develop_of(clip).unwrap()).unwrap();
    assert!(json.contains(r#""video":{"speed":2.0,"smooth":true}"#), "{json}");
    let r = export(&mut s, "fast.mp4");
    assert_eq!((r["frames"].as_u64(), r["audio"].as_bool()), (Some(10), Some(false)), "{r}");
    assert!(r["seconds"].as_f64().is_some_and(|d| (d - whole / 2.0).abs() < 1e-9), "{r} {plain}");
    let info = lightcraft_video::probe_path(&dir.join("fast.mp4")).unwrap();
    assert!((info.duration - 1.0).abs() < 0.11, "{}", info.duration);
    // undone: as recorded again, nothing of it left
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(source(&mut s)["speed"].as_f64(), Some(1.0));
    assert!(s.develop_of(clip).unwrap().video.is_none());
    // a volume slider's steps are one undo step; the sound is still copied as recorded (this encoder can't level it), and none at 0
    let steps = s.undo.len();
    for v in [0.8, 0.6, 0.5] {
        s.execute("video.setVolume", &json!({"id": clip.0, "volume": v})).unwrap();
    }
    assert_eq!((s.undo.len(), source(&mut s)["volume"].as_f64()), (steps + 1, Some(0.5)));
    assert_eq!(export(&mut s, "half.mp4")["audio"].as_bool(), Some(true));
    s.execute("video.setVolume", &json!({"id": clip.0, "volume": 0})).unwrap();
    assert_eq!(export(&mut s, "silent.mp4")["audio"].as_bool(), Some(false));
    // muted keeps the level it had
    s.execute("video.setVolume", &json!({"id": clip.0, "volume": 0.5})).unwrap();
    s.execute("video.setMuted", &json!({"id": clip.0, "muted": true})).unwrap();
    s.execute("video.setMuted", &json!({"id": clip.0, "muted": false})).unwrap();
    assert_eq!(source(&mut s)["volume"].as_f64(), Some(0.5));
    // a film's cadence: 5 pictures a second from the clip's 10, each held twice as long, the sound as it was
    s.execute("video.setVolume", &json!({"id": clip.0, "volume": null})).unwrap();
    let r = s.execute("video.setFrameRate", &json!({"id": clip.0, "fps": 5, "motionBlur": true})).unwrap();
    assert_eq!((r["fps"].as_f64(), r["motionBlur"].as_bool(), r["changed"].as_bool()), (Some(5.0), Some(true), Some(true)), "{r}");
    let r = export(&mut s, "cadence.mp4");
    assert_eq!((r["frames"].as_u64(), r["fps"].as_f64(), r["audio"].as_bool()), (Some(10), Some(5.0), Some(true)), "{r}");
    let info = lightcraft_video::probe_path(&dir.join("cadence.mp4")).unwrap();
    assert!((info.duration - 2.0).abs() < 0.21, "{}", info.duration);
    // the same again changes nothing; only `motionBlur` leaves the rate as it is
    let steps = s.undo.len();
    assert_eq!(s.execute("video.setFrameRate", &json!({"id": clip.0, "fps": 5})).unwrap()["changed"].as_bool(), Some(false));
    assert_eq!(s.undo.len(), steps);
    s.execute("video.setFrameRate", &json!({"id": clip.0, "motionBlur": false})).unwrap();
    assert_eq!(source(&mut s)["fps"].as_f64(), Some(5.0));
    s.execute("video.setFrameRate", &json!({"id": clip.0, "fps": null})).unwrap();
    assert!(s.develop_of(clip).unwrap().video.is_none());
    // refused: out of range, not a number, nothing asked, no such clip
    let none = PhotoId(u64::MAX);
    for (c, bad) in [
        ("video.setSpeed", json!({"id": clip.0, "speed": 8})),
        ("video.setSpeed", json!({"id": clip.0, "speed": "fast"})),
        ("video.setSpeed", json!({"id": clip.0, "smooth": "yes"})),
        ("video.setSpeed", json!({"id": clip.0})),
        ("video.setVolume", json!({"id": clip.0, "volume": 2})),
        ("video.setVolume", json!({"id": clip.0})),
        ("video.setFrameRate", json!({"id": clip.0, "fps": 0})),
        ("video.setFrameRate", json!({"id": clip.0, "motionBlur": 1})),
        ("video.setFrameRate", json!({"id": clip.0})),
        ("video.setSpeed", json!({"id": none.0, "speed": 2})),
    ] {
        assert!(s.execute(c, &bad).is_err(), "{c} {bad}");
    }
}

#[test]
fn an_export_can_have_a_frame_rate_of_its_own_and_no_sound() {
    let dir = folder("ownrate");
    std::fs::write(dir.join("IMG_1.MP4"), lightcraft_video::testdata::clip_with_sound(20, 10, 2)).unwrap();
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [dir.to_string_lossy()]})).unwrap();
    let clip = s.catalog.photos().find(|p| p.kind == MediaKind::Video).map(|p| p.id).unwrap();
    let export = |s: &mut Session, name: &str, more: serde_json::Value| {
        let mut params = json!({"id": clip.0, "path": dir.join(name).to_string_lossy(), "wait": true});
        for (key, value) in more.as_object().unwrap() {
            params[key] = value.clone();
        }
        s.execute("video.export", &params)
    };
    // half of the clip's pictures, as long as before, its sound with them
    let r = export(&mut s, "five.mp4", json!({"fps": 5})).unwrap();
    assert_eq!((r["frames"].as_u64(), r["fps"].as_f64(), r["audio"].as_bool()), (Some(10), Some(5.0), Some(true)), "{r}");
    assert!((lightcraft_video::probe_path(&dir.join("five.mp4")).unwrap().duration - 2.0).abs() < 0.21);
    // it goes before the rate the clip was given, which stays the clip's
    s.execute("video.setFrameRate", &json!({"id": clip.0, "fps": 2})).unwrap();
    // (one each half second, the fifth for the 5 ms the sound goes on after the last picture)
    assert_eq!(export(&mut s, "two.mp4", json!({})).unwrap()["frames"].as_u64(), Some(5));
    assert_eq!(export(&mut s, "five2.mp4", json!({"fps": 5})).unwrap()["frames"].as_u64(), Some(10));
    assert_eq!(s.execute("video.source", &json!({"id": clip.0})).unwrap()["fps"].as_f64(), Some(2.0));
    s.execute("edit.undo", &json!({})).unwrap();
    // without its sound, though the clip isn't muted
    let r = export(&mut s, "silent.mp4", json!({"sound": false})).unwrap();
    assert_eq!((r["frames"].as_u64(), r["audio"].as_bool()), (Some(20), Some(false)), "{r}");
    assert_eq!(export(&mut s, "sound.mp4", json!({"sound": true, "fps": null})).unwrap()["audio"].as_bool(), Some(true));
    for bad in [json!({"fps": 0}), json!({"fps": 500}), json!({"fps": "fast"}), json!({"sound": "no"})] {
        assert!(export(&mut s, "bad.mp4", bad.clone()).is_err(), "{bad}");
    }
    assert!(!dir.join("bad.mp4").exists());
}

#[test]
fn an_edited_trimmed_clip_is_written_again_with_both() {
    let (mut s, clip, still, dir) = with_clip("export");
    s.execute("video.setTrim", &json!({"id": clip.0, "start": 0.5, "end": 1.5})).unwrap();
    let plain = dir.join("plain.mp4");
    let r = s.execute("video.export", &json!({"id": clip.0, "path": plain.to_string_lossy(), "edits": false, "wait": true})).unwrap();
    assert_eq!(
        (r["frames"].as_u64(), r["width"].as_u64(), r["height"].as_u64(), r["audio"].as_bool()),
        (Some(10), Some(128), Some(96), Some(false)),
        "{r}"
    );
    assert!(r["seconds"].as_f64().is_some_and(|d| (d - 1.0).abs() < 1e-9), "{r}");
    let info = lightcraft_video::probe_path(&plain).unwrap();
    assert_eq!(info.frames, 10, "{info:?}");
    assert!((info.duration - 1.0).abs() < 0.06, "{}", info.duration);
    // the part kept starts at the 5th picture of the original
    let original = lightcraft_video::Clip::open_path(&dir.join("IMG_1.MP4")).unwrap();
    let want = original.frame_at(0.5, 64).unwrap();
    let want = want.data.iter().map(|p| p[0]).sum::<f32>() / want.data.len() as f32;
    let got = clip_mean_red(&plain, 0.0);
    assert!((got - want).abs() < want * 0.2, "{got} vs {want}");
    // no half-written file is left
    assert!(!dir.join("plain.mp4.part").exists());
    // the develop settings are applied to every picture
    s.selection = crate::Selection::single(clip);
    s.execute("develop.set", &json!({"control": "light.exposure", "value": 1.0})).unwrap();
    let bright = dir.join("bright.mp4");
    s.execute("video.export", &json!({"id": clip.0, "path": bright.to_string_lossy(), "wait": true})).unwrap();
    assert!(clip_mean_red(&bright, 0.5) > clip_mean_red(&plain, 0.5) * 1.3, "{} vs {}", clip_mean_red(&bright, 0.5), clip_mean_red(&plain, 0.5));
    // and the whole clip comes out when trim is off, smaller when asked
    let whole = dir.join("whole.mp4");
    let r = s.execute("video.export", &json!({"id": clip.0, "path": whole.to_string_lossy(), "trim": false, "maxEdge": 64, "wait": true})).unwrap();
    assert_eq!((r["frames"].as_u64(), r["width"].as_u64(), r["height"].as_u64()), (Some(20), Some(64), Some(48)), "{r}");
    // the status says how it went
    let st = s.execute("video.exportStatus", &json!({})).unwrap();
    assert_eq!((st["running"].as_bool(), st["result"]["frames"].as_u64()), (Some(false), Some(20)), "{st}");
    // refused: not an mp4, not a clip, a bad size or quality, an original
    for bad in [
        json!({"id": clip.0, "path": dir.join("x.mov").to_string_lossy()}),
        json!({"id": still.0, "path": dir.join("y.mp4").to_string_lossy()}),
        json!({"id": clip.0, "path": dir.join("z.mp4").to_string_lossy(), "maxEdge": 8}),
        json!({"id": clip.0, "path": dir.join("z.mp4").to_string_lossy(), "quality": "tiny"}),
        json!({"id": clip.0}),
        json!({"id": clip.0, "path": dir.join("IMG_1.MP4").to_string_lossy()}),
    ] {
        assert!(s.execute("video.export", &bad).is_err(), "{bad}");
    }
    assert!(dir.join("IMG_1.MP4").metadata().unwrap().len() > 100, "the original is untouched");
}

#[test]
fn a_cancelled_export_leaves_nothing() {
    let (mut s, clip, _, dir) = with_clip("cancel");
    let target = dir.join("never.mp4");
    let prepared = crate::video_export::prepare(&mut s, &json!({"id": clip.0, "path": target.to_string_lossy()})).unwrap();
    let cancel = std::sync::atomic::AtomicBool::new(true);
    let r = prepared.run(&|_, _| {}, &cancel);
    assert!(r.as_ref().is_err_and(|e| e.contains("cancelled")), "{r:?}");
    assert!(!target.exists() && !dir.join("never.mp4.part").exists());
}

#[test]
fn a_frame_can_be_asked_for_with_the_edits() {
    use base64::Engine as _;
    let (mut s, clip, _, _) = with_clip("frame-edits");
    let red = |r: &serde_json::Value| {
        let bytes = base64::engine::general_purpose::STANDARD.decode(r["png"].as_str().unwrap()).unwrap();
        mean(&lightcraft_codecs::decode(&bytes, Default::default()).unwrap().to_srgb8())
    };
    s.selection = crate::Selection::single(clip);
    s.execute("develop.set", &json!({"control": "light.exposure", "value": 1.0})).unwrap();
    let plain = red(&s.execute("video.frame", &json!({"id": clip.0, "time": 1.0})).unwrap());
    let edited = red(&s.execute("video.frame", &json!({"id": clip.0, "time": 1.0, "edits": true})).unwrap());
    assert!(edited > plain * 1.2, "{plain} vs {edited}");
    // with no time, the poster frame the clip was given
    s.execute("video.setCover", &json!({"id": clip.0, "time": 1.9})).unwrap();
    let cover = red(&s.execute("video.frame", &json!({"id": clip.0})).unwrap());
    assert!(cover > red(&s.execute("video.frame", &json!({"id": clip.0, "time": 0.0})).unwrap()) + 20.0);
}

#[test]
fn stabilize_and_denoise_are_clip_edits_of_one_undo_step_per_drag() {
    let (mut s, clip, still, _dir) = with_clip("process");
    let source = |s: &mut Session| s.execute("video.source", &json!({"id": clip.0})).unwrap();
    let r = source(&mut s);
    assert_eq!((r["stabilize"].as_f64(), r["denoise"].as_f64()), (Some(0.0), Some(0.0)), "{r}");
    // a slider's steps are one undo step, kept in the clip's own edits
    let steps = s.undo.len();
    for v in [10, 30, 45] {
        s.execute("video.setStabilize", &json!({"id": clip.0, "strength": v})).unwrap();
    }
    let r = s.execute("video.setDenoise", &json!({"id": clip.0, "strength": 60})).unwrap();
    assert_eq!((r["strength"].as_f64(), r["changed"].as_bool()), (Some(60.0), Some(true)), "{r}");
    assert_eq!(s.undo.len(), steps + 2);
    let r = source(&mut s);
    assert_eq!((r["stabilize"].as_f64(), r["denoise"].as_f64()), (Some(45.0), Some(60.0)), "{r}");
    let json = serde_json::to_string(&*s.develop_of(clip).unwrap()).unwrap();
    assert!(json.contains(r#""video":{"stabilize":45.0,"denoise":60.0}"#), "{json}");
    assert_eq!(s.catalog.photo(clip).unwrap().history.last().map(|h| h.label.as_str()), Some("Video Noise Reduction"));
    // the same again changes nothing; 0 or null takes it out, and with nothing else the clip has no edits of its own
    assert_eq!(s.execute("video.setDenoise", &json!({"id": clip.0, "strength": 60})).unwrap()["changed"].as_bool(), Some(false));
    s.execute("video.setStabilize", &json!({"id": clip.0, "strength": 0})).unwrap();
    s.execute("video.setDenoise", &json!({"id": clip.0, "strength": null})).unwrap();
    assert!(s.develop_of(clip).unwrap().video.is_none());
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(source(&mut s)["denoise"].as_f64(), Some(60.0));
    // refused: out of range, not a number, nothing asked, not a clip
    for (c, bad) in [
        ("video.setStabilize", json!({"id": clip.0, "strength": 101})),
        ("video.setStabilize", json!({"id": clip.0, "strength": -1})),
        ("video.setDenoise", json!({"id": clip.0, "strength": "max"})),
        ("video.setDenoise", json!({"id": clip.0})),
        ("video.setStabilize", json!({"id": still.0, "strength": 50})),
    ] {
        assert!(s.execute(c, &bad).is_err(), "{c} {bad}");
    }
}

// This engine's export can't steady a clip or filter its noise over time (a native frontend's work, which measures the camera's
// motion): `video.info` and the export's answer say which of the clip's edits it leaves out (HB-809)
#[test]
fn the_export_and_video_info_name_the_edits_the_export_leaves_out() {
    let (mut s, clip, _still, dir) = with_clip("not-applied");
    let info = |s: &mut Session| s.execute("video.info", &json!({"id": clip.0})).unwrap()["notApplied"].clone();
    assert_eq!(info(&mut s), json!([]));
    s.execute("video.setStabilize", &json!({"id": clip.0, "strength": 40})).unwrap();
    assert_eq!(info(&mut s), json!(["stabilize"]));
    s.execute("video.setDenoise", &json!({"id": clip.0, "strength": 25})).unwrap();
    assert_eq!(info(&mut s), json!(["stabilize", "denoise"]));
    let out = dir.join("steadied.mp4");
    let r = s.execute("video.export", &json!({"id": clip.0, "path": out.to_string_lossy(), "wait": true})).unwrap();
    assert_eq!(r["notApplied"], json!(["stabilize", "denoise"]), "{r}");
    assert!(out.is_file());
    // written as recorded (no edits asked for): nothing is left out
    let plain = dir.join("plain.mp4");
    let r = s.execute("video.export", &json!({"id": clip.0, "path": plain.to_string_lossy(), "edits": false, "wait": true})).unwrap();
    assert_eq!(r["notApplied"], json!([]), "{r}");
    // in the background, the answer that starts it says so too
    let r = s.execute("video.export", &json!({"id": clip.0, "path": dir.join("later.mp4").to_string_lossy()})).unwrap();
    assert_eq!(r["notApplied"], json!(["stabilize", "denoise"]), "{r}");
    let t0 = std::time::Instant::now();
    while s.execute("video.exportStatus", &json!({})).unwrap()["running"].as_bool() == Some(true) {
        assert!(t0.elapsed() < std::time::Duration::from_secs(60), "the export never ended");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // a frontend's frame interpolation: motion blur, and smooth slow motion only when the clip is slowed
    s.execute("video.setFrameRate", &json!({"id": clip.0, "motionBlur": true})).unwrap();
    s.execute("video.setSpeed", &json!({"id": clip.0, "smooth": true})).unwrap();
    assert_eq!(info(&mut s), json!(["stabilize", "denoise", "motionBlur"]), "at its own speed nothing is smoothed");
    s.execute("video.setSpeed", &json!({"id": clip.0, "speed": 0.5})).unwrap();
    assert_eq!(info(&mut s), json!(["stabilize", "denoise", "motionBlur", "smooth"]));
}

#[test]
fn a_clip_film_preset_gives_a_clip_its_frame_rate_and_a_photo_only_its_film() {
    let (mut s, clip, still, _dir) = with_clip("clip-film-preset");
    s.execute("preset.apply", &json!({"id": "lc.clip-holiday-reel", "ids": [clip.0, still.0]})).unwrap();
    let (c, p) = (s.develop_of(clip).unwrap(), s.develop_of(still).unwrap());
    assert_eq!(c.video.and_then(|v| v.fps), Some(18.0), "Super 8 at 18 pictures a second");
    assert!(p.video.is_none(), "a photo is given no clip edits");
    for d in [&c, &p] {
        assert!(d.film.layers.iter().any(|l| l.kind == lightcraft_develop::FilmKind::Gauge8));
    }
}

#[test]
fn a_clips_own_film_kinds_are_drawn_on_its_pictures_and_go_on_clips_only() {
    use base64::Engine as _;
    let (mut s, clip, still, dir) = with_clip("clip-kinds");
    // a clip's kinds go on a clip, never on a photo (where they would draw nothing)
    s.selection = crate::Selection::single(still);
    let e = s.execute("film.add", &json!({"kind": "letterbox"})).unwrap_err().to_string();
    assert!(e.contains("not a clip"), "{e}");
    s.selection = crate::Selection::single(clip);
    s.execute("film.add", &json!({"kind": "letterbox"})).unwrap();
    // a picture as an export shows it: 2.39:1 bars over the 4:3 clip (its top and bottom 22 % each), at any size it is asked
    let r = s.execute("video.frame", &json!({"id": clip.0, "time": 1.0, "edits": true})).unwrap();
    let bytes = base64::engine::general_purpose::STANDARD.decode(r["png"].as_str().unwrap()).unwrap();
    let img = lightcraft_codecs::decode(&bytes, Default::default()).unwrap().to_srgb8();
    let row = |y: usize| (0..img.width).map(|x| f64::from(img.get(x, y)[1])).sum::<f64>() / img.width as f64;
    let at = |f: usize| img.height * f / 96;
    assert!(row(at(2)) < 2.0 && row(at(93)) < 2.0 && row(at(48)) > 40.0, "{} {} {}", row(at(2)), row(at(93)), row(at(48)));
    // and every picture of the export
    let out = dir.join("boxed.mp4");
    s.execute("video.export", &json!({"id": clip.0, "path": out.to_string_lossy(), "wait": true})).unwrap();
    let c = lightcraft_video::Clip::open_path(&out).unwrap();
    for t in [0.5, 1.4] {
        let f = c.frame_at(t, 128).unwrap();
        let row = |y: usize| (0..f.width).map(|x| f.get(x, y)[1]).sum::<f32>() / f.width as f32;
        assert!(row(3) < 0.003 && row(48) > 0.01, "{t}: {} {}", row(3), row(48));
    }
}

/// A log clip is read with its profile everywhere its pictures are made, as one undo step, and comes back flat without it.
#[test]
fn a_log_profile_reads_the_clip_as_scene_light_everywhere() {
    let dir = folder("log");
    // 18 % grey in C-Log3's 8-bit luma, brightening by three codes a picture
    std::fs::write(dir.join("LOG.MP4"), lightcraft_video::testdata::clip_with(20, 10, 2, |i| 88 + 3 * i as u8)).unwrap();
    std::fs::write(dir.join("TWO.MP4"), lightcraft_video::testdata::clip_with(10, 5, 0, |_| 88)).unwrap();
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [dir.to_string_lossy()]})).unwrap();
    let clips: Vec<PhotoId> = s.catalog.photos().map(|p| p.id).collect();
    let clip = s.catalog.photos().find(|p| p.file_name.starts_with("LOG")).map(|p| p.id).unwrap();
    let list = s.execute("video.logProfiles", &json!({})).unwrap();
    assert!(list["profiles"].as_array().unwrap().iter().any(|p| p["id"] == "canon-log3" && p["maker"] == "Canon"), "{list}");

    let picture = |s: &mut Session| mean(&s.render_job(clip, 64, 64, false, true).unwrap().run().rendered.unwrap().image);
    let flat = picture(&mut s);
    let key = crate::media::content_key(s.catalog.photo(clip).unwrap());
    assert!(!s.source_info(clip).raw);
    let r = s.execute("video.setLog", &json!({"ids": clips.iter().map(|i| i.0).collect::<Vec<_>>(), "log": "canon-log3"})).unwrap();
    assert_eq!(r["changed"].as_array().unwrap().len(), 2, "{r}");
    // the clip is developed as a raw from here on, with its white balance relative to how it was shot
    let info = s.source_info(clip);
    assert!(info.raw && info.relative_wb);
    assert_ne!(crate::media::content_key(s.catalog.photo(clip).unwrap()), key);
    let read = picture(&mut s);
    assert!((read - flat).abs() > 3.0, "{flat} -> {read}");
    assert_eq!(s.execute("video.source", &json!({"id": clip.0})).unwrap()["log"], "canon-log3");
    // `video.frame` with the edits, and with a poster frame of the clip's own, is the same scene; as recorded it is the file's
    let frame = |s: &mut Session, edits: bool| {
        let to = dir.join(format!("{edits}.png"));
        s.execute("video.frame", &json!({"id": clip.0, "time": 1.0, "edits": edits, "path": to.to_string_lossy()})).unwrap();
        mean(&lightcraft_codecs::decode(&std::fs::read(&to).unwrap(), Default::default()).unwrap().to_srgb8())
    };
    let (edited, recorded) = (frame(&mut s, true), frame(&mut s, false));
    assert!((edited - recorded).abs() > 3.0, "{recorded} -> {edited}");
    s.execute("video.setCover", &json!({"id": clip.0, "time": 1.0})).unwrap();
    assert!((picture(&mut s) - edited).abs() < 2.0, "{edited}");
    s.execute("edit.undo", &json!({})).unwrap();
    // an export is the clip as it looks; without the edits, as it was recorded
    for (edits, want) in [(true, edited), (false, recorded)] {
        let out = dir.join(format!("out-{edits}.mp4"));
        s.execute("video.export", &json!({"id": clip.0, "path": out.to_string_lossy(), "edits": edits, "wait": true})).unwrap();
        let red = f64::from(lightcraft_color::transfer::linear_to_srgb(clip_mean_red(&out, 1.0))) * 255.0;
        assert!((red - want).abs() < 6.0, "{edits}: {red} {want}");
    }
    // Reset keeps how the file is read, and the profile is not copied with the settings
    s.execute("develop.merge", &json!({"ids": [clip.0], "settings": {"light": {"exposure": 1.0}}})).unwrap();
    s.execute("develop.reset", &json!({"ids": [clip.0]})).unwrap();
    let d = s.develop_of(clip).unwrap();
    assert_eq!((d.light.exposure, d.video.and_then(|v| v.log)), (0.0, Some(lightcraft_color::log::LogProfile::CanonLog3)));
    assert!(lightcraft_develop::extract_groups(&d, &lightcraft_develop::SettingsGroup::ALL).get("video").is_none());
    // refused: a profile there isn't, none given
    for bad in [json!({"id": clip.0, "log": "x-log9"}), json!({"id": clip.0}), json!({"id": clip.0, "log": 3})] {
        assert!(s.execute("video.setLog", &bad).is_err(), "{bad}");
    }
    s.execute("video.setLog", &json!({"id": clip.0, "log": null})).unwrap();
    assert!(s.develop_of(clip).unwrap().video.is_none());
    assert!((picture(&mut s) - flat).abs() < 1.0);
}

/// A clip whose camera wrote which log profile it used opens with it, unedited.
#[test]
fn a_clip_whose_file_names_its_log_profile_opens_with_it() {
    let dir = folder("log-named");
    let xml = br#"<Item name="CaptureGammaEquation" value="s-log3-cine"/>"#;
    let mut data = lightcraft_video::testdata::clip(10, 5, 0);
    data.extend((xml.len() as u32 + 8).to_be_bytes());
    data.extend(b"meta");
    data.extend(xml);
    std::fs::write(dir.join("SONY.MP4"), data).unwrap();
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [dir.to_string_lossy()]})).unwrap();
    let p = s.catalog.photos().next().cloned().unwrap();
    let want = Some(lightcraft_color::log::LogProfile::SLog3Cine);
    assert_eq!((crate::media::clip_log(&p), p.is_edited()), (want, false));
    let i = s.execute("video.info", &json!({"id": p.id.0})).unwrap();
    assert_eq!((i["log"].as_str(), i["fileLog"].as_str()), (Some("s-log3-cine"), Some("s-log3-cine")), "{i}");
    // taken away by hand, it stays away, and the file still says it
    s.execute("video.setLog", &json!({"id": p.id.0, "log": null})).unwrap();
    assert_eq!(crate::media::clip_log(s.catalog.photo(p.id).unwrap()), None);
    assert_eq!(s.execute("video.info", &json!({"id": p.id.0})).unwrap()["fileLog"].as_str(), Some("s-log3-cine"));
}

/// A photo look goes on a clip as its variant for clips, its tile shows that, the clip stays read as the log it was filmed in, and the list says
/// which presets are a clip's.
#[test]
fn a_photo_look_goes_on_a_clip_as_its_clip_variant() {
    let (mut s, clip, still, _dir) = with_clip("clip-look");
    s.execute("video.setLog", &json!({"id": clip.0, "log": "canon-log3"})).unwrap();
    s.execute("preset.apply", &json!({"id": "lc.fx-slide", "ids": [clip.0, still.0]})).unwrap();
    let (c, p) = (s.develop_of(clip).unwrap(), s.develop_of(still).unwrap());
    assert_eq!((p.grain.amount, p.grain.size, p.film.frame), (12.0, 20.0, lightcraft_develop::FilmFrame::Strip));
    assert_eq!((c.grain.amount, c.grain.size, c.film.frame), (8.4, 28.9, lightcraft_develop::FilmFrame::None));
    assert!(c.film.layers.iter().any(|l| l.kind == lightcraft_develop::FilmKind::Gauge35), "the strip is the clip's own film");
    assert_eq!((c.color.saturation, c.light.contrast), (p.color.saturation, p.light.contrast), "the grade is the same");
    let log = Some(lightcraft_color::log::LogProfile::CanonLog3);
    assert_eq!(c.video.and_then(|v| v.log), log);
    let tile = s.preset_variant(clip, "lc.fx-slide", 1.0).unwrap();
    assert_eq!((tile.grain, tile.film.clone(), tile.video.and_then(|v| v.log)), (c.grain, c.film.clone(), log));
    let list = s.execute("presets.list", &json!({})).unwrap();
    let marked = |id: &str| list.as_array().unwrap().iter().find(|p| p["id"] == id).unwrap()["forClips"].clone();
    assert_eq!((marked("lc.clip-grade-natural"), marked("lc.clip-wide"), marked("lc.fx-slide")), (json!(true), json!(true), json!(null)));
}

/// A clip that looks like log is offered a profile (the one its camera's other clips are read with); one that is read with its profile already, or that
/// looks like an ordinary picture, isn't.
#[test]
fn log_footage_is_offered_the_profile_of_its_cameras_other_clips() {
    let (mut s, ordinary, still, dir) = with_clip("detect-log");
    let more = dir.join("more");
    std::fs::create_dir_all(&more).unwrap();
    for (name, frames) in [("2V2A0001.MP4", 10), ("2V2A0002.MP4", 15)] {
        std::fs::write(more.join(name), lightcraft_video::testdata::clip_flat(frames)).unwrap();
    }
    s.execute("library.import", &json!({"paths": [more.to_string_lossy()]})).unwrap();
    let flat: Vec<u64> = s.catalog.photos().filter(|p| p.is_video() && p.id != ordinary).map(|p| p.id.0).collect();
    assert_eq!(flat.len(), 2);
    let ask = |s: &mut Session, id: u64| s.execute("video.detectLog", &json!({"id": id})).unwrap();
    assert_eq!(ask(&mut s, ordinary.0)["looksLog"], false);
    assert!(s.execute("video.detectLog", &json!({"id": still.0})).is_err(), "a photo");
    let first = ask(&mut s, flat[0]);
    assert_eq!(first, json!({"photo": flat[0], "looksLog": true, "log": null, "suggested": null}), "its maker isn't known");
    // a photo of the camera whose files are named like the clip, which doesn't say what filmed it
    let id = s.catalog.alloc_photo_id();
    let mut photo = lightcraft_catalog::Photo::new(id, lightcraft_catalog::Source::Demo { scene: 0 }, "2V2A0003.CR3", "CR3", 10, 10, "2027-01-01");
    photo.meta.edit_details(|d| d.make = "Canon".into());
    s.apply_system(lightcraft_catalog::Op::AddPhoto { photo: Box::new(photo) }).unwrap();
    assert_eq!(ask(&mut s, flat[0])["suggested"], "canon-log3");
    s.execute("video.setLog", &json!({"id": flat[0], "log": "v-log"})).unwrap();
    assert_eq!(ask(&mut s, flat[0]), json!({"photo": flat[0], "looksLog": false, "log": "v-log", "suggested": null}));
    assert_eq!(ask(&mut s, flat[1])["suggested"], "v-log");
}
