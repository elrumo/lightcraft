use super::colour::stream_bin_factor;
use super::load::{load_vec, load_vec_compact, load_vec_pair, load_vec_reduced};
use super::preview::{fit_box, fs_preview_loader, preview_fits_raw, preview_orientation};
use super::probe::{head_of, probe_bytes_in, split_clip_path};
#[cfg(not(target_arch = "wasm32"))]
use super::probe::{load_video, probe_video_path};
use super::{Arc, DenoiseSpec, FileLoader, FileProbe, Filter, PairLoader, ReducedLoader, fit};
use crate::media::{CompactLoader, RawDecode};
use lightcraft_pipeline::SourceInfo;
use lightcraft_raster::{Rgb32f, SourcePixels};

/// A file at least this long is read in part when it is a TIFF ([`read_file`]).
const READ_IN_PART_FROM: u64 = 256 << 20;
/// The longest file [`read_file`] reads whole.
pub const READ_WHOLE_MAX: u64 = 2 << 30;
/// A file read in part is read in at most this many rounds of ranges.
const READ_IN_PART_ROUNDS: usize = 8;

/// Physical memory, asked once (it can mean running a command).
fn ram() -> Option<u64> {
    static RAM: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *RAM.get_or_init(|| crate::memory::total_ram().map(|r| r as u64))
}

/// A file's bytes for describing and decoding it. Whole, up to [`READ_WHOLE_MAX`]; a longer file is
/// read only when it is a TIFF that [`lightcraft_raw::sparse::image_plan`] can read in part (a Photoshop
/// file of several GB is mostly layer data), else it is an error: reading it whole would take more
/// memory than a server may have.
///
/// A TIFF from [`READ_IN_PART_FROM`] up comes back at the file's full length with only what the plan names
/// loaded; the rest stays zero. Its pages are never touched, so they cost no memory until something
/// copies the whole buffer (the metadata reader does, once).
pub fn read_file(path: &std::path::Path) -> Result<Vec<u8>, String> {
    read_file_from(path, READ_IN_PART_FROM)
}

pub(super) fn read_file_from(path: &std::path::Path, in_part_from: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let at = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = crate::read_file::open_for_read(path).map_err(at)?;
    let meta = file.metadata().map_err(at)?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let total = meta.len();
    // (the buffer's length is address space, but a machine that can't back half of it with memory
    // and swap may refuse it, and a refused allocation ends the process)
    let fits = ram().is_none_or(|r| total <= r / 2);
    if total >= in_part_from
        && fits
        && let Some(buf) = read_tiff_in_part(&mut file, path, total)?
    {
        return Ok(buf);
    }
    if total > READ_WHOLE_MAX {
        return Err(format!("larger than {} GiB, and not a TIFF that can be read in part", READ_WHOLE_MAX >> 30));
    }
    let len = usize::try_from(total).map_err(|_| format!("{}: file too large", path.display()))?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|e| format!("{}: {e}", path.display()))?;
    std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(0)).map_err(at)?;
    file.read_to_end(&mut buf).map_err(at)?;
    Ok(buf)
}

/// [`read_file`]'s TIFF route. `None`: not a TIFF the plan can read in part, or one that is mostly
/// picture anyway (the caller reads it whole).
fn read_tiff_in_part(file: &mut std::fs::File, path: &std::path::Path, total: u64) -> Result<Option<Vec<u8>>, String> {
    use lightcraft_raw::sparse::{HeaderPlan, Ranges, image_plan};
    use std::io::{Read, Seek, SeekFrom};
    let at = |e: std::io::Error| format!("{}: {e}", path.display());
    let Ok(len) = usize::try_from(total) else { return Ok(None) };
    let mut buf = vec![0u8; len];
    let mut loaded = Ranges::new();
    let head = buf.len().min(16);
    let Some(dst) = buf.get_mut(..head) else { return Ok(None) };
    file.seek(SeekFrom::Start(0)).map_err(at)?;
    file.read_exact(dst).map_err(at)?;
    loaded.insert(0, head as u64);
    for _ in 0..READ_IN_PART_ROUNDS {
        match image_plan(&buf, &loaded) {
            HeaderPlan::Need(ranges) => {
                // a file that is mostly picture gains nothing from the detour
                if loaded.total().saturating_add(ranges.total()) > total / 2 {
                    return Ok(None);
                }
                for &(start, end) in ranges.spans() {
                    let (Ok(a), Ok(b)) = (usize::try_from(start), usize::try_from(end)) else { return Ok(None) };
                    let Some(dst) = buf.get_mut(a..b) else { return Ok(None) };
                    file.seek(SeekFrom::Start(start)).map_err(at)?;
                    file.read_exact(dst).map_err(at)?;
                    loaded.insert(start, end);
                }
            }
            HeaderPlan::Ready => return Ok(Some(buf)),
            HeaderPlan::Whole(_) => return Ok(None),
        }
    }
    Ok(None)
}

