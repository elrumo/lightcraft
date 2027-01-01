//! Source proxies and render jobs.
//!
//! Sources are decoded (or generated) once per level and cached in memory LRUs: `Thumb` (≤ 512 px
//! long edge) for the grid and filmstrip, `Preview` (≤ 2560 px) for the loupe, `Full` (native
//! resolution, the last one only) for exports larger than a preview. A [`RenderJob`] is
//! self-contained and `Send`: frontends run it on a worker thread; if the source wasn't cached yet
//! the job loads it and hands it back in the [`RenderResult`] so the cache can keep it.
//!
//! Rendered thumbnails are cached too ([`lightcraft_preview::PreviewCache`]: memory LRU, plus a
//! disk cache in the library's `thumbs/` folder), keyed by the photo's content hash, the develop
//! settings hash, the size and [`RENDER_CACHE_VERSION`] — so reopening a library shows its grid
//! without decoding a single original, and an edit simply produces a new key.
//!
//! Opening a photo shows something at once ([`QuickJob`]): the loupe's last render for the current
//! settings (kept in the same cache under a size-independent "view" key), else the camera's
//! embedded JPEG for an unedited raw, else a thumbnail-level render — while the real render is
//! prepared. Grid thumbnails of unedited raws likewise start from the embedded preview.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Weak};

use lightcraft_catalog::{MediaKind, Op, Photo, PhotoId, Source};
use lightcraft_develop::DevelopSettings;
use lightcraft_pipeline::{Quality, RenderRequest, Rendered, SourceInfo, StageCache};
use lightcraft_preview::{Hash128, Hasher128, Lru, PreviewCache};
use lightcraft_raster::{Histogram, Rgb32f, Rgba8};
pub use lightcraft_raw::dcp::DcpProfile;
use serde::{Deserialize, Serialize};

mod cache;
mod clip_thumbs;
pub(crate) mod facts_store;
mod quick;
mod render;
mod session;
mod settings_hash;
mod source;
mod tone_match;

pub use cache::DenoiseIndex;
pub(crate) use cache::chosen_lens;
#[cfg(test)]
pub(crate) use cache::rendered_budget;
pub(crate) use cache::{FailedScan, FlatScan, scan_fingerprint};
pub use clip_thumbs::{ClipThumbAsk, ClipThumbDrawer, set_host_clip_drawer};
pub use quick::{QuickJob, QuickSource, clip_cover, clip_log, content_key, lens_key, source_info};
pub(crate) use quick::{decoder_key, shrink};
pub use render::{
    ONLINE_ONLY, OriginalKeys, RenderJob, RenderResult, ScreenFrame, develop, develop_hdr, develop_reporting, develop_reporting_hdr, fit_cached,
    fit_for_display,
};
pub(crate) use render::{band_pixels, bandable_at};
#[cfg(test)]
pub(crate) use session::export_source_edge;
pub(crate) use session::{FrameRead, export_binned_edge, export_binned_need, export_source_pixels};
#[cfg(test)]
use settings_hash::SETTINGS_HASH_ENTRIES;
use settings_hash::SettingsHashes;
pub(crate) use source::per_pixel;
pub use source::{
    CameraCrop, Catalogued, CompactLoader, DISK_CACHE_BYTES, DISK_CACHE_PER_PHOTO, DecodedSource, DenoiseSpec, FACE_EDGE_STEP, FileLoader, FileProbe,
    MakeProduct, PairLoader, PreviewLoader, ProbeInfo, ProxyBytes, RENDER_CACHE_VERSION, RawDecode, ReducedLoader, SourceLevel, SourceRef,
    THUMB_SIZES, ThumbAsk, Twin, default_disk_cache_bytes, face_edge, hdr_from_gain, hdr_from_sdr, thumb_bucket,
};
pub(crate) use source::{disk_cache_bytes, preview_extra_bytes};

/// Inputs to the automatic film measurement besides the preview pixels.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct NegativeFrame {
    crop: lightcraft_develop::Crop,
    orientation: lightcraft_geom::Orientation,
    neutral: bool,
    border: f64,
}

impl From<&DevelopSettings> for NegativeFrame {
    fn from(d: &DevelopSettings) -> Self {
        Self { crop: d.crop, orientation: d.orientation, neutral: d.film_negative.measure_neutral, border: d.film_negative.measure_border }
    }
}

