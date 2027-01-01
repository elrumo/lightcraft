use super::batch::run_batch;
use super::encoding::{encode_gain_map_with_quality, encode_rendered_with_quality, export_metadata, removes_location};
use super::options::{DestinationMode, ExportFormat};
use super::params::apple_photos_unsupported;
use super::place::Placer;
use super::{ExportOptions, Metadata, OutputDepth, OutputSpace, Rgba8};

/// One exported file.
pub struct Exported {
    pub file_name: String,
    pub bytes: Vec<u8>,
    pub width: usize,
    pub height: usize,
    /// Files written next to it, named like it with another extension: `(extension, bytes)` (the
    /// XMP sidecar of an `Original` export).
    pub sidecars: Vec<(&'static str, Vec<u8>)>,
    /// Set when the render was tried on the GPU and fell back to the CPU: why (see
    /// `docs/gpu-pipeline.md`). The file holds the CPU render either way.
    pub gpu_fallback: Option<String>,
    /// Set when the location was taken out of this export only because the saved locations aren't
    /// all known (which are private can't be told): why. A location removed by the options or by a
    /// private location it is inside is not reported.
    pub location_removed: Option<String>,
    /// The JPEG quality a file-size limit (`limitKb`) settled on: found by a search up to the requested
    /// quality for the highest whose file fits. The search assumes the size grows with the quality, so
    /// the result can be slightly below the true highest. None without a limit.
    pub limit_quality: Option<u8>,
}

/// What rendering photo `p` at `w × h` needs in memory on this device: its source (the whole sensor, or fewer pixels when
/// a DNG or a mosaic raw too big for the device is read smaller, [`crate::media::export_binned_edge`]) and the output;
/// with `bands`, the least of that and what rendering it in bands needs ([`crate::media::RenderJob::run_banded`]).
fn export_need_of(session: &crate::Session, p: &lightcraft_catalog::Photo, w: usize, h: usize, bands: bool) -> usize {
    let (long, out_px) = (w.max(h), w.saturating_mul(h));
    let source_px = crate::media::export_source_pixels(p, long);
    let mut need = crate::memory::export_need(source_px, out_px);
    if let Some(edge) = crate::media::export_binned_edge(session, p, long, out_px) {
        need = need.min(crate::media::export_binned_need(p, edge, out_px));
    }
    if bands {
        need = need.min(crate::memory::export_need_banded(source_px, out_px, crate::media::band_pixels(w, h)));
    }
    need
}

/// Output size of photo `p` under `o` (its cropped full size when `o.resize` is `None`).
pub fn output_size(p: &lightcraft_catalog::Photo, o: &ExportOptions) -> (usize, usize) {
    let (w, h) = lightcraft_pipeline::native_output_size(p.width.max(1) as usize, p.height.max(1) as usize, &p.develop);
    // whole pixels first: a crop's float noise (5999.999… for 6000) must not decide a half-pixel tie
    let (w, h) = (w.round().max(1.0), h.round().max(1.0));
    match &o.resize {
        Some(r) => r.apply(w, h),
        None => (w as usize, h as usize),
    }
}

/// Render photo `id` at the requested size and encode it (or copy / convert its original for
/// [`ExportFormat::Original`] / [`ExportFormat::Dng`]).
pub fn export_photo(session: &mut crate::Session, id: lightcraft_catalog::PhotoId, o: &ExportOptions, seq: usize) -> Result<Exported, String> {
    prepare_export(session, id, o, seq)?.run()
}

/// One photo's export, set up from the session ([`prepare_export`]). [`PreparedExport::run`] does
/// the heavy part (read, decode, render, encode) without the session, so it can run on another
/// thread.
pub struct PreparedExport {
    pub photo: lightcraft_catalog::PhotoId,
    pub file_name: String,
    /// The folder of the photo's original on disk ([`DestinationMode::SameAsOriginal`]); `None`
    /// for a demo photo or one in the browser's storage.
    pub source_dir: Option<String>,
    /// Relative folder prepared for this photo. Unknown tokens stay as typed.
    pub subfolder: String,
    work: Work,
    /// The library's originals, which [`run_batch`] never writes over (shared by a batch).
    pub(super) guard: std::sync::Arc<crate::originals::OriginalGuard>,
    /// Estimated working memory of [`Self::run`] (bytes), held from [`crate::memory::export_gate`]
    /// while it runs beside other photos of a batch.
    pub(super) weight: usize,
}

struct RenderWork {
    job: crate::media::RenderJob,
    /// The HDR rendition of a gain map JPEG (`job` renders its SDR base).
    hdr_job: Option<crate::media::RenderJob>,
    meta: Option<Metadata>,
    opts: ExportOptions,
    /// The size [`output_size`] gives, which a host's picture must match.
    size: (usize, usize),
    /// The picture a host drew in place of `job`'s ([`PreparedExport::with_host_pixels`]).
    host: Option<HostPixels>,
    /// The finished file a host wrote in place of the whole render and encode ([`PreparedExport::with_host_file`]).
    host_file: Option<HostFile>,
    /// `job` is rendered in bands of rows ([`crate::media::RenderJob::run_banded`]): the whole picture would not fit this
    /// device's memory.
    banded: bool,
    /// For a photo a host draws: what this device's own render of it is refused with (an unhosted photo is refused it before
    /// the export runs), so a picture that does not come fails the photo instead of a render past what the device allows.
    refused: Option<String>,
    /// The export's cancel flag ([`PreparedExport::set_cancel`]): it ends a wait for the host's picture.
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The memory this device's own render holds ([`PreparedExport::gate_weight`]).
    own_weight: usize,
    /// The location is removed because the saved locations aren't all known: why (as in [`Work::File`]).
    locations_unknown: Option<&'static str>,
}

/// The most pixels of a host's picture (it is read whole).
const HOST_PIXELS_MAX: usize = 1 << 28;

/// How long a photo's export waits for a picture promised in memory before it renders the photo itself: a host drawing a few
/// pictures at a time hands each over within seconds, so this is only for one that never answers.
pub(super) const HOST_WAIT: std::time::Duration = std::time::Duration::from_secs(300);

/// A picture a host drew for a photo: `width × height` pixels of RGBA8 (`depth` 8) or RGBA16 in native byte
/// order (`depth` 16), opaque, upright, cropped, encoded in `space` (what a render of the photo at the export's size is). `app.export`'s
/// `hostPixels` hands them over, one per photo, for a frontend with a renderer of its own; the export encodes and places them
/// exactly as it does its own render (sharpening, watermark, metadata, the profile, the name), so only the pixels come from the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostPixels {
    pub source: PixelSource,
    pub width: usize,
    pub height: usize,
    /// 8 or 16 bits a channel.
    pub depth: u8,
    pub space: OutputSpace,
}

/// Where a host's picture comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PixelSource {
    /// A file the host wrote before the export ran.
    File(String),
    /// Memory, under this key, while the export runs ([`super::host_pictures`]): the host draws the pictures as the batch goes on,
    /// and the photo's export waits for its own.
    Memory(String),
}

