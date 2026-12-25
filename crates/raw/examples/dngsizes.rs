//! What a raw comes to as a DNG in each compression: size, time, the samples' error and what the reader needs.
//! `cargo run --release -p lightcraft-raw --example dngsizes -- FILE…`
use lightcraft_raw::{DngCompression, DngWriteOptions, verify_rewrite, write_dng};
use std::time::Instant;

fn main() {
    let ways = [
        ("uncompressed", DngCompression::Uncompressed),
        ("lossless JPEG", DngCompression::Lj92 { tile: 256 }),
        ("deflate", DngCompression::Deflate { tile: 256, half: true }),
        ("JXL lossless", DngCompression::Jxl { tile: 512, distance: None, slow: false }),
        ("JXL lossless slow", DngCompression::Jxl { tile: 512, distance: None, slow: true }),
        ("JXL 0.1", DngCompression::Jxl { tile: 512, distance: Some(0.1), slow: false }),
        ("JXL 0.25", DngCompression::Jxl { tile: 512, distance: Some(0.25), slow: false }),
        ("JXL 0.5", DngCompression::Jxl { tile: 512, distance: Some(0.5), slow: false }),
        ("JXL 1", DngCompression::Jxl { tile: 512, distance: Some(1.0), slow: false }),
        ("JXL 2", DngCompression::Jxl { tile: 512, distance: Some(2.0), slow: false }),
    ];
    let slow = std::env::var_os("SLOW").is_some();
    for path in std::env::args().skip(1) {
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{path}: {e}");
                continue;
            }
        };
        let raw = match lightcraft_raw::decode(&bytes) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{path}: {e}");
                continue;
            }
        };
        let mb = |n: usize| n as f64 / 1e6;
        println!(
            "{path}: {:?} {}x{}x{} {} bits, {:.1} MB, CFA {:?}",
            raw.format,
            raw.width,
            raw.height,
            raw.cpp,
            raw.bits,
            mb(bytes.len()),
            raw.cfa.as_ref().map(|c| (c.width, c.height))
        );
        for (name, compression) in ways {
            if name.ends_with("slow") && !slow {
                continue;
            }
            let start = Instant::now();
            let written = write_dng(&raw, &DngWriteOptions { compression, ..Default::default() });
            let wrote = start.elapsed().as_secs_f64();
            match written {
                Ok(out) => {
                    let start = Instant::now();
                    let checked = verify_rewrite(&raw, &out, compression, None, 0);
                    let read = start.elapsed().as_secs_f64();
                    let share = 100.0 * out.len() as f64 / bytes.len().max(1) as f64;
                    match checked {
                        Ok(e) => println!(
                            "  {name:18} {:7.2} MB {share:5.0} %  write {wrote:5.1} s  read {read:4.1} s  mean {:.6} max {:.4}",
                            mb(out.len()),
                            e.mean,
                            e.max
                        ),
                        Err(e) => println!("  {name:18} {:7.2} MB {share:5.0} %  write {wrote:5.1} s  CHECK FAILED: {e}", mb(out.len())),
                    }
                }
                Err(e) => println!("  {name:18} {e}"),
            }
        }
    }
}
