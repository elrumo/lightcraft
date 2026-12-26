use super::facts_store::{Need, StoredFacts};
use super::quick::{QuickJob, content_key, embedded_thumb_key, source_info};
use super::render::{OriginalKeys, RenderJob, RenderResult};
use super::settings_hash::with_process;
use super::source::{
    DecodedSource, PreviewLoader, RENDER_CACHE_VERSION, SourceLevel, SourceRef, THUMB_SIZES, ThumbAsk, face_edge, source_edge_needed, thumb_bucket,
};
use super::{Arc, DevelopSettings, Hash128, Hasher128, MediaKind, Op, Photo, PhotoId, RenderRequest, Rendered, Rgb32f, Rgba8, Source, SourceInfo};

/// The settings a job develops a photo with: its own edits, the Before look, or a double exposure layer's edits of its own.
pub(crate) enum Look {
    Edited,
    Before,
    Own(Arc<DevelopSettings>),
}

/// Every render uses the same interpretation, including original-cache fallback
/// and relative white balance. Keep the existing decoder-specific ORF identity.
fn render_interpretation(p: &Photo) -> u64 {
    let decoder = super::quick::decoder_key(p);
    if decoder != 0 {
        return decoder;
    }
    // Preserve existing cache hits for sensor raws whose decoder did not change.
    match crate::smart::raw_interpretation(p) {
        Some(false) => Hasher128::new().str("raw-render").u64(0).finish().0 as u64 | 1,
        _ => 0,
    }
}

/// What a profile salt ([`crate::media::MediaCache::camera_profile_salt`]) adds to a 128-bit cache key: its low half, as a camera
/// profile's 64-bit fingerprint always did, and its high half when it has one (an imported creative profile's 128-bit
/// fingerprint), so the keys of renders with a camera profile stay as they were. Nothing for no profile.
fn salt_profile(k: &mut Hasher128, salt: u128) {
    if salt != 0 {
        k.str("dcp").u64(salt as u64);
        let high = (salt >> 64) as u64;
        if high != 0 {
            k.u64(high);
        }
    }
}

/// A profile salt folded into the 64 bits of an in-memory request key.
fn fold_salt(salt: u128) -> u64 {
    salt as u64 ^ (salt >> 64) as u64
}

impl crate::Session {
    /// A legacy Smart Preview can use the catalog's as-shot WB for its pixels. The original's
    /// decoder supplies its own WB, so leave the keys of online RAW sources and renders alone.
    fn smart_wb_key(&self, p: &Photo) -> u64 {
        self.source_wb_key(p, None)
    }

    fn source_wb_key(&self, p: &Photo, source: Option<&SourceRef>) -> u64 {
        let (Some(dir), Source::File { path }) = (&self.media.smart_dir, &p.source) else { return 0 };
        if !p.develops_raw() || p.relative_wb() {
            return 0;
        }
        let offline_proxy = || self.media.availability.is_offline(path) && self.media.smart_availability.exists(dir, p);
        let proxy = match source {
            // A cached image without decoder facts also takes its white balance from the catalog.
            Some(SourceRef::Loaded(decoded) | SourceRef::Fit { from: decoded, .. }) => {
                decoded.from_proxy || (decoded.info.is_none() && offline_proxy())
            }
            Some(SourceRef::Smart { .. }) => true,
            Some(_) => false,
            None => offline_proxy(),
        };
        if !proxy {
            // Keep the original's cached render available when there is no Smart Preview.
            return 0;
        }
        let (temp, tint) = p.as_shot_wb.unwrap_or((5500.0, 0.0));
        let mut key = Hasher128::new();
        key.str("smart-preview-wb").u64(temp.to_bits()).u64(tint.to_bits());
        if p.fitted_look() {
            key.str("legacy-relative-white-balance");
        }
        key.finish().0 as u64 | 1
    }

    fn with_smart_wb(ck: Hash128, smart_wb: u64) -> Hash128 {
        if smart_wb == 0 { ck } else { Hasher128::new().u64(ck.0 as u64).u64((ck.0 >> 64) as u64).str("smart-preview-wb").u64(smart_wb).finish() }
    }

    /// Build a render job for `id` fitting `max_w × max_h`. `before` renders the unedited look.
    pub fn render_job(&mut self, id: PhotoId, max_w: usize, max_h: usize, before: bool, apply_crop: bool) -> Option<RenderJob> {
        self.build_job(id, max_w, max_h, before, apply_crop, None)
    }

    /// A grid/filmstrip thumbnail job: the long edge is rounded up to one of [`THUMB_SIZES`]
    /// (≥ `long_edge`) and the result comes from / goes to the thumbnail cache (memory + disk).
    pub fn thumb_job(&mut self, id: PhotoId, long_edge: usize) -> Option<RenderJob> {
        self.thumb_job_for(id, long_edge, true)
    }

    /// [`Session::thumb_job`] for a cell that is `shown` on screen, or only in the grid's reach (its
    /// preview comes after those on screen).
    pub fn thumb_job_for(&mut self, id: PhotoId, long_edge: usize, shown: bool) -> Option<RenderJob> {
        let job = self.queued_thumb_job_for(id, long_edge, shown)?;
        Some(self.single_job(job))
    }

    /// Keep a synchronous request usable even if its proxy is unlinked before the render.
    /// Batch jobs and the background UI must leave pixel loading to the worker.
    fn single_job(&self, job: RenderJob) -> RenderJob {
        #[cfg(not(target_arch = "wasm32"))]
        let job = {
            let mut job = job;
            if matches!(job.source, SourceRef::Smart { .. })
                && !self.media.smart_availability.is_background()
                && !job.cache_reads().any(|(cache, key)| cache.get_at(job.cache_generation, key).is_some())
                && job.cached_view().is_none()
                && let SourceRef::Smart { path, decoded } = &mut job.source
            {
                *decoded = path.load().ok().map(Box::new);
            }
            job
        };
        job
    }

    /// [`Session::thumb_job`] with the reading of a smart preview left to where the job runs.
    pub(crate) fn queued_thumb_job(&mut self, id: PhotoId, long_edge: usize) -> Option<RenderJob> {
        self.queued_thumb_job_for(id, long_edge, true)
    }

    fn queued_thumb_job_for(&mut self, id: PhotoId, long_edge: usize, shown: bool) -> Option<RenderJob> {
        let b = thumb_bucket(long_edge);
        self.note_thumb_ask(id, shown);
        let mut job = self.build_job(id, b, b, false, true, Some(b))?;
        // (a thumbnail may develop a smaller copy of the raw image that the file keeps)
        if let SourceRef::File { reduced, .. } = &mut job.source {
            reduced.clone_from(&self.media.reduced_loader);
        }
        Some(job)
    }

    /// A synced photo without any preview here was asked for (see [`MediaCache::thumb_asks`]). A host
    /// calls this every frame for each cell it shows that has no picture yet — also when it doesn't build
    /// the cell's render job again, as it doesn't while a render that failed for want of the preview stands
    /// — so the ask lasts exactly as long as the cell is drawn. A photo that has a preview here, or isn't
    /// a synced one, is no ask, and costs a lookup.
    /// (Not while syncing is paused or signed out: the asks would pile up, all as fresh as the last step.)
    pub fn note_thumb_ask(&mut self, id: PhotoId, shown: bool) {
        if self.sync_state().is_none_or(|st| st.config.paused || !st.has_token()) {
            return;
        }
        // (the cell asked a moment ago: no need to look at its files again)
        if let Some(ask) = self.media.thumb_asks.get_mut(&id) {
            self.media.thumb_seq = self.media.thumb_seq.wrapping_add(1);
            *ask = ThumbAsk { tick: self.media.thumb_tick, seq: self.media.thumb_seq, shown };
            return;
        }
        if self.catalog.photo(id).and_then(|p| self.synced_tier(p)) != Some(0) {
            return;
        }
        let m = &mut self.media;
        m.thumb_seq = m.thumb_seq.wrapping_add(1);
        m.thumb_asks.insert(id, ThumbAsk { tick: m.thumb_tick, seq: m.thumb_seq, shown });
    }

    /// A historical edit may need a different denoised source than the one indexed for the live edit.
    ///
    /// `temporary`: the render is a preview of settings the photo may never get (a preset hovered, a thumbnail of a
    /// preset or profile). A picture that differs from the photo's by Remove Hot Pixels alone is then only used when
    /// it is already made: such settings are common, and making it would run the whole model inside the render.
    fn snapshot_source(&mut self, p: &Photo, settings: &Arc<DevelopSettings>, level: SourceLevel, temporary: bool) -> (SourceRef, u64) {
        let mut q = p.clone();
        q.develop = settings.clone();
        // (another model, or Remove Hot Pixels switched the other way, has a denoised picture of its own: #5650)
        let other_model = settings.enhance.denoise_model != p.develop.enhance.denoise_model;
        if settings.denoise_amount() > 0.0 && (other_model || settings.removes_hot_pixels() != p.develop.removes_hot_pixels()) {
            self.denoise_refresh_active(false);
            let make_missing = self.denoise_auto() && (other_model || !temporary);
            let wanted = self.denoise_for_settings(&q, settings, make_missing).ok().flatten();
            let salt = wanted.as_ref().map_or(0, |(s, _)| Hasher128::new().str(&s.key).finish().0 as u64 | 1);
            let mut source = self.media.source_ref_uncached(&q, level);
            if let SourceRef::File { denoise, .. } = &mut source {
                *denoise = wanted;
            }
            (source, salt)
        } else {
            (self.media.source_ref(&q, level), self.media.denoise_salt(p.id, settings))
        }
    }

    fn build_job(
        &mut self,
        id: PhotoId,
        max_w: usize,
        max_h: usize,
        before: bool,
        apply_crop: bool,
        thumb_bucket: Option<usize>,
    ) -> Option<RenderJob> {
        let look = if before { Look::Before } else { Look::Edited };
        let mut job = self.build_plain_job(id, max_w, max_h, look, apply_crop, thumb_bucket)?;
        // (the Before side is the photo without its edits, layers included)
        if !before {
            self.add_layer_jobs(&mut job);
        }
        Some(job)
    }