impl HostPixels {
    /// The picture as a render. `Ok(None)` when the export renders the photo itself: the file is gone, empty, too big or not
    /// `width × height × 4` (8 bit) or `× 8` (16 bit) bytes, or the host does not draw it after all (or never said, [`HOST_WAIT`]).
    /// An error when the host says the photo cannot be exported, or `cancel` was set while this waited for the picture.
    fn read(&self, cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<Option<lightcraft_pipeline::Rendered>, String> {
        let per_pixel = match self.depth {
            8 => 4,
            16 => 8,
            _ => return Ok(None),
        };
        let Some(len) = self.width.checked_mul(self.height).filter(|n| (1..=HOST_PIXELS_MAX).contains(n)).and_then(|n| n.checked_mul(per_pixel))
        else {
            return Ok(None);
        };
        // (in groups of 4 bytes: a picture in memory is an 8 bit export's image as it is)
        let quads = match &self.source {
            PixelSource::File(path) => {
                if std::fs::metadata(path).ok().map(|m| m.len()) != u64::try_from(len).ok() {
                    return Ok(None);
                }
                match std::fs::read(path) {
                    Ok(b) => b.as_chunks::<4>().0.to_vec(),
                    Err(_) => return Ok(None),
                }
            }
            PixelSource::Memory(key) => match super::host_pictures::take(key, cancel, HOST_WAIT) {
                Some(super::HostPicture::Pixels(b)) => b,
                Some(super::HostPicture::Render) => return Ok(None),
                Some(super::HostPicture::Fail(why)) => return Err(why),
                None if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) => return Err("cancelled".into()),
                None => return Ok(None),
            },
        };
        if quads.len().saturating_mul(4) != len {
            return Ok(None);
        }
        // a photo has no transparency: whatever alpha the host wrote, the file is opaque, but for what an expanded crop
        // shows nothing of, which the host leaves empty (all zeros) and this device's own render makes the empty canvas
        let (data, deep) = if self.depth == 8 {
            let mut data = quads;
            let canvas = lightcraft_pipeline::expand::canvas(self.space);
            data.iter_mut().for_each(|p| if *p == [0; 4] { *p = canvas } else { p[3] = 255 });
            (data, None)
        } else {
            let words: Vec<[u16; 4]> = quads
                .as_flattened()
                .as_chunks::<8>()
                .0
                .iter()
                .map(|p| std::array::from_fn(|i| u16::from_ne_bytes([p[2 * i], p[2 * i + 1]])))
                .collect();
            let to8 = |v: u16| ((u32::from(v) * 255 + 32_767) / 65_535) as u8;
            let data = words.iter().map(|p| [to8(p[0]), to8(p[1]), to8(p[2]), 255]).collect();
            let samples = words.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
            (
                data,
                Some(lightcraft_pipeline::DeepImage {
                    width: self.width,
                    height: self.height,
                    space: self.space,
                    samples: lightcraft_pipeline::DeepSamples::U16(samples),
                }),
            )
        };
        let image = Rgba8 { width: self.width, height: self.height, data };
        Ok(Some(lightcraft_pipeline::Rendered { histogram: lightcraft_raster::Histogram::of_srgb8(&image), image, deep }))
    }
}

/// A finished file a host wrote for a photo, in the format of the export (`app.export`'s `hostFiles`): for a format this build has no encoder for
/// (HEIC), or a frontend that encodes with its system's encoder. The export names and places it as it does its own files; sharpening, watermark,
/// metadata and the profile are the host's to have done, and nothing is done to the bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostFile {
    pub file: String,
    pub width: usize,
    pub height: usize,
}

/// An export the sync server renders ([`crate::cloud_sync::render_on_server`]).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))] // (the web build can't make the call)
struct ServerWork {
    target: crate::cloud_sync::RenderTarget,
    request: lightcraft_catalog::sync::proto::Render,
    /// The size asked for (what the export reports).
    size: (usize, usize),
    /// How it waits when the server is busy.
    wait: crate::cloud_sync::RenderWait,
    /// As in [`RenderWork`].
    locations_unknown: Option<&'static str>,
}

/// Why the location is removed while locations.json is blocked (it couldn't be read, or a copy of
/// it couldn't be kept) and the list may be missing entries.
const LOCATIONS_UNREADABLE: &str = "the location is removed because locations.json couldn't be read or kept safe when the library opened, so which saved locations are private isn't known; make the file readable and its folder writable, then reopen the library";
/// Why the location is removed while the saved locations lost entries.
const LOCATIONS_INCOMPLETE: &str = "the location is removed because some saved locations couldn't be read, so which are private isn't known; check the saved locations on the Map view, then Keep This List (map.locations.confirm)";

enum Work {
    Render(Box<RenderWork>),
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] // (the web build can't make the call)
    Server(Box<ServerWork>),
    /// [`ExportFormat::Original`] (the file's bytes + an XMP sidecar) or [`ExportFormat::Dng`] (the
    /// raw data re-encoded as a lossless DNG with the edits in its XMP).
    File {
        path: String,
        read: Option<crate::merge::ByteReader>,
        packet: String,
        dng: Option<DngCompression>,
        /// Lossy DNG: JPEG quality and the long edge to scale to (`None`: full size).
        quality: u8,
        lossy_edge: Option<u32>,
        /// The original must not carry a location ([`removes_location`]).
        remove_location: bool,
        /// An `Original` export writes `packet` beside the file ([`ExportOptions::sidecar`]).
        sidecar: bool,
        /// It must because the saved locations aren't all known: why, and what to do (said when
        /// the original is refused, and in the result).
        locations_unknown: Option<&'static str>,
        label: String,
        size: (usize, usize),
    },
}

/// What the Export Subfolder template's `{album}` expands to: the name of the album the library
/// is showing, or `None` when it isn't showing one. [`super::clean_album_name`] cleans it before use.
fn export_album_name(session: &crate::Session) -> Option<String> {
    match session.source {
        crate::LibrarySource::Album(aid) => session.catalog.album(aid).map(|a| a.name.clone()),
        _ => None,
    }
}

/// The library isn't showing an album, and the subfolder expands to nothing without `{album}` (`{album}`,
/// `../{album}`, `{album}/{album}`), exported to a chosen folder.
/// Each of these warnings is also the UI's translation key.
pub const SUBFOLDER_NO_ALBUM_TO_FOLDER: &str = "The library isn't showing an album, so {album} in the subfolder is left empty: the files go straight into the export folder. Open the album, then export.";
/// The library isn't showing an album, and the subfolder expands to nothing without `{album}`, exported next to each
/// original.
pub const SUBFOLDER_NO_ALBUM_TO_ORIGINALS: &str = "The library isn't showing an album, so {album} in the subfolder is left empty: each file goes straight into its original photo's folder. Open the album, then export.";
/// The library isn't showing an album, and other parts of the subfolder remain without `{album}`
/// (`deliveries/{album}`).
pub const SUBFOLDER_NO_ALBUM_PART: &str = "The library isn't showing an album, so {album} in the subfolder is left empty: the rest of the subfolder still applies. Open the album, then export.";
/// The shown album's name has nothing usable in a folder name, and the subfolder expands to nothing without `{album}`,
/// exported to a chosen folder.
pub const SUBFOLDER_ALBUM_NAME_EMPTY_TO_FOLDER: &str = "The album's name has nothing that can be used in a folder name, so {album} in the subfolder is left empty: the files go straight into the export folder. Rename the album, then export.";
/// The shown album's name has nothing usable in a folder name, and the subfolder expands to nothing without `{album}`,
/// exported next to each original.
pub const SUBFOLDER_ALBUM_NAME_EMPTY_TO_ORIGINALS: &str = "The album's name has nothing that can be used in a folder name, so {album} in the subfolder is left empty: each file goes straight into its original photo's folder. Rename the album, then export.";
/// The shown album's name has nothing usable in a folder name, and other parts of the subfolder remain.
pub const SUBFOLDER_ALBUM_NAME_EMPTY_PART: &str = "The album's name has nothing that can be used in a folder name, so {album} in the subfolder is left empty: the rest of the subfolder still applies. Rename the album, then export.";
/// Every warning [`subfolder_album_warning`] can give: the UI's translation keys, and what the Export dialog sizes
/// the warning's row for.
pub const SUBFOLDER_ALBUM_WARNINGS: &[&str] = &[
    SUBFOLDER_NO_ALBUM_TO_FOLDER,
    SUBFOLDER_NO_ALBUM_TO_ORIGINALS,
    SUBFOLDER_NO_ALBUM_PART,
    SUBFOLDER_ALBUM_NAME_EMPTY_TO_FOLDER,
    SUBFOLDER_ALBUM_NAME_EMPTY_TO_ORIGINALS,
    SUBFOLDER_ALBUM_NAME_EMPTY_PART,
];