pub struct MediaCache {
    settings_hashes: SettingsHashes,
    /// Decoded thumbnail-level sources (LRU by bytes).
    thumbs: Lru<PhotoId, DecodedSource>,
    /// Decoded previews, last use ([`lightcraft_preview::next_tick`]) and any frame that failed
    /// automatic film measurement. The failure expires with the pixels.
    previews: Vec<(PhotoId, DecodedSource, u64, Option<NegativeFrame>)>,
    /// Frames that failed automatic film measurement on a read that may not be cached (a batch, a
    /// paste), with the fingerprint of the scan read. Dropped when a preview of other pixels arrives.
    unmeasurable_scans: HashMap<PhotoId, (NegativeFrame, Hash128)>,
    /// The last full-resolution originals (exports, zoomed views; ~300 MB each at 24 MP), with
    /// their last use. Normally one; see [`Self::set_full_capacity`].
    full: Vec<(PhotoId, DecodedSource, u64)>,
    /// How many full-resolution originals to keep (LRU, at least one).
    full_capacity: usize,
    /// The photo the loupe shows ([`Self::set_on_screen`]): its original is not evicted for the budget.
    on_screen: Option<PhotoId>,
    /// How many previews to keep (LRU).
    pub preview_capacity: usize,
    /// Bytes all decoded sources and rendered previews in memory may take together (the cache
    /// share of [`crate::memory::budget`]); the least recently used entry of any of them goes first.
    budget: usize,
    pub file_loader: Option<FileLoader>,
    /// What full-size originals for 8-bit renders load files with, in half floats ([`CompactLoader`]); `None`:
    /// [`Self::file_loader`], in floats.
    pub compact_loader: Option<CompactLoader>,
    /// What grid thumbnails load files with (see [`ReducedLoader`]); `None`: [`Self::file_loader`].
    pub reduced_loader: Option<ReducedLoader>,
    pub file_probe: Option<FileProbe>,
    pub preview_loader: Option<PreviewLoader>,
    /// Whether a file is online only in a cloud folder ([`crate::cloud_files::path_is_placeholder`]; tests swap it):
    /// grid thumbnails then come only from the thumbnail cache ([`RenderJob::cache_only`]).
    pub online_only: fn(&std::path::Path) -> bool,
    /// Reads a photo file's bytes (Photo Merge); `None` = the local file system.
    pub file_bytes: Option<crate::merge::ByteReader>,
    /// A synced photo's preview files kept in memory, for when the original isn't here (the browser;
    /// a computer reads its smart previews folder): [`SourceRef::Bytes`].
    pub proxy_bytes: Option<ProxyBytes>,
    /// The library's smart previews folder (originals offline: render from the proxy).
    pub smart_dir: Option<std::path::PathBuf>,
    /// Whether originals (and smart previews) are on disk: cached and checked off the UI thread
    /// in the app (see [`crate::availability`]).
    pub availability: crate::availability::Availability,
    /// Compatible, decodable smart previews: background-checked for UI status in the app.
    pub smart_availability: crate::smart::Availability,
    scenes: Vec<lightcraft_scenes::Scene>,
    /// Rendered thumbnails (memory, plus disk once a library is attached).
    pub rendered: Arc<PreviewCache>,
    /// Grid and filmstrip thumbnails asked for that wait on their mini preview from the sync
    /// server, by photo: when (`thumb_tick`) and in which order they were last asked for.
    /// [`crate::cloud_sync`] downloads the cells on screen first, the most recent ask first, and only
    /// the cells that are asked for again: a host asks every frame for each cell it still shows that has
    /// no picture ([`Session::note_thumb_ask`]), because a render that failed for want of the preview is
    /// remembered and so isn't asked for again by itself.
    pub thumb_asks: std::collections::HashMap<PhotoId, ThumbAsk>,
    /// Bumped once per sync step (a frame, in the app).
    pub thumb_tick: u64,
    thumb_seq: u64,
    /// Photos whose preview came down from the sync server since a host last looked
    /// ([`MediaCache::take_arrived`]; `arrived_all`: too many to list). A render that failed for want of it
    /// is asked for again, though no photo or library changed.
    arrived: Vec<PhotoId>,
    arrived_all: bool,
    /// Photos whose previews were built again here (Rebuild Previews) since a host last looked
    /// ([`MediaCache::take_rebuilt`]): their thumbnails are drawn again though nothing else about them changed.
    rebuilt: Vec<PhotoId>,
    /// How many times each photo's previews were built again this session: part of its render key, so a
    /// picture drawn from the old previews is not taken for the new one.
    preview_gen: std::collections::HashMap<PhotoId, u64>,
    /// Which photos have a cached denoised picture, and how to read it.
    pub denoise: DenoiseIndex,
    /// What the decodes of recently asked photos found besides their pixels, kept when the pixels go
    /// ([`MediaCache::release_sources`]).
    kept: Lru<PhotoId, cache::KeptFacts>,
    /// What decodes of raws found, kept on disk in the library ([`facts_store`]): a frontend that asks for it in a later
    /// session decodes nothing.
    pub(crate) facts: facts_store::FactsStore,
    /// Imported camera profiles by id ([`crate::cmd::dcp_profiles`]), handed to the decoder of photos using them.
    pub camera_profiles: std::collections::HashMap<String, LoadedCameraProfile>,
    /// The imported creative profiles (`.cube` LUTs, profiles read from XMP) a render can resolve a profile id to
    /// ([`crate::cmd::lut_profiles`]): this session's own catalogue. Each render job takes a snapshot of it
    /// ([`MediaCache::with_profiles`]) for its pixels and its cache keys alike.
    pub imported_profiles: lightcraft_pipeline::imported::ImportedProfiles,
}

#[cfg(test)]
mod embedded_frame_tests;

/// An imported camera profile ready for the decoder, with a fingerprint of its file: decoded sources and cached renders
/// made with it carry the fingerprint, so a profile deleted, or replaced by another under the same id, never has
/// its old pictures stand in.
#[derive(Clone, Debug)]
pub struct LoadedCameraProfile {
    pub profile: Arc<DcpProfile>,
    /// Never 0 (0 is "no camera profile" in a render key).
    pub fingerprint: u64,
}

impl LoadedCameraProfile {
    /// Parse a `.dcp` file's bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, lightcraft_raw::dcp::DcpError> {
        let profile = lightcraft_raw::dcp::parse_dcp(bytes)?;
        Ok(LoadedCameraProfile { profile: Arc::new(profile), fingerprint: Hasher128::new().update(bytes).finish().0 as u64 | 1 })
    }
}

#[cfg(test)]
mod thumbnail_hash_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod curve_input_tests;
