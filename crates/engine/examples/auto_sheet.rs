//! Auto on real photos (a developer tool, not part of the app): each photo of a manifest unedited and with Auto, as
//! PPM pictures, and one JSON line per photo with the values Auto chose.
//!
//! `cargo run --release -p lightcraft-engine --example auto_sheet -- <manifest.json> <out dir> [--edge 640]`
//!
//! The manifest is a JSON array of `{key, local, faces?}` (`local`: a copy of the photo; `faces`: `[[x0,y0,x1,y1],…]`,
//! 0..1 of the uncropped upright photo). Nothing is written next to the photos.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;

use lightcraft_develop::DevelopSettings;
use lightcraft_engine::Session;
use lightcraft_engine::catalog::PhotoId;
use lightcraft_engine::media::SourceLevel;
use lightcraft_pipeline::{RenderRequest, auto_look, render};
use serde_json::{Value, json};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let manifest: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(&args[0]).unwrap()).unwrap();
    let out = Path::new(&args[1]);
    std::fs::create_dir_all(out).unwrap();
    let edge = args.iter().position(|a| a == "--edge").map_or(640, |i| args[i + 1].parse().unwrap());
    for m in &manifest {
        // a fresh in-memory library per photo, so a few hundred raws fit
        let mut s = Session::new().with_fs();
        let key = m["key"].as_str().unwrap();
        let imported = s.execute("library.import", &json!({"paths": [m["local"]]}));
        let Some(id) = imported.ok().and_then(|r| r["imported"][0].as_u64()).map(PhotoId) else {
            eprintln!("{key}: not imported");
            continue;
        };
        let src = match s.source_now(id, SourceLevel::Thumb) {
            Ok(src) => src,
            Err(e) => {
                eprintln!("{key}: {e}");
                continue;
            }
        };
        let info = s.source_info(id);
        let before = (*s.develop_of(id).unwrap_or_default()).clone();
        let faces: Vec<[f64; 4]> = m.get("faces").and_then(|f| serde_json::from_value(f.clone()).ok()).unwrap_or_default();
        let clock = std::time::Instant::now();
        let after = auto_look::measured(&src, &info, &before, &faces);
        let ms = clock.elapsed().as_secs_f64() * 1e3;
        let save = |name: &str, d: &DevelopSettings| {
            let img = render(&src, &info, d, &RenderRequest::fit(edge, edge)).image;
            let mut ppm = format!("P6\n{} {}\n255\n", img.width, img.height).into_bytes();
            ppm.extend(img.data.iter().flat_map(|p| [p[0], p[1], p[2]]));
            std::fs::write(out.join(format!("{key}.{name}.ppm")), ppm).unwrap();
        };
        save("before", &before);
        save("auto", &after);
        let l = after.light;
        let tone = json!({"exposure": l.exposure, "contrast": l.contrast, "highlights": l.highlights, "shadows": l.shadows,
            "whites": l.whites, "blacks": l.blacks, "vibrance": after.color.vibrance});
        let wb = (after.wb != before.wb).then(|| json!([info.as_shot_temp, info.as_shot_tint, after.wb.temp, after.wb.tint]));
        println!("{}", json!({"key": key, "raw": info.raw, "faces": faces.len(), "ms": ms.round(), "auto": tone, "wb": wb}));
    }
}
