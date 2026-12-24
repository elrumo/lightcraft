//! A synced clip's original can be played from the server while it is still there (`video.stream`).

use lightcraft_catalog::MediaKind;

use super::*;

#[test]
fn a_clip_still_on_the_server_says_where_to_stream_it_from() {
    let mut f = Fake::new();
    let root = temp_dir("stream-clip");
    std::fs::create_dir_all(root.join("in")).unwrap();
    std::fs::write(root.join("in/IMG_1.MP4"), lightcraft_video::testdata::clip(20, 10, 2)).unwrap();
    let mut a = open(&root.join("a"));
    a.execute("library.import", &json!({"paths": [root.join("in").to_string_lossy()]})).unwrap();
    let clip = a.catalog.photos().find(|p| p.kind == MediaKind::Video).map(|p| p.id).unwrap();
    // the device that has the file has nothing to stream
    assert!(a.execute("video.stream", &json!({"id": clip.0})).is_err());
    sign_in(&mut a);
    assert_eq!(sync(&mut a, &mut f)["state"], "idle");
    let mut b = open(&root.join("b"));
    // not signed in: nothing to stream from
    assert!(b.execute("video.stream", &json!({"id": clip.0})).is_err());
    sign_in(&mut b);
    sync(&mut b, &mut f);
    let key = blob_key(b.catalog.photo(clip).unwrap()).unwrap();
    let r = b.execute("video.stream", &json!({"id": clip.0})).unwrap();
    assert!(r["url"].as_str().unwrap().ends_with(&format!("/api/blobs/original/{key}")), "{r}");
    assert!(r["authorization"].as_str().unwrap().starts_with("Bearer "), "{r}");
    let _ = std::fs::remove_dir_all(&root);
}
