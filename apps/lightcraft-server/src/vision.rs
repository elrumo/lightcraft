//! Search by description on the server: it turns each user's photos into vectors from the previews
//! it already keeps, answers `GET /api/search?q=…` with the best matches, and takes vectors that a
//! device computed (a desktop with a GPU is far quicker than the server's CPU) so nothing is done
//! twice. Clients (the web build, iOS, other desktops) send a sentence and get photo ids back; none
//! of them needs the model.
//!
//! ```text
//! GET  /api/search/status            {available, installed, enabled, installing, model, dim, indexed, total, text: {installed, engine, indexed}}
//! GET  /api/search?q=…&limit=…       {query, ids: [photo id], scores: [f32], indexed, total, colors: [colour names the search was kept to]}
//! GET  /api/search/similar?id=…&limit=…   {id, described, ids, scores, indexed, total}: the photos like one; `described` is
//!                                    false while the photo itself has no vector (status has `similar: true`)
//! GET  /api/index/embeddings/keys    {model, dim, keys: [content hash]} the server already has
//! POST /api/index/embeddings         records a device computed (see `lightcraft_vision::EmbeddingIndex::export`)
//! GET  /api/index/text/keys          {engine, keys: [content hash]} whose text the server has read
//! POST /api/index/text               text a device read (see `lightcraft_vision::TextIndex::export`)
//! GET  /api/people/status            {available, enabled, installed, engine, faces, photos, total}
//! GET  /api/people/clusters          {engine, faces, photos, clusters: [{id, members: [[photo, face, x0, y0, x1, y1, score]]}]}
//! GET  /api/faces/tile?hash=&x0=&y0=&x1=&y1=&edge=   a face's tile (JPEG, a few KB) cut from the photo's preview
//! GET  /api/index/faces/keys         {engine, keys: [content hash]} the server has looked at
//! POST /api/index/faces              faces a device found (see `lightcraft_vision::faces::index::FaceIndex::export`)
//! DELETE /api/index/faces            forget every face (always allowed)
//! ```
//!
//! Vectors are filed by content hash, from a neutral (unedited) rendering of the mini preview, in
//! `<data>/users/<name>/search/<model>.bin`: derived data, safe to delete. The model is not part
//! of LightCraft: an admin installs it from the admin page (Processing) or with `lightcraft-server
//! model download --accept-licences`, and can turn it off again ([`crate::switch`]; `installed` is
//! false while it is off). It loads on first use and unloads when idle (~1.5 GB while loaded).
//! Until then every route says so instead of failing.
//!
//! Faces are personal data and off by default: an admin turns finding people on for a user
//! (`lightcraft-server user faces NAME on`) after installing the face models (`model download
//! --faces`); then the server finds the faces in that user's smart previews, and devices ask for
//! the people it grouped them into (`GET /api/people/clusters`) to show and name them (names are
//! ordinary catalog edits, made on the device). A user can delete everything the server found
//! (`DELETE /api/index/faces`), and a desktop can send the faces it found instead
//! (`POST /api/index/faces`).
//!
//! The same goes for the text printed in photos (`model download --text`, PP-OCRv6, ~31 MB): once
//! installed, the server reads each photo's smart preview in the background, a few at a time so
//! describing new photos is never kept waiting, and `GET /api/search` puts the photos that have
//! the query's words in them (scores from `TEXT_SCORE_BASE`) before the ones that look like it.
//!
//! Colour words in the query (`red`, `blue sky`) are answered from each photo's colours ([`crate::colors`]: no model, no
//! download, made from the mini previews): `red` alone lists the photos that are mostly red, most red first, and with other
//! words those are searched as above and the result is kept to the photos with the colour.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crate::http::Request;
use lightcraft_catalog::Photo;
use lightcraft_engine::guard;
use lightcraft_raster::Rgba8;
use lightcraft_vision::faces::index::FaceIndex;
use lightcraft_vision::{Embedder, EmbeddingIndex, Error as VisionError, FaceEngine, Key, TextIndex, TextReader};
use serde_json::json;

use crate::State;
use crate::accounts;
use crate::api::{self, Resp, UserLib, error};
use crate::counts::{self, Ready, Tally};
use crate::folders::PreviewState;
use crate::ledger::{Kind, Ledger};
use crate::pass::{self, Look, Pass, Stop};
use crate::switch::{Part, Switch};

/// Long edge of the rendering a photo is embedded from.
const THUMB_EDGE: usize = lightcraft_engine::vision::THUMB_EDGE;
/// Long edge of the rendering the text in a photo is read from.
const TEXT_EDGE: usize = lightcraft_engine::vision::TEXT_EDGE;
/// Photos whose text is read in one pass over a user (then the worker looks at the others'
/// photos and at new ones before coming back).
const READ_CHUNK: usize = 25;
/// Photos described in one pass over a user, so the text and the faces of theirs and the others'
/// photos get their turn while a big library is described.
const DESCRIBE_CHUNK: usize = 200;
/// Photos embedded in one model pass.
const BATCH: usize = 8;
/// How often the index is checked for photos that need a vector, when nothing woke it.
const TICK: Duration = Duration::from_secs(30);
/// The model and the indexes leave memory after this long without use (loading one again takes seconds).
pub(crate) const IDLE_UNLOAD: Duration = Duration::from_secs(3 * 60);
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 2000;
const MAX_QUERY: usize = 512;
/// Largest upload of vectors (a device sends them in pieces of a few thousand).
const UPLOAD_MAX: u64 = 64 << 20;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A model that can't be loaded, or fails on every picture.
struct Broken {
    why: String,
    /// When it is tried again, and how long that wait was.
    until: Instant,
    wait: Duration,
}

/// The longest a part whose model doesn't work waits before it is tried again.
const BROKEN_MAX: Duration = Duration::from_secs(10 * 60);

/// The search model, the users' indexes and the worker that fills them.
pub struct Search {
    /// Where the model's files are (`<data>/models/siglip2`).
    dir: PathBuf,
    /// A model supplied by the host (tests) instead of SigLIP 2 from `dir`.
    injected: Option<Arc<dyn Embedder>>,
    /// A reader supplied by the host (tests) instead of PP-OCRv6 from `<dir>/ocr`.
    injected_reader: Option<Arc<dyn TextReader>>,
    /// A finder supplied by the host (tests) instead of YuNet and SFace from `<dir>/faces`.
    injected_finder: Option<Arc<dyn FaceEngine>>,
    finder: Mutex<Option<Arc<dyn FaceEngine>>>,
    faces: Mutex<HashMap<String, Arc<Mutex<FaceIndex>>>>,
    /// The people each user's faces make, as the JSON sent to devices, while the faces don't change.
    people: Mutex<HashMap<String, ((usize, usize, u64), Arc<String>)>>,
    model: Mutex<Option<Arc<dyn Embedder>>>,
    reader: Mutex<Option<Arc<dyn TextReader>>>,
    indexes: Mutex<HashMap<String, Arc<Mutex<EmbeddingIndex>>>>,
    texts: Mutex<HashMap<String, Arc<Mutex<TextIndex>>>>,
    used: Mutex<Option<Instant>>,
    wanted: Mutex<bool>,
    wake: Condvar,
    stop: AtomicBool,
    /// The last problem indexing a user's photos (the photos that couldn't be done are in the [`crate::ledger`]).
    problems: Mutex<HashMap<String, String>>,
    /// The parts whose model doesn't work, until they are tried again.
    broken: Mutex<HashMap<Part, Broken>>,
    /// Whether an admin turned search on, and the model download they started ([`switch`]).
    pub(crate) switch: Switch,
    /// Checking the photos for sensitive content ([`crate::sensitive`]).
    pub(crate) sensitive: crate::sensitive::Sensitive,
    /// The colours of the photos: no model, always on ([`crate::colors`]).
    pub(crate) colors: crate::colors::Colors,
    /// Photos handed to devices to process, and the work users moved off this server ([`crate::work`]).
    pub(crate) work: crate::work::Work,
}

impl Search {
    pub fn new(dir: PathBuf, injected: Option<Arc<dyn Embedder>>) -> Search {
        let sensitive = crate::sensitive::Sensitive::new(&dir);
        Search {
            sensitive,
            colors: crate::colors::Colors::default(),
            dir,
            injected,
            injected_reader: None,
            injected_finder: None,
            finder: Mutex::new(None),
            faces: Mutex::new(HashMap::new()),
            people: Mutex::new(HashMap::new()),
            model: Mutex::new(None),
            reader: Mutex::new(None),
            indexes: Mutex::new(HashMap::new()),
            texts: Mutex::new(HashMap::new()),
            used: Mutex::new(None),
            wanted: Mutex::new(false),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            problems: Mutex::new(HashMap::new()),
            broken: Mutex::new(HashMap::new()),
            switch: Switch::default(),
            work: crate::work::Work::default(),
        }
    }

    /// Keeps the on/off setting in `data` (without it search is always on); `patience`: [`crate::work::Work::new`].
    pub fn with_data(mut self, data: &Path, patience: Option<Duration>) -> Search {
        self.switch = Switch::new(data);
        self.work = crate::work::Work::new(data, patience);
        self
    }

    /// Checks photos for sensitive content with `classifier` instead of the model from the model folder (tests).
    pub fn with_classifier(mut self, classifier: Option<Arc<dyn lightcraft_vision::Classifier>>) -> Search {
        self.sensitive = self.sensitive.with_classifier(classifier);
        self
    }