    /// A double exposure's layers for `job` (card #452): a job of each shown layer's photo, with its own edits and no
    /// layers of its own (so a photo layered over itself, or two double exposures over each other, end there). A layer
    /// whose photo is not in the library, is in Recently Deleted or is a video is left out: the base draws without it,
    /// and `layer.list` says why. Every layer job's key goes into `job`'s keys and its cached thumbnails' keys, so an
    /// edit of a layer's photo shows in the double exposure.
    pub(crate) fn add_layer_jobs(&mut self, job: &mut RenderJob) {
        let s = job.settings.clone();
        if s.exposure_layers.is_empty() || !s.section_enabled("layers") {
            return;
        }
        let mut salt = 0u64;
        // (the first photo layers: words, shapes and drawings among them are a native frontend's)
        for (i, l) in s.exposure_layers.iter().enumerate().filter(|(_, l)| l.is_photo()).take(lightcraft_develop::MAX_EXPOSURE_LAYERS) {
            // (in a group: hidden with it, at its opacity too)
            let l = &lightcraft_develop::layer_in_group(&s.exposure_layers, l);
            if !lightcraft_pipeline::layers::draws(l) {
                continue;
            }
            let lid = PhotoId(l.photo);
            if !self.catalog.photo(lid).is_some_and(|p| !p.deleted && p.kind != MediaKind::Video) {
                continue;
            }
            let aspect = self.slide_photo_aspect(lid).unwrap_or(1.5);
            // (decoded for about the size it is drawn at: the box is set when the job runs, `composite_layers`)
            let k = if l.scale.is_finite() { (l.scale / 100.0).clamp(1.0, 2.0) } else { 1.0 };
            let (w, h) = ((job.request.max_w as f64 * k) as usize, (job.request.max_h as f64 * k) as usize);
            // (a layer with edits of its own for this double exposure is drawn with them; one without follows its photo's)
            let look = match &l.edits {
                Some(own) => {
                    let mut d = (**own).clone();
                    d.exposure_layers.clear();
                    Look::Own(Arc::new(d))
                }
                None => Look::Edited,
            };
            let Some(mut sub) = self.build_plain_job(lid, w.max(1), h.max(1), look, true, None) else { continue };
            if !sub.settings.exposure_layers.is_empty() {
                let mut d = (*sub.settings).clone();
                d.exposure_layers.clear();
                sub.settings = Arc::new(d);
            }
            salt ^= sub.key.rotate_left((i as u32 + 1) * 11);
            job.layers.push(super::render::LayerJob { layer: l.clone(), aspect, job: Box::new(sub) });
        }
        job.key ^= salt;
        if let Some((_, k)) = job.cache.as_mut() {
            k.0 ^= u128::from(salt);
        }
        let larger = job.cache_only.as_mut().and_then(|c| c.larger.as_mut());
        for k in job.cache_larger.iter_mut().chain(&mut job.original_keys.cache).chain(larger) {
            k.0 ^= u128::from(salt);
        }
    }

    fn build_plain_job(
        &mut self,
        id: PhotoId,
        max_w: usize,
        max_h: usize,
        look: Look,
        apply_crop: bool,
        thumb_bucket: Option<usize>,
    ) -> Option<RenderJob> {
        let p = self.catalog.photo(id)?.clone();
        let before = matches!(look, Look::Before);
        // (settings that are not the photo's own: the Before look, or a double exposure layer's)
        let custom = !matches!(look, Look::Edited);
        let settings = match look {
            Look::Before => Arc::new(self.before_settings(&p)),
            Look::Own(s) => s,
            Look::Edited => p.develop.clone(),
        };
        let level = SourceLevel::for_size(if thumb_bucket.is_some() {
            max_w.max(max_h) // (grid thumbnails of tight crops stay cheap)
        } else {
            // the photo fitted into the box, not the box: a tall canvas shows a landscape photo at the
            // canvas's width (an iPad's 2,064 x 2,752 canvas read a 48 MP original for a 2,064 px picture)
            let frame = lightcraft_pipeline::geometry::Frame::with_lens(
                p.width.max(1) as usize,
                p.height.max(1) as usize,
                &settings,
                apply_crop,
                p.embedded_lens.as_deref(),
            );
            let (fw, fh) = frame.fit(max_w, max_h);
            source_edge_needed(&p, &settings, apply_crop, fw.max(fh))
        });
        // the Before side develops with the Before settings' camera profile (or none), not the edit's (a layer's own edits likewise)
        let (source, denoise_salt) = if custom {
            self.snapshot_source(&p, &settings, level, false)
        } else {
            (self.media.source_ref(&p, level), self.media.denoise_salt(id, &settings))
        };
        let request = RenderRequest { apply_crop, ..RenderRequest::fit(max_w, max_h) };
        // the photo id is part of the key: two photos with the same settings and size must not
        // share a result (a view slot showing photo A would otherwise look current for photo B)
        // …and so is the file's content: a file changed on disk (Reload) renders afresh
        let content_key = content_key(&p);
        let source_key = super::quick::source_identity(&p);
        let decoder = render_interpretation(&p);
        // …and, for a synced photo whose original isn't here, which of its previews it has
        let tier = self.synced_tier(&p).unwrap_or(0);
        // …and how many times its previews were built again here (Rebuild Previews)
        let content = (Hasher128::new().str(&content_key).finish().0 as u64)
            ^ u64::from(tier).wrapping_mul(0xd6e8_feb8_6659_fd93)
            ^ self.media.preview_gen(id).wrapping_mul(0xa076_1d64_78bd_642f);
        // Temporary "before" settings (or a layer's own) must not replace the photo's cached develop hash.
        let settings_hash =
            if custom { settings.hash64() ^ crate::files::hot_pixel_key(&settings) } else { self.media.settings_hashes.get(id, &settings) };
        // AI Defringe's correction, when it is on and made: its key is part of the render's
        let ai_defringe = if custom { None } else { self.aidefringe_for_render(&p, &settings, false).ok().flatten() };
        // (an edited clip's thumbnail has a key of its own: not one this engine drew before a frontend drew them, HB-769)
        let edited_clip = !before && p.kind == MediaKind::Video && p.is_edited();
        let salt = denoise_salt
            ^ ai_defringe.as_ref().map_or(0, |a| a.key().rotate_left(11))
            ^ if edited_clip { super::clip_thumbs::EDITED_CLIP_SALT } else { 0 };
        let profile_salt = self.media.camera_profile_salt(&p, &settings.profile.id);
        let lens = super::quick::lens_key(&p);
        let smart_wb = self.source_wb_key(&p, Some(&source));
        let key = settings_hash
            ^ ((max_w as u64) << 40)
            ^ ((max_h as u64) << 20)
            ^ (apply_crop as u64)
            ^ (level as u64) << 60
            ^ id.0.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ content.rotate_left(17)
            ^ salt
            ^ self.denoise.texture_epoch(denoise_salt)
            ^ fold_salt(profile_salt).rotate_left(29)
            ^ lens.rotate_left(37)
            ^ decoder.rotate_left(43)
            ^ smart_wb.rotate_left(47);
        let thumb_key = |b: usize| Self::thumb_key(&p, settings_hash, b, salt, profile_salt);
        let cache = thumb_bucket.map(|b| (self.media.rendered.clone(), Self::with_smart_wb(thumb_key(b), smart_wb)));
        let original_keys = OriginalKeys { cache: thumb_bucket.filter(|_| smart_wb != 0).map(thumb_key), view: None };
        // (of each larger size the original's picture first, as `original_keys` has it for the job's own)
        let cache_larger = thumb_bucket.map_or_else(Vec::new, |b| {
            THUMB_SIZES
                .iter()
                .filter(|&&s| s > b)
                .flat_map(|&s| {
                    let original = thumb_key(s);
                    (smart_wb != 0).then_some(original).into_iter().chain([Self::with_smart_wb(original, smart_wb)])
                })
                .collect()
        });
        // an online-only original is never read for a thumbnail: that would download it, and a grid scrolled through
        // a synced library would download it photo by photo (Build Previews still renders it). Whether it is one is
        // asked where the job runs, whatever source the job holds. What Build Previews kept, the largest size, may
        // answer a smaller one
        let cache_only = thumb_bucket.map(|b| {
            let largest = THUMB_SIZES[THUMB_SIZES.len() - 1];
            super::render::CacheOnly {
                check: self.media.online_only,
                larger: (b < largest).then(|| Self::with_smart_wb(thumb_key(largest), smart_wb)),
            }
        });
        Some(RenderJob {
            request_id: 0,
            cache_generation: self.media.rendered.generation(),
            source_key: Some(source_key),
            photo: id,
            level,
            source,
            origin: p.source.clone(),
            info: self.media.with_profiles_for(&p, source_info(&p)),
            settings,
            request,
            key,
            cache,
            cache_larger,
            stages: None,
            view_cache: None,
            original_keys,
            display: None,
            hdr_view: false,
            on_screen: false,
            slide: None,
            preview_cut: None,
            server_tile: None,
            display_fit: None,
            layers: Vec::new(),
            ai_defringe,
            curve_input: None,
            edited_clip,
            cache_only,
            source_edge: None,
        })
    }

    /// A render of `id` with `settings` in place of its own, fitting `max_w × max_h` (the loupe's
    /// temporary preview while hovering a preset or profile; nothing is committed or cached).
    pub fn preview_job(&mut self, id: PhotoId, max_w: usize, max_h: usize, apply_crop: bool, settings: &DevelopSettings) -> Option<RenderJob> {
        let mut job = self.render_job(id, max_w, max_h, false, apply_crop)?;
        // the source as these settings develop it: another camera profile (or none) decodes anew
        let mut p = (**self.catalog.photo(id)?).clone();
        job.settings = Arc::new(settings.clone());
        let (source, denoise_salt) = self.snapshot_source(&p, &job.settings, job.level, true);
        job.source = source;
        p.develop = job.settings.clone();
        job.ai_defringe = self.aidefringe_for_render(&p, settings, false).ok().flatten();
        // (the imported camera profile's file is in the key, as in `render_job`'s: a profile file replaced under the
        // same id is a new picture)
        let profile_salt = self.media.camera_profile_salt(&p, &settings.profile.id);
        // (the photo's database lens profile stays part of it: a profile looked up again renders afresh)
        let lens = self.catalog.photo(id).map_or(0, |p| super::quick::lens_key(p));
        let decoder = render_interpretation(&p);
        job.key = settings.hash64()
            ^ denoise_salt
            ^ self.denoise.texture_epoch(denoise_salt)
            ^ crate::files::hot_pixel_key(settings)
            ^ ((max_w as u64) << 40)
            ^ ((max_h as u64) << 20)
            ^ (apply_crop as u64)
            ^ (job.level as u64) << 60
            ^ fold_salt(profile_salt).rotate_left(29)
            ^ lens.rotate_left(37)
            ^ decoder.rotate_left(43)
            ^ self.smart_wb_key(&p).rotate_left(47)
            ^ job.ai_defringe.as_ref().map_or(0, |a| a.key().rotate_left(11));
        Some(job)
    }

    /// `ck` with AI Defringe's correction in it, when the render uses one: a thumbnail rendered before the correction
    /// was there is not taken for one with it.
    fn with_ai_defringe(ck: Hash128, a: Option<&crate::aidefringe::ForRender>) -> Hash128 {
        match a {
            Some(a) => {
                let mut k = Hasher128::new();
                k.u64(ck.0 as u64).u64((ck.0 >> 64) as u64).str("aidefringe").u64(a.key());
                k.finish()
            }
            None => ck,
        }
    }

    /// Cache key of a variant thumbnail ([`Self::variant_job`]).
    /// `profile_salt`: [`MediaCache::camera_profile_salt`] of `settings`' profile.
    pub fn variant_key(p: &Photo, settings: &DevelopSettings, edge: usize, profile_salt: u128) -> Hash128 {
        let mut k = Hasher128::new();
        k.str(&content_key(p))
            .str("variant")
            .u64(settings.hash64() ^ crate::files::hot_pixel_key(settings))
            .u64(edge as u64)
            .u64(RENDER_CACHE_VERSION);
        with_process(&mut k, settings).u64(crate::camera_profiles::cache_key());
        salt_profile(&mut k, profile_salt);
        let lens = super::quick::lens_key(p);
        if lens != 0 {
            k.u64(lens);
        }
        let decoder = render_interpretation(p);
        if decoder != 0 {
            k.str("decoder").u64(decoder);
        }
        k.finish()
    }