/// The file's first [`lightcraft_raw::PREVIEW_PREFIX`] bytes (or the whole file when it is shorter),
/// which is what every format [`lightcraft_raw::bounded_preview`] covers keeps its pointer in.
pub(super) fn read_prefix(file: &mut std::fs::File, path: &str, total: u64) -> Result<Vec<u8>, String> {
    let len = lightcraft_raw::PREVIEW_PREFIX.min(usize::try_from(total).unwrap_or(usize::MAX));
    read_prefix_at(file, path, len as u64)
}

/// The file's first `len` bytes, read from the start.
pub(super) fn read_prefix_at(file: &mut std::fs::File, path: &str, len: u64) -> Result<Vec<u8>, String> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0)).map_err(|e| format!("{path}: {e}"))?;
    crate::read_file::read_exactly(file, len).map_err(|e| format!("{path}: {e}"))
}

/// The end of a Fuji RAF's preview block, from the two big-endian u32s every RAF header carries at
/// 84 (offset) and 88 (length) — the same fields `lightcraft_raw`'s RAF reader uses, read here
/// without the rest of the file so the prefix can be made big enough first.
pub(super) fn raf_preview_extent(prefix: &[u8]) -> Option<u64> {
    if !prefix.starts_with(b"FUJIFILMCCD-RAW") {
        return None;
    }
    let u32_at = |at: usize| prefix.get(at..at + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]])).map(u64::from);
    let (offset, len) = (u32_at(84)?, u32_at(88)?);
    (offset > 0 && len > 0).then(|| offset.checked_add(len)).flatten()
}

/// The display-ready preview of a raw whose embedded JPEG was already located: the counterpart of
/// [`embedded_preview_srgb`] for [`preview_window`], which does not re-read the container.
/// `adobe_rgb`: the container declares the preview Adobe RGB ([`PreviewRead::adobe_rgb`]), applied
/// as [`decode_raw_preview`] applies it. `None` when the bytes are not a decodable image, or declare a size the raw's
/// preview can't have ([`preview_fits_raw`]: the whole-file path then judges it by the whole file).
pub(super) fn quick_image_srgb(header: &[u8], window: &[u8], adobe_rgb: bool, max_edge: usize) -> Option<lightcraft_raster::Rgba8> {
    if !preview_fits_raw(header, window) {
        return None;
    }
    // a plain sRGB camera JPEG (nearly all of them) straight to 8-bit (PERF-CULL-3: 45 MP preview
    // of an EOS R5 C fitted to 2560 px, 194 → ~110 ms); anything else takes the general decode
    let edge = u32::try_from(max_edge).unwrap_or(u32::MAX);
    if !adobe_rgb && let Ok(Some((image, orientation))) = lightcraft_codecs::decode_jpeg_srgb8_fit(window, edge, edge) {
        return Some(image.oriented(preview_orientation(header, orientation)));
    }
    let decoded = if adobe_rgb && window.starts_with(&[0xff, 0xd8]) {
        lightcraft_codecs::decode_jpeg_with_fallback(window, fit_box(max_edge), lightcraft_codecs::NamedSpace::AdobeRgb)
    } else {
        lightcraft_codecs::decode(window, fit_box(max_edge))
    };
    let mut d = decoded.ok()?;
    if d.image.width.max(d.image.height) > max_edge {
        d.image = fit(&d.image, max_edge, max_edge, Filter::Box);
        d.alpha = None;
    }
    // The JPEG's own EXIF orientation, else the raw's (from its header), as the whole-file path does
    Some(d.to_srgb8().oriented(preview_orientation(header, d.orientation)))
}

/// The filesystem-backed [`PairLoader`]: the file is read and decoded once, and developed as usual and from the photo's
/// denoised picture. It holds two pictures at once, so it counts for more at the memory gate than a plain load.
pub fn fs_pair_loader() -> PairLoader {
    Arc::new(|path: &str, max_edge: usize, spec: &DenoiseSpec, with: RawDecode<'_>| {
        let len = std::fs::metadata(path).map(|m| m.len() as usize).unwrap_or(0);
        let weight = len * if max_edge <= crate::media::SourceLevel::Thumb.max_edge() { 4 } else { 10 };
        let gate = crate::memory::work_gate();
        let _permit = if crate::memory::is_background() { gate.acquire(weight) } else { gate.acquire_urgent(weight) };
        let bytes = crate::read_file::read_regular(path, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?;
        let r = load_vec_pair(bytes, max_edge, spec, with);
        crate::memory::release();
        r
    })
}