/// Why `{album}` in `o.subfolder` expands to nothing, and where the files go then; `None` when the template has no
/// `{album}` or it expands to a name.
///
/// `{album}` is empty when the library isn't showing an album, or when the shown album's name is cleaned
/// ([`super::place::clean_album_name`], as the export does) to nothing, such as a name of only dots. The warning
/// says whether the whole subfolder is then empty, so the files go straight into the export folder (or, with
/// [`DestinationMode::SameAsOriginal`], each into its original's folder), or other parts of it remain.
///
/// `to` and `photos` (how many photos are exported) say where it goes: one photo to an exact file path ignores the
/// subfolder, so there is nothing to warn about. `None` for `to` means a folder export (the dialog).
pub fn subfolder_album_warning(session: &crate::Session, o: &ExportOptions, to: Option<&Destination>, photos: usize) -> Option<String> {
    let selection = &session.selection;
    let ids = if selection.ids.is_empty() { selection.active.as_slice() } else { &selection.ids };
    album_warning(session, o, to, photos, ids)
}

/// As [`subfolder_album_warning`], using the photos requested by the command, which may
/// differ from the selection shown in the dialog.
pub fn subfolder_album_warning_for(
    session: &crate::Session,
    o: &ExportOptions,
    to: &Destination,
    ids: &[lightcraft_catalog::PhotoId],
) -> Option<String> {
    album_warning(session, o, Some(to), ids.len(), ids)
}

fn album_warning(
    session: &crate::Session,
    o: &ExportOptions,
    to: Option<&Destination>,
    photos: usize,
    ids: &[lightcraft_catalog::PhotoId],
) -> Option<String> {
    use super::params::{FolderPart, subfolder_parts};

    let mut uses_album = false;
    let mut per_photo = false;
    for part in subfolder_parts(&o.subfolder) {
        if let FolderPart::Token(tag) = part {
            match tag[1..tag.len() - 1].trim().to_ascii_lowercase().as_str() {
                "album" => uses_album = true,
                "date" | "hour" => {}
                _ => per_photo = true,
            }
        }
    }
    if !uses_album {
        return None;
    }
    let album = export_album_name(session);
    if album.as_deref().is_some_and(|a| !super::place::clean_album_name(a).is_empty()) {
        return None;
    }
    // the same condition under which `Placer::place` skips the subfolder
    if photos == 1 && to.is_some_and(|d| d.exact.is_some()) {
        return None;
    }
    // Only say that every file goes to the root if no photo has another folder.
    // For a batch-only template, one expansion suffices even on a large selection.
    let now = super::place::local_now();
    let mut targets = ids.iter().filter_map(|id| session.catalog.photo(*id)).enumerate();
    let goes_to_root = match targets.next() {
        None => o.expand_subfolder_for(&craft_naming::NameInput::default(), 1, None, now).is_empty(),
        Some((_, first)) => {
            o.subfolder_for(first, 1, None, now).is_empty() && (!per_photo || targets.all(|(i, p)| o.subfolder_for(p, i + 1, None, now).is_empty()))
        }
    };
    let own_folders = o.destination_mode == DestinationMode::SameAsOriginal;
    let w = match (album.is_some(), goes_to_root, own_folders) {
        (false, true, false) => SUBFOLDER_NO_ALBUM_TO_FOLDER,
        (false, true, true) => SUBFOLDER_NO_ALBUM_TO_ORIGINALS,
        (false, false, _) => SUBFOLDER_NO_ALBUM_PART,
        (true, true, false) => SUBFOLDER_ALBUM_NAME_EMPTY_TO_FOLDER,
        (true, true, true) => SUBFOLDER_ALBUM_NAME_EMPTY_TO_ORIGINALS,
        (true, false, _) => SUBFOLDER_ALBUM_NAME_EMPTY_PART,
    };
    Some(w.to_string())
}

/// Set up the export of photo `id` at 1-based position `seq` of a batch. (For a whole batch use
/// [`prepare_batch`]: it looks at the library's originals once.)
pub fn prepare_export(
    session: &mut crate::Session,
    id: lightcraft_catalog::PhotoId,
    o: &ExportOptions,
    seq: usize,
) -> Result<PreparedExport, String> {
    let guard = std::sync::Arc::new(session.original_guard());
    let album_name = export_album_name(session);
    prepare_guarded(session, id, o, seq, guard, false, (None, album_name.as_deref()))
}

/// [`prepare_export`] for each of `ids` in order (`{seq}` = position, from 1).
pub fn prepare_batch(session: &mut crate::Session, ids: &[lightcraft_catalog::PhotoId], o: &ExportOptions) -> Result<Vec<PreparedExport>, String> {
    prepare_batch_hosted(session, ids, o, &[])
}

/// [`prepare_batch`] for a frontend that draws the pictures of `hosted` itself (`hostPixels`, `hostFiles`): the export only encodes and places those, so
/// they are not refused, nor sent to the sync server, for the memory this device's own render of them would take (a frontend's renderer can need far
/// less: a native one's Lens Blur holds about a quarter of the bytes a pixel). A hosted photo whose picture the export cannot use after all
/// ([`PreparedExport::is_hosted`] is false once it is offered) must go through [`prepare_export`] again before it is run, which applies the check.
pub fn prepare_batch_hosted(
    session: &mut crate::Session,
    ids: &[lightcraft_catalog::PhotoId],
    o: &ExportOptions,
    hosted: &[lightcraft_catalog::PhotoId],
) -> Result<Vec<PreparedExport>, String> {
    let guard = std::sync::Arc::new(session.original_guard());
    // the whole batch goes to one dated folder: the time is read once
    let now = super::place::local_now();
    let album_name = export_album_name(session);
    ids.iter()
        .enumerate()
        .map(|(i, id)| prepare_guarded(session, *id, o, i + 1, guard.clone(), hosted.contains(id), (now, album_name.as_deref())))
        .collect()
}