    /// A thumbnail of `id` rendered with `settings` instead of its own (profile and preset
    /// browsers): from the thumbnail-level source, long edge `edge` (≤ 512), cropped. The result
    /// is cached (memory + the library's disk cache) under the photo's content and the settings
    /// hash, so a variant renders once; `key` is derived from the same hash, so a frontend can
    /// keep one texture per variant.
    pub fn variant_job(&mut self, id: PhotoId, settings: &DevelopSettings, edge: usize) -> Option<RenderJob> {
        self.variant_job_at(id, settings, edge, SourceLevel::Thumb)
    }

    /// [`Self::variant_job`] from the source `level`, long edge `edge` (≤ that level's largest).
    pub fn variant_job_at(&mut self, id: PhotoId, settings: &DevelopSettings, edge: usize, level: SourceLevel) -> Option<RenderJob> {
        let mut p = (**self.catalog.photo(id)?).clone();
        let edge = edge.clamp(16, level.max_edge());
        let settings = Arc::new(settings.clone());
        let (source, denoise_salt) = self.snapshot_source(&p, &settings, level, true);
        p.develop = settings.clone();
        // with AI Defringe's correction when these settings use it and it is made
        let ai_defringe = self.aidefringe_for_render(&p, &settings, false).ok().flatten();
        let base = Self::with_ai_defringe(
            Self::variant_key(&p, &settings, edge, self.media.camera_profile_salt(&p, &settings.profile.id)),
            ai_defringe.as_ref(),
        );
        let smart_wb = self.source_wb_key(&p, Some(&source));
        let denoised = |ck: Hash128| {
            if denoise_salt == 0 { ck } else { Hasher128::new().u64(ck.0 as u64).u64((ck.0 >> 64) as u64).str("denoise").u64(denoise_salt).finish() }
        };
        let ck = denoised(Self::with_smart_wb(base, smart_wb));
        let original_keys = OriginalKeys { cache: (smart_wb != 0).then(|| denoised(base)), view: None };
        Some(RenderJob {
            request_id: 0,
            cache_generation: self.media.rendered.generation(),
            source_key: Some(super::quick::source_identity(&p)),
            photo: id,
            level,
            source,
            origin: p.source.clone(),
            info: self.media.with_profile_for(&p, &settings.profile.id, source_info(&p)),
            settings,
            request: RenderRequest { apply_crop: true, ..RenderRequest::fit(edge, edge) },
            key: (ck.0 as u64) ^ ((ck.0 >> 64) as u64) ^ self.denoise.texture_epoch(denoise_salt),
            cache: Some((self.media.rendered.clone(), ck)),
            cache_larger: Vec::new(),
            stages: None,
            view_cache: None,
            original_keys,
            display: None,
            hdr_view: false,
            on_screen: false,
            slide: None,
            preview_cut: None,
            server_tile: None,
            display_fit: None,
            layers: Vec::new(),
            ai_defringe,
            curve_input: None,
            edited_clip: false,
            cache_only: None,
            source_edge: None,
        })
    }

    /// A square close-up of `face` (normalized, in the photo's upright frame) for a People card: the
    /// photo's own look with its crop replaced by a square around the face (room for hair and chin),
    /// at least `edge` pixels across (rounded up to [`FACE_EDGE_STEP`], ≤ 512, so a tile size
    /// between two steps reuses the cached one). An unedited raw's tile is cut from the camera's
    /// embedded preview when that holds the square at [`crate::face_tiles::SOFT_LIMIT`] of the
    /// size asked or more ([`crate::face_tiles`]); else, and for every other photo, the source
    /// level is the smallest that keeps the face sharp, up to the preview; a synced photo with no
    /// preview here gets its tile from the server first ([`crate::face_tiles::ServerTile`]). Cached (memory and the
    /// library's thumbnail cache on disk) like [`Self::variant_job`], and `key` likewise follows
    /// the content: a later launch shows the tile without reading the original.
    pub fn face_job(&mut self, id: PhotoId, face: lightcraft_geom::Rect, edge: usize) -> Option<RenderJob> {
        let p = self.catalog.photo(id)?.clone();
        // `face` is on the upright (EXIF-oriented) photo; the crop below is in the frame after the
        // user's Rotate Left/Right, so carry the box (and the photo's size) over to it.
        let orient = p.develop.orientation;
        let face = orient.map_norm_rect(face);
        let (w, h) = (f64::from(p.width.max(1)), f64::from(p.height.max(1)));
        let (w, h) = if orient.swaps_axes() { (h, w) } else { (w, h) };
        let side = ((face.x1 - face.x0) * w).max((face.y1 - face.y0) * h) * 1.7;
        // finite, within the photo, and never wider than its short side (so the clamps below are valid)
        let side = if side.is_finite() { side.clamp(1.0, w.min(h)) } else { w.min(h) };
        let (cx, cy) = ((face.x0 + face.x1) / 2.0 * w, (face.y0 + face.y1) / 2.0 * h);
        let (cx, cy) = (if cx.is_finite() { cx } else { w / 2.0 }, if cy.is_finite() { cy } else { h / 2.0 });
        let (x0, y0) = (cx.clamp(side / 2.0, w - side / 2.0) - side / 2.0, cy.clamp(side / 2.0, h - side / 2.0) - side / 2.0);
        let rect = lightcraft_geom::Rect { x0: x0 / w, y0: y0 / h, x1: (x0 + side) / w, y1: (y0 + side) / h };
        let mut settings = (*p.develop).clone();
        settings.crop = lightcraft_develop::Crop { geometry: lightcraft_geom::CropGeometry { rect, angle: 0.0 }, ..Default::default() };
        let edge = face_edge(edge);
        // pixels along the long edge that leave `edge` across the crop
        let needed = (edge as f64 * w.max(h) / side).ceil().min(SourceLevel::Preview.max_edge() as f64);
        let level = SourceLevel::for_size(needed as usize);
        let source = self.media.source_ref(&p, level);
        // the photo's own look, so with its AI Defringe correction when it is on and made
        let ai_defringe = self.aidefringe_for_render(&p, &settings, false).ok().flatten();
        let base = Self::with_ai_defringe(
            Self::variant_key(&p, &settings, edge, self.media.camera_profile_salt(&p, &settings.profile.id)),
            ai_defringe.as_ref(),
        );
        let smart_wb = self.source_wb_key(&p, Some(&source));
        let ck = Self::with_smart_wb(base, smart_wb);
        let original_keys = OriginalKeys { cache: (smart_wb != 0).then_some(base), view: None };
        // (a raw's embedded preview has no correction: a corrected tile is rendered)
        let preview_cut = if ai_defringe.is_some() { None } else { self.face_preview_cut(&p, rect, edge, needed as usize) };
        // a synced photo with no preview here: the server cuts the tile (a few KB, [`crate::face_tiles::ServerTile`]), and the
        // preview is asked for only if it can't. Any other synced photo's tile is cut from its preview: shown, so
        // download it like a grid cell's (a corrected tile is rendered here, as above)
        let server_tile = if ai_defringe.is_some() { None } else { self.server_face_tile(&p, rect, edge) };
        if server_tile.is_none() {
            self.note_thumb_ask(id, true);
        }
        Some(RenderJob {
            request_id: 0,
            cache_generation: self.media.rendered.generation(),
            source_key: Some(super::quick::source_identity(&p)),
            photo: id,
            level,
            source,
            origin: p.source.clone(),
            info: self.media.with_profiles_for(&p, source_info(&p)),
            settings: Arc::new(settings),
            request: RenderRequest { apply_crop: true, ..RenderRequest::fit(edge, edge) },
            key: (ck.0 as u64) ^ ((ck.0 >> 64) as u64),
            cache: Some((self.media.rendered.clone(), ck)),
            cache_larger: Vec::new(),
            stages: None,
            view_cache: None,
            original_keys,
            display: None,
            hdr_view: false,
            on_screen: false,
            slide: None,
            preview_cut,
            server_tile,
            display_fit: None,
            layers: Vec::new(),
            ai_defringe,
            curve_input: None,
            edited_clip: false,
            cache_only: None,
            source_edge: None,
        })
    }

    /// Cache key of a grid thumbnail of `p` with settings hashing to `settings_hash` in size bucket `b`
    /// ([`THUMB_SIZES`]), made with the denoised picture `salt` names ([`MediaCache::denoise_salt`]; 0: none) and the
    /// imported camera profile `profile_salt` names ([`MediaCache::camera_profile_salt`]; 0: none).
    fn thumb_key(p: &Photo, settings_hash: u64, b: usize, salt: u64, profile_salt: u128) -> Hash128 {
        let mut k = Hasher128::new();
        k.str(&content_key(p)).u64(settings_hash).u64(b as u64).u64(RENDER_CACHE_VERSION);
        with_process(&mut k, &p.develop).u64(crate::camera_profiles::cache_key());
        // (only a render that uses a denoised picture has it in its key, so every other thumbnail stays valid)
        if salt != 0 {
            k.u64(salt);
        }
        // (likewise an imported camera profile's file: deleted or replaced, the thumbnail renders afresh)
        salt_profile(&mut k, profile_salt);
        // (likewise a database lens profile: thumbnails of every other photo keep their keys)
        let lens = super::quick::lens_key(p);
        if lens != 0 {
            k.u64(lens);
        }
        let decoder = render_interpretation(p);
        if decoder != 0 {
            k.str("decoder").u64(decoder);
        }
        k.finish()
    }

    /// Drop `p`'s cached thumbnails and view renders for its current settings (memory and disk):
    /// they no longer show what its file renders to.
    pub(crate) fn forget_renders(&self, p: &Photo) {
        let cache = &self.media.rendered;
        let h = p.develop.hash64() ^ crate::files::hot_pixel_key(&p.develop);
        // (an edited clip's thumbnails have keys of their own, as `build_plain_job` makes them)
        let clip = if p.kind == MediaKind::Video && p.is_edited() { super::clip_thumbs::EDITED_CLIP_SALT } else { 0 };
        let salt = self.media.denoise_salt(p.id, &p.develop) ^ clip;
        let profile_salt = self.media.camera_profile_salt(p, &p.develop.profile.id);
        let smart_wb = self.smart_wb_key(p);
        for b in THUMB_SIZES {
            let original = Self::thumb_key(p, h, b, salt, profile_salt);
            cache.remove(original);
            if smart_wb != 0 {
                cache.remove(Self::with_smart_wb(original, smart_wb));
            }
        }
        for crop in [true, false] {
            let (key, original) = self.view_keys_with_hash(p, crop, h, None);
            for k in original.into_iter().chain([key]) {
                cache.remove(k);
            }
        }
    }

    /// Draw `id`'s thumbnails again although its settings didn't change: what a frontend draws into them did (a native
    /// frontend's steadied clip, once it has measured the camera's motion). So are those of every photo of its file (its
    /// virtual copies, or the photo it copies): what the frontend measured is the file's. Their cached thumbnails go, memory
    /// and disk, and a host asks for them again (`MediaCache::note_rebuilt`).
    pub fn redraw_thumbnails(&mut self, id: PhotoId) {
        let Some(source) = self.catalog.photo(id).map(|p| p.source.clone()) else { return };
        let same: Vec<_> = self.catalog.photos().filter(|p| p.source == source).cloned().collect();
        for p in same {
            self.forget_renders(&p);
            self.media.note_rebuilt(p.id);
        }
    }

