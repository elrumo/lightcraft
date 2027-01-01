use super::quick::{clip_cover, clip_log};
use super::settings_hash::SettingsHashes;
use super::source::{
    ARRIVED_MAX, Catalogued, DecodedSource, DenoiseSpec, PairLoader, RENDERED_MEM_BYTES, SourceLevel, SourceRef, THUMB_SOURCE_BYTES,
};
use super::{Arc, DcpProfile, DevelopSettings, HashMap, Hasher128, Lru, MediaCache, Photo, PhotoId, PreviewCache, Rgb32f, Source, SourceInfo};
use lightcraft_develop::EmbeddedLens;
use lightcraft_preview::{DiskCache, WriteGate};
use lightcraft_raster::SourcePixels;

/// The photos that have a cached denoised picture for the denoise model in use. Only memory: nothing here touches the
/// file system, so it can be asked on the UI thread.
#[derive(Default)]
pub struct DenoiseIndex {
    ready: std::collections::HashMap<PhotoId, DenoiseSpec>,
    /// Reads the pictures (`None`: this build cannot, and nothing is ever ready).
    pub loader: Option<PairLoader>,
}

impl DenoiseIndex {
    /// What to load for `id` besides its plain picture, and how.
    pub fn get(&self, id: PhotoId) -> Option<(&DenoiseSpec, &PairLoader)> {
        self.ready.get(&id).zip(self.loader.as_ref())
    }

    pub fn spec(&self, id: PhotoId) -> Option<&DenoiseSpec> {
        self.ready.get(&id)
    }

    pub fn set(&mut self, id: PhotoId, spec: DenoiseSpec) {
        self.ready.insert(id, spec);
    }

    pub fn remove(&mut self, id: PhotoId) -> bool {
        self.ready.remove(&id).is_some()
    }

    pub fn clear(&mut self) {
        self.ready.clear();
    }

    pub fn len(&self) -> usize {
        self.ready.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ready.is_empty()
    }

    pub fn ids(&self) -> Vec<PhotoId> {
        let mut v: Vec<PhotoId> = self.ready.keys().copied().collect();
        v.sort();
        v
    }
}

impl Default for MediaCache {
    fn default() -> Self {
        let budget = crate::memory::cache_share(crate::memory::budget());
        MediaCache {
            settings_hashes: SettingsHashes::default(),
            thumbs: Lru::new(THUMB_SOURCE_BYTES.min(budget)),
            previews: Vec::new(),
            unmeasurable_scans: HashMap::new(),
            full: Vec::new(),
            full_capacity: 1,
            on_screen: None,
            preview_capacity: 0,
            budget,
            file_loader: None,
            compact_loader: None,
            reduced_loader: None,
            file_probe: None,
            preview_loader: None,
            online_only: crate::cloud_files::path_is_placeholder,
            file_bytes: None,
            proxy_bytes: None,
            smart_dir: None,
            availability: Default::default(),
            smart_availability: Default::default(),
            scenes: Vec::new(),
            rendered: Arc::new(PreviewCache::memory(rendered_budget(budget))),
            thumb_asks: Default::default(),
            thumb_tick: 0,
            arrived: Vec::new(),
            arrived_all: false,
            rebuilt: Vec::new(),
            preview_gen: std::collections::HashMap::new(),
            thumb_seq: 0,
            denoise: DenoiseIndex::default(),
            kept: Lru::new(KEPT_FACTS_BYTES),
            facts: Default::default(),
            camera_profiles: HashMap::new(),
            imported_profiles: Default::default(),
        }
    }
}

/// A batch can finish after the preview has changed. Remember which pixels
/// failed without retaining the images of every frame in the batch.
pub(crate) struct FailedScan {
    image: std::sync::Weak<Rgb32f>,
    hash: lightcraft_preview::Hash128,
}

impl FailedScan {
    pub(crate) fn of(image: &Arc<Rgb32f>) -> Self {
        Self { image: Arc::downgrade(image), hash: scan_fingerprint(image) }
    }

    fn matches(&self, image: &Arc<Rgb32f>) -> bool {
        self.image.ptr_eq(&Arc::downgrade(image)) || self.hash == scan_fingerprint(image)
    }
}

/// A cached preview (or a built-in scene) is still available. A detached
/// file scan may only be reused after reading it and comparing the pixels.
pub(crate) enum FlatScan {
    Available,
    Check(lightcraft_preview::Hash128),
}

/// The same pixels in floats, as a preview's are held (two half-float pictures are not compared).
fn same_floats(a: &SourcePixels, b: &SourcePixels) -> bool {
    a.as_f32().zip(b.as_f32()).is_some_and(|(a, b)| **a == **b)
}

/// What identifies a scan's pixels without holding them ([`MediaCache::remember_unmeasurable_frame`]).
pub(crate) fn scan_fingerprint(image: &Rgb32f) -> lightcraft_preview::Hash128 {
    let mut h = Hasher128::new();
    h.u64(image.width as u64).u64(image.height as u64);
    let mut buf = Vec::with_capacity(4096 * 12);
    for chunk in image.data.chunks(4096) {
        buf.clear();
        buf.extend(chunk.iter().flatten().flat_map(|v| v.to_le_bytes()));
        h.update(&buf);
    }
    h.finish()
}