fn prepare_guarded(
    session: &mut crate::Session,
    id: lightcraft_catalog::PhotoId,
    o: &ExportOptions,
    seq: usize,
    guard: std::sync::Arc<crate::originals::OriginalGuard>,
    hosted: bool,
    // what the subfolder is named from: the batch's time (`None`: now) and the album exported from
    (now, album): (Option<chrono::NaiveDateTime>, Option<&str>),
) -> Result<PreparedExport, String> {
    let p = session.catalog.photo(id).ok_or("no such photo")?;
    // (a rendered file of a photo whose look's table is not on this device would be written without the look)
    if o.format.is_rendered() {
        session.look_here(p).map_err(|e| e.to_string())?;
    }
    let file_name = o.file_name_for(p, seq);
    let source_dir = original_folder(p);
    let subfolder = o.subfolder_for(p, seq, album, now);
    // HDR output only for photos edited in HDR; the rest of the batch exports as usual
    let sdr_opts;
    let o = if o.hdr && !p.develop.hdr.enabled {
        sdr_opts = ExportOptions { hdr: false, ..o.clone() };
        &sdr_opts
    } else {
        o
    };
    // a photo inside a private saved location is exported without its location, as if "Remove
    // location info" were on for it (LRC-MAP-LOCATIONS, from PR #906); every photo with a position
    // is, while the saved locations may be missing some (which locations are private isn't known;
    // a photo without a position is inside none of them either way). A locations.json that could be
    // read whole but not set aside is blocked, yet loses no location: only an incomplete list counts.
    let private_opts;
    let unknown = session.map.locations.is_incomplete() && lightcraft_catalog::rules::valid_gps(p.meta.gps).is_some();
    // a blocked file can't be kept as it is (map.locations.confirm refuses it): it is read again on reopening
    let locations_unknown =
        (!o.remove_location && unknown).then_some(if session.locations_writable().is_err() { LOCATIONS_UNREADABLE } else { LOCATIONS_INCOMPLETE });
    let o = if !o.remove_location && (unknown || session.map.locations.private_at(p.meta.gps).is_some()) {
        private_opts = ExportOptions { remove_location: true, ..o.clone() };
        &private_opts
    } else {
        o
    };
    let (full_px, long) = ((p.width as usize).saturating_mul(p.height as usize), p.width.max(p.height) as usize);
    let (work, weight) = if o.format.is_rendered() {
        let (w, h) = output_size(p, o);
        let mut opts = o.clone();
        if let Some(wm) = &mut opts.watermark {
            wm.expand_text(p, opts.rights.as_deref());
        }
        // what this render needs against what this device may use: over it, the sync server renders (or says why not)
        let bands_ok = crate::media::bandable_at(&p.develop, o.effective_depth());
        let whole = export_need_of(session, p, w, h, false);
        let need = if bands_ok { export_need_of(session, p, w, h, true) } else { whole };
        // (a picture a frontend draws is only encoded here: see `prepare_batch_hosted`)
        let over = session.export_limit().is_some_and(|limit| need > limit);
        let too_big = !hosted && over;
        // (a picture that does not fit whole but does in bands is rendered in bands)
        let banded = bands_ok && !too_big && session.export_limit().is_some_and(|limit| whole > limit);
        // the largest long edge this render fits at, for the refusals below: a frontend offers to export at it ("export at N px or less", card #672)
        let fitting_edge = if over { session.export_limit().and_then(|limit| largest_fitting_edge(session, p, w, h, limit, bands_ok)) } else { None };
        if o.on_server || too_big {
            let Some(target) = session.sync_render_target(p) else {
                return Err(if o.on_server {
                    format!("{}: the sync server has no original of this photo to render (sign in, and let it upload)", p.file_name)
                } else if let Some(edge) = fitting_edge {
                    format!(
                        "{}: a {w} × {h} export needs about {} MB, more than this device can allow. Export at {edge} px or less on the long edge, or sign in to a sync server that has the original and it renders there",
                        p.file_name,
                        need >> 20
                    )
                } else {
                    // (even a tiny export would not fit: the photo's own size is what costs)
                    format!(
                        "{}: a {} MP photo needs about {} MB to export, more than this device can allow at any size. Sign in to a sync server that has the original and it renders there",
                        p.file_name,
                        full_px / 1_000_000,
                        need >> 20
                    )
                });
            };
            let settings = serde_json::to_value(&*p.develop).map_err(|e| e.to_string())?;
            let request =
                lightcraft_catalog::sync::proto::Render { hash: target.hash.clone(), name: p.file_name.clone(), settings, export: opts.to_json() };
            // (here: the file it downloads)
            let weight = w.saturating_mul(h).saturating_mul(4);
            return Ok(PreparedExport {
                photo: id,
                file_name,
                source_dir,
                work: Work::Server(Box::new(ServerWork {
                    target,
                    request,
                    size: (w, h),
                    wait: crate::cloud_sync::RenderWait::new(session.activity.clone()),
                    locations_unknown,
                })),
                subfolder,
                guard,
                weight,
            });
        }
        // a browser that doesn't hold the original renders from the photo's preview, up to the preview's size
        if let (Some(store), lightcraft_catalog::Source::File { path }) = (&session.sync_store, &p.source)
            && let Some(hash) = lightcraft_catalog::sync::hash_of_path(path)
            && !store.originals.contains(hash)
            && w.max(h) > crate::media::SourceLevel::Preview.max_edge()
        {
            return Err(format!(
                "{}: this browser has only a preview of it. Choose Photo > Download Originals first, or export at {} px or smaller",
                p.file_name,
                crate::media::SourceLevel::Preview.max_edge()
            ));
        }
        let (nw, nh) = lightcraft_pipeline::native_output_size(p.width.max(1) as usize, p.height.max(1) as usize, &p.develop);
        let native_px = (nw.round().max(1.0) * nh.round().max(1.0)) as usize;
        let label = p.file_name.clone();
        let meta = export_metadata(p, &session.catalog, o);
        // (a gain map JPEG, or a TIFF of a photo edited in HDR with its gain map beside it: `gainMapSidecar`)
        let gain_map = (o.hdr_output() && o.format == ExportFormat::Jpeg)
            || (o.gain_map_sidecar && o.format == ExportFormat::Tiff && !o.hdr_output() && p.develop.hdr.enabled);
        // an export is drawn at its exact size, under a key of its own (never a cached picture of another size)
        let mut job = session.export_job(id, w, h, o.effective_space(), o.effective_depth())?;
        job.request.exact_size = true;
        job.key ^= 0x86e2_fadc_0917_b435;
        let own_weight = if banded { need } else { render_weight(full_px, long, job.level, w.saturating_mul(h)) };
        // (a hosted picture weighs what its encode holds: the picture at up to 8 bytes a pixel and as much again for the encoder)
        let weight = if hosted { w.saturating_mul(h).saturating_mul(16) } else { own_weight };
        // what this device's own render of the photo is refused with: an unhosted photo here, a hosted one if its picture does not come
        let refused =
            too_big_for_memory((w, h), native_px, own_weight, crate::memory::total_ram()).map(|why| format!("{label}: {why}")).or_else(|| {
                over.then(|| {
                    let why = format!(
                        "{label}: a {w} × {h} export needs about {} MB, more than this device can allow, and the app did not draw it",
                        need >> 20
                    );
                    match fitting_edge {
                        Some(edge) => format!("{why}. Export at {edge} px or less on the long edge"),
                        None => why,
                    }
                })
            });
        if !hosted && let Some(why) = refused {
            return Err(why);
        }
        let hdr_job = if gain_map {
            let mut hdr = session.export_job(id, w, h, o.effective_space(), OutputDepth::F32Hdr)?;
            hdr.request.exact_size = true;
            hdr.key ^= 0x86e2_fadc_0917_b435;
            Some(hdr)
        } else {
            None
        };
        (
            Work::Render(Box::new(RenderWork {
                job,
                hdr_job,
                meta,
                opts,
                size: (w, h),
                host: None,
                host_file: None,
                banded,
                refused,
                cancel: None,
                own_weight,
                locations_unknown,
            })),
            weight,
        )
    } else {
        let lightcraft_catalog::Source::File { path } = &p.source else {
            return Err(format!("{} is a generated demo photo: it has no original file to export", p.file_name));
        };
        let dng = (o.format == ExportFormat::Dng).then_some(o.dng_compression);
        // the file's bytes; a DNG also decodes the raw data (16-bit samples) and writes it again
        let weight = (p.file_size as usize).saturating_add(if dng.is_some() { full_px.saturating_mul(6) } else { 0 });
        let work = Work::File {
            path: path.clone(),
            read: session.media.file_bytes.clone(),
            packet: crate::sidecar::with_look(
                crate::sidecar::sidecar_packet_with(p, &session.catalog, removes_location(p, &session.catalog, o), o.rights.as_deref(), o.metadata),
                crate::profile_refs::sidecar_look(&p.develop, &session.lut_profiles).as_ref(),
            ),
            dng,
            quality: o.quality,
            lossy_edge: o.resize.is_some().then(|| {
                let (w, h) = output_size(p, o);
                u32::try_from(w.max(h)).unwrap_or(u32::MAX)
            }),
            remove_location: removes_location(p, &session.catalog, o),
            sidecar: o.sidecar,
            locations_unknown,
            label: p.file_name.clone(),
            size: (p.width as usize, p.height as usize),
        };
        (work, weight)
    };
    Ok(PreparedExport { photo: id, file_name, source_dir, subfolder, work, guard, weight })
}

