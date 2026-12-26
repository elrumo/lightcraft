//! Clips this engine's decoders can't read (HB-1004: a camera's 4:2:2 10-bit H.264, ProRes), shown and exported with the pictures of a
//! frontend's decoder, and refused with a reason that names the format without one.

use std::path::Path;
use std::sync::Arc;

use lightcraft_raster::Rgb32f;
use serde_json::json;

use crate::Session;

#[test]
fn a_clip_only_the_frontend_decodes_is_shown_and_exported() {
    let dir = std::env::temp_dir().join(format!("lc-video-host-engine-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bytes = lightcraft_video::testdata::undecodable(lightcraft_video::testdata::clip(20, 10, 0));
    std::fs::write(dir.join("MVI_1.MP4"), bytes).unwrap();
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": [dir.to_string_lossy()]})).unwrap();
    let id = lightcraft_catalog::PhotoId(r["imported"][0].as_u64().expect("imported"));
    let info = s.execute("video.info", &json!({"id": id.0})).unwrap();
    assert_eq!((info["format"].as_str(), info["codec"].as_str()), (Some("10-bit 4:2:2 H.264"), Some("h264")));
    let why = "10-bit 4:2:2 H.264 video is not supported yet";
    assert_eq!(info["unsupported"], why, "what this engine's decoders say, whatever a frontend brings");

    // no decoder: each place says which format it is
    let out = dir.join("out.mp4");
    let export = json!({"id": id.0, "path": out.to_string_lossy(), "wait": true});
    let thumb = s.thumb_job(id, 128).unwrap().run().rendered.err().unwrap_or_default();
    assert!(thumb.contains(why), "{thumb}");
    for (command, params) in [("video.frame", json!({"id": id.0, "maxEdge": 64})), ("video.export", export.clone())] {
        let e = s.execute(command, &params).unwrap_err().to_string();
        assert!(e.contains(why), "{command}: {e}");
    }
    assert!(!out.exists());

    // a frontend's decoder: a mid grey, for this clip only (the decoder is the process's)
    let mine = dir.clone();
    crate::files::set_host_clip_decoder(Some(Arc::new(move |path: &Path, _seconds: f64, edge: usize| {
        if !path.starts_with(&mine) {
            return Err("not this test's".to_string());
        }
        let (width, height) = (edge, edge * 3 / 4);
        Ok(Rgb32f { width, height, data: vec![[0.2; 3]; width * height] })
    })));
    let thumb = s.thumb_job(id, 128).unwrap().run().rendered;
    let frame = s.execute("video.frame", &json!({"id": id.0, "maxEdge": 64, "time": 1.0}));
    let exported = s.execute("video.export", &export);
    let previews = crate::smart::encode_pair_video(&dir.join("MVI_1.MP4").to_string_lossy(), 32);
    crate::files::set_host_clip_decoder(None);

    let image = thumb.unwrap().image;
    assert_eq!((image.width, image.height), (128, 96));
    assert!((frame.unwrap()["time"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    assert!(previews.is_ok(), "{:?}", previews.err());
    let exported = exported.unwrap();
    assert_eq!((exported["frames"].as_u64(), exported["width"].as_u64()), (Some(20), Some(128)), "{exported}");
    let written = lightcraft_video::Clip::open_path(&out).unwrap();
    assert_eq!((written.info().format.as_str(), written.info().unsupported.clone()), ("H.264", None));
    assert!(written.frame_at(1.0, 64).unwrap().data.iter().all(|p| p[1] > 0.1), "the frontend's grey");
    let _ = std::fs::remove_dir_all(&dir);
}
