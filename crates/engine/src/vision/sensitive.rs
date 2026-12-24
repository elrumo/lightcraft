//! Possibly sensitive photos (nudity and the like): a classifier ([`Classifier`]; Falconsai's ViT with the
//! `vision` feature) scores each photo from a neutral rendering in the same background pass as the
//! description, the text and the faces, and the photos it scores at least [`SENSITIVE_MIN`] are listed
//! (`library.source {kind: "sensitive"}`) and can be blurred in the grid. Nothing is hidden or changed by
//! it: the person reviews the list and hides what they want (Hide All).
//!
//! It is opt-in and its own download, like the face models. The scores are derived data in the library's
//! `search/` folder; a device that can't run the model (iOS, the web) lists the photos the sync server
//! flagged (`GET /api/sensitive`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use lightcraft_catalog::PhotoId;
use lightcraft_vision::{Classifier, Key, SensitiveIndex};
use serde_json::{Value, json};
use web_time::Instant;

use super::server::{Aux, why};
use super::{IndexJob, READ_FAILURES, Shared, Vision};
use crate::cloud_sync::{Body, Done};
use crate::{Session, guard, memory};

/// The classifier's licence (not LightCraft's): shown before downloading.
pub const SENSITIVE_LICENSE_NAME: &str = "Apache License 2.0 (Falcons.ai, nsfw_image_detection)";
pub const SENSITIVE_LICENSE_URL: &str = "https://huggingface.co/Falconsai/nsfw_image_detection";
/// Download size of the classifier.
pub const SENSITIVE_BYTES: u64 = 87_333_629;
/// How errors about a missing classifier start (the UI offers the download on it).
pub const SENSITIVE_NOT_INSTALLED: &str = "The sensitive-content model is not installed";
/// Folder of the classifier inside [`Vision::dir`].
pub const SENSITIVE_DIR: &str = "nsfw";
/// Photos scored at least this are listed as possibly sensitive.
// ponytail: one fixed cut-off, not calibrated on a real library; make it a setting if it flags too much or too little.
pub const SENSITIVE_MIN: f32 = 0.7;
/// How long the server's list is used before it is asked again.
const SERVER_TTL: web_time::Duration = web_time::Duration::from_secs(60);

/// Where the scores live and which classifier made them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ClassSpec {
    pub path: Option<PathBuf>,
    pub engine: String,
}

/// How a worker thread gets the classifier.
#[derive(Clone)]
pub(super) struct ClassifierProvider {
    injected: Option<Arc<dyn Classifier>>,
    dir: Option<PathBuf>,
    /// The user's choice of weights (`auto`, `cpu`, `gpu`).
    backend: String,
    /// The user's choice of model (`auto`, `compact`, `large`).
    model: String,
    /// The frontend's conversion that checks photos instead, when it does: its folder, and whether it is the large model's.
    host: Option<(PathBuf, bool)>,
}

/// What the list of possibly sensitive photos was worked out from (the library, the scores here, the server's).
pub(super) type ListKey = (u64, u64, u64, u64);

/// Marks kept at most (a device's own and what the server sends back: untrusted).
// ponytail: one synced document holds them all; a person who marks tens of thousands of photos wants a rule, not a mark each.
pub(crate) const MARKS_MAX: usize = 50_000;

/// The flagged photos the server listed, as of when it was asked.
#[derive(Default)]
pub(crate) struct ServerFlags {
    pub flagged: Option<(Instant, Arc<HashMap<Key, f32>>)>,
    asked: Option<Instant>,
    /// Bumped when a new answer arrives.
    pub rev: u64,
}

impl Vision {
    /// Replace the person's marks (what a saved or synced list says): a key that isn't a content hash is dropped.
    pub(crate) fn set_sensitive_marks(&mut self, marks: impl IntoIterator<Item = (String, bool)>) {
        let marks: std::collections::BTreeMap<String, bool> =
            marks.into_iter().filter(|(k, _)| Key::from_hex(k).is_some()).take(MARKS_MAX).map(|(k, v)| (k.to_ascii_lowercase(), v)).collect();
        if marks != self.sensitive_marks {
            self.sensitive_marks = marks;
            self.sensitive_marks_rev = self.sensitive_marks_rev.wrapping_add(1);
        }
    }

    /// Use `classifier` instead of loading the model from the model folder (tests, other hosts).
    pub fn set_classifier(&mut self, classifier: Arc<dyn Classifier>) {
        self.injected_classifier = Some(classifier);
    }