/// Working memory (bytes) of loading `bytes` for a source of at most `max_edge` pixels: at least its size times a
/// rule of thumb for compressed images; for a picture file, what its decode passes through for the pixels its header
/// declares (a 3 MB JPEG may be 268 MP: 15 bytes a pixel decoded whole, a progressive JPEG's coefficients when it is
/// scaled while decoded); for a raw, what its decode allocates — the samples (16 bits each), some tiles in flight, and
/// unless the load bins the mosaic ([`bin_factor`]) the full-size normalised and RGB float images. `half`: the picture is
/// loaded in half floats ([`load_vec_compact`]); a picture file is then decoded straight to them.
pub(super) fn load_weight(bytes: &[u8], max_edge: usize, half: bool) -> usize {
    let factor = if max_edge <= crate::media::SourceLevel::Thumb.max_edge() { 3 } else { 6 };
    let by_size = bytes.len().saturating_mul(factor);
    let Ok(info) = lightcraft_raw::probe_info(bytes) else {
        let Ok(h) = lightcraft_codecs::read_header(bytes) else { return by_size };
        let px = (h.width as usize).saturating_mul(h.height as usize);
        let long = h.width.max(h.height).max(1) as usize;
        if max_edge >= long {
            // the decoder's samples and the float picture, or the picture and its copy turned upright (in half floats:
            // 8-bit samples and the picture, 9 bytes a pixel, or the picture turned, 12)
            return by_size.max(px.saturating_mul(if half { 12 } else { 24 }));
        }
        let fitted = ((px as f64) * (max_edge as f64 / long as f64).powi(2)).ceil() as usize;
        let pass = if h.format == lightcraft_codecs::Format::Jpeg {
            // scaled in the DCT domain to at most twice the box a side (15 bytes a pixel), a progressive file's
            // coefficients for the whole picture
            px.saturating_mul(3).saturating_add(fitted.saturating_mul(60))
        } else {
            px.saturating_mul(15).saturating_add(fitted.saturating_mul(12))
        };
        return by_size.max(pass);
    };
    let px = info.width.saturating_mul(info.height);
    if let Some(k) = stream_bin_factor(&info, max_edge) {
        // binned while decoding: block sums (18 bytes per block) and the tiles in flight, never the samples
        let (w, h) = info.developed_size();
        return by_size.max((w / k).saturating_mul(h / k).saturating_mul(18).saturating_add(160 << 20));
    }
    let binned = max_edge.saturating_mul(9) <= info.width.max(info.height).saturating_mul(5);
    let develop = if binned { 0 } else { px.saturating_mul(info.cpp * 4 + 12) };
    by_size.max(px.saturating_mul(info.cpp * 2).saturating_add(develop).saturating_add(64 << 20))
}

/// Filesystem-backed hooks (native). On the web the host installs bytes-based hooks instead.
///
/// Their working memory is bounded by [`crate::memory::work_gate`]: background loads (grid
/// thumbnails, neighbour prefetch: [`crate::memory::in_background`]) and import probes wait while
/// too much is in flight, each counting what decoding its file takes ([`load_weight`]);
/// interactive loads (the loupe, exports) never wait — they are counted, so background work
/// yields to them.
pub fn fs_hooks() -> (FileLoader, FileProbe) {
    let loader: FileLoader = Arc::new(|path: &str, max_edge: usize, with: RawDecode<'_>| {
        fs_load(path, max_edge, false, |bytes| load_vec(bytes, max_edge, with), |img, info| (img, info))
    });
    let probe: FileProbe = Arc::new(|path: &str, known: &lightcraft_preview::KnownHashes| {
        if let Some(r) = probe_video_path(path, known) {
            let mut info = r?;
            let meta = std::fs::metadata(path).ok();
            info.file_modified = meta.as_ref().and_then(modified_iso);
            info.locked = meta.as_ref().is_some_and(file_locked);
            return Ok(info);
        }
        // one open, then everything from the open file: its size and modification time are not
        // round trips of their own (on a network share each of them is one)
        let file = crate::read_file::open_for_read(path).map_err(|e| format!("{path}: {e}"))?;
        let meta = file.metadata().ok();
        let len = meta.as_ref().map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX));
        let _permit = crate::memory::work_gate().acquire(len);
        let bytes = crate::read_file::read_open(file, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?;
        let mut info = probe_bytes_in(path, &bytes, known)?;
        info.file_modified = meta.as_ref().and_then(modified_iso);
        info.locked = meta.as_ref().is_some_and(file_locked);
        Ok(info)
    });
    (loader, probe)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn load_video(_: &str, _: usize, _: Option<f64>, _: Option<lightcraft_color::log::LogProfile>) -> Result<(Rgb32f, SourceInfo), String> {
    Err("video clips need their file on disk".to_string())
}

#[cfg(target_arch = "wasm32")]
fn probe_video_path(_: &str, _: &lightcraft_preview::KnownHashes) -> Option<Result<crate::media::ProbeInfo, String>> {
    None
}

