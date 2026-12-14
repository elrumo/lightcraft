//! Generative Expand's join, measured on a photo whose missing part is known.
//!
//! `cargo run --release -p lightcraft-engine --example expand_eval -- photo.jpg [--strip 0.2] [--side 1024] [--out DIR]`
//!
//! The top `--strip` of the photo is cut off and Expand asked to paint it back. Each painter answers
//! (Classic; MI-GAN and LaMa when `LIGHTCRAFT_MIGAN` / `LIGHTCRAFT_LAMA` name their model files; with
//! `--features enhance`, Stable Diffusion 1.5, Kandinsky 2.2 and SDXL when `LIGHTCRAFT_SD15_DIR` /
//! `LIGHTCRAFT_KANDINSKY_DIR` / `LIGHTCRAFT_SDXL_DIR` name their folders; and
//! stand-ins for what the others give: the photo's own missing pixels (a perfect model), the same a
//! little brighter and bluer (a diffusion model's drift), and the whole canvas re-rendered with that drift
//! and handed to `from_picture` (Apple's Image Playground)). Every answer goes through `ExpandInput::finish`
//! and the renderer, as in the app, and the render is compared with the uncut photo rendered the same way.
//!
//! Per answer, over two bands of columns (8-bit, mean of R, G and B per row):
//! - **step**: how much more the rows step across the photo's edge than the uncut photo's do there
//!   (the mean of rows 1 to 4 past the edge minus that of rows 1 to 4 inside, against the photo's).
//! - **band**: the largest departure, within 40 rows past the edge, of the render's difference from the
//!   photo from that difference further out (rows 40 to 80): a line or a halo along the edge.
//!
//! A perfect model's answer must show neither. Writes `seam.png` to `--out` (each answer's rows around
//! the edge, contrast stretched four times, the uncut photo first). `EXPAND_EVAL_RENDERS=1` also writes
//! each render (`photo.png`, `<answer>.png`); `EXPAND_EVAL_CANVAS=1` prints the rows around the edge, on
//! the canvas and in the render, and adds the perfect answer with the photo's grain (`perfect+tex`).

