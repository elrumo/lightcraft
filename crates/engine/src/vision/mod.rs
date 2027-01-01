//! Natural-language search: describe a photo ("a dog on a beach at sunset") and the library
//! shows the best matches. A photo and a sentence are both turned into a vector by an image-text
//! model ([`Embedder`]; SigLIP 2 with the `vision` feature, the desktop app enables it), and the
//! photos whose vectors are nearest the sentence's come first.
//!
//! **Nothing requires the model.** It is not part of LightCraft: the user downloads it when they
//! first use search and agree to the licence (`vision.model.download`), or puts the files in the
//! model folder. Without it, search reports that it isn't installed and everything else works.
//!
//! Each photo's vector is kept in the library's `search/` folder, keyed by the photo's content
//! hash ([`Key`]) and computed from a neutral, unedited rendering, so edits never invalidate it
//! and the same file embeds the same on any device. It is derived data: deleting the folder
//! only means indexing again. It never enters the catalog (which syncs whole to every device).
//!
//! Everything slow runs off the session's thread: loading the model (seconds), indexing, and
//! each search. With [`Vision::background`] (the desktop app) commands return at once and
//! [`Session::vision_poll`] applies the results; without it (CLI, MCP, tests) they wait.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use web_time::{Duration, Instant};

use lightcraft_catalog::PhotoId;
use lightcraft_develop::DevelopSettings;
use lightcraft_raster::Rgba8;
use lightcraft_vision::faces::index::FaceIndex;
use lightcraft_vision::objects::{ObjectEngine, ObjectIndex};
use lightcraft_vision::{Classifier, Embedder, EmbeddingIndex, FaceEngine, Hit, Key, SensitiveIndex, TextIndex, TextReader};
use serde_json::{Value, json};

use crate::media::{RenderJob, SourceLevel, content_key};
use crate::people_place::PeoplePlace;
use crate::{Session, guard, memory};

mod colors;
#[cfg(not(target_arch = "wasm32"))]
mod helper;
mod helper_usage;
mod objects;
mod people;
mod portable;

pub(crate) use portable::parts_of as analysis_parts_of;
#[cfg(test)]
pub(crate) mod portable_bits {
    pub(crate) use super::portable::{FACES, SENSITIVE, TEXT, VECTOR};
}
mod reprocess;
mod sensitive;
mod server;
mod similar;
use colors::{ColorSpec, ColorWhere, with_colors};
#[cfg(not(target_arch = "wasm32"))]
pub use helper::{HelperJob, HelperPart};
pub use helper_usage::{HelperConditions, HelperUsage};
use objects::{DetectorProvider, ObjectSpec};
pub use objects::{OBJECTS_BYTES, OBJECTS_DIR, OBJECTS_LICENSE_NAME, OBJECTS_LICENSE_URL, OBJECTS_NOT_INSTALLED, Thing, check_rules};
pub use people::{Cluster, FaceRef, clusters_of};
use sensitive::{ClassSpec, ClassifierProvider};
pub use sensitive::{SENSITIVE_BYTES, SENSITIVE_DIR, SENSITIVE_LICENSE_NAME, SENSITIVE_LICENSE_URL, SENSITIVE_MIN, SENSITIVE_NOT_INSTALLED};
pub(crate) use server::Aux;
pub(crate) use similar::{Alike, Near};

/// A number that is never used twice in this process (temporary file names).
pub(crate) fn next_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Long edge of the rendering a photo is embedded from.
pub const THUMB_EDGE: usize = 512;
/// Long edge of the rendering the text in a photo is read from (small print needs the pixels).
pub const TEXT_EDGE: usize = 1280;
/// Long edge of the rendering a photo is checked for sensitive content from (the model reads 224×224).
pub const SENSITIVE_EDGE: usize = 512;
/// Photos that fail to be read one after the other before the text reader is given up on.
const READ_FAILURES: usize = 8;
pub use lightcraft_vision::textindex::TEXT_SCORE_BASE;
/// The score of a photo whose file name holds the query: above any text or look match.
const NAME_SCORE: f64 = 100.0;
/// Photos embedded in one model pass.
const BATCH: usize = 8;
/// Unload the model (and the in-memory index) after this long without use.
pub const IDLE_UNLOAD: Duration = Duration::from_secs(10 * 60);
/// How often an index that isn't open yet is looked for on disk to open in the background.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
const OPEN_CHECK_EVERY: Duration = Duration::from_secs(2);
pub const DEFAULT_LIMIT: usize = 200;
pub const MAX_LIMIT: usize = 5000;
/// Longest query used, in characters.
pub const MAX_QUERY: usize = 512;
/// How errors about a missing model start (the UI offers the download on it).
pub const NOT_INSTALLED: &str = "The search model is not installed";
/// The model's licence (not LightCraft's): shown before downloading.
pub const LICENSE_NAME: &str = "Apache License 2.0 (Google, SigLIP 2)";
pub const LICENSE_URL: &str = "https://huggingface.co/google/siglip2-base-patch16-224";
/// Download size of the model.
pub const MODEL_BYTES: u64 = 1_500_800_904 + 34_363_039;
/// What a phone must let the app use for the search model to run there, as sizes are counted
/// (`DeviceProfile::has_memory`: 3.05 GB will do): the model takes 1.5 GB while it is loaded (on the CPU there,
/// `lightcraft_vision::siglip::best_device`), the caches up to 1 GB more, and the photo in hand and the app half a GB
/// besides. The other models (text, faces, sensitive content) are a few tens of MB and run on any phone.
pub const SEARCH_PHONE_MEMORY: u64 = 13 * crate::hardware::GB / 4;

/// Why the search model can't run on a device with profile `p` (a phone that may use less than
/// [`SEARCH_PHONE_MEMORY`], or doesn't say), or `None` when it can.
pub fn search_unfit(p: &crate::hardware::DeviceProfile) -> Option<String> {
    let phone = p.class == crate::hardware::DeviceClass::Phone;
    (phone && !p.has_memory(SEARCH_PHONE_MEMORY, false)).then(|| {
        format!(
            "search by description needs a device that lets the app use {:.2} GB of memory; this is {}",
            SEARCH_PHONE_MEMORY as f64 / crate::hardware::GB as f64,
            p.describe()
        )
    })
}
/// The text-reading models' licence (not LightCraft's): shown before downloading.
pub const TEXT_LICENSE_NAME: &str = "Apache License 2.0 (Baidu, PaddleOCR PP-OCRv6)";
pub const TEXT_LICENSE_URL: &str = "https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx";
/// Download size of the text-reading models.
pub const TEXT_BYTES: u64 = 9_880_512 + 21_159_378 + 150_579;
/// How errors about missing text-reading models start (the UI offers the download on it).
pub const TEXT_NOT_INSTALLED: &str = "The text-reading models are not installed";
/// Folder of the text-reading models inside [`Vision::dir`].
pub const TEXT_DIR: &str = "ocr";
/// The face models' licences (not LightCraft's): shown before downloading.
pub const FACE_LICENSES: [(&str, &str); 2] = [
    ("MIT License (Shiqi Yu, YuNet)", "https://huggingface.co/opencv/face_detection_yunet"),
    ("Apache License 2.0 (BUPT, SFace)", "https://huggingface.co/opencv/face_recognition_sface"),
];
/// Download size of the face models.
pub const FACE_BYTES: u64 = 232_589 + 38_696_353;
/// How errors about missing face models start (the UI offers the download on it).
pub const FACES_NOT_INSTALLED: &str = "The face models are not installed";
/// Folder of the face models inside [`Vision::dir`].
pub const FACES_DIR: &str = "faces";

/// Where an index lives and what it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
struct IndexSpec {
    /// `None`: in memory only (a library that isn't a folder).
    path: Option<PathBuf>,
    model: String,
    dim: usize,
}

/// Where the text index lives and which reader filled it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TextSpec {
    path: Option<PathBuf>,
    engine: String,
}

/// How a worker thread gets the model.
#[derive(Clone)]
struct Provider {
    /// A model the host supplied (tests, other hosts); otherwise SigLIP 2 is loaded from `dir`.
    injected: Option<Arc<dyn Embedder>>,
    dir: Option<PathBuf>,
    /// The folder of the image tower's conversion a native frontend runs, when it does ([`SigLip::set_host_images`]).
    host: Option<PathBuf>,
}

/// The session's models folder and the models turned off there, kept in step by [`Session::sync_host_models`]: for the
/// models a native frontend runs in place of these ones (card #516).
#[derive(Clone, Debug, Default)]
pub struct HostModels {
    pub root: Option<PathBuf>,
    pub disabled: std::collections::BTreeSet<String>,
}

impl HostModels {
    /// The folder of the frontend's model `id`, when a frontend runs models, it is downloaded and it is on.
    pub fn dir(&self, id: &str) -> Option<PathBuf> {
        crate::enhance::host_dir_in(self.root.as_deref(), &self.disabled, id)
    }
}

/// How a worker thread gets the text reader.
#[derive(Clone)]
struct ReaderProvider {
    injected: Option<Arc<dyn TextReader>>,
    dir: Option<PathBuf>,
}

/// Where the face index lives and which models filled it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FaceSpec {
    path: Option<PathBuf>,
    engine: String,
}

/// How a worker thread gets the face models.
#[derive(Clone)]
struct FinderProvider {
    injected: Option<Arc<dyn FaceEngine>>,
    dir: Option<PathBuf>,
    /// The folders of the detector's and the recogniser's conversions a native frontend runs, when it does.
    host: (Option<PathBuf>, Option<PathBuf>),
}

/// What worker threads and the session share.
#[derive(Default)]
struct Shared {
    classifier: Mutex<Option<Arc<dyn Classifier>>>,
    sensitive_ix: Mutex<Option<(Option<PathBuf>, SensitiveIndex)>>,
    /// Photos scored, readable without the scores' lock; bumped with every change of them.
    sensitive_len: AtomicUsize,
    sensitive_rev: AtomicU64,
    sensitive_opened: AtomicBool,
    detector: Mutex<Option<Arc<dyn ObjectEngine>>>,
    /// What the photos show ([`objects`]); bumped with every change of it.
    objects: Mutex<Option<(Option<PathBuf>, ObjectIndex)>>,
    objects_rev: AtomicU64,
    /// The photos' colours (no model: [`colors`]).
    colors: Mutex<Option<(Option<PathBuf>, lightcraft_vision::ColorIndex)>>,
    colors_len: AtomicUsize,
    colors_opened: AtomicBool,
    finder: Mutex<Option<Arc<dyn FaceEngine>>>,
    face_ix: Mutex<Option<(Option<PathBuf>, FaceIndex)>>,
    /// Faces and photos looked at in the face index, readable without its lock.
    face_len: AtomicUsize,
    face_photos: AtomicUsize,
    faces_opened: AtomicBool,
    reader: Mutex<Option<Arc<dyn TextReader>>>,
    text: Mutex<Option<(Option<PathBuf>, TextIndex)>>,
    /// The text index's length, readable without its lock.
    text_len: AtomicUsize,
    text_opened: AtomicBool,
    model: Mutex<Option<Arc<dyn Embedder>>>,
    index: Mutex<Option<(Option<PathBuf>, EmbeddingIndex)>>,
    /// The index's length, readable without its lock.
    indexed: AtomicUsize,
    /// The index has been opened (so `indexed` means something).
    opened: AtomicBool,
    loaded: AtomicBool,
    loading: AtomicBool,
    used: Mutex<Option<Instant>>,
    /// Indexing and searches running now.
    busy: AtomicUsize,
    /// Why indexing waits between photos now ([`Hold`] as a number; 0: it doesn't), from what the front end knows of
    /// the device (`vision.setHelperConditions`).
    held: AtomicU8,
}

/// Why the device's own indexing waits between photos: it is work nobody is waiting for, so it gives way while the
/// device saves power or cools down (card #516) and goes on by itself after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Hold {
    LowPower = 1,
    Hot = 2,
}

impl Hold {
    /// Why indexing should wait under `c`, if it should: Low Power Mode, or a thermal state of serious or worse.
    pub fn of(c: &HelperConditions) -> Option<Hold> {
        if c.low_power {
            Some(Hold::LowPower)
        } else if c.thermal >= 2 {
            Some(Hold::Hot)
        } else {
            None
        }
    }

    pub(crate) fn from_u8(v: u8) -> Option<Hold> {
        [Hold::LowPower, Hold::Hot].into_iter().find(|h| *h as u8 == v)
    }

    /// The indexing row's detail while it waits.
    pub fn detail(self) -> &'static str {
        match self {
            Hold::LowPower => "Paused in Low Power Mode",
            Hold::Hot => "Paused while the device cools down",
        }
    }
}

/// The text reader a native frontend supplies ([`set_host_text_reader`]), if any.
static HOST_READER: RwLock<Option<Arc<dyn TextReader>>> = RwLock::new(None);

/// Have `reader` read the text in this device's photos from now on (`None`: the engine's own reader, PP-OCRv6, which
/// is downloaded). A frontend's reader runs on the system's own models (no download) and keys an index of its own
/// ([`TextReader::engine`]): this device's text index is then its alone, and the server, which keeps the engine's
/// reader's text, takes none of it. The work this device does for its server still reads with the engine's reader.
pub fn set_host_text_reader(reader: Option<Arc<dyn TextReader>>) {
    *HOST_READER.write().unwrap_or_else(PoisonError::into_inner) = reader;
}

