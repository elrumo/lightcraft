//! Which everyday things a photo shows, and how many of each: a detector ([`ObjectEngine`]; YOLOX-S with the `vision`
//! feature) looks at each photo in a neutral rendering, in the same background pass as the description, the text and
//! the faces. What it found answers the filter's "shows a dog", "at least two people", "without a car"
//! ([`lightcraft_catalog::Filter::objects`]), which a search by description can't: that one only ranks photos by how
//! well a sentence fits, and neither counts nor leaves out.
//!
//! It is opt-in and its own download, like the face models. What was found is derived data in the library's `search/`
//! folder, keyed by content; once it is there the filter works, whether or not the detector still is.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use lightcraft_catalog::{Filter, ObjectRule, PhotoId, ViewRevision};
use lightcraft_vision::Key;
use lightcraft_vision::objects::{CLASSES, ENGINE, Kind, ObjectEngine, ObjectIndex, kinds_of};
use serde_json::{Value, json};

use super::{IndexJob, READ_FAILURES, Shared, Vision};
use crate::media::content_key;
use crate::{Session, guard, memory};

/// The detector's licence (not LightCraft's): shown before downloading.
pub const OBJECTS_LICENSE_NAME: &str = "Apache License 2.0 (Megvii, YOLOX)";
pub const OBJECTS_LICENSE_URL: &str = "https://github.com/Megvii-BaseDetection/YOLOX";
/// Download size of the detector.
pub const OBJECTS_BYTES: u64 = 35_858_002;
/// How errors about a missing detector start (the UI offers the download on it).
pub const OBJECTS_NOT_INSTALLED: &str = "The model that finds things in photos is not installed";
/// Folder of the detector inside [`Vision::dir`].
pub const OBJECTS_DIR: &str = "objects";
/// Long edge of the rendering a photo is looked at in (what the detector reads).
pub(super) const OBJECTS_EDGE: usize = 640;

/// Where what was found is kept and which detector found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ObjectSpec {
    pub path: Option<PathBuf>,
    pub engine: String,
}

/// How a worker thread gets the detector.
#[derive(Clone)]
pub(super) struct DetectorProvider {
    injected: Option<Arc<dyn ObjectEngine>>,
    dir: Option<PathBuf>,
}

/// What the photos showing something were worked out from: the library, its revision, what was found.
type FoundKey = (Option<PathBuf>, ViewRevision, u64);

/// One kind of thing in the library's photos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thing {
    pub name: &'static str,
    /// Photos that show it.
    pub photos: usize,
    /// The most of it in one photo.
    pub most: u8,
}

/// The things in the library's photos, as last worked out.
#[derive(Default)]
pub(super) struct Things {
    found: Option<(FoundKey, Arc<Vec<Thing>>, usize)>,
    /// The library's photos that answer the rules last asked for (the view asks for them more than once).
    showing: Mutex<Option<(FoundKey, Vec<ObjectRule>, Arc<Vec<PhotoId>>)>>,
}

/// The detector's class called `name` (any case).
pub fn class_of(name: &str) -> Option<u8> {
    CLASSES.iter().position(|c| c.eq_ignore_ascii_case(name.trim())).and_then(|i| u8::try_from(i).ok())
}

/// `rules` as they are kept (each thing by the detector's spelling of it), or what is wrong with one of them.
pub fn check_rules(rules: &[ObjectRule]) -> Result<Vec<ObjectRule>, String> {
    let named = |(class, rule): (u8, ObjectRule)| Some(ObjectRule { thing: CLASSES.get(usize::from(class))?.to_string(), ..rule });
    Ok(by_class(rules)?.into_iter().filter_map(named).collect())
}

/// `rules` with the class each is about, or what is wrong with one of them.
fn by_class(rules: &[ObjectRule]) -> Result<Vec<(u8, ObjectRule)>, String> {
    rules
        .iter()
        .map(|r| {
            let class =
                class_of(&r.thing).ok_or_else(|| format!("`{}` is not a thing photos are searched for (vision.objects lists them)", r.thing))?;
            if !r.can_hold() {
                return Err(format!("no photo shows at least {} and at most {} of `{}`", r.range().0, r.range().1, r.thing));
            }
            Ok((class, r.clone()))
        })
        .collect()
}

/// Whether a photo that shows `kinds` answers every rule.
fn answers(kinds: &[Kind], rules: &[(u8, ObjectRule)]) -> bool {
    rules.iter().all(|(class, rule)| {
        let seen = kinds.iter().find(|k| k.class == *class);
        rule.holds(seen.map_or(0, |k| k.count), seen.is_some())
    })
}