    /// Where the classifier lives (inside the model folder).
    pub fn sensitive_dir(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(SENSITIVE_DIR))
    }

    /// Whether this device can check photos itself (this build has the model's code, or a host supplied one).
    pub fn sensitive_available(&self) -> bool {
        (cfg!(feature = "vision") && !self.thin) || self.injected_classifier.is_some()
    }

    /// Whether the classifier's file is in place (or the frontend's conversion of it).
    pub fn sensitive_installed(&self) -> bool {
        if self.injected_classifier.is_some() || self.sensitive_host().is_some() {
            return true;
        }
        #[cfg(feature = "vision")]
        if let Some(dir) = self.sensitive_dir() {
            return lightcraft_vision::nsfw::is_model_dir(&dir);
        }
        false
    }

    /// Whether the CPU model's file is in place.
    pub fn sensitive_cpu_installed(&self) -> bool {
        #[cfg(feature = "vision")]
        if let Some(dir) = self.sensitive_dir() {
            return dir.join(lightcraft_vision::nsfw::MODEL_FILE).is_file();
        }
        false
    }

    /// Whether the large model's CPU file is in place.
    pub fn sensitive_large_installed(&self) -> bool {
        #[cfg(feature = "vision")]
        if let Some(dir) = self.sensitive_dir() {
            return lightcraft_vision::nsfw::large_cpu_installed(&dir);
        }
        false
    }

    /// Whether the large model's GPU weights are in place.
    pub fn sensitive_large_gpu_installed(&self) -> bool {
        #[cfg(feature = "vision")]
        if let Some(dir) = self.sensitive_dir() {
            return lightcraft_vision::nsfw::large_gpu_installed(&dir);
        }
        false
    }

    /// This device has a GPU the classifier can run on (its weights are offered as a download).
    pub fn sensitive_gpu_available(&self) -> bool {
        cfg!(feature = "vision") && !self.thin && cfg!(any(target_os = "macos", target_os = "ios"))
    }

    /// Whether the GPU weights' file is in place.
    pub fn sensitive_gpu_installed(&self) -> bool {
        #[cfg(feature = "vision")]
        if let Some(dir) = self.sensitive_dir() {
            return dir.join(lightcraft_vision::nsfw::GPU_WEIGHTS_FILE).is_file();
        }
        false
    }

    /// The frontend's conversion of the model that checks photos (the user's, or the large one when `auto` and either of
    /// its files is here), when the weights are the automatic choice and it is downloaded and on: its folder, and whether it
    /// is the large model's. It gives the model's own scores, so it stands in for the model's files (card #516).
    pub(super) fn sensitive_host(&self) -> Option<(PathBuf, bool)> {
        #[cfg(feature = "vision")]
        if self.sensitive_backend == "auto" {
            use lightcraft_vision::nsfw::{self, Variant};
            let large = match Variant::from_name(&self.sensitive_model).unwrap_or_default() {
                Variant::Large => true,
                Variant::Compact => false,
                Variant::Auto => {
                    self.sensitive_dir().is_some_and(|d| nsfw::large_installed(&d)) || self.host_models.dir(nsfw::LARGE_HOST_ID).is_some()
                }
            };
            return self.host_models.dir(if large { nsfw::LARGE_HOST_ID } else { nsfw::HOST_ID }).map(|d| (d, large));
        }
        None
    }

    /// Checking photos is wanted (the user's choice) and this device can do it.
    pub fn sensitive_ready(&self) -> bool {
        self.sensitive && self.sensitive_installed()
    }

    /// The sync server checks this user's photos (an admin turned it on).
    pub fn server_sensitive(&self) -> bool {
        self.remote.supported() && self.remote.status.as_ref().is_some_and(|s| s["sensitive"]["enabled"].as_bool() == Some(true))
    }

    /// Photos checked here (0 until the scores have been opened).
    pub fn sensitive_checked(&self) -> usize {
        self.shared.sensitive_len.load(Ordering::Relaxed)
    }

    /// Changes whenever the flagged photos may have (a view's cache key, and what a frontend reads again the photos'
    /// `sensitive` flag on): scores here, the server's list, and the person's own marks.
    pub fn sensitive_rev(&self) -> u64 {
        self.shared.sensitive_rev.load(Ordering::Relaxed).wrapping_add(self.remote.sensitive.rev << 32).wrapping_add(self.sensitive_marks_rev << 48)
    }

    /// The classifier's download state.
    pub fn sensitive_download_status(&self) -> Value {
        #[cfg(feature = "vision")]
        {
            let s = self.sensitive_download.status();
            json!({"running": s.running, "done": s.done, "total": s.total, "file": s.file, "error": s.error, "cancelled": s.cancelled, "finished": s.finished})
        }
        #[cfg(not(feature = "vision"))]
        json!({"running": false, "done": 0, "total": 0, "file": "", "error": null, "cancelled": false, "finished": false})
    }

    /// Start downloading the classifier on a background thread. `Ok(false)` when it is installed or
    /// downloading already.
    pub fn start_sensitive_download(&self, activity: &crate::activity::Activity) -> Result<bool, String> {
        if !self.sensitive_available() {
            return Err("checking photos for sensitive content is not available in this build".into());
        }
        if self.sensitive_cpu_installed() {
            return Ok(false);
        }
        #[cfg(feature = "vision")]
        {
            let dir = self.sensitive_dir().ok_or("no folder is set for the search models")?;
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            let parts = lightcraft_vision::models::nsfw_downloads(&dir, env.as_deref(), self.mirrors_file.as_deref());
            self.sensitive_download.start_parts("nsfw", parts, lightcraft_vision::models::Options::default(), activity, "Sensitive-content model")
        }
        #[cfg(not(feature = "vision"))]
        {
            let _ = activity;
            Ok(false)
        }
    }

    /// Stop a running download (its partial file stays, to resume). False when none runs.
    pub fn cancel_sensitive_download(&self) -> bool {
        #[cfg(feature = "vision")]
        return self.sensitive_download.cancel();
        #[cfg(not(feature = "vision"))]
        false
    }

    /// The GPU weights' download state.
    pub fn sensitive_gpu_download_status(&self) -> Value {
        #[cfg(feature = "vision")]
        {
            let s = self.sensitive_gpu_download.status();
            json!({"running": s.running, "done": s.done, "total": s.total, "file": s.file, "error": s.error, "cancelled": s.cancelled, "finished": s.finished})
        }
        #[cfg(not(feature = "vision"))]
        json!({"running": false, "done": 0, "total": 0, "file": "", "error": null, "cancelled": false, "finished": false})
    }

    /// Start downloading the GPU weights. `Ok(false)` when they are here or downloading already.
    pub fn start_sensitive_gpu_download(&self, activity: &crate::activity::Activity) -> Result<bool, String> {
        if !self.sensitive_gpu_available() {
            return Err("this device has no GPU the sensitive-content model can run on".into());
        }
        if self.sensitive_gpu_installed() {
            return Ok(false);
        }
        #[cfg(feature = "vision")]
        {
            let dir = self.sensitive_dir().ok_or("no folder is set for the search models")?;
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            let parts = lightcraft_vision::models::nsfw_gpu_downloads(&dir, env.as_deref(), self.mirrors_file.as_deref());
            self.sensitive_gpu_download.start_parts(
                "nsfw-gpu",
                parts,
                lightcraft_vision::models::Options::default(),
                activity,
                "Sensitive-content model (GPU)",
            )
        }
        #[cfg(not(feature = "vision"))]
        {
            let _ = activity;
            Ok(false)
        }
    }

    /// Stop the GPU weights' download. False when none runs.
    pub fn cancel_sensitive_gpu_download(&self) -> bool {
        #[cfg(feature = "vision")]
        return self.sensitive_gpu_download.cancel();
        #[cfg(not(feature = "vision"))]
        false
    }

    /// The large model's download state.
    pub fn sensitive_large_download_status(&self) -> Value {
        #[cfg(feature = "vision")]
        {
            let s = self.sensitive_large_download.status();
            json!({"running": s.running, "done": s.done, "total": s.total, "file": s.file, "error": s.error, "cancelled": s.cancelled, "finished": s.finished})
        }
        #[cfg(not(feature = "vision"))]
        json!({"running": false, "done": 0, "total": 0, "file": "", "error": null, "cancelled": false, "finished": false})
    }

    /// Start downloading the large model. `Ok(false)` when it is here or downloading already.
    pub fn start_sensitive_large_download(&self, activity: &crate::activity::Activity) -> Result<bool, String> {
        if !self.sensitive_available() {
            return Err("checking photos for sensitive content is not available in this build".into());
        }
        if self.sensitive_large_installed() {
            return Ok(false);
        }
        #[cfg(feature = "vision")]
        {
            let dir = self.sensitive_dir().ok_or("no folder is set for the search models")?;
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            let parts = lightcraft_vision::models::nsfw_large_downloads(&dir, env.as_deref(), self.mirrors_file.as_deref());
            self.sensitive_large_download.start_parts(
                "nsfw-large",
                parts,
                lightcraft_vision::models::Options::default(),
                activity,
                "Sensitive-content model (large)",
            )
        }
        #[cfg(not(feature = "vision"))]
        {
            let _ = activity;
            Ok(false)
        }
    }

    /// Stop the large model's download. False when none runs.
    pub fn cancel_sensitive_large_download(&self) -> bool {
        #[cfg(feature = "vision")]
        return self.sensitive_large_download.cancel();
        #[cfg(not(feature = "vision"))]
        false
    }

    /// The large model's GPU weights' download state.
    pub fn sensitive_large_gpu_download_status(&self) -> Value {
        #[cfg(feature = "vision")]
        {
            let s = self.sensitive_large_gpu_download.status();
            json!({"running": s.running, "done": s.done, "total": s.total, "file": s.file, "error": s.error, "cancelled": s.cancelled, "finished": s.finished})
        }
        #[cfg(not(feature = "vision"))]
        json!({"running": false, "done": 0, "total": 0, "file": "", "error": null, "cancelled": false, "finished": false})
    }

    /// Start downloading the large model's GPU weights. `Ok(false)` when they are here or downloading already.
    pub fn start_sensitive_large_gpu_download(&self, activity: &crate::activity::Activity) -> Result<bool, String> {
        if !self.sensitive_gpu_available() {
            return Err("this device has no GPU the sensitive-content model can run on".into());
        }
        if self.sensitive_large_gpu_installed() {
            return Ok(false);
        }
        #[cfg(feature = "vision")]
        {
            let dir = self.sensitive_dir().ok_or("no folder is set for the search models")?;
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            let parts = lightcraft_vision::models::nsfw_large_gpu_downloads(&dir, env.as_deref(), self.mirrors_file.as_deref());
            self.sensitive_large_gpu_download.start_parts(
                "nsfw-large-gpu",
                parts,
                lightcraft_vision::models::Options::default(),
                activity,
                "Sensitive-content model (large, GPU)",
            )
        }
        #[cfg(not(feature = "vision"))]
        {
            let _ = activity;
            Ok(false)
        }
    }

    /// Stop the large model's GPU weights' download. False when none runs.
    pub fn cancel_sensitive_large_gpu_download(&self) -> bool {
        #[cfg(feature = "vision")]
        return self.sensitive_large_gpu_download.cancel();
        #[cfg(not(feature = "vision"))]
        false
    }

    /// Which weights check photos: the choice, what is installed and what runs now (`cpu`, `gpu`, or null before the model loads).
    pub fn sensitive_backend_status(&self) -> Value {
        let using = self.shared.classifier.try_lock().ok().and_then(|c| c.as_ref().map(|c| c.backend()));
        // (`large` or `compact`, once the model has loaded)
        let using_model =
            self.shared.classifier.try_lock().ok().and_then(|c| c.as_ref().map(|c| if c.engine() == "falconsai-nsfw" { "compact" } else { "large" }));
        json!({
            "choice": self.sensitive_backend,
            "model": self.sensitive_model,
            "usingModel": using_model,
            "using": using,
            "cpuInstalled": self.sensitive_cpu_installed(),
            "gpuInstalled": self.sensitive_gpu_installed(),
            "gpuAvailable": self.sensitive_gpu_available(),
            "largeInstalled": self.sensitive_large_installed() || self.sensitive_large_gpu_installed(),
            "largeCpuInstalled": self.sensitive_large_installed(),
            "largeGpuInstalled": self.sensitive_large_gpu_installed(),
            // (the frontend's conversion, which checks photos in place of the files above once it is here)
            "hostInstalled": self.sensitive_host().is_some(),
        })
    }

    /// Choose the weights that check photos (`auto`, `cpu`, `gpu`): the loaded model is let go, so the next photo loads the chosen one.
    pub fn set_sensitive_backend(&mut self, choice: &str) -> Result<(), String> {
        if !matches!(choice, "auto" | "cpu" | "gpu") {
            return Err(format!("`{choice}` is not a choice: auto, cpu or gpu"));
        }
        self.sensitive_backend = choice.to_string();
        *self.shared.classifier.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Ok(())
    }

    /// Choose the model that checks photos (`auto`, `compact`, `large`): the loaded one is let go, so the next photo loads the chosen one
    /// (and the scores of that model are used: each model keeps its own).
    pub fn set_sensitive_model(&mut self, choice: &str) -> Result<(), String> {
        if !matches!(choice, "auto" | "compact" | "large") {
            return Err(format!("`{choice}` is not a choice: auto, compact or large"));
        }
        self.sensitive_model = choice.to_string();
        *self.shared.classifier.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Ok(())
    }

    /// What checks photos and how to reach it from a worker thread, with the engine's id, or why it can't be.
    pub(super) fn classifier_provider(&self) -> Result<(ClassifierProvider, String), String> {
        if let Some(c) = &self.injected_classifier {
            return Ok((
                ClassifierProvider { injected: Some(c.clone()), dir: None, backend: String::new(), model: String::new(), host: None },
                c.engine().to_string(),
            ));
        }
        #[cfg(feature = "vision")]
        {
            if !self.sensitive_installed() {
                if self.sensitive_download_status()["running"].as_bool() == Some(true) {
                    return Err(format!("{SENSITIVE_NOT_INSTALLED} yet: it is downloading."));
                }
                return Err(format!(
                    "{SENSITIVE_NOT_INSTALLED}. Download it (about {:.0} MB, Apache 2.0 licence) with `vision.sensitive.download {{\"acknowledged\": true}}`.",
                    SENSITIVE_BYTES as f64 / 1e6
                ));
            }
            let model = lightcraft_vision::nsfw::Variant::from_name(&self.sensitive_model).unwrap_or_default();
            let host = self.sensitive_host();
            let engine = match &host {
                Some((_, large)) => host_engine(*large),
                None => self.sensitive_dir().map_or(lightcraft_vision::nsfw::ENGINE, |d| lightcraft_vision::nsfw::engine_for(&d, model)),
            };
            Ok((
                ClassifierProvider {
                    injected: None,
                    dir: self.sensitive_dir(),
                    backend: self.sensitive_backend.clone(),
                    model: self.sensitive_model.clone(),
                    host,
                },
                engine.to_string(),
            ))
        }
        #[cfg(not(feature = "vision"))]
        Err("checking photos for sensitive content is not available in this build".into())
    }
}