impl Vision {
    /// The frontend's text reader, when this session reads with it ([`Vision::use_host_reader`]) and there is one.
    fn host_reader(&self) -> Option<Arc<dyn TextReader>> {
        if !self.use_host_reader {
            return None;
        }
        HOST_READER.read().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// How often a held run looks again whether it may go on (or was stopped).
const HOLD_LOOK: Duration = Duration::from_secs(1);

impl Shared {
    /// Why indexing waits now, if it does.
    fn hold(&self) -> Option<Hold> {
        Hold::from_u8(self.held.load(Ordering::Relaxed))
    }

    /// Waits while indexing is held, until it may go on or `job` is stopped. Between photos, never inside one.
    fn wait_while_held(&self, job: &IndexJob) {
        while self.hold().is_some() && !job.cancel.load(Ordering::Relaxed) {
            std::thread::sleep(HOLD_LOOK);
        }
    }

    fn touch(&self) {
        *self.used.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }
}

/// Decrements a counter when dropped (also when unwinding).
struct Busy(Arc<Shared>);

impl Busy {
    fn new(s: &Arc<Shared>) -> Busy {
        s.busy.fetch_add(1, Ordering::SeqCst);
        Busy(s.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let _ = self.0.busy.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| Some(n.saturating_sub(1)));
    }
}

/// What [`Session::vision_catch_up`] last looked at: when, and the photo count and the ready models (bits, see
/// [`Session::vision_ready_parts`]) it last started a run for.
#[derive(Clone, Copy, Debug, Default)]
struct CatchUp {
    checked: Option<Instant>,
    started: Option<(usize, u8)>,
    /// The ready models at the last look (`None`: not looked yet).
    parts: Option<u8>,
}

/// The faces' bit of [`Session::vision_ready_parts`].
const FACES_PART: u8 = 1 << 2;

/// How often [`Session::vision_catch_up`] looks (it checks the models' files on disk).
const CATCH_UP_EVERY: Duration = Duration::from_secs(5);

/// An indexing run.
#[derive(Debug, Default)]
pub struct IndexJob {
    /// The units of work: each photo described, read, scanned or checked, and each photo whose colours alone are
    /// worked out (those are part of the bar: a phone with no description model works out a whole library's colours
    /// before it reads a word, and a bar that left them out sat at 0 for all of it, HB-331).
    pub total: usize,
    pub done: AtomicUsize,
    pub failed: AtomicUsize,
    /// Of `done`, the photos whose colours alone were worked out (not "indexed" in what the run says at its end).
    pub colored: AtomicUsize,
    /// Set to stop the run after the photo in hand (also by its activity row's ✕).
    pub cancel: Arc<AtomicBool>,
    pub finished: AtomicBool,
    /// The run is working out the colours of the photos it didn't describe (after describing).
    pub coloring: AtomicBool,
    /// The run is reading the text in photos (after describing them).
    pub reading: AtomicBool,
    /// The run is looking for faces in photos (after reading them).
    pub finding: AtomicBool,
    /// The run is checking photos for sensitive content (after looking for faces).
    pub checking: AtomicBool,
    /// The run is looking for things in photos (last).
    pub looking: AtomicBool,
    error: Mutex<Option<String>>,
}

impl IndexJob {
    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// What the run is doing now: `describing`, `coloring`, `reading` (text), `finding` (faces), `checking`
    /// (sensitive content) or `looking` (for things).
    pub fn phase(&self) -> &'static str {
        if self.looking.load(Ordering::Relaxed) {
            "looking"
        } else if self.checking.load(Ordering::Relaxed) {
            "checking"
        } else if self.finding.load(Ordering::Relaxed) {
            "finding"
        } else if self.reading.load(Ordering::Relaxed) {
            "reading"
        } else if self.coloring.load(Ordering::Relaxed) {
            "coloring"
        } else {
            "describing"
        }
    }

    fn fail(&self, e: String) {
        self.error.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(e);
    }

    pub fn json(&self) -> Value {
        json!({
            "total": self.total,
            "done": self.done.load(Ordering::Relaxed),
            "failed": self.failed.load(Ordering::Relaxed),
            "running": !self.finished.load(Ordering::Relaxed),
            "cancelled": self.cancel.load(Ordering::Relaxed),
            "phase": self.phase(),
            "error": self.error(),
        })
    }
}

/// A finished search, on its way from a worker thread to the session.
struct Searched {
    seq: u64,
    query: String,
    hits: Result<Vec<Hit>, String>,
}

/// What [`Session::vision_poll`] did.
#[derive(Debug, Default)]
pub struct VisionPolled {
    /// The view's filter changed (a search finished).
    pub changed: bool,
    /// Errors and notices from background work, for the user.
    pub messages: Vec<String>,
}

/// The search model, its index and the work in flight (`Session::vision`).
pub struct Vision {
    /// Where the model's files live (set by the app; `None`: no model folder).
    pub dir: Option<PathBuf>,
    /// The user's list of download mirrors (one base URL per line), if any.
    pub mirrors_file: Option<PathBuf>,
    /// Run work in the background and apply results in [`Session::vision_poll`] (the desktop
    /// app); otherwise commands wait for their result (CLI, MCP, tests).
    pub background: bool,
    /// The threads a background indexing run may take, for a host on a small machine whose owner is using it at the
    /// same time (a phone, with the app in front): `Some(n)` runs it on `n` threads of its own at a priority below the
    /// default ([`lightcraft_sysmem::utility_thread_priority`]), its photos' decoding and developing and its ONNX
    /// models alike, so it leaves processors free and gives way to everything else. `None` (the default): on the
    /// pools the interactive work uses, as many threads as they have. A run that is waited for is never moved.
    pub index_threads: Option<usize>,
    /// Run those threads (and the models they run) at the lowest priority instead of below the default: on Apple
    /// silicon only the efficiency cores take them. For a host whose owner isn't waiting for the index (a desktop):
    /// an M1 Max did a model's work there for a quarter of the energy, at seventeen times the time (card #516).
    pub index_lowest: bool,
    /// Why this device's background work waits now ([`Hold`] as a number, 0: it doesn't), set with the indexing's own
    /// (`vision.setHelperConditions`): the background preview builds hold on it too ([`crate::cmd::previews::PreviewBuild::hold`]).
    pub(crate) device_hold: Arc<AtomicU8>,
    /// Read the text in photos with a frontend's reader when it supplies one ([`set_host_text_reader`]): the engine
    /// host's sessions. Off (tests, the CLI), the process-wide reader is not looked at.
    pub use_host_reader: bool,
    /// Send this library's search vectors to the server it syncs with, so the server and the
    /// user's other devices needn't compute them again. Off until the user turns it on
    /// (persisted in the library's prefs.json).
    pub share_with_server: bool,
    /// Search on this device only: never ask the sync server to search, even when it can (the
    /// model is downloaded here instead). Off until the user turns it on (persisted in the
    /// library's prefs.json). Ignored on a device that can't run the model.
    pub local_only: bool,
    /// Also read the text in photos and search it. Off until the user turns it on (persisted in
    /// the library's prefs.json): reading is slow and needs its own download.
    pub text: bool,
    /// Find the faces in photos and group them into people. Off until the user turns it on
    /// (persisted in the library's prefs.json): it needs its own download and the user's yes.
    pub faces: bool,
    /// Check photos for sensitive content (nudity and the like). Off until the user turns it on
    /// (persisted in the library's prefs.json): it needs its own download and the user's yes.
    pub sensitive: bool,
    /// Look for everyday things in photos, to filter by them ([`crate::vision::check_rules`]). Off until the user turns
    /// it on (persisted in the library's prefs.json): it needs its own download and the user's yes.
    pub objects: bool,
    /// The work this device does for the sync server it is signed in to, which it claims photos for
    /// (`vision.setHelper`; persisted in the library's prefs.json). Empty: none.
    pub helper_parts: Vec<String>,
    /// Of those, the parts this device holds back for now (`vision.setHelperPaused`; persisted likewise): the server
    /// still leaves them to this device, which claims no photos for them.
    pub helper_paused: Vec<String>,
    /// Of the parts in `helper_parts`, those given back to the server by themselves when the helper finds nothing
    /// left to claim for them (`vision.helperOnce`; persisted likewise).
    pub helper_once: Vec<String>,
    /// How much of this device that work may take (`vision.setHelperUsage`; persisted likewise).
    pub helper_usage: HelperUsage,
    /// Where people are found, when the person chose (`faces.setPlace`; persisted likewise; [`crate::people_place`]).
    pub(crate) people_place: Option<crate::people_place::PeoplePlace>,
    /// What the sync server last said of finding this user's people (persisted likewise).
    pub(crate) server_people: Option<crate::people_place::ServerPeople>,
    /// What the front end last said of the device, for the `auto` usage (`vision.setHelperConditions`; not kept).
    pub helper_conditions: HelperConditions,
    /// This device runs none of the models even if this build could (a thin client; tests of one):
    /// it searches and lists people through the sync server.
    #[doc(hidden)]
    pub thin: bool,
    /// Why this device can't run the search model though the build has it ([`search_unfit`] of the session's device,
    /// kept by `Session::set_device` and `Session::set_app_memory`): it searches through the sync server instead.
    pub(crate) unfit: Option<String>,
    /// Long edge of the renderings text and faces are read from ([`TEXT_EDGE`]; smaller in tests).
    #[doc(hidden)]
    pub text_edge: usize,
    injected: Option<Arc<dyn Embedder>>,
    injected_reader: Option<Arc<dyn TextReader>>,
    injected_finder: Option<Arc<dyn FaceEngine>>,
    injected_classifier: Option<Arc<dyn Classifier>>,
    injected_objects: Option<Arc<dyn ObjectEngine>>,
    #[cfg(not(target_arch = "wasm32"))]
    helper: Option<Arc<HelperJob>>,
    #[cfg(not(target_arch = "wasm32"))]
    helper_error: Option<String>,
    #[cfg(not(target_arch = "wasm32"))]
    helper_retry: Option<Instant>,
    /// The running helper was ended because what it does changed: the next one starts at once, not after a retry's wait.
    #[cfg(not(target_arch = "wasm32"))]
    helper_changed: bool,
    /// The possibly sensitive photos, best first, and what they were worked out from.
    sensitive_list: Option<(sensitive::ListKey, Arc<Vec<(PhotoId, f32)>>, Arc<HashSet<PhotoId>>)>,
    /// What the person decided about single photos, by content hash: `true` marked sensitive, `false` marked not
    /// (`photo.markSensitive`, `photo.unmarkSensitive`). It wins over the model's score; saved and synced.
    pub(crate) sensitive_marks: std::collections::BTreeMap<String, bool>,
    /// Bumped when [`Vision::sensitive_marks`] change (part of the list's cache key).
    pub(crate) sensitive_marks_rev: u64,
    /// What the library's photos show, as last worked out.
    things: objects::Things,
    people: people::Cache,
    remote: server::Remote,
    shared: Arc<Shared>,
    job: Option<Arc<IndexJob>>,
    job_reported: bool,
    /// The activity row of a run in the background, held while it runs ([`Session::vision_poll`] ends it).
    index_task: Option<crate::activity::TaskGuard>,
    /// The last run was over every photo, not over some or those with pixels here ([`Session::vision_resume_index`]).
    index_all: bool,
    /// A run is to start as soon as none is going: the paused work was resumed (`true`: over every photo).
    resume: Option<bool>,
    /// What [`Session::vision_catch_up`] last looked at and started a run for.
    catch_up: CatchUp,
    search_seq: u64,
    searching: Arc<AtomicUsize>,
    results: (Sender<Searched>, Receiver<Searched>),
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    opening: Arc<AtomicBool>,
    /// When [`Session::vision_poll`] last looked for an index to open in the background (its model and files on disk).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    open_checked: Option<Instant>,
    messages: Vec<String>,
    #[cfg(feature = "vision")]
    download: crate::download::Downloader,
    #[cfg(feature = "vision")]
    text_download: crate::download::Downloader,
    #[cfg(feature = "vision")]
    faces_download: crate::download::Downloader,
    #[cfg(feature = "vision")]
    sensitive_download: crate::download::Downloader,
    /// The GPU weights' own download.
    #[cfg(feature = "vision")]
    sensitive_gpu_download: crate::download::Downloader,
    /// The large classifier's download.
    #[cfg(feature = "vision")]
    sensitive_large_download: crate::download::Downloader,
    /// The large classifier's GPU weights' download.
    #[cfg(feature = "vision")]
    sensitive_large_gpu_download: crate::download::Downloader,
    /// The download of the detector that finds things.
    #[cfg(feature = "vision")]
    objects_download: crate::download::Downloader,
    /// Which weights check photos: `auto` (the GPU's when there are any and a GPU), `cpu` or `gpu` (saved with the library).
    pub sensitive_backend: String,
    /// Which model checks photos: `auto` (the large one when it is downloaded), `compact` or `large`.
    pub sensitive_model: String,
    /// What runs in place of these models when a native frontend runs them.
    pub host_models: HostModels,
}

impl Default for Vision {
    fn default() -> Self {
        Vision {
            dir: None,
            mirrors_file: None,
            background: false,
            share_with_server: false,
            local_only: false,
            text: false,
            faces: false,
            sensitive: false,
            objects: false,
            helper_parts: Vec::new(),
            helper_paused: Vec::new(),
            helper_once: Vec::new(),
            index_threads: None,
            index_lowest: false,
            device_hold: Arc::default(),
            use_host_reader: false,
            helper_usage: HelperUsage::Auto,
            people_place: None,
            server_people: None,
            helper_conditions: HelperConditions::default(),
            thin: false,
            unfit: None,
            text_edge: TEXT_EDGE,
            host_models: HostModels::default(),
            injected: None,
            injected_reader: None,
            injected_finder: None,
            injected_classifier: None,
            injected_objects: None,
            #[cfg(not(target_arch = "wasm32"))]
            helper: None,
            #[cfg(not(target_arch = "wasm32"))]
            helper_error: None,
            #[cfg(not(target_arch = "wasm32"))]
            helper_retry: None,
            #[cfg(not(target_arch = "wasm32"))]
            helper_changed: false,
            sensitive_list: None,
            sensitive_marks: std::collections::BTreeMap::new(),
            sensitive_marks_rev: 0,
            things: objects::Things::default(),
            people: people::Cache::default(),
            remote: server::Remote::default(),
            shared: Arc::new(Shared::default()),
            job: None,
            job_reported: true,
            index_task: None,
            index_all: false,
            resume: None,
            catch_up: CatchUp::default(),
            search_seq: 0,
            searching: Arc::new(AtomicUsize::new(0)),
            results: mpsc::channel(),
            opening: Arc::new(AtomicBool::new(false)),
            open_checked: None,
            messages: Vec::new(),
            #[cfg(feature = "vision")]
            download: crate::download::Downloader::default(),
            #[cfg(feature = "vision")]
            text_download: crate::download::Downloader::default(),
            #[cfg(feature = "vision")]
            faces_download: crate::download::Downloader::default(),
            #[cfg(feature = "vision")]
            sensitive_download: crate::download::Downloader::default(),
            #[cfg(feature = "vision")]
            sensitive_gpu_download: crate::download::Downloader::default(),
            #[cfg(feature = "vision")]
            sensitive_large_download: crate::download::Downloader::default(),
            #[cfg(feature = "vision")]
            sensitive_large_gpu_download: crate::download::Downloader::default(),
            #[cfg(feature = "vision")]
            objects_download: crate::download::Downloader::default(),
            sensitive_backend: "auto".to_string(),
            sensitive_model: "auto".to_string(),
        }
    }
}

impl Vision {
    /// The search state for a device with profile `p` (a phone that may use too little can't run the model).
    pub fn for_device(p: &crate::hardware::DeviceProfile) -> Vision {
        Vision { unfit: search_unfit(p), ..Vision::default() }
    }