/// Memory for rendered previews out of the cache share: a quarter of it, so a big budget keeps
/// a whole shoot's previews (a 20 GB budget holds about 230 standard previews, or 1 500 loupe
/// renders at 1 200 px), and at least [`RENDERED_MEM_BYTES`] where the share allows.
pub(crate) fn rendered_budget(share: usize) -> usize {
    (share / 4).max(RENDERED_MEM_BYTES.min(share / 2))
}

/// Bytes the kept facts ([`KeptFacts`]) may take: mostly mattes and local tone tables (an iPhone ProRAW's are a few MB),
/// the rest a few KB a photo.
const KEPT_FACTS_BYTES: usize = 32 << 20;

/// What a decode of a photo found besides its pixels (the decoder's facts or a smart preview's stored ones, and the scene
/// level and colour of its picture), kept when the pixels go so that asking for them again decodes nothing. Forgotten
/// with the photo's sources when its file changes ([`MediaCache::forget`]) or the library does.
#[derive(Clone)]
pub(super) struct KeptFacts {
    /// The facts, on an empty picture.
    pub source: DecodedSource,
    /// [`crate::Session::scene_level_of`] and [`crate::Session::scene_colour_of`] of the decoded picture.
    pub level: Option<[f32; 9]>,
    pub colour: Option<Vec<Option<[f32; 3]>>>,
}

impl MediaCache {
    /// Keep rendered thumbnails on disk in `dir` as well. The cache this replaces is retired
    /// (its files stay): render jobs still holding it can't write through it any more, even
    /// into a directory a later clear emptied (`dir` may be the same one). A `chosen` folder
    /// (the user's, not the library's own) is never created: while it is missing, thumbnails
    /// are kept in memory only. `gate` is asked before the cache changes its folder
    /// (`lightcraft_preview::DiskCache::set_gate`).
    pub fn attach_disk_cache(&mut self, dir: &std::path::Path, disk_bytes: u64, chosen: bool, gate: Option<WriteGate>) {
        self.rendered.retire();
        let disk = if chosen { DiskCache::chosen(dir, disk_bytes) } else { DiskCache::new(dir, disk_bytes) };
        if let Some(gate) = gate {
            disk.set_gate(gate);
        }
        self.rendered = Arc::new(PreviewCache::with_disk_cache(rendered_budget(self.budget), disk));
    }

    /// Change the disk budget of the cache in `dir`: in place when that cache is attached (its
    /// thumbnails are keyed by content, so they and the textures shown from them stay valid,
    /// and the same cache object keeps its generation), else attach it (with `gate`).
    pub fn set_disk_cache_bytes(&mut self, dir: &std::path::Path, disk_bytes: u64, chosen: bool, gate: Option<WriteGate>) {
        match self.rendered.disk().filter(|d| d.dir() == dir) {
            Some(d) => d.set_budget(disk_bytes),
            None => self.attach_disk_cache(dir, disk_bytes, chosen, gate),
        }
    }

    /// Forget every decoded source and what the decodes found (photo ids changed meaning, e.g. another library was opened).
    pub fn clear_sources(&mut self) {
        self.release_sources();
        self.kept = Lru::new(KEPT_FACTS_BYTES);
        self.facts.clear_memo();
    }

    /// Drop every decoded picture (memory is short), keeping what the decodes of recently asked photos found (their
    /// facts, kept when a frontend asked for them): asked again, they answer without a decode.
    pub fn release_sources(&mut self) {
        self.settings_hashes = SettingsHashes::default();
        self.thumbs = Lru::new(THUMB_SOURCE_BYTES.min(self.budget));
        self.previews.clear();
        self.unmeasurable_scans.clear();
        self.full.clear();
    }

    /// Keep the facts of `id`'s cached source past [`Self::release_sources`], with its picture's scene `level` and
    /// `colour`. Nothing to keep for a source with no facts; facts already kept for the same kind of source (decoded or
    /// a smart preview) stay as they are.
    pub(super) fn keep_facts(&mut self, id: PhotoId, level: Option<[f32; 9]>, colour: Option<Vec<Option<[f32; 3]>>>) {
        let Some(s) = self.cached_source(id).filter(|s| s.info.is_some() || s.from_proxy) else { return };
        // (no gain map: only an HDR render of the pixels reads it, and it is the size of a picture)
        let info = s.info.clone().map(|i| SourceInfo { hdr_gain: None, ..i });
        let source = DecodedSource {
            info,
            camera_tone: s.camera_tone,
            camera_match: s.camera_match.clone(),
            local_tone: s.local_tone.clone(),
            camera_profile: s.camera_profile.clone(),
            outliers: s.outliers,
            lens: s.lens,
            from_proxy: s.from_proxy,
            reduced: s.reduced,
            ..DecodedSource::new(Arc::new(Rgb32f::new(0, 0)), None)
        };
        let colour_bytes = colour.as_ref().map_or(0, |c| c.len() * std::mem::size_of::<Option<[f32; 3]>>());
        let cost = source.bytes().saturating_add(colour_bytes);
        if cost <= KEPT_FACTS_BYTES {
            self.kept.insert(id, KeptFacts { source, level, colour }, cost);
        }
    }