    /// Whether the server checks photos for sensitive content now: the model is in place and an admin has
    /// not turned it off.
    pub fn sensitive_installed(&self) -> bool {
        self.sensitive.files_installed() && self.switch.sensitive_enabled()
    }

    /// Turn checking for sensitive content on or off for every device (the scores are kept).
    pub fn set_sensitive_enabled(&self, on: bool) -> Result<(), String> {
        self.switch.set_sensitive_enabled(on)?;
        if !on {
            self.sensitive.unload();
        }
        Ok(())
    }

    /// The server is shutting down: work stops at the next photo.
    pub(crate) fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Finds faces with `finder` instead of YuNet and SFace from the model folder (tests).
    pub fn with_finder(mut self, finder: Option<Arc<dyn FaceEngine>>) -> Search {
        self.injected_finder = finder;
        self
    }

    /// Where the face models' files are (inside the model folder).
    pub fn faces_dir(&self) -> PathBuf {
        self.dir.join(lightcraft_engine::vision::FACES_DIR)
    }

    /// Whether the face models' files are in place.
    pub fn faces_installed(&self) -> bool {
        self.injected_finder.is_some() || lightcraft_vision::faces::model::is_model_dir(&self.faces_dir())
    }

    /// The finder's engine id (known without loading it).
    fn faces_engine(&self) -> String {
        match &self.injected_finder {
            Some(f) => f.engine().to_string(),
            None => lightcraft_vision::faces::ENGINE.to_string(),
        }
    }

    /// The face finder, loaded first if needed.
    fn finder(&self) -> Result<Arc<dyn FaceEngine>, String> {
        if let Some(f) = &self.injected_finder {
            return Ok(f.clone());
        }
        let mut slot = lock(&self.finder);
        if let Some(f) = slot.as_ref() {
            self.touch();
            return Ok(f.clone());
        }
        if !self.faces_installed() {
            return Err(format!(
                "the face models are not installed on this server (run `{} model download --accept-licences --faces`, or put them in {})",
                crate::brand::COMMAND,
                self.faces_dir().display()
            ));
        }
        let started = Instant::now();
        log::info!("loading the face models from {}", self.faces_dir().display());
        let loaded = guard::catch("loading the face models", || lightcraft_vision::faces::model::Faces::load(&self.faces_dir()))?
            .map_err(|e| e.to_string())?;
        let f: Arc<dyn FaceEngine> = Arc::new(loaded);
        *slot = Some(f.clone());
        self.touch();
        log::info!("the face models are loaded ({:.1} s)", started.elapsed().as_secs_f64());
        Ok(f)
    }

