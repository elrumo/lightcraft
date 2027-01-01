//! `POST /api/render`: render a photo the server keeps, with the edits a device sends, at the size it asks for.
//!
//! This is how a device that can't hold a full-size render in memory (a phone, a 48 MP photo) exports at full size:
//! the server — which has the memory — decodes the original, runs the same develop pipeline and export encoder the
//! apps use, and sends the image back. It renders in a throwaway in-memory session, like `lightcraft-cli render`, so
//! nothing touches the user's library or originals: the original is linked into a temporary folder (never copied
//! when the file system allows it) and the folder is removed when the render ends.
//!
//! Renders are heavy, so only [`Slots`] of them run at once (`LIGHTCRAFT_RENDER_THREADS` or the admin page, else 1 or 2
//! by the machine's memory: [`crate::limits`]); the others wait
//! a while and then get `503` — the device tries again later.
//!
//! What a device sends names no file on this server: a watermark's graphic is a path on the device that made the
//! export settings, so a render that asks for one is refused, never looked for here.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use lightcraft_catalog::sync::proto;
use lightcraft_engine::Session;
use lightcraft_engine::catalog::PhotoId;
use lightcraft_engine::export::{ExportOptions, export_photo, output_size};
use serde_json::json;

/// How many renders run at once.
pub struct Slots {
    /// How long a render waits for a place before the device is told to come back (`503`).
    wait: Duration,
    max: AtomicUsize,
    running: Mutex<usize>,
    freed: Condvar,
}

/// A running render's place, free again on drop.
pub struct Slot<'a>(&'a Slots);

impl Slots {
    pub fn new(max: usize, wait: Duration) -> Slots {
        Slots { wait, max: AtomicUsize::new(max.max(1)), running: Mutex::new(0), freed: Condvar::new() }
    }

    /// Run this many at once from now on (the ones running finish).
    pub fn set_max(&self, max: usize) {
        self.max.store(max.max(1), Ordering::SeqCst);
        self.freed.notify_all();
    }

    pub fn wait(&self) -> Duration {
        self.wait
    }

    /// Take a place, waiting up to `wait` for one; `None` when all stay taken.
    pub fn acquire(&self, wait: Duration) -> Option<Slot<'_>> {
        let end = Instant::now() + wait;
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        while *running >= self.max.load(Ordering::SeqCst) {
            let left = end.checked_duration_since(Instant::now())?;
            running = self.freed.wait_timeout(running, left).unwrap_or_else(PoisonError::into_inner).0;
        }
        *running += 1;
        Some(Slot(self))
    }

    /// Renders running now.
    pub fn running(&self) -> usize {
        *self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        self.0.freed.notify_one();
    }
}

/// An encoded render.
pub struct Rendered {
    pub bytes: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub content_type: &'static str,
}

fn content_type(extension: &str) -> &'static str {
    match extension {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "tif" | "tiff" => "image/tiff",
        "webp" => "image/webp",
        "avif" => "image/avif",
        _ => "application/octet-stream",
    }
}

/// An extension the decoder can be told about: letters and digits only, short.
fn safe_extension(name: &str) -> &str {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("bin")
}

/// Render `original` (a file on this server) as `r` asks. `scratch` is a folder for the temporary link.
pub fn render_file(original: &Path, scratch: &Path, r: &proto::Render) -> Result<Rendered, String> {
    let dir = scratch.join(format!("render-{}", crate::accounts::random_hex(8)?));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let result = render_in(original, &dir, r);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// Why a render of `out` pixels from a photo of `native` pixels at its own size is refused: one enlarged so far that it
/// needs more than half the memory of the machine (about 36 bytes a pixel, measured). The engine refuses what doesn't
/// fit at all; here another render runs beside it, and the server has to go on answering.
fn too_large(out: usize, native: usize, ram: Option<usize>) -> bool {
    out > native && ram.is_some_and(|ram| out.saturating_mul(36) > ram / 2)
}

fn render_in(original: &Path, dir: &Path, r: &proto::Render) -> Result<Rendered, String> {
    let file = dir.join(format!("photo.{}", safe_extension(&r.name)));
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(original, &file).is_ok();
    #[cfg(not(unix))]
    let linked = false;
    if !linked {
        std::fs::copy(original, &file).map_err(|e| format!("{}: {e}", original.display()))?;
    }
    // (a request to render on a server is rendered here, by this server, and not passed on)
    let options = ExportOptions { on_server: false, ..ExportOptions::from_json(&r.export) };
    if !options.format.is_rendered() {
        return Err("the server renders JPEG, PNG, TIFF, WebP or AVIF".into());
    }
    if options.watermark.as_ref().is_some_and(|w| !w.image.trim().is_empty()) {
        return Err("the server can't draw a watermark's graphic: it is a file on your device. Use a text watermark, or export on the device".into());
    }
    let mut s = Session::new().with_fs();
    let imported = s.execute("library.import", &json!({"paths": [file.to_string_lossy()]})).map_err(|e| e.to_string())?;
    let id = imported["imported"][0].as_u64().ok_or("the server can't read this photo")?;
    let run = |s: &mut Session, cmd: &str, p: serde_json::Value| s.execute(cmd, &p).map(|_| ()).map_err(|e| e.to_string());
    run(&mut s, "library.select", json!({"ids": [id], "active": id}))?;
    run(&mut s, "develop.merge", json!({"settings": r.settings}))?;
    if let Some(p) = s.catalog.photo(PhotoId(id)) {
        let px = |(w, h): (usize, usize)| w.saturating_mul(h);
        let (out, native) = (output_size(p, &options), px(output_size(p, &ExportOptions { resize: None, ..options.clone() })));
        if too_large(px(out), native, lightcraft_engine::memory::total_ram()) {
            return Err(format!("{} × {} is larger than this server has the memory for: choose a smaller size", out.0, out.1));
        }
    }
    let e = export_photo(&mut s, PhotoId(id), &options, 1)?;
    let extension = Path::new(&e.file_name).extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
    Ok(Rendered { content_type: content_type(&extension), bytes: e.bytes, width: e.width, height: e.height })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_limit_and_release() {
        let s = Slots::new(2, Duration::ZERO);
        let (a, b) = (s.acquire(Duration::ZERO).unwrap(), s.acquire(Duration::ZERO).unwrap());
        assert_eq!(s.running(), 2);
        assert!(s.acquire(Duration::from_millis(20)).is_none(), "a third waits, then gives up");
        drop(a);
        let c = s.acquire(Duration::from_millis(20)).expect("a place is free again");
        assert_eq!(s.running(), 2);
        drop((b, c));
        assert_eq!(s.running(), 0);
    }

    #[test]
    fn enlarging_leaves_memory_for_the_rest() {
        let gb = Some(8 << 30);
        assert!(!too_large(96_000_000, 24_000_000, gb), "twice the size of a 24 MP photo");
        assert!(too_large(512_000_000, 24_000_000, gb));
        assert!(!too_large(512_000_000, 512_000_000, gb), "a photo's own size is never refused");
        assert!(!too_large(512_000_000, 24_000_000, None), "memory not known");
    }

    #[test]
    fn extensions_are_safe() {
        assert_eq!(safe_extension("IMG_0001.DNG"), "DNG");
        assert_eq!(safe_extension("../../etc/passwd"), "bin");
        assert_eq!(safe_extension("a.b/../c"), "bin");
        assert_eq!(safe_extension("x.tool-long-extension"), "bin");
        assert_eq!(safe_extension("noext"), "bin");
    }
}
