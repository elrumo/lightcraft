//! What the Type filter's Screenshots and Not from a camera (`Filter::made`, worked out from each record as it is read)
//! cost on a large synthetic library, against no filter and the Photo Merge filter (also worked out from the name).
//!
//! ```text
//! cargo run --release -p lightcraft-catalog --example made_bench -- [photos]
//! ```
//!
//! Default 200000 photos: nine in ten camera JPEGs, the rest screenshots (named, or a PNG at an iPhone's size) and
//! graphics. Prints the median of 9 queries of each.

use std::time::Instant;

use lightcraft_catalog::{Catalog, Filter, Made, MediaKind, Op, Photo, Sort, Source};

fn photo(c: &mut Catalog, i: u64) -> Photo {
    let id = c.alloc_photo_id();
    let (name, format, w, h, camera) = match i % 20 {
        0 => (format!("Screenshot 2026-12-19 at 10.{:02}.{:02}.png", i % 60, i / 60 % 60), "PNG", 2880, 1800, ""),
        1 => (format!("IMG_{i:05}.PNG"), "PNG", 1206, 2622, ""),
        2 => (format!("download-{i}.jpg"), "JPG", 1200, 800, ""),
        _ => (format!("IMG_{i:05}.JPG"), "JPG", 4032, 3024, "Apple iPhone 16 Pro"),
    };
    let mut p = Photo::new(id, Source::File { path: format!("/Users/someone/Pictures/{name}") }, &name, format, w, h, "2026-12-19T10:00:00");
    p.kind = MediaKind::Image;
    p.captured = Some(format!("2026-{:02}-{:02}T10:00:00", 1 + i % 12, 1 + i % 28));
    p.meta.camera = camera.into();
    p
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let n: u64 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(200_000);
    let mut cat = Catalog::new();
    for i in 0..n {
        let p = photo(&mut cat, i);
        cat.apply(Op::AddPhoto { photo: Box::new(p) })?;
    }
    let sort = Sort::default();
    let median = |f: &Filter| {
        let mut times: Vec<f64> = Vec::new();
        let mut found = 0;
        for _ in 0..9 {
            let t = Instant::now();
            found = cat.query(f, &sort).len();
            times.push(t.elapsed().as_secs_f64() * 1e3);
        }
        times.sort_by(f64::total_cmp);
        (times[4], found)
    };
    for (name, f) in [
        ("no filter", Filter::default()),
        ("merged=any", Filter { merged: Some("any".into()), ..Filter::default() }),
        ("made=screenshot", Filter { made: Some(Made::Screenshot), ..Filter::default() }),
        ("made=noCamera", Filter { made: Some(Made::NoCamera), ..Filter::default() }),
    ] {
        let (ms, found) = median(&f);
        println!("{n} photos, {name:16} {found:7} found, {ms:7.1} ms (median of 9)");
    }
    Ok(())
}
