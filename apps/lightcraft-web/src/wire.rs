//! Render jobs across the Web Worker boundary.
//!
//! A worker is a second wasm instance with its own memory, so an engine [`RenderJob`] (which holds
//! `Arc`s into the main instance) can't be shared. The main thread sends a [`WireJob`] instead:
//! where the pixels come from (the catalog [`Source`]), the develop settings and the request. The
//! worker keeps its own decoded sources ([`WorkerCore`]), reads originals and cached thumbnails
//! from browser storage, renders, and transfers the RGBA bytes back.
//!
//! Thumbnail disk cache on the web: workers read/write `thumbs/<key>.jpg` in browser storage; the
//! main thread keeps the index (sizes, recency) and prunes it to the native cache's budget
//! ([`ThumbIndex`]).

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use lightcraft_engine::catalog::Source;
use lightcraft_engine::develop::{DevelopSettings, EmbeddedLens};
use lightcraft_engine::export::{ExportOptions, Exported, RenderParts, encode_render_export};
use lightcraft_engine::media::{DecodedSource, MediaCache, RenderJob, SourceLevel, SourceRef};
use lightcraft_engine::pipeline::{OutputDepth, OutputSpace, Quality, RenderRequest, Rendered, SourceInfo, StageCache};
use lightcraft_preview::{Hash128, Lru, PreviewCache};
use serde::{Deserialize, Serialize};

use crate::store::hash_of_path;

/// One render request for a worker.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireJob {
    #[serde(default)]
    pub cache_generation: u64,
    #[serde(default)]
    pub source_identity: Option<String>,
    pub level: SourceLevel,
    pub origin: Source,
    /// Decode the source at most this long.
    pub max_edge: usize,
    /// Resize an already decoded source exactly as the engine's cached-source path does.
    #[serde(default)]
    pub fit_edge: Option<usize>,
    pub raw: bool,
    #[serde(default)]
    pub relative_wb: bool,
    #[serde(default)]
    pub legacy_relative_wb: bool,
    pub as_shot_temp: f64,
    pub as_shot_tint: f64,
    pub lens: Option<EmbeddedLens>,
    /// The original's long edge (`SourceInfo::native_long`).
    #[serde(default)]
    pub native_long: Option<usize>,
    /// The size the photo is catalogued with, for the frame its raw is developed in (`SourceRef::File::catalogued`).
    #[serde(default)]
    pub catalogued: Option<(u32, u32)>,
    pub settings: Arc<DevelopSettings>,
    pub max_w: usize,
    pub max_h: usize,
    pub draft: bool,
    pub apply_crop: bool,
    /// Thumbnail cache key (hex): read the cached file first if `thumb_cached`, store the result.
    pub thumb: Option<String>,
    pub thumb_cached: bool,
    /// Reuse the worker's intermediate results for this view (the loupe), like the desktop's
    /// per-slot stage cache: slider drags then only redo what changed.
    pub stages: Option<String>,
    /// The request's diagnostic overlay (`Overlay::to_parts`).
    #[serde(default)]
    pub overlay: (u8, f64),
    /// Render only this window `[x, y, w, h]` of the output `max_w × max_h` describes (a zoomed view).
    #[serde(default)]
    pub window: Option<[usize; 4]>,
    /// The colour space and sample format of an export's render (previews: sRGB, 8-bit).
    #[serde(default)]
    pub space: OutputSpace,
    #[serde(default)]
    pub depth: OutputDepth,
    #[serde(default)]
    pub curve_input: Option<lightcraft_engine::pipeline::curve_input::CurveInput>,
    /// Shrink with the sharp filter (an export's, upstream #2970), not a preview's soft one.
    #[serde(default)]
    pub sharp: bool,
}

impl WireJob {
    /// `view`: the slot name, for jobs that keep a stage cache.
    pub fn from_job(job: &RenderJob, thumb_cached: bool, view: &str) -> WireJob {
        let max_edge = match &job.source {
            SourceRef::Demo { max_edge, .. } | SourceRef::File { max_edge, .. } => *max_edge,
            SourceRef::Fit { from, .. } => from.image.width().max(from.image.height()),
            SourceRef::Loaded(img) => img.image.width().max(img.image.height()),
            SourceRef::Smart { .. } => 2560,
            SourceRef::Synced { max_edge, .. } | SourceRef::Bytes { max_edge, .. } => *max_edge,
        };
        WireJob {
            cache_generation: job.cache_generation,
            source_identity: job.source_key.map(|key| key.to_string()),
            level: job.level,
            origin: job.origin.clone(),
            max_edge,
            fit_edge: match &job.source {
                SourceRef::Fit { max_edge, .. } => Some(*max_edge),
                _ => None,
            },
            raw: job.info.raw,
            relative_wb: job.info.relative_wb,
            legacy_relative_wb: job.info.legacy_relative_wb,
            as_shot_temp: job.info.as_shot_temp,
            as_shot_tint: job.info.as_shot_tint,
            lens: job.info.lens,
            native_long: job.info.native_long,
            catalogued: match &job.source {
                SourceRef::File { catalogued, .. } => *catalogued,
                _ => None,
            },
            settings: job.settings.clone(),
            max_w: job.request.max_w,
            max_h: job.request.max_h,
            draft: job.request.quality == Quality::Draft,
            apply_crop: job.request.apply_crop,
            thumb: job.cache.as_ref().map(|(_, k)| k.to_string()),
            thumb_cached,
            stages: job.stages.is_some().then(|| view.to_string()),
            overlay: job.request.overlay.to_parts(),
            window: job.request.window.map(|w| [w.x, w.y, w.w, w.h]),
            space: job.request.space,
            depth: job.request.depth,
            curve_input: job.curve_input,
            sharp: job.request.downscale == lightcraft_engine::pipeline::Downscale::Sharp,
        }
    }