/// The classifier, loading it first if needed.
pub(super) fn acquire_classifier(shared: &Shared, provider: &ClassifierProvider) -> Result<Arc<dyn Classifier>, String> {
    if let Some(c) = &provider.injected {
        shared.touch();
        return Ok(c.clone());
    }
    let mut slot = shared.classifier.lock().unwrap_or_else(PoisonError::into_inner);
    // (a model downloaded or deleted since it was loaded changes which one `Auto` runs, and the frontend's conversion
    // takes over from the model's own files once it is here)
    #[cfg(feature = "vision")]
    if let Some(c) = slot.as_ref() {
        let model = lightcraft_vision::nsfw::Variant::from_name(&provider.model).unwrap_or_default();
        let engine = match (&provider.host, provider.dir.as_deref()) {
            (Some((_, large)), _) => Some(host_engine(*large)),
            (None, Some(dir)) => Some(lightcraft_vision::nsfw::engine_for(dir, model)),
            (None, None) => None,
        };
        if engine.is_some_and(|e| c.engine() != e) || provider.host.is_some() != (c.backend() == "host") {
            *slot = None;
        }
    }
    if let Some(c) = slot.as_ref() {
        shared.touch();
        return Ok(c.clone());
    }
    shared.loading.store(true, Ordering::SeqCst);
    let loaded = load_classifier(provider.dir.as_deref(), &provider.model, &provider.backend, provider.host.clone());
    shared.loading.store(false, Ordering::SeqCst);
    let c = loaded?;
    *slot = Some(c.clone());
    shared.loaded.store(true, Ordering::SeqCst);
    shared.touch();
    Ok(c)
}