    /// Whether `id`'s cached source has its facts kept already (marking them used).
    pub(super) fn facts_kept(&mut self, id: PhotoId) -> bool {
        let Some(proxy) = self.cached_source(id).map(|s| s.from_proxy) else { return false };
        self.kept.get(&id).is_some_and(|k| k.source.from_proxy == proxy)
    }

    /// The facts kept for `id` ([`Self::keep_facts`]).
    pub(super) fn kept_facts(&self, id: PhotoId) -> Option<&KeptFacts> {
        self.kept.peek(&id)
    }

    /// How many full-resolution originals to keep at once (at least one). Compare and Reference
    /// views zoomed to 1:1 cut windows from two photos' originals: with room for one, every window
    /// render of one side would evict the other side's original and decode its own again. Lowering
    /// it drops the least recently used originals at once.
    pub fn set_full_capacity(&mut self, n: usize) {
        self.full_capacity = n.max(1);
        self.trim_full();
    }

    /// The photo the loupe shows (the frontend sets it every frame; `None` in other views). Its original stays
    /// even over budget: a 64 MP original (400 MB in half floats, 797 MB as floats) is half the default share or more, and evicting it
    /// made every pan of a zoomed view decode the raw again. Showing another photo lets it go at once.
    pub fn set_on_screen(&mut self, id: Option<PhotoId>) {
        if self.on_screen != id {
            self.on_screen = id;
            self.enforce_budget();
        }
    }

    fn trim_full(&mut self) {
        while self.full.len() > self.full_capacity {
            let oldest = self.full.iter().enumerate().min_by_key(|(_, e)| e.2).map(|(i, _)| i).unwrap_or(0);
            self.full.remove(oldest);
        }
    }

    /// Bytes the caches may hold together.
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// Change the bytes the caches may hold together, evicting at once if needed.
    pub fn set_budget(&mut self, bytes: usize) {
        self.budget = bytes;
        self.thumbs.set_budget(THUMB_SOURCE_BYTES.min(bytes));
        self.rendered.set_mem_budget(rendered_budget(bytes));
        self.enforce_budget();
    }

    /// Bytes held by decoded sources and rendered previews in memory.
    pub fn held(&self) -> usize {
        let (t, p, f) = self.usage();
        t.bytes + p.bytes + f.bytes + self.rendered.mem_usage().1
    }

    /// Evict least recently used entries across the source caches and the rendered previews
    /// until they fit the budget. The newest preview-level source (the photo on screen, or the
    /// one just decoded) is never evicted here, nor is the original of the photo on screen
    /// ([`Self::set_on_screen`]).
    pub fn enforce_budget(&mut self) {
        // The on-screen original is never evicted here, so it does not count either: counted, a 64 MP original (760 MiB)
        // nearly fills the default share (768 MiB) alone and everything else went instead — the photo's preview and
        // thumbnail sources and the neighbours' were decoded again from the raw on every edit, zoom-out and step.
        let pinned: usize = self.full.iter().filter(|e| Some(e.0) == self.on_screen).map(|e| e.1.bytes()).sum();
        let mut held = self.held().saturating_sub(pinned);
        while held > self.budget {
            let newest_preview = self.previews.iter().map(|e| e.2).max();
            let candidates = [
                self.thumbs.oldest_tick().map(|t| (t, 0)),
                self.previews.iter().filter(|e| Some(e.2) != newest_preview).map(|e| e.2).min().map(|t| (t, 1)),
                self.full.iter().filter(|e| Some(e.0) != self.on_screen).map(|e| e.2).min().map(|t| (t, 2)),
                self.rendered.oldest_tick().map(|t| (t, 3)),
            ];
            let Some((tick, which)) = candidates.into_iter().flatten().min() else { break };
            let freed = match which {
                0 => self.thumbs.pop_oldest(),
                1 => self.previews.iter().position(|e| e.2 == tick).map(|i| self.previews.remove(i).1.bytes()),
                2 => self.full.iter().position(|e| e.2 == tick).map(|i| self.full.remove(i).1.bytes()),
                _ => self.rendered.evict_oldest(),
            };
            match freed {
                Some(b) if b > 0 => held = held.saturating_sub(b),
                _ => break,
            }
        }
    }

    /// The decoded source of `id` at `level`, in floats (one held in half floats is widened: for small levels).
    pub fn get(&mut self, id: PhotoId, level: SourceLevel) -> Option<Arc<Rgb32f>> {
        self.get_source(id, level).map(|s| s.image.to_f32())
    }

    pub(super) fn get_source(&mut self, id: PhotoId, level: SourceLevel) -> Option<DecodedSource> {
        match level {
            SourceLevel::Thumb => self.thumbs.get(&id).cloned(),
            SourceLevel::Preview => self.previews.iter_mut().find(|e| e.0 == id).map(|e| {
                e.2 = lightcraft_preview::next_tick();
                e.1.clone()
            }),
            SourceLevel::Full => self.full.iter_mut().find(|e| e.0 == id).map(|e| {
                e.2 = lightcraft_preview::next_tick();
                e.1.clone()
            }),
        }
    }