    pub fn info(&self) -> SourceInfo {
        SourceInfo {
            raw: self.raw,
            as_shot_temp: self.as_shot_temp,
            as_shot_tint: self.as_shot_tint,
            lens: self.lens,
            relative_wb: self.relative_wb,
            legacy_relative_wb: self.legacy_relative_wb,
            native_long: self.native_long,
            ..Default::default()
        }
    }

    pub fn request(&self) -> RenderRequest {
        RenderRequest {
            max_w: self.max_w,
            max_h: self.max_h,
            exact_size: false,
            quality: if self.draft { Quality::Draft } else { Quality::Full },
            apply_crop: self.apply_crop,
            overlay: lightcraft_engine::pipeline::Overlay::from_parts(self.overlay.0, self.overlay.1),
            space: self.space,
            depth: self.depth,
            proof: None,
            window: self.window.map(|[x, y, w, h]| lightcraft_engine::pipeline::PixelWindow { x, y, w, h }),
            display: None,
            downscale: if self.sharp { lightcraft_engine::pipeline::Downscale::Sharp } else { lightcraft_engine::pipeline::Downscale::Smooth },
        }
    }

    /// Identifies the decoded source this job needs.
    fn source_key(&self) -> String {
        match &self.origin {
            Source::File { path } => {
                format!("{}:{:?}:{}:{}:{path}", self.cache_generation, self.source_identity, self.max_edge, self.settings.removes_hot_pixels())
            }
            Source::Demo { scene } => format!("{}:{:?}:{}:demo:{scene}", self.cache_generation, self.source_identity, self.max_edge),
        }
    }

    /// Storage key of the cached thumbnail.
    pub fn thumb_key(&self) -> Option<String> {
        self.thumb.as_ref().map(|h| thumb_storage_key(h))
    }
}

/// One photo's export for the export worker: its render job(s) at the output size and what
/// encodes them. [`WorkerCore::export`] makes the file the page's [`PreparedExport::run`] would.
///
/// [`PreparedExport::run`]: lightcraft_engine::export::PreparedExport::run
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExportWire {
    pub file_name: String,
    pub job: WireJob,
    /// The HDR rendition of a gain map JPEG (`job` renders its SDR base).
    #[serde(default)]
    pub hdr_job: Option<WireJob>,
    #[serde(default)]
    pub meta: Option<lightcraft_meta::Metadata>,
    pub opts: ExportOptions,
}

impl ExportWire {
    /// `parts`: [`lightcraft_engine::export::PreparedExport::render_parts`] of the photo exporting as `file_name`.
    pub fn from_parts(file_name: &str, parts: &RenderParts) -> ExportWire {
        ExportWire {
            file_name: file_name.to_string(),
            job: WireJob::from_job(&parts.job, false, "Export"),
            hdr_job: parts.hdr_job.as_ref().map(|j| WireJob::from_job(j, false, "Export")),
            meta: parts.meta.clone(),
            opts: parts.opts.clone(),
        }
    }
}

/// Storage keys of a synced photo's previews, best for `max_edge` first (the mini preview serves
/// thumbnails, the smart one everything larger).
pub fn proxy_keys(hash: &str, max_edge: usize) -> [String; 2] {
    let (smart, mini) = lightcraft_engine::cloud_sync::store_proxy_names(hash);
    let (smart, mini) = (format!("proxies/{smart}"), format!("proxies/{mini}"));
    if max_edge <= lightcraft_engine::cloud_sync::MINI_EDGE { [mini, smart] } else { [smart, mini] }
}

pub fn thumb_storage_key(hex: &str) -> String {
    format!("thumbs/{hex}.jpg")
}

/// Decoded sources per worker.
const WORKER_SOURCE_BYTES: usize = 192 << 20;

/// The synchronous part of a worker: decoded-source cache + rendering.
pub struct WorkerCore {
    sources: Lru<String, DecodedSource>,
    media: MediaCache,
    stages: HashMap<String, Arc<StageCache>>,
}

impl Default for WorkerCore {
    fn default() -> Self {
        WorkerCore { sources: Lru::new(WORKER_SOURCE_BYTES), media: MediaCache::default(), stages: HashMap::new() }
    }
}

impl WorkerCore {
    /// The content hash of the original to read from storage before [`WorkerCore::render`], if
    /// the job needs one that isn't decoded yet.
    pub fn needs_original(&mut self, job: &WireJob) -> Option<String> {
        if self.sources.get(&job.source_key()).is_some() {
            return None;
        }
        match &job.origin {
            Source::File { path } => hash_of_path(path).map(str::to_string),
            Source::Demo { .. } => None,
        }
    }