    /// Whether this device can run the search model (this build has it and the device has the memory, or a host
    /// supplied one).
    pub fn local_available(&self) -> bool {
        (cfg!(feature = "vision") && !self.thin && self.unfit.is_none()) || self.injected.is_some()
    }

    /// Why this device can't run the search model though the build has it (too little memory), if so.
    pub fn unfit(&self) -> Option<&str> {
        self.unfit.as_deref().filter(|_| cfg!(feature = "vision") && !self.thin && self.injected.is_none())
    }

    /// Whether searching by description is possible here: with the model on this device, or
    /// through the server the library syncs with (which says so when asked).
    pub fn available(&self) -> bool {
        self.local_available() || self.remote.supported()
    }

    /// Takes `status` as what the sync server said about its search, as if it had just answered
    /// (tests of a UI that has no server to ask).
    #[doc(hidden)]
    pub fn set_server_status(&mut self, status: Option<Value>) {
        self.remote.set_status(status);
    }

    /// The sync server can search now (its model is installed).
    pub fn server_ready(&self) -> bool {
        self.remote.ready()
    }

    /// Searches go to the sync server: it can search, and this device wasn't set to search on its
    /// own (a device that can't run the model has no choice).
    pub fn use_server(&self) -> bool {
        self.remote.ready() && !(self.local_only && self.local_available())
    }

    /// The sync server said its search is off or not installed yet: `(turned off by an admin,
    /// being installed now)`. `None` when it can search, or isn't known to support it.
    pub fn server_waiting(&self) -> Option<(bool, bool)> {
        if !self.remote.supported() || self.remote.ready() {
            return None;
        }
        let s = self.remote.status.as_ref()?;
        // (older servers say nothing of either: not turned off, not installing)
        Some((s["enabled"].as_bool() == Some(false), s["installing"].as_bool() == Some(true)))
    }

    /// What the sync server last said about its search: `{available, installed, indexed, total, …}`.
    pub fn server_status(&self) -> Option<&Value> {
        self.remote.status.as_ref()
    }

    /// The local vectors are being sent to the server.
    pub fn sharing(&self) -> bool {
        self.remote.share.running
    }

    /// Why the last send of the local vectors failed.
    pub fn share_error(&self) -> Option<&str> {
        self.remote.share.error.as_deref()
    }

    /// Use `model` instead of loading SigLIP 2 from the model folder (tests, other hosts).
    pub fn set_embedder(&mut self, model: Arc<dyn Embedder>) {
        self.injected = Some(model);
    }

    /// Whether the model's files are in place.
    pub fn installed(&self) -> bool {
        #[cfg(feature = "vision")]
        let on_disk = || self.dir.as_ref().is_some_and(|dir| lightcraft_vision::siglip::is_model_dir(dir));
        #[cfg(not(feature = "vision"))]
        let on_disk = || false;
        self.injected.is_some() || on_disk()
    }

    /// Whether the model is in memory (it is unloaded after a while without use).
    pub fn loaded(&self) -> bool {
        self.injected.is_some() || self.shared.loaded.load(Ordering::SeqCst)
    }

    /// Photos in the index (0 until it has been opened).
    pub fn indexed(&self) -> usize {
        self.shared.indexed.load(Ordering::Relaxed)
    }

    /// Whether indexing or a search is running.
    pub fn busy(&self) -> bool {
        self.shared.busy.load(Ordering::SeqCst) > 0
    }

    /// Whether indexing waits now (this device is in Low Power Mode or hot, `vision.setHelperConditions`): a run that is
    /// going does nothing until that ends, so nothing in it needs looking at often.
    pub fn held(&self) -> bool {
        self.shared.hold().is_some()
    }

    /// Whether a search is running.
    pub fn searching(&self) -> bool {
        self.searching.load(Ordering::SeqCst) > 0 || self.remote.pending_seq.is_some()
    }

    /// The indexing run in progress or the last one.
    pub fn job(&self) -> Option<&Arc<IndexJob>> {
        self.job.as_ref()
    }

    /// The library these indexes were made for is gone, or emptied for another account: what the
    /// index, the text and the faces hold for its photos, the run indexing them, the people made of
    /// its faces and what was sent to the server are forgotten. The loaded models stay, and so do the
    /// files in the library's `search/` folder (keyed by content, they only save indexing again). The
    /// slots are told apart by path, which an emptied library keeps, so this is what drops them.
    pub fn forget_library(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
        self.job_reported = true;
        self.index_task = None;
        self.catch_up = CatchUp::default();
        // (a search still out for the old library is told apart by this number, and dropped)
        self.search_seq += 1;
        self.people = people::Cache::default();
        let rev = self.remote.people_rev;
        self.remote = server::Remote::default();
        self.remote.people_rev = rev.wrapping_add(1);
        let s = &self.shared;
        *s.index.lock().unwrap_or_else(PoisonError::into_inner) = None;
        s.indexed.store(0, Ordering::Relaxed);
        s.opened.store(false, Ordering::Relaxed);
        *s.text.lock().unwrap_or_else(PoisonError::into_inner) = None;
        s.text_len.store(0, Ordering::Relaxed);
        s.text_opened.store(false, Ordering::Relaxed);
        *s.face_ix.lock().unwrap_or_else(PoisonError::into_inner) = None;
        s.face_len.store(0, Ordering::Relaxed);
        s.face_photos.store(0, Ordering::Relaxed);
        s.faces_opened.store(false, Ordering::Relaxed);
        *s.sensitive_ix.lock().unwrap_or_else(PoisonError::into_inner) = None;
        s.sensitive_len.store(0, Ordering::Relaxed);
        s.sensitive_rev.fetch_add(1, Ordering::Relaxed);
        s.sensitive_opened.store(false, Ordering::Relaxed);
        *s.colors.lock().unwrap_or_else(PoisonError::into_inner) = None;
        s.colors_len.store(0, Ordering::Relaxed);
        s.colors_opened.store(false, Ordering::Relaxed);
        self.sensitive_list = None;
        *s.objects.lock().unwrap_or_else(PoisonError::into_inner) = None;
        s.objects_rev.fetch_add(1, Ordering::Relaxed);
        self.things = objects::Things::default();
    }

    /// Notices from background work, for the user (taken: each is returned once).
    pub fn take_messages(&mut self) -> Vec<String> {
        std::mem::take(&mut self.messages)
    }

    /// The model download's state.
    pub fn download_status(&self) -> Value {
        #[cfg(feature = "vision")]
        {
            let s = self.download.status();
            serde_json::to_value(s).unwrap_or_default()
        }
        #[cfg(not(feature = "vision"))]
        json!({"running": false, "done": 0, "total": 0, "file": "", "error": null, "cancelled": false, "finished": false})
    }

    /// Where the model is downloaded from, in order (the user's mirrors first).
    pub fn mirrors(&self) -> Vec<String> {
        #[cfg(feature = "vision")]
        {
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            lightcraft_vision::models::mirrors(env.as_deref(), self.mirrors_file.as_deref())
        }
        #[cfg(not(feature = "vision"))]
        Vec::new()
    }

    /// Start downloading the model on a background thread. `Ok(false)` when it is installed or
    /// downloading already.
    pub fn start_download(&self, activity: &crate::activity::Activity) -> Result<bool, String> {
        if !self.local_available() {
            return Err(self.unfit().unwrap_or("natural-language search is not available in this build").to_string());
        }
        if self.installed() {
            return Ok(false);
        }
        #[cfg(feature = "vision")]
        {
            let dir = self.dir.clone().ok_or("no folder is set for the search model")?;
            let mirrors = self.mirrors();
            if mirrors.is_empty() {
                return Err(format!(
                    "no download location is configured for the search model in this build (set {}, or put the files in {})",
                    lightcraft_vision::models::MIRRORS_ENV,
                    dir.display()
                ));
            }
            self.download.start(
                "search",
                lightcraft_vision::models::SIGLIP_FILES,
                mirrors,
                dir,
                lightcraft_vision::models::Options::default(),
                activity,
                "SigLIP 2",
            )
        }
        #[cfg(not(feature = "vision"))]
        {
            let _ = activity;
            Ok(false)
        }
    }

    /// Stop a running download (its partial files stay, to resume). False when none runs.
    pub fn cancel_download(&self) -> bool {
        #[cfg(feature = "vision")]
        return self.download.cancel();
        #[cfg(not(feature = "vision"))]
        false
    }

    /// Use `reader` instead of loading the text-reading models from the model folder (tests,
    /// other hosts).
    pub fn set_text_reader(&mut self, reader: Arc<dyn TextReader>) {
        self.injected_reader = Some(reader);
    }

    /// Where the text-reading models live (inside the model folder).
    pub fn text_dir(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(TEXT_DIR))
    }

    /// Whether this device can read the text in photos (this build has the readers, or a host
    /// supplied one).
    pub fn text_available(&self) -> bool {
        (cfg!(feature = "vision") && !self.thin) || self.injected_reader.is_some() || self.host_reader().is_some()
    }

    /// Whether the text-reading models' files are in place (a reader a host supplied needs none).
    pub fn text_installed(&self) -> bool {
        self.injected_reader.is_some() || self.host_reader().is_some() || self.engine_text_installed()
    }

    /// Whether the engine's own text-reading models' files are in place (a host's reader aside: the work for a server
    /// reads with them).
    fn engine_text_installed(&self) -> bool {
        #[cfg(feature = "vision")]
        if let Some(dir) = self.text_dir() {
            return lightcraft_vision::ocr::is_model_dir(&dir);
        }
        false
    }

    /// Text in photos is wanted (the user's choice) and this device can read it.
    pub fn text_ready(&self) -> bool {
        self.text && self.text_installed()
    }

    /// Photos whose text has been read (0 until the text index has been opened).
    pub fn text_indexed(&self) -> usize {
        self.shared.text_len.load(Ordering::Relaxed)
    }

    /// The text-reading models' download state.
    pub fn text_download_status(&self) -> Value {
        #[cfg(feature = "vision")]
        {
            let s = self.text_download.status();
            serde_json::to_value(s).unwrap_or_default()
        }
        #[cfg(not(feature = "vision"))]
        json!({"running": false, "done": 0, "total": 0, "file": "", "error": null, "cancelled": false, "finished": false})
    }

    /// Start downloading the text-reading models on a background thread. `Ok(false)` when they
    /// are installed or downloading already.
    pub fn start_text_download(&self, activity: &crate::activity::Activity) -> Result<bool, String> {
        if !self.text_available() {
            return Err("reading the text in photos is not available in this build".into());
        }
        // (the engine's own models, also while a host's reader reads this device's photos: the work for a server needs them)
        if self.injected_reader.is_some() || self.engine_text_installed() {
            return Ok(false);
        }
        #[cfg(feature = "vision")]
        {
            let dir = self.text_dir().ok_or("no folder is set for the search models")?;
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            let parts = lightcraft_vision::models::ocr_downloads(&dir, env.as_deref(), self.mirrors_file.as_deref());
            self.text_download.start_parts("text", parts, lightcraft_vision::models::Options::default(), activity, "PP-OCRv6 small")
        }
        #[cfg(not(feature = "vision"))]
        {
            let _ = activity;
            Ok(false)
        }
    }

    /// Stop a running text-model download (its partial files stay, to resume). False when none runs.
    pub fn cancel_text_download(&self) -> bool {
        #[cfg(feature = "vision")]
        return self.text_download.cancel();
        #[cfg(not(feature = "vision"))]
        false
    }