    /// Prefer a cached source with decoder facts, preserving thumbnail/preview/full priority, developed with any camera
    /// profile and lens.
    pub(super) fn cached_source(&self, id: PhotoId) -> Option<&DecodedSource> {
        self.cached_source_for(id, None)
    }

    /// [`Self::cached_source`] among the sources developed with `made` (`Some`: the photo's imported camera profile
    /// tag, [`Self::camera_profile_of`], or none, and the profile chosen by hand, [`chosen_lens`], or none; `None`:
    /// any): one made with another has its own facts.
    fn cached_source_for(&self, id: PhotoId, made: Option<(Option<&str>, Option<&EmbeddedLens>)>) -> Option<&DecodedSource> {
        let cached = || {
            self.thumbs
                .peek(&id)
                .into_iter()
                .chain(self.previews.iter().filter(|e| e.0 == id).map(|e| &e.1))
                .chain(self.full.iter().filter(|e| e.0 == id).map(|e| &e.1))
                .filter(move |s| made.is_none_or(|(profile, lens)| s.camera_profile.as_deref() == profile && s.fits_lens(lens)))
        };
        cached().find(|s| s.info.is_some()).or_else(|| cached().next())
    }

    /// The decoder's cached facts, else the kept ones, else `header` (with a smart preview's stored camera tone curve).
    /// Only sources developed with `profile` (the photo's imported camera profile tag, [`Self::camera_profile_of`], or
    /// none) and with the profile chosen by hand `lens` ([`chosen_lens`]) count: one made with another has its facts.
    pub(super) fn source_facts(&self, id: PhotoId, header: SourceInfo, profile: Option<&str>, lens: Option<&EmbeddedLens>) -> SourceInfo {
        let kept = || self.kept.peek(&id).map(|k| &k.source).filter(|s| s.camera_profile.as_deref() == profile && s.fits_lens(lens));
        match self.cached_source_for(id, Some((profile, lens))).or_else(kept) {
            Some(s) => s.info_or(header),
            None => header,
        }
    }

    pub fn insert(&mut self, id: PhotoId, level: SourceLevel, img: Arc<Rgb32f>) {
        self.insert_source(id, level, DecodedSource::new(img, None));
    }

    /// A decoded source with what the decoder reported about it (tests: photos of another as-shot white).
    #[cfg(test)]
    pub(crate) fn insert_with_info(&mut self, id: PhotoId, level: SourceLevel, img: Arc<Rgb32f>, info: lightcraft_pipeline::SourceInfo) {
        self.insert_source(id, level, DecodedSource::new(img, Some(info)));
    }

    pub(crate) fn unmeasurable(&self, id: PhotoId, frame: super::NegativeFrame) -> bool {
        self.unmeasurable_preview(id, frame).is_some() || self.unmeasurable_scans.get(&id).is_some_and(|(failed, _)| *failed == frame)
    }

    pub(crate) fn unmeasurable_preview(&self, id: PhotoId, frame: super::NegativeFrame) -> Option<&Arc<Rgb32f>> {
        self.previews.iter().find(|entry| entry.0 == id && entry.3 == Some(frame)).and_then(|entry| entry.1.image.as_f32())
    }

    pub(crate) fn flat_scan(&mut self, photo: &Photo, frame: super::NegativeFrame) -> Option<FlatScan> {
        if !self.unmeasurable(photo.id, frame) {
            return None;
        }
        if self.has_source(photo.id, SourceLevel::Preview) {
            // A changed camera profile or raw decode setting can disqualify this preview.
            return matches!(self.source_ref(photo, SourceLevel::Preview), SourceRef::Loaded(_)).then_some(FlatScan::Available);
        }
        match photo.source {
            Source::Demo { .. } => Some(FlatScan::Available),
            Source::File { .. } => self.unmeasurable_scans.get(&photo.id).map(|(_, hash)| FlatScan::Check(*hash)),
        }
    }

    /// Retry after a change of raw decode inputs or conversion state.
    pub(crate) fn forget_unmeasurable(&mut self, id: PhotoId) {
        for entry in self.previews.iter_mut().filter(|e| e.0 == id) {
            entry.3 = None;
        }
        self.unmeasurable_scans.remove(&id);
    }

    /// [`Self::remember_unmeasurable`] for a failure found on a read that may not be in the cache: it holds whether
    /// or not the photo has a cached preview, until one with other pixels than `scan` ([`scan_fingerprint`]) arrives.
    pub(crate) fn remember_unmeasurable_frame(&mut self, id: PhotoId, frame: super::NegativeFrame, scan: &FailedScan) {
        if let Some(entry) = self.previews.iter().find(|e| e.0 == id)
            && !entry.1.image.as_f32().is_some_and(|held| scan.matches(held))
        {
            return;
        }
        self.unmeasurable_scans.insert(id, (frame, scan.hash));
    }

    pub(crate) fn remember_unmeasurable(&mut self, id: PhotoId, image: &Arc<Rgb32f>, frame: super::NegativeFrame) {
        if let Some(entry) = self.previews.iter_mut().find(|e| e.0 == id && e.1.image.as_f32().is_some_and(|held| Arc::ptr_eq(held, image))) {
            entry.3 = Some(frame);
        }
    }