    /// How a face tile of `p` can come from its embedded preview ([`crate::face_tiles`]): only an
    /// unedited raw (whose grid thumbnail is that preview too) not known to be offline, upright as
    /// imported, with a preview loader installed. `rect` is the square around the face, `edge` the
    /// tile, `needed` the source's long edge the develop render would ask for.
    pub(super) fn face_preview_cut(
        &self,
        p: &Photo,
        rect: lightcraft_geom::Rect,
        edge: usize,
        needed: usize,
    ) -> Option<crate::face_tiles::PreviewCut> {
        let (path, loader) = self.embedded_of(p)?;
        // (a photo with an import crop shows a part of its picture: the face rect is in the whole one)
        if p.develop.orientation != lightcraft_geom::Orientation::Normal
            || p.is_cropped()
            || self.media.availability.is_offline(&path)
            || p.width == 0
            || p.height == 0
        {
            return None;
        }
        let want = needed.max(edge).max(1);
        let min = (want as f64 * crate::face_tiles::SOFT_LIMIT).ceil() as usize;
        let aspect = f64::from(p.width) / f64::from(p.height);
        Some(crate::face_tiles::PreviewCut { path, loader, want, min, rect, aspect, edge })
    }

    /// Size-independent cache key of a photo's view render (loupe) for its current settings, and the
    /// original's key when that one is salted for an offline Smart Preview. The denoised picture, camera
    /// profile and lens profile in use are part of it (as of the render's own key, [`Self::variant_key`]):
    /// a view rendered before the photo's AI Denoise result was there is not shown as the denoised one.
    pub(crate) fn view_keys(&self, p: &Photo, apply_crop: bool) -> (Hash128, Option<Hash128>) {
        self.view_keys_for(p, apply_crop, None)
    }

    fn view_keys_for(&self, p: &Photo, apply_crop: bool, source: Option<&SourceRef>) -> (Hash128, Option<Hash128>) {
        let settings_hash = p.develop.hash64() ^ crate::files::hot_pixel_key(&p.develop);
        self.view_keys_with_hash(p, apply_crop, settings_hash, source)
    }

    /// The same keys when many photos share one settings hash.
    pub(crate) fn view_keys_with_hash(
        &self,
        p: &Photo,
        apply_crop: bool,
        settings_hash: u64,
        source: Option<&SourceRef>,
    ) -> (Hash128, Option<Hash128>) {
        let original = self.original_view_key(p, apply_crop, settings_hash, self.aidefringe_salt(p));
        let smart_wb = self.source_wb_key(p, source);
        (Self::with_smart_wb(original, smart_wb), (smart_wb != 0).then_some(original))
    }

    /// The first of [`Self::view_keys`]: where a render of `p` as it is now is kept.
    #[cfg(test)]
    pub(crate) fn view_key(&self, p: &Photo, apply_crop: bool) -> Hash128 {
        self.view_keys(p, apply_crop).0
    }

    /// The original's view key, the same whether or not it is offline, with the hash of `p`'s settings
    /// (`hash64() ^ hot_pixel_key`) already worked out: for the keys of many photos, most of which share their
    /// settings. `defringe` is what AI Defringe adds: the renderer's key takes [`Self::aidefringe_salt`] (the
    /// correction in memory now); what is kept across sessions takes [`Self::aidefringe_identity`] (the
    /// correction, wherever it is).
    pub(crate) fn original_view_key(&self, p: &Photo, apply_crop: bool, settings_hash: u64, defringe: u64) -> Hash128 {
        let salt = self.media.denoise_salt(p.id, &p.develop) ^ defringe.rotate_left(11);
        let profile_salt = self.media.camera_profile_salt(p, &p.develop.profile.id);
        let mut k = Hasher128::new();
        k.str(&content_key(p)).str("view").u64(settings_hash).u64(apply_crop as u64).u64(RENDER_CACHE_VERSION);
        with_process(&mut k, &p.develop).u64(crate::camera_profiles::cache_key());
        if salt != 0 {
            k.u64(salt);
        }
        salt_profile(&mut k, profile_salt);
        let lens = super::quick::lens_key(p);
        if lens != 0 {
            k.u64(lens);
        }
        let decoder = render_interpretation(p);
        if decoder != 0 {
            k.str("decoder").u64(decoder);
        }
        k.finish()
    }

    /// The loupe's render job: like [`Self::render_job`], and a full-quality result is kept as the
    /// photo's view preview (memory, and disk with a library) for [`Self::quick_view_job`].
    pub fn loupe_job(&mut self, id: PhotoId, max_w: usize, max_h: usize, apply_crop: bool) -> Option<RenderJob> {
        let job = self.queued_loupe_job(id, max_w, max_h, apply_crop)?;
        Some(self.single_job(job))
    }

    pub(crate) fn queued_loupe_job(&mut self, id: PhotoId, max_w: usize, max_h: usize, apply_crop: bool) -> Option<RenderJob> {
        let mut job = self.render_job(id, max_w, max_h, false, apply_crop)?;
        let p = self.catalog.photo(id)?.clone();
        let h = self.media.settings_hashes.get(id, &p.develop);
        // (a double exposure's view follows its layers' photos too)
        let layers = job.layers.iter().enumerate().fold(0u64, |k, (i, l)| k ^ l.job.key.rotate_left((i as u32 + 1) * 11));
        // The proxy can still be decoded in memory after a build invalidated its availability.
        let (mut key, mut original) = self.view_keys_with_hash(&p, apply_crop, h, Some(&job.source));
        for k in std::iter::once(&mut key).chain(&mut original) {
            k.0 ^= u128::from(layers);
        }
        job.view_cache = Some((self.media.rendered.clone(), key));
        job.original_keys.view = original;
        Some(job)
    }

    /// A render of one window of the loupe's frame, for a view zoomed past what one whole-frame
    /// render can hold: the frame is `full_w × full_h` (the size the loupe would draw it at) and
    /// the result is `window`'s pixels of it, at that scale, from the source level that size needs.
    /// Nothing is cached here (a window is only worth keeping while it is on screen). `None`: no
    /// such photo, or the window reads (spots, Auto Mask strokes) more than one render can hold.
    pub fn region_job(
        &mut self,
        id: PhotoId,
        full_w: usize,
        full_h: usize,
        window: lightcraft_pipeline::PixelWindow,
        apply_crop: bool,
    ) -> Option<RenderJob> {
        self.region_job_of(id, full_w, full_h, window, apply_crop, false)
    }

    /// [`Self::region_job`] of the photo without its edits (its crop kept): the Before side.
    pub fn region_job_before(
        &mut self,
        id: PhotoId,
        full_w: usize,
        full_h: usize,
        window: lightcraft_pipeline::PixelWindow,
        apply_crop: bool,
    ) -> Option<RenderJob> {
        self.region_job_of(id, full_w, full_h, window, apply_crop, true)
    }

    fn region_job_of(
        &mut self,
        id: PhotoId,
        full_w: usize,
        full_h: usize,
        window: lightcraft_pipeline::PixelWindow,
        apply_crop: bool,
        before: bool,
    ) -> Option<RenderJob> {
        let mut job = self.render_job(id, full_w, full_h, before, apply_crop)?;
        // what the window's spots and Auto Mask strokes read must fit in one render: else the
        // caller keeps the whole-frame render (a window alone would come out wrong)
        let p = self.catalog.photo(id)?;
        let frame = lightcraft_pipeline::geometry::Frame::with_lens(
            p.width.max(1) as usize,
            p.height.max(1) as usize,
            &job.settings,
            apply_crop,
            p.embedded_lens.as_deref(),
        );
        let ppl = frame.px_per_long(full_w);
        lightcraft_pipeline::spots::window_for_reads_checked(&job.settings, &frame, full_w, full_h, ppl, window.clamped(full_w, full_h))?;
        job.request.window = Some(window);
        job.key = Hasher128::new()
            .u64(job.key)
            .str("window")
            .u64(window.x as u64)
            .u64(window.y as u64)
            .u64(window.w as u64)
            .u64(window.h as u64)
            .finish()
            .0 as u64;
        Some(job)
    }

    /// The embedded preview of an unedited raw (path, loader), when the app installed a loader. The loader's pictures are
    /// cut to the photo's own frame as shown ([`frame_to`]): a camera's JPEG can show more than the raw's default crop.
    fn embedded_of(&self, p: &Photo) -> Option<(String, PreviewLoader)> {
        // a synced photo's `web/<hash>/…` is no file here: its picture is the server's mini preview, which the grid
        // must keep asking for (an embedded preview taken as final, and failing, left its cell empty until an edit)
        if crate::cloud_sync::is_remote(p) {
            return None;
        }
        match (&p.source, &self.media.preview_loader) {
            (Source::File { path }, Some(l)) if p.kind == MediaKind::Raw && (crate::import::has_import_look(p) || at_camera_frame(p)) => {
                let (width, height) = p.shown_size();
                Some((path.clone(), framed_loader(l, width, height)))
            }
            _ => None,
        }
    }

    /// Whether `p`'s thumbnail can be the camera's own JPEG, so a frontend can skip the sensor
    /// decode behind it.
    ///
    /// The grid shows this JPEG first in any case ([`QuickJob`]: "grid thumbnails of unedited raws
    /// likewise start from the embedded preview"), and then paid for a render of the raw to replace
    /// it. That render decodes the whole sensor — 50 of a 56 MB Fuji RAF's bytes — for a 512 px
    /// thumbnail the 4 416 × 2 944 embedded JPEG already covers, and on a share at 1.2 MB/s it is
    /// 45 s a photo: a 149-photo folder spent 8.3 GB of traffic on thumbnails, and the queue behind
    /// it delayed the render the user was waiting for.
    ///
    /// Only unedited raws answer `true`: any edit must be rendered, and `has_import_look` is what
    /// says the photo still looks the way it did at import. A photo the user edits re-renders
    /// through the ordinary path, because its thumbnail key (settings hash) changes.
    pub fn embedded_thumb_is_final(&self, p: &Photo) -> bool {
        self.embedded_of(p).is_some()
    }