use lightcraft_codecs::{DecodeOptions, EncodeImage, EncodeMeta, Samples, decode, encode_png};
use lightcraft_develop::DevelopSettings;
use lightcraft_erase::expand::{Monitor, outpaint};
use lightcraft_erase::lama::Lama;
use lightcraft_erase::{Eraser, Painter};
use lightcraft_geom::{CropGeometry, Rect};
use lightcraft_pipeline::expand::expand_input;
use lightcraft_pipeline::{RenderRequest, SourceInfo, render};
use lightcraft_raster::{Rgb32f, Rgba8};

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = args.iter().enumerate().find(|(i, a)| !a.starts_with("--") && (*i == 0 || !args[i - 1].starts_with("--"))).map(|(_, a)| a.clone());
    let path = path.ok_or("name a photo")?;
    let strip: f64 = arg(&args, "--strip").and_then(|v| v.parse().ok()).unwrap_or(0.2);
    let side: usize = arg(&args, "--side").and_then(|v| v.parse().ok()).unwrap_or(1024);
    let out_dir = arg(&args, "--out").unwrap_or_else(|| ".".into());

    let bytes = std::fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
    let full = decode(&bytes, DecodeOptions { max_size: Some((2000, 2000)), ..DecodeOptions::default() }).map_err(|e| e.to_string())?.image;
    let (w, h) = (full.width, full.height);
    let cut = (strip * h as f64).round() as usize;
    let part = full.crop(0, cut, w, h - cut);
    let ph = (h - cut) as f64;
    // the crop past the top, short of the cut by the context the canvas adds (3 % of the crop), so the truth covers it
    let e = (cut as f64 / ph - 0.03) / 1.03 * 0.98;
    let info = SourceInfo::default();
    let mut s = DevelopSettings::default();
    s.crop.expand = true;
    s.crop.geometry = CropGeometry { rect: Rect::new(0.0, -e, 1.0, 1.0), angle: 0.0 };
    let input = expand_input(&part, &info, &s, side).ok_or("no canvas")?;
    let (cw, ch) = input.size();
    let rect = input.finish(&input.image, "probe").ok_or("no fill")?.fill.rect;

    // the photo's own pixels over the canvas, display-encoded as the canvas is (its scale read off the photo's pixels)
    let lin = Rgb32f::from_fn(cw, ch, |x, y| {
        let nx = rect[0] + (x as f64 + 0.5) / cw as f64 * (rect[2] - rect[0]);
        let ny = rect[1] + (y as f64 + 0.5) / ch as f64 * (rect[3] - rect[1]);
        full.sample_bilinear((nx * w as f64) as f32, (cut as f64 + ny * ph) as f32)
    });
    let mut ratios: Vec<f32> = Vec::new();
    for (i, (l, d)) in lin.data.iter().zip(&input.image.data).enumerate() {
        if input.known[i] {
            for c in 0..3 {
                if d[c] > 0.15 && d[c] < 0.9 {
                    ratios.push(l[c] / d[c].powf(2.2));
                }
            }
        }
    }
    ratios.sort_by(f32::total_cmp);
    let scale = *ratios.get(ratios.len() / 2).ok_or("no photo pixels")?;
    let enc = |v: [f32; 3]| v.map(|c| (c / scale).clamp(0.0, 1.0).powf(1.0 / 2.2));
    let truth = Rgb32f::from_fn(cw, ch, |x, y| if input.known[y * cw + x] { input.image.get(x, y) } else { enc(lin.get(x, y)) });
    let off: f32 = input
        .known
        .iter()
        .enumerate()
        .filter(|(_, k)| **k)
        .map(|(i, _)| {
            let (a, b) = (enc(lin.data[i]), input.image.data[i]);
            (0..3).map(|c| (a[c] - b[c]).abs()).sum::<f32>() / 3.0
        })
        .sum::<f32>()
        / input.known.iter().filter(|k| **k).count().max(1) as f32;
    println!("canvas {cw} x {ch}, scale {scale:.4}, truth vs canvas over the photo: mean |diff| {off:.4}");

    let drift = |p: [f32; 3]| [(p[0] * 1.04).min(1.0), (p[1] * 1.04).min(1.0), (p[2] * 1.04 + 0.03).min(1.0)];
    let drifted = Rgb32f::from_fn(cw, ch, |x, y| if input.known[y * cw + x] { truth.get(x, y) } else { drift(truth.get(x, y)) });
    let whole = truth.map(drift);

    let mut answers: Vec<(String, Rgb32f)> = vec![
        ("perfect".into(), truth.clone()),
        ("drift".into(), drifted),
        ("playground".into(), input.from_picture(&whole).ok_or("from_picture")?),
        ("classic".into(), input.classic()),
    ];
    if std::env::var_os("EXPAND_EVAL_CANVAS").is_some() {
        // (the photo's grain on a perfect answer: what the texture alone does along the edge)
        answers.push(("perfect+tex".into(), input.with_texture(&truth)));
    }
    let load = |var: &str| std::env::var(var).ok().and_then(|p| std::fs::read(p).ok());
    let mut painters: Vec<(&str, Box<dyn Painter>)> = Vec::new();
    if let Some(m) = load("LIGHTCRAFT_MIGAN").and_then(|b| Eraser::load(&b).ok()) {
        painters.push(("migan", Box::new(m)));
    }
    if let Some(m) = load("LIGHTCRAFT_LAMA").and_then(|b| Lama::load(&b).ok()) {
        painters.push(("lama", Box::new(m)));
    }
    for (name, p) in &painters {
        let a = outpaint(&**p, &input.image, &input.known, &Monitor::NONE).map_err(|e| e.to_string())?;
        answers.push((name.to_string(), input.with_texture(&a)));
    }
    // the diffusion models from their folders (`--features enhance`); their answers keep their own detail, as in the app
    #[cfg(feature = "enhance")]
    for (var, name) in [("LIGHTCRAFT_SD15_DIR", "sd15"), ("LIGHTCRAFT_KANDINSKY_DIR", "kandinsky"), ("LIGHTCRAFT_SDXL_DIR", "sdxl")] {
        use lightcraft_diffuse::{Target, kandinsky, sd};
        let Some(dir) = std::env::var_os(var).map(std::path::PathBuf::from) else { continue };
        let target = Target::best();
        let gpu = target.gpu();
        let t0 = std::time::Instant::now();
        let p: Box<dyn Painter> = match name {
            "sd15" => Box::new(
                sd::StableDiffusion::load(sd::Kind::Sd15, &dir, target, sd::Recipe::for_kind(sd::Kind::Sd15, gpu), &Monitor::NONE)
                    .map_err(|e| e.to_string())?,
            ),
            "sdxl" => Box::new(
                sd::StableDiffusion::load(sd::Kind::Sdxl, &dir, target, sd::Recipe::for_kind(sd::Kind::Sdxl, gpu), &Monitor::NONE)
                    .map_err(|e| e.to_string())?,
            ),
            _ => Box::new(kandinsky::Kandinsky::load(&dir, target, kandinsky::Recipe::new(gpu), &Monitor::NONE).map_err(|e| e.to_string())?),
        };
        let a = outpaint(&*p, &input.image, &input.known, &Monitor::NONE).map_err(|e| e.to_string())?;
        println!("{name}: loaded and painted in {:.0} s", t0.elapsed().as_secs_f64());
        answers.push((name.to_string(), a));
    }

    // the uncut photo over the same area, and each answer rendered
    let req = RenderRequest::fit(w, 4 * h);
    let mut t = DevelopSettings::default();
    t.crop.geometry = CropGeometry { rect: Rect::new(0.0, (cut as f64 - e * ph) / h as f64, 1.0, 1.0), angle: 0.0 };
    let reference = render(&full, &info, &t, &req).image;
    let edge = (reference.height as f64 * e / (1.0 + e)).round() as i64;
    println!("render {} x {}, the photo's edge at row {edge}", reference.width, reference.height);
    let bands = [(0.04, 0.30, "left wall"), (0.62, 0.95, "right")];
    let mut sheet = vec![stretch(&reference, edge)];
    if std::env::var_os("EXPAND_EVAL_RENDERS").is_some() {
        save(&reference, &format!("{out_dir}/photo.png"))?;
    }
    println!("{:<12} {:>22} {:>22}", "", bands[0].2, bands[1].2);
    println!("{:<12} {:>11}{:>11} {:>11}{:>11}", "answer", "step", "band", "step", "band");
    // the first row of the canvas that shows the photo
    let top = (0..ch).find(|&y| input.known[y * cw + cw / 2]).unwrap_or(0);
    for (name, answer) in &answers {
        if std::env::var_os("EXPAND_EVAL_CANVAS").is_some() {
            let (a, b) = ((0.04 * cw as f64) as usize, (0.30 * cw as f64) as usize);
            let row = |img: &Rgb32f, y: usize| (a..b).map(|x| img.get(x, y).iter().sum::<f32>() / 3.0).sum::<f32>() / (b - a) as f32 * 255.0;
            let rows: Vec<String> = (top.saturating_sub(8)..top + 3).map(|y| format!("{:.1}/{:.1}", row(answer, y), row(&truth, y))).collect();
            println!("  canvas {name:<10} rows {}..: {}", top.saturating_sub(8), rows.join(" "));
        }
        let mut d = s.clone();
        d.expand_fill = Some(input.finish(answer, name).ok_or("no fill")?);
        let img = render(&part, &info, &d, &req).image;
        if (img.width, img.height) != (reference.width, reference.height) {
            return Err(format!("{name}: {} x {} against {} x {}", img.width, img.height, reference.width, reference.height));
        }
        let mut line = format!("{name:<12}");
        let mut profiles = Vec::new();
        for &(x0, x1, _) in &bands {
            let p = profile(&img, x0, x1);
            let q = profile(&reference, x0, x1);
            let at = |v: &[f64], d: i64| v.get((edge + d).clamp(0, v.len() as i64 - 1) as usize).copied().unwrap_or(0.0);
            let mean = |v: &[f64], a: i64, b: i64| (a..=b).map(|d| at(v, d)).sum::<f64>() / (b - a + 1) as f64;
            // (rows past the edge are above it: negative offsets)
            let step = (mean(&p, -4, -1) - mean(&p, 0, 3)) - (mean(&q, -4, -1) - mean(&q, 0, 3));
            let diff: Vec<f64> = p.iter().zip(&q).map(|(a, b)| a - b).collect();
            let far = mean(&diff, -80, -40);
            let band = (-40..0).map(|d| at(&diff, d) - far).fold(0.0f64, |m, v| if v.abs() > m.abs() { v } else { m });
            line += &format!(" {step:>+11.2}{band:>+11.2}");
            profiles.push((p, q));
        }
        println!("{line}");
        if let (Some((p, q)), true) = (profiles.first(), std::env::var_os("EXPAND_EVAL_CANVAS").is_some()) {
            let rows: Vec<String> = (-24..=8)
                .step_by(2)
                .map(|d| {
                    let i = (edge + d) as usize;
                    format!("{d}:{:.1}/{:.1}", p.get(i).copied().unwrap_or(0.0), q.get(i).copied().unwrap_or(0.0))
                })
                .collect();
            println!("    left wall rows (offset:render/photo) {}", rows.join(" "));
        }
        sheet.push(stretch(&img, edge));
        if std::env::var_os("EXPAND_EVAL_RENDERS").is_some() {
            save(&img, &format!("{out_dir}/{name}.png"))?;
        }
    }
    let (sw, sh) = (sheet[0].width, sheet.iter().map(|i| i.height + 4).sum::<usize>());
    let mut bytes = vec![255u8; sw * sh * 3];
    let mut y0 = 0;
    for img in &sheet {
        for y in 0..img.height {
            for x in 0..img.width.min(sw) {
                let p = img.data[y * img.width + x];
                let o = ((y0 + y) * sw + x) * 3;
                bytes[o..o + 3].copy_from_slice(&p[..3]);
            }
        }
        y0 += img.height + 4;
    }
    let png = encode_png(&EncodeImage::new(sw as u32, sh as u32, 3, Samples::U8(&bytes)), &EncodeMeta::default()).map_err(|e| e.to_string())?;
    let file = format!("{out_dir}/seam.png");
    std::fs::write(&file, png).map_err(|e| e.to_string())?;
    println!("wrote {file}");
    Ok(())
}