    pub(crate) fn insert_source(&mut self, id: PhotoId, level: SourceLevel, img: DecodedSource) {
        let tick = lightcraft_preview::next_tick();
        match level {
            SourceLevel::Thumb => {
                let cost = img.bytes();
                self.thumbs.insert(id, img, cost);
            }
            SourceLevel::Preview => {
                // source_now reinserts even a cache hit, and a decode of the same file gives equal pixels in a new
                // allocation. Only those pixels keep the result (the same allocation needs no comparison).
                let failed = self
                    .previews
                    .iter()
                    .find(|e| e.0 == id && (e.1.image.ptr_eq(&img.image) || (e.3.is_some() && same_floats(&e.1.image, &img.image))))
                    .and_then(|e| e.3);
                if let Some((_, scan)) = self.unmeasurable_scans.get(&id)
                    && !self.previews.iter().any(|e| e.0 == id && e.1.image.ptr_eq(&img.image))
                    && !img.image.as_f32().is_some_and(|new| *scan == scan_fingerprint(new))
                {
                    self.unmeasurable_scans.remove(&id);
                }
                self.previews.retain(|e| e.0 != id);
                self.previews.push((id, img, tick, failed));
                let cap = if self.preview_capacity == 0 { 4 } else { self.preview_capacity };
                while self.previews.len() > cap {
                    let oldest = self.previews.iter().enumerate().min_by_key(|(_, e)| e.2).map(|(i, _)| i).unwrap_or(0);
                    self.previews.remove(oldest);
                }
            }
            SourceLevel::Full => {
                self.full.retain(|e| e.0 != id);
                self.full.push((id, img, tick));
                self.trim_full();
            }
        }
        self.enforce_budget();
    }

    /// Forget a photo's decoded sources and what they found (e.g. after its file changed).
    pub fn forget(&mut self, id: PhotoId) {
        self.kept.remove(&id);
        self.facts.forget(id);
        self.thumbs.remove(&id);
        self.previews.retain(|e| e.0 != id);
        self.unmeasurable_scans.remove(&id);
        self.full.retain(|e| e.0 != id);
    }

    /// A preview of `id` came down from the sync server: a host that remembers a render that failed for want of
    /// it must try again ([`MediaCache::take_arrived`]). Nothing about the photo or the library changed, and
    /// bumping the library's revision for each of hundreds of previews would redo every list of it.
    pub fn note_arrived(&mut self, id: PhotoId) {
        if self.arrived.len() < ARRIVED_MAX {
            self.arrived.push(id);
        } else {
            self.arrived_all = true;
        }
    }

    /// `id`'s previews were built again on this device: renders of the old ones are stale, and a host draws its
    /// thumbnail again ([`MediaCache::take_rebuilt`]).
    pub fn note_rebuilt(&mut self, id: PhotoId) {
        self.forget(id);
        *self.preview_gen.entry(id).or_default() += 1;
        if self.rebuilt.len() < ARRIVED_MAX {
            self.rebuilt.push(id);
        }
    }

    /// The table of `id`'s look came (an app pack's look fetched after the photo was drawn without it), or another table
    /// took its place: a host draws its thumbnail again ([`MediaCache::take_rebuilt`]; its render key changed with the
    /// table, [`MediaCache::camera_profile_salt`]).
    /// Past what is kept, every thumbnail a host remembers is asked for again.
    pub fn note_look_arrived(&mut self, id: PhotoId) {
        if self.rebuilt.len() < ARRIVED_MAX {
            self.rebuilt.push(id);
        } else {
            self.arrived_all = true;
        }
    }

    /// The photos whose previews were built again since the last call.
    pub fn take_rebuilt(&mut self) -> Vec<PhotoId> {
        std::mem::take(&mut self.rebuilt)
    }

    /// How many times `id`'s previews were built again this session (0: never), for its render key.
    pub fn preview_gen(&self, id: PhotoId) -> u64 {
        self.preview_gen.get(&id).copied().unwrap_or(0)
    }

    /// The photos whose preview came down since the last call; `None`: more than are kept, so all of them may have.
    pub fn take_arrived(&mut self) -> Option<Vec<PhotoId>> {
        let all = std::mem::take(&mut self.arrived_all);
        let ids = std::mem::take(&mut self.arrived);
        (!all).then_some(ids)
    }

    /// (decoded thumbnail sources, bytes).
    pub fn source_usage(&self) -> (usize, usize) {
        (self.thumbs.len(), self.thumbs.cost())
    }

    /// Whether the decoded source of `id` at `level` is held.
    pub fn has_source(&self, id: PhotoId, level: SourceLevel) -> bool {
        match level {
            SourceLevel::Thumb => self.thumbs.contains(&id),
            SourceLevel::Preview => self.previews.iter().any(|e| e.0 == id),
            SourceLevel::Full => self.full.iter().any(|e| e.0 == id),
        }
    }