/// What decoding one clip picture counts against the memory gate: the decoder's reference pictures at 4K, and a margin.
const VIDEO_WEIGHT: usize = 192 << 20;

/// The filesystem [`ReducedLoader`]: [`load_vec_reduced`] of the file, gated like [`fs_hooks`]' loader.
pub fn fs_reduced_loader() -> ReducedLoader {
    Arc::new(|path: &str, max_edge: usize, with: RawDecode<'_>| {
        fs_load(path, max_edge, false, |bytes| load_vec_reduced(bytes, max_edge, with), |img, info| (img, info, false))
    })
}

/// The filesystem [`CompactLoader`]: [`load_vec_compact`] of the file, gated like [`fs_hooks`]' loader.
pub fn fs_compact_loader() -> CompactLoader {
    Arc::new(|path: &str, with: RawDecode<'_>| {
        fs_load(path, usize::MAX, true, |bytes| load_vec_compact(bytes, with), |img, info| (SourcePixels::from(img).compact(), info))
    })
}

/// Read `path` and `load` it, waiting on [`crate::memory::work_gate`] as [`fs_hooks`] explains. A clip is never read
/// whole: its poster frame is decoded from the file in place (a frame's worth of memory), and `from_video` makes
/// that picture what `load` would have given.
fn fs_load<T>(
    path: &str,
    max_edge: usize,
    half: bool,
    load: impl FnOnce(Vec<u8>) -> Result<T, String>,
    from_video: impl FnOnce(Rgb32f, SourceInfo) -> T,
) -> Result<T, String> {
    let (path, time, log) = split_clip_path(path);
    let gate = crate::memory::work_gate();
    let hold = |weight| if crate::memory::is_background() { gate.acquire(weight) } else { gate.acquire_urgent(weight) };
    if head_of(path).is_some_and(|h| lightcraft_video::is_video(&h)) {
        let _permit = hold(VIDEO_WEIGHT);
        let r = load_video(path, max_edge, time, log);
        crate::memory::release();
        return r.map(|(img, info)| from_video(img, info));
    }
    let len = std::fs::metadata(path).map(|m| usize::try_from(m.len()).unwrap_or(usize::MAX)).unwrap_or(0);
    // the file is read while counted at its size; the decode is then counted at what it needs, which the
    // header tells (a JPEG XL ProRAW is 4 MB on disk and 70 MB of samples) — never holding one share while
    // waiting for another, which could deadlock two loads
    let bytes = {
        let _read = hold(len);
        crate::read_file::read_regular(path, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?
    };
    let _permit = hold(load_weight(&bytes, max_edge, half));
    let r = load(bytes);
    // the file, the samples and the intermediate images are gone: give their pages back
    crate::memory::release();
    r
}

/// The modification time in `meta` as ISO 8601 (see [`ProbeInfo::file_modified`]); `None` when the
/// filesystem doesn't say or the time is before 1970. In the host's time zone, like every date the
/// catalog stores: this is the capture date of a file that carries none of its own.
fn modified_iso(meta: &std::fs::Metadata) -> Option<String> {
    let t = meta.modified().ok()?;
    let secs = i64::try_from(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs()).ok()?;
    Some(crate::import::local_civil(secs))
}

/// Whether a file with metadata `meta` has the Read-Only attribute (cameras set it on the files they protect; cards keep
/// it, and copies of the file keep it as well).
fn file_locked(meta: &std::fs::Metadata) -> bool {
    meta.permissions().readonly()
}

/// Whether the process runs in the macOS App Sandbox (it names its container in the environment).
#[cfg(target_os = "macos")]
fn sandboxed() -> bool {
    std::env::var_os("APP_SANDBOX_CONTAINER_ID").is_some()
}

impl crate::Session {
    /// Install the filesystem file hooks (desktop, CLI, MCP headless), and on macOS the Apple Photos
    /// runner ([`crate::apple_photos::osascript`]; installed, not run).
    pub fn with_fs(mut self) -> Self {
        let (l, p) = fs_hooks();
        self.media.file_loader = Some(l);
        self.media.compact_loader = Some(fs_compact_loader());
        self.media.reduced_loader = Some(fs_reduced_loader());
        self.media.file_probe = Some(p);
        self.media.preview_loader = Some(fs_preview_loader());
        self.media.denoise.loader = Some(fs_pair_loader());
        // (not in a sandboxed app, the Mac App Store's: macOS gives it no Apple Events to Photos, so the runner would only
        // fail after the Automation prompt that can't be answered; the app adds to Photos itself, or has no such button)
        #[cfg(target_os = "macos")]
        {
            if !sandboxed() {
                self.apple_photos = Some(crate::apple_photos::osascript());
            }
        }
        self
    }
}