/// The folder a photo's original is in, for [`DestinationMode::SameAsOriginal`]: that of the file the person keeps, not of the DNG a
/// raw was developed into in the library's `Derived` folder ([`lightcraft_catalog::Photo::kept_path`]). None for a demo
/// photo, and on the web, where an original lives in the browser's storage, not in a folder.
fn original_folder(p: &lightcraft_catalog::Photo) -> Option<String> {
    if cfg!(target_arch = "wasm32") {
        return None;
    }
    let path = p.kept_path()?;
    let dir = std::path::Path::new(path).parent()?.to_string_lossy().to_string();
    (!dir.is_empty()).then_some(dir)
}

/// The largest long edge an export of `w × h` of photo `p` can have on this device and still fit `limit` (`None`: not even
/// a tiny one does). The need grows with the size, so this bisects; it is only asked for an export that does not fit.
fn largest_fitting_edge(session: &crate::Session, p: &lightcraft_catalog::Photo, w: usize, h: usize, limit: usize, bands: bool) -> Option<usize> {
    let long = w.max(h).max(1);
    let fits = |edge: usize| {
        let s = edge as f64 / long as f64;
        let (ew, eh) = (((w as f64) * s).round().max(1.0) as usize, ((h as f64) * s).round().max(1.0) as usize);
        export_need_of(session, p, ew, eh, bands) <= limit
    };
    // (`lo`: the largest edge known to fit, 0 before any; `hi`: the requested edge, which does not)
    let (mut lo, mut hi) = (0usize, long);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo > 0).then_some(lo)
}

/// Why an export of `out` pixels (`w`, `h`), from a photo of `native_px` pixels at its own size,
/// can't be made on a computer with `ram` bytes, given its working memory `weight`: an export
/// enlarged past the photo's size that needs more memory than the computer has would fail to
/// allocate, which ends the process rather than the export. Full-size and smaller exports, and
/// computers whose memory isn't known, are never refused.
pub(super) fn too_big_for_memory(out: (usize, usize), native_px: usize, weight: usize, ram: Option<usize>) -> Option<String> {
    let ram = ram?;
    if out.0.saturating_mul(out.1) <= native_px || weight <= ram {
        return None;
    }
    let gb = |b: usize| b as f64 / (1u64 << 30) as f64;
    Some(format!(
        "exporting at {} × {} needs about {:.0} GB of memory, more than this computer has ({:.0} GB); choose a smaller size",
        out.0,
        out.1,
        gb(weight).ceil(),
        gb(ram)
    ))
}

/// Working memory of rendering a photo of `full_px` pixels (long edge `long`) from source level
/// `level` into `out_px` output pixels: the decoded source (linear RGB f32, 12 B/px) plus the
/// pipeline's planes and the encoded output (~36 B per output pixel). Measured: a 24 MP export
/// peaks at ~1.2 GB, one at 2048 px from the 2560 px preview at ~150 MB.
pub(super) fn render_weight(full_px: usize, long: usize, level: crate::media::SourceLevel, out_px: usize) -> usize {
    let edge = level.max_edge().min(long.max(1));
    let scale = edge as f64 / long.max(1) as f64;
    let src_px = (full_px as f64 * scale * scale).min(usize::MAX as f64 / 64.0) as usize;
    src_px.saturating_mul(12).saturating_add(out_px.saturating_mul(36))
}

/// A photo of a batch as [`BatchPlacer`] needs to know it (taken with [`PreparedExport::head`]
/// before [`PreparedExport::run`] uses the export up).
#[derive(Clone)]
pub struct ItemHead {
    photo: lightcraft_catalog::PhotoId,
    name: String,
    source_dir: Option<String>,
    subfolder: String,
    guard: std::sync::Arc<crate::originals::OriginalGuard>,
}

/// A rendered export taken apart, for a host that renders it somewhere else (the browser's export
/// worker, which has no [`PreparedExport`] to run): [`encode_render_export`] makes the file from
/// what it renders.
pub struct RenderParts {
    pub job: crate::media::RenderJob,
    /// The HDR rendition of a gain map JPEG (`job` renders its SDR base).
    pub hdr_job: Option<crate::media::RenderJob>,
    pub meta: Option<Metadata>,
    pub opts: ExportOptions,
    /// What [`Exported::location_removed`] says of the file.
    pub location_removed: Option<String>,
}

/// The file [`PreparedExport::run`] makes from a photo's render `r` (and, for a gain map JPEG, the
/// HDR rendition `hdr`): the one place a rendered export is encoded, whoever rendered it.
pub fn encode_render_export(
    file_name: String,
    r: lightcraft_pipeline::Rendered,
    hdr: Option<lightcraft_pipeline::Rendered>,
    opts: &ExportOptions,
    meta: Option<&Metadata>,
) -> Result<Exported, String> {
    let (bytes, limit_quality) = match hdr {
        Some(hr) => {
            let hdr = hr.deep.ok_or("the HDR render has no float samples")?;
            encode_gain_map_with_quality(&r.image, &hdr, opts, meta)?
        }
        None => encode_rendered_with_quality(&r, opts, meta)?,
    };
    Ok(Exported {
        file_name,
        bytes,
        width: r.image.width,
        height: r.image.height,
        sidecars: Vec::new(),
        gpu_fallback: None,
        location_removed: None,
        limit_quality,
    })
}

/// Places a batch's files one photo at a time, for a host whose photos finish in their own time
/// (the browser, which has no threads: [`run_batch`] is this with the photos run in a loop). Same
/// paths, conflict policy and sidecars as [`run_batch`].
pub struct BatchPlacer<'a>(Placer<'a>);

impl<'a> BatchPlacer<'a> {
    /// `photos`: how many the batch has (an exact file name is for a single photo).
    pub fn new(
        o: &'a ExportOptions,
        to: &'a Destination,
        write: &'a mut dyn FnMut(&str, &[u8]) -> Result<(), String>,
        disk: super::Disk<'a>,
        stop_on_error: bool,
        photos: usize,
    ) -> Self {
        let mut placer = Placer::new(o, to, write, disk, stop_on_error);
        placer.single = photos == 1;
        BatchPlacer(placer)
    }

    /// Write `head`'s photo's result and record the outcome. `Err` only when it failed and
    /// `stop_on_error` is set.
    pub fn place(&mut self, head: &ItemHead, result: Result<Exported, String>) -> Result<(), String> {
        self.0.place(head.photo, head.name.clone(), head.source_dir.as_deref(), Some(&head.subfolder), &head.guard, result)
    }

    /// One JSON object per photo placed, as [`run_batch`] returns them.
    pub fn finish(self) -> Vec<serde_json::Value> {
        self.0.out
    }
}

/// Issue #2965: exports that waited their turn are checked, when they start, against `now` (the library as it is
/// then: more photos may have been catalogued while they waited) and still against the library they were
/// prepared in, which a library switch while they waited may have closed. The guard is only ever widened.
pub fn refresh_guards(items: &mut [PreparedExport], mut now: crate::originals::OriginalGuard) {
    let mut before: Vec<&std::sync::Arc<crate::originals::OriginalGuard>> = Vec::new();
    for item in items.iter() {
        if !before.iter().any(|g| std::sync::Arc::ptr_eq(g, &item.guard)) {
            before.push(&item.guard);
        }
    }
    for g in before {
        now.include(g);
    }
    let now = std::sync::Arc::new(now);
    for item in items {
        item.guard = now.clone();
    }
}