/// The scores' id of the frontend's conversion: the model's own.
#[cfg(feature = "vision")]
fn host_engine(large: bool) -> &'static str {
    if large { lightcraft_vision::nsfw::LARGE_ENGINE } else { lightcraft_vision::nsfw::ENGINE }
}

fn load_classifier(dir: Option<&std::path::Path>, model: &str, backend: &str, host: Option<(PathBuf, bool)>) -> Result<Arc<dyn Classifier>, String> {
    #[cfg(feature = "vision")]
    {
        if let Some((d, large)) = host {
            return Ok(Arc::new(lightcraft_vision::nsfw::Nsfw::host(d, large)));
        }
        let dir = dir.ok_or("no folder is set for the search models")?;
        let prefer = lightcraft_vision::nsfw::Prefer::from_name(backend).unwrap_or_default();
        let which = lightcraft_vision::nsfw::Variant::from_name(model).unwrap_or_default();
        let model = guard::catch("loading the sensitive-content model", || lightcraft_vision::nsfw::Nsfw::load_with(dir, which, prefer))?
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(model))
    }
    #[cfg(not(feature = "vision"))]
    {
        let _ = (dir, model, backend, host);
        Err("checking photos for sensitive content is not available in this build".into())
    }
}

/// Opens the scores at `spec` (another model's, or damaged, is derived data: started over).
fn open_index(spec: &ClassSpec) -> Result<SensitiveIndex, String> {
    use lightcraft_vision::Error;
    let Some(path) = &spec.path else { return Ok(SensitiveIndex::memory()) };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("can't create {}: {e}", parent.display()))?;
    }
    match SensitiveIndex::open(path, &spec.engine) {
        Ok(ix) => Ok(ix),
        Err(Error::Mismatch { .. } | Error::Format(_)) => {
            log::info!("sensitive-content scores {} are another model's or damaged: starting over", path.display());
            let _ = std::fs::remove_file(path);
            SensitiveIndex::open(path, &spec.engine).map_err(|e| e.to_string())
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Runs `f` on the scores at `spec`, opening them first (or again, when they are other ones).
pub(super) fn with_sensitive<R>(shared: &Shared, spec: &ClassSpec, f: impl FnOnce(&mut SensitiveIndex) -> R) -> Result<R, String> {
    let mut slot = shared.sensitive_ix.lock().unwrap_or_else(PoisonError::into_inner);
    if slot.as_ref().is_none_or(|(p, _)| *p != spec.path) {
        let ix = open_index(spec)?;
        *slot = Some((spec.path.clone(), ix));
        shared.sensitive_rev.fetch_add(1, Ordering::Relaxed);
    }
    let (_, ix) = slot.as_mut().ok_or("the sensitive-content scores are unavailable")?;
    let before = ix.revision();
    let r = f(ix);
    if ix.revision() != before {
        shared.sensitive_rev.fetch_add(1, Ordering::Relaxed);
    }
    shared.sensitive_len.store(ix.len(), Ordering::Relaxed);
    shared.sensitive_opened.store(true, Ordering::Relaxed);
    Ok(r)
}

/// Scores `work`'s photos, one at a time, and keeps the scores.
pub(super) fn check_photos(
    shared: &Arc<Shared>,
    provider: &ClassifierProvider,
    spec: &ClassSpec,
    work: Vec<(Key, crate::media::RenderJob)>,
    job: &IndexJob,
) -> Result<(), String> {
    if work.is_empty() {
        return Ok(());
    }
    let classifier = acquire_classifier(shared, provider)?;
    let mut failures = 0;
    for (key, render) in work {
        shared.wait_while_held(job);
        if job.cancel.load(Ordering::Relaxed) {
            break;
        }
        let scored = memory::in_background(|| render.run().rendered)
            .and_then(|r| guard::catch("checking a photo", || classifier.score(&r.image)).and_then(|t| t.map_err(|e| e.to_string())));
        let stopped = match scored {
            Ok(score) => {
                failures = 0;
                if with_sensitive(shared, spec, |ix| ix.insert(key, score).is_err())? {
                    job.failed.fetch_add(1, Ordering::Relaxed);
                }
                None
            }
            Err(e) => {
                log::debug!("sensitive content: can't check a photo: {e}");
                job.failed.fetch_add(1, Ordering::Relaxed);
                failures += 1;
                (failures >= READ_FAILURES).then(|| format!("checking photos stopped after {READ_FAILURES} photos in a row failed: {e}"))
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
    /// The scores file for `engine`: in the library's `search/` folder, else none (memory only).
    pub(super) fn vision_sensitive_path(&self, engine: &str) -> Option<PathBuf> {
        let lib = self.library.as_ref().filter(|l| l.on_disk)?;
        Some(lib.dir.join("search").join(format!("sensitive-{engine}.bin")))
    }

    /// The scores of the photos checked here, when the user wants them checked and the model is here.
    fn local_sensitive_scores(&self) -> HashMap<Key, f32> {
        let spec = if self.vision.sensitive_ready() {
            let Ok((_, engine)) = self.vision.classifier_provider() else { return HashMap::new() };
            ClassSpec { path: self.vision_sensitive_path(&engine), engine }
        } else if !self.vision.sensitive_available() {
            // a build that checks nothing uses the scores another device worked out (iCloud: `portable`)
            match self.portable_sensitive_spec().filter(|s| s.path.as_ref().is_some_and(|p| p.is_file())) {
                Some(spec) => spec,
                None => return HashMap::new(),
            }
        } else {
            return HashMap::new();
        };
        with_sensitive(&self.vision.shared, &spec, |ix| ix.flagged(SENSITIVE_MIN).into_iter().collect()).unwrap_or_default()
    }

    /// The library's possibly sensitive photos, most likely first: the ones scored here, and the ones the
    /// sync server flagged.
    pub fn sensitive_photos(&mut self) -> Arc<Vec<(PhotoId, f32)>> {
        let key: ListKey = (
            self.catalog.revision,
            self.vision.shared.sensitive_rev.load(Ordering::Relaxed),
            self.vision.remote.sensitive.rev,
            self.vision.sensitive_marks_rev,
        );
        if let Some((k, list, _)) = &self.vision.sensitive_list
            && *k == key
        {
            return list.clone();
        }
        let mut scores = self.local_sensitive_scores();
        if let Some((_, theirs)) = &self.vision.remote.sensitive.flagged {
            for (k, s) in theirs.iter() {
                let mine = scores.entry(*k).or_insert(*s);
                *mine = mine.max(*s);
            }
        }
        // (the person's word beats the model's: marked photos score 1, the ones marked not sensitive drop out)
        for (hex, marked) in &self.vision.sensitive_marks {
            let Some(k) = Key::from_hex(hex) else { continue };
            if *marked {
                scores.insert(k, 1.0);
            } else {
                scores.remove(&k);
            }
        }
        let mut list: Vec<(PhotoId, f32)> = Vec::new();
        if !scores.is_empty() {
            for (key, ids) in self.vision_keys() {
                if let Some(s) = scores.get(&key) {
                    // (a photo already hidden is dealt with: not listed, counted or blurred)
                    list.extend(ids.into_iter().filter(|id| self.catalog.photo(*id).is_some_and(|p| !self.catalog.is_hidden(p))).map(|id| (id, *s)));
                }
            }
        }
        list.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let set: HashSet<PhotoId> = list.iter().map(|(id, _)| *id).collect();
        let list = Arc::new(list);
        self.vision.sensitive_list = Some((key, list.clone(), Arc::new(set)));
        list
    }

    /// Mark `ids` sensitive (`true`) or not sensitive (`false`): their content hashes go into the marks, saved
    /// and synced with the library. Returns how many photos it changed the answer for.
    pub fn mark_sensitive(&mut self, ids: &[PhotoId], sensitive: bool) -> crate::Result<usize> {
        let before = self.sensitive_ids();
        let keys: Vec<Key> = ids.iter().filter_map(|id| self.catalog.photo(*id)).map(|p| Key::of(&crate::media::content_key(p))).collect();
        let mut marks = self.vision.sensitive_marks.clone();
        for k in keys {
            marks.insert(k.to_hex(), sensitive);
        }
        self.vision.set_sensitive_marks(marks);
        let after = self.sensitive_ids();
        let changed = ids.iter().filter(|id| before.contains(id) != after.contains(id)).count();
        self.save_prefs()?;
        Ok(changed)
    }

    /// The possibly sensitive photos, as a set (what the grid blurs; cached like the list).
    pub fn sensitive_ids(&mut self) -> Arc<HashSet<PhotoId>> {
        self.sensitive_photos();
        self.vision.sensitive_list.as_ref().map(|(_, _, set)| set.clone()).unwrap_or_default()
    }

    /// Asks the server for the photos it flagged, unless it was asked lately (the answer is
    /// [`Session::sensitive_arrived`]'s). `wait` runs the request here (no frame loop to do it).
    pub(crate) fn vision_fetch_sensitive(&mut self, wait: bool) {
        let r = &self.vision.remote.sensitive;
        let stale = r.flagged.as_ref().is_none_or(|(at, _)| at.elapsed() >= SERVER_TTL);
        let asking = r.asked.is_some_and(|at| at.elapsed() < SERVER_TTL);
        if !self.vision.server_sensitive() || !self.vision_signed_in() || (!stale && !wait) || (asking && !wait) {
            return;
        }
        if self.vision_aux("GET", "/api/sensitive", Body::Empty, Aux::Sensitive).is_ok() {
            self.vision.remote.sensitive.asked = Some(Instant::now());
            if wait {
                self.vision_drive();
            }
        }
    }

    /// The server's flagged photos arrived (`{engine, min, keys: [[content hash, score]], …}`).
    pub(super) fn sensitive_arrived(&mut self, d: &Done) {
        let r = &mut self.vision.remote.sensitive;
        r.asked = None;
        if !d.ok() {
            log::warn!("asking the server for the sensitive photos: {}", why(d));
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(&d.body) else { return };
        let flagged: HashMap<Key, f32> = v["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .take(1_000_000)
            .filter_map(|k| {
                let k = k.as_array()?;
                let key = Key::from_hex(k.first()?.as_str()?)?;
                let score = k.get(1)?.as_f64()? as f32;
                score.is_finite().then_some((key, score.clamp(0.0, 1.0)))
            })
            .collect();
        r.flagged = Some((Instant::now(), Arc::new(flagged)));
        r.rev = r.rev.wrapping_add(1);
    }

    /// The `sensitive` block of `vision.model.status`.
    pub fn sensitive_status(&self) -> Value {
        let v = &self.vision;
        let flagged = self.vision.sensitive_list.as_ref().map(|(_, l, _)| l.len());
        json!({
            "available": v.sensitive_available(),
            "enabled": v.sensitive,
            "installed": v.sensitive_installed(),
            "server": v.server_sensitive(),
            "dir": v.sensitive_dir().map(|d| d.display().to_string()),
            "checked": v.shared.sensitive_opened.load(Ordering::Relaxed).then(|| v.sensitive_checked()),
            "flagged": flagged,
            "min": SENSITIVE_MIN,
            "sizeBytes": SENSITIVE_BYTES,
            "license": SENSITIVE_LICENSE_NAME,
            "licenseUrl": SENSITIVE_LICENSE_URL,
            "download": v.sensitive_download_status(),
        })
    }
}

#[cfg(test)]
mod backend_tests {
    use crate::Session;
    use serde_json::json;

    #[test]
    fn the_weights_that_check_photos_are_a_choice_and_the_gpu_ones_are_a_model_of_their_own() {
        let mut s = Session::new();
        assert_eq!(s.vision.sensitive_backend_status()["choice"], "auto");
        assert!(s.execute("vision.setSensitiveBackend", &json!({"backend": "tpu"})).is_err());
        assert!(s.execute("vision.setSensitiveBackend", &json!({})).is_err());
        s.vision.set_sensitive_backend("gpu").unwrap();
        let st = s.execute("vision.sensitiveBackend", &json!({})).unwrap();
        assert_eq!(
            (st["choice"].as_str(), st["using"].is_null(), st["cpuInstalled"].as_bool(), st["gpuInstalled"].as_bool()),
            (Some("gpu"), true, Some(false), Some(false)),
            "{st}"
        );
        // which model checks photos is a choice of its own (`auto` runs the large one when it is downloaded)
        assert_eq!(st["model"], "auto");
        assert!(s.execute("vision.setSensitiveModel", &json!({"model": "huge"})).is_err());
        assert!(s.execute("vision.setSensitiveModel", &json!({})).is_err());
        let st = s.execute("vision.setSensitiveModel", &json!({"model": "large"})).unwrap();
        assert_eq!((st["model"].as_str(), st["usingModel"].is_null()), (Some("large"), true), "{st}");
        assert!(s.vision.classifier_provider().map(|(_, engine)| engine) == Ok("adamcodd-nsfw-384".to_string()) || !s.vision.sensitive_installed());
        // the GPU weights are listed (to download, to delete) only where there is a GPU for them
        let ids: Vec<String> = s.models().into_iter().map(|m| m.id).collect();
        assert_eq!(ids.iter().any(|i| i == "nsfw-gpu"), s.vision.sensitive_gpu_available(), "{ids:?}");
        assert!(ids.iter().any(|i| i == "nsfw"), "the CPU model is always listed: {ids:?}");
        assert!(ids.iter().any(|i| i == "nsfw-large"), "the large model is always listed: {ids:?}");
        assert_eq!((st["largeInstalled"].as_bool(), st["largeGpuInstalled"].as_bool()), (Some(false), Some(false)));
        assert_eq!(ids.iter().any(|i| i == "nsfw-large-gpu"), s.vision.sensitive_gpu_available(), "{ids:?}");
    }

    /// A native frontend's conversion checks photos by itself, with the model's own scores, on the automatic choice of
    /// weights only (card #516). (One test: the runner is process-wide.)
    #[cfg(feature = "vision")]
    #[test]
    fn a_frontends_conversion_checks_photos_with_the_models_own_scores() {
        use lightcraft_vision::host::{Request, set_runner};
        use lightcraft_vision::nsfw::HOST_ID;
        let _runner = crate::expand::HOST_RUNNER_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = std::env::temp_dir().join(format!("lc-sensitive-host-{}", std::process::id()));
        std::fs::create_dir_all(root.join(HOST_ID)).unwrap();
        for f in ["Manifest.json", "model.mlmodel", "weight.bin"] {
            std::fs::write(root.join(HOST_ID).join(f), b"x").unwrap();
        }
        let mut s = Session::new();
        // (none of the model's own files)
        s.vision.dir = Some(root.join("vision"));
        s.enhancer.dir = Some(root.clone());
        // (offered, as the app's `hostModels` does)
        s.enhancer.host_models.insert(HOST_ID.into(), Vec::new());
        s.sync_host_models();
        set_runner(None);
        assert!(!s.vision.sensitive_installed(), "no frontend runs models");
        set_runner(Some(std::sync::Arc::new(|r: &Request<'_>| {
            assert_eq!((r.model, r.output, r.inputs[0].shape.as_slice()), (HOST_ID, "logits", &[1, 3, 224, 224][..]));
            Ok(vec![0.0, 5.0])
        })));
        if !crate::expand::HOST_MODELS_LISTED {
            assert!(!s.vision.sensitive_installed(), "not a model of this system: its files don't count");
            set_runner(None);
            let _ = std::fs::remove_dir_all(&root);
            lightcraft_testkit::skip!(System, "the Core ML conversions are models of Apple's systems only");
            return;
        }
        assert!(s.vision.sensitive_installed(), "the conversion stands in for the model's files");
        assert_eq!(s.vision.sensitive_backend_status()["hostInstalled"], true);
        let (provider, engine) = s.vision.classifier_provider().unwrap();
        assert_eq!(engine, "falconsai-nsfw", "the model's own scores");
        let c = super::acquire_classifier(&s.vision.shared, &provider).unwrap();
        assert_eq!(c.backend(), "host");
        let photo = lightcraft_raster::Image { width: 6, height: 4, data: vec![[200u8, 120, 60, 255]; 24] };
        assert!((c.score(&photo).unwrap() - 0.99331).abs() < 1e-4);
        // turned off, or other weights chosen: the model's own files again (none here)
        s.execute("models.setEnabled", &json!({"id": HOST_ID, "enabled": false})).unwrap();
        assert!(!s.vision.sensitive_installed());
        s.execute("models.setEnabled", &json!({"id": HOST_ID, "enabled": true})).unwrap();
        s.vision.set_sensitive_backend("cpu").unwrap();
        assert!(!s.vision.sensitive_installed());
        set_runner(None);
        let _ = std::fs::remove_dir_all(&root);
    }
}