impl Vision {
    /// Use `engine` instead of loading the detector from the model folder (tests, other hosts).
    pub fn set_object_engine(&mut self, engine: Arc<dyn ObjectEngine>) {
        self.injected_objects = Some(engine);
    }

    /// Where the detector lives (inside the model folder).
    pub fn objects_dir(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(OBJECTS_DIR))
    }

    /// Whether this device can look for things itself (this build has the model's code, or a host supplied one).
    pub fn objects_available(&self) -> bool {
        (cfg!(feature = "vision") && !self.thin) || self.injected_objects.is_some()
    }

    /// Whether the detector's file is in place.
    pub fn objects_installed(&self) -> bool {
        #[cfg(feature = "vision")]
        let on_disk = self.objects_dir().is_some_and(|dir| lightcraft_vision::objects::model::is_model_dir(&dir));
        #[cfg(not(feature = "vision"))]
        let on_disk = false;
        self.injected_objects.is_some() || on_disk
    }

    /// Looking for things is wanted (the user's choice) and this device can do it.
    pub fn objects_ready(&self) -> bool {
        self.objects && self.objects_installed()
    }

    /// Changes whenever what was found may have (part of the view's cache key).
    pub fn objects_rev(&self) -> u64 {
        self.shared.objects_rev.load(Ordering::Relaxed)
    }

    /// The detector's download state.
    pub fn objects_download_status(&self) -> Value {
        #[cfg(feature = "vision")]
        {
            let s = self.objects_download.status();
            json!({"running": s.running, "done": s.done, "total": s.total, "file": s.file, "error": s.error, "cancelled": s.cancelled, "finished": s.finished})
        }
        #[cfg(not(feature = "vision"))]
        json!({"running": false, "done": 0, "total": 0, "file": "", "error": null, "cancelled": false, "finished": false})
    }

    /// Start downloading the detector on a background thread. `Ok(false)` when it is installed or downloading already.
    pub fn start_objects_download(&self, activity: &crate::activity::Activity) -> Result<bool, String> {
        if !self.objects_available() {
            return Err("finding things in photos is not available in this build".into());
        }
        if self.objects_installed() {
            return Ok(false);
        }
        #[cfg(feature = "vision")]
        {
            let dir = self.objects_dir().ok_or("no folder is set for the search models")?;
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            let parts = lightcraft_vision::models::object_downloads(&dir, env.as_deref(), self.mirrors_file.as_deref());
            self.objects_download.start_parts(
                OBJECTS_DIR,
                parts,
                lightcraft_vision::models::Options::default(),
                activity,
                "Model for things in photos",
            )
        }
        #[cfg(not(feature = "vision"))]
        {
            let _ = activity;
            Ok(false)
        }
    }

    /// Stop a running download (its partial file stays, to resume). False when none runs.
    pub fn cancel_objects_download(&self) -> bool {
        #[cfg(feature = "vision")]
        return self.objects_download.cancel();
        #[cfg(not(feature = "vision"))]
        false
    }

    /// The id of the detector whose findings this library uses.
    fn objects_engine(&self) -> String {
        self.injected_objects.as_ref().map_or(ENGINE, |e| e.engine()).to_string()
    }

    /// The detector and how to reach it from a worker thread, or why it can't be.
    pub(super) fn detector_provider(&self) -> Result<DetectorProvider, String> {
        if self.objects_installed() {
            return Ok(DetectorProvider { injected: self.injected_objects.clone(), dir: self.objects_dir() });
        }
        if !self.objects_available() {
            return Err("finding things in photos is not available in this build".into());
        }
        if self.objects_download_status()["running"].as_bool() == Some(true) {
            return Err(format!("{OBJECTS_NOT_INSTALLED} yet: it is downloading."));
        }
        Err(format!(
            "{OBJECTS_NOT_INSTALLED}. Download it (about {:.0} MB, Apache 2.0 licence) with `vision.objects.download {{\"acknowledged\": true}}`.",
            OBJECTS_BYTES as f64 / 1e6
        ))
    }
}

/// The detector, loading it first if needed.
fn acquire_detector(shared: &Shared, provider: &DetectorProvider) -> Result<Arc<dyn ObjectEngine>, String> {
    if let Some(e) = &provider.injected {
        shared.touch();
        return Ok(e.clone());
    }
    let mut slot = shared.detector.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(e) = slot.as_ref() {
        shared.touch();
        return Ok(e.clone());
    }
    shared.loading.store(true, Ordering::SeqCst);
    let loaded = load_detector(provider.dir.as_deref());
    shared.loading.store(false, Ordering::SeqCst);
    let e = loaded?;
    *slot = Some(e.clone());
    shared.loaded.store(true, Ordering::SeqCst);
    shared.touch();
    Ok(e)
}