impl PreparedExport {
    /// The key of the picture a frontend promised this photo in memory (`hostPixels` `{memory}`).
    fn host_key(&self) -> Option<&str> {
        let Work::Render(w) = &self.work else { return None };
        match w.host.as_ref().map(|h| &h.source) {
            Some(PixelSource::Memory(key)) => Some(key),
            _ => None,
        }
    }

    /// A frontend promised this photo's picture in memory.
    pub(super) fn host_promised(&self) -> bool {
        self.host_key().is_some()
    }

    /// The promised picture is not coming (unless it just did): the export renders the photo itself.
    pub(super) fn give_up_host(&self) {
        if let Some(key) = self.host_key().filter(|k| !super::host_pictures::has(k)) {
            super::host_pictures::put(key, super::HostPicture::Render);
        }
    }

    /// The frontend has said what became of the picture it promised this photo in memory: running it does not wait.
    pub(super) fn host_ready(&self) -> bool {
        self.host_key().is_some_and(super::host_pictures::has)
    }

    /// The memory running this photo holds, taken from [`crate::memory::export_gate`]: a photo a frontend promised a picture for
    /// weighs its encode, and its render once the frontend has handed it back to be rendered here (card #514: those run beside
    /// the pictures still drawn, as soon as they are handed back).
    pub(super) fn gate_weight(&self) -> usize {
        match &self.work {
            Work::Render(w) if self.host_key().is_some_and(super::host_pictures::is_render) => w.own_weight.max(self.weight),
            _ => self.weight,
        }
    }

    /// Running this photo would wait for the picture a frontend promised it in memory (a stopped export waits for nothing).
    pub(super) fn host_pending(&self) -> bool {
        let Work::Render(w) = &self.work else { return false };
        self.host_key().is_some_and(|k| !super::host_pictures::has(k)) && !stopped(w.cancel.as_deref())
    }

    /// What [`BatchPlacer::place`] needs of this photo.
    pub fn head(&self) -> ItemHead {
        ItemHead {
            photo: self.photo,
            name: self.file_name.clone(),
            source_dir: self.source_dir.clone(),
            subfolder: self.subfolder.clone(),
            guard: self.guard.clone(),
        }
    }

    /// The pieces of a rendered export (not of a copied original or a DNG), cheap to take: the
    /// export itself is left as it is, to run here when the host can't render elsewhere.
    pub fn render_parts(&self) -> Option<RenderParts> {
        match &self.work {
            Work::Render(w) => Some(RenderParts {
                job: w.job.clone(),
                hdr_job: w.hdr_job.clone(),
                meta: w.meta.clone(),
                opts: w.opts.clone(),
                location_removed: w.locations_unknown.map(str::to_string),
            }),
            _ => None,
        }
    }

    /// Use `host`'s picture for this photo instead of rendering it, when it can stand in for the render: a rendered
    /// format (not HDR, not float) drawn in the colour space and at the bit depth the file is written in
    /// ([`ExportOptions::effective_space`], [`ExportOptions::effective_depth`]), at the size [`output_size`] gives (to a
    /// pixel). `false`, and the export renders the photo itself, when it cannot; the same when the file turns out unreadable
    /// as the export runs.
    pub fn with_host_pixels(&mut self, host: HostPixels) -> bool {
        let Work::Render(w) = &mut self.work else { return false };
        let o = &w.opts;
        // (a TIFF's gain map sidecar is left to the host too: it has the picture)
        let sidecar = o.format != ExportFormat::Jpeg;
        let fits = (w.hdr_job.is_none() || sidecar)
            && !o.hdr_output()
            && host.space == o.effective_space()
            && matches!((o.effective_depth(), host.depth), (OutputDepth::U8, 8) | (OutputDepth::U16, 16))
            && host.width.abs_diff(w.size.0) <= 1
            && host.height.abs_diff(w.size.1) <= 1;
        if fits {
            w.host = Some(host);
            w.hdr_job = None;
        }
        fits
    }

    /// Whether a frontend's picture or file stands in for this photo's render ([`Self::with_host_pixels`], [`Self::with_host_file`]).
    pub fn is_hosted(&self) -> bool {
        matches!(&self.work, Work::Render(w) if w.host.is_some() || w.host_file.is_some())
    }

    /// Write `host`'s file for this photo instead of rendering and encoding it, when it can stand in: a rendered format (not an HDR gain map) at the size
    /// [`output_size`] gives (to a pixel). `false`, and the export does what it would have, when it cannot (for HEIC that is an error: the export has no
    /// encoder for it).
    pub fn with_host_file(&mut self, host: HostFile) -> bool {
        let Work::Render(w) = &mut self.work else { return false };
        let fits = w.hdr_job.is_none() && host.width.abs_diff(w.size.0) <= 1 && host.height.abs_diff(w.size.1) <= 1;
        if fits {
            w.host_file = Some(host);
        }
        fits
    }

    /// The sources of this photo's render jobs, the SDR one first (tests: a source that counts its reads).
    #[cfg(test)]
    pub(super) fn render_sources(&mut self) -> Vec<&mut crate::media::SourceRef> {
        match &mut self.work {
            Work::Render(w) => std::iter::once(&mut w.job.source).chain(w.hdr_job.as_mut().map(|j| &mut j.source)).collect(),
            _ => Vec::new(),
        }
    }

    /// Let `cancel` (the export's flag) end a wait for a busy sync server, or for a host's picture.
    pub fn set_cancel(&mut self, cancel: std::sync::Arc<std::sync::atomic::AtomicBool>) {
        match &mut self.work {
            Work::Server(w) => w.wait.cancel = cancel,
            Work::Render(w) => w.cancel = Some(cancel),
            Work::File { .. } => {}
        }
    }