    /// What reads the text of this device's photos and how to reach it from a worker thread, with the engine's id, or
    /// why it can't be: a host's reader ([`set_host_text_reader`]) when there is one, else the engine's own.
    fn reader_provider(&self) -> Result<(ReaderProvider, String), String> {
        if self.injected_reader.is_none()
            && let Some(r) = self.host_reader()
        {
            let engine = r.engine().to_string();
            return Ok((ReaderProvider { injected: Some(r), dir: None }, engine));
        }
        self.engine_reader_provider()
    }

    /// The name of what reads the text now, for the indexing row.
    fn reader_label(&self) -> String {
        match self.injected_reader.clone().or_else(|| self.host_reader()) {
            Some(r) => r.label().to_string(),
            None => "PP-OCRv6".into(),
        }
    }

    /// [`Vision::reader_provider`] without a host's reader: the engine's own (or a test's), whose text the server
    /// keeps, for the work this device does for its server.
    fn engine_reader_provider(&self) -> Result<(ReaderProvider, String), String> {
        if let Some(r) = &self.injected_reader {
            return Ok((ReaderProvider { injected: Some(r.clone()), dir: None }, r.engine().to_string()));
        }
        #[cfg(feature = "vision")]
        {
            if !self.engine_text_installed() {
                let d = self.text_download_status();
                if d["running"].as_bool() == Some(true) {
                    return Err(format!("{TEXT_NOT_INSTALLED} yet: they are downloading."));
                }
                return Err(format!(
                    "{TEXT_NOT_INSTALLED}. Download them (about {:.0} MB, {TEXT_LICENSE_NAME}) with `vision.text.download {{\"acknowledged\": true}}`.",
                    TEXT_BYTES as f64 / 1e6
                ));
            }
            Ok((ReaderProvider { injected: None, dir: self.text_dir() }, lightcraft_vision::ocr::ENGINE.to_string()))
        }
        #[cfg(not(feature = "vision"))]
        Err("reading the text in photos is not available in this build".into())
    }

    /// Use `finder` instead of loading the face models from the model folder (tests, other hosts).
    pub fn set_face_finder(&mut self, finder: Arc<dyn FaceEngine>) {
        self.injected_finder = Some(finder);
    }

    /// Where the face models live (inside the model folder).
    pub fn faces_dir(&self) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(FACES_DIR))
    }

    /// Whether this device can find faces (this build has the models' code, or a host supplied a
    /// finder).
    pub fn faces_available(&self) -> bool {
        (cfg!(feature = "vision") && !self.thin) || self.injected_finder.is_some()
    }

    /// Whether the face models' files are in place.
    pub fn faces_installed(&self) -> bool {
        #[cfg(feature = "vision")]
        let on_disk = || self.faces_dir().is_some_and(|dir| lightcraft_vision::faces::model::is_model_dir(&dir));
        #[cfg(not(feature = "vision"))]
        let on_disk = || false;
        self.injected_finder.is_some() || on_disk()
    }

    /// Finding people is wanted (the user's choice) and this device can do it.
    pub fn faces_ready(&self) -> bool {
        self.faces && self.faces_installed()
    }

    /// The sync server finds the faces in this user's photos (so it can list the people).
    pub fn server_faces(&self) -> bool {
        self.remote.faces_enabled()
    }

    /// Whether the sync server answered when it was last asked what it can do (`None`: not asked yet).
    pub(crate) fn server_answers(&self) -> Option<bool> {
        self.remote.answers()
    }

    /// Changes whenever the people the server listed change (a view's cache key).
    pub fn people_rev(&self) -> u64 {
        self.remote.people_rev
    }

    /// Changes whenever the people found in the photos may have: the server listed others, or this device's finder added
    /// faces. Neither is a catalog change, so a frontend that only sees the host's state reads the people again by this.
    pub fn found_people_rev(&self) -> u64 {
        (self.remote.people_rev << 32).wrapping_add(self.faces_found() as u64)
    }

    /// Faces in the index (0 until it has been opened).
    pub fn faces_found(&self) -> usize {
        self.shared.face_len.load(Ordering::Relaxed)
    }

    /// Photos looked at for faces (0 until the index has been opened).
    pub fn faces_scanned(&self) -> usize {
        self.shared.face_photos.load(Ordering::Relaxed)
    }

    /// The face models' download state.
    pub fn faces_download_status(&self) -> Value {
        #[cfg(feature = "vision")]
        {
            let s = self.faces_download.status();
            serde_json::to_value(s).unwrap_or_default()
        }
        #[cfg(not(feature = "vision"))]
        json!({"running": false, "done": 0, "total": 0, "file": "", "error": null, "cancelled": false, "finished": false})
    }

    /// Start downloading the face models on a background thread. `Ok(false)` when they are
    /// installed or downloading already.
    pub fn start_faces_download(&self, activity: &crate::activity::Activity) -> Result<bool, String> {
        if !self.faces_available() {
            return Err("finding people in photos is not available in this build".into());
        }
        if self.faces_installed() {
            return Ok(false);
        }
        #[cfg(feature = "vision")]
        {
            let dir = self.faces_dir().ok_or("no folder is set for the search models")?;
            let env = std::env::var(lightcraft_vision::models::MIRRORS_ENV).ok();
            let parts = lightcraft_vision::models::face_downloads(&dir, env.as_deref(), self.mirrors_file.as_deref());
            self.faces_download.start_parts("faces", parts, lightcraft_vision::models::Options::default(), activity, "YuNet + SFace")
        }
        #[cfg(not(feature = "vision"))]
        {
            let _ = activity;
            Ok(false)
        }
    }

    /// Stop a running face-model download (its partial files stay, to resume). False when none runs.
    pub fn cancel_faces_download(&self) -> bool {
        #[cfg(feature = "vision")]
        return self.faces_download.cancel();
        #[cfg(not(feature = "vision"))]
        false
    }

    /// What finds faces and how to reach it from a worker thread, with the engine's id, or why it
    /// can't be.
    fn finder_provider(&self) -> Result<(FinderProvider, String), String> {
        if let Some(f) = &self.injected_finder {
            return Ok((FinderProvider { injected: Some(f.clone()), dir: None, host: (None, None) }, f.engine().to_string()));
        }
        #[cfg(feature = "vision")]
        {
            if !self.faces_installed() {
                if self.faces_download_status()["running"].as_bool() == Some(true) {
                    return Err(format!("{FACES_NOT_INSTALLED} yet: they are downloading."));
                }
                return Err(format!(
                    "{FACES_NOT_INSTALLED}. Download them (about {:.0} MB, MIT and Apache 2.0 licences) with `vision.faces.download {{\"acknowledged\": true}}`.",
                    FACE_BYTES as f64 / 1e6
                ));
            }
            // (the frontend's twins only of the files they were converted from: the pinned downloads, known by their size)
            let pinned = self.faces_dir().is_some_and(|d| {
                lightcraft_vision::models::FACE_PARTS
                    .iter()
                    .flat_map(|p| p.files)
                    .all(|f| std::fs::metadata(d.join(f.name)).is_ok_and(|m| Some(m.len()) == f.size))
            });
            let host = if pinned {
                (self.host_models.dir(lightcraft_vision::faces::HOST_DETECTOR), self.host_models.dir(lightcraft_vision::faces::HOST_RECOGNISER))
            } else {
                (None, None)
            };
            Ok((FinderProvider { injected: None, dir: self.faces_dir(), host }, lightcraft_vision::faces::ENGINE.to_string()))
        }
        #[cfg(not(feature = "vision"))]
        Err("finding people in photos is not available in this build".into())
    }

    /// The local model's id and vector length, installed or not (what an index on disk was made with).
    fn spec_only(&self) -> Result<(String, usize), String> {
        if let Some(m) = &self.injected {
            return Ok((m.model_id().to_string(), m.dim()));
        }
        #[cfg(feature = "vision")]
        return Ok((lightcraft_vision::siglip::MODEL_ID.to_string(), lightcraft_vision::siglip::DIM));
        #[cfg(not(feature = "vision"))]
        Err("this device has no search data to send".into())
    }

    /// What the model is and how to reach it from a worker thread, or why it can't be.
    fn provider(&self) -> Result<(Provider, String, usize), String> {
        if let Some(m) = &self.injected {
            return Ok((Provider { injected: Some(m.clone()), dir: None, host: None }, m.model_id().to_string(), m.dim()));
        }
        #[cfg(feature = "vision")]
        {
            // (a model put in place by hand on a phone that can't hold it is never loaded)
            if let Some(why) = &self.unfit {
                return Err(why.clone());
            }
            if !self.installed() {
                return Err(self.not_installed());
            }
            // (the photos described by the frontend's image tower when it is here: the same vectors, card #516)
            let host = self.host_models.dir(lightcraft_vision::siglip::HOST_ID);
            Ok((
                Provider { injected: None, dir: self.dir.clone(), host },
                lightcraft_vision::siglip::MODEL_ID.to_string(),
                lightcraft_vision::siglip::DIM,
            ))
        }
        #[cfg(not(feature = "vision"))]
        Err("natural-language search is not available in this build".into())
    }

    /// The error for a missing model: what it is and how to get it.
    #[cfg(feature = "vision")]
    fn not_installed(&self) -> String {
        let d = self.download_status();
        if d.get("running").and_then(Value::as_bool) == Some(true) {
            let (done, total) = (d["done"].as_u64().unwrap_or(0), d["total"].as_u64().unwrap_or(0));
            return format!("{NOT_INSTALLED} yet: it is downloading ({} %).", done.saturating_mul(100).checked_div(total).unwrap_or(0));
        }
        let place = self.dir.as_ref().map(|d| format!(" or put model.safetensors and tokenizer.json in {}", d.display())).unwrap_or_default();
        format!(
            "{NOT_INSTALLED}. Download it (about {:.1} GB, {LICENSE_NAME}) when LightCraft offers it, with `vision.model.download {{\"acknowledged\": true}}`{place}.",
            MODEL_BYTES as f64 / 1e9
        )
    }
}

/// How long the models have gone unused.
fn idle_for(shared: &Shared) -> Duration {
    shared.used.try_lock().ok().and_then(|u| u.map(|t| t.elapsed())).unwrap_or_default()
}

/// The model, loading it first if needed (seconds; the model lock is held meanwhile, so
/// concurrent requests wait for the one load).
fn acquire(shared: &Shared, provider: &Provider) -> Result<Arc<dyn Embedder>, String> {
    if let Some(m) = &provider.injected {
        shared.touch();
        return Ok(m.clone());
    }
    let mut slot = shared.model.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(m) = slot.as_ref() {
        // (the frontend's image tower may have come since the model was loaded, for a search)
        m.set_host_images(provider.host.clone());
        shared.touch();
        return Ok(m.clone());
    }
    shared.loading.store(true, Ordering::SeqCst);
    let loaded = load_model(provider.dir.as_deref());
    shared.loading.store(false, Ordering::SeqCst);
    let m = loaded?;
    m.set_host_images(provider.host.clone());
    *slot = Some(m.clone());
    shared.loaded.store(true, Ordering::SeqCst);
    shared.touch();
    Ok(m)
}

fn load_model(dir: Option<&std::path::Path>) -> Result<Arc<dyn Embedder>, String> {
    #[cfg(feature = "vision")]
    {
        let dir = dir.ok_or("no folder is set for the search model")?;
        let model = guard::catch("loading the search model", || lightcraft_vision::siglip::SigLip::load(dir))?.map_err(|e| e.to_string())?;
        Ok(Arc::new(model))
    }
    #[cfg(not(feature = "vision"))]
    {
        let _ = dir;
        Err("natural-language search is not available in this build".into())
    }
}