/// `img` as a PNG at `file` (`EXPAND_EVAL_RENDERS` set: every render, for a closer look).
fn save(img: &Rgba8, file: &str) -> Result<(), String> {
    let png = encode_png(&EncodeImage::rgba8(img), &EncodeMeta::default()).map_err(|e| e.to_string())?;
    std::fs::write(file, png).map_err(|e| e.to_string())
}

/// The mean of R, G and B per row of `img` over the columns from `x0` to `x1` (fractions of its width).
fn profile(img: &Rgba8, x0: f64, x1: f64) -> Vec<f64> {
    let (a, b) = ((x0 * img.width as f64) as usize, (x1 * img.width as f64) as usize);
    (0..img.height)
        .map(|y| {
            let row = &img.data[y * img.width + a..y * img.width + b];
            row.iter().map(|p| (p[0] as f64 + p[1] as f64 + p[2] as f64) / 3.0).sum::<f64>() / row.len().max(1) as f64
        })
        .collect()
}

/// 120 rows of `img` around row `edge`, contrast stretched four times about their mean.
fn stretch(img: &Rgba8, edge: i64) -> Rgba8 {
    let y0 = (edge - 60).clamp(0, img.height as i64 - 1) as usize;
    let rows = 120.min(img.height - y0);
    let mut out = Rgba8::new(img.width, rows);
    let n = (img.width * rows) as f64;
    let mean: [f64; 3] = std::array::from_fn(|c| (0..rows).flat_map(|y| img.row(y0 + y).iter().map(move |p| p[c] as f64)).sum::<f64>() / n);
    for y in 0..rows {
        for x in 0..img.width {
            let p = img.get(x, y0 + y);
            let v = |c: usize| ((p[c] as f64 - mean[c]) * 4.0 + 128.0).clamp(0.0, 255.0) as u8;
            out.set(x, y, [v(0), v(1), v(2), 255]);
        }
    }
    out
}
