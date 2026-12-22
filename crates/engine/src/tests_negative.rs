//! Negative conversion commands: a scan of a colour negative is recognised, `negative.auto` turns it into a positive
//! (one photo, or a roll at once), White Balance and Exposure then work forwards on the positive, the eyedropper's film
//! base is kept, and the conversion survives a sidecar.

use lightcraft_develop::{DevelopSettings, NegativeKind};
use serde_json::json;

use crate::Session;
use crate::catalog::PhotoId;

/// What a scanner reads through an orange-masked negative of scene light `e` (0..1).
fn through_film(e: [f32; 3]) -> [u8; 3] {
    let mask = [0.85f32, 0.5, 0.28];
    [0, 1, 2].map(|c| {
        let d = 0.6 * ((e[c].max(0.0) + 0.004) / 0.004).log10();
        let v = mask[c] * 10f32.powf(-d);
        // (an 8-bit scan, sRGB)
        let s = if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
        (s * 255.0).round().clamp(0.0, 255.0) as u8
    })
}

/// Scans of one roll, each a negative with its rebate (unexposed film) around a frame of grey and colour patches;
/// `light` scales the scene (a frame shot darker).
fn roll(tag: &str, lights: &[f32]) -> (Session, Vec<PhotoId>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("lc-negative-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (w, h) = (120usize, 80usize);
    let patches = [[0.18f32, 0.18, 0.18], [0.5, 0.3, 0.2], [0.1, 0.25, 0.1], [0.65, 0.65, 0.6], [0.03, 0.03, 0.035], [0.2, 0.3, 0.5]];
    let mut paths = Vec::new();
    for (i, light) in lights.iter().enumerate() {
        let data: Vec<[u8; 4]> = (0..w * h)
            .map(|p| {
                let (x, y) = (p % w, p / w);
                let inside = (8..w - 8).contains(&x) && (8..h - 8).contains(&y);
                let e = if inside { patches[(x * 3 / w) + 3 * usize::from(y >= h / 2)].map(|v| v * light) } else { [0.0; 3] };
                let [r, g, b] = through_film(e);
                [r, g, b, 255]
            })
            .collect();
        let img = lightcraft_raster::Rgba8 { width: w, height: h, data };
        let bytes =
            lightcraft_codecs::encode_jpeg(&lightcraft_codecs::EncodeImage::rgba8(&img), 95, Default::default(), &Default::default()).unwrap();
        let path = dir.join(format!("frame{i}.jpg"));
        std::fs::write(&path, bytes).unwrap();
        paths.push(path.to_string_lossy().to_string());
    }
    let mut s = Session::new().with_fs();
    let r = s.execute("library.import", &json!({"paths": paths})).unwrap();
    let ids: Vec<PhotoId> = r["imported"].as_array().unwrap().iter().map(|v| PhotoId(v.as_u64().unwrap())).collect();
    s.execute("library.select", &json!({"ids": ids.iter().map(|i| i.0).collect::<Vec<_>>(), "active": ids[0].0})).unwrap();
    (s, ids, dir)
}

fn dev(s: &Session, id: PhotoId) -> DevelopSettings {
    (*s.develop_of(id).unwrap()).clone()
}

fn mean(img: &lightcraft_raster::Rgba8) -> [f64; 3] {
    let n = img.data.len().max(1) as f64;
    [0, 1, 2].map(|c| img.data.iter().map(|p| f64::from(p[c])).sum::<f64>() / n)
}

#[test]
fn a_scanned_negative_is_recognised_and_converted_to_a_positive() {
    let (mut s, ids, dir) = roll("one", &[1.0]);
    let id = ids[0];
    assert_eq!(s.execute("negative.detect", &json!({"id": id.0})).unwrap()["negative"], json!(true));
    let negative = s.render_now(id, 120, 80).unwrap().image;
    let r = s.execute("negative.auto", &json!({"ids": [id.0]})).unwrap();
    assert_eq!(r["converted"], json!(1));
    let d = dev(&s, id);
    assert!(d.negative.enabled && d.negative.kind == NegativeKind::Color);
    let positive = s.render_now(id, 120, 80).unwrap().image;
    // the orange is gone: the frame's grey patch (top left) is about neutral, and the bright patch (bottom left) is bright
    let at = |img: &lightcraft_raster::Rgba8, x: usize, y: usize| img.data[y * 120 + x];
    let grey = at(&positive, 25, 25);
    assert!((i32::from(grey[0]) - i32::from(grey[2])).abs() < 30, "grey {grey:?}");
    let (bright, dark) = (at(&positive, 20, 60), at(&positive, 60, 60));
    assert!(bright[1] > dark[1] + 80, "bright {bright:?}, dark {dark:?}");
    assert_ne!(mean(&negative), mean(&positive));
    // converted, it is no longer offered, and its film base reads as the orange it is (the swatch a frontend draws)
    assert_eq!(s.execute("negative.detect", &json!({"id": id.0})).unwrap()["negative"], json!(false));
    let info = s.execute("negative.info", &json!({"id": id.0})).unwrap();
    let hex = info["baseColor"].as_str().unwrap_or_default().to_string();
    let channel = |i: usize| u8::from_str_radix(hex.get(1 + 2 * i..3 + 2 * i).unwrap_or("00"), 16).unwrap_or(0);
    assert!(hex.len() == 7 && channel(0) > channel(1) && channel(1) > channel(2), "{info}");
    // Exposure and White Balance work forwards on the positive
    s.execute("develop.set", &json!({"values": {"light.exposure": 1.0}})).unwrap();
    let brighter = s.render_now(id, 120, 80).unwrap().image;
    assert!(mean(&brighter)[1] > mean(&positive)[1]);
    s.execute("develop.set", &json!({"values": {"light.exposure": 0.0, "negative.cyanRed": 30.0}})).unwrap();
    let redder = s.render_now(id, 120, 80).unwrap().image;
    assert!(mean(&redder)[0] - mean(&redder)[1] > mean(&positive)[0] - mean(&positive)[1]);
    // undo takes the filtration and the exposure back; the section's eye shows the negative
    s.execute("edit.undo", &json!({})).unwrap();
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(s.render_now(id, 120, 80).unwrap().image, positive);
    s.execute("develop.sectionEnabled", &json!({"section": "negative", "enabled": false})).unwrap();
    assert_eq!(s.render_now(id, 120, 80).unwrap().image, negative);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_roll_converts_alike_and_a_picked_base_is_kept() {
    let (mut s, ids, dir) = roll("roll", &[1.0, 0.5]);
    let r = s.execute("negative.auto", &json!({"ids": ids.iter().map(|i| i.0).collect::<Vec<_>>(), "roll": true, "kind": "color"})).unwrap();
    assert_eq!(r["converted"], json!(2));
    let (a, b) = (dev(&s, ids[0]).negative, dev(&s, ids[1]).negative);
    assert_eq!((a.low, a.high, a.range), (b.low, b.high, b.range));
    // the frame shot a stop darker stays darker
    let (pa, pb) = (s.render_now(ids[0], 120, 80).unwrap().image, s.render_now(ids[1], 120, 80).unwrap().image);
    assert!(mean(&pa)[1] > mean(&pb)[1] + 10.0, "{:?} {:?}", mean(&pa), mean(&pb));
    // the eyedropper on the rebate: that colour is the base
    s.execute("library.select", &json!({"ids": [ids[0].0], "active": ids[0].0})).unwrap();
    s.execute("develop.set", &json!({"values": {"negative.white": 20.0}})).unwrap();
    let base = s.execute("negative.pickBase", &json!({"x": 0.02, "y": 0.02})).unwrap()["base"].clone();
    let n = dev(&s, ids[0]).negative;
    assert_eq!(serde_json::to_value(n.base).unwrap(), base);
    assert_eq!(n.white, 20.0);
    assert!(n.base[0] > n.base[1] && n.base[1] > n.base[2], "{:?}", n.base);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_conversion_is_its_own_group_kept_out_of_looks() {
    let groups = lightcraft_develop::SettingsGroup::default_copy();
    assert!(!groups.contains(&lightcraft_develop::SettingsGroup::Negative));
    assert!(!crate::share::default_groups().contains(&lightcraft_develop::SettingsGroup::Negative));
    let (mut s, ids, dir) = roll("group", &[1.0]);
    s.execute("negative.auto", &json!({"ids": [ids[0].0], "kind": "bw"})).unwrap();
    let d = dev(&s, ids[0]);
    assert_eq!(d.negative.kind, NegativeKind::Bw);
    // written out in full, and read back the same (sidecars carry the settings JSON in our own namespace)
    let json = d.to_json();
    assert_eq!(json["negative"]["kind"], json!("bw"));
    assert_eq!(DevelopSettings::from_json(&json).unwrap().negative, d.negative);
    // a copy that ticks the group carries it; one that doesn't leaves the photo's own
    let partial = lightcraft_develop::extract_groups(&d, &[lightcraft_develop::SettingsGroup::Negative]);
    assert_eq!(partial["negative"]["kind"], json!("bw"));
    let plain = DevelopSettings::default();
    assert!(plain.to_json().get("negative").is_none());
    assert!(plain.to_json_full().get("negative").is_some());
    let _ = std::fs::remove_dir_all(dir);
}