/// Opens the index at `spec`. A file written for another model or layout, or damaged, is derived
/// data: it is deleted and started over.
fn open_index(spec: &IndexSpec) -> Result<EmbeddingIndex, String> {
    use lightcraft_vision::Error;
    let Some(path) = &spec.path else { return EmbeddingIndex::in_memory(&spec.model, spec.dim).map_err(|e| e.to_string()) };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("can't create {}: {e}", parent.display()))?;
    }
    match EmbeddingIndex::open(path, &spec.model, spec.dim) {
        Ok(ix) => Ok(ix),
        Err(Error::Mismatch { .. } | Error::Format(_)) => {
            log::info!("search index {} is for another model or damaged: starting over", path.display());
            let _ = std::fs::remove_file(path);
            EmbeddingIndex::open(path, &spec.model, spec.dim).map_err(|e| e.to_string())
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Runs `f` on the index at `spec`, opening it first (or again, when it is another one).
fn with_index<R>(shared: &Shared, spec: &IndexSpec, f: impl FnOnce(&mut EmbeddingIndex) -> R) -> Result<R, String> {
    let mut slot = shared.index.lock().unwrap_or_else(PoisonError::into_inner);
    let stale = slot.as_ref().is_none_or(|(p, ix)| *p != spec.path || ix.model() != spec.model || ix.dim() != spec.dim);
    if stale {
        let ix = open_index(spec)?;
        *slot = Some((spec.path.clone(), ix));
    }
    let (_, ix) = slot.as_mut().ok_or("the search index is unavailable")?;
    let r = f(ix);
    shared.indexed.store(ix.len(), Ordering::Relaxed);
    shared.opened.store(true, Ordering::Relaxed);
    Ok(r)
}

/// The text reader, loading it first if needed (like [`acquire`]).
fn acquire_reader(shared: &Shared, provider: &ReaderProvider) -> Result<Arc<dyn TextReader>, String> {
    if let Some(r) = &provider.injected {
        shared.touch();
        return Ok(r.clone());
    }
    let mut slot = shared.reader.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(r) = slot.as_ref() {
        shared.touch();
        return Ok(r.clone());
    }
    shared.loading.store(true, Ordering::SeqCst);
    let loaded = load_reader(provider.dir.as_deref());
    shared.loading.store(false, Ordering::SeqCst);
    let r = loaded?;
    *slot = Some(r.clone());
    shared.loaded.store(true, Ordering::SeqCst);
    shared.touch();
    Ok(r)
}

fn load_reader(dir: Option<&std::path::Path>) -> Result<Arc<dyn TextReader>, String> {
    #[cfg(feature = "vision")]
    {
        let dir = dir.ok_or("no folder is set for the search models")?;
        let ocr = guard::catch("loading the text reader", || lightcraft_vision::ocr::Ocr::load(dir))?.map_err(|e| e.to_string())?;
        Ok(Arc::new(ocr))
    }
    #[cfg(not(feature = "vision"))]
    {
        let _ = dir;
        Err("reading the text in photos is not available in this build".into())
    }
}

/// Opens the text index at `spec` (another reader's, or damaged, is derived data: started over).
fn open_text_index(spec: &TextSpec) -> Result<TextIndex, String> {
    use lightcraft_vision::Error;
    let Some(path) = &spec.path else { return TextIndex::in_memory(&spec.engine).map_err(|e| e.to_string()) };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("can't create {}: {e}", parent.display()))?;
    }
    match TextIndex::open(path, &spec.engine) {
        Ok(ix) => Ok(ix),
        Err(Error::Mismatch { .. } | Error::Format(_)) => {
            log::info!("text index {} is for another reader or damaged: starting over", path.display());
            let _ = std::fs::remove_file(path);
            TextIndex::open(path, &spec.engine).map_err(|e| e.to_string())
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Runs `f` on the text index at `spec`, opening it first (or again, when it is another one).
fn with_text<R>(shared: &Shared, spec: &TextSpec, f: impl FnOnce(&mut TextIndex) -> R) -> Result<R, String> {
    let mut slot = shared.text.lock().unwrap_or_else(PoisonError::into_inner);
    let stale = slot.as_ref().is_none_or(|(p, ix)| *p != spec.path || ix.engine() != spec.engine);
    if stale {
        let ix = open_text_index(spec)?;
        *slot = Some((spec.path.clone(), ix));
    }
    let (_, ix) = slot.as_mut().ok_or("the text index is unavailable")?;
    let r = f(ix);
    shared.text_len.store(ix.len(), Ordering::Relaxed);
    shared.text_opened.store(true, Ordering::Relaxed);
    Ok(r)
}

/// The face finder, loading it first if needed (like [`acquire`]).
fn acquire_finder(shared: &Shared, provider: &FinderProvider) -> Result<Arc<dyn FaceEngine>, String> {
    if let Some(f) = &provider.injected {
        shared.touch();
        return Ok(f.clone());
    }
    let mut slot = shared.finder.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(f) = slot.as_ref() {
        shared.touch();
        return Ok(f.clone());
    }
    shared.loading.store(true, Ordering::SeqCst);
    let loaded = load_finder(provider.dir.as_deref(), provider.host.clone());
    shared.loading.store(false, Ordering::SeqCst);
    let f = loaded?;
    *slot = Some(f.clone());
    shared.loaded.store(true, Ordering::SeqCst);
    shared.touch();
    Ok(f)
}

fn load_finder(dir: Option<&std::path::Path>, host: (Option<PathBuf>, Option<PathBuf>)) -> Result<Arc<dyn FaceEngine>, String> {
    #[cfg(feature = "vision")]
    {
        let dir = dir.ok_or("no folder is set for the search models")?;
        let faces = guard::catch("loading the face models", || lightcraft_vision::faces::model::Faces::load(dir))?.map_err(|e| e.to_string())?;
        Ok(Arc::new(faces.with_host(host.0, host.1)))
    }
    #[cfg(not(feature = "vision"))]
    {
        let _ = (dir, host);
        Err("finding people in photos is not available in this build".into())
    }
}

/// Opens the face index at `spec` (another pair of models', or damaged, is derived data: started over).
fn open_face_index(spec: &FaceSpec) -> Result<FaceIndex, String> {
    use lightcraft_vision::Error;
    let Some(path) = &spec.path else { return Ok(FaceIndex::in_memory()) };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("can't create {}: {e}", parent.display()))?;
    }
    match FaceIndex::open(path) {
        Ok(ix) => Ok(ix),
        Err(Error::Mismatch { .. } | Error::Format(_)) => {
            log::info!("face index {} is for other models or damaged: starting over", path.display());
            let _ = std::fs::remove_file(path);
            FaceIndex::open(path).map_err(|e| e.to_string())
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Runs `f` on the face index at `spec`, opening it first (or again, when it is another one).
fn with_faces<R>(shared: &Shared, spec: &FaceSpec, f: impl FnOnce(&mut FaceIndex) -> R) -> Result<R, String> {
    let mut slot = shared.face_ix.lock().unwrap_or_else(PoisonError::into_inner);
    if slot.as_ref().is_none_or(|(p, _)| *p != spec.path) {
        let ix = open_face_index(spec)?;
        *slot = Some((spec.path.clone(), ix));
    }
    let (_, ix) = slot.as_mut().ok_or("the face index is unavailable")?;
    let r = f(ix);
    shared.face_len.store(ix.len(), Ordering::Relaxed);
    shared.face_photos.store(ix.photos(), Ordering::Relaxed);
    shared.faces_opened.store(true, Ordering::Relaxed);
    Ok(r)
}

/// The pool one background indexing run with threads of its own works on ([`Vision::index_threads`]), and its size:
/// at most `threads`, and never more than rayon's own pool has (a host that limits that one limits this). Its threads
/// take a priority below the default as they start (the lowest with `lowest`, [`Vision::index_lowest`]), and end
/// with the run. `None` when the system gives no threads (the
/// run then works as one without threads of its own).
///
/// The whole run is installed on it, so the parallel parts of each photo (decoding, developing) stay on these threads
/// and off rayon's own pool, which serves the loupe and exports and has no priorities. The pool is the run's alone, and
/// a run takes its photos one after another: a wait inside a photo finds no other photo to start on top of itself.
/// (Two runs sharing a pool could: one waiting inside a decode would pick up the other's next photo, which then waits
/// at the memory gate for what the first holds, as [`crate::faces_worker`]'s pools have to rule out.)
#[cfg(not(target_arch = "wasm32"))]
fn index_pool(threads: usize, lowest: bool) -> Option<(usize, rayon::ThreadPool)> {
    let threads = threads.clamp(1, rayon::current_num_threads().max(1));
    let built = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("lc-vision-index-{i}"))
        .start_handler(move |_| {
            let _ = if lowest { lightcraft_sysmem::lower_thread_priority() } else { lightcraft_sysmem::utility_thread_priority() };
        })
        .build();
    match built {
        Ok(pool) => Some((threads, pool)),
        Err(e) => {
            log::info!("indexing: no threads of its own ({e}), it shares the others'");
            None
        }
    }
}

/// What an indexing run does: embed photos (describe), read their text, find faces or things, or all.
struct Plan {
    semantic: Option<(Provider, IndexSpec)>,
    text: Option<(ReaderProvider, TextSpec)>,
    faces: Option<(FinderProvider, FaceSpec)>,
    sensitive: Option<(ClassifierProvider, ClassSpec)>,
    objects: Option<(DetectorProvider, ObjectSpec)>,
    embed: Vec<(Key, RenderJob)>,
    read: Vec<(Key, RenderJob)>,
    scan: Vec<(Key, RenderJob)>,
    check: Vec<(Key, RenderJob)>,
    look: Vec<(Key, RenderJob)>,
    /// Where the photos' colours are kept, and the photos that only need those (the others get theirs when described).
    colors: (ColorSpec, Vec<(Key, RenderJob)>),
}

/// Embeds `plan.embed`'s photos in batches and stores their vectors, then reads the text of
/// `plan.read`'s and stores that.
fn run_index(shared: &Arc<Shared>, plan: Plan, job: &IndexJob) {
    let _busy = Busy::new(shared);
    let Plan { semantic, text, faces, sensitive, objects, embed, read, scan, check, look, colors } = plan;
    let result = guard::catch("indexing photos", || -> Result<(), String> {
        let (color_spec, color_work) = colors;
        if let Some((provider, spec)) = &semantic {
            describe_photos(shared, provider, spec, &color_spec, embed, job)?;
        }
        colors::color_photos(shared, &color_spec, color_work, job);
        if let Some((provider, spec)) = &text
            && !job.cancel.load(Ordering::Relaxed)
            && job.error().is_none()
        {
            job.reading.store(true, Ordering::Relaxed);
            read_photos(shared, provider, spec, read, job)?;
        }
        if let Some((provider, spec)) = &faces
            && !job.cancel.load(Ordering::Relaxed)
            && job.error().is_none()
        {
            job.finding.store(true, Ordering::Relaxed);
            find_faces(shared, provider, spec, scan, job)?;
        }
        if let Some((provider, spec)) = &sensitive
            && !job.cancel.load(Ordering::Relaxed)
            && job.error().is_none()
        {
            job.checking.store(true, Ordering::Relaxed);
            sensitive::check_photos(shared, provider, spec, check, job)?;
        }
        if let Some((provider, spec)) = &objects
            && !job.cancel.load(Ordering::Relaxed)
            && job.error().is_none()
        {
            job.looking.store(true, Ordering::Relaxed);
            objects::find_objects(shared, provider, spec, look, job)?;
        }
        Ok(())
    });
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) | Err(e) => job.fail(e),
    }
    if job.error().is_some() {
        // the run ended early: whatever it didn't get to did not work
        let left = job.total.saturating_sub(job.done.load(Ordering::Relaxed));
        job.failed.fetch_add(left, Ordering::Relaxed);
        job.done.store(job.total, Ordering::Relaxed);
    }
    shared.touch();
    job.finished.store(true, Ordering::Relaxed);
}

/// Embeds `work`'s photos in batches and stores their vectors.
fn describe_photos(
    shared: &Arc<Shared>,
    provider: &Provider,
    spec: &IndexSpec,
    color_spec: &ColorSpec,
    work: Vec<(Key, RenderJob)>,
    job: &IndexJob,
) -> Result<(), String> {
    if work.is_empty() {
        return Ok(());
    }
    let model = acquire(shared, provider)?;
    let mut work = work.into_iter();
    while !job.cancel.load(Ordering::Relaxed) {
        shared.wait_while_held(job);
        if job.cancel.load(Ordering::Relaxed) {
            break;
        }
        let batch: Vec<(Key, RenderJob)> = work.by_ref().take(BATCH).collect();
        if batch.is_empty() {
            break;
        }
        let n = batch.len();
        let (mut keys, mut images) = (Vec::with_capacity(n), Vec::<Rgba8>::with_capacity(n));
        for (key, render) in batch {
            match memory::in_background(|| render.run().rendered) {
                Ok(r) => {
                    // (the colours come from the same rendering)
                    colors::keep(shared, color_spec, key, &r.image);
                    keys.push(key);
                    images.push(r.image);
                }
                Err(e) => {
                    log::debug!("search index: can't render a photo: {e}");
                    job.failed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if !images.is_empty() {
            let refs: Vec<&Rgba8> = images.iter().collect();
            match model.encode_images(&refs) {
                Ok(vectors) => {
                    let stored = with_index(shared, spec, |ix| keys.iter().zip(&vectors).filter(|(k, v)| ix.insert(**k, v).is_err()).count())?;
                    job.failed.fetch_add(stored, Ordering::Relaxed);
                }
                Err(e) => {
                    // a model that fails once will fail again: stop, the rest counts as failed
                    job.fail(e.to_string());
                    return Ok(());
                }
            }
        }
        job.done.fetch_add(n, Ordering::Relaxed);
    }
    Ok(())
}

/// Reads the text of `work`'s photos, one at a time, and stores it (a photo with no text is
/// stored as empty, so it isn't read again).
fn read_photos(shared: &Arc<Shared>, provider: &ReaderProvider, spec: &TextSpec, work: Vec<(Key, RenderJob)>, job: &IndexJob) -> Result<(), String> {
    if work.is_empty() {
        return Ok(());
    }
    let reader = acquire_reader(shared, provider)?;
    let mut failures = 0;
    for (key, render) in work {
        shared.wait_while_held(job);
        if job.cancel.load(Ordering::Relaxed) {
            break;
        }
        let read = memory::in_background(|| render.run().rendered)
            .and_then(|r| guard::catch("reading text", || reader.text(&r.image)).and_then(|t| t.map_err(|e| e.to_string())));
        let stopped = match read {
            Ok(text) => {
                failures = 0;
                if with_text(shared, spec, |ix| ix.insert(key, &text).is_err())? {
                    job.failed.fetch_add(1, Ordering::Relaxed);
                }
                None
            }
            Err(e) => {
                log::debug!("text index: can't read a photo: {e}");
                job.failed.fetch_add(1, Ordering::Relaxed);
                failures += 1;
                // a reader that fails this often will keep failing
                (failures >= READ_FAILURES).then(|| format!("reading text stopped after {READ_FAILURES} photos in a row failed: {e}"))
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

/// Looks for the faces in `work`'s photos, one at a time, and stores them (a photo with none is
/// stored as looked at, so it isn't looked at again).
fn find_faces(shared: &Arc<Shared>, provider: &FinderProvider, spec: &FaceSpec, work: Vec<(Key, RenderJob)>, job: &IndexJob) -> Result<(), String> {
    if work.is_empty() {
        return Ok(());
    }
    let finder = acquire_finder(shared, provider)?;
    let mut failures = 0;
    for (key, render) in work {
        shared.wait_while_held(job);
        if job.cancel.load(Ordering::Relaxed) {
            break;
        }
        let found = memory::in_background(|| render.run().rendered)
            .and_then(|r| guard::catch("finding faces", || finder.faces(&r.image)).and_then(|t| t.map_err(|e| e.to_string())));
        let stopped = match found {
            Ok(faces) => {
                failures = 0;
                if with_faces(shared, spec, |ix| ix.insert_photo(key, &faces).is_err())? {
                    job.failed.fetch_add(1, Ordering::Relaxed);
                }
                None
            }
            Err(e) => {
                log::debug!("face index: can't look at a photo: {e}");
                job.failed.fetch_add(1, Ordering::Relaxed);
                failures += 1;
                (failures >= READ_FAILURES).then(|| format!("finding faces stopped after {READ_FAILURES} photos in a row failed: {e}"))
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

/// Where a search looks: the description model's index, the photos' text, or both.
struct Where {
    semantic: Option<(Provider, IndexSpec)>,
    text: Option<TextSpec>,
    /// Bring the photos with these colours to the front (all of them, when the query names nothing else).
    colors: Option<ColorWhere>,
}

/// The photos best matching `query`: those with its words in them first, then those that look
/// like it.
fn run_search(shared: &Arc<Shared>, at: &Where, query: &str, limit: usize) -> Result<Vec<Hit>, String> {
    let _busy = Busy::new(shared);
    guard::catch("searching", || -> Result<Vec<Hit>, String> {
        // (with colours named, many are asked for: the photos that have them are brought to the front below)
        let asked = if at.colors.as_ref().is_some_and(|c| !c.only) { limit.saturating_mul(10).min(MAX_LIMIT * 4) } else { limit };
        let words = match &at.text {
            Some(spec) => with_text(shared, spec, |ix| ix.search(query, asked))?,
            None => Vec::new(),
        };
        let mut looks = Vec::new();
        if let Some((provider, spec)) = &at.semantic {
            let model = acquire(shared, provider)?;
            let v = model.encode_text(query).map_err(|e| e.to_string())?;
            shared.touch();
            looks = with_index(shared, spec, |ix| ix.search(&v, asked).map_err(|e| e.to_string()))??;
        }
        let hits = lightcraft_vision::textindex::merge(&words, looks, asked);
        match &at.colors {
            Some(c) => colors::promote(shared, c, hits, limit),
            None => Ok(hits),
        }
    })?
}

/// A neutral (unedited) rendering of `photo` from a smart or mini preview file, at most `edge` on
/// its long edge: what search embeds, so a photo gets the same vector wherever it is indexed (a
/// device renders its thumbnail source the same way, with default settings), or the larger one the
/// text in it is read from (`edge` up to a smart preview's 2560). The server uses it on
/// the previews it keeps.
#[cfg(not(target_arch = "wasm32"))]
pub fn neutral_from_preview(photo: &lightcraft_catalog::Photo, preview: &std::path::Path, edge: usize) -> Result<Rgba8, String> {
    use crate::media::{SourceRef, source_info};
    let edge = edge.clamp(16, SourceLevel::Preview.max_edge());
    let level = SourceLevel::for_size(edge);
    let decoded = guard::catch("reading a preview", || crate::smart::load(preview))??;
    let job = RenderJob {
        request_id: 0,
        cache_generation: 0,
        source_key: None,
        photo: photo.id,
        level,
        source: SourceRef::Loaded(Box::new(decoded)),
        origin: photo.source.clone(),
        info: source_info(photo),
        settings: Arc::new(DevelopSettings::default()),
        request: lightcraft_pipeline::RenderRequest { apply_crop: true, ..lightcraft_pipeline::RenderRequest::fit(edge, edge) },
        key: 0,
        cache: None,
        cache_larger: Vec::new(),
        stages: None,
        view_cache: None,
        display: None,
        hdr_view: false,
        on_screen: false,
        slide: None,
        preview_cut: None,
        server_tile: None,
        display_fit: None,
        layers: Vec::new(),
        ai_defringe: None,
        curve_input: None,
        edited_clip: false,
        original_keys: Default::default(),
        cache_only: None,
        source_edge: None,
    };
    guard::catch("rendering a photo for search", || job.run().rendered.map(|r| r.image))?
}

impl Session {
    /// The index file for `model`: in the library's `search/` folder, else none (memory only).
    fn vision_index_path(&self, model: &str) -> Option<PathBuf> {
        let lib = self.library.as_ref().filter(|l| l.on_disk)?;
        Some(lib.dir.join("search").join(format!("{model}.bin")))
    }

    /// The text index file for `engine`: in the library's `search/` folder, else none (memory only).
    fn vision_text_path(&self, engine: &str) -> Option<PathBuf> {
        let lib = self.library.as_ref().filter(|l| l.on_disk)?;
        Some(lib.dir.join("search").join(format!("text-{engine}.bin")))
    }

    /// The face index file for `engine`: in the library's `search/` folder, else none (memory only).
    fn vision_faces_path(&self, engine: &str) -> Option<PathBuf> {
        let lib = self.library.as_ref().filter(|l| l.on_disk)?;
        Some(lib.dir.join("search").join(format!("faces-{engine}.bin")))
    }

    /// Where to look for words in photos: when the user wants that, the models are installed and
    /// something has been read.
    fn vision_text_where(&self) -> Option<TextSpec> {
        let spec = if self.vision.text_ready() {
            let (_, engine) = self.vision.reader_provider().ok()?;
            TextSpec { path: self.vision_text_path(&engine), engine }
        } else if !self.vision.text_available() {
            // a build that reads no text searches the words another device found (iCloud: `portable`)
            self.portable_text_spec()?
        } else {
            return None;
        };
        (with_text(&self.vision.shared, &spec, |ix| ix.len()).ok()? > 0).then_some(spec)
    }

    /// Photos of the library by the key their vectors are filed under.
    fn vision_keys(&self) -> HashMap<Key, Vec<PhotoId>> {
        let mut map: HashMap<Key, Vec<PhotoId>> = HashMap::new();
        for p in self.catalog.photos().filter(|p| p.in_library()) {
            map.entry(Key::of(&content_key(p))).or_default().push(p.id);
        }
        map
    }

    /// [`Session::vision_keys`] without the hidden photos, unless Show Hidden is on: what People lists.
    pub(crate) fn vision_keys_shown(&self) -> HashMap<Key, Vec<PhotoId>> {
        let showing = self.hidden.showing();
        let mut map: HashMap<Key, Vec<PhotoId>> = HashMap::new();
        for p in self.catalog.photos().filter(|p| p.in_library() && (showing || !self.catalog.is_hidden(p))) {
            map.entry(Key::of(&content_key(p))).or_default().push(p.id);
        }
        map
    }

    /// How many photos the index can hold: the library's photos, distinct by content.
    pub fn vision_photo_count(&self) -> usize {
        self.vision_keys().len()
    }

    /// Status for the UI and agents (`vision.model.status`).
    pub fn vision_status(&self) -> Value {
        let v = &self.vision;
        let photos = self.catalog.photos().filter(|p| p.in_library()).count();
        json!({
            "available": v.available(),
            // the words in photos can be searched here, read here or by another device (iCloud): `library.search` finds them
            // even without a description model
            "words": v.text_indexed() > 0,
            "localAvailable": v.local_available(),
            // (why this device can't run the model though the build has it: too little memory)
            "unfit": v.unfit(),
            "server": {"supported": v.remote.supported(), "ready": v.remote.ready(), "status": v.remote.status},
            "localOnly": v.local_only,
            "share": {"enabled": v.share_with_server, "running": v.remote.share.running, "sent": v.remote.share.sent, "error": v.remote.share.error},
            "installed": v.installed(),
            "dir": v.dir.as_ref().map(|d| d.display().to_string()),
            "loaded": v.loaded(),
            "loading": v.shared.loading.load(Ordering::SeqCst),
            "busy": v.busy(),
            "searching": v.searching(),
            "indexed": v.shared.opened.load(Ordering::Relaxed).then(|| v.indexed()),
            "photos": photos,
            "sizeBytes": MODEL_BYTES,
            "license": LICENSE_NAME,
            "licenseUrl": LICENSE_URL,
            "mirrors": v.mirrors().len(),
            "download": v.download_status(),
            "index": v.job.as_ref().map(|j| j.json()),
            "faces": {
                "available": v.faces_available(),
                "enabled": v.faces,
                "installed": v.faces_installed(),
                "dir": v.faces_dir().map(|d| d.display().to_string()),
                "found": v.shared.faces_opened.load(Ordering::Relaxed).then(|| v.faces_found()),
                "scanned": v.shared.faces_opened.load(Ordering::Relaxed).then(|| v.faces_scanned()),
                "sizeBytes": FACE_BYTES,
                "licenses": FACE_LICENSES.iter().map(|(n, u)| json!({"name": n, "url": u})).collect::<Vec<_>>(),
                "download": v.faces_download_status(),
            },
            "sensitive": self.sensitive_status(),
            "objects": self.objects_status(),
            // (no model, no download: the photos' colours, worked out whenever photos are indexed)
            "colors": {"engine": lightcraft_vision::colors::ENGINE, "analysed": v.shared.colors_opened.load(Ordering::Relaxed).then(|| v.shared.colors_len.load(Ordering::Relaxed))},
            "text": {
                "available": v.text_available(),
                "enabled": v.text,
                "installed": v.text_installed(),
                // (read by the frontend's reader: no download, no licence to agree to, an index of this device's own)
                "host": v.host_reader().is_some(),
                "dir": v.text_dir().map(|d| d.display().to_string()),
                "indexed": v.shared.text_opened.load(Ordering::Relaxed).then(|| v.text_indexed()),
                "sizeBytes": TEXT_BYTES,
                "license": TEXT_LICENSE_NAME,
                "licenseUrl": TEXT_LICENSE_URL,
                "download": v.text_download_status(),
            },
        })
    }

    /// Embed the library's photos that aren't in the index yet (`vision.index`): all of them, or
    /// `ids`. Runs on a thread (progress by [`IndexJob`], cancel by flag) or, with `wait`, here.
    pub fn vision_index(&mut self, ids: Option<Vec<PhotoId>>, wait: bool) -> std::result::Result<Value, String> {
        // (when the person chose the server for the people, no run of this device's looks for them)
        let faces = self.vision.people_place != Some(PeoplePlace::Server) || self.people_place() == PeoplePlace::Device;
        self.vision_index_parts(ids, wait, faces)
    }

    /// [`Session::vision_index`]; `faces`: also with the face finder, when it is on.
    fn vision_index_parts(&mut self, ids: Option<Vec<PhotoId>>, wait: bool, faces: bool) -> std::result::Result<Value, String> {
        self.sync_host_models();
        if self.vision.job.as_ref().is_some_and(|j| !j.finished.load(Ordering::Relaxed)) {
            return Err("photos are already being indexed".into());
        }
        // describing needs the search model; reading text needs the user's yes and its own models.
        // What can't run is left out; only when nothing can is that an error.
        let semantic = self.vision.provider().map(|(p, model, dim)| {
            let spec = IndexSpec { path: self.vision_index_path(&model), model, dim };
            (p, spec)
        });
        let text = if self.vision.text {
            self.vision.reader_provider().map(|(p, engine)| (p, TextSpec { path: self.vision_text_path(&engine), engine }))
        } else {
            Err(String::new())
        };
        let faces = if self.vision.faces && faces {
            self.vision.finder_provider().map(|(p, engine)| (p, FaceSpec { path: self.vision_faces_path(&engine), engine }))
        } else {
            Err(String::new())
        };
        let sensitive = if self.vision.sensitive {
            self.vision.classifier_provider().map(|(p, engine)| (p, ClassSpec { path: self.vision_sensitive_path(&engine), engine }))
        } else {
            Err(String::new())
        };
        let objects = if self.vision.objects { self.vision.detector_provider().map(|p| (p, self.vision_objects_spec())) } else { Err(String::new()) };
        // (the colours need no model: a run is worth it for them alone while some photo lacks its palette)
        let color_spec = self.vision_colors_spec();
        if semantic.is_err()
            && text.is_err()
            && faces.is_err()
            && sensitive.is_err()
            && objects.is_err()
            && with_colors(&self.vision.shared, &color_spec, |ix| ix.len())? >= self.vision_photo_count()
        {
            return Err(semantic.err().unwrap_or_default());
        }
        let (semantic, text, faces, sensitive, objects) = (semantic.ok(), text.ok(), faces.ok(), sensitive.ok(), objects.ok());
        let shared = self.vision.shared.clone();
        let mut seen: HashSet<Key> = match &semantic {
            Some((_, spec)) => with_index(&shared, spec, |ix| ix.keys().copied().collect())?,
            None => HashSet::new(),
        };
        let mut seen_text: HashSet<Key> = match &text {
            Some((_, spec)) => with_text(&shared, spec, |ix| ix.keys().copied().collect())?,
            None => HashSet::new(),
        };
        let mut seen_faces: HashSet<Key> = match &faces {
            Some((_, spec)) => with_faces(&shared, spec, |ix| ix.keys().copied().collect())?,
            None => HashSet::new(),
        };
        let mut seen_checked: HashSet<Key> = match &sensitive {
            Some((_, spec)) => sensitive::with_sensitive(&shared, spec, |ix| ix.keys().collect())?,
            None => HashSet::new(),
        };
        let mut seen_looked: HashSet<Key> = match &objects {
            Some((_, spec)) => objects::with_objects(&shared, spec, |ix| ix.keys().collect())?,
            None => HashSet::new(),
        };
        let mut seen_colors: HashSet<Key> = with_colors(&shared, &color_spec, |ix| ix.keys().collect())?;
        let all = ids.is_none();
        let want: Vec<PhotoId> = match ids {
            Some(ids) => ids,
            None => self.catalog.photos().filter(|p| p.in_library()).map(|p| p.id).collect(),
        };
        // synced photos whose pixels are only on the server: their small previews come down for this
        // (the grid only fetches the ones it shows); waited for here when asked to wait, else they are
        // left for the next run
        #[cfg(not(target_arch = "wasm32"))]
        if self.sync_want_minis(&want) > 0 && wait {
            self.sync_now(usize::MAX);
        }
        #[cfg(target_arch = "wasm32")]
        self.sync_want_minis(&want);
        let (mut embed, mut read, mut scan, mut check): (Vec<(Key, RenderJob)>, Vec<(Key, RenderJob)>, Vec<(Key, RenderJob)>, Vec<(Key, RenderJob)>) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut failed, edge) = (0, self.vision.text_edge);
        let (mut color, mut look): (Vec<(Key, RenderJob)>, Vec<(Key, RenderJob)>) = (Vec::new(), Vec::new());
        for id in want {
            if self.catalog.photo(id).and_then(|p| self.synced_tier(p)) == Some(0) {
                continue;
            }
            let Some(key) = self.catalog.photo(id).filter(|p| p.in_library()).map(|p| Key::of(&content_key(p))) else { continue };
            // (a photo is described and read once per content, whatever copies it has)
            let describe = semantic.is_some() && seen.insert(key);
            let reads = text.is_some() && seen_text.insert(key);
            let looks = faces.is_some() && seen_faces.insert(key);
            let checks = sensitive.is_some() && seen_checked.insert(key);
            let things = objects.is_some() && seen_looked.insert(key);
            // (a photo that is described gets its colours from the same rendering; the others from one of their own)
            if seen_colors.insert(key)
                && !describe
                && let Some(mut job) = self.variant_job(id, &DevelopSettings::default(), THUMB_EDGE)
            {
                job.cache = None;
                color.push((key, job));
            }
            // a neutral rendering: the photo as its file looks, whatever the user did to it; not
            // cached, so indexing doesn't fill the thumbnail cache with a second set
            for (wanted, list) in [(describe, &mut embed), (checks, &mut check)] {
                if !wanted {
                    continue;
                }
                match self.variant_job(id, &DevelopSettings::default(), THUMB_EDGE) {
                    Some(mut job) => {
                        job.cache = None;
                        list.push((key, job));
                    }
                    None => failed += 1,
                }
            }
            for (wanted, list, edge) in [(reads, &mut read, edge), (looks, &mut scan, edge), (things, &mut look, objects::OBJECTS_EDGE)] {
                if !wanted {
                    continue;
                }
                match self.variant_job_at(id, &DevelopSettings::default(), edge, SourceLevel::for_size(edge)) {
                    Some(mut job) => {
                        job.cache = None;
                        list.push((key, job));
                    }
                    None => failed += 1,
                }
            }
        }
        let job = Arc::new(IndexJob {
            total: embed.len() + read.len() + scan.len() + check.len() + look.len() + color.len() + failed,
            ..Default::default()
        });
        job.done.store(failed, Ordering::Relaxed);
        job.failed.store(failed, Ordering::Relaxed);
        self.vision.job = Some(job.clone());
        self.vision.job_reported = wait;
        self.vision.index_all = all;
        let plan = Plan { semantic, text, faces, sensitive, objects, embed, read, scan, check, look, colors: (color_spec, color) };
        if wait || !self.vision.background || cfg!(target_arch = "wasm32") {
            run_index(&shared, plan, &job);
            self.vision.job_reported = true;
            return Ok(job.json());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            // (a row while there is work: its ✕ stops the run; vision_poll moves its bar and ends it)
            self.vision.index_task = (job.total > 0).then(|| {
                let task = self.activity.start("index", "Indexing photos", crate::activity::Cancel::Flag(job.cancel.clone()));
                task.progress(failed as u64, job.total as u64);
                task.set_work(crate::work::INDEX);
                task
            });
            let j = job.clone();
            let (own, lowest) = (self.vision.index_threads, self.vision.index_lowest);
            let started = std::thread::Builder::new().name("lc-vision-index".into()).spawn(move || {
                // (the run's own thread too: it decodes and hands the photos to the models)
                if lowest {
                    let _ = lightcraft_sysmem::lower_thread_priority();
                }
                match own.and_then(|t| index_pool(t, lowest)) {
                    Some((threads, pool)) => pool.install(|| lightcraft_vision::in_background_at(threads, lowest, || run_index(&shared, plan, &j))),
                    None => run_index(&shared, plan, &j),
                }
            });
            if let Err(e) = started {
                job.finished.store(true, Ordering::Relaxed);
                self.vision.index_task = None;
                return Err(format!("could not start indexing: {e}"));
            }
        }
        Ok(job.json())
    }

    /// Whether this device's own index holds a vector for every photo of the library.
    fn vision_local_covers(&self) -> bool {
        let Ok((_, model, dim)) = self.vision.provider() else { return false };
        let spec = IndexSpec { path: self.vision_index_path(&model), model, dim };
        let total = self.vision_photo_count();
        total > 0 && with_index(&self.vision.shared, &spec, |ix| ix.len()).is_ok_and(|n| n >= total)
    }

    /// Search by description (`library.search`): the best `limit` photos, best first, as the
    /// view's filter. `source`: `local` (this device's model and index), `server` (the sync
    /// server's) or `auto` (this device's when its index covers the whole library, else the
    /// server's, else whatever of this device's there is). With `wait` (or without
    /// [`Vision::background`]) the result is applied here; otherwise it is computed in the
    /// background and [`Session::vision_poll`] applies it.
    #[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
    pub fn vision_search(&mut self, query: &str, limit: usize, wait: bool, source: &str) -> std::result::Result<Value, String> {
        let query: String = query.trim().chars().take(MAX_QUERY).collect();
        if query.is_empty() {
            return Err("describe the photo you are looking for".into());
        }
        let limit = limit.clamp(1, MAX_LIMIT);
        let local = self.vision.local_available() && self.vision.installed();
        let server = self.vision_signed_in()
            && (self.vision.remote.ready()
                // (a server with no model still answers colour words, from the colours it worked out)
                || (self.vision.remote.colors_ready() && !lightcraft_vision::colors::parse(&query).buckets.is_empty()));
        let use_server = match source {
            "local" => false,
            "server" => true,
            // (a device set to search on its own never asks the server unless told to: `server`)
            "auto" | "" => !(local && (self.vision.local_only || self.vision_local_covers())) && server,
            other => return Err(format!("unknown source `{other}` (auto|local|server)")),
        };
        if use_server {
            return self.vision_server_search(&query, limit, wait);
        }
        // colour words ("red", "blue sky") are answered from the photos' colours, which need no model: the photos with those
        // colours come first, then whatever the words and the description model find, as before (with no model, a query
        // of colour words alone is the photos with the colours)
        let colors = self.vision_color_where(&lightcraft_vision::colors::parse(&query));
        let only_colors = colors.as_ref().is_some_and(|c| c.only);
        // the words printed in photos need no description model; the look of them does
        let text = self.vision_text_where();
        let semantic: Result<(Provider, IndexSpec, usize), String> = if !local {
            Err(match (self.vision.local_available(), self.vision_signed_in()) {
                (true, _) => self.vision.provider().err().unwrap_or_default(),
                (false, true) => "this server can't search by description yet: its search model isn't installed".into(),
                (false, false) => match self.vision.unfit() {
                    Some(why) => format!("{why}: a LightCraft server with the search model can search for it once this library is signed in to one"),
                    None => {
                        "search by description needs a LightCraft server with the search model installed, and this library isn't signed in to one"
                            .into()
                    }
                },
            })
        } else {
            self.vision.provider().and_then(|(provider, model, dim)| {
                let spec = IndexSpec { path: self.vision_index_path(&model), model, dim };
                let known = with_index(&self.vision.shared, &spec, |ix| ix.len())?;
                if known == 0 {
                    return Err("no photos are indexed for search yet: run `vision.index` first".into());
                }
                Ok((provider, spec, known))
            })
        };
        if text.is_none() && semantic.is_err() && !only_colors {
            // nothing indexed yet: a file name ("IMG_4008") is still found
            if !lightcraft_catalog::search::named(self.catalog.photos().filter(|p| p.in_library() && (!p.hidden || self.hidden.showing())), &query)
                .is_empty()
            {
                return Ok(self.apply_ids(&query, &[], "local", None));
            }
            return Err(semantic.err().unwrap_or_default());
        }
        let known = match &colors {
            Some(c) if only_colors && semantic.is_err() && text.is_none() => with_colors(&self.vision.shared, &c.spec, |ix| ix.len())?,
            _ => semantic.as_ref().map_or_else(|_| self.vision.text_indexed(), |(_, _, n)| *n),
        };
        let at = Where { semantic: semantic.ok().map(|(p, spec, _)| (p, spec)), text, colors };
        self.vision.search_seq += 1;
        let seq = self.vision.search_seq;
        let shared = self.vision.shared.clone();
        if wait || !self.vision.background || cfg!(target_arch = "wasm32") {
            let hits = run_search(&shared, &at, &query, limit)?;
            return Ok(self.apply_hits(&query, &hits));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (tx, searching, q) = (self.vision.results.0.clone(), self.vision.searching.clone(), query.clone());
            searching.fetch_add(1, Ordering::SeqCst);
            let started = std::thread::Builder::new().name("lc-vision-search".into()).spawn(move || {
                let hits = run_search(&shared, &at, &q, limit);
                let _ = tx.send(Searched { seq, query: q, hits });
                let _ = searching.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| Some(n.saturating_sub(1)));
            });
            if let Err(e) = started {
                self.vision.searching.fetch_sub(1, Ordering::SeqCst);
                return Err(format!("could not start the search: {e}"));
            }
        }
        Ok(json!({"query": query, "status": "searching", "source": "local", "indexed": known}))
    }

    /// This device's hits as photos (by content, so virtual copies of a hit come with it).
    fn apply_hits(&mut self, query: &str, hits: &[Hit]) -> Value {
        let by_key = self.vision_keys();
        // (the photos that have the colours the query names come first: how many of the hits, as photos)
        let color_hits = self.vision_color_where(&lightcraft_vision::colors::parse(query));
        let mut colored = color_hits.is_some().then_some(0);
        let mut found: Vec<(PhotoId, f32)> = Vec::new();
        for h in hits {
            let has = color_hits.as_ref().is_some_and(|c| colors::has(&self.vision.shared, c, &h.key));
            for id in by_key.get(&h.key).into_iter().flatten() {
                found.push((*id, h.score));
                if has {
                    colored = colored.map(|n| n + 1);
                }
            }
        }
        self.apply_ids(query, &found, "local", colored)
    }

    /// Sets the view to `found` (best first) for `query`, after the photos whose file name holds
    /// it ("IMG_4008"). An empty result is an empty view, not "everything".
    /// `colored`: the colours the query names took part (this device's palettes, or the server's) and this many of the
    /// first `found` photos have them.
    fn apply_ids(&mut self, query: &str, found: &[(PhotoId, f32)], source: &str, colored: Option<usize>) -> Value {
        let named =
            lightcraft_catalog::search::named(self.catalog.photos().filter(|p| p.in_library() && (!p.hidden || self.hidden.showing())), query);
        let first: HashSet<PhotoId> = named.iter().copied().collect();
        // (they push the least alike out: the search's limit still holds)
        let len = found.len().max(named.len());
        // (the colours the query names, when they took part: this device's palettes, or the server's)
        let named_colors: Vec<&'static str> =
            lightcraft_vision::colors::parse(query).buckets.into_iter().map(lightcraft_vision::colors::name).collect();
        let colored = colored.filter(|_| !named_colors.is_empty());
        let photos: Vec<Value> = named
            .iter()
            .map(|id| json!({"id": id.0, "score": NAME_SCORE, "text": false, "name": true, "color": false}))
            .chain(found.iter().enumerate().filter(|(_, (id, _))| !first.contains(id)).map(|(i, (id, score))| {
                // (a score from TEXT_SCORE_BASE up is a match on words printed in the photo)
                json!({"id": id.0, "score": (f64::from(*score) * 1e4).round() / 1e4, "text": *score >= TEXT_SCORE_BASE, "name": false, "color": colored.is_some_and(|n| i < n)})
            }))
            .take(len)
            .collect();
        self.filter.only = named.into_iter().chain(found.iter().map(|(id, _)| *id).filter(|id| !first.contains(id))).take(len).collect();
        self.filter.semantic = Some(query.to_string());
        json!({
            "query": query,
            "source": source,
            "photos": photos,
            // (the colours the search put first, by name; each hit says `color: true` when it has them)
            "colors": if colored.is_some() { named_colors } else { Vec::new() },
            "indexed": self.vision.indexed(),
            "libraryPhotos": self.vision_photo_count(),
        })
    }

    /// Applies finished background work and unloads an idle model: call it often (the app does
    /// each frame). Cheap when nothing happened.
    /// Give the vision models the enhancer's models folder and the models turned off there, for what a native frontend
    /// runs in their place ([`HostModels`]).
    pub(crate) fn sync_host_models(&mut self) {
        if self.vision.host_models.root != self.enhancer.dir || self.vision.host_models.disabled != self.enhancer.disabled {
            self.vision.host_models = HostModels { root: self.enhancer.dir.clone(), disabled: self.enhancer.disabled.clone() };
        }
    }

    pub fn vision_poll(&mut self) -> VisionPolled {
        self.sync_host_models();
        let mut out = VisionPolled::default();
        while let Ok(done) = self.vision.results.1.try_recv() {
            // only the newest search counts: an older one is already out of date
            if done.seq != self.vision.search_seq {
                continue;
            }
            match done.hits {
                Ok(hits) => {
                    self.apply_hits(&done.query, &hits);
                    out.changed = true;
                }
                Err(e) => out.messages.push(e),
            }
        }
        let running = self.vision.job.clone().filter(|j| !j.finished.load(Ordering::Relaxed));
        match (running, &self.vision.index_task) {
            (Some(job), Some(task)) => {
                task.progress(job.done.load(Ordering::Relaxed) as u64, job.total as u64);
                // (which model is at work: a name; or why the run waits)
                let reader = self.vision.reader_label();
                task.detail(match (self.vision.shared.hold(), job.phase()) {
                    (Some(hold), _) => hold.detail(),
                    (None, "reading") => reader.as_str(),
                    (None, "finding") => "YuNet + SFace",
                    (None, "coloring") => "Colours",
                    (None, "checking") => "NSFW Image Detection",
                    (None, "looking") => "YOLOX-S",
                    (None, _) => "SigLIP 2",
                });
            }
            (None, Some(_)) => {
                self.vision.index_task = None;
                // (a run that was stopped leaves photos for the next, which counts on from it)
                if self.vision.job.as_ref().is_some_and(|j| !j.cancel.load(Ordering::Relaxed)) {
                    self.activity.work_done(crate::work::INDEX);
                }
            }
            _ => {}
        }
        if let Some(job) = self.vision.job.clone()
            && job.finished.load(Ordering::Relaxed)
            && !self.vision.job_reported
        {
            self.vision.job_reported = true;
            // (photos: the colours alone of a photo are a step of the bar, not a photo indexed)
            let (done, failed) =
                (job.done.load(Ordering::Relaxed).saturating_sub(job.colored.load(Ordering::Relaxed)), job.failed.load(Ordering::Relaxed));
            let said = match job.error() {
                Some(e) => Some(format!("Indexing photos for search stopped: {e}")),
                None if job.cancel.load(Ordering::Relaxed) => Some(format!("Indexing photos for search was cancelled after {done} photos.")),
                None if failed > 0 => Some(format!("Indexed {} photos for search; {failed} could not be read.", done.saturating_sub(failed))),
                // (a run that only worked out colours has nothing to say)
                None if done == 0 => None,
                None => Some(format!("Indexed {done} photos for search.")),
            };
            out.messages.extend(said);
        }
        out.messages.append(&mut self.vision.messages);
        self.vision_resume_poll();
        self.vision_server_poll(&mut out);
        self.vision_open_in_background();
        self.vision_unload_if_idle();
        out
    }

    /// The models this device has ready to look at photos with, as bits: describing them (1: the search model, where
    /// it can run), their text (2), their faces (4), sensitive content (8) and the things in them (16), each of the last
    /// four once the user turned it on.
    pub fn vision_ready_parts(&self) -> u8 {
        let v = &self.vision;
        u8::from(v.local_available() && v.installed())
            | (u8::from(v.text_available() && v.text_ready()) << 1)
            | (u8::from(v.faces_available() && v.faces_ready()) << 2)
            | (u8::from(v.sensitive_available() && v.sensitive_ready()) << 3)
            | (u8::from(v.objects_available() && v.objects_ready()) << 4)
    }

    /// Has the ready models look at the photos they haven't yet (`vision.index`, in the background): once, and again
    /// whenever the library's photo count or the ready models change, while no run is going. A frontend calls it on its
    /// tick: the native host does, so a model downloaded there gets to work by itself; egui does for sensitive
    /// content (its search and People panels start the other runs). It looks at most every few seconds (the models'
    /// files are on disk). A run stopped by the user is not started again until something changes. Only the photos with
    /// pixels here: a synced photo whose previews haven't come down is the server's to look at, or an explicit
    /// `vision.index`'s (which fetches them), so a phone never downloads a whole library's previews by itself. Whether a
    /// run was started.
    pub fn vision_catch_up(&mut self) -> bool {
        let v = &self.vision;
        if v.job.as_ref().is_some_and(|j| !j.finished.load(Ordering::Relaxed)) || v.busy() {
            return false;
        }
        if v.catch_up.checked.is_some_and(|t| t.elapsed() < CATCH_UP_EVERY) {
            return false;
        }
        self.vision.catch_up.checked = Some(Instant::now());
        let mut ready = self.vision_ready_parts();
        self.vision.catch_up.parts = Some(ready);
        // (paused or stopped by the person: `activity.resume` starts it)
        if self.work_held(crate::work::INDEX) {
            return false;
        }
        // (the server finds the people, whether or not it answers now)
        let faces = self.people_place() == PeoplePlace::Device;
        if !faces {
            ready &= !FACES_PART;
        }
        let photos = self.catalog.photos().filter(|p| p.in_library()).count();
        if ready == 0 || photos == 0 || self.vision.catch_up.started == Some((photos, ready)) {
            return false;
        }
        self.vision.catch_up.started = Some((photos, ready));
        let here: Vec<PhotoId> = self.catalog.photos().filter(|p| p.in_library() && self.synced_tier(p) != Some(0)).map(|p| p.id).collect();
        match self.vision_index_parts(Some(here), false, faces) {
            Ok(_) => {
                // (nothing was missing: no "Indexed 0 photos" to say)
                if self.vision.job.as_ref().is_some_and(|j| j.total == 0) {
                    self.vision.job_reported = true;
                }
                true
            }
            Err(e) => {
                log::info!("vision: no run started: {e}");
                false
            }
        }
    }

    /// As if the few seconds between two looks of [`Session::vision_catch_up`] had passed.
    #[cfg(test)]
    pub(crate) fn vision_look_again(&mut self) {
        self.vision.catch_up.checked = None;
    }

    /// Whether this device has models ready to look at photos with, as [`Session::vision_catch_up`] last saw it (`None`: it
    /// hasn't looked).
    pub(crate) fn vision_has_models(&self) -> Option<bool> {
        self.vision.catch_up.parts.map(|p| p != 0)
    }

    /// The run going ends after the photo in hand, without a message: the person paused or stopped this work
    /// ([`Session::work_hold`]).
    pub(crate) fn vision_hold_index(&mut self) {
        self.vision.resume = None;
        if let Some(job) = self.vision.job.as_ref().filter(|j| !j.finished.load(Ordering::Relaxed)) {
            job.cancel.store(true, Ordering::Relaxed);
            self.vision.job_reported = true;
        }
        self.vision.index_task = None;
    }

    /// The work held by [`Session::vision_hold_index`] goes on with the photos still missing: over the whole library when
    /// that is what was asked for, else over those with pixels here.
    pub(crate) fn vision_resume_index(&mut self) {
        self.vision.resume = Some(std::mem::take(&mut self.vision.index_all));
        self.vision_resume_poll();
    }

    /// Starts the run [`Session::vision_resume_index`] asked for once the one before it has ended.
    fn vision_resume_poll(&mut self) {
        let Some(all) = self.vision.resume else { return };
        if self.vision.job.as_ref().is_some_and(|j| !j.finished.load(Ordering::Relaxed)) {
            return;
        }
        self.vision.resume = None;
        self.vision.catch_up = CatchUp { parts: self.vision.catch_up.parts, ..CatchUp::default() };
        if all {
            if let Err(e) = self.vision_index(None, false) {
                log::info!("vision: not resumed: {e}");
            }
        } else {
            self.vision_catch_up();
        }
    }

    /// The app is leaving the screen (an iOS app may not use the GPU in the background, and is soon suspended): the run
    /// going stops after the photo in hand, without a message, and [`Session::vision_catch_up`] starts it again from
    /// where it got to once it is called again. Whether a run was stopped.
    pub fn vision_pause(&mut self) -> bool {
        let Some(job) = self.vision.job.as_ref().filter(|j| !j.finished.load(Ordering::Relaxed)) else { return false };
        job.cancel.store(true, Ordering::Relaxed);
        self.vision.job_reported = true;
        self.vision.catch_up = CatchUp::default();
        true
    }

    /// Opens the library's index on a thread when it hasn't been, so its size is known without
    /// the first search or indexing run having to wait for the file.
    #[cfg(not(target_arch = "wasm32"))]
    fn vision_open_in_background(&mut self) {
        if self.vision.opening.load(Ordering::SeqCst) || !self.vision.background {
            return;
        }
        // (the models and index files are looked for on disk: every tick, that was a dozen `stat`s at a slider drag's
        // rate, ~1 % of a core, for a library with no index to open; nothing waits on it, a few seconds is soon enough)
        let now = Instant::now();
        if self.vision.open_checked.is_some_and(|t| now.duration_since(t) < OPEN_CHECK_EVERY) {
            return;
        }
        self.vision.open_checked = Some(now);
        let sh = &self.vision.shared;
        // (an index that has no file yet has nothing to wait for)
        let semantic = (!sh.opened.load(Ordering::Relaxed))
            .then(|| self.vision.provider().ok())
            .flatten()
            .map(|(_, model, dim)| IndexSpec { path: self.vision_index_path(&model), model, dim })
            .filter(|s| s.path.as_ref().is_some_and(|p| p.is_file()));
        // (a build without the models opens the words and faces another device found, so search and People use them)
        let text = (!sh.text_opened.load(Ordering::Relaxed))
            .then(|| match self.vision.text_ready() {
                true => self.vision.reader_provider().ok().map(|(_, engine)| TextSpec { path: self.vision_text_path(&engine), engine }),
                false if !self.vision.text_available() => self.portable_text_spec(),
                false => None,
            })
            .flatten()
            .filter(|s| s.path.as_ref().is_some_and(|p| p.is_file()));
        let faces = (!sh.faces_opened.load(Ordering::Relaxed))
            .then(|| match self.vision.faces_ready() {
                true => self.vision.finder_provider().ok().map(|(_, engine)| FaceSpec { path: self.vision_faces_path(&engine), engine }),
                false if !self.vision.faces_available() => Some(self.faces_spec()),
                false => None,
            })
            .flatten()
            .filter(|s| s.path.as_ref().is_some_and(|p| p.is_file()));
        if semantic.is_none() && text.is_none() && faces.is_none() {
            return;
        }
        let (shared, opening) = (sh.clone(), self.vision.opening.clone());
        opening.store(true, Ordering::SeqCst);
        let started = std::thread::Builder::new().name("lc-vision-open".into()).spawn(move || {
            if let Some(spec) = &semantic {
                let _ = with_index(&shared, spec, |_| ());
            }
            if let Some(spec) = &text {
                let _ = with_text(&shared, spec, |_| ());
            }
            if let Some(spec) = &faces {
                let _ = with_faces(&shared, spec, |_| ());
            }
            opening.store(false, Ordering::SeqCst);
        });
        if started.is_err() {
            self.vision.opening.store(false, Ordering::SeqCst);
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn vision_open_in_background(&mut self) {}

    /// Drops the model and the index from memory after [`IDLE_UNLOAD`] without use (the model is
    /// ~1.5 GB, the index ~150 MB per 100k photos). Both reload on the next request.
    fn vision_unload_if_idle(&mut self) {
        self.vision_unload_idle(IDLE_UNLOAD);
    }

    /// Drops the models (search, text, faces, sensitive content, things) and the indexes from memory when nothing is using
    /// them and nothing has for `idle` (zero: the system is short of memory, [`Session::release_memory`]). They reload
    /// on the next request. Whether they were dropped.
    pub(crate) fn vision_unload_idle(&mut self, idle: Duration) -> bool {
        let sh = &self.vision.shared;
        if sh.busy.load(Ordering::SeqCst) > 0 || !sh.loaded.load(Ordering::SeqCst) {
            return false;
        }
        let unused = sh.used.try_lock().ok().and_then(|u| u.map(|t| t.elapsed())).is_some_and(|d| d >= idle);
        if !unused {
            return false;
        }
        if let (Ok(mut m), Ok(mut ix), Ok(mut r), Ok(mut tx), Ok(mut fd), Ok(mut fx)) =
            (sh.model.try_lock(), sh.index.try_lock(), sh.reader.try_lock(), sh.text.try_lock(), sh.finder.try_lock(), sh.face_ix.try_lock())
        {
            *m = None;
            *ix = None;
            *r = None;
            *tx = None;
            *fd = None;
            *fx = None;
            sh.faces_opened.store(false, Ordering::Relaxed);
            if let Ok(mut c) = sh.classifier.try_lock() {
                *c = None;
            }
            if let Ok(mut d) = sh.detector.try_lock() {
                *d = None;
            }
            sh.loaded.store(false, Ordering::SeqCst);
            sh.opened.store(false, Ordering::Relaxed);
            sh.text_opened.store(false, Ordering::Relaxed);
            log::info!("the search models were unloaded after {} s without use", idle_for(sh).as_secs());
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_catch_up;
#[cfg(test)]
mod tests_colors;
#[cfg(test)]
mod tests_objects;
#[cfg(test)]
mod tests_people;
#[cfg(test)]
mod tests_sensitive;
#[cfg(test)]
mod tests_similar;
#[cfg(test)]
mod tests_text;
