//! What a panorama takes: its peak memory and its time, for the constants `crates/engine/src/merge.rs` sizes a merge by.
//!
//! `cargo run --release -p lightcraft-merge --example pano_memory -- <photos> <width> <height> <step°> [max MP] [dump]`
//! stitches that many synthetic views, `step°` apart, and prints the size, the seconds and the peak of the process's
//! memory from the first photo on (Linux's `VmHWM`, reset before the stitch), whole and per pixel of the panorama. `dump`: a file for the panorama's
//! floats, to compare two versions of the stitch.

use lightcraft_merge::pano::{PanoOptions, Photo, stitch_with};
use lightcraft_merge::{Frame, Projection, no_progress};

/// The peak resident size (bytes) since [`reset_peak`]; 0 where the system doesn't say.
fn peak() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|l| l.strip_prefix("VmHWM:")).unwrap_or_default();
    line.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()).unwrap_or_default() * 1024.0
}

fn reset_peak() {
    // (no such file elsewhere: the peak is then the whole run's)
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |i: usize, or: f64| args.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(or);
    let (n, w, h, step) = (number(0, 5.0) as usize, number(1, 6000.0) as usize, number(2, 4000.0) as usize, number(3, 20.0));
    let max_megapixels = number(4, lightcraft_merge::pano::MAX_MEGAPIXELS);
    let f = w as f64;
    let mut photos = Vec::new();
    for i in 0..n {
        let yaw = (i as f64 - (n as f64 - 1.0) / 2.0) * step;
        for image in lightcraft_merge::synth::pano_views(w, h, f, &[yaw])? {
            photos.push(Photo::from(Frame::from_linear_rec2020(image, None)));
        }
    }
    reset_peak();
    let start = std::time::Instant::now();
    let held = peak();
    let opts = PanoOptions { projection: Projection::Cylindrical, max_megapixels, ..Default::default() };
    let r = stitch_with(photos, &opts, &no_progress, &|_| Ok(()))?;
    let (px, photo_px) = ((r.image.width * r.image.height) as f64, (n * w * h) as f64);
    println!(
        "{} of {n} photos, {:.0} MP -> {}x{} = {:.1} MP of {:.1} in {:.1} s; photos held {:.2} GB, peak {:.2} GB = {:.1} B/px, {:.1} beside the photos' own 6",
        r.used.len(),
        photo_px / 1e6,
        r.image.width,
        r.image.height,
        px / 1e6,
        r.native_megapixels,
        start.elapsed().as_secs_f64(),
        held / 1e9,
        peak() / 1e9,
        peak() / px,
        (peak() - photo_px * 6.0) / px,
    );
    if let Some(path) = args.get(5) {
        let bytes: Vec<u8> = r.image.data.iter().flatten().flat_map(|v| v.to_le_bytes()).collect();
        std::fs::write(path, bytes)?;
    }
    Ok(())
}