    /// The finished pixels for a desktop clipboard. No encoded file, sidecar or metadata
    /// leaves the renderer. Run on a worker under the same memory limit as a file export.
    /// `None` as soon as `cancel` is set, including while waiting for the memory limit. The render
    /// itself has no way to stop, so one that has begun finishes on its own thread, holding its
    /// memory until then, and its pixels are dropped.
    pub fn clipboard_image(self, cancel: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Result<Option<super::Rgba8>, String> {
        use std::sync::atomic::Ordering;
        use std::sync::mpsc::{RecvTimeoutError, channel};
        let (tx, rx) = channel();
        let flag = cancel.clone();
        std::thread::Builder::new()
            .name("lc-clipboard-render".into())
            .spawn(move || {
                let _ = tx.send(self.render_clipboard(&flag));
            })
            .map_err(|e| format!("could not start the render: {e}"))?;
        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(done) => return done,
                Err(RecvTimeoutError::Timeout) if cancel.load(Ordering::Relaxed) => return Ok(None),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err("the clipboard render stopped unexpectedly".into()),
            }
        }
    }

    fn render_clipboard(self, cancel: &std::sync::atomic::AtomicBool) -> Result<Option<super::Rgba8>, String> {
        let Work::Render(work) = self.work else { return Err("only a rendered photo can be copied".into()) };
        let RenderWork { job, opts, banded, .. } = *work;
        if opts.effective_depth() != OutputDepth::U8 || opts.effective_space() != super::OutputSpace::Srgb || opts.hdr_output() {
            return Err("the clipboard needs an 8-bit sRGB photo".into());
        }
        let Some(_held) = crate::memory::export_gate().acquire_unless(self.weight, cancel) else { return Ok(None) };
        crate::guard::catch("preparing a photo for the clipboard", || {
            let logo = opts
                .watermark
                .as_ref()
                .map(|wm| wm.image.trim())
                .filter(|path| !path.is_empty())
                .map(super::watermark::watermark_logo_checked)
                .transpose()?;
            let mut image = (if banded { job.run_banded() } else { job.run() }).rendered?.image;
            super::encoding::finish_8bit_in_place(&mut image, &opts, logo.as_deref());
            if let Some(b) = &opts.border {
                image = super::border::add_border(image, b, opts.effective_space())?;
            }
            Ok(Some(image))
        })?
    }

    pub fn run(self) -> Result<Exported, String> {
        let file_name = self.file_name;
        match self.work {
            Work::Render(w) => {
                let RenderWork { job, hdr_job, meta, opts, host, host_file, banded, refused, cancel, locations_unknown, .. } = *w;
                let location_removed = locations_unknown.map(str::to_string);
                let hosted = host.is_some() || host_file.is_some();
                // (Stop: checked between the stages, so a photo whose render or encode is under way ends at the next one, not when its file is made)
                if stopped(cancel.as_deref()) {
                    return Err(cancelled(&file_name));
                }
                if let Some(f) = &host_file {
                    match std::fs::read(&f.file) {
                        Ok(bytes) if !bytes.is_empty() => {
                            return Ok(Exported {
                                file_name,
                                bytes,
                                width: f.width,
                                height: f.height,
                                sidecars: Vec::new(),
                                gpu_fallback: None,
                                location_removed,
                                limit_quality: None,
                            });
                        }
                        _ if opts.format != ExportFormat::Heic => {}
                        _ => return Err(format!("{file_name}: the app's file for this photo is gone")),
                    }
                }
                if opts.format == ExportFormat::Heic {
                    return Err(format!(
                        "{file_name}: HEIC files are written by the Mac and iPhone apps, and this photo was not drawn by them (see the app's log)"
                    ));
                }
                match host.as_ref().map(|h| h.read(cancel.as_deref())).transpose() {
                    Ok(Some(Some(r))) => return Ok(Exported { location_removed, ..encode_render_export(file_name, r, None, &opts, meta.as_ref())? }),
                    Ok(_) => {}
                    Err(why) => return Err(format!("{file_name}: {why}")),
                }
                // (the host's picture or file did not come: the export's own render, unless this device could not make it)
                if hosted && let Some(why) = refused {
                    return Err(why);
                }
                if stopped(cancel.as_deref()) {
                    return Err(cancelled(&file_name));
                }
                // A gain map JPEG's SDR base and HDR rendition develop one load of the source, not one each: the HDR job's
                // (in floats), which the SDR base renders from too. Each job read and decoded the raw again before (#375).
                let (job, hdr_job) = match hdr_job {
                    Some(mut hj) => {
                        let source = crate::guard::catch("reading the photo", || hj.source.load_source())??;
                        let job = crate::media::RenderJob { source: crate::media::SourceRef::Loaded(Box::new(source.clone())), ..job };
                        hj.source = crate::media::SourceRef::Loaded(Box::new(source));
                        (job, Some(hj))
                    }
                    None => (job, None),
                };
                // (only the picture: the decoded source a render hands back for the cache goes now, not after the encode:
                // a 267 MP JPEG's 3 GB of floats were still held while its export was sharpened and encoded)
                let (r, gpu_fallback) = {
                    let result = if banded { job.run_banded() } else { job.run() };
                    (result.rendered, result.gpu_fallback)
                };
                let r = r?;
                if stopped(cancel.as_deref()) {
                    return Err(cancelled(&file_name));
                }
                let hdr = match hdr_job {
                    Some(hj) => Some(hj.run().rendered?),
                    None => None,
                };
                // (an AVIF or JPEG XL encode takes seconds: not started once stopped)
                if stopped(cancel.as_deref()) {
                    return Err(cancelled(&file_name));
                }
                // a TIFF with its gain map beside it (`gainMapSidecar`): the HDR JPEG of the same picture, as the gain map JPEG export writes it
                if opts.format != ExportFormat::Jpeg
                    && let Some(hr) = hdr
                {
                    let deep = hr.deep.ok_or("the HDR render has no float samples")?;
                    let jpeg = ExportOptions { format: ExportFormat::Jpeg, quality: 90, limit_kb: None, bit_depth: None, hdr: true, ..opts.clone() };
                    let (side, _) = encode_gain_map_with_quality(&r.image, &deep, &jpeg, meta.as_ref())?;
                    let e = encode_render_export(file_name, r, None, &opts, meta.as_ref())?;
                    return Ok(Exported { gpu_fallback, location_removed, sidecars: vec![("hdr.jpg", side)], ..e });
                }
                Ok(Exported { gpu_fallback, location_removed, ..encode_render_export(file_name, r, hdr, &opts, meta.as_ref())? })
            }
            #[cfg(not(target_arch = "wasm32"))]
            Work::Server(w) => {
                let bytes = crate::cloud_sync::render_on_server(&w.target, &w.request, &w.wait)?;
                Ok(Exported {
                    file_name,
                    bytes,
                    width: w.size.0,
                    height: w.size.1,
                    sidecars: Vec::new(),
                    gpu_fallback: None,
                    location_removed: w.locations_unknown.map(str::to_string),
                    limit_quality: None,
                })
            }
            #[cfg(target_arch = "wasm32")]
            Work::Server(_) => Err("rendering on the server needs the desktop or iOS app".to_string()),
            Work::File { path, read, packet, dng, quality, lossy_edge, label, size, remove_location, sidecar, locations_unknown } => {
                let bytes = match &read {
                    Some(r) => r(&path)?,
                    None => std::fs::read(&path).map_err(|e| format!("{path}: {e}"))?,
                };
                let Some(dng) = dng else {
                    // the file is copied byte for byte: refuse rather than leak a location it embeds
                    if remove_location {
                        let why = locations_unknown.map(|w| format!(" ({w})")).unwrap_or_default();
                        // a PSD or PSB whose metadata can't be read can't be shown to carry no location
                        let metadata = lightcraft_meta::try_extract(&bytes)
                            .map_err(|e| format!("{label}: can't verify location metadata in this original file{why}: {e}"))?;
                        if !bytes.starts_with(b"8BPS") {
                            let embedded = lightcraft_meta::embedded(&bytes);
                            if let Some(xmp) = embedded.xmp.as_deref() {
                                lightcraft_meta::parse_xmp(xmp).map_err(|e| {
                                    format!("{label}: can't verify location metadata in this original file{why}: malformed embedded XMP: {e}")
                                })?;
                            }
                        }
                        let embeds_place_name =
                            [metadata.sublocation.as_deref(), metadata.city.as_deref(), metadata.state.as_deref(), metadata.country.as_deref()]
                                .into_iter()
                                .flatten()
                                .any(|value| !value.trim().is_empty());
                        if metadata.gps.is_some() || embeds_place_name || lightcraft_meta::embeds_location(&bytes) {
                            let instead = if lightcraft_raw::probe(&bytes).is_some() { "JPEG, TIFF or DNG" } else { "JPEG or TIFF" };
                            return Err(format!(
                                "{label}: can't remove the location from this original file{why}: it contains GPS or place names, or its location metadata could not be fully checked; export as {instead} instead"
                            ));
                        }
                    }
                    return Ok(Exported {
                        file_name,
                        bytes,
                        width: size.0,
                        height: size.1,
                        sidecars: if sidecar { vec![("xmp", packet.into_bytes())] } else { Vec::new() },
                        gpu_fallback: None,
                        location_removed: locations_unknown.map(str::to_string),
                        limit_quality: None,
                    });
                };
                if lightcraft_raw::probe(&bytes).is_none() {
                    return Err(format!("{label}: DNG export needs a raw photo"));
                }
                let mut raw = lightcraft_raw::decode(&bytes).map_err(|e| format!("{label}: {e}"))?;
                crate::camera_preview::with_starting_colour(&mut raw, &bytes);
                drop(bytes);
                let compression = match dng {
                    DngCompression::Lossless => lightcraft_raw::DngCompression::Lj92 { tile: 256 },
                    DngCompression::Deflate => lightcraft_raw::DngCompression::Deflate { tile: 256, half: false },
                    DngCompression::Uncompressed => lightcraft_raw::DngCompression::Uncompressed,
                    DngCompression::Lossy => {
                        lightcraft_raw::DngCompression::LossyJpeg { tile: 256, quality: quality.clamp(1, 100), long_edge: lossy_edge }
                    }
                };
                let (bytes, (width, height)) = lightcraft_raw::write_dng_with_size(
                    &raw,
                    &lightcraft_raw::DngWriteOptions { xmp: Some(packet), compression, ..Default::default() },
                )
                .map_err(|e| e.to_string())?;
                Ok(Exported {
                    file_name,
                    bytes,
                    width,
                    height,
                    sidecars: Vec::new(),
                    gpu_fallback: None,
                    location_removed: locations_unknown.map(str::to_string),
                    limit_quality: None,
                })
            }
        }
    }
}