    /// Decoded sources held: (thumbnail level, preview level, full size).
    pub fn usage(&self) -> (crate::memory::Usage, crate::memory::Usage, crate::memory::Usage) {
        use crate::memory::Usage;
        let previews = Usage::new(self.previews.len(), self.previews.iter().map(|e| e.1.bytes()).sum());
        let full = Usage::new(self.full.len(), self.full.iter().map(|e| e.1.bytes()).sum());
        (Usage::new(self.thumbs.len(), self.thumbs.cost()), previews, full)
    }

    /// What a render of photo `id` with settings `s` adds to its identity for the denoised picture it will use: 0 unless
    /// it uses one (the Denoise amount is above 0 and the photo has a cached denoised picture).
    pub fn denoise_salt(&self, id: PhotoId, s: &DevelopSettings) -> u64 {
        match self.denoise.spec(id) {
            Some(spec) if s.denoise_amount() > 0.0 => Hasher128::new().str(&spec.key).finish().0 as u64 | 1,
            _ => 0,
        }
    }

    /// How to load photo `p` at `level`: from the cache when its source is there, else from its file (with its denoised
    /// picture beside it when it has one), its smart preview or the demo scene.
    pub fn source_ref(&mut self, p: &Photo, level: SourceLevel) -> SourceRef {
        self.source_ref_with(p, level, true)
    }

    /// [`Self::source_ref`] that never takes a decoded source from memory: for a job that needs something the cached
    /// one lacks (an export, whose denoised picture is made when it runs).
    pub fn source_ref_uncached(&mut self, p: &Photo, level: SourceLevel) -> SourceRef {
        self.source_ref_with(p, level, false)
    }