    /// Render `job`; `original` holds the file's bytes when [`WorkerCore::needs_original`] asked.
    pub fn render(&mut self, job: &WireJob, original: Option<&[u8]>) -> Result<Rendered, String> {
        self.render_with(job, original, true)
    }

    /// The photo's file, as an export makes it: [`WorkerCore::render_with`] for `wire`'s job(s), then
    /// the engine's own encoder ([`encode_render_export`]). `original` is the file's bytes.
    pub fn export(&mut self, wire: &ExportWire, original: Option<&[u8]>) -> Result<Exported, String> {
        let r = self.render_with(&wire.job, original, false)?;
        let hdr = match &wire.hdr_job {
            Some(j) => Some(self.render_with(j, original, false)?),
            None => None,
        };
        encode_render_export(wire.file_name.clone(), r, hdr, &wire.opts, wire.meta.as_ref())
    }

    /// [`WorkerCore::render`]; `keep` = false for an export, whose full-size source must not stay
    /// in the worker's cache (it would push out every preview) and whose histogram nobody reads.
    fn render_with(&mut self, job: &WireJob, original: Option<&[u8]>, keep: bool) -> Result<Rendered, String> {
        let key = job.source_key();
        let src = match self.sources.get(&key).cloned() {
            Some(s) => s,
            None => {
                let src = match (&job.origin, original) {
                    // a synced photo's preview standing in for its original (no decoder facts:
                    // the catalog's); kept only when it is the right one for this size
                    (Source::File { .. }, Some(bytes)) if lightcraft_engine::smart::is_smart_preview(bytes) => {
                        let (mut image, camera_tone, camera_match, local_tone) = lightcraft_engine::smart::decode(bytes)?;
                        let small = image.width.max(image.height) <= lightcraft_engine::cloud_sync::MINI_EDGE;
                        if image.width.max(image.height) > job.max_edge {
                            use lightcraft_raster::resample::{Filter, fit};
                            image = fit(&image, job.max_edge, job.max_edge, Filter::Mitchell);
                        }
                        let src = DecodedSource::proxy(image, camera_tone, camera_match, local_tone);
                        if small && job.max_edge > lightcraft_engine::cloud_sync::MINI_EDGE {
                            // the smart preview is on its way: don't keep the stand-in
                            let (image, info) = src.develop_input(&job.settings, job.info());
                            return Ok(lightcraft_engine::pipeline::render(&image, &info, &job.settings, &job.request()));
                        }
                        src
                    }
                    (Source::File { .. }, Some(bytes)) => {
                        let outliers = job.settings.removes_hot_pixels();
                        let with = lightcraft_engine::media::RawDecode { dcp: None, outliers, catalogued: job.catalogued };
                        let (image, info) = lightcraft_engine::files::load_bytes_decoded(bytes, job.max_edge, with)?;
                        DecodedSource { outliers, ..DecodedSource::new(Arc::new(image), Some(info)) }
                    }
                    (Source::File { path }, None) => {
                        return Err(format!("{path}: original not in browser storage and no preview of it has come down yet"));
                    }
                    (origin @ Source::Demo { .. }, _) => self.media.origin_ref(origin, job.max_edge, job.catalogued).load_source()?,
                };
                if keep {
                    // (room for the picture in the camera's own look too, which Camera Matching keeps beside it)
                    let looks = if src.info_or(job.info()).camera_match.is_some() { 2 } else { 1 };
                    let cost = src.image.bytes() * looks + 64;
                    self.sources.insert(key, src.clone(), cost);
                }
                src
            }
        };
        let src = match job.fit_edge {
            Some(max_edge) => SourceRef::Fit { from: Box::new(src), max_edge }.load_source()?,
            None => src,
        };
        // (in the camera's own look for the Camera Matching profile)
        let (image, info) = src.develop_input(&job.settings, job.info());
        if let Some(input) = job.curve_input {
            let stages = job.stages.as_ref().map(|view| self.stages.entry(view.clone()).or_default().clone());
            // (checks the brush budget at the diagnostic's own size, so an over-budget mask fails as below)
            return lightcraft_engine::pipeline::curve_input::render(&image.to_f32(), &info, &job.settings, &job.request(), stages.as_deref(), input);
        }
        // an over-budget brush mask is an error for the caller, not a preview missing its later strokes
        lightcraft_engine::pipeline::check_brush_budget(&image, &info, &job.settings, &job.request())?;
        let mut rendered = match &job.stages {
            Some(view) => {
                let st = self.stages.entry(view.clone()).or_default().clone();
                lightcraft_engine::pipeline::render_cached(&image, &info, &job.settings, &job.request(), &st)
            }
            None => lightcraft_engine::pipeline::render(&image, &info, &job.settings, &job.request()),
        };
        // an HDR edit's histogram shows its HDR range (as on native)
        if keep && let Some(h) = lightcraft_engine::pipeline::hdr_histogram(&image, &info, &job.settings, &job.request()) {
            rendered.histogram = h;
        }
        Ok(rendered)
    }
}

/// The web thumbnail cache's index (main thread): size and last use of every stored thumbnail,
/// pruned like the native disk cache (least recently used first, down to 80 % of the budget).
#[derive(Default, Serialize, Deserialize)]
pub struct ThumbIndex {
    #[serde(default)]
    namespace: u64,
    /// hex key → (bytes, last use).
    entries: HashMap<String, (u64, u64)>,
    clock: u64,
    #[serde(skip)]
    total: u64,
    #[serde(skip)]
    pub dirty: bool,
}