    /// The camera's embedded preview of a raw file, for the face scan. Faces are read from the unedited picture, so the
    /// photo's edits do not matter, and the camera's own JPEG (oriented, display-ready) costs a fraction of decoding the
    /// raw. `None` for anything else, for a synced photo whose original is on the server only (the scan renders its
    /// downloaded preview), and where the host installed no loader.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn scan_preview_of(&self, p: &Photo) -> Option<(String, PreviewLoader)> {
        match (&p.source, &self.media.preview_loader) {
            (Source::File { path }, Some(l)) if p.kind == MediaKind::Raw && !crate::cloud_sync::is_remote(p) => Some((path.clone(), l.clone())),
            _ => None,
        }
    }

    /// Something to show in the loupe right away for `id` (see [`QuickJob`]): its cached view
    /// render, else the embedded preview of an unedited raw, else a cached or fresh thumbnail.
    pub fn quick_view_job(&mut self, id: PhotoId, max_edge: usize, apply_crop: bool) -> Option<QuickJob> {
        let p = self.catalog.photo(id)?.clone();
        let small = if apply_crop { Some(Box::new(self.thumb_job(id, THUMB_SIZES[THUMB_SIZES.len() - 1])?)) } else { None };
        // (the thumbnail job itself starts with the cached thumbnail, after the sharper embedded preview)
        let settings_hash = self.media.settings_hashes.get(id, &p.develop);
        let profile_salt = self.media.camera_profile_salt(&p, &p.develop.profile.id);
        let (salted, original) = self.view_keys_with_hash(&p, apply_crop, settings_hash, None);
        let cached = original.into_iter().chain([salted]).map(|k| (self.media.rendered.clone(), k)).collect();
        // (the photo too: a virtual copy shares the file and, unedited, the settings)
        let h = Hasher128::new()
            .str(&content_key(&p))
            .str("quick")
            .u64(settings_hash)
            .u64(apply_crop as u64)
            .u64(id.0)
            .u64(fold_salt(profile_salt))
            .finish();
        let key = h.0 as u64 ^ render_interpretation(&p).rotate_left(43) ^ self.smart_wb_key(&p).rotate_left(47);
        let embedded = self.embedded_of(&p).map(|(path, l)| (path, l, max_edge.clamp(1, SourceLevel::Preview.max_edge())));
        let embedded_cache = embedded.as_ref().map(|(_, _, edge)| {
            let cache = self.media.rendered.clone();
            let generation = cache.generation();
            (cache, Hasher128::new().str(&content_key(&p)).str("embedded").u64(*edge as u64).finish(), generation)
        });
        Some(QuickJob {
            request_id: 0,
            photo: id,
            key,
            cached,
            embedded,
            embedded_cache,
            embedded_on_disk: false,
            minimum_embedded_edge: None,
            small,
            cache_only: None,
            tone_reference: None,
        })
    }

    /// The camera's embedded JPEG of an unedited raw at up to `max_edge` pixels (its full size for
    /// a camera that stores one), for the loupe zoomed to 100 % while LightCraft renders the window
    /// on screen: a focus check needs the pixels at once, and a 45 MP render of the window takes
    /// seconds. Not kept in any cache (a full-size picture is 180 MB). `None` for other photos.
    ///
    /// `match_view = Some(apply_crop)` matches the picture's low-frequency tone and colour to the
    /// photo's own view render ([`Self::view_keys`] in the rendered cache, where the loupe keeps
    /// it), so swapping to the camera JPEG and back does not flicker between two exposures (issue
    /// #5629). Without that view render kept (or with one of another shape) the job fails rather
    /// than show the camera's own look: ask [`Self::view_render_kept`] first. The match is part of
    /// the job's key.
    pub fn embedded_full_job(&mut self, id: PhotoId, max_edge: usize, match_view: Option<bool>) -> Option<QuickJob> {
        let p = self.catalog.photo(id)?.clone();
        let (path, l) = self.embedded_of(&p)?;
        let tone_reference = match_view.map(|crop| {
            let (key, original) = self.view_keys(&p, crop);
            (self.media.rendered.clone(), key, original)
        });
        let mut h = Hasher128::new();
        h.str(&content_key(&p)).str("embedded-full").u64(id.0).u64(max_edge as u64);
        match &tone_reference {
            Some((_, key, original)) => {
                h.str("matched");
                for k in original.iter().chain([key]) {
                    h.u64((k.0 >> 64) as u64).u64(k.0 as u64);
                }
            }
            None => {
                h.str("unmatched");
            }
        }
        let key = h.finish().0 as u64;
        Some(QuickJob {
            request_id: 0,
            photo: id,
            key,
            cached: Vec::new(),
            embedded: Some((path, l, max_edge.max(1))),
            embedded_cache: None,
            embedded_on_disk: false,
            minimum_embedded_edge: None,
            small: None,
            cache_only: None,
            tone_reference,
        })
    }

    /// Whether the view render a matched [`Self::embedded_full_job`] needs is kept (memory, or a
    /// file on disk; nothing is loaded or reordered): a memory look-up, at worst a file header
    /// read, so the loupe can ask each frame instead of sending a job that fails.
    pub fn view_render_kept(&self, id: PhotoId, apply_crop: bool) -> bool {
        self.catalog.photo(id).is_some_and(|p| {
            let (key, original) = self.view_keys(p, apply_crop);
            original.into_iter().chain([key]).any(|k| self.media.rendered.dims(k).is_some())
        })
    }

    /// A first grid thumbnail for an unedited raw: the cached render for `job` (the real
    /// thumbnail job, from [`Self::thumb_job`]) if there is one — then the result carries
    /// [`QuickSource::Cached`] and `job.key` and is final — else its embedded preview, else `job`
    /// itself: the grid queues no render behind an unedited raw's quick thumbnail
    /// ([`Self::embedded_thumb_is_final`]), so a preview that can't be read must not leave the
    /// cell empty (issue #1448). `None` for other photos (render them directly).
    pub fn quick_thumb_job(&mut self, job: &RenderJob) -> Option<QuickJob> {
        let p = self.catalog.photo(job.photo)?.clone();
        let (path, l) = self.embedded_of(&p)?;
        let edge = job.request.max_w.max(job.request.max_h);
        Some(QuickJob {
            request_id: 0,
            photo: job.photo,
            key: job.key,
            cached: job.cache_reads().map(|(c, k)| (c.clone(), k)).collect(),
            embedded: Some((path, l, edge)),
            // the camera JPEG is this thumbnail (an unedited raw): kept with the rendered ones, under
            // a key of its own, so the folder's next visit reads it from the thumbnail cache
            embedded_cache: job.cache.as_ref().map(|(c, k)| (c.clone(), embedded_thumb_key(job.original_keys.cache.unwrap_or(*k)), c.generation())),
            embedded_on_disk: true,
            minimum_embedded_edge: None,
            small: Some(Box::new(job.clone())),
            cache_only: job.cache_only.zip(match &job.origin {
                Source::File { path } => Some(path.clone()),
                _ => None,
            }),
            tone_reference: None,
        })
    }

    /// Accept a finished job's loaded source into the cache. What the decode learnt about the file that the catalog
    /// has wrong or lacks is recorded too ([`Self::learn_as_shot_wb`], [`Self::learn_lens`]).
    pub fn accept(&mut self, r: &RenderResult) {
        let Some(src) = self.current_source(r) else { return };
        // (learnt before the insert: recording lens data forgets the photo's sources)
        if let Some(info) = &src.info {
            self.learn_as_shot_wb(r.photo, info);
            self.learn_lens(r.photo, info);
        }
        self.media.insert_source(r.photo, r.level, src.clone());
        // a raw catalogued as preview-only (by a build that couldn't decode it) just developed from its sensor data
        if src.info.as_ref().is_some_and(|i| i.raw) && self.catalog.photo(r.photo).is_some_and(|p| p.preview_only.is_some()) {
            crate::cmd::convert::heal_preview_only(self, r.photo);
        }
        // and one catalogued as developable whose file only gave its embedded JPEG (a decoded source: never a smart preview)
        if src.info.as_ref().is_some_and(|i| !i.raw) && self.catalog.photo(r.photo).is_some_and(|p| p.develops_raw()) {
            crate::cmd::convert::flag_preview_only(self, r.photo);
        }
    }

    /// For a read-only query: keep a finished job's loaded source as [`Self::accept`] would, without correcting the
    /// catalog. A source that has something to teach it ([`Self::learn_as_shot_wb`], [`Self::learn_lens`]) is not kept, so the
    /// next ordinary render decodes the file again and its `accept` learns it.
    pub fn cache_source_read_only(&mut self, r: &RenderResult) {
        let teaches = r
            .loaded
            .as_ref()
            .and_then(|src| src.info.as_ref())
            .is_some_and(|info| self.as_shot_wb_to_learn(r.photo, info).is_some() || self.has_lens_to_learn(r.photo, info));
        if !teaches && let Some(src) = self.current_source(r) {
            self.media.insert_source(r.photo, r.level, src.clone());
        }
    }

    /// A finished job's loaded source, when it is still the photo's file and its denoise.
    fn current_source<'r>(&mut self, r: &'r RenderResult) -> Option<&'r DecodedSource> {
        let src = r.loaded.as_ref()?;
        if !r.source_key.is_none_or(|key| self.catalog.photo(r.photo).is_some_and(|p| super::quick::source_identity(p) == key)) {
            return None;
        }
        if let Some(twin) = &src.denoised {
            self.denoise_note_product(&twin.product_key);
        }
        (src.denoised.as_ref().map(|t| &t.product_key) == self.media.denoise.spec(r.photo).map(|s| &s.key)).then_some(src)
    }

    /// Record the as-shot white balance a decode of photo `id`'s file read (`info`) when the catalog has another:
    /// a raw imported before its camera's matrices gave it a Kelvin scale keeps 6500 / 0 (the relative scale's
    /// reference) until its file is next decoded (issue #730). Bookkeeping, not an undo step; the look does not
    /// change (the pipeline reads the stored settings against the real as-shot white either way), only what As Shot
    /// says and what a smart preview renders with. Only for raws edited in Kelvin.
    fn learn_as_shot_wb(&mut self, id: PhotoId, info: &SourceInfo) {
        let Some(read) = self.as_shot_wb_to_learn(id, info) else { return };
        if let Err(e) = self.apply_system(Op::SetAsShotWb { id, wb: Some(read) }) {
            log::warn!("photo {}: as-shot white balance not recorded: {e}", id.0);
        }
    }

    /// Record the lens data a decode of raw `id` found (`info`) when the catalog has none: the vignetting a CR3's camera
    /// corrected in its JPEG is measured from the pixels ([`crate::camera_preview::jpeg_vignetting`]), so no import
    /// probe sees it. Then smart previews and synced devices render with it, and a photo still as import left it gets
    /// the correction turned on, as import does for a file's own lens data ([`crate::cmd::convert::lens_ops`]).
    /// Bookkeeping, not an undo step. Lens data the catalog has is replaced only by a lens database profile that
    /// supersedes it ([`lightcraft_develop::EmbeddedLens::superseded_by`]: a measured vignette, an older database's
    /// profile), never by another measurement (devices may measure a hair apart).
    fn learn_lens(&mut self, id: PhotoId, info: &SourceInfo) {
        let Some(p) = self.catalog.photo(id).filter(|_| self.has_lens_to_learn(id, info)) else { return };
        for op in crate::cmd::convert::lens_ops(id, p, info.lens) {
            if let Err(e) = self.apply_system(op) {
                log::warn!("photo {}: lens data not recorded: {e}", id.0);
                return;
            }
        }
    }

    /// Whether [`Self::learn_lens`] would record `info`'s lens data.
    fn has_lens_to_learn(&self, id: PhotoId, info: &SourceInfo) -> bool {
        let (Some(p), Some(lens)) = (self.catalog.photo(id), &info.lens) else { return false };
        info.raw && p.develops_raw() && p.embedded_lens.as_deref().is_none_or(|have| have.superseded_by(lens))
    }

    /// The as-shot white balance [`Self::learn_as_shot_wb`] would record from `info`; `None` when the catalog
    /// already has it or it doesn't apply.
    fn as_shot_wb_to_learn(&self, id: PhotoId, info: &SourceInfo) -> Option<(f64, f64)> {
        let p = self.catalog.photo(id)?;
        if !info.raw || info.relative_wb || !p.develops_raw() || p.relative_wb() {
            return None;
        }
        let read = (info.as_shot_temp, info.as_shot_tint);
        (read.0.is_finite() && read.1.is_finite() && p.as_shot_wb != Some(read)).then_some(read)
    }

    /// Synchronous render (CLI, MCP, tests).
    pub fn render_now(&mut self, id: PhotoId, max_w: usize, max_h: usize) -> Result<Rendered, String> {
        lightcraft_pipeline::check_output_size(max_w, max_h)?;
        let job = self.render_job(id, max_w, max_h, false, true).ok_or("no such photo")?;
        let r = job.run();
        self.accept(&r);
        r.rendered
    }

    /// Synchronous render for export: like [`Self::render_now`], into colour space `space` with
    /// sample format `depth`.
    pub fn render_export(
        &mut self,
        id: PhotoId,
        max_w: usize,
        max_h: usize,
        space: lightcraft_pipeline::OutputSpace,
        depth: lightcraft_pipeline::OutputDepth,
    ) -> Result<Rendered, String> {
        let r = self.export_job(id, max_w, max_h, space, depth)?.run();
        self.accept(&r);
        r.rendered
    }

    /// The job [`Self::render_export`] runs, to run elsewhere (e.g. a background export thread).
    pub fn export_job(
        &mut self,
        id: PhotoId,
        max_w: usize,
        max_h: usize,
        space: lightcraft_pipeline::OutputSpace,
        depth: lightcraft_pipeline::OutputDepth,
    ) -> Result<RenderJob, String> {
        lightcraft_pipeline::check_output_size(max_w, max_h)?;
        // (never a final picture without its look: an app pack's table not on this device yet, `Session::look_here`)
        self.look_here(self.catalog.photo(id).ok_or("no such photo")?).map_err(|e| e.to_string())?;
        let mut job = self.render_job(id, max_w, max_h, false, true).ok_or("no such photo")?;
        // An export develops from a source at least twice its size, so it is resized down with a good filter
        // rather than made from a preview just covering it (for a raw, a binned and box-reduced image)
        let p = self.catalog.photo(id).ok_or("no such photo")?.clone();
        let level = SourceLevel::for_size(source_edge_needed(&p, &job.settings, true, max_w.max(max_h)).saturating_mul(2));
        if level.max_edge() > job.level.max_edge() {
            job.source = self.media.source_ref(&p, level);
            job.key ^= ((job.level as u64) << 60) ^ ((level as u64) << 60);
            job.level = level;
        }
        // An export renders the full image: never a thumbnail's source developed from a smaller copy of the raw
        // image that the file keeps (Lightroom's merged DNGs)
        let reduced = match &job.source {
            SourceRef::Loaded(s) => s.reduced,
            SourceRef::Fit { from, .. } => from.reduced,
            _ => false,
        };
        if reduced {
            let p = self.catalog.photo(id).ok_or("no such photo")?.clone();
            job.source = self.media.source_ref_uncached(&p, job.level);
        }
        // An export is made from the denoised picture its Denoise amount asks for, made when the job runs if the
        // background queue has not got to it. (A source kept in memory may lack the picture, so the job reads the file.)
        if let Some(wanted) = self.denoise_for_export(id, &job.settings)? {
            let p = self.catalog.photo(id).ok_or("no such photo")?.clone();
            job.source = self.media.source_ref_uncached(&p, job.level);
            if let SourceRef::File { denoise, .. } = &mut job.source {
                *denoise = Some(wanted);
            }
        }
        // A 16-bit, float or HDR export renders from floats: half floats' steps (one in 2048) would show in its finer
        // ones. A full-size original kept in half floats is read again.
        if depth != lightcraft_pipeline::OutputDepth::U8 {
            let half = match &job.source {
                SourceRef::Loaded(s) => s.image.as_f32().is_none(),
                SourceRef::Fit { from, .. } => from.image.as_f32().is_none(),
                _ => false,
            };
            if half {
                let p = self.catalog.photo(id).ok_or("no such photo")?.clone();
                job.source = self.media.source_ref_uncached(&p, job.level);
            }
            if let SourceRef::File { compact, .. } = &mut job.source {
                *compact = None;
            }
        }
        // A DNG exported at half its size or less is read at about the size the export needs (a linear raw — Apple ProRAW —
        // is binned while it is decoded, so a 4096 px export of a 48 MP photo never holds 48 MP of floats).
        if let (Some(p), SourceRef::File { max_edge, .. }) = (self.catalog.photo(id), &mut job.source) {
            let long = max_w.max(max_h);
            let dng = p.camera_format().eq_ignore_ascii_case("DNG");
            let edge = if dng {
                export_source_edge(p, long)
            } else {
                // a Bayer raw too big to demosaic whole on this device is binned like a preview (`export_binned_edge`)
                export_binned_edge(self, p, long, max_w.saturating_mul(max_h))
            };
            // (only a read of the whole sensor is narrowed: a preview's keeps the edge its level gave it)
            if let Some(edge) = edge.filter(|_| dng || *max_edge == usize::MAX) {
                *max_edge = edge;
            }
        }
        // …and with AI Defringe's correction, made when the job runs if it isn't yet
        let p = self.catalog.photo(id).ok_or("no such photo")?.clone();
        job.ai_defringe = self.aidefringe_for_render(&p, &job.settings, true)?;
        job.request.space = space;
        job.request.depth = depth;
        // an export shrinks with a sharp filter: a preview's soft one leaves a small export blurred (#2970)
        job.request.downscale = lightcraft_pipeline::Downscale::Sharp;
        job.key ^=
            (space as u64 + 1).wrapping_mul(0xa076_1d64_78bd_642f) ^ (depth as u64 + 1).wrapping_mul(0xe703_7ed1_a0b4_28db) ^ 0x9e37_79b9_7f4a_7c15;
        Ok(job)
    }

    /// Prefer decoder facts to header-only metadata for pixel-statistics commands.
    pub fn source_info(&self, id: PhotoId) -> SourceInfo {
        self.catalog.photo(id).map_or_else(SourceInfo::default, |p| self.source_info_of(p))
    }

    /// [`Session::source_info`] of photo `photo` as given (its develop settings may not be the catalog's).
    fn source_info_of(&self, photo: &Photo) -> SourceInfo {
        let profile = self.media.camera_profile_of(photo).map(|(tag, _)| tag);
        let lens = super::cache::chosen_lens(photo);
        let facts = self.media.source_facts(photo.id, source_info(photo), profile.as_deref(), lens.as_deref());
        self.media.with_profiles_for(photo, facts)
    }

    /// The lens correction photo `id`'s file embeds: the catalog's, else what its decoder found (a raw
    /// imported as preview-only and decodable since has none in the catalog).
    pub fn embedded_lens(&self, id: PhotoId) -> Option<lightcraft_develop::EmbeddedLens> {
        self.catalog
            .photo(id)
            .and_then(|p| p.embedded_lens.as_deref().copied())
            .or_else(|| self.source_info(id).lens)
            .or_else(|| self.media.facts.peek(id).and_then(|f| f.lens))
    }

    /// Makes sure what a decode of photo `id` finds is known, so [`Self::embedded_lens`] sees the lens data the decoder finds (the
    /// vignetting a CR3's camera corrected in its JPEG is measured from the pixels, so a raw not yet decoded has none). A source
    /// the media cache holds already has it, and so do the facts kept of one since dropped for memory
    /// ([`MediaCache::release_sources`]), and those of a raw that an earlier session decoded, which the library keeps on disk
    /// ([`super::facts_store`]); otherwise the photo is decoded at thumbnail size. Changes no edit.
    pub fn ensure_decoded(&mut self, id: PhotoId) -> Result<(), String> {
        self.ensure_facts(id, Need::Basic).map(|_| ())
    }

    /// [`Self::ensure_decoded`] for what `need`s answering, and the facts kept on disk when they answer it (`None`: the
    /// media cache's facts do). A raw decoded here has its facts kept on disk for the next session.
    fn ensure_facts(&mut self, id: PhotoId, need: Need) -> Result<Option<Arc<StoredFacts>>, String> {
        let known = self.media.cached_source(id).is_some_and(|s| s.info.is_some() || s.from_proxy);
        if !known {
            if self.media.kept_facts(id).is_some() {
                return Ok(None);
            }
            if let Some(f) = self.stored_facts(id).filter(|f| f.covers(need)) {
                return Ok(Some(f));
            }
            self.source_now(id, SourceLevel::Thumb)?;
        }
        if !self.media.facts_kept(id) {
            let (level, colour) = (self.scene_level_of(id), self.scene_colour_of(id));
            self.media.keep_facts(id, level, colour.clone());
            self.store_facts(id, level, colour);
        }
        Ok(None)
    }

    /// The key photo `id`'s facts are kept on disk under ([`super::facts_store::key`]), and the imported camera profile it is
    /// developed with: only a raw with its original here has one.
    fn facts_key(&self, id: PhotoId) -> Option<(u64, Option<String>)> {
        let p = self.catalog.photo(id).filter(|p| p.develops_raw())?;
        let Source::File { path } = &p.source else { return None };
        if path.starts_with(lightcraft_catalog::sync::PATH_PREFIX) {
            return None;
        }
        let profile = self.media.camera_profile_of(p).map(|(tag, _)| tag);
        let key = super::facts_store::key(path, p.content_hash.as_deref(), profile.as_deref(), p.develop.removes_hot_pixels())?;
        Some((key, profile))
    }

    /// Photo `id`'s facts kept on disk by an earlier session, if they are still its file's.
    fn stored_facts(&mut self, id: PhotoId) -> Option<Arc<StoredFacts>> {
        if let Some(f) = self.media.facts.peek(id) {
            return Some(f.clone());
        }
        let (key, _) = self.facts_key(id)?;
        self.media.facts.get(id, key)
    }

    /// Keep on disk what the decode of raw `id` in the media cache found, with its picture's scene `level` and `colour`: only
    /// a decode of its original, with the camera profile it is developed with now.
    fn store_facts(&mut self, id: PhotoId, level: Option<[f32; 9]>, colour: Option<Vec<Option<[f32; 3]>>>) {
        let Some((key, profile)) = self.facts_key(id) else { return };
        let Some(s) = self.media.cached_source(id).filter(|s| !s.from_proxy && s.camera_profile == profile) else { return };
        let Some(info) = s.info.as_ref().filter(|i| i.raw) else { return };
        let facts = StoredFacts {
            key,
            lens: info.lens,
            camera_tone: info.camera_tone,
            level,
            colour,
            camera_match: info.camera_match.is_some(),
            local_tone: info.local_tone.is_some(),
            mattes: info.mattes.is_some(),
        };
        self.media.facts.put(id, facts);
    }

    /// The base tone curve photo `id`'s file gives it ([`lightcraft_pipeline::SourceInfo::camera_tone`]): the curve a raw is
    /// shown through before any edit, fitted to the camera's own picture or taken from a DNG's `ProfileToneCurve`. A source
    /// the media cache holds (decoded, or a smart preview's) already knows it; otherwise the photo is decoded at thumbnail
    /// size, which fits the same look as any larger level does. `None` for a photo with no such curve (a rendered file, a
    /// raw nothing was fitted to). A decode records what every render does (the as-shot white balance): no edit.
    pub fn camera_tone_of(&mut self, id: PhotoId) -> Result<Option<lightcraft_pipeline::tone::CameraTone>, String> {
        if let Some(f) = self.ensure_facts(id, Need::Basic)? {
            return Ok(f.camera_tone);
        }
        Ok(self.source_info(id).camera_tone)
    }

    /// The camera's own look photo `id`'s source carries ([`lightcraft_pipeline::SourceInfo::camera_match`]: a raw whose pixels start from
    /// another look, as a Canon CR3 of a model with measured matrices does), for a frontend that develops raws itself and draws the Camera
    /// Matching profile. A source the media cache holds already knows it; otherwise the photo is decoded at thumbnail size, which fits the
    /// same look as any larger level does. `None` for a photo with no such look (the profile is then Color). Changes no edit.
    pub fn camera_match_of(&mut self, id: PhotoId) -> Result<Option<Arc<lightcraft_pipeline::CameraMatch>>, String> {
        // (facts kept on disk answer only for a raw whose decode found none)
        if self.ensure_facts(id, Need::CameraMatch)?.is_some() {
            return Ok(None);
        }
        Ok(self.source_info(id).camera_match)
    }

    /// The mattes and depth photo `id`'s own source carries ([`lightcraft_pipeline::SourceInfo::mattes`]: an iPhone ProRAW's
    /// semantic mattes, a portrait's depth map, a smart preview's stored ones), for a frontend that draws AI masks itself. A
    /// source the media cache holds already knows them; otherwise the photo is decoded at thumbnail size, which finds the same
    /// planes (they cover the whole oriented picture at their own size, whatever size is decoded). `None` for a photo with
    /// neither. Lens Blur's estimate is not here (it is in the settings). Changes no edit.
    pub fn mattes_of(&mut self, id: PhotoId) -> Result<Option<Arc<lightcraft_pipeline::masks::Mattes>>, String> {
        if self.ensure_facts(id, Need::Mattes)?.is_some() {
            return Ok(None);
        }
        Ok(self.source_info(id).mattes)
    }

    /// The camera's local tone mapping photo `id`'s source carries ([`lightcraft_pipeline::SourceInfo::local_tone`]: an Apple ProRAW's
    /// `ProfileGainTableMap` and where the developed picture sits in the raw's active area; a smart preview keeps it too), for a frontend
    /// that develops raws itself: the camera tone curve of such a raw is meant for its light after the map. A source the media cache holds
    /// already knows it; otherwise the photo is decoded at thumbnail size. `None` for a photo with none. Changes no edit.
    pub fn local_tone_of(&mut self, id: PhotoId) -> Result<Option<Arc<lightcraft_pipeline::local_tone::LocalTone>>, String> {
        if self.ensure_facts(id, Need::LocalTone)?.is_some() {
            return Ok(None);
        }
        Ok(self.source_info(id).local_tone)
    }

    /// The luminance quantiles ([`crate::scene_level`]) of the scene-linear picture photo `id`'s file develops to, for a frontend that
    /// develops raws with another decoder and has to bring its light to this one's scale before the camera tone curve acts on it. Read
    /// from a cached source decoded from the file, else from the facts kept of one ([`MediaCache::release_sources`], or on disk
    /// by an earlier session; call [`Self::camera_tone_of`] first so one is known); `None` for a source that is a smart preview
    /// or a rendered file, and for a picture too small to say. Changes nothing.
    pub fn scene_level_of(&self, id: PhotoId) -> Option<[f32; 9]> {
        self.media
            .cached_source(id)
            .filter(|s| s.info.as_ref().is_some_and(|i| i.raw) && !s.from_proxy)
            .and_then(|s| s.image.as_f32().and_then(|i| crate::scene_level::luminance_quantiles(i)))
            .or_else(|| self.media.kept_facts(id).and_then(|k| k.level))
            .or_else(|| self.media.facts.peek(id).and_then(|f| f.level))
    }

    /// The mean scene-linear colour of a coarse grid of the same picture as [`Self::scene_level_of`] ([`crate::scene_level::colour_grid`]),
    /// for a frontend that brings its own decode's colour to this one's. Same conditions; changes nothing.
    pub fn scene_colour_of(&self, id: PhotoId) -> Option<Vec<Option<[f32; 3]>>> {
        self.media
            .cached_source(id)
            .filter(|s| s.info.as_ref().is_some_and(|i| i.raw) && !s.from_proxy)
            .and_then(|s| s.image.as_f32().and_then(|i| crate::scene_level::colour_grid(i)))
            .or_else(|| self.media.kept_facts(id).and_then(|k| k.colour.clone()))
            .or_else(|| self.media.facts.peek(id).and_then(|f| f.colour.clone()))
    }

    /// Borrow source mattes for selection notices without constructing render facts each frame.
    pub fn source_mattes(&self, id: PhotoId) -> Option<&lightcraft_pipeline::masks::Mattes> {
        self.media.cached_source(id).and_then(|s| s.info.as_ref()).and_then(|info| info.mattes.as_deref())
    }

    /// The source proxy for pixel-statistics commands (auto tone/WB), loading synchronously.
    pub fn source_now(&mut self, id: PhotoId, level: SourceLevel) -> Result<Arc<Rgb32f>, String> {
        let p = self.catalog.photo(id).ok_or("no such photo")?.clone();
        let r = self.media.source_ref(&p, level).load_source()?;
        let image = r.image.to_f32();
        if let Some(info) = &r.info {
            self.learn_as_shot_wb(id, info);
        }
        self.media.insert_source(id, level, r);
        Ok(image)
    }

    /// [`Self::source_now`] for what a render of photo `id` develops: the picture in the camera's look when the photo has
    /// the Camera Matching profile and with the Denoise it asks for, and the facts to render it against
    /// ([`DecodedSource::develop_input`]). Generative Expand paints from this, so the new area is in the light the
    /// photo is rendered in.
    pub fn develop_source_now(&mut self, id: PhotoId, level: SourceLevel) -> Result<(Arc<Rgb32f>, SourceInfo), String> {
        let p = self.catalog.photo(id).ok_or("no such photo")?.clone();
        let r = self.media.source_ref(&p, level).load_source()?;
        if let Some(info) = &r.info {
            self.learn_as_shot_wb(id, info);
        }
        let (image, info) = r.develop_input(&p.develop, source_info(&p));
        self.media.insert_source(id, level, r);
        Ok((image.to_f32(), info))
    }

    /// What a generative model is given of photo `id` for settings `s` (AI Remove, Generative Expand): the photo in its
    /// plain light, the decode with the Denoise and the whole-photo Deblur `s` asks for (its pixels are the photo the user
    /// sees, and can't be put on pixels the photo never had) but without the Camera Matching look, which a render puts on the stored fill as on
    /// the photo ([`lightcraft_develop::SpotFill::plain`]); and the facts to render it against, as a render has them.
    /// A full-size original comes in half floats (the tools read only the part around their stroke or canvas from it).
    pub fn plain_source_now(
        &mut self,
        id: PhotoId,
        s: &DevelopSettings,
        level: SourceLevel,
    ) -> Result<(lightcraft_raster::SourcePixels, SourceInfo), String> {
        let p = self.catalog.photo(id).ok_or("no such photo")?.clone();
        let r = self.media.source_ref(&p, level).load_source()?;
        if let Some(info) = &r.info {
            self.learn_as_shot_wb(id, info);
        }
        let input = (r.deblurred(r.image_for(s.denoise_amount()), s), r.info_or(source_info(&p)));
        self.media.insert_source(id, level, r);
        Ok(input)
    }

    /// [`Session::plain_source_now`] of the original itself at its own size (Deblur), as it was before any Deblur: `None`
    /// where it can't be read, also when a smart preview would stand in for it.
    pub(crate) fn plain_original_now(&mut self, id: PhotoId, s: &DevelopSettings) -> Option<(lightcraft_raster::SourcePixels, SourceInfo)> {
        let p = self.catalog.photo(id)?.clone();
        let r = self.media.source_ref(&p, SourceLevel::Full).load_source().ok().filter(|r| !r.from_proxy && !r.reduced)?;
        // (kept, so the call finds it decoded)
        self.media.insert_source(id, SourceLevel::Full, r);
        self.plain_source_now(id, &DevelopSettings { deblur: Vec::new(), ..s.clone() }, SourceLevel::Full).ok()
    }

    /// Whether photo `id`'s original can be read whole on this device, for a tool that would read it for a few of its
    /// pixels (AI Remove, Generative Expand): at its decode's peak, 20 bytes a pixel (what the zoom's check counts), within
    /// what an export may take here ([`crate::Session::export_limit`]). Always on a desktop, where memory swaps; on a
    /// phone a picture past it would end the app, so the tool works from the preview's pixels instead.
    pub(crate) fn original_fits(&self, id: PhotoId) -> bool {
        let Some(limit) = self.export_limit() else { return true };
        let px = self.catalog.photo(id).map_or(0, |p| (p.width as usize).saturating_mul(p.height as usize));
        px.saturating_mul(20) <= limit
    }

    /// [`Session::source_now`] for several photos at once, each with the facts its decoder gave
    /// ([`Session::source_info`], read before another photo can push it out of the cache): the
    /// ones not in memory are decoded in parallel, so a selection costs about one decode per core,
    /// not one after another. In the order of `asked`. Callers pass a few at a time (all of them are
    /// held decoded until this returns). Each photo is read as its develop settings (when given)
    /// would have it: the camera profile and the hot-pixel setting a source is decoded with come
    /// from them.
    pub(crate) fn sources_with(
        &mut self,
        asked: &[(PhotoId, Option<Arc<DevelopSettings>>)],
        level: SourceLevel,
    ) -> Vec<(PhotoId, Result<(Arc<Rgb32f>, SourceInfo), String>)> {
        use rayon::prelude::*;
        let reads = self.frame_reads(asked, level);
        let loaded: Vec<Result<DecodedSource, String>> = reads.par_iter().map(FrameRead::load).collect();
        loaded
            .into_iter()
            .zip(reads)
            .map(|(r, read)| {
                let FrameRead { id, photo, learns, stores, .. } = read;
                let r = r.map(|r| {
                    let image = r.image.to_f32();
                    if learns && let Some(info) = &r.info {
                        self.learn_as_shot_wb(id, info);
                    }
                    // read before the insert: the cache's budget may evict this very entry, and
                    // the header facts alone lack the decoder's camera colour
                    let facts = match r.info {
                        Some(_) => r.info_or(photo.as_deref().map(|p| self.media.with_profiles_for(p, source_info(p))).unwrap_or_default()),
                        None => photo.as_deref().map(|p| self.source_info_of(p)).unwrap_or_default(),
                    };
                    if stores {
                        self.media.insert_source(id, level, r);
                    }
                    (image, facts)
                });
                (id, r)
            })
            .collect()
    }

    /// How to read each of `asked` at `level`, as [`Session::sources_with`] reads them, without reading any: the
    /// reads can run on another thread ([`FrameRead::load`]) while the session stays in use.
    pub(crate) fn frame_reads(&mut self, asked: &[(PhotoId, Option<Arc<DevelopSettings>>)], level: SourceLevel) -> Vec<FrameRead> {
        // (`learns`: whether the decode is of the photo as it is, so what it reads of the file is the file's: a camera
        // profile the photo doesn't have yet changes the as-shot white a decode reads)
        // (`stores`: whether the decode may take the photo's place in the cache. One made with another camera profile or
        // hot-pixel setting than the photo has would evict the decode that stands in for it, and the next read of the photo
        // as it is would decode again, from a file that may be gone)
        let photos: Vec<(PhotoId, Option<Arc<Photo>>, bool, bool, bool)> = asked
            .iter()
            .map(|(id, develop)| {
                let (mut learns, mut stores, mut profiled) = (true, true, false);
                let photo = self.catalog.photo(*id).map(|p| match develop {
                    Some(d) if !Arc::ptr_eq(&p.develop, d) => {
                        let mut q = (**p).clone();
                        q.develop = d.clone();
                        learns = self.media.camera_profile_of(p).map(|c| c.0) == self.media.camera_profile_of(&q).map(|c| c.0);
                        profiled = !learns && self.media.camera_profile_of(&q).is_some();
                        stores = learns && p.develop.removes_hot_pixels() == q.develop.removes_hot_pixels();
                        Arc::new(q)
                    }
                    _ => p.clone(),
                });
                (*id, photo, learns, stores, profiled)
            })
            .collect();
        // (a smart preview keeps the file's own colour, no camera profile: a read made with another profile than the
        // photo's isn't served from it, whether it stands in for an offline original or an unreadable file)
        photos
            .into_iter()
            .map(|(id, photo, learns, stores, other_profile)| {
                let source = photo.as_ref().map(|p| self.media.source_ref(p, level));
                FrameRead { id, photo, source, learns, stores, other_profile }
            })
            .collect()
    }

    /// Record what a worker's reads found of the photos' files that the catalog doesn't have yet (the as-shot white
    /// balance), as [`Session::sources_with`] does for its own: `(photo, the decoder's facts)` of each read with `learns`.
    pub(crate) fn learn_from_reads(&mut self, learned: &[(PhotoId, SourceInfo)]) {
        for (id, info) in learned {
            self.learn_as_shot_wb(*id, info);
        }
    }
}