    /// A user's face index, opened if needed (other models', or damaged, is derived data: replaced).
    /// Without `create`, a user who has none yet gets `None` and no file is made.
    fn face_index(&self, data: &Path, user: &str, create: bool) -> Result<Option<Arc<Mutex<FaceIndex>>>, String> {
        let mut all = lock(&self.faces);
        if let Some(ix) = all.get(user) {
            return Ok(Some(ix.clone()));
        }
        let dir = accounts::user_dir(data, user).join("search");
        let path = dir.join(format!("faces-{}.bin", self.faces_engine()));
        if !create && !path.is_file() {
            return Ok(None);
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let ix = match FaceIndex::open(&path) {
            Ok(ix) => ix,
            Err(VisionError::Mismatch { .. } | VisionError::Format(_)) => {
                log::info!("{}: the face index is for other models or damaged: starting over", path.display());
                let _ = std::fs::remove_file(&path);
                FaceIndex::open(&path).map_err(|e| format!("{}: {e}", path.display()))?
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let ix = Arc::new(Mutex::new(ix));
        all.insert(user.to_string(), ix.clone());
        Ok(Some(ix))
    }

    /// Reads text with `reader` instead of PP-OCRv6 from the model folder (tests).
    pub fn with_reader(mut self, reader: Option<Arc<dyn TextReader>>) -> Search {
        self.injected_reader = reader;
        self
    }

    /// Where the text-reading models' files are (inside the model folder).
    pub fn text_dir(&self) -> PathBuf {
        self.dir.join(lightcraft_engine::vision::TEXT_DIR)
    }

    /// Whether the text-reading models' files are in place (whether or not an admin has reading on).
    pub fn text_files_installed(&self) -> bool {
        self.injected_reader.is_some() || lightcraft_vision::ocr::is_model_dir(&self.text_dir())
    }

    /// Whether the server reads the text in photos now: the models are in place and an admin has
    /// not turned reading off.
    pub fn text_installed(&self) -> bool {
        self.text_files_installed() && self.switch.text_enabled()
    }

    /// Turn reading the text in photos on or off for every device. Off, the reader leaves memory
    /// (what was read is kept).
    pub fn set_text_enabled(&self, on: bool) -> Result<(), String> {
        self.switch.set_text_enabled(on)?;
        if !on {
            self.unload_text();
        }
        Ok(())
    }

    /// The reader's engine id (known without loading it).
    fn engine(&self) -> String {
        match &self.injected_reader {
            Some(r) => r.engine().to_string(),
            None => lightcraft_vision::ocr::ENGINE.to_string(),
        }
    }

    /// The text reader, loaded first if needed.
    fn reader(&self) -> Result<Arc<dyn TextReader>, String> {
        if let Some(r) = &self.injected_reader {
            return Ok(r.clone());
        }
        let mut slot = lock(&self.reader);
        if let Some(r) = slot.as_ref() {
            self.touch();
            return Ok(r.clone());
        }
        if !self.switch.text_enabled() {
            return Err("reading the text in photos is turned off on this server (an admin turns it on from the admin page)".into());
        }
        if !self.text_installed() {
            return Err(format!(
                "the text-reading models are not installed on this server (run `{} model download --accept-licences --text`, or put them in {})",
                crate::brand::COMMAND,
                self.text_dir().display()
            ));
        }
        let started = Instant::now();
        log::info!("loading the text-reading models from {}", self.text_dir().display());
        let loaded = guard::catch("loading the text reader", || lightcraft_vision::ocr::Ocr::load(&self.text_dir()))?.map_err(|e| e.to_string())?;
        let r: Arc<dyn TextReader> = Arc::new(loaded);
        *slot = Some(r.clone());
        self.touch();
        log::info!("the text-reading models are loaded ({:.1} s)", started.elapsed().as_secs_f64());
        Ok(r)
    }

    /// A user's text index, opened if needed (another reader's, or damaged, is derived data:
    /// replaced). Without `create`, a user who has none yet (nothing read, nothing sent) gets
    /// `None` and no file is made.
    fn text_index(&self, data: &Path, user: &str, create: bool) -> Result<Option<Arc<Mutex<TextIndex>>>, String> {
        let mut all = lock(&self.texts);
        if let Some(ix) = all.get(user) {
            return Ok(Some(ix.clone()));
        }
        let engine = self.engine();
        let dir = accounts::user_dir(data, user).join("search");
        let path = dir.join(format!("text-{engine}.bin"));
        if !create && !path.is_file() {
            return Ok(None);
        }
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let ix = match TextIndex::open(&path, &engine) {
            Ok(ix) => ix,
            Err(VisionError::Mismatch { .. } | VisionError::Format(_)) => {
                log::info!("{}: the text index is for another reader or damaged: starting over", path.display());
                let _ = std::fs::remove_file(&path);
                TextIndex::open(&path, &engine).map_err(|e| format!("{}: {e}", path.display()))?
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let ix = Arc::new(Mutex::new(ix));
        all.insert(user.to_string(), ix.clone());
        Ok(Some(ix))
    }

    /// Look for photos to index soon (a preview arrived, a scan finished).
    pub fn wake(&self) {
        *lock(&self.wanted) = true;
        self.wake.notify_all();
    }

    pub(crate) fn shut_down(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.switch.shut_down();
        self.wake.notify_all();
    }

    /// Whether the model's files are in place (whether or not an admin has search turned on).
    pub fn files_installed(&self) -> bool {
        self.injected.is_some() || lightcraft_vision::siglip::is_model_dir(&self.dir)
    }

    /// Whether the server searches by description now: the model is in place and an admin has not
    /// turned search off.
    pub fn installed(&self) -> bool {
        self.files_installed() && self.switch.enabled()
    }

    /// Where the search model's files go (`<data>/models/siglip2`).
    pub fn model_dir(&self) -> &Path {
        &self.dir
    }

    /// The model is in memory.
    pub fn loaded(&self) -> bool {
        self.injected.is_some() || lock(&self.model).is_some()
    }

    /// Whether `part`'s model is in memory, and how many users' indexes of it are (they leave with it).
    pub(crate) fn held(&self, part: Part) -> (bool, usize) {
        match part {
            Part::Search => (self.loaded(), lock(&self.indexes).len()),
            Part::Text => (self.injected_reader.is_some() || lock(&self.reader).is_some(), lock(&self.texts).len()),
            Part::Faces => (self.injected_finder.is_some() || lock(&self.finder).is_some(), lock(&self.faces).len()),
            Part::Sensitive => self.sensitive.held(),
        }
    }

    /// Seconds since a model was last used, and until the idle check lets go of them (`None`: none has been used since
    /// they last left memory). The check runs when the worker wakes, at most [`TICK`] later.
    pub(crate) fn idle_unload(&self) -> Option<(u64, u64)> {
        let idle = lock(&self.used).map(|t| t.elapsed().as_secs())?;
        Some((idle, IDLE_UNLOAD.as_secs().saturating_sub(idle)))
    }

    /// Turn search by description on or off for every device. Off, the model leaves memory (the
    /// photos' vectors are kept: turning it on again needs no new indexing).
    pub fn set_enabled(&self, on: bool) -> Result<(), String> {
        self.switch.set_enabled(on)?;
        if !on {
            self.unload();
        }
        Ok(())
    }

    /// Fetch `part`'s models on a thread (the admin page), from the same mirrors the command line
    /// uses. False when they are in place already, or being fetched.
    pub fn start_download(&self, part: Part) -> Result<bool, String> {
        let there = match part {
            Part::Search => self.files_installed(),
            Part::Text => self.text_files_installed(),
            Part::Faces => self.faces_installed(),
            Part::Sensitive => self.sensitive.files_installed(),
        };
        if there {
            return Ok(false);
        }
        self.switch.start(part, &self.dir, mirrors_file(&self.dir))
    }

    /// Delete `part`'s model files from the model folder, and their partial downloads: only the files the model is made
    /// of, never the folder's other contents, and never what the model found (indexes, text, faces, scores stay, so
    /// downloading it again picks up where it left off). Refused while it downloads. → files and bytes removed.
    pub fn remove_models(&self, part: Part) -> Result<(usize, u64), String> {
        if self.switch.status(part).running {
            return Err(format!("{} is downloading: cancel the download first", part.what()));
        }
        // (out of memory first: a loaded model holds its files)
        match part {
            Part::Search => self.unload(),
            Part::Text => self.unload_text(),
            Part::Faces => {
                lock(&self.finder).take();
                lock(&self.faces).clear();
            }
            Part::Sensitive => self.sensitive.unload(),
        }
        let sets = match part {
            Part::Search => vec![(lightcraft_vision::models::SIGLIP_FILES, Vec::new(), self.dir.clone())],
            Part::Text => lightcraft_vision::models::ocr_downloads(&self.dir.join(lightcraft_engine::vision::TEXT_DIR), None, None),
            Part::Faces => lightcraft_vision::models::face_downloads(&self.faces_dir(), None, None),
            Part::Sensitive => lightcraft_vision::models::nsfw_downloads(&self.dir.join(lightcraft_engine::vision::SENSITIVE_DIR), None, None),
        };
        let (mut files, mut bytes, mut failed) = (0usize, 0u64, Vec::new());
        for (specs, _, dir) in &sets {
            for spec in *specs {
                for name in [spec.name.to_string(), format!("{}.part", spec.name)] {
                    let path = dir.join(&name);
                    let Ok(meta) = std::fs::metadata(&path) else { continue };
                    if !meta.is_file() {
                        continue;
                    }
                    match std::fs::remove_file(&path) {
                        Ok(()) => (files, bytes) = (files + 1, bytes.saturating_add(meta.len())),
                        Err(e) => failed.push(format!("{name}: {e}")),
                    }
                }
            }
            // (a part's own folder goes when nothing else is in it; the model folder itself stays)
            if *dir != self.dir {
                let _ = std::fs::remove_dir(dir);
            }
        }
        if !failed.is_empty() {
            return Err(format!("couldn't delete everything ({})", failed.join("; ")));
        }
        log::info!("{} deleted ({files} files, {bytes} bytes)", part.what());
        Ok((files, bytes))
    }

    /// Forget what `part` found for `user`: its results file goes, memory lets go of it and the photos it couldn't do
    /// (`ledger`) are tried again; the worker then does every photo again. The models stay. → whether there was a results file.
    pub(crate) fn reset_results(&self, data: &Path, ledger: &Ledger, user: &str, part: Part) -> Result<bool, String> {
        let dir = accounts::user_dir(data, user).join("search");
        // (a worker holding the old index writes into a file nobody reads: its photos come up again as missing)
        let name = match part {
            Part::Search => {
                lock(&self.indexes).remove(user);
                format!("{}.bin", self.spec().0)
            }
            Part::Text => {
                lock(&self.texts).remove(user);
                format!("text-{}.bin", self.engine())
            }
            Part::Faces => {
                lock(&self.faces).remove(user);
                lock(&self.people).remove(user);
                format!("faces-{}.bin", self.faces_engine())
            }
            Part::Sensitive => {
                self.sensitive.forget(user);
                format!("sensitive-{}.bin", self.sensitive.engine())
            }
        };
        self.mended(part);
        lock(&self.problems).remove(&problem_key(user, part));
        let path = dir.join(name);
        let existed = path.is_file();
        if existed {
            std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        ledger.start_over(user, Kind::Model(part));
        log::info!("{user}: {} results forgotten", part.what());
        self.wake();
        Ok(existed)
    }

    /// `part`'s model doesn't work: nothing is done with it for a while, longer each time (`first`: the first wait).
    fn broke(&self, part: Part, why: String, first: Duration) {
        let mut broken = lock(&self.broken);
        let wait = broken.get(&part).map_or(first, |b| b.wait.saturating_mul(2)).clamp(Duration::from_millis(1), BROKEN_MAX);
        if broken.get(&part).is_none_or(|b| b.why != why) {
            log::warn!("{why}: tried again in {} s", wait.as_secs());
        }
        broken.insert(part, Broken { why, until: Instant::now() + wait, wait });
    }

    /// `part`'s model works, or is to be tried now.
    pub(crate) fn mended(&self, part: Part) {
        lock(&self.broken).remove(&part);
    }

    /// Why `part`'s model doesn't work, and the seconds until it is tried again.
    pub(crate) fn broken(&self, part: Part) -> Option<(String, u64)> {
        lock(&self.broken).get(&part).map(|b| (b.why.clone(), b.until.saturating_duration_since(Instant::now()).as_secs()))
    }

    /// Whether `part` waits for its model to be tried again.
    fn resting(&self, part: Part) -> bool {
        lock(&self.broken).get(&part).is_some_and(|b| b.until > Instant::now())
    }

    /// `user`'s photos that have a result of `part`.
    pub(crate) fn have(&self, data: &Path, user: &str, part: Part) -> Result<HashSet<Key>, String> {
        Ok(match part {
            Part::Search => {
                let index = self.index(data, user)?;
                lock(&index).keys().copied().collect()
            }
            Part::Text => self.text_index(data, user, false)?.map(|ix| lock(&ix).keys().copied().collect()).unwrap_or_default(),
            Part::Faces => self.face_index(data, user, false)?.map(|ix| lock(&ix).keys().copied().collect()).unwrap_or_default(),
            Part::Sensitive => self.sensitive.index(data, user, false)?.map(|ix| lock(&ix).keys().collect()).unwrap_or_default(),
        })
    }

    /// The model's id and vector length (known without loading it).
    pub(crate) fn spec(&self) -> (String, usize) {
        match &self.injected {
            Some(m) => (m.model_id().to_string(), m.dim()),
            None => (lightcraft_vision::siglip::MODEL_ID.to_string(), lightcraft_vision::siglip::DIM),
        }
    }

    pub(crate) fn touch(&self) {
        *lock(&self.used) = Some(Instant::now());
    }

    /// The model, loaded first if needed (seconds; others wait for the one load).
    fn model(&self) -> Result<Arc<dyn Embedder>, String> {
        if !self.switch.enabled() {
            return Err("search by description is turned off on this server (an admin turns it on from the admin page)".into());
        }
        if let Some(m) = &self.injected {
            return Ok(m.clone());
        }
        let mut slot = lock(&self.model);
        if let Some(m) = slot.as_ref() {
            self.touch();
            return Ok(m.clone());
        }
        if !self.installed() {
            return Err(format!(
                "the search model is not installed on this server (run `{} model download --accept-licences`, or put model.safetensors and tokenizer.json in {})",
                crate::brand::COMMAND,
                self.dir.display()
            ));
        }
        let started = Instant::now();
        log::info!("loading the search model from {}", self.dir.display());
        let loaded = guard::catch("loading the search model", || lightcraft_vision::siglip::SigLip::load(&self.dir))?.map_err(|e| e.to_string())?;
        let m: Arc<dyn Embedder> = Arc::new(loaded);
        *slot = Some(m.clone());
        self.touch();
        log::info!("the search model is loaded ({:.1} s)", started.elapsed().as_secs_f64());
        Ok(m)
    }

    /// A user's index, opened if needed. A file written for another model or damaged is derived
    /// data: it is replaced.
    fn index(&self, data: &Path, user: &str) -> Result<Arc<Mutex<EmbeddingIndex>>, String> {
        let mut all = lock(&self.indexes);
        if let Some(ix) = all.get(user) {
            return Ok(ix.clone());
        }
        let (model, dim) = self.spec();
        let dir = accounts::user_dir(data, user).join("search");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join(format!("{model}.bin"));
        let ix = match EmbeddingIndex::open(&path, &model, dim) {
            Ok(ix) => ix,
            Err(VisionError::Mismatch { .. } | VisionError::Format(_)) => {
                log::info!("{}: the search index is for another model or damaged: starting over", path.display());
                let _ = std::fs::remove_file(&path);
                EmbeddingIndex::open(&path, &model, dim).map_err(|e| format!("{}: {e}", path.display()))?
            }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let ix = Arc::new(Mutex::new(ix));
        all.insert(user.to_string(), ix.clone());
        Ok(ix)
    }

    /// The text reader and what it read leave memory.
    fn unload_text(&self) {
        if lock(&self.reader).take().is_some() {
            log::info!("the text-reading models were unloaded");
        }
        lock(&self.texts).clear();
    }

    /// The search model and the vectors leave memory.
    fn unload(&self) {
        if lock(&self.model).take().is_some() {
            log::info!("the search model was unloaded");
        }
        lock(&self.indexes).clear();
    }

    fn unload_if_idle(&self) {
        // (an admin who turned search off, even from the command line, gets the memory back too)
        if !self.switch.enabled() {
            self.unload();
        }
        if !self.switch.text_enabled() {
            self.unload_text();
        }
        if !self.switch.sensitive_enabled() {
            self.sensitive.unload();
        }
        let idle = lock(&self.used).is_some_and(|t| t.elapsed() >= IDLE_UNLOAD);
        if idle {
            // (a request holding an index keeps it until it is done)
            if lock(&self.model).take().is_some() {
                log::info!("the search model was unloaded after {} minutes without use", IDLE_UNLOAD.as_secs() / 60);
            }
            lock(&self.indexes).clear();
            if lock(&self.reader).take().is_some() {
                log::info!("the text-reading models were unloaded after {} minutes without use", IDLE_UNLOAD.as_secs() / 60);
            }
            lock(&self.texts).clear();
            if lock(&self.finder).take().is_some() {
                log::info!("the face models were unloaded after {} minutes without use", IDLE_UNLOAD.as_secs() / 60);
            }
            lock(&self.faces).clear();
            self.sensitive.unload();
            *lock(&self.used) = None;
        }
    }
}

/// A photo a device may be given to process.
pub(crate) struct Pending {
    pub key: Key,
    pub photo: Arc<Photo>,
    /// Which preview the device fetches (`mini` or `smart`).
    pub kind: &'static str,
}

impl Search {
    /// The engine whose results for `part` this server keeps.
    pub(crate) fn engine_of(&self, part: Part) -> String {
        match part {
            Part::Search => self.spec().0,
            Part::Text => self.engine(),
            Part::Faces => self.faces_engine(),
            Part::Sensitive => self.sensitive.engine(),
        }
    }
}

/// Whether the server does `part` for `user` when it isn't paused: its model is here and an admin has it on.
pub(crate) fn on(st: &State, user: &str, part: Part) -> bool {
    let v = &st.vision;
    match part {
        Part::Search => v.installed(),
        Part::Faces => v.faces_installed() && accounts::read_users(&st.data).is_ok_and(|f| f.users.get(user).is_some_and(|u| u.faces)),
        Part::Text => v.text_installed(),
        Part::Sensitive => v.sensitive_installed(),
    }
}

/// Up to `max` of `user`'s photos that have a preview and no result for `part`, aren't waiting for another try and are not
/// with a device already: what a device may be given to process.
pub(crate) fn pending(st: &State, user: &str, part: Part, max: usize) -> Result<Vec<Pending>, String> {
    let kind = if part == Part::Search { "mini" } else { "smart" };
    let (ready, _) = counts::ready(st, user, Kind::Model(part), max)?;
    Ok(ready.into_iter().map(|r| Pending { key: r.key, photo: r.photo, kind }).collect())
}

/// Up to `max` of `user`'s photos whose original is here and whose smart and mini previews are not: what a device may be
/// given to build previews of (it fetches the original). Also how many photos have previews of how many can, once counted.
pub(crate) fn pending_previews(st: &State, user: &str, max: usize) -> Result<(Vec<Pending>, Option<(usize, usize)>), String> {
    let lib = api::lib(st, user)?;
    let (photos, blobs) = {
        let l = lock(&lib);
        (hashed(&l), l.dir.join("blobs"))
    };
    let blocked = st.ledger.standings(user, Kind::Previews);
    let mut out = Vec::new();
    for (key, photo) in photos {
        if out.len() >= max {
            break;
        }
        let Some(hash) = photo.content_hash.as_deref() else { continue };
        // (a clip's original can be gigabytes: its poster is made here, or by the helper's video part, never by this one)
        if photo.kind == lightcraft_engine::catalog::MediaKind::Video {
            continue;
        }
        let wanted = st.vision.work.rebuild_wanted(user, &key) || crate::folders::previews_missing(&blobs, hash);
        if !wanted || blocked.get(&key).is_some_and(|s| s.blocks()) || st.vision.work.previews_leased(user, &key) {
            continue;
        }
        let kept = api::blob_path(&blobs, "original", hash).is_some_and(|p| p.is_file()) || api::folder_original_path(st, &lib, user, hash).is_some();
        if kept {
            out.push(Pending { key, photo, kind: "original" });
        }
    }
    // (what will never have previews doesn't keep the device's count one short of done)
    Ok((out, counts::tally(st, user, Kind::Previews).map(|t| (t.done, t.done + t.coming()))))
}

/// Distinct photos of `lib` that have a content hash, by key.
pub(crate) fn hashed(lib: &UserLib) -> Vec<(Key, Arc<Photo>)> {
    let mut seen = HashSet::new();
    lib.core
        .catalog()
        .photos()
        .filter(|p| p.in_library())
        .filter_map(|p| Some((Key::from_hex(p.content_hash.as_deref()?)?, p.clone())))
        .filter(|(k, _)| seen.insert(*k))
        .collect()
}

/// How many photos `user`'s library has for the models (`None`: it can't be opened).
pub(crate) fn photos(st: &State, user: &str) -> Option<usize> {
    let lib = api::lib(st, user).ok()?;
    let n = hashed(&lock(&lib)).len();
    Some(n)
}

/// The worker thread: finds photos that have a mini preview and no vector, embeds them, and
/// unloads the model when it has been idle.
pub(crate) fn run(st: &Arc<State>) {
    let v = &st.vision;
    let tick = TICK.min(st.ledger.first_wait());
    while !v.stop.load(Ordering::SeqCst) {
        {
            let mut w = lock(&v.wanted);
            if !*w {
                w = v.wake.wait_timeout(w, tick).unwrap_or_else(PoisonError::into_inner).0;
            }
            *w = false;
        }
        if v.stop.load(Ordering::SeqCst) {
            break;
        }
        let users = accounts::read_users(&st.data).map(|f| f.users.into_keys().collect::<Vec<_>>()).unwrap_or_default();
        // (a part an admin put first: every user's photos, before the others take their turn)
        if let Some(part) = v.switch.first() {
            let mut more = false;
            for user in &users {
                more |= run_part(st, user, part) == Some(true);
            }
            if !more {
                v.switch.set_first(None);
            }
            v.switch.working(None);
        }
        for user in &users {
            // (the colours need no model and take milliseconds a photo: first, so a new photo is searchable by colour at once)
            match crate::colors::run_user(st, user) {
                Ok(more) => {
                    if more {
                        v.wake();
                    }
                    lock(&v.problems).remove(&format!("{user}:colors"));
                }
                Err(e) => {
                    if lock(&v.problems).insert(format!("{user}:colors"), e.clone()).as_deref() != Some(e.as_str()) {
                        log::warn!("colours of {user}: {e}");
                    }
                }
            }
            for part in [Part::Search, Part::Faces, Part::Text, Part::Sensitive] {
                run_part(st, user, part);
            }
            v.switch.working(None);
        }
        st.ledger.save(false);
        v.unload_if_idle();
    }
}

/// One chunk of `part` for `user`: `None` when it doesn't run now (not installed, paused, a device's, or off),
/// else whether there is more of it.
fn run_part(st: &Arc<State>, user: &str, part: Part) -> Option<bool> {
    let v = &st.vision;
    if v.stopping() || !on(st, user, part) || !v.switch.may_run(part) || v.work.moved(user, part) || v.resting(part) {
        return None;
    }
    v.switch.working(Some((part, user)));
    let r = match part {
        Part::Search => index_user(st, user),
        Part::Faces => scan_user(st, user),
        Part::Text => read_user(st, user),
        Part::Sensitive => crate::sensitive::check_user(st, user),
    };
    let key = problem_key(user, part);
    match r {
        Ok((done, more)) => {
            lock(&v.problems).remove(&key);
            if done > 0 {
                v.mended(part);
            }
            // (more to do: come back after looking at new photos)
            if more {
                v.wake();
            }
            Some(more)
        }
        Err(Stop::Model(e)) => {
            v.broke(part, e, TICK.min(st.ledger.first_wait()));
            Some(false)
        }
        Err(Stop::User(e)) => {
            if lock(&v.problems).insert(key.clone(), e.clone()).as_deref() != Some(e.as_str()) {
                log::warn!("{} of {key}: {e}", part.what());
            }
            Some(false)
        }
    }
}

/// How many photos one turn did, and whether there are more to do.
pub(crate) type Turned = Result<(usize, bool), Stop>;

/// Looks for the faces in up to [`READ_CHUNK`] of a user's photos that have a smart preview and
/// haven't been looked at.
fn scan_user(st: &Arc<State>, user: &str) -> Turned {
    let v = &st.vision;
    let (work, more) = counts::ready(st, user, Kind::Model(Part::Faces), READ_CHUNK)?;
    if work.is_empty() {
        return Ok((0, false));
    }
    let index = v.face_index(&st.data, user, true)?.ok_or_else(|| "the face index is unavailable".to_string())?;
    let finder = v.finder().map_err(Stop::Model)?;
    let started = Instant::now();
    let look = Look {
        part: Part::Faces,
        edge: TEXT_EDGE,
        look: &|img| guard::catch("finding faces", || finder.faces(img)).and_then(|t| t.map_err(|e| e.to_string())),
        keep: &|key, faces| lock(&index).insert_photo(key, &faces).map(drop),
    };
    let done = pass::one_by_one(st, user, &work, &look)?;
    log::info!("{user}: faces found in {done} of {} photo(s) in {:.1} s", work.len(), started.elapsed().as_secs_f64());
    lightcraft_engine::memory::release();
    Ok((done, more))
}

/// Reads the text of up to [`READ_CHUNK`] of a user's photos that have a smart preview (only that has the pixels small
/// print needs) and no text yet.
fn read_user(st: &Arc<State>, user: &str) -> Turned {
    let v = &st.vision;
    let (work, more) = counts::ready(st, user, Kind::Model(Part::Text), READ_CHUNK)?;
    if work.is_empty() {
        return Ok((0, false));
    }
    let index = v.text_index(&st.data, user, true)?.ok_or_else(|| "the text index is unavailable".to_string())?;
    let reader = v.reader().map_err(Stop::Model)?;
    let started = Instant::now();
    let look = Look {
        part: Part::Text,
        edge: TEXT_EDGE,
        look: &|img| guard::catch("reading text", || reader.text(img)).and_then(|t| t.map_err(|e| e.to_string())),
        keep: &|key, text| lock(&index).insert(key, &text).map(drop),
    };
    let done = pass::one_by_one(st, user, &work, &look)?;
    log::info!("{user}: text read from {done} of {} photo(s) in {:.1} s", work.len(), started.elapsed().as_secs_f64());
    lightcraft_engine::memory::release();
    Ok((done, more))
}

/// Embeds up to [`DESCRIBE_CHUNK`] of a user's photos that have a mini preview and no vector yet.
fn index_user(st: &Arc<State>, user: &str) -> Turned {
    let v = &st.vision;
    let kind = Kind::Model(Part::Search);
    let (work, more) = counts::ready(st, user, kind, DESCRIBE_CHUNK)?;
    if work.is_empty() {
        return Ok((0, false));
    }
    let index = v.index(&st.data, user)?;
    let model = v.model().map_err(Stop::Model)?;
    let started = Instant::now();
    let embed = |imgs: &[&Rgba8]| guard::catch("embedding photos", || model.encode_images(imgs)).and_then(|t| t.map_err(|e| e.to_string()));
    let probe = || embed(&[&pass::grey()]).map(drop);
    let mut pass = Pass::new(st, user, Part::Search, &probe);
    let found = work.len();
    // (a photo the server once died on goes by itself, after the others)
    let (alone, together): (Vec<Ready>, Vec<Ready>) = work.into_iter().partition(|r| st.ledger.entry(user, kind, &r.key).is_some_and(|e| e.stopped));
    for chunk in together.chunks(BATCH).chain(alone.chunks(1)) {
        if !pass.goes_on() {
            break;
        }
        describe(st, user, &mut pass, chunk, &embed, &index)?;
    }
    let done = pass.finish()?;
    log::info!("{user}: {done} of {found} photo(s) indexed for search in {:.1} s", started.elapsed().as_secs_f64());
    lightcraft_engine::memory::release();
    Ok((done, more))
}

type Embed<'a> = dyn Fn(&[&Rgba8]) -> Result<Vec<Vec<f32>>, String> + 'a;

/// Embeds one batch of photos.
fn describe(st: &State, user: &str, pass: &mut Pass, chunk: &[Ready], embed: &Embed, index: &Mutex<EmbeddingIndex>) -> Result<(), Stop> {
    let _alone = match chunk {
        [one] => st.ledger.alone(user, pass.kind(), &one.key),
        _ => None,
    };
    let names: Vec<(Key, &str)> = chunk.iter().map(|r| (r.key, r.photo.file_name.as_str())).collect();
    let _turn = st.ledger.begin(user, pass.kind(), &names);
    let batch = Instant::now();
    let mut images: Vec<(&Ready, Rgba8)> = Vec::new();
    for r in chunk {
        match lightcraft_engine::vision::neutral_from_preview(&r.photo, &r.file, THUMB_EDGE) {
            Ok(img) => images.push((r, img)),
            Err(e) => pass.unreadable(r, &e),
        }
    }
    if images.is_empty() {
        return Ok(());
    }
    let refs: Vec<&Rgba8> = images.iter().map(|(_, img)| img).collect();
    // (a photo the model can't take must not hold up the others, pass after pass: then they go one at a time)
    let vectors: Vec<Result<Vec<f32>, String>> = match embed(&refs) {
        Ok(all) if all.len() == refs.len() => all.into_iter().map(Ok).collect(),
        _ => refs.iter().map(|img| embed(&[img]).and_then(|mut one| one.pop().ok_or_else(|| "no vector".to_string()))).collect(),
    };
    let each = batch.elapsed().as_secs_f64() / images.len() as f64;
    for ((r, _), vector) in images.iter().zip(vectors) {
        match vector {
            Ok(vector) => {
                let kept = lock(index).insert(r.key, &vector).map(drop);
                pass.keep(r, kept, each)?;
            }
            Err(e) => pass.failed(r, e)?,
        }
    }
    Ok(())
}

/// The last problem the worker had with `user`'s photos for `part`.
pub(crate) fn problem(st: &State, part: Part, user: &str) -> Option<String> {
    st.vision.broken(part).map(|b| b.0).or_else(|| lock(&st.vision.problems).get(&problem_key(user, part)).cloned())
}

/// What the worker files `user`'s last problem with `part` under.
fn problem_key(user: &str, part: Part) -> String {
    match part {
        Part::Search => user.to_string(),
        Part::Text => format!("{user}:text"),
        Part::Faces => format!("{user}:faces"),
        Part::Sensitive => format!("{user}:sensitive"),
    }
}

/// `%xx` and `+` decoded (a query string value).
pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        let hex = |at: usize| b.get(at).and_then(|d| (*d as char).to_digit(16));
        if c == b'+' {
            out.push(b' ');
        } else if let (b'%', Some(h), Some(l)) = (c, hex(i + 1), hex(i + 2)) {
            out.push((h * 16 + l) as u8);
            i += 2;
        } else {
            out.push(c);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn unavailable(msg: String) -> Resp {
    api::json(503, &json!({"error": msg, "installed": false}))
}

/// `GET /api/search/status`
pub(crate) fn status(st: &State, l: &Mutex<UserLib>, user: &str) -> Resp {
    let v = &st.vision;
    let (model, dim) = v.spec();
    let photos = hashed(&lock(l)).len();
    // (each count is of the photos that will be done: the ones that can't be would keep a device's row one short for ever)
    let of = |part: Part| counts::tally_or_guess(st, user, Kind::Model(part), photos);
    let total = |t: Tally| t.done + t.coming();
    let (search, text, faces, sensitive) = (of(Part::Search), of(Part::Text), of(Part::Faces), of(Part::Sensitive));
    api::json(
        200,
        &json!({
            "available": true,
            "installed": v.installed(),
            // (an admin's switch, and whether they are fetching the model: why `installed` is false)
            "enabled": v.switch.enabled(),
            "installing": v.switch.status(Part::Search).running,
            "model": model,
            "dim": dim,
            "indexed": search.done,
            "total": total(search),
            // (it says which photos are like one: `GET /api/search/similar`)
            "similar": true,
            // (every photo with a file, also the ones a part can't do or that wait for their original)
            "photos": photos,
            "problem": problem(st, Part::Search, user),
            "text": {
                "installed": v.text_installed(),
                "engine": v.engine(),
                "indexed": text.done,
                "total": total(text),
                "problem": problem(st, Part::Text, user),
            },
            // (the colours of the photos: always on, no model; `engine` changes when the way they are worked out does)
            "colors": {
                "engine": lightcraft_vision::colors::ENGINE,
                "analysed": v.colors.analysed(&st.data, user),
                "problem": lock(&v.problems).get(&format!("{user}:colors")),
            },
            // (checking for sensitive content: whether this server does, and how far it is)
            "sensitive": {
                "enabled": v.sensitive_installed(),
                "engine": v.sensitive.engine(),
                "checked": sensitive.done,
                "total": total(sensitive),
                "problem": problem(st, Part::Sensitive, user),
            },
            // (finding people: whether an admin turned it on for this user, and how far it is)
            "faces": {
                "enabled": accounts::read_users(&st.data).is_ok_and(|f| f.users.get(user).is_some_and(|u| u.faces)),
                "installed": v.faces_installed(),
                "engine": v.faces_engine(),
                "photos": faces.done,
                "total": total(faces),
                "problem": problem(st, Part::Faces, user),
            },
        }),
    )
}

/// How far the user's photos are indexed for search by description, for the text in them and for the
/// people in them (`GET /api/activity`): each `None` when the server doesn't do it for this user
/// (the model isn't installed, or an admin hasn't turned finding people on). The photos nothing works on are left out of its
/// total (they couldn't be done, were skipped, or have no original here), as a failed video is of `video`'s: they would keep
/// it one short of done.
pub(crate) fn progress(
    st: &State,
    l: &Mutex<UserLib>,
    user: &str,
) -> (
    Option<lightcraft_catalog::sync::proto::Progress>,
    Option<lightcraft_catalog::sync::proto::Progress>,
    Option<lightcraft_catalog::sync::proto::Progress>,
) {
    use lightcraft_catalog::sync::proto::Progress;
    let photos = hashed(&lock(l)).len();
    let of = |part: Part| {
        on(st, user, part).then(|| {
            let t = counts::tally_or_guess(st, user, Kind::Model(part), photos);
            Progress { done: t.done as u64, total: (t.done + t.coming()) as u64, eta_secs: None }
        })
    };
    (of(Part::Search), of(Part::Text), of(Part::Faces))
}

/// `GET /api/search?q=…&limit=…`
pub(crate) fn search(st: &State, l: &Mutex<UserLib>, user: &str, q: &str) -> Resp {
    let v = &st.vision;
    let query: String = api::query(q, "q").map(percent_decode).unwrap_or_default().trim().chars().take(MAX_QUERY).collect();
    if query.is_empty() {
        return error(400, "give the description to search for as ?q=…");
    }
    let limit = api::query(q, "limit").and_then(|n| n.parse::<usize>().ok()).unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let index = match v.index(&st.data, user) {
        Ok(i) => i,
        Err(e) => return error(500, e),
    };
    let indexed = lock(&index).len();
    let total = hashed(&lock(l)).len();
    // colour words ("red", "blue sky") are answered from the photos' colours, which need no model: the photos that have
    // them come first, then whatever the words and the description model find (a query of colour words alone needs no model)
    let wanted = lightcraft_vision::colors::parse(&query);
    let palettes = match v.colors.index(&st.data, user, false) {
        Ok(Some(ix)) if !wanted.buckets.is_empty() && !lock(&ix).is_empty() => Some(ix),
        Ok(_) => None,
        Err(e) => return error(500, e),
    };
    let only_colors = palettes.is_some() && wanted.rest.is_empty();
    // (with colours named, many are asked for: the photos that have them are brought to the front below)
    let asked = if palettes.is_some() && !only_colors { limit.saturating_mul(10).min(MAX_LIMIT * 4) } else { limit };
    // the photos with the query's words in them come first, then the ones that look like it
    let words = match v.text_index(&st.data, user, false) {
        // (an admin who turned reading off turned finding by it off too: what was read is kept)
        Ok(Some(ix)) if v.switch.text_enabled() => lock(&ix).search(&query, asked),
        Ok(_) => Vec::new(),
        Err(e) => return error(500, e),
    };
    let looks = match v.model() {
        Ok(model) => match guard::catch("a search", || -> Result<_, String> {
            let vector = model.encode_text(&query).map_err(|e| e.to_string())?;
            v.touch();
            lock(&index).search(&vector, asked).map_err(|e| e.to_string())
        }) {
            Ok(Ok(h)) => h,
            Ok(Err(e)) | Err(e) => return error(500, e),
        },
        // no description model: the words alone still answer, and so do the colours
        Err(_) if only_colors || !words.is_empty() || v.text_installed() => Vec::new(),
        Err(e) => return unavailable(e),
    };
    let mut hits = lightcraft_vision::textindex::merge(&words, looks, asked);
    // how many of the first have the colours
    let mut color_hits = 0;
    if let Some(ix) = &palettes {
        let ix = lock(ix);
        let mut first: Vec<lightcraft_vision::Hit> = if only_colors {
            ix.search(&wanted.buckets).into_iter().map(|(key, score)| lightcraft_vision::Hit { key, score }).collect()
        } else {
            hits.iter().filter(|h| ix.matches(&h.key, &wanted.buckets).is_some()).copied().collect()
        };
        first.truncate(limit);
        let seen: HashSet<Key> = first.iter().map(|h| h.key).collect();
        color_hits = first.len();
        first.extend(hits.into_iter().filter(|h| !seen.contains(&h.key)));
        hits = first;
    }
    hits.truncate(limit);
    let by_key = by_content(l);
    let (mut ids, mut scores, mut colored) = (Vec::new(), Vec::new(), 0);
    for (i, h) in hits.iter().enumerate() {
        for id in by_key.get(&h.key).into_iter().flatten() {
            ids.push(*id);
            scores.push((f64::from(h.score) * 1e4).round() / 1e4);
            if i < color_hits {
                colored += 1;
            }
        }
    }
    // (`colors`: the colours the search put first, by name, and `colorHits` how many of the first ids have them; none
    // when the query names none or the photos' colours aren't worked out yet, and then it was a description as ever)
    let colors: Vec<&str> =
        palettes.as_ref().map(|_| wanted.buckets.iter().map(|b| lightcraft_vision::colors::name(*b)).collect()).unwrap_or_default();
    api::json(200, &json!({"query": query, "ids": ids, "scores": scores, "indexed": indexed, "total": total, "colors": colors, "colorHits": colored}))
}

/// The library's photos by content: every photo (virtual copies too) with a hash.
fn by_content(l: &Mutex<UserLib>) -> HashMap<Key, Vec<u64>> {
    let mut m: HashMap<Key, Vec<u64>> = HashMap::new();
    for p in lock(l).core.catalog().photos().filter(|p| p.in_library()) {
        if let Some(k) = p.content_hash.as_deref().and_then(Key::from_hex) {
            m.entry(k).or_default().push(p.id.0);
        }
    }
    m
}

/// `GET /api/search/similar?id=<photo>&limit=N`: the photos most like one of the user's, best first (itself leads), from
/// the description vectors there are: no model is run, so it answers with search turned off or its model gone.
/// `described: false` when this photo has no vector yet.
pub(crate) fn similar(st: &State, l: &Mutex<UserLib>, user: &str, q: &str) -> Resp {
    let Some(id) = api::query(q, "id").and_then(|n| n.parse::<u64>().ok()) else {
        return error(400, "give the photo to find others like as ?id=…");
    };
    let limit = api::query(q, "limit").and_then(|n| n.parse::<usize>().ok()).unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let index = match st.vision.index(&st.data, user) {
        Ok(i) => i,
        Err(e) => return error(500, e),
    };
    let by_key = by_content(l);
    let Some(key) = by_key.iter().find(|(_, ids)| ids.contains(&id)).map(|(k, _)| *k) else {
        return error(404, "this library has no such photo, or its file isn't here yet");
    };
    let (found, indexed) = {
        let ix = lock(&index);
        // (the index keeps photos that were deleted since: more are asked for than are wanted)
        let hits = ix.vector(&key).map(|v| ix.search(&v, limit.saturating_mul(4)));
        (hits, by_key.keys().filter(|k| ix.contains(k)).count())
    };
    let hits = match found {
        None => return api::json(200, &json!({"id": id, "described": false, "ids": [], "scores": [], "indexed": indexed, "total": by_key.len()})),
        Some(Err(e)) => return error(500, e.to_string()),
        Some(Ok(hits)) => hits,
    };
    let mut photos: Vec<(u64, f64)> =
        hits.iter().flat_map(|h| by_key.get(&h.key).into_iter().flatten().map(|p| (*p, (f64::from(h.score) * 1e4).round() / 1e4))).collect();
    photos.sort_by_key(|(p, _)| *p != id);
    photos.truncate(limit);
    let (ids, scores): (Vec<u64>, Vec<f64>) = photos.into_iter().unzip();
    api::json(200, &json!({"id": id, "described": true, "ids": ids, "scores": scores, "indexed": indexed, "total": by_key.len()}))
}

/// `GET /api/index/embeddings/keys`
pub(crate) fn keys(st: &State, user: &str) -> Resp {
    let v = &st.vision;
    let (model, dim) = v.spec();
    let index = match v.index(&st.data, user) {
        Ok(i) => i,
        Err(e) => return error(500, e),
    };
    // (JSON: the sync transport carries text; 100k photos are ~3.5 MB)
    let keys: Vec<String> = lock(&index).keys().map(Key::to_hex).collect();
    api::json(200, &json!({"model": model, "dim": dim, "keys": keys}))
}

/// `POST /api/index/embeddings`: vectors a device computed. Only photos in the user's library are
/// kept; the whole upload is refused when it is for another model or damaged.
pub(crate) fn upload(st: &State, req: &mut Request, l: &Mutex<UserLib>, user: &str) -> Resp {
    let v = &st.vision;
    let body = match api::read_body(req, UPLOAD_MAX) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let index = match v.index(&st.data, user) {
        Ok(i) => i,
        Err(e) => return error(500, e),
    };
    let mine: HashSet<Key> = hashed(&lock(l)).into_iter().map(|(k, _)| k).collect();
    let r = lock(&index).import(&body, |k| mine.contains(k));
    match r {
        Ok(done) => {
            v.touch();
            device_added(st, user, Part::Search, done.added);
            api::json(200, &json!({"added": done.added, "skipped": done.skipped}))
        }
        Err(e @ VisionError::Mismatch { .. }) => error(409, e),
        Err(e) => error(422, e),
    }
}

/// A device sent results for `photos` of `user`'s photos: they count in the pace and the last-done time the admin page
/// shows, as the worker's own do (the time they took is the time since the device last claimed).
pub(crate) fn device_added(st: &State, user: &str, part: Part, photos: usize) {
    let secs = st.vision.work.helper_seen(user).map_or(1.0, |d| d.as_secs_f64().clamp(1.0, 600.0));
    st.vision.switch.record(part, user, photos, secs);
    st.vision.work.hear(user);
    st.ledger.count_done(user, Kind::Model(part), photos);
}

/// `GET /api/index/text/keys`
pub(crate) fn text_keys(st: &State, user: &str) -> Resp {
    let v = &st.vision;
    let keys: Vec<String> = match v.text_index(&st.data, user, false) {
        Ok(Some(ix)) => lock(&ix).keys().map(Key::to_hex).collect(),
        Ok(None) => Vec::new(),
        Err(e) => return error(500, e),
    };
    api::json(200, &json!({"engine": v.engine(), "keys": keys}))
}

/// `POST /api/index/text`: text a device read. Only photos in the user's library are kept; the
/// whole upload is refused when it is from another reader or damaged.
pub(crate) fn text_upload(st: &State, req: &mut Request, l: &Mutex<UserLib>, user: &str) -> Resp {
    let v = &st.vision;
    let body = match api::read_body(req, UPLOAD_MAX) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let index = match v.text_index(&st.data, user, true) {
        Ok(Some(i)) => i,
        Ok(None) => return error(500, "the text index is unavailable"),
        Err(e) => return error(500, e),
    };
    let mine: HashSet<Key> = hashed(&lock(l)).into_iter().map(|(k, _)| k).collect();
    let r = lock(&index).import(&body, |k| mine.contains(k));
    match r {
        Ok(done) => {
            v.touch();
            device_added(st, user, Part::Text, done.added);
            api::json(200, &json!({"added": done.added, "skipped": done.skipped}))
        }
        Err(e @ VisionError::Mismatch { .. }) => error(409, e),
        Err(e) => error(422, e),
    }
}

/// Why finding people is not available to `user`, or `None` when it is (an admin turned it on).
fn faces_refused(st: &State, user: &str) -> Option<Resp> {
    let on = accounts::read_users(&st.data).is_ok_and(|f| f.users.get(user).is_some_and(|u| u.faces));
    (!on).then(|| {
        api::json(
            403,
            &json!({"error": format!("finding people is off for this user: an admin turns it on with `{} user faces NAME on`", crate::brand::COMMAND), "enabled": false}),
        )
    })
}

/// `GET /api/people/status`
pub(crate) fn people_status(st: &State, l: &Mutex<UserLib>, user: &str) -> Resp {
    let v = &st.vision;
    let enabled = accounts::read_users(&st.data).is_ok_and(|f| f.users.get(user).is_some_and(|u| u.faces));
    let (faces, photos) = v.face_index(&st.data, user, false).ok().flatten().map_or((0, 0), |ix| {
        let ix = lock(&ix);
        (ix.len(), ix.photos())
    });
    api::json(
        200,
        &json!({
            "available": true,
            "enabled": enabled,
            "installed": v.faces_installed(),
            "engine": v.faces_engine(),
            "faces": faces,
            "photos": photos,
            "total": hashed(&lock(l)).len(),
            "problem": lock(&v.problems).get(&format!("{user}:faces")),
        }),
    )
}

/// `GET /api/people/clusters`: the people the faces make, for a device to name and show.
pub(crate) fn people_clusters(st: &State, l: &Mutex<UserLib>, user: &str) -> Resp {
    if let Some(r) = faces_refused(st, user) {
        return r;
    }
    let v = &st.vision;
    let index = match v.face_index(&st.data, user, false) {
        Ok(Some(i)) => i,
        Ok(None) => return api::json(200, &json!({"engine": v.faces_engine(), "faces": 0, "photos": 0, "clusters": []})),
        Err(e) => return error(500, e),
    };
    let at = {
        let ix = lock(&index);
        // (read from the file the first time: faces that can't be read now are an error, not nobody)
        if ix.read_faces().is_none() {
            return error(500, "the faces found can't be read");
        }
        (ix.len(), ix.photos(), ix.revision())
    };
    if let Some((k, body)) = lock(&v.people).get(user)
        && *k == at
    {
        return api::raw_json(200, body.as_str().to_string());
    }
    // a face by the first photo that has its content (virtual copies share it)
    let mut photo_of: HashMap<Key, u64> = HashMap::new();
    for p in lock(l).core.catalog().photos().filter(|p| p.in_library()) {
        if let Some(k) = p.content_hash.as_deref().and_then(Key::from_hex) {
            photo_of.entry(k).and_modify(|id| *id = (*id).min(p.id.0)).or_insert(p.id.0);
        }
    }
    let clusters: Vec<serde_json::Value> = lightcraft_engine::vision::clusters_of(&lock(&index))
        .iter()
        .filter_map(|c| {
            let members: Vec<serde_json::Value> = c
                .members
                .iter()
                .filter_map(|m| {
                    let r = |x: f32| (f64::from(x) * 1e5).round() / 1e5;
                    photo_of.get(&m.key).map(|id| json!([id, m.index, r(m.rect[0]), r(m.rect[1]), r(m.rect[2]), r(m.rect[3]), r(m.score)]))
                })
                .collect();
            (!members.is_empty()).then(|| json!({"id": c.id, "members": members}))
        })
        .collect();
    let body = json!({"engine": v.faces_engine(), "faces": at.0, "photos": at.1, "clusters": clusters}).to_string();
    lock(&v.people).insert(user.to_string(), (at, Arc::new(body.clone())));
    api::raw_json(200, body)
}

/// Face tiles cut at once at most (each decodes a preview and renders it); the others wait a moment, then are told to come
/// back (`503`).
fn tile_slots() -> &'static crate::render::Slots {
    static SLOTS: OnceLock<crate::render::Slots> = OnceLock::new();
    SLOTS.get_or_init(|| crate::render::Slots::new(2, Duration::from_secs(3)))
}

/// A face tile's edge, in pixels, at least and at most (what devices render them at: `lightcraft_engine::media::face_edge`).
const TILE_EDGE: std::ops::RangeInclusive<usize> = 16..=512;
/// The long edge of a mini preview: a face that is big enough in a photo is cut from it, the others from the smart preview.
const MINI_EDGE: usize = 512;

/// `GET /api/faces/tile?hash=<content hash>&x0=&y0=&x1=&y1=&edge=`: the picture of a face for a People card, a few KB of JPEG
/// cut from the preview this server keeps, for a device that has no preview of the photo yet (it would download a whole one,
/// about 1 MB, for each face). `x0 … y1` is the square around the face, normalized on the upright photo, as the device's own
/// face tiles are cut; `edge` the tile's side. The photo is rendered neutrally (as for search), like the previews it comes
/// from: a device asks only for photos it has not edited. `404` when the server has no preview of the photo (yet).
pub(crate) fn face_tile(st: &State, l: &Mutex<UserLib>, user: &str, q: &str) -> Resp {
    if let Some(r) = faces_refused(st, user) {
        return r;
    }
    let num = |k: &str| api::query(q, k).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite());
    let (Some(key), Some(x0), Some(y0), Some(x1), Some(y1)) =
        (api::query(q, "hash").and_then(Key::from_hex), num("x0"), num("y0"), num("x1"), num("y1"))
    else {
        return error(400, "a face tile needs hash (32 hex digits), x0, y0, x1 and y1 (the square around the face, normalized on the upright photo)");
    };
    let edge = api::query(q, "edge").and_then(|v| v.parse::<usize>().ok()).unwrap_or(160).clamp(*TILE_EDGE.start(), *TILE_EDGE.end());
    let square = [x0.clamp(0.0, 1.0), y0.clamp(0.0, 1.0), x1.clamp(0.0, 1.0), y1.clamp(0.0, 1.0)];
    if square[2] - square[0] < 0.001 || square[3] - square[1] < 0.001 {
        return error(400, "the square around the face is empty");
    }
    let hash = key.to_hex();
    let (photo, blobs) = {
        let l = lock(l);
        let photo = l.core.catalog().photos().find(|p| p.in_library() && p.content_hash.as_deref().and_then(Key::from_hex) == Some(key)).cloned();
        (photo, l.dir.join("blobs"))
    };
    let Some(photo) = photo else {
        return error(404, "this server has no such photo");
    };
    // (the preview that holds the square at the tile's size: a mini one when it does, else the smart one)
    let Some(wanted) = lightcraft_engine::face_tiles::tile_source_edge(&photo, square, edge) else {
        return error(400, "the square around the face is empty");
    };
    let order = if wanted <= MINI_EDGE { ["mini", "smart"] } else { ["smart", "mini"] };
    let find = || order.iter().find_map(|kind| api::blob_path(&blobs, kind, &hash).filter(|p| p.is_file()));
    let path = match find() {
        Some(p) => p,
        // (a device waits for the tile: the preview is built before the rest of the queue, as when it asks for the preview itself)
        None => match api::rush_preview(st, l, user, &blobs, &hash) {
            Some(PreviewState::Built) => match find() {
                Some(p) => p,
                None => return error(404, "this server has no preview of this photo"),
            },
            Some(state) => return api::preview_not_yet(state),
            None => return error(404, "this server has no preview of this photo"),
        },
    };
    let Some(_slot) = tile_slots().acquire(tile_slots().wait()) else {
        let mut resp = error(503, "the server is busy cutting face tiles: try again in a moment");
        if let Some(h) = api::header("Retry-After", "2") {
            resp.add_header(h);
        }
        return resp;
    };
    let tile = guard::catch("cutting a face tile", || lightcraft_engine::face_tiles::tile_from_preview(&photo, &path, square, edge)).and_then(|t| t);
    match tile {
        Ok(img) => match lightcraft_preview::encode_jpeg(&img) {
            Some(jpeg) => {
                let mut resp = api::bytes(200, "image/jpeg", jpeg);
                if let Some(h) = api::header("Cache-Control", "private, max-age=86400") {
                    resp.add_header(h);
                }
                resp
            }
            None => error(500, "can't encode the face tile"),
        },
        Err(e) => error(422, format!("can't cut a face tile from this photo: {e}")),
    }
}

/// `GET /api/index/faces/keys`
pub(crate) fn face_keys(st: &State, user: &str) -> Resp {
    if let Some(r) = faces_refused(st, user) {
        return r;
    }
    let v = &st.vision;
    let keys: Vec<String> = match v.face_index(&st.data, user, false) {
        Ok(Some(ix)) => lock(&ix).keys().map(Key::to_hex).collect(),
        Ok(None) => Vec::new(),
        Err(e) => return error(500, e),
    };
    api::json(200, &json!({"engine": v.faces_engine(), "keys": keys}))
}

/// `POST /api/index/faces`: faces a device found. Only photos in the user's library are kept; the
/// whole upload is refused when it is from other models or damaged.
pub(crate) fn face_upload(st: &State, req: &mut Request, l: &Mutex<UserLib>, user: &str) -> Resp {
    if let Some(r) = faces_refused(st, user) {
        return r;
    }
    let v = &st.vision;
    let body = match api::read_body(req, UPLOAD_MAX) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let index = match v.face_index(&st.data, user, true) {
        Ok(Some(i)) => i,
        Ok(None) => return error(500, "the face index is unavailable"),
        Err(e) => return error(500, e),
    };
    let mine: HashSet<Key> = hashed(&lock(l)).into_iter().map(|(k, _)| k).collect();
    let r = lock(&index).import(&body, |k| mine.contains(k));
    match r {
        Ok(done) => {
            v.touch();
            device_added(st, user, Part::Faces, done.added);
            api::json(200, &json!({"added": done.added, "skipped": done.skipped}))
        }
        Err(e @ VisionError::Mismatch { .. }) => error(409, e),
        Err(e) => error(422, e),
    }
}

/// `DELETE /api/index/faces`: forget every face (whether or not finding people is on).
pub(crate) fn face_delete(st: &State, user: &str) -> Resp {
    let v = &st.vision;
    let (faces, photos) = match v.face_index(&st.data, user, false) {
        Ok(Some(ix)) => {
            let mut ix = lock(&ix);
            let counts = (ix.len(), ix.photos());
            if let Err(e) = ix.clear() {
                return error(500, e);
            }
            counts
        }
        Ok(None) => (0, 0),
        Err(e) => return error(500, e),
    };
    lock(&v.people).remove(user);
    st.ledger.start_over(user, Kind::Model(Part::Faces));
    api::json(200, &json!({"faces": faces, "photos": photos}))
}

/// `lightcraft-server model download --faces`: fetches the face models into `<dir>/faces`.
pub fn download_face_models(dir: &Path, mirrors_file: Option<&Path>) -> Result<(), String> {
    use lightcraft_vision::models::{self, Options, Progress};
    let env = std::env::var(models::MIRRORS_ENV).ok();
    let cancel = AtomicBool::new(false);
    let mut last = Instant::now() - Duration::from_secs(10);
    let mut report = |p: &Progress| {
        if last.elapsed() >= Duration::from_secs(2) {
            last = Instant::now();
            eprintln!("{}: {:.1} / {:.1} MB", p.file, p.done as f64 / 1e6, p.total as f64 / 1e6);
        }
    };
    for (files, mirrors, to) in models::face_downloads(&dir.join(lightcraft_engine::vision::FACES_DIR), env.as_deref(), mirrors_file) {
        models::download(files, &mirrors, &to, &Options::default(), &cancel, &mut report).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `lightcraft-server model download --sensitive[-large]`: fetches the sensitive-content model (the `large` one,
/// when asked) into `<dir>/nsfw`.
pub fn download_sensitive_model(dir: &Path, mirrors_file: Option<&Path>, large: bool) -> Result<(), String> {
    use lightcraft_vision::models::{self, Options, Progress};
    let env = std::env::var(models::MIRRORS_ENV).ok();
    let cancel = AtomicBool::new(false);
    let mut last = Instant::now() - Duration::from_secs(10);
    let mut report = |p: &Progress| {
        if last.elapsed() >= Duration::from_secs(2) {
            last = Instant::now();
            eprintln!("{}: {:.1} / {:.1} MB", p.file, p.done as f64 / 1e6, p.total as f64 / 1e6);
        }
    };
    let nsfw = dir.join(lightcraft_engine::vision::SENSITIVE_DIR);
    let sets = if large {
        models::nsfw_large_downloads(&nsfw, env.as_deref(), mirrors_file)
    } else {
        models::nsfw_downloads(&nsfw, env.as_deref(), mirrors_file)
    };
    for (files, mirrors, to) in sets {
        models::download(files, &mirrors, &to, &Options::default(), &cancel, &mut report).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// What `lightcraft-server model status` says.
pub fn model_status(dir: &Path) -> String {
    let (name, url) = lightcraft_vision::models::SIGLIP_LICENCE;
    let (tname, turl) = lightcraft_vision::models::OCR_LICENCE;
    let text = dir.join(lightcraft_engine::vision::TEXT_DIR);
    let faces = dir.join(lightcraft_engine::vision::FACES_DIR);
    format!(
        "search model (SigLIP 2): {} in {}\nlicence: {name}, {url}\ndownload: {:.1} GB\n\nface models (YuNet, SFace): {} in {}\nlicences: {}, {}\ndownload: {:.0} MB (add --faces; then `user faces NAME on` for each user whose people the server may find)\n\ntext-reading models (PP-OCRv6): {} in {}\nlicence: {tname}, {turl}\ndownload: {:.0} MB (add --text)",
        if lightcraft_vision::siglip::is_model_dir(dir) { "installed" } else { "not installed" },
        dir.display(),
        (lightcraft_vision::models::SIGLIP_WEIGHTS_SIZE as f64 + 34_363_039.0) / 1e9,
        if lightcraft_vision::faces::model::is_model_dir(&faces) { "installed" } else { "not installed" },
        faces.display(),
        lightcraft_vision::models::FACE_LICENCES[0].0,
        lightcraft_vision::models::FACE_LICENCES[1].0,
        lightcraft_vision::models::FACE_BYTES as f64 / 1e6,
        if lightcraft_vision::ocr::is_model_dir(&text) { "installed" } else { "not installed" },
        text.display(),
        lightcraft_vision::models::OCR_BYTES as f64 / 1e6
    )
}

/// `lightcraft-server model download --text`: fetches the text-reading models into `<dir>/ocr`.
pub fn download_text_models(dir: &Path, mirrors_file: Option<&Path>) -> Result<(), String> {
    use lightcraft_vision::models::{self, Options, Progress};
    let env = std::env::var(models::MIRRORS_ENV).ok();
    let cancel = AtomicBool::new(false);
    let mut last = Instant::now() - Duration::from_secs(10);
    let mut report = |p: &Progress| {
        if last.elapsed() >= Duration::from_secs(2) {
            last = Instant::now();
            eprintln!("{}: {:.1} / {:.1} MB", p.file, p.done as f64 / 1e6, p.total as f64 / 1e6);
        }
    };
    for (files, mirrors, to) in models::ocr_downloads(&dir.join(lightcraft_engine::vision::TEXT_DIR), env.as_deref(), mirrors_file) {
        models::download(files, &mirrors, &to, &Options::default(), &cancel, &mut report).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The file of extra download locations (one base URL per line) beside the model folder.
pub fn mirrors_file(dir: &Path) -> Option<PathBuf> {
    dir.parent().map(|p| p.join("siglip2-mirrors.txt"))
}

/// `lightcraft-server model download`: fetches the model into `dir` (resuming, verified).
pub fn download_model(dir: &Path, mirrors_file: Option<&Path>) -> Result<(), String> {
    use lightcraft_vision::models::{self, Options, Progress};
    let env = std::env::var(models::MIRRORS_ENV).ok();
    let mirrors = models::mirrors(env.as_deref(), mirrors_file);
    let cancel = AtomicBool::new(false);
    let mut last = Instant::now() - Duration::from_secs(10);
    let mut report = |p: &Progress| {
        if last.elapsed() >= Duration::from_secs(2) {
            last = Instant::now();
            eprintln!("{}: {:.2} / {:.2} GB", p.file, p.done as f64 / 1e9, p.total as f64 / 1e9);
        }
    };
    models::download(models::SIGLIP_FILES, &mirrors, dir, &Options::default(), &cancel, &mut report).map_err(|e| e.to_string())
}