impl ThumbIndex {
    pub fn namespace(&self) -> u64 {
        self.namespace
    }

    /// A persistent new namespace prevents late old workers restoring an invalidated disk hit.
    pub fn cache_key(&self, key: Hash128) -> String {
        if self.namespace == 0 {
            return key.to_string();
        }
        lightcraft_preview::Hasher128::new().str(&key.to_string()).str("cleared").u64(self.namespace).finish().to_string()
    }

    pub fn invalidate(&mut self) -> Vec<String> {
        self.namespace = self.namespace.wrapping_add(1);
        self.total = 0;
        self.dirty = true;
        self.entries.drain().map(|(key, _)| key).collect()
    }
    pub fn from_json(bytes: &[u8]) -> ThumbIndex {
        let mut i: ThumbIndex = serde_json::from_slice(bytes).unwrap_or_default();
        i.total = i.entries.values().map(|e| e.0).sum();
        i
    }

    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Is `hex` stored? Counts as a use.
    pub fn touch(&mut self, hex: &str) -> bool {
        self.clock += 1;
        let clock = self.clock;
        match self.entries.get_mut(hex) {
            Some(e) => {
                e.1 = clock;
                self.dirty = true;
                true
            }
            None => false,
        }
    }

    pub fn contains(&self, hex: &str) -> bool {
        self.entries.contains_key(hex)
    }

    pub fn insert(&mut self, hex: &str, bytes: u64) {
        self.clock += 1;
        if let Some(old) = self.entries.insert(hex.to_string(), (bytes, self.clock)) {
            self.total -= old.0;
        }
        self.total += bytes;
        self.dirty = true;
    }

    pub fn remove(&mut self, hex: &str) {
        if let Some(old) = self.entries.remove(hex) {
            self.total -= old.0;
            self.dirty = true;
        }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Over `budget`: drop the least recently used entries down to 80 % of it. Returns the keys
    /// whose files should be deleted.
    pub fn prune(&mut self, budget: u64) -> Vec<String> {
        if self.total <= budget {
            return Vec::new();
        }
        let target = budget / 5 * 4;
        let mut by_age: Vec<(String, u64, u64)> = self.entries.iter().map(|(k, v)| (k.clone(), v.0, v.1)).collect();
        by_age.sort_by_key(|e| e.2);
        let mut out = Vec::new();
        for (k, _, _) in by_age {
            if self.total <= target {
                break;
            }
            self.remove(&k);
            out.push(k);
        }
        out
    }
}

/// Which rendered-thumbnail cache, at which generation, the stored thumbnails ([`ThumbIndex`])
/// belong to (main thread). Clearing the previews bumps the cache's generation, and opening
/// another library replaces the cache: either makes every stored thumbnail obsolete.
pub struct CacheWatch(Option<(Weak<PreviewCache>, u64)>);

impl CacheWatch {
    /// Watch `active`, the session's cache when the workers start: the persisted index belongs
    /// to it at its current generation. (Without this baseline, the first observation after a
    /// clear would only record the cleared generation and keep the obsolete thumbnails.)
    pub fn new(active: &Arc<PreviewCache>) -> CacheWatch {
        CacheWatch(Some((Arc::downgrade(active), active.generation())))
    }

    /// The watched cache, while it's alive.
    pub fn cache(&self) -> Option<Arc<PreviewCache>> {
        self.0.as_ref().and_then(|(cache, _)| cache.upgrade())
    }

    /// `cache` at `generation` is the active one now. If it was cleared or replaced since the
    /// last observation, invalidate `index` and return the keys whose files should be deleted.
    pub fn observe(&mut self, cache: &Arc<PreviewCache>, generation: u64, index: &mut ThumbIndex) -> Vec<String> {
        let changed = self.0.as_ref().is_some_and(|(old, g)| old.as_ptr() != Arc::as_ptr(cache) || *g != generation);
        self.0 = Some((Arc::downgrade(cache), generation));
        if changed { index.invalidate() } else { Vec::new() }
    }
}

/// Hands out the positions that render workers will have in the main thread's worker list.
/// A worker that fails to start gets no position, so the position a callback captures stays the
/// index of its own worker in that list (#229).
#[derive(Debug, Default)]
pub struct WorkerSlots {
    next: usize,
}

impl WorkerSlots {
    /// The position the worker being started will have, if it comes up.
    pub fn peek(&self) -> usize {
        self.next
    }