/// One photo's read of a source at a level, made ready by [`Session::frame_reads`] to run without the session.
pub(crate) struct FrameRead {
    pub id: PhotoId,
    photo: Option<Arc<Photo>>,
    source: Option<SourceRef>,
    /// The decode is of the photo as it is (see [`Session::frame_reads`]).
    pub learns: bool,
    stores: bool,
    other_profile: bool,
}

impl FrameRead {
    /// Decode the source.
    pub fn load(&self) -> Result<DecodedSource, String> {
        let mut r = self.source.clone().ok_or_else(|| "no such photo".to_string())?;
        if self.other_profile {
            without_proxy(&mut r)?;
        }
        r.load_source()
    }
}

/// Take away what would serve a read from a smart preview: its file, a decoded source made from one. An error when
/// nothing else is left to read, so the read fails with a reason.
fn without_proxy(r: &mut SourceRef) -> Result<(), String> {
    const WHY: &str = "only a smart preview is available, and it can't show the camera profile asked for";
    match r {
        SourceRef::Smart { .. } => Err(WHY.into()),
        SourceRef::Loaded(d) if d.from_proxy => Err(WHY.into()),
        SourceRef::Fit { from, .. } if from.from_proxy => Err(WHY.into()),
        SourceRef::File { fallback, .. } => {
            *fallback = None;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The long edge to read photo `p`'s source at for an export `out_long` pixels long, when that is less than half the
/// photo's own size (so reading it smaller saves much). It leaves every output pixel a source pixel of its own, with a
/// margin for the geometry stage's lens, perspective and straightening.
pub(crate) fn export_source_edge(p: &Photo, out_long: usize) -> Option<usize> {
    let (w, h) = (p.width.max(1) as usize, p.height.max(1) as usize);
    let (nw, nh) = lightcraft_pipeline::native_output_size(w, h, &p.develop);
    let native = nw.max(nh);
    if !native.is_finite() || native < 1.0 {
        return None;
    }
    let long = w.max(h) as f64;
    let wanted = long * (out_long as f64 / native).min(1.0);
    let needed = (wanted * 1.12).ceil();
    if needed * 2.0 <= long {
        return Some(needed as usize);
    }
    // Just over half (a 4096 px export of a 48 MP photo, whose half is 4032 px) still takes the half-size source, a
    // few per cent short of the output: the whole original would cost a phone ~3 GB more than it has.
    let half = (long / 2.0).floor();
    (wanted <= half * 1.05).then_some(half as usize)
}

/// How many pixels the source of an export `out_long` pixels long has: the photo's own, or fewer when a DNG is read
/// at the size the export needs ([`export_source_edge`]).
pub(crate) fn export_source_pixels(p: &Photo, out_long: usize) -> usize {
    let px = (p.width.max(1) as usize).saturating_mul(p.height.max(1) as usize);
    if p.kind == MediaKind::Image {
        // An export up to a preview's size reads the picture at that size (the codec fits it while decoding: a JPEG in
        // the DCT domain), so it holds that many pixels, not the photo's: counted whole, a 2048 px export of a 267 MP JPEG
        // needed 15 GB and a phone refused it at any size. Its decode still passes through the whole picture: a
        // progressive JPEG keeps every coefficient (3 bytes a pixel at 4:2:0), any other format decodes it whole first
        // (15 bytes a pixel), counted here as the source pixels that cost as much (`export_need`'s 56 bytes each).
        let level = SourceLevel::for_size(source_edge_needed(p, &p.develop, true, out_long));
        if level == SourceLevel::Full {
            return px;
        }
        let long = p.width.max(p.height).max(1) as f64;
        let fitted = ((px as f64) * (level.max_edge() as f64 / long).min(1.0).powi(2)).ceil() as usize;
        let decode = px.saturating_mul(if p.format.eq_ignore_ascii_case("JPEG") { 3 } else { 15 }) / 56;
        return fitted.max(decode).min(px);
    }
    if !p.camera_format().eq_ignore_ascii_case("DNG") {
        return px;
    }
    match export_source_edge(p, out_long) {
        Some(edge) => {
            let long = p.width.max(p.height).max(1) as f64;
            ((px as f64) * (edge as f64 / long).powi(2)).ceil() as usize
        }
        None => px,
    }
}

/// Raw formats that are single-plane mosaics, which [`lightcraft_raw::RawImage::develop_binned_masked`] bins by blocks (a DNG
/// has a rule of its own, above). Fujifilm's RAF is an X-Trans mosaic (binned by 3 or more, see [`export_binned_need`]) or,
/// on a GFX, a Bayer one; `can_bin` decides which at load time.
fn mosaic_raw(p: &Photo) -> bool {
    ["ARW", "NEF", "NRW", "RW2", "RWL", "CR3", "CR2", "PEF", "SRW", "ORF", "ORI", "ERF", "MRW", "RAF"]
        .iter()
        .any(|f| p.camera_format().eq_ignore_ascii_case(f))
}

/// The long edge the source of an export `out_long` pixels long (of `out_px` pixels) is read at, for a mosaic raw. Up to a
/// preview's size that is the preview's (the loader has always binned the mosaic for it, whatever the device). A bigger
/// export reads the whole sensor, except on a device whose memory limit ([`crate::Session::export_limit`]) the whole sensor
/// would not fit, when an export of at most half the photo's size is read binned too (a 42 MP raw's 2.5 GB becomes 1 GB).
/// `None`: not a mosaic raw, or the whole sensor. `export_job` narrows its read to this and the memory check
/// ([`export_binned_need`]) is made of it, so what is promised is what is done.
pub(crate) fn export_binned_edge(session: &crate::Session, p: &Photo, out_long: usize, out_px: usize) -> Option<usize> {
    if !mosaic_raw(p) {
        return None;
    }
    let level = SourceLevel::for_size(out_long);
    if level != SourceLevel::Full {
        return Some(level.max_edge());
    }
    let limit = session.export_limit()?;
    let edge = export_source_edge(p, out_long)?;
    (crate::memory::export_need(export_source_pixels(p, out_long), out_px) > limit).then_some(edge)
}

/// What an export read at [`export_binned_edge`] needs: the mosaic binned by the largest block that keeps 90 % of
/// `edge` (the loader's rule, `bin_factor`; a sensor too small for any block is demosaiced whole), plus the samples and file
/// the decode holds before it bins (about 4 bytes a pixel of the sensor). An X-Trans RAF has no 2 × 2 block with all three
/// colours, so its blocks start at 3: counted at 2 it would promise a read the loader does not make.
pub(crate) fn export_binned_need(p: &Photo, edge: usize, out_px: usize) -> usize {
    let (w, h) = (p.width.max(1) as usize, p.height.max(1) as usize);
    let keep = edge.saturating_mul(9) / 10;
    let blocks: &[usize] = if p.camera_format().eq_ignore_ascii_case("RAF") { &[8, 6, 4, 3] } else { &[8, 6, 4, 2] };
    let Some(k) = blocks.iter().copied().find(|k| w.max(h) / k >= keep) else {
        return crate::memory::export_need(w.saturating_mul(h), out_px);
    };
    crate::memory::export_need((w / k).saturating_mul(h / k), out_px).saturating_add(w.saturating_mul(h).saturating_mul(4))
}

/// `loader` with the pictures it gives cut to the shape of a `width × height` frame ([`frame_to`]).
fn framed_loader(loader: &PreviewLoader, width: f64, height: f64) -> PreviewLoader {
    if !(width > 0.0 && height > 0.0) {
        return loader.clone();
    }
    let (inner, aspect) = (loader.clone(), width / height);
    Arc::new(move |path: &str, edge: usize| inner(path, edge).map(|img| frame_to(img, aspect)))
}

/// A Panasonic raw imported whole whose only departure from the camera's defaults is the camera's own aspect-ratio frame,
/// its import crop ([`CameraCrop`], [`crate::import::commit_prepared`]): still as imported, so its camera JPEG (the whole
/// area) cut to that frame ([`frame_to`]) is a fair stand-in, as for a raw with no crop. Not another maker's: their
/// frames are part of how their decoders and JPEGs work today.
fn at_camera_frame(p: &Photo) -> bool {
    let Some(look) = &p.import_look else { return false };
    let mut defaults = p.camera_defaults();
    defaults.crop.geometry.rect = look.crop.geometry.rect;
    // (the colour noise reduction import gave it is not a departure, as in `has_import_look`)
    defaults.detail.nr_color = look.detail.nr_color;
    p.camera_format().eq_ignore_ascii_case("RW2") && p.develop_is(defaults)
}

/// A camera's embedded JPEG cut to the frame of the photo it belongs to (`aspect`, width over height). Some cameras show
/// the whole sensor in their JPEG while the raw's default crop is the in-camera aspect ratio (Panasonic: a 16:9 shot is
/// the middle of its 4:3 sensor); a thumbnail made from the JPEG then showed another frame than the render that replaced
/// it, and a photo changed shape when its page settled. The cut is around the centre, where the in-camera crops are.
/// Left alone: a picture of the frame's shape within what resizing rounds, one turned the other way, and a frame that
/// would keep less than half of it (that is no aspect-ratio setting).
pub(super) fn frame_to(img: Rgba8, aspect: f64) -> Rgba8 {
    let (w, h) = (img.width, img.height);
    if w == 0 || h == 0 || !(aspect.is_finite() && aspect > 0.0) {
        return img;
    }
    let have = w as f64 / h as f64;
    if (have / aspect - 1.0).abs() < 0.02 || (have - 1.0) * (aspect - 1.0) < 0.0 {
        return img;
    }
    let (cw, ch) =
        if aspect < have { (((h as f64 * aspect).round() as usize).clamp(1, w), h) } else { (w, ((w as f64 / aspect).round() as usize).clamp(1, h)) };
    if cw.saturating_mul(ch).saturating_mul(2) < w.saturating_mul(h) {
        return img;
    }
    img.into_crop((w - cw) / 2, (h - ch) / 2, cw, ch)
}