    /// [`Self::source_ref`] without the photo's imported camera profile (keeping its denoised picture): a smart
    /// preview keeps the file's own colour, and a cached source developed with the profile doesn't stand in for it.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn source_ref_without_profile(&mut self, p: &Photo, level: SourceLevel) -> SourceRef {
        self.source_ref_for(p, level, true, None)
    }

    fn source_ref_with(&mut self, p: &Photo, level: SourceLevel, cached: bool) -> SourceRef {
        let wanted = self.camera_profile_of(p);
        self.source_ref_for(p, level, cached, wanted)
    }

    /// [`Self::source_ref_with`] developed with camera profile `wanted` (none: the file's own colour).
    fn source_ref_for(&mut self, p: &Photo, level: SourceLevel, cached: bool, wanted: Option<(String, Arc<DcpProfile>)>) -> SourceRef {
        let mut r = self.source_ref_plain(p, level, cached, wanted);
        if let (SourceRef::File { denoise, .. }, Some((spec, loader))) = (&mut r, self.denoise.get(p.id)) {
            *denoise = Some((spec.clone(), loader.clone()));
        }
        // a clip with a poster frame of its own is loaded at that time, and one with a log profile read with it (the loader
        // reads both off the path)
        let (cover, log) = (clip_cover(p), clip_log(p));
        if let SourceRef::File { path, .. } = &mut r
            && (cover.is_some() || log.is_some())
        {
            *path = crate::files::clip_path(path, cover, log);
        }
        r
    }

    /// Is photo `p`'s original known to be missing (cached answer only)?
    fn original_offline(&self, p: &Photo) -> bool {
        matches!(&p.source, Source::File { path } if self.availability.is_offline(path))
    }

    fn source_ref_plain(&mut self, p: &Photo, level: SourceLevel, cached: bool, wanted: Option<(String, Arc<DcpProfile>)>) -> SourceRef {
        let outliers = p.develop.removes_hot_pixels();
        let lens = chosen_lens(p);
        // (a source developed with another camera profile, or none, doesn't stand in; a smart preview
        // has no camera profile, so a cached proxy source only stands in while the original is offline —
        // both profiles being none is not a match)
        if cached
            && let Some(a) = self
                .get_source(p.id, level)
                .filter(|a| a.fits_outliers(outliers) && a.fits_lens(lens.as_deref()) && self.cached_source_stands_in(a, p, wanted.as_ref()))
        {
            return SourceRef::Loaded(Box::new(a));
        }
        // a thumbnail of a photo whose preview or full source is decoded (the one in the loupe) is cut from it; not
        // with a denoised picture, which the thumbnail would lose, nor from one decoded with another camera profile
        if cached
            && level == SourceLevel::Thumb
            && self.denoise.spec(p.id).is_none()
            && let Some(big) = [SourceLevel::Preview, SourceLevel::Full].into_iter().find_map(|level| {
                self.get_source(p.id, level)
                    .filter(|b| b.fits_outliers(outliers) && b.fits_lens(lens.as_deref()) && self.cached_source_stands_in(b, p, wanted.as_ref()))
            })
        {
            return SourceRef::Fit { from: Box::new(big), max_edge: level.max_edge() };
        }
        // Procedural scenes have a nominal size: "full" is that size, not unbounded.
        let max_edge = level.max_edge().min(match (&p.source, level) {
            (Source::Demo { .. }, SourceLevel::Full) => p.width.max(p.height).max(1) as usize,
            _ => usize::MAX,
        });
        // the original is offline: its smart preview, when there is one. Only cached answers are
        // used here (no file-system call on the UI thread in the app); an original not known to
        // be offline is tried first and its smart preview is the render worker's fallback.
        #[cfg(not(target_arch = "wasm32"))]
        if let (Source::File { path }, Some(dir)) = (&p.source, &self.smart_dir) {
            // synced, with the original on the server only: what was downloaded of it (sync keeps its previews unsharded)
            if path.starts_with(lightcraft_catalog::sync::PATH_PREFIX) {
                let smart = dir.join(crate::smart::synced_file_name(p));
                return SourceRef::Synced { smart, mini: dir.join(crate::cloud_sync::mini_file_name(p)), max_edge };
            }
            let sp = crate::smart::PreviewPath::new(dir, p);
            // Jobs for an entire selection can queue at once. Check only the route here and
            // decode the pixels on the worker after the rendered-cache lookup.
            if self.availability.is_offline(path) {
                let usable = if self.smart_availability.is_background() { self.smart_availability.exists(dir, p) } else { sp.has_candidate() };
                if usable {
                    return SourceRef::Smart { path: sp, decoded: None };
                }
            }
            let mut r = self.origin_ref(&p.source, max_edge, Some((p.width, p.height)));
            if let SourceRef::File { fallback, camera_profile, outliers: o, lens: l, .. } = &mut r {
                *fallback = Some(sp);
                *camera_profile = wanted;
                *o = outliers;
                *l = lens;
            }
            return r;
        }
        // the original isn't in this browser but its preview is (up to the preview's own size)
        if level != SourceLevel::Full
            && let Source::File { path } = &p.source
            && path.starts_with(lightcraft_catalog::sync::PATH_PREFIX)
            && let (Some(hook), Some(key)) = (&self.proxy_bytes, crate::cloud_sync::blob_key(p))
            && let Some(bytes) = hook(&key, max_edge)
        {
            return SourceRef::Bytes { bytes, max_edge };
        }
        let mut r = self.origin_ref(&p.source, max_edge, Some((p.width, p.height)));
        if let SourceRef::File { camera_profile, outliers: o, lens: l, .. } = &mut r {
            *camera_profile = wanted;
            *o = outliers;
            *l = lens;
        }
        r
    }

    /// `info` with a snapshot of this session's imported creative profiles: what a render job built now resolves an
    /// imported profile with, whatever the session holds when the job runs.
    pub fn with_profiles(&self, info: SourceInfo) -> SourceInfo {
        SourceInfo { profiles: self.imported_profiles.clone(), ..info }
    }

    /// [`Self::with_profiles`] for a render of photo `p`: without the profiles made for another camera than its own
    /// (`crs:CameraModelRestriction`).
    pub fn with_profiles_for(&self, p: &Photo, info: SourceInfo) -> SourceInfo {
        SourceInfo { profiles: self.imported_profiles.for_camera(crate::presets::photo_camera(&p.meta)), ..info }
    }

    /// [`Self::with_profiles_for`] for a job whose settings are fixed and name profile `id` (a variant tile of the
    /// profile and preset browsers): only that profile is in its snapshot, looked up, so a browser of many tiles
    /// never builds the photo's whole catalogue per tile.
    pub fn with_profile_for(&self, p: &Photo, id: &str, info: SourceInfo) -> SourceInfo {
        SourceInfo { profiles: self.imported_profiles.for_profile(id, crate::presets::photo_camera(&p.meta)), ..info }
    }

    /// The imported camera profile photo `p` develops with, when its profile setting names one this library has: what a
    /// source decoded with it is tagged with (its id and the file's fingerprint), and the profile.
    pub fn camera_profile_of(&self, p: &Photo) -> Option<(String, Arc<DcpProfile>)> {
        self.camera_profile_named(&p.develop.profile.id)
    }

    /// [`MediaCache::camera_profile_of`] for the profile setting `id`.
    pub fn camera_profile_named(&self, id: &str) -> Option<(String, Arc<DcpProfile>)> {
        if !crate::cmd::dcp_profiles::is_dcp_id(id) {
            return None;
        }
        self.camera_profiles.get(id).map(|d| (format!("{id}#{:016x}", d.fingerprint), d.profile.clone()))
    }

    /// Every imported camera profile as [`MediaCache::camera_profile_named`] gives it, by id: what an import's worker
    /// decodes with, as the session would.
    pub(crate) fn camera_profiles_by_id(&self) -> HashMap<String, (String, Arc<DcpProfile>)> {
        self.camera_profiles.keys().filter_map(|id| self.camera_profile_named(id).map(|found| (id.clone(), found))).collect()
    }

    /// What the imported camera profiles decode to, as one number: it changes when a profile is added, removed or
    /// replaced by other data under the same id, whatever the catalog did.
    pub fn camera_profiles_stamp(&self) -> u64 {
        self.camera_profiles.iter().fold(0u64, |a, (id, d)| a.wrapping_add(Hasher128::new().str(id).u64(d.fingerprint).finish().0 as u64))
    }

    /// What a render with profile `profile_id` adds to its cache keys: the imported camera profile's fingerprint, or
    /// the fingerprint of what an imported creative profile (`.cube` LUT, profile read from XMP) renders with in
    /// [`Self::imported_profiles`] (the same for the same content, so a profile imported again unchanged keeps its
    /// cached renders, and a new one when it is replaced or removed); 0 for any other profile and for a camera
    /// profile this library no longer has (it renders without it), and for a creative profile made for another camera
    /// than photo `p`'s (it renders without it). A render job reads it while it takes its snapshot of the imported
    /// profiles ([`Self::with_profiles_for`]), so its key and its pixels come from the same content. A LUT
    /// profile not among them (an app pack's look) adds its table's stamp (`lut::stamp`: 0 for a table in memory, the file's length and time for an app
    /// pack's table, so a table replaced under the same look draws its photos again), and one with no table registered
    /// (an app pack's look not fetched yet) a value of its own: the picture drawn without the table is not the one the
    /// profile makes once the table is here.
    pub fn camera_profile_salt(&self, p: &Photo, profile_id: &str) -> u128 {
        if self.imported_profiles.get(profile_id).is_some() {
            return self.imported_profiles.fingerprint_for(profile_id, crate::presets::photo_camera(&p.meta));
        }
        if lightcraft_pipeline::lut::is_lut_profile(profile_id) {
            return u128::from(lightcraft_pipeline::lut::stamp(profile_id).unwrap_or(crate::cmd::packs::NO_TABLE_SALT));
        }
        if !crate::cmd::dcp_profiles::is_dcp_id(profile_id) {
            return 0;
        }
        self.camera_profiles.get(profile_id).map_or(0, |d| u128::from(d.fingerprint))
    }

    /// Whether `a` was decoded as settings of photo `p` that have the profile setting `profile_id` need: with the camera
    /// profile it names and the lens chosen by hand for `p` (a raw's Remove Hot Pixels, which moves a single photosite,
    /// is not asked). The import look of a photo may name another camera profile than its settings do.
    pub(crate) fn decoded_fits(&self, a: &DecodedSource, p: &Photo, profile_id: &str) -> bool {
        let wanted = self.camera_profile_named(profile_id);
        a.camera_profile.as_deref() == wanted.as_ref().map(|(id, _)| id.as_str()) && a.fits_lens(chosen_lens(p).as_deref())
    }

    /// A cached decoded source may stand in for photo `p` developed with camera profile `wanted`.
    /// A source decoded from a smart preview only stands in while the original is offline: its
    /// camera profile is also none, so a profile match would keep the proxy after the drive returns.
    fn cached_source_stands_in(&self, a: &DecodedSource, p: &Photo, wanted: Option<&(String, Arc<DcpProfile>)>) -> bool {
        if a.from_proxy { self.original_offline(p) } else { a.camera_profile.as_deref() == wanted.map(|(id, _)| id.as_str()) }
    }

    /// How to load photo `p`'s original at most `max_edge` pixels long, with the photo's Remove Hot
    /// Pixels setting and its profile chosen by hand (the opening smart-preview refresh must not drop either).
    pub fn origin_ref_of(&mut self, p: &Photo, max_edge: usize) -> SourceRef {
        let mut r = self.origin_ref(&p.source, max_edge, Some((p.width, p.height)));
        if let SourceRef::File { outliers: o, lens, .. } = &mut r {
            *o = p.develop.removes_hot_pixels();
            *lens = chosen_lens(p);
        }
        r
    }

    /// How to load `origin` at most `max_edge` pixels long, ignoring decoded sources in memory (a
    /// render worker in another wasm instance builds its sources from this). `catalogued`: the size of the photo it is the
    /// original of, which says the frame a raw is developed in (`None` for a file that is no photo's).
    pub fn origin_ref(&mut self, origin: &Source, max_edge: usize, catalogued: Catalogued) -> SourceRef {
        match origin {
            Source::Demo { scene } => {
                if self.scenes.is_empty() {
                    self.scenes = lightcraft_scenes::demo_library();
                }
                match self.scenes.iter().find(|s| s.id == *scene) {
                    Some(s) => SourceRef::Demo { scene: Box::new(s.clone()), max_edge },
                    None => SourceRef::File {
                        path: format!("demo:{scene}"),
                        max_edge,
                        loader: None,
                        fallback: None,
                        denoise: None,
                        reduced: None,
                        catalogued,
                        camera_profile: None,
                        outliers: false,
                        compact: None,
                        lens: None,
                    },
                }
            }
            // (the whole original, held in half floats where this host can load it so: a deep export reads floats,
            // `Session::export_job`)
            Source::File { path } => SourceRef::File {
                path: path.clone(),
                max_edge,
                loader: self.file_loader.clone(),
                fallback: None,
                denoise: None,
                camera_profile: None,
                outliers: false,
                lens: None,
                reduced: None,
                catalogued,
                compact: self.compact_loader.clone().filter(|_| max_edge == usize::MAX),
            },
        }
    }
}

/// The profile chosen by hand for photo `p` ([`lightcraft_develop::LensSource::Chosen`], issue #1049), which its raw is
/// decoded with ([`super::RawDecode::lens`]); `None` for a profile the file or the lens database gave it.
pub fn chosen_lens(p: &Photo) -> Option<Box<EmbeddedLens>> {
    p.embedded_lens.clone().filter(|l| l.source == lightcraft_develop::LensSource::Chosen)
}