    /// The worker at [`Self::peek`] came up and was added to the list.
    pub fn commit(&mut self) {
        self.next += 1;
    }
}

/// How many workers may hold one photo's decoded view at once (a pipelined drag uses them in turn).
pub const MAX_PIPELINE: usize = 3;

/// Which render worker takes a job: `Some(i)`, or `None` to wait for one.
///
/// `free[i]`: worker `i` is up and idle; `alive[i]`: it still runs (busy or not). `preferred` is the
/// worker that last rendered the photo's view (its decoded source and stage cache). A job that is
/// `strict` (a preview-level source or a stage-cached view) waits for it, as moving on would decode
/// the source again and redo the cached stages. Except a `pipelined` one, a draft of a slider drag:
/// waiting for one worker is what makes a drag lag, so it goes to another worker that holds the
/// source (`warm`), else to an idle one that will load it (up to `max_warm` workers per photo),
/// else waits.
pub fn choose_worker(
    free: &[bool],
    alive: &[bool],
    preferred: Option<usize>,
    warm: &[usize],
    strict: bool,
    pipelined: bool,
    max_warm: usize,
) -> Option<usize> {
    let is_free = |i: usize| free.get(i).copied().unwrap_or(false);
    let first_free = || (0..free.len()).find(|&i| is_free(i));
    match preferred {
        Some(i) if is_free(i) => Some(i),
        Some(i) if strict && alive.get(i).copied().unwrap_or(false) => {
            if !pipelined {
                return None;
            }
            warm.iter().copied().find(|&j| is_free(j)).or_else(|| if warm.len() < max_warm { first_free() } else { None })
        }
        _ => first_free(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_engine::Session;

    // The preferred worker keeps a photo's jobs while it is idle; a strict job waits for it when busy
    #[test]
    fn jobs_go_to_the_preferred_worker_and_strict_ones_wait_for_it() {
        let (free, alive) = ([true, true, true], [true; 3]);
        assert_eq!(choose_worker(&free, &alive, Some(2), &[2], true, false, 3), Some(2));
        assert_eq!(choose_worker(&free, &alive, None, &[], false, false, 3), Some(0));
        let busy = [true, false, true];
        assert_eq!(choose_worker(&busy, &alive, Some(1), &[1], true, false, 3), None, "waits for the worker that has the source");
        assert_eq!(choose_worker(&busy, &alive, Some(1), &[1], false, false, 3), Some(0), "a thumbnail takes any idle worker");
        // a worker that died is not waited for
        assert_eq!(choose_worker(&busy, &[true, false, true], Some(1), &[1], true, false, 3), Some(0));
    }

    // A drag's drafts go to other workers instead of queueing behind the one that is busy
    #[test]
    fn a_pipelined_draft_uses_the_other_warm_workers_then_recruits_then_waits() {
        let alive = [true; 4];
        // worker 1 is busy: the idle warm worker 0 takes it
        assert_eq!(choose_worker(&[true, false, true, true], &alive, Some(1), &[0, 1], true, true, 3), Some(0));
        // no warm worker is idle: an idle one that has not got the photo yet is recruited
        assert_eq!(choose_worker(&[false, false, true, true], &alive, Some(1), &[0, 1], true, true, 3), Some(2));
        // enough hold the photo already: the draft waits for one of them
        assert_eq!(choose_worker(&[false, false, false, true], &alive, Some(1), &[0, 1, 2], true, true, 3), None);
        // a single busy worker with nobody else idle waits too
        assert_eq!(choose_worker(&[false], &[true], Some(0), &[0], true, true, 3), None);
        // nothing known yet: any idle worker
        assert_eq!(choose_worker(&[false, true], &[true, true], None, &[], true, true, 3), Some(1));
        // hostile inputs: indices outside the lists are never picked or waited for
        assert_eq!(choose_worker(&[true], &[true], Some(9), &[7, 8], true, true, 3), Some(0));
        assert_eq!(choose_worker(&[], &[], Some(0), &[0], true, true, 3), None);
    }

    #[test]
    fn curve_input_survives_the_worker_boundary_and_is_not_replaced_by_hdr_output() {
        use lightcraft_engine::pipeline::curve_input::CurveInput;
        let mut s = Session::with_demo();
        let id = s.active().unwrap();
        s.execute("develop.curve", &serde_json::json!({"channel":"master", "points":[[0,0],[0.25,0.7],[1,1]]})).unwrap();
        s.execute("develop.hdr", &serde_json::json!({"enabled":true})).unwrap();
        let job = s.thumb_job(id, 128).unwrap().with_curve_input(CurveInput::Master);
        let wire = WireJob::from_job(&job, false, "CurveHistogram");
        let wire: WireJob = serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        assert_eq!(wire.curve_input, Some(CurveInput::Master));
        assert!(wire.thumb.is_none());
        let native = job.run().rendered.unwrap();
        let remote = WorkerCore::default().render(&wire, None).unwrap();
        assert_eq!(native.histogram, remote.histogram);
        assert_eq!(native.image, remote.image);
        assert!(remote.histogram.hdr.is_none(), "the backdrop's axes stay 0..1 for the preview rendition");
        let mut old = serde_json::to_value(&wire).unwrap();
        old.as_object_mut().unwrap().remove("curve_input");
        assert!(serde_json::from_value::<WireJob>(old).unwrap().curve_input.is_none());
    }

    // Issue #229: a failed worker attempt must not shift the positions of the workers after it
    #[test]
    fn a_failed_worker_attempt_leaves_no_gap_in_the_slots() {
        let mut slots = WorkerSlots::default();
        let mut taken = Vec::new();
        for attempt_ok in [false, true, true, true] {
            let i = slots.peek();
            if attempt_ok {
                taken.push(i);
                slots.commit();
            }
        }
        assert_eq!(taken, vec![0, 1, 2]);
    }

    #[test]
    fn clearing_index_changes_disk_namespace_and_survives_restart() {
        let key = lightcraft_preview::hash_bytes(b"thumbnail");
        let mut index = ThumbIndex::default();
        let old = index.cache_key(key);
        assert_eq!(old, key.to_string());
        index.insert(&old, 100);
        assert_eq!(index.invalidate(), vec![old.clone()]);
        let new = index.cache_key(key);
        assert_ne!(old, new);
        index.insert(&new, 100);
        let reopened = ThumbIndex::from_json(&index.to_json());
        assert_eq!(reopened.cache_key(key), new);
        assert!(!reopened.contains(&old));
        assert!(reopened.contains(&new));
    }

    // Issue #323: a worker given a zoomed view's window renders that window, not the whole frame
    #[test]
    fn a_window_job_crosses_the_wire_and_renders_the_same_window() {
        use lightcraft_engine::pipeline::PixelWindow;
        let mut s = Session::with_demo();
        let id = s.visible_cloned()[0];
        let win = PixelWindow { x: 300, y: 200, w: 160, h: 120 };
        let job = s.region_job(id, 1920, 1280, win, true).unwrap();
        let wire = WireJob::from_job(&job, false, "Region");
        let wire: WireJob = serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        assert_eq!(wire.request().window, Some(win));
        let mut core = WorkerCore::default();
        let a = core.render(&wire, None).unwrap();
        let b = job.run().rendered.unwrap();
        assert_eq!((a.image.width, a.image.height), (160, 120));
        assert_eq!((b.image.width, b.image.height), (160, 120));
        // the worker renders on the CPU; the engine job uses a GPU when the machine has one, which
        // stays within docs/gpu-pipeline.md's bound (≤ 3 LSB per channel) rather than bit-exact
        let max = a.image.data.iter().zip(&b.image.data).flat_map(|(p, q)| (0..3).map(move |c| p[c].abs_diff(q[c]))).max();
        assert!(max.is_some_and(|m| m <= 3), "max channel difference {max:?}");
    }

    /// Give `wire` a visible brush mask past its dab budget: ten far-flung strokes.
    fn add_over_budget_brush(wire: &mut WireJob) {
        use lightcraft_engine::develop::{BrushStroke, Mask, MaskComponent, MaskShape};
        let points = serde_json::from_value(serde_json::json!([{"x": -4000.0, "y": 0.5}, {"x": 4000.0, "y": 0.5}])).unwrap();
        let far = BrushStroke { points, size: 0.05, ..Default::default() };
        let component = MaskComponent { name: None, op: Default::default(), invert: false, shape: MaskShape::Brush { strokes: vec![far; 10] } };
        Arc::make_mut(&mut wire.settings).masks.push(Mask { visible: true, components: vec![component], ..Default::default() });
    }

    // an over-budget brush mask is an error for the caller, as on native
    #[test]
    fn an_over_budget_brush_mask_fails_the_render() {
        let mut s = Session::with_demo();
        let id = s.visible_cloned()[0];
        let mut wire = WireJob::from_job(&s.thumb_job(id, 128).unwrap(), false, "Thumb");
        add_over_budget_brush(&mut wire);
        let err = WorkerCore::default().render(&wire, None).err().unwrap_or_default();
        assert!(err.contains("dabs"), "{err}");
    }

    // Review of #987: the Tone Curve's input sample fails too, at its own 256 px size, rather than
    // sampling a mask that is missing its later strokes
    #[test]
    fn an_over_budget_brush_mask_fails_the_curve_input_render() {
        use lightcraft_engine::pipeline::curve_input::{CurveInput, EDGE};
        let mut s = Session::with_demo();
        let id = s.visible_cloned()[0];
        let job = s.thumb_job(id, EDGE).unwrap().with_curve_input(CurveInput::Master);
        let mut wire = WireJob::from_job(&job, false, "CurveHistogram");
        assert_eq!(wire.curve_input, Some(CurveInput::Master));
        add_over_budget_brush(&mut wire);
        let err = WorkerCore::default().render(&wire, None).err().unwrap_or_default();
        assert!(err.contains("dabs"), "{err}");
    }

    // a job from before windows existed has none
    #[test]
    fn a_job_without_a_window_field_has_no_window() {
        let mut s = Session::with_demo();
        let id = s.visible_cloned()[0];
        let wire = WireJob::from_job(&s.thumb_job(id, 128).unwrap(), false, "Thumb");
        let mut v = serde_json::to_value(&wire).unwrap();
        v.as_object_mut().unwrap().remove("window");
        let old: WireJob = serde_json::from_value(v).unwrap();
        assert_eq!(old.request().window, None);
    }

    // An export crosses to the export worker as JSON and comes back as the file the page's own
    // `PreparedExport::run` makes: same name, size and (CPU pipeline on both sides) bytes
    #[test]
    fn an_export_through_the_wire_is_the_file_the_page_would_make() {
        use lightcraft_engine::export::{ExportOptions, prepare_export};
        let mut s = Session::with_demo();
        let id = s.visible_cloned()[0];
        s.execute("library.select", &serde_json::json!({"ids": [id.0]})).unwrap();
        s.execute("develop.set", &serde_json::json!({"control": "light.exposure", "value": 0.7})).unwrap();
        s.execute("develop.set", &serde_json::json!({"control": "color.saturation", "value": 20})).unwrap();
        for params in [
            serde_json::json!({"format": "jpeg", "width": 160, "quality": 85, "metadata": "all", "sharpen": "screen", "colorSpace": "displayP3"}),
            serde_json::json!({"format": "tiff", "width": 120, "bitDepth": 16, "colorSpace": "adobeRgb"}),
            serde_json::json!({"format": "png", "longEdge": 96, "watermark": "© Me"}),
        ] {
            let o = ExportOptions::from_json(&params);
            let item = prepare_export(&mut s, id, &o, 3).unwrap();
            let parts = item.render_parts().expect("a rendered export");
            let wire = ExportWire::from_parts(&item.file_name, &parts);
            let wire: ExportWire = serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
            assert_eq!(wire.opts, o, "the options survive the trip: {params}");
            let (w, h) = (wire.job.max_w, wire.job.max_h);
            let mut core = WorkerCore::default();
            assert_eq!(core.needs_original(&wire.job), None, "demo scenes are generated");
            let made = core.export(&wire, None).unwrap();
            let whole = item.run().unwrap();
            assert_eq!((made.file_name.as_str(), made.width, made.height), (whole.file_name.as_str(), whole.width, whole.height), "{params}");
            assert_eq!((made.width, made.height), (w, h), "the job asks for the output size");
            if lightcraft_engine::gpu::available() {
                // (a GPU render may differ by a level or two: docs/gpu-pipeline.md)
                assert!(made.bytes.len().abs_diff(whole.bytes.len()) <= whole.bytes.len() / 20, "{params}");
            } else {
                assert_eq!(made.bytes, whole.bytes, "{params}");
            }
            assert_eq!(core.sources.len(), 0, "an export's full-size source is not kept");
        }
    }

    #[test]
    fn wire_job_renders_like_the_engine() {
        let mut s = Session::with_demo();
        let id = s.visible_cloned()[0];
        s.execute("library.select", &serde_json::json!({"ids": [id.0]})).unwrap();
        s.execute("develop.set", &serde_json::json!({"control": "light.exposure", "value": 0.7})).unwrap();
        let job = s.thumb_job(id, 128).unwrap();
        let wire = WireJob::from_job(&job, false, "Thumb");
        // through JSON, as it crosses the worker boundary
        let wire: WireJob = serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        assert!(wire.thumb.is_some());
        let mut core = WorkerCore::default();
        assert_eq!(core.needs_original(&wire), None, "demo scenes are generated");
        let a = core.render(&wire, None).unwrap();
        // The worker uses the CPU. A native thumbnail job may use an already initialized GPU,
        // so exact serialization parity must use the engine's CPU reference (#3778), regardless
        // of test order. The window test above separately checks native CPU/GPU equivalence.
        let source = job.source.load_source().unwrap();
        let b = lightcraft_engine::pipeline::render(&source.image, &source.info_or(job.info), &job.settings, &job.request);
        assert_eq!((a.image.width, a.image.height), (b.image.width, b.image.height));
        assert_eq!(a.image.data, b.image.data);
        assert_eq!(a.histogram, b.histogram);
    }

    #[test]
    fn worker_reads_originals_once() {
        let bytes = crate::store::png_bytes(64, 48);
        let hash = crate::store::content_hash(&bytes);
        let origin = Source::File { path: crate::store::original_path(&hash, "a.png") };
        let job = WireJob {
            cache_generation: 0,
            source_identity: None,
            level: SourceLevel::Thumb,
            origin,
            max_edge: 512,
            fit_edge: None,
            raw: false,
            relative_wb: false,
            legacy_relative_wb: false,
            as_shot_temp: 6500.0,
            as_shot_tint: 0.0,
            lens: None,
            native_long: None,
            catalogued: None,
            settings: Arc::new(DevelopSettings::default()),
            max_w: 32,
            max_h: 32,
            draft: false,
            apply_crop: true,
            thumb: None,
            thumb_cached: false,
            stages: Some("Main".into()),
            overlay: (0, 0.0),
            window: None,
            space: Default::default(),
            depth: Default::default(),
            curve_input: None,
            sharp: false,
        };
        let mut core = WorkerCore::default();
        assert_eq!(core.needs_original(&job).as_deref(), Some(hash.as_str()));
        assert!(core.render(&job, None).is_err());
        let r = core.render(&job, Some(&bytes)).unwrap();
        assert_eq!(r.image.width, 32);
        assert_eq!(core.needs_original(&job), None, "decoded source is kept");
        let mut reloaded = job.clone();
        reloaded.source_identity = Some("changed content".into());
        assert_eq!(core.needs_original(&reloaded).as_deref(), Some(hash.as_str()), "content reload must not reuse an old decoded source");
        let mut refreshed = job.clone();
        refreshed.cache_generation = 1;
        assert_eq!(core.needs_original(&refreshed).as_deref(), Some(hash.as_str()), "explicit refresh must not reuse the old decoded source");
    }

    /// The persisted index as a restarted page loads it: one stored thumbnail.
    fn persisted_index(key: Hash128) -> (ThumbIndex, String) {
        let mut index = ThumbIndex::default();
        let hex = index.cache_key(key);
        index.insert(&hex, 100);
        (ThumbIndex::from_json(&index.to_json()), hex)
    }

    #[test]
    fn clearing_previews_before_the_first_request_invalidates_stored_thumbnails() {
        let key = lightcraft_preview::hash_bytes(b"thumbnail");
        let (mut index, old) = persisted_index(key);
        let cache = Arc::new(PreviewCache::memory(1 << 20));
        let mut watch = CacheWatch::new(&cache);
        let mut gone = Vec::new();
        // each frame (`Workers::finished`) observes the watched cache, even with no requests
        let mut frame = |watch: &mut CacheWatch, index: &mut ThumbIndex| {
            if let Some(c) = watch.cache() {
                gone.extend(watch.observe(&c, c.generation(), index));
            }
        };
        frame(&mut watch, &mut index); // an empty filtered view: no render request yet
        cache.clear(); // File ▸ Discard Preview Cache
        frame(&mut watch, &mut index);
        // the filter is removed: the first thumbnail request (`Workers::try_start`)
        gone.extend(watch.observe(&cache, cache.generation(), &mut index));
        let disk_key = index.cache_key(key);
        assert!(!index.touch(&disk_key), "the pre-clear thumbnail must not be read back");
        assert_eq!(gone, vec![old.clone()], "the stored file is deleted");
        assert_ne!(disk_key, old, "a fresh namespace: a late old write can't come back");
        assert!(index.dirty, "the invalidated index is saved");
    }

    #[test]
    fn replacing_the_cache_before_the_first_request_invalidates_stored_thumbnails() {
        let key = lightcraft_preview::hash_bytes(b"thumbnail");
        let (mut index, old) = persisted_index(key);
        let first = Arc::new(PreviewCache::memory(1 << 20));
        let mut watch = CacheWatch::new(&first);
        let other = Arc::new(PreviewCache::memory(1 << 20)); // another library, generation 0 again
        assert_eq!(watch.observe(&other, other.generation(), &mut index), vec![old]);
    }

    #[test]
    fn a_normal_start_keeps_stored_thumbnails() {
        let key = lightcraft_preview::hash_bytes(b"thumbnail");
        let (mut index, old) = persisted_index(key);
        let cache = Arc::new(PreviewCache::memory(1 << 20));
        let mut watch = CacheWatch::new(&cache);
        for _ in 0..3 {
            assert!(watch.observe(&cache, cache.generation(), &mut index).is_empty());
        }
        assert_eq!(index.cache_key(key), old);
        assert!(index.touch(&old), "persisted thumbnails survive a restart");
    }

    /// A synced photo whose original isn't in this browser renders from its downloaded
    /// previews; the mini one stands in for a larger view only until the smart one is there.
    #[test]
    fn worker_renders_synced_photos_from_their_previews() {
        let png = crate::store::png_bytes(1200, 800);
        let (smart, mini) = lightcraft_engine::smart::encode_pair(&png, lightcraft_engine::cloud_sync::MINI_EDGE, None).unwrap();
        let hash = crate::store::content_hash(&png);
        let job = |max_edge: usize, size: usize| WireJob {
            cache_generation: 0,
            source_identity: None,
            level: if max_edge <= 512 { SourceLevel::Thumb } else { SourceLevel::Preview },
            origin: Source::File { path: crate::store::original_path(&hash, "a.png") },
            max_edge,
            fit_edge: None,
            raw: false,
            relative_wb: false,
            legacy_relative_wb: false,
            as_shot_temp: 6500.0,
            as_shot_tint: 0.0,
            lens: None,
            native_long: None,
            catalogued: None,
            settings: Arc::new(DevelopSettings::default()),
            max_w: size,
            max_h: size,
            draft: false,
            apply_crop: true,
            thumb: None,
            thumb_cached: false,
            stages: None,
            overlay: (0, 0.0),
            window: None,
            space: Default::default(),
            depth: Default::default(),
            curve_input: None,
            sharp: false,
        };
        assert_eq!(proxy_keys(&hash, 512)[0], format!("proxies/{hash}.lcsm"), "the mini preview first for thumbnails");
        assert_eq!(proxy_keys(&hash, 2560)[0], format!("proxies/{hash}.lcsp"));
        let mut core = WorkerCore::default();
        let thumb = job(512, 256);
        assert_eq!(core.render(&thumb, Some(&mini)).unwrap().image.width, 256);
        assert_eq!(core.needs_original(&thumb), None, "the mini preview is the thumbnail source");
        let view = job(2560, 1000);
        assert_eq!(core.render(&view, Some(&mini)).unwrap().image.width, 1000, "a stand-in, upscaled");
        assert!(core.needs_original(&view).is_some(), "…not kept: the smart preview replaces it");
        assert_eq!(core.render(&view, Some(&smart)).unwrap().image.width, 1000);
        assert_eq!(core.needs_original(&view), None);
    }

    #[test]
    fn thumb_index_prunes_lru() {
        let mut i = ThumbIndex::default();
        for k in ["a", "b", "c", "d"] {
            i.insert(k, 100);
        }
        assert!(i.touch("a"));
        assert!(!i.touch("zz"));
        assert!(i.prune(1000).is_empty());
        let gone = i.prune(300); // 400 > 300 → down to 240
        assert_eq!(gone, vec!["b".to_string(), "c".to_string()]);
        assert_eq!(i.total(), 200);
        let j = ThumbIndex::from_json(&i.to_json());
        assert_eq!((j.len(), j.total()), (2, 200));
        assert!(j.contains("a") && j.contains("d"));
    }
}