fn load_detector(dir: Option<&std::path::Path>) -> Result<Arc<dyn ObjectEngine>, String> {
    #[cfg(feature = "vision")]
    {
        let dir = dir.ok_or("no folder is set for the search models")?;
        let model = guard::catch("loading the model that finds things", || lightcraft_vision::objects::model::Yolox::load(dir))?
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(model))
    }
    #[cfg(not(feature = "vision"))]
    {
        let _ = dir;
        Err("finding things in photos is not available in this build".into())
    }
}

/// Opens what was found at `spec` (another detector's, or damaged, is derived data: started over).
fn open_index(spec: &ObjectSpec) -> Result<ObjectIndex, String> {
    use lightcraft_vision::Error;
    let Some(path) = &spec.path else { return Ok(ObjectIndex::in_memory(&spec.engine)) };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("can't create {}: {e}", parent.display()))?;
    }
    match ObjectIndex::open(path, &spec.engine) {
        Ok(ix) => Ok(ix),
        Err(Error::Mismatch { .. } | Error::Format(_)) => {
            log::info!("the things found in {} are another detector's or damaged: starting over", path.display());
            let _ = std::fs::remove_file(path);
            ObjectIndex::open(path, &spec.engine).map_err(|e| e.to_string())
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Runs `f` on what was found at `spec`, opening it first (or again, when it is another library's).
pub(super) fn with_objects<R>(shared: &Shared, spec: &ObjectSpec, f: impl FnOnce(&mut ObjectIndex) -> R) -> Result<R, String> {
    let mut slot = shared.objects.lock().unwrap_or_else(PoisonError::into_inner);
    if slot.as_ref().is_none_or(|(p, ix)| *p != spec.path || ix.engine() != spec.engine) {
        let ix = open_index(spec)?;
        *slot = Some((spec.path.clone(), ix));
        shared.objects_rev.fetch_add(1, Ordering::Relaxed);
    }
    let (_, ix) = slot.as_mut().ok_or("what was found in the photos is unavailable")?;
    let before = ix.revision();
    let r = f(ix);
    if ix.revision() != before {
        shared.objects_rev.fetch_add(1, Ordering::Relaxed);
    }
    Ok(r)
}

/// Looks for things in `work`'s photos, one at a time, and keeps what it finds.
pub(super) fn find_objects(
    shared: &Arc<Shared>,
    provider: &DetectorProvider,
    spec: &ObjectSpec,
    work: Vec<(Key, crate::media::RenderJob)>,
    job: &IndexJob,
) -> Result<(), String> {
    if work.is_empty() {
        return Ok(());
    }
    let engine = acquire_detector(shared, provider)?;
    let mut failures = 0;
    for (key, render) in work {
        shared.wait_while_held(job);
        if job.cancel.load(Ordering::Relaxed) {
            break;
        }
        let found = memory::in_background(|| render.run().rendered)
            .and_then(|r| guard::catch("finding things in a photo", || engine.objects(&r.image)).and_then(|t| t.map_err(|e| e.to_string())));
        let stopped = match found {
            Ok(found) => {
                failures = 0;
                if with_objects(shared, spec, |ix| ix.insert(key, kinds_of(&found)).is_err())? {
                    job.failed.fetch_add(1, Ordering::Relaxed);
                }
                None
            }
            Err(e) => {
                log::debug!("things in photos: can't look at a photo: {e}");
                job.failed.fetch_add(1, Ordering::Relaxed);
                failures += 1;
                (failures >= READ_FAILURES).then(|| format!("looking for things stopped after {READ_FAILURES} photos in a row failed: {e}"))
            }
        };
        job.done.fetch_add(1, Ordering::Relaxed);
        shared.touch();
        if let Some(e) = stopped {
            job.fail(e);
            return Ok(());
        }
    }
    Ok(())
}

impl Session {
    /// What was found in this library's photos: in its `search/` folder, else in memory only.
    pub(super) fn vision_objects_spec(&self) -> ObjectSpec {
        let engine = self.vision.objects_engine();
        let path = self.library.as_ref().filter(|l| l.on_disk).map(|l| l.dir.join("search").join(format!("objects-{engine}.bin")));
        ObjectSpec { path, engine }
    }

    /// Runs `f` on what was found, without making a file for a library nobody looked at.
    fn read_objects<R>(&self, f: impl FnOnce(&mut ObjectIndex) -> R) -> Option<R> {
        let spec = self.vision_objects_spec();
        if spec.path.as_ref().is_some_and(|p| !p.is_file()) {
            return None;
        }
        with_objects(&self.vision.shared, &spec, f).map_err(|e| log::warn!("things in photos: {e}")).ok()
    }

    /// The ones of `photos` that answer every one of `rules`. A photo nobody has looked at answers none, not even one
    /// that asks for photos without a thing: what it shows isn't known.
    pub(crate) fn photos_showing(&self, photos: Vec<PhotoId>, rules: &[ObjectRule]) -> Vec<PhotoId> {
        if rules.is_empty() {
            return photos;
        }
        // (a rule from a saved filter that this version doesn't know: nothing is known to answer it)
        let Ok(rules) = by_class(rules) else { return Vec::new() };
        self.read_objects(|ix| {
            photos
                .into_iter()
                .filter(|id| {
                    let kinds = self.catalog.photo(*id).and_then(|p| ix.kinds(&Key::of(&content_key(p))));
                    kinds.is_some_and(|kinds| answers(kinds, &rules))
                })
                .collect()
        })
        .unwrap_or_default()
    }

    /// What the photos showing something are worked out from, as it is now.
    fn found_key(&self) -> FoundKey {
        // (opening what was found moves its revision: it is opened before that is read)
        let _ = self.read_objects(|_| ());
        (self.vision_objects_spec().path, self.catalog.view_revision(false), self.vision.objects_rev())
    }

    /// Changes whenever what was found in this library's photos may have (part of the view's cache key).
    pub(crate) fn things_rev(&self) -> u64 {
        self.found_key().2
    }

    /// `f` with its rules about what photos show ([`Filter::objects`]) turned into the photos that answer them, which
    /// the catalog can go by ([`Filter::only`]).
    pub(crate) fn only_showing(&self, mut f: Filter) -> Filter {
        if f.objects.is_empty() {
            return f;
        }
        let key = self.found_key();
        let mut kept = self.vision.things.showing.lock().unwrap_or_else(PoisonError::into_inner);
        let showing = match kept.as_ref().filter(|(k, rules, _)| *k == key && *rules == f.objects) {
            Some((_, _, showing)) => showing.clone(),
            None => {
                let showing = Arc::new(self.photos_showing(self.catalog.photos().map(|p| p.id).collect(), &f.objects));
                *kept = Some((key, f.objects.clone(), showing.clone()));
                showing
            }
        };
        // (best matches first stays so; an empty list of a search by description is no match, not no search)
        f.only = if f.only.is_empty() && f.semantic.is_none() {
            showing.to_vec()
        } else {
            let showing: std::collections::HashSet<PhotoId> = showing.iter().copied().collect();
            f.only.iter().copied().filter(|id| showing.contains(id)).collect()
        };
        f.only_none |= f.only.is_empty();
        f
    }

    /// The things the library's photos show, the most frequent first, and how many of the photos were looked at.
    pub fn things(&mut self) -> (Arc<Vec<Thing>>, usize) {
        let key = self.found_key();
        if let Some((k, things, looked)) = &self.vision.things.found
            && *k == key
        {
            return (things.clone(), *looked);
        }
        let photos = self.vision_keys();
        let (mut by, mut looked): (HashMap<u8, (usize, u8)>, usize) = (HashMap::new(), 0);
        let _ = self.read_objects(|ix| {
            for (key, ids) in &photos {
                // (a hidden photo is in no count)
                let shown = ids.iter().filter(|id| self.catalog.photo(**id).is_some_and(|p| !self.catalog.is_hidden(p))).count();
                let Some(kinds) = ix.kinds(key).filter(|_| shown > 0) else { continue };
                looked += shown;
                for k in kinds.iter().filter(|k| k.count > 0) {
                    let (n, most) = by.entry(k.class).or_default();
                    *n += shown;
                    *most = (*most).max(k.count);
                }
            }
        });
        let mut things: Vec<Thing> =
            by.into_iter().filter_map(|(c, (photos, most))| Some(Thing { name: CLASSES.get(usize::from(c))?, photos, most })).collect();
        things.sort_by(|a, b| b.photos.cmp(&a.photos).then(a.name.cmp(b.name)));
        let things = Arc::new(things);
        self.vision.things.found = Some((key, things.clone(), looked));
        (things, looked)
    }

    /// The `objects` block of `vision.model.status`.
    pub fn objects_status(&self) -> Value {
        let v = &self.vision;
        json!({
            "available": v.objects_available(),
            "enabled": v.objects,
            "installed": v.objects_installed(),
            "dir": v.objects_dir().map(|d| d.display().to_string()),
            "engine": v.objects_engine(),
            "looked": self.read_objects(|ix| ix.len()),
            "sizeBytes": OBJECTS_BYTES,
            "license": OBJECTS_LICENSE_NAME,
            "licenseUrl": OBJECTS_LICENSE_URL,
            "download": v.objects_download_status(),
        })
    }
}