/// Whether the export's Stop was pressed (`cancel` is its flag).
fn stopped(cancel: Option<&std::sync::atomic::AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
}

/// The error of a photo Stop ended before its file was made (the batch drops it: [`CANCELLED`]).
fn cancelled(file_name: &str) -> String {
    format!("{file_name}: {CANCELLED}")
}

/// What a photo's error ends with when Stop ended it ([`super::batch`] keeps these out of the files a stopped export answers).
pub const CANCELLED: &str = "cancelled";

/// How an exported DNG stores its raw data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DngCompression {
    /// Lossless JPEG (the usual DNG compression).
    #[default]
    Lossless,
    /// Deflate (zip) tiles with prediction.
    Deflate,
    Uncompressed,
    /// Lossy DNG: demosaiced linear data as JPEG tiles at the export quality, scaled to the resize
    /// setting when there is one (Lightroom's "Use Lossy Compression").
    Lossy,
}

/// The destination of a batch: a folder (with `ExportOptions::subfolder` and the conflict policy
/// applied to each file together with its sidecars; with [`DestinationMode::SameAsOriginal`] each
/// photo's own folder instead of `dir`), or one exact file path (single photo; an ordinary file
/// already there is replaced). Either way a catalogued original (or its sidecar)
/// is never written over: see [`crate::originals`].
#[derive(Clone, Debug, Default)]
pub struct Destination {
    pub dir: String,
    pub exact: Option<String>,
}

/// What happens after an export has written its files (Lightroom's Post-Processing): nothing, or
/// adding them to Apple Photos ([`ExportOptions::add_to_photos`]). Made by
/// [`crate::Session::after_export`] before the export starts, so an export asking for something
/// this session can't do fails before writing anything; for Photos it holds the import slot
/// (a [`crate::apple_photos::Reservation`]) until the files are handed over, and frees it when
/// dropped unused (the export failed or never ran). `Send`: a background export takes it to its
/// worker.
#[derive(Default)]
pub struct AfterExport {
    #[cfg(not(target_arch = "wasm32"))]
    apple_photos: Option<crate::apple_photos::Reservation>,
}

impl AfterExport {
    /// Add the files to Apple Photos with `runner`, into `album` when it isn't blank, reserving
    /// the import slot of `imports` now. (Front ends get this from
    /// [`crate::Session::after_export`], which checks the platform first.)
    #[cfg(not(target_arch = "wasm32"))]
    pub fn apple_photos(runner: crate::apple_photos::Runner, album: &str, imports: &crate::apple_photos::Imports) -> Result<Self, String> {
        Ok(Self { apple_photos: Some(imports.reserve(runner, album)?) })
    }

    /// Nothing to do.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn is_none(&self) -> bool {
        self.apple_photos.is_none()
    }

    /// Nothing to do.
    #[cfg(target_arch = "wasm32")]
    pub fn is_none(&self) -> bool {
        true
    }

    /// Do it now for an export's per-photo results ([`run_batch`]'s: only the files written
    /// count), waiting for Photos: for a worker thread (the app's background export) or a caller
    /// without a window (MCP, lightcraft-cli). `None` when there was nothing to do, else the
    /// outcome to report as the export's `applePhotos`: the finished job (`{job, running: false,
    /// requested, album}` with `{imported, ids, warning?}`, `{error}`, or `{skipped}` when the
    /// export was cancelled or wrote nothing). Never fails the export: its files are written
    /// either way.
    pub fn run(self, files: &[serde_json::Value], cancelled: bool) -> Option<serde_json::Value> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(r) = self.apple_photos {
            return Some(r.run(files, cancelled));
        }
        let _ = (files, cancelled);
        None
    }

    /// Like [`AfterExport::run`], without waiting: Photos works on a worker thread and the
    /// outcome is the running job (`{job, running: true, requested, album}`; its result comes
    /// from `export.photosImports`, and the desktop app announces it). For a caller on the UI
    /// thread, which must not wait minutes for Photos.
    pub fn start(self, files: &[serde_json::Value]) -> Option<serde_json::Value> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(r) = self.apple_photos {
            return Some(r.start(files));
        }
        let _ = files;
        None
    }

    /// [`AfterExport::start`] where the session answers on a UI thread
    /// ([`crate::Session::apple_photos_background`]), else [`AfterExport::run`].
    pub fn finish(self, s: &crate::Session, files: &[serde_json::Value]) -> Option<serde_json::Value> {
        #[cfg(not(target_arch = "wasm32"))]
        if s.apple_photos_background {
            return self.start(files);
        }
        let _ = s;
        self.run(files, false)
    }
}

impl crate::Session {
    /// What [`Self::after_export`] refuses other than another import holding Photos, checked without reserving
    /// the import: an export that waits its turn is refused when it is asked for if it could never add to Photos,
    /// and reserves the import only when it starts (issue #2965).
    pub fn check_after_export(&self, o: &ExportOptions) -> Result<(), String> {
        if !o.add_to_photos {
            return Ok(());
        }
        if let Some(why) = apple_photos_unsupported() {
            return Err(why.into());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.apple_photos.as_ref().ok_or_else(|| crate::apple_photos::unavailable().to_string())?;
            crate::apple_photos::check_album(o.photos_album.trim())
        }
        #[cfg(target_arch = "wasm32")]
        Err("Apple Photos is only available on macOS".into())
    }

    /// What an export with `o` does after writing its files; an error, before anything is written,
    /// when it asks for Apple Photos and this platform or session has no way to reach it, or
    /// another import is reserved or running. For Photos the import slot is reserved from now on.
    pub fn after_export(&self, o: &ExportOptions) -> Result<AfterExport, String> {
        // one list of refusals for both: an export that waits its turn is refused for the same reasons
        self.check_after_export(o)?;
        if !o.add_to_photos {
            return Ok(AfterExport::default());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let runner = self.apple_photos.clone().ok_or_else(|| crate::apple_photos::unavailable().to_string())?;
            let mut after = AfterExport::apple_photos(runner, &o.photos_album, &self.apple_photos_imports)?;
            after.apple_photos = after.apple_photos.map(|r| r.shown_in(self.activity.clone()));
            Ok(after)
        }
        #[cfg(target_arch = "wasm32")]
        Err("Apple Photos is only available on macOS".into())
    }
}

/// Export `ids` in order ([`prepare_batch`] + [`run_batch`]), stopping at the first error.
pub fn export_batch(
    session: &mut crate::Session,
    ids: &[lightcraft_catalog::PhotoId],
    o: &ExportOptions,
    to: &Destination,
    write: &mut dyn FnMut(&str, &[u8]) -> Result<(), String>,
    disk: super::Disk<'_>,
) -> Result<Vec<serde_json::Value>, String> {
    let items = prepare_batch(session, ids, o)?;
    run_batch(items, o, to, write, disk, true, &mut |_, _| true)
}
