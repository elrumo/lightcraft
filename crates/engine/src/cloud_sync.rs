//! Self-hosted sync: this library shared with the user's other devices through a LightCraft
//! server (`apps/lightcraft-server`, `docs/sync.md`). The rules — one order kept by the server,
//! a keyed outbox, merges, device-local state — are in [`lightcraft_catalog::sync`]; this is the
//! device side:
//!
//! - **What to send next and what came back** ([`Session::sync_tasks`], [`Session::sync_done`])
//!   without doing any I/O: the host runs the [`Task`]s (natively [`run`] on a worker thread, the
//!   browser with `fetch`), so a slow network never blocks the UI. [`Session::sync_now`] runs
//!   them in place (CLI, tests).
//! - **Pixels by content hash.** This device uploads the originals it has, with a smart preview
//!   and a mini preview (≤ 512 px) it builds from each. It downloads the mini previews of the
//!   other photos as the grid shows them (thumbnails, rendered here with the current edits; all
//!   of them with [`SyncConfig::all_previews`]), the smart preview of the photo being looked at and
//!   of everything made available offline, and originals when asked to keep them. A downloaded original becomes the photo's file on this device. A photo
//!   whose file isn't here renders from the best of those it has ([`crate::media::SourceRef::Synced`]).
//!
//! - **Presets** are one document on the server (`/api/presets`, versioned). A device sends its
//!   user presets when they change, and merges the server's by preset id against the copy both
//!   last agreed on ([`merge_presets`]), so a preset deleted on one device stays deleted. What a
//!   device leaves out of the server's document (past the most it holds, or not readable as a preset)
//!   goes back with what it sends, so leaving something out never deletes it on the other devices.
//!
//! Files in the library: `sync.json` ([`SyncConfig`]), `sync.changes` (changes the server hasn't
//! acknowledged; written before the op log; [`OUTBOX`] before HB-629, [`OLD_OUTBOX`] before HB-279), `sync.uploaded`
//! (content hashes the server has) and `sync.presets` (the user presets as last synced).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use lightcraft_catalog::join::{self, Counts};
use lightcraft_catalog::journal::SYNC_VERSION;
use lightcraft_catalog::sync::{Outbox, PATH_PREFIX, Pushed, Subject, carry_local, original_path, proto};
use lightcraft_catalog::{AlbumId, Catalog, Op, Photo, PhotoId, Source, Store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use web_time::Instant;

use crate::{EngineError, Result, Session};

mod docs;
mod evict;
#[cfg(not(target_arch = "wasm32"))]
mod flow;
mod leave;
mod offline;
mod open;
mod presence;
#[cfg(not(target_arch = "wasm32"))]
mod rebuild;
mod release;
mod shares;
mod watch;

pub(crate) use docs::{shared_doc_key, shared_doc_names};
pub use offline::{Connection, OfflineItem, OfflineItems, OfflineRemoval, OfflineRow, OfflineScope, OfflineStatus, Stage, Stages};
pub use shares::{SHARE_PASSWORD_MAX, SHARE_PASSWORD_MIN, ShareOptions};

pub const CONFIG: &str = "sync.json";
/// How the names of the safety copies of a library's catalog begin (`catalog-before-sync-<time>.snap`, `catalog-before-signout-…`): each
/// opens as the library that was, with the files it names.
pub(crate) const SAFETY_COPY: &str = "catalog-before-";
/// The queue of changes waiting for the server ([`Outbox::read_file`]): the queue whole as its first line, then a
/// line for each save of what it changed, so a change costs a line, not the whole queue written again (HB-629: a big
/// batch of changes in a big queue rewrote all of it for each one). Written whole again once the lines outweigh it
/// (and 1 MiB), or after a save cut short. Builds from before HB-629 keep their queue whole in
/// [`OUTBOX`], those from before HB-279 in [`OLD_OUTBOX`]: neither reads this file.
pub const QUEUE: &str = "sync.changes";
/// The lines appended to [`QUEUE`] grow to at least this before it is written whole again.
const QUEUE_LINES_MIN: u64 = 1 << 20;
/// Where builds from HB-279 to HB-629 keep the queue, whole. Read once, its changes going after [`QUEUE`]'s (a device
/// back from such a build), then left empty, which such a build reads as nothing waiting: the changes waiting stay in
/// its library, and go once a later build runs again. Builds from before HB-270 call its form (a photo as `[id, rev]`)
/// damaged, which reloads the library and drops the photos waiting to go (HB-279): under its own name, no such build
/// reads it.
pub const OUTBOX: &str = "sync.queue";
/// Where builds from before HB-279 keep the queue, read and left empty as [`OUTBOX`] is.
pub const OLD_OUTBOX: &str = "sync.outbox";
/// An empty queue in the form every build reads.
const EMPTY_OUTBOX: &[u8] = br#"{"entries":[],"rev":0}"#;
pub const UPLOADED: &str = "sync.uploaded";
pub const PRESETS: &str = "sync.presets";
/// The other shared documents as last synced (the base of their merges), by name.
pub const DOCS: &str = "sync.docs";
/// User presets a device holds at most (the server's document is untrusted input): about ten
/// Lightroom collections imported whole (one is ~11 000 presets). The device's own presets always
/// stay; what is left out of the server's is sent back as it came ([`Session::presets_to_send`]).
const PRESETS_MAX: usize = 100_000;
/// A synced preset's id is this long at most.
const PRESET_ID_MAX: usize = 200;

/// Signing in to a server whose library this one isn't a copy of (the server was set up again,
/// or the user's library there was replaced).
const NOT_THIS_LIBRARY: &str = "this library is a copy of another library on that server (was the server set up again?): \
     remove it from this device (Settings › Sync) and sign in again, or sign in from a new library (Settings › General › Open Library…; \
     in a browser, open the server's address with ?reset)";

/// How often the server is asked for other devices' changes.
pub const POLL: Duration = Duration::from_secs(5);
/// ...and the longest wait between two asks once nothing has come or gone for a while. A request every few seconds
/// keeps a phone's radio awake for as long as the app is open, so a quiet device asks less and less often, and goes
/// back to [`POLL`] the moment something moves ([`pull_gap`]).
const POLL_IDLE: Duration = Duration::from_secs(30);
/// Longest wait between retries after a failure (network down, server away).
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// The least time between two switches of the server address (a batch of failed requests switches once).
const SWITCH_PAUSE: Duration = Duration::from_secs(5);
/// How long the second address is used before the first is tried again.
const PRIMARY_RETRY: Duration = Duration::from_secs(300);
/// A missing or failed photo file is tried again after this long.
const BLOB_RETRY: Duration = Duration::from_secs(60);
/// Ops per push / pull.
const PUSH_LIMIT: usize = 500;
/// With more changes than this refused ([`SyncState::push_refused`]) the server refuses more than a few values it doesn't
/// know: the ones left are tried at the pace of a failure.
const REFUSED_MANY: usize = 200;
const PULL_LIMIT: usize = 2000;
/// Photos per page when reading the server's library (the server also keeps a page to ~8 MiB).
const SNAPSHOT_PAGE: usize = 2000;
/// Photo file transfers at a time.
const BLOB_PARALLEL: usize = 4;
/// Downloaded originals are checked against their budget this often (and right after one arrives).
const EVICT_EVERY: Duration = Duration::from_secs(60);
/// What the smart previews of photos not kept offline may take unless the user says otherwise, in MB: about 5,000 photos.
pub const SMART_BUDGET_MB: u64 = 5_000;
/// The server's storage numbers are asked for at most this often (it walks every photo file).
const USAGE_EVERY: Duration = Duration::from_secs(20);
/// What the server is doing (scans, previews…) is asked for this often while someone looks.
const ACTIVITY_EVERY: Duration = Duration::from_secs(2);
/// The other devices' work (`GET /api/activity` → `devices`) is shown while the answer is this fresh: someone looking
/// asks every [`ACTIVITY_EVERY`], so an answer older than this means the server stopped answering, and the rows go.
const DEVICES_FRESH: Duration = Duration::from_secs(10);
/// Long edge of the mini preview.
pub const MINI_EDGE: usize = 512;
/// A grid cell's mini preview is wanted while the cell asks for it again within this many sync
/// steps (frames): one scrolled out of the grid's reach isn't downloaded. (A cell that is drawn asks
/// every frame, see [`Session::note_thumb_ask`].)
const ASK_TICKS: u64 = 30;
/// A preview the server said it is building is asked for again after this long (it builds the ones a
/// device asks for before the rest, so it takes seconds, not the minute of [`BLOB_RETRY`]).
pub(crate) const BUILDING_RETRY: Duration = Duration::from_secs(4);
/// What a mini preview is taken to weigh before the server says what its own weigh.
const MINI_BYTES_GUESS: u64 = 60_000;
/// The server's id spaces stay below this, so ids remain exact in JSON numbers read by
/// JavaScript (`space << 32 | n` < 2^53).
pub const MAX_SPACE: u32 = (1 << 21) - 1;

/// [`SyncConfig::read_as`] of a build from before it was noted: the last sync format of those.
const READ_AS_BEFORE_NOTED: u32 = 25;

/// This library's sync settings (`sync.json`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SyncConfig {
    /// The server's URL (`https://photos.example.com`).
    pub server: String,
    /// A second address of the same server (a local one at home, an external one away): used while `server` gets no
    /// answer. Empty: none. (Written only when there is one: every other `sync.json` stays as it was.)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub fallback_server: String,
    pub user: String,
    /// This device's token; empty when signed out.
    pub token: String,
    pub device: u64,
    /// The id space this device allocates new ids in.
    pub space: u32,
    /// The server library this one is a copy of (empty: never synced).
    pub library: String,
    /// The newest server op applied here.
    pub cursor: u64,
    /// How long the catalog log was (its op count) when this file was last written: everything pulled up to
    /// `cursor` was in it. A log found shorter at the next open lost changes the cursor counts as here, and the
    /// server's library is read again (`Session::sync_opened`). 0: not known (an older build wrote the file).
    pub logged: u64,
    /// The sync format of the build that has read this library from the server ([`SYNC_VERSION`]). A build that didn't
    /// know a field dropped it, so after an update of the app the library is read again if the server's format is newer
    /// than this. 0: a build from before this was noted (format 25 or older).
    pub read_as: u32,
    /// Kept on this device even offline: smart previews (and originals with
    /// [`SyncConfig::store_originals`]).
    pub offline_albums: Vec<AlbumId>,
    pub offline_photos: Vec<PhotoId>,
    /// Photos of an offline album taken out of offline use one by one (`photo.makeAvailableOffline` off): the album
    /// keeps the rest. Only photos an offline album still holds are listed, and never one of `offline_photos`.
    pub offline_excluded: Vec<PhotoId>,
    /// The offline albums that keep their photos' originals here too, not only the smart previews ("everything, including
    /// originals"): the originals of what such an album holds at any time come down, the ones it gains later too. Only
    /// albums of `offline_albums` are listed. (Written only when there are some: every other `sync.json` stays as it was.)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub offline_originals: Vec<AlbumId>,
    /// The photos of `offline_photos` whose originals are kept here too. (Written only when there are some, as above.)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub offline_photo_originals: Vec<PhotoId>,
    /// The offline albums whose downloads wait until the user goes on with them, and whether those of `offline_photos` do.
    /// (Written only when some are.)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub offline_paused: Vec<AlbumId>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub offline_photos_paused: bool,
    /// Keep the original of every photo on this device too (not just the ones available offline).
    pub store_originals: bool,
    /// The most the originals downloaded from the server may take on this device, in MB: the ones used longest
    /// ago are deleted beyond it (never one the server doesn't have, one that is open, selected or available
    /// offline; not at all with [`SyncConfig::store_originals`]). `None`: no limit.
    pub originals_budget_mb: Option<u64>,
    /// The most the smart previews of photos not kept offline may take on this device, in MB, as the user set it (0: no
    /// limit). `None`: [`SMART_BUDGET_MB`]. Read it with [`SyncConfig::smart_limit_mb`]. (Written only when set.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smart_budget_mb: Option<u64>,
    /// Don't talk to the server for now (File → Pause Syncing).
    pub paused: bool,
    /// Let the server build the previews of the originals this device uploads, instead of building them here
    /// (a phone saves its battery and memory; a browser tab its main thread, where decoding a large raw takes
    /// seconds). `None`: the platform's default, which is on for iOS and the browser.
    pub server_previews: Option<bool>,
    /// Download the mini previews of every photo, not only of the ones the grid shows (browsing
    /// offline, at the cost of the disk space [`Session::sync_previews_left`] estimates).
    pub all_previews: bool,
    /// Version of the server's presets document this device last synced with.
    pub presets_version: u64,
    /// The same for the other shared documents ([`docs`]), by name.
    pub docs_versions: std::collections::BTreeMap<String, u64>,
    /// The server's library being read into this one page by page, shown as it arrives.
    pub filling: Option<Filling>,
    /// Signing out: what this device still has to send is being sent, and the device keeps its token until it is
    /// (`leave.rs`). Then it signs out on the server and the library is emptied.
    pub leaving: bool,
    /// The wipe's own marker: the library is being emptied after signing out. Written before anything is removed, so
    /// opening the library finishes a wipe that was cut short. Nothing else sets it.
    pub wiping: bool,
    /// The queue couldn't be read ([`OUTBOX`] damaged, or written by a later build): once this device has pulled
    /// up to the server's head, the server's library is read and the photos here it lacks are queued again
    /// ([`Outbox::requeue_missing`]). Kept here, as the queue is written over before then. (Written only when set:
    /// every other `sync.json` stays as it was.)
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub requeue: bool,
    /// What a server from before format 28 dropped of the edits older builds sent was looked for once
    /// ([`Session::send_dropped`]): this build holds such edits back until the server can keep them.
    pub dropped_sent: bool,
}

/// A device joining a server's library with no photos of its own takes the server's: each page
/// of it goes into the library as it arrives ([`SyncConfig::filling`]), so its photos show (and
/// their previews download) while the rest comes, and a read carries on after a restart.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Filling {
    /// The copy of the server's library read: the op it is at.
    pub seq: u64,
    /// Where the next page starts; `None`: from the first page (the copy was gone).
    pub next: Option<String>,
    /// Photos read so far, and in the server's library.
    pub read: usize,
    pub total: usize,
    /// Read again from the first page: changes made here meanwhile are made again at the end.
    pub restarted: bool,
}

impl SyncConfig {
    /// The most the smart previews of photos not kept offline may take on this device, in MB (`None`: no limit): the ones
    /// used longest ago are deleted beyond it (`evict.rs`).
    pub fn smart_limit_mb(&self) -> Option<u64> {
        Some(self.smart_budget_mb.unwrap_or(SMART_BUDGET_MB)).filter(|mb| *mb > 0)
    }

    /// Whether the server builds the previews of what this device uploads ([`SyncConfig::server_previews`]).
    pub fn server_builds_previews(&self) -> bool {
        self.server_previews.unwrap_or(cfg!(any(target_os = "ios", target_arch = "wasm32")))
    }
}

/// Where a host without a previews folder (the browser) keeps synced photo files: storage keys
/// `<prefix><hash>.lcsp` / `.lcsm` for the smart and mini previews, `originals/<hash>` for
/// originals (the web build's own layout). The host fills in what its storage holds and keeps
/// `originals` up to date as photos are added there.
#[derive(Clone, Debug, Default)]
pub struct BrowserStore {
    pub prefix: String,
    /// Preview file names stored (`<hash>.lcsp`, `<hash>.lcsm`).
    pub proxies: HashSet<String>,
    /// Content hashes of the originals stored.
    pub originals: HashSet<String>,
}

impl BrowserStore {
    pub fn original_key(hash: &str) -> String {
        format!("originals/{hash}")
    }
}

/// A photo file kept on the server, by content hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Blob {
    Original,
    Smart,
    Mini,
}

impl Blob {
    pub fn name(self) -> &'static str {
        match self {
            Blob::Original => "original",
            Blob::Smart => "smart",
            Blob::Mini => "mini",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Empty,
    Json(String),
    /// The contents of a file (a catalog path: the host reads it).
    File(String),
    /// The rest of a file from byte `offset` (an upload the server has the start of), sent with
    /// `Content-Range: bytes <offset>-<last>/<length>`. An offset at or past the end sends the whole file.
    FileFrom(String, u64),
}

/// Something for the host to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Task {
    /// An HTTP request with `Authorization: Bearer <token>`. `save_to`: write the response body
    /// there (atomically, only on success) instead of returning it.
    Http { id: u64, method: &'static str, url: String, token: String, body: Body, save_to: Option<String> },
    /// Build a photo's smart and mini previews from its original (decodes it: run it off the UI
    /// thread; natively [`build_proxies`]).
    /// `catalogued`: the size the photo is catalogued with ([`crate::media::Catalogued`]), for the frame its raw is
    /// developed in.
    Proxies { id: u64, original: String, smart: String, mini: String, catalogued: crate::media::Catalogued },
}

impl Task {
    pub fn id(&self) -> u64 {
        match self {
            Task::Http { id, .. } | Task::Proxies { id, .. } => *id,
        }
    }
}

/// A finished task: the HTTP status (0: no answer, `body` says why) and the response body.
#[derive(Clone, Debug, PartialEq)]
pub struct Done {
    pub id: u64,
    pub status: u16,
    pub body: String,
}

impl Done {
    pub fn failed(id: u64, why: impl Into<String>) -> Done {
        Done { id, status: 0, body: why.into() }
    }
    pub(crate) fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Task ids are unique in the process: an answer for a library that was closed meanwhile is
/// never mistaken for one of the next library's.
static NEXT_TASK: AtomicU64 = AtomicU64::new(1);

/// The request in flight that orders the library (one at a time).
#[derive(Debug)]
enum Control {
    /// (kept to try again when the server can't be reached)
    Login(proto::Login),
    Snapshot,
    Pull,
    Push(Pushed),
    GetPresets,
    /// (what was sent)
    PutPresets(Vec<Value>),
    /// A shared document ([`docs`]) by name, and what was sent.
    GetDoc(String),
    PutDoc(String, Vec<Value>),
}

impl Control {
    /// What the request is, for the slow-step line.
    fn name(&self) -> &'static str {
        match self {
            Control::Login(_) => "sign-in",
            Control::Snapshot => "library download",
            Control::Pull => "pull",
            Control::Push(_) => "push",
            Control::GetPresets | Control::PutPresets(_) => "presets",
            Control::GetDoc(_) | Control::PutDoc(..) => "shared document",
        }
    }
}

/// A photo file transfer step. Uploads go original → proxies → smart → mini, one step at a time.
#[derive(Clone, Debug, PartialEq)]
enum Job {
    /// Does the server have the original?
    Head {
        key: String,
        path: String,
        id: PhotoId,
    },
    Put {
        key: String,
        blob: Blob,
        path: String,
        id: PhotoId,
        /// The server already has this many bytes of the file (an upload that broke): send the rest.
        offset: u64,
    },
    Proxies {
        key: String,
        path: String,
        id: PhotoId,
    },
    Get {
        key: String,
        blob: Blob,
        dest: String,
        id: PhotoId,
    },
}

impl Job {
    /// Whether the job sends (`true`) or fetches, what file it moves (`original`, `smart preview`, `preview`
    /// or `building previews`) and whose it is.
    fn what(&self) -> (bool, &'static str, PhotoId) {
        match self {
            Job::Head { id, .. } | Job::Put { blob: Blob::Original, id, .. } => (true, "original", *id),
            Job::Put { blob, id, .. } => (true, if *blob == Blob::Smart { "smart preview" } else { "preview" }, *id),
            Job::Proxies { id, .. } => (true, "building previews", *id),
            Job::Get { blob, id, .. } => (
                false,
                match blob {
                    Blob::Original => "original",
                    Blob::Smart => "smart preview",
                    Blob::Mini => "preview",
                },
                *id,
            ),
        }
    }

    /// What a job moves: one transfer at a time per file.
    fn target(&self) -> String {
        match self {
            Job::Head { key, .. } | Job::Put { key, .. } | Job::Proxies { key, .. } => format!("up:{key}"),
            Job::Get { dest, .. } => dest.clone(),
        }
    }
}

/// A library with photos signed in to a server that has a library already: two libraries that
/// never met, whose ids name different photos. Nothing syncs until the user chooses what to do
/// ([`Session::sync_resolve`]); the server's library waits here, as it was when fetched.
struct Conflict {
    snapshot: proto::Snapshot,
    info: ConflictInfo,
    /// Files this library and the server's have under different content hashes ([`same_files`]), found when the
    /// choice came up: joined, they are one photo.
    same: HashMap<String, String>,
}

/// What the sign-in choice is about: this library and the server's.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictInfo {
    /// The server (`photos.example.com`) and the user signed in as.
    pub server: String,
    pub user: String,
    /// This library, as joining would carry it over.
    pub here: Counts,
    /// The server's library.
    pub there: Counts,
    /// Photos both have (the same file): joining keeps them once.
    pub shared: usize,
}

/// What to do about a [`ConflictInfo`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// Add this library's photos, edits and albums to the server's library (and get the server's).
    Upload,
    /// Replace this library with the server's (a copy of this one is kept).
    UseServer,
    /// Don't sync: sign out and leave this library as it is.
    Cancel,
}

impl Resolution {
    /// `upload` / `useServer` / `cancel` (the `sync.resolveConflict` parameter).
    pub fn parse(s: &str) -> Option<Resolution> {
        match s.trim().to_ascii_lowercase().as_str() {
            "upload" | "merge" | "join" => Some(Resolution::Upload),
            "useserver" | "replace" | "server" => Some(Resolution::UseServer),
            "cancel" | "signout" | "keep" => Some(Resolution::Cancel),
            _ => None,
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            Resolution::Upload => "upload",
            Resolution::UseServer => "useServer",
            Resolution::Cancel => "cancel",
        }
    }
}

/// Sync state of an open library (signed in, or signed out after syncing).
pub struct SyncState {
    pub config: SyncConfig,
    /// What [`QUEUE`] lacks of it, the outbox knows ([`Outbox::unsaved`]).
    pub outbox: Outbox,
    /// [`QUEUE`]'s first line (the queue whole) and the lines appended after it, in bytes. `None`: it is written
    /// whole next (it wasn't written yet, ends in a save cut short, or an append failed part way).
    queue_size: Option<(u64, u64)>,
    /// [`OUTBOX`] or [`OLD_OUTBOX`] still hold changes (they are in `outbox` now): emptied once [`QUEUE`] is written.
    old_outbox_left: bool,
    /// Content hashes the server has (all three files).
    pub(crate) uploaded: HashSet<String>,
    /// A sign-in waiting to be sent (the password is never saved).
    login: Option<proto::Login>,
    /// The catalog format the server keeps, from its last answer to a pull (`Some(0)`: a server older than the field).
    pub(crate) server_format: Option<u32>,
    /// The content hashes the server checks originals against ([`proto::Ops::hash`]), from its last answer to a pull.
    pub(crate) server_hash: Option<u32>,
    control: Option<(u64, Control)>,
    jobs: HashMap<u64, Job>,
    /// Requests beside the library's own sync (search by description through the server): what
    /// each one is for, and the ones waiting to be handed to the host.
    pub(crate) aux: HashMap<u64, crate::vision::Aux>,
    pub(crate) aux_ready: VecDeque<Task>,
    /// Upload steps ready to go (the next step of a finished one).
    ready: VecDeque<Job>,
    /// When to pull next (`None`: now).
    pull_at: Option<Instant>,
    /// The last sign of life: a change came from the server or went to it, the app came to the front, a photo shown
    /// on two devices moved. The longer ago, the longer the wait between pulls ([`pull_gap`]).
    lively: Instant,
    /// After a failure: not before then.
    retry_at: Option<Instant>,
    backoff: Duration,
    /// Changes the next push takes at most: [`PUSH_LIMIT`], fewer while a change the server refuses is looked for
    /// ([`SyncState::push_refused`]).
    push_limit: usize,
    /// Why the server refused the last change it did.
    refusal: &'static str,
    /// Every change still queued waits for an update of the server or of this app ([`SyncState::waits_for`]).
    waits: bool,
    /// The server gets no answer at `config.server` and `config.fallback_server` is used instead (not saved: each
    /// launch starts at the first address), and when the address last changed.
    on_fallback: bool,
    switched_at: Option<Instant>,
    /// Pulled during a slider drag: applied once it ends.
    held: Vec<(u64, Op)>,
    held_snapshot: Option<proto::Snapshot>,
    needs_snapshot: bool,
    /// The server's library read so far, while it is read in pages (its `next` is where to go on).
    reading: Option<proto::Snapshot>,
    /// Photo files whose transfer failed: not tried again before then.
    blob_retry: HashMap<String, Instant>,
    /// Previews the server said it is building (answer `previews: "queued"`): not asked for again before
    /// then. Not a failure: nothing is shown as one. The ones kept offline are planned again when their wait is over
    /// ([`SyncState::replan_at`]); the grid asks for its own.
    building: HashMap<String, Instant>,
    /// When to make the plan again: a preview it left out, being built, is due.
    replan_at: Option<Instant>,
    /// Why a photo's file didn't come the last time, until it does ([`offline::Failure`]).
    failures: HashMap<String, offline::Failure>,
    /// The last request that orders the library got no answer at all: no network, or the server is away.
    unreachable: bool,
    /// Downloads told to stop, by request ([`open`]): no longer counted, and no failure when they end.
    pub(crate) stopping: HashSet<u64>,
    /// The photo on screen and those beside it, as a frontend says ([`Session::sync_show`]; `None`: it doesn't say),
    /// and the one that was open at the last step.
    focus: Option<open::Focus>,
    opened: Option<PhotoId>,
    /// What the offline files measured so far take, by path.
    sizes: HashMap<String, u64>,
    /// Originals the server refused (not the file their hash says): not sent again this session.
    refused: HashSet<String>,
    /// Originals asked for (by content hash).
    want_originals: HashSet<String>,
    error: Option<String>,
    /// What the transfer plan was made for (catalog revision, settings changes). It holds the uploads,
    /// the smart previews of what is kept offline and the originals to download; the active photo's
    /// smart preview and the grid's mini previews are [`SyncState::urgent`], asked for every step.
    planned: Option<(u64, u64)>,
    plan: VecDeque<Job>,
    /// Bumped when what to keep offline changes.
    plan_gen: u64,
    /// With [`SyncConfig::all_previews`]: every mini preview missing here, and what that list was made
    /// for (the number of photos, `minis_gen`). Not made again for each edit, as the plan is: it
    /// takes a while in a big library.
    minis: VecDeque<Job>,
    minis_planned: Option<(usize, u64)>,
    minis_gen: u64,
    /// Mini previews of that list whose download failed: back in it once their wait is over.
    minis_failed: Vec<(Instant, Job)>,
    /// The active photo's smart preview and the mini previews the grid asks for, most recent first,
    /// that haven't started.
    urgent: Vec<Job>,
    /// Mini previews still missing here, as last counted (photos in the library then, count; less
    /// one for each that came since): see [`Session::sync_previews_left`].
    minis_left: Option<(usize, usize)>,
    /// File names in the proxies folder (read once, then kept up to date).
    have: Option<HashSet<String>>,
    /// An original arrived: renders that failed for want of it are tried again.
    landed: bool,
    /// When downloaded originals are next checked against their budget (`None`: now).
    evict_at: Option<Instant>,
    /// Bytes of smart previews that may still arrive before the previews folder is measured against its limit again
    /// (`None`: now), and the measuring under way ([`Session::limit_smart`]).
    smart_room: Option<u64>,
    smart_look: Option<std::thread::JoinHandle<Vec<evict::SmartFile>>>,
    /// The photo whose files were last marked as used ([`Session::touch_active`]).
    touched: Option<PhotoId>,
    written_config: String,
    /// The user presets as last synced (the base of [`merge_presets`]).
    presets_base: Vec<Value>,
    presets_base_dirty: bool,
    /// The presets document's version on the server, as the last pull said.
    presets_remote: u64,
    /// The presets differ from the last synced copy: send them.
    presets_changed: bool,
    /// Which presets.json write was last compared.
    presets_seen: Option<u64>,
    /// The other shared documents ([`docs`]): the copy both sides last agreed on and what's new, by name.
    docs: std::collections::BTreeMap<String, docs::DocState>,
    docs_base_dirty: bool,
    /// Which prefs.json write was last compared.
    docs_seen: Option<u64>,
    /// Signing in to a server that has a library when this one has photos: combine the two
    /// ([`lightcraft_catalog::merge`]) instead of refusing. Only for this sign-in.
    merge: bool,
    /// What the last merge of this library into the server's found and did.
    merged: Option<lightcraft_catalog::merge::MergeReport>,
    /// Album links ([`shares`]).
    shares: shares::ShareState,
    /// Photos whose previews this device is building again (Rebuild Previews).
    #[cfg(not(target_arch = "wasm32"))]
    rebuild: Option<rebuild::Handle>,
    /// What the server says this library takes there, when it said so, and the request in flight.
    usage: Option<proto::Usage>,
    usage_at: Option<Instant>,
    usage_task: Option<u64>,
    /// Why the last answer wasn't one (the numbers above are older than that).
    usage_error: Option<String>,
    /// Someone is looking (Settings ▸ Sync, `sync.usage`): ask again once the last answer is old.
    usage_wanted: bool,
    /// What the server says it is doing for this user, when it said so, and the request in flight.
    activity: Option<proto::Activity>,
    activity_at: Option<Instant>,
    activity_task: Option<u64>,
    activity_error: Option<String>,
    /// Someone is looking (the cloud popover, `sync.activity`): ask again soon.
    activity_wanted: bool,
    /// Photos uploaded and files downloaded since the queue was last empty (progress "12 of 56").
    up_done: usize,
    down_done: usize,
    /// Signed in to a server whose library this one has to be joined to or replaced by: waiting for the user.
    conflict: Option<Conflict>,
    /// Why the last photo file transfer failed (a full disk on the server, a refused file); cleared by the next that works.
    transfer_error: Option<String>,
    /// While signing out ([`SyncConfig::leaving`]): the activity stack's row (cancelling it stays signed in), how many
    /// photos still had to be sent when last counted and when, and the most that was left at once (the row's whole).
    signout: Option<crate::activity::TaskGuard>,
    unsent: Option<(Instant, usize)>,
    signout_peak: usize,
    /// Syncing was paused when the wait began (it is paused again if the wait is cancelled).
    signout_paused: bool,
    /// Which of the account's other devices show the same photo ([`presence`]).
    presence: presence::Client,
    /// The pull held open at the server ([`watch`]).
    watch: watch::Watch,
}

/// The catalog format that added the Hidden album (`Op::SetHidden`, `Photo.hidden`).
const HIDDEN_FORMAT: u32 = 11;

/// The catalog format that added [`lightcraft_catalog::Photo::origin`] (Keep Originals Where They Are).
const ORIGIN_FORMAT: u32 = 14;

/// The catalog format that added hidden albums and albums left out of All Photos (`Op::SetAlbumHidden`,
/// `Op::SetAlbumLeftOut`).
const ALBUM_VEIL_FORMAT: u32 = 22;

impl Session {
    /// Photos added now keep their original where it is: Keep Originals Where They Are is on (or the library's photos live
    /// in the photo library), and the sync server
    /// (when signed in) keeps origins. An older server would drop a photo's origin, and this device would upload the
    /// original after its next reload from that server, so such a server gets originals as before.
    pub fn keeps_in_place(&self) -> bool {
        let old_server = self.sync.as_ref().is_some_and(|st| st.signed_in() && st.server_format.is_some_and(|f| f < ORIGIN_FORMAT));
        (self.keep_in_place || self.photo_library_home) && !old_server
    }

    /// Do files hashed now get the old content hash (HB-532)? While signed in to a server that checks originals only
    /// against it ([`proto::Ops::hash`]; also before its first answer), which would refuse an original named by the new
    /// one, as Keep Originals Where They Are keeps to an older server's ways.
    pub fn new_files_get_old_hash(&self) -> bool {
        self.sync.as_ref().is_some_and(|st| st.signed_in() && st.server_hash.is_none_or(|h| h < proto::HASH_XXH3))
    }

    /// This library's content hashes, for hashing a file now ([`crate::import::known_hashes`]): a file the library has
    /// keeps the hash it has here.
    pub fn known_hashes(&self) -> lightcraft_preview::KnownHashes {
        crate::import::known_hashes(&self.catalog, self.new_files_get_old_hash(), |_| true)
    }

    /// [`Session::known_hashes`] for probing the file at `path` alone: only the photos of its size (a library may hold
    /// millions; all of them when its size can't be asked).
    pub fn known_hashes_for(&self, path: &str) -> lightcraft_preview::KnownHashes {
        match std::fs::metadata(path) {
            Ok(m) => crate::import::known_hashes(&self.catalog, self.new_files_get_old_hash(), |n| n == m.len()),
            Err(_) => self.known_hashes(),
        }
    }

    /// The origin a photo of `kind` added now gets ([`Session::keeps_in_place`]; `None` = the library takes care of
    /// its original as before).
    pub(crate) fn new_origin(&self, kind: lightcraft_catalog::OriginKind, cloud: Option<String>) -> Option<lightcraft_catalog::Origin> {
        let device = self.sync.as_ref().filter(|st| st.signed_in()).map_or(0, |st| st.config.device);
        self.keeps_in_place().then_some(lightcraft_catalog::Origin { kind, cloud, device })
    }
}

/// Why hiding photos waits for the sync server.
const SERVER_TOO_OLD_FOR_HIDDEN: &str =
    "Update LightCraft Server before hiding photos: this server can't keep them hidden, so they would show on your other devices";

/// Refuse to hide photos while signed in to a server that can't keep them hidden (an older catalog format).
pub(crate) fn check_server_keeps_hidden(s: &Session) -> crate::Result<()> {
    match s.sync.as_ref() {
        Some(st) if st.signed_in() && st.server_too_old_for_hidden() => Err(crate::EngineError::Other(SERVER_TOO_OLD_FOR_HIDDEN.into())),
        _ => Ok(()),
    }
}

/// Why hiding an album, or leaving one out of All Photos, waits for the sync server.
const SERVER_TOO_OLD_FOR_ALBUM_VEILS: &str = "Update LightCraft Server before hiding albums or leaving them out of All Photos: this server can't keep the setting, so their photos would show on your other devices";

/// Why changes wait while the rest syncs: the server can't keep what is in them (it is of an older format, or refused them).
const WAITS_FOR_SERVER: &str =
    "Some of your changes use something this server is too old for. They are safe on this device and go once the server is updated. The rest syncs.";
/// The same for changes the server refuses from this build (`426`): they would take out what a newer one set.
const WAITS_FOR_APP: &str = "Some of your changes are to photos edited in a newer version of the app. They are safe on this device and go once this app is updated. The rest syncs.";
/// The same for a change too large for the server, or for what stands in front of it (`413`).
const TOO_LARGE: &str = "Some of your changes are too large for this server. They are safe on this device. The rest syncs.";
/// Why nothing syncs: the library has a value only a newer build knows. Leaving out what it can't read would let this
/// device's next edit of the photo undo it for everyone.
const APP_TOO_OLD: &str =
    "Your library has changes from a newer version of the app. Update this app to sync again. Until then your own changes are safe on this device.";

/// Refuse to hide an album or leave one out of All Photos while signed in to a server that can't keep that (an
/// older catalog format).
pub(crate) fn check_server_keeps_album_veils(s: &Session) -> crate::Result<()> {
    match s.sync.as_ref() {
        Some(st) if st.signed_in() && st.server_too_old_for_album_veils() => Err(crate::EngineError::Other(SERVER_TOO_OLD_FOR_ALBUM_VEILS.into())),
        _ => Ok(()),
    }
}

impl SyncState {
    /// The server answered a pull and keeps a catalog format older than hidden albums'.
    fn server_too_old_for_album_veils(&self) -> bool {
        self.server_format.is_some_and(|f| f < ALBUM_VEIL_FORMAT)
    }

    /// The catalog format the server keeps (this build's own until it has answered a pull).
    fn keeps_format(&self) -> u32 {
        self.server_format.unwrap_or(SYNC_VERSION)
    }

    /// A change waits that the server can keep: those a newer format brought stay queued until the server is updated.
    fn has_changes_to_send(&self, catalog: Option<&Catalog>) -> bool {
        self.outbox.has_for(self.keeps_format(), catalog)
    }

    /// The server answered a pull and keeps a catalog format older than the Hidden album's.
    fn server_too_old_for_hidden(&self) -> bool {
        self.server_format.is_some_and(|f| f < HIDDEN_FORMAT)
    }

    pub(crate) fn new(config: SyncConfig) -> SyncState {
        SyncState {
            config,
            outbox: Outbox::default(),
            queue_size: None,
            old_outbox_left: false,
            uploaded: HashSet::new(),
            login: None,
            server_format: None,
            server_hash: None,
            control: None,
            jobs: HashMap::new(),
            aux: HashMap::new(),
            aux_ready: VecDeque::new(),
            ready: VecDeque::new(),
            pull_at: None,
            lively: Instant::now(),
            retry_at: None,
            backoff: Duration::from_secs(1),
            push_limit: PUSH_LIMIT,
            refusal: WAITS_FOR_SERVER,
            waits: false,
            on_fallback: false,
            switched_at: None,
            held: Vec::new(),
            held_snapshot: None,
            needs_snapshot: false,
            reading: None,
            blob_retry: HashMap::new(),
            building: HashMap::new(),
            replan_at: None,
            failures: HashMap::new(),
            unreachable: false,
            stopping: HashSet::new(),
            focus: None,
            opened: None,
            sizes: HashMap::new(),
            refused: HashSet::new(),
            want_originals: HashSet::new(),
            error: None,
            planned: None,
            plan: VecDeque::new(),
            plan_gen: 0,
            minis: VecDeque::new(),
            minis_planned: None,
            minis_gen: 0,
            minis_failed: Vec::new(),
            urgent: Vec::new(),
            minis_left: None,
            have: None,
            landed: false,
            evict_at: None,
            smart_room: None,
            smart_look: None,
            touched: None,
            written_config: String::new(),
            presets_base: Vec::new(),
            presets_base_dirty: false,
            presets_remote: 0,
            presets_changed: false,
            presets_seen: None,
            docs: Default::default(),
            docs_base_dirty: false,
            docs_seen: None,
            merge: false,
            merged: None,
            shares: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            rebuild: None,
            usage: None,
            usage_at: None,
            usage_task: None,
            usage_error: None,
            usage_wanted: false,
            activity: None,
            activity_at: None,
            activity_task: None,
            activity_error: None,
            activity_wanted: false,
            up_done: 0,
            down_done: 0,
            conflict: None,
            transfer_error: None,
            signout: None,
            unsent: None,
            signout_peak: 0,
            signout_paused: false,
            presence: presence::Client::default(),
            watch: watch::Watch::default(),
        }
    }

    /// The wait for signing out is over without a sign-out (cancelled): back to how syncing was. What was dropped while
    /// it waited (downloads) is planned again.
    fn stop_leaving(&mut self) {
        self.config.leaving = false;
        self.config.paused = std::mem::take(&mut self.signout_paused);
        self.signout = None;
        self.unsent = None;
        self.planned = None;
        self.minis_planned = None;
    }

    /// (tests) Are the photo file transfers to be planned afresh at the next step?
    #[cfg(test)]
    pub(crate) fn plan_is_stale(&self) -> bool {
        self.planned.is_none()
    }

    /// Read a library's sync files (`None`: the library never synced). A queue that can't be read
    /// is rebuilt from the server's library ([`SyncConfig::requeue`]); a damaged `sync.json` reads
    /// as never synced.
    pub fn load(files: &mut dyn Store) -> Option<SyncState> {
        let bytes = match files.read(CONFIG) {
            Ok(b) => b?,
            Err(e) => {
                log::error!("sync: {CONFIG}: {e}");
                return None;
            }
        };
        let mut config: SyncConfig = match serde_json::from_slice(&bytes) {
            Ok(c) => c,
            Err(e) => {
                log::error!("sync: {CONFIG} is damaged ({e}); sign in again");
                return None;
            }
        };
        // nothing in it: a library that was signed out and emptied (`leave.rs` leaves `{}`) reads as one that never synced
        if config == SyncConfig::default() {
            return None;
        }
        // (a wait for what is still to be sent needs the token it sends with)
        config.leaving &= !config.token.is_empty();
        let mut st = SyncState::new(config);
        st.config.space = st.config.space.min(MAX_SPACE);
        st.written_config = serde_json::to_string_pretty(&st.config).unwrap_or_default();
        // (a queue that can't be read is rebuilt from the server's library, see `requeue`; the older files' changes go
        // after the queue's)
        for name in [QUEUE, OUTBOX, OLD_OUTBOX] {
            let Some(bytes) = files.read(name).ok().flatten() else { continue };
            match Outbox::read_file(&bytes) {
                Ok((o, first)) if name == QUEUE => {
                    st.outbox = o;
                    st.queue_size = first.map(|w| (w, (bytes.len() as u64).saturating_sub(w)));
                }
                Ok((o, _)) if o.is_empty() => {}
                Ok((o, _)) => {
                    st.outbox.append(o);
                    st.old_outbox_left = true;
                }
                Err(e) => {
                    log::error!("sync: {name} is damaged or from a later version ({e}); the photos the server lacks will be queued again");
                    st.config.requeue = true;
                    st.old_outbox_left |= name != QUEUE;
                }
            }
        }
        // (moves to the current process queued by 0.8.5 builds: bookkeeping, not edits, and a phone's queue of them
        // reached 669 MB, read at every launch and written at every save, HB-627)
        let dropped = st.outbox.drop_process_moves(lightcraft_develop::ProcessVersion::LATEST);
        if dropped > 0 {
            log::info!("sync: {dropped} queued move(s) to the current process dropped, they stay on this device");
        }
        if let Some(b) = files.read(PRESETS).ok().flatten() {
            st.presets_base = serde_json::from_slice(&b).unwrap_or_default();
        }
        st.presets_remote = st.config.presets_version;
        st.load_docs_base(files.read(DOCS).ok().flatten().as_deref());
        if let Some(b) = files.read(UPLOADED).ok().flatten() {
            st.uploaded = String::from_utf8_lossy(&b).lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
        }
        // (pending changes made before the library closed don't read the server's library again: the first pull
        // merges what other devices changed since with them, see `Session::sync_opened`, HB-630)
        // signed in but never joined to the server's library (closed while the choice at sign-in waited):
        // fetch it again, which asks again
        st.needs_snapshot |= st.config.library.is_empty() && !st.config.token.is_empty();
        // a library being filled in from the server's: the rest of it
        st.needs_snapshot |= st.config.filling.is_some();
        Some(st)
    }

    /// Signed in, or signing in (the sign-in waiting to be sent or on its way).
    pub fn signed_in(&self) -> bool {
        !self.config.token.is_empty() || self.login.is_some() || matches!(self.control, Some((_, Control::Login(_))))
    }

    /// The server has accepted this device: requests can carry its token (unlike while [`signed_in`](Self::signed_in)
    /// is only "signing in").
    pub(crate) fn has_token(&self) -> bool {
        !self.config.token.is_empty()
    }

    /// The address requests go to now: the server's, or its second one while the first gets no answer.
    fn address(&self) -> &str {
        if self.on_fallback && !self.config.fallback_server.is_empty() { &self.config.fallback_server } else { &self.config.server }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.address().trim_end_matches('/'))
    }

    /// A request got no answer: when the server has a second address, use that one now (and the first again after
    /// [`PRIMARY_RETRY`], see [`SyncState::prefer_first_address`]).
    fn try_other_address(&mut self) {
        if self.config.fallback_server.is_empty() || self.switched_at.is_some_and(|t| t.elapsed() < SWITCH_PAUSE) {
            return;
        }
        self.on_fallback = !self.on_fallback;
        self.switched_at = Some(Instant::now());
    }

    /// Back to the first address once the second has been used a while: it is the one the person gave first (a faster
    /// local one, usually), and if it still doesn't answer the next failed request comes back here.
    fn prefer_first_address(&mut self) {
        if self.on_fallback && self.switched_at.is_some_and(|t| t.elapsed() >= PRIMARY_RETRY) {
            self.on_fallback = false;
            self.switched_at = Some(Instant::now());
        }
    }

    pub(crate) fn http(&mut self, method: &'static str, path: &str, body: Body, save_to: Option<String>) -> Task {
        let id = NEXT_TASK.fetch_add(1, Ordering::Relaxed);
        Task::Http { id, method, url: self.url(path), token: self.config.token.clone(), body, save_to }
    }

    fn fail(&mut self, why: String) {
        log::warn!("sync: {why}");
        self.error = Some(why);
        self.retry_at = Some(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
    }

    /// The server refused a whole push for something in it, not saying what: a value it doesn't know (`400`, for all of it),
    /// too much of it (`413`), or an edit that would take out what a newer build set (`426`). Half as many changes go next,
    /// until the one it refuses is alone: that one waits here, and the others go.
    fn push_refused(&mut self, pushed: &Pushed, d: &Done) {
        log::warn!("sync: a push of {} change(s) was refused: {}", pushed.len(), why(d));
        self.push_limit = (pushed.len() / 2).max(1);
        if pushed.len() > 1 {
            return;
        }
        self.outbox.refuse(pushed);
        self.refusal = match d.status {
            413 => TOO_LARGE,
            426 => WAITS_FOR_APP,
            _ => WAITS_FOR_SERVER,
        };
        if self.outbox.refused() > REFUSED_MANY {
            self.fail(self.refusal.into());
        }
    }

    /// Why the changes still queued wait here, while the rest syncs (`None`: none does).
    fn waits_for(&self) -> Option<&'static str> {
        self.waits.then(|| if self.outbox.refused() > 0 { self.refusal } else { WAITS_FOR_SERVER })
    }

    fn succeeded(&mut self) {
        self.error = None;
        self.retry_at = None;
        self.backoff = Duration::from_secs(1);
    }

    fn signed_out(&mut self, why: &str) {
        log::warn!("sync: {why}");
        self.config.token.clear();
        // (a server that signs this device out while it waits to sign out leaves the library as it is: only
        // signing out with `force` ever removes what wasn't sent)
        self.config.leaving = false;
        self.signout = None;
        self.unsent = None;
        self.login = None;
        self.control = None;
        self.jobs.clear();
        self.stopping.clear();
        self.ready.clear();
        self.plan.clear();
        self.planned = None;
        self.usage_task = None;
        self.activity_task = None;
        self.presence.reset();
        self.watch.reset();
        self.conflict = None;
        self.reading = None;
        self.transfer_error = None;
        self.waits = false;
        self.error = Some(why.to_string());
    }

    /// What the server says this library takes there (as of [`SyncState::usage_age`] ago).
    pub fn usage(&self) -> Option<&proto::Usage> {
        self.usage.as_ref()
    }

    /// Why the server's last answer about storage wasn't one.
    pub fn usage_error(&self) -> Option<&str> {
        self.usage_error.as_deref()
    }

    /// How long ago the server was asked about storage (answered or not).
    pub fn usage_age(&self) -> Option<Duration> {
        self.usage_at.map(|t| t.elapsed())
    }

    /// The answer to `GET /api/usage`.
    fn usage_done(&mut self, d: &Done) {
        // (a failure waits as long as a success before the next try)
        self.usage_at = Some(Instant::now());
        match d.status {
            401 => self.signed_out("the server signed this device out: sign in again"),
            404 | 405 => self.usage_error = Some("this server is too old to report storage: update it".into()),
            _ if d.ok() => match decode::<proto::Usage>(d) {
                Ok(u) => {
                    self.usage = Some(u);
                    self.usage_error = None;
                }
                Err(e) => self.usage_error = Some(e),
            },
            _ => self.usage_error = Some(why(d)),
        }
    }

    /// Write what changed in the outbox (before the op log, so a change is never logged without being queued): a line
    /// appended to [`QUEUE`], or the whole queue once the lines would outweigh it.
    pub(crate) fn save_outbox(&mut self, files: &mut dyn Store) -> std::io::Result<()> {
        if self.outbox.unsaved() || self.queue_size.is_none() {
            let lines_max = |whole: u64| whole.max(QUEUE_LINES_MIN);
            let line = self.queue_size.and_then(|(whole, lines)| {
                let line = self.outbox.changed_line()?;
                let lines = lines.saturating_add(line.len() as u64);
                (lines <= lines_max(whole)).then_some((whole, lines, line))
            });
            match line {
                Some((whole, lines, line)) => {
                    if let Err(e) = files.append(QUEUE, &line) {
                        // (part of the line may be there: the next save writes the queue whole over it)
                        self.queue_size = None;
                        return Err(e);
                    }
                    self.queue_size = Some((whole, lines));
                }
                None => {
                    let whole = files.write_atomic_with(QUEUE, &mut |w| self.outbox.write_whole(w))?;
                    self.queue_size = Some((whole, 0));
                }
            }
            self.outbox.saved();
        }
        // (after: a crash between the two reads both again, and the older files' changes are queued again over themselves)
        if self.old_outbox_left {
            for name in [OUTBOX, OLD_OUTBOX] {
                files.write_atomic(name, EMPTY_OUTBOX)?;
            }
            self.old_outbox_left = false;
        }
        Ok(())
    }

    /// Write `sync.docs` if it changed.
    pub(crate) fn save_docs_base(&mut self, files: &mut dyn Store) -> std::io::Result<()> {
        if self.docs_base_dirty {
            let s = serde_json::to_vec(&self.docs_base()).map_err(std::io::Error::other)?;
            files.write_atomic(DOCS, &s)?;
            self.docs_base_dirty = false;
        }
        Ok(())
    }

    /// Write `sync.presets` if it changed.
    pub(crate) fn save_presets_base(&mut self, files: &mut dyn Store) -> std::io::Result<()> {
        if self.presets_base_dirty {
            let s = serde_json::to_vec(&self.presets_base).map_err(std::io::Error::other)?;
            files.write_atomic(PRESETS, &s)?;
            self.presets_base_dirty = false;
        }
        Ok(())
    }

    /// Write `sync.json` if it changed (after the op log: the cursor never runs ahead of it). `logged`: the log's
    /// length now, every change applied here handed to it ([`SyncConfig::logged`]); written with the file, never alone.
    pub(crate) fn save_config(&mut self, files: &mut dyn Store, logged: Option<u64>) -> std::io::Result<()> {
        let mut s = serde_json::to_string_pretty(&self.config).map_err(std::io::Error::other)?;
        if s != self.written_config {
            if let Some(n) = logged.filter(|n| *n != self.config.logged) {
                self.config.logged = n;
                s = serde_json::to_string_pretty(&self.config).map_err(std::io::Error::other)?;
            }
            files.write_atomic(CONFIG, s.as_bytes())?;
            self.written_config = s;
        }
        Ok(())
    }

    /// The transfers queued or running, those moving now first (`mini_previews`: with the grid's small
    /// previews too, which are only downloads and many: a big library's are not walked unless asked for).
    fn queued(&self, mini_previews: bool) -> impl Iterator<Item = (&Job, bool)> {
        let mut moving: Vec<(&u64, &Job)> = self.jobs.iter().collect();
        moving.sort_by_key(|(request, _)| **request);
        let minis = mini_previews.then(|| self.minis.iter().chain(self.minis_failed.iter().map(|(_, job)| job))).into_iter().flatten();
        moving
            .into_iter()
            .map(|(_, job)| (job, true))
            .chain(self.urgent.iter().chain(self.ready.iter()).chain(self.plan.iter()).chain(minis).map(|job| (job, false)))
    }

    /// Photo file transfers queued or running: (uploads, downloads). (Every frame: the mini previews
    /// of a big library are counted, not walked.)
    fn transfers(&self) -> (usize, usize) {
        let small = || self.plan.iter().chain(self.ready.iter()).chain(self.jobs.values()).chain(self.urgent.iter());
        let downloads = small().filter(|j| matches!(j, Job::Get { .. })).count();
        (small().count() - downloads, downloads + self.minis.len() + self.minis_failed.len())
    }

    /// What `sync.status` reports.
    pub fn status(&self) -> Value {
        let (uploads, downloads) = self.transfers();
        #[allow(unused_mut)]
        let mut v = self.status_fields(uploads, downloads);
        // the photos whose previews this device is building again: {ids (next in line), count, done, failed, error}
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(h) = &self.rebuild {
            v["rebuilding"] = h.0.status();
        }
        v
    }

    fn status_fields(&self, uploads: usize, downloads: usize) -> Value {
        json!({
            "state": self.state_with((uploads, downloads)),
            "signedIn": self.signed_in(),
            "server": self.config.server,
            "fallbackServer": self.config.fallback_server,
            "onFallback": self.on_fallback && !self.config.fallback_server.is_empty(),
            "user": self.config.user,
            "device": self.config.device,
            "library": self.config.library,
            "cursor": self.config.cursor,
            "pending": self.outbox.len(),
            "reading": self.reading(),
            "uploads": uploads,
            "downloads": downloads,
            "uploadsDone": self.up_done,
            "downloadsDone": self.down_done,
            "conflict": self.conflict.as_ref().map(|c| &c.info),
            "error": self.error(),
            "waiting": self.waiting(),
            "offlineAlbums": self.config.offline_albums,
            // (the offline albums that keep their photos' originals here too, not only the smart previews: a native frontend's
            // album menu ticks the choice the album has)
            "offlineOriginals": self.config.offline_originals,
            "offlinePhotos": self.config.offline_photos,
            "storeOriginals": self.config.store_originals,
            "originalsBudgetMb": self.config.originals_budget_mb,
            "smartBudgetMb": self.config.smart_limit_mb(),
            "merged": self.merged,
            "serverPreviews": self.config.server_builds_previews(),
            "allPreviews": self.config.all_previews,
            "paused": self.config.paused,
            // signing out: how many photos still had to be sent when last counted (`null` before the first count),
            // and the originals the server refused (they are not waited for: they can't be sent)
            "leaving": self.config.leaving,
            "unsent": self.config.leaving.then(|| self.unsent.map(|(_, n)| n)).flatten(),
            "refused": self.refused.len(),
        })
    }

    /// The state for the topbar's cloud icon: `signedOut`, `signingOut`, `conflict`, `paused`, `error` (the last request
    /// failed, or changes wait for an update while the rest is synced), `syncing` or `idle`.
    pub fn state(&self) -> &'static str {
        self.state_with(self.transfers())
    }

    /// [`SyncState::state`] with the transfers already counted (counting walks every queued job).
    fn state_with(&self, transfers: (usize, usize)) -> &'static str {
        if !self.signed_in() {
            "signedOut"
        } else if self.config.leaving {
            "signingOut"
        } else if self.conflict.is_some() {
            "conflict"
        } else if self.config.paused {
            "paused"
        } else if self.error.is_some() {
            "error"
        } else if self.reading().is_some()
            || transfers != (0, 0)
            || self.login.is_some()
            || !self.waits && (self.control.is_some() || self.has_changes_to_send(None))
        {
            "syncing"
        } else if self.waits {
            "error"
        } else {
            "idle"
        }
    }

    /// While the server's library is read in pages: (photos read, photos it has).
    pub fn reading(&self) -> Option<(usize, usize)> {
        if let Some(f) = &self.config.filling {
            return Some((f.read, f.total));
        }
        let r = self.reading.as_ref()?;
        Some((r.catalog.len(), r.total.unwrap_or(0)))
    }

    /// Nothing failed: changes wait for an update of the server or of this app, and [`SyncState::error`] says so. Not
    /// while [`SyncState::state`] is something else, such as paused.
    pub fn waiting(&self) -> bool {
        self.error.is_none() && self.waits && self.state() == "error"
    }

    /// The last error, if the last request failed; else why changes wait here, if some do.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref().or(self.waits_for())
    }

    /// The choice waiting after signing in to a server that has a library already (see
    /// [`Session::sync_resolve`]).
    pub fn conflict(&self) -> Option<&ConflictInfo> {
        self.conflict.as_ref().map(|c| &c.info)
    }

    /// What the server says it is doing for this user (scanning folders, building previews…), as of
    /// [`SyncState::activity_age`] ago.
    pub fn activity(&self) -> Option<&proto::Activity> {
        self.activity.as_ref()
    }

    /// Why the server's last answer about what it is doing wasn't one.
    pub fn activity_error(&self) -> Option<&str> {
        self.activity_error.as_deref()
    }

    pub fn activity_age(&self) -> Option<Duration> {
        self.activity_at.map(|t| t.elapsed())
    }

    /// What the account's other devices are working on, as the server last said, while that answer is fresh
    /// ([`DEVICES_FRESH`]); empty from a server from before, or one that has stopped answering.
    pub fn activity_devices(&self) -> &[proto::DeviceActivity] {
        match (&self.activity, self.activity_at) {
            (Some(a), Some(at)) if at.elapsed() <= DEVICES_FRESH => &a.devices,
            _ => &[],
        }
    }

    /// The answer to `GET /api/activity`.
    fn activity_done(&mut self, d: &Done) {
        self.activity_at = Some(Instant::now());
        match d.status {
            401 => self.signed_out("the server signed this device out: sign in again"),
            404 | 405 => {
                self.activity = None;
                self.activity_error = Some("this server is too old to say what it is doing: update it".into());
            }
            _ if d.ok() => match decode::<proto::Activity>(d) {
                Ok(a) => {
                    self.activity = Some(a);
                    self.activity_error = None;
                }
                Err(e) => self.activity_error = Some(e),
            },
            _ => self.activity_error = Some(why(d)),
        }
    }

    /// Photos uploaded and files downloaded since the queue was last empty, and what is still
    /// queued or running: ((done, left), (done, left)) for uploads and downloads.
    pub fn progress(&self) -> ((usize, usize), (usize, usize)) {
        let (uploads, downloads) = self.transfers();
        ((self.up_done, uploads), (self.down_done, downloads))
    }
}

/// The server's key for a photo's files: its content hash (without the suffix that keeps
/// converted copies apart), when it is a 128-bit hex hash.
pub fn blob_key(p: &Photo) -> Option<String> {
    lightcraft_catalog::sync::content_key(p)
}

/// `p`'s file extension with its dot (`.CR3`), for a scratch copy of its original fetched from the server: what reads it by
/// its name (a frontend's raw developer, the clip check of [`build_proxies`]) then reads it as what it is. Empty for a name
/// without one, or with an odd one.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn scratch_ext(p: &Photo) -> String {
    let ext = p.extension();
    if (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) { format!(".{ext}") } else { String::new() }
}

/// The same file here under one content hash and in `server` under the other (HB-532: hashed before on one side, after
/// on the other). For each photo of this library that `server` has no photo of the same hash for but one of the same
/// file size, its file here is hashed both ways. Returns this library's hash → the server's, so that joining the two
/// libraries ([`same_files_joined`]) keeps them as one photo, as for the same hash. Reads only those files; one that
/// can't be read here (offline, gone, or no longer what the photo was) stays two photos, as before.
// ponytail: read on the session's thread while signing in (files of a size the server has whose hash it hasn't: few,
// except for cameras writing raws of one size); move it to a worker with an activity row if a sign-in waits on it
fn same_files(local: &Catalog, server: &Catalog) -> HashMap<String, String> {
    use lightcraft_catalog::sync::content_key;
    let mut theirs: HashMap<u64, HashSet<String>> = HashMap::new();
    for p in server.photos().filter(|p| !p.local && p.copy_of.is_none()) {
        if let Some(k) = content_key(p) {
            theirs.entry(p.file_size).or_default().insert(k);
        }
    }
    let mut same = HashMap::new();
    for p in local.photos().filter(|p| join::is_shareable(p) && p.copy_of.is_none()) {
        let (Some(k), Some(sizes)) = (content_key(p), theirs.get(&p.file_size)) else { continue };
        if sizes.contains(&k) || same.contains_key(&k) {
            continue;
        }
        let Some(file) = crate::cmd::missing::checked_path(p) else { continue };
        let mut h = lightcraft_preview::ContentHasher::both();
        // (the file must still be the photo: its own hash is one of the two)
        if lightcraft_preview::read_file_into(Path::new(file), &mut h).is_err() || !h.is(&k) {
            continue;
        }
        let other = [Some(h.finish()), h.finish_old()].into_iter().flatten().map(|x| x.to_string()).find(|x| *x != k && sizes.contains(x));
        if let Some(other) = other {
            same.insert(k, other);
        }
    }
    same
}

/// `local` with the content hashes [`same_files`] found replaced by the server's (each photo's and its virtual copies'),
/// to join from: the joined photo has the server's hash, which its file here has too. `local` itself when none.
fn same_files_joined<'a>(local: &'a Catalog, same: &HashMap<String, String>) -> std::borrow::Cow<'a, Catalog> {
    if same.is_empty() {
        return std::borrow::Cow::Borrowed(local);
    }
    let ops: Vec<Op> = local
        .photos()
        .filter_map(|p| {
            let h = p.content_hash.as_deref()?;
            let base = h.split(':').next()?;
            let to = same.get(&base.to_ascii_lowercase())?;
            Some(Op::SetContent {
                id: p.id,
                width: p.width,
                height: p.height,
                file_size: p.file_size,
                content_hash: Some(format!("{to}{}", h.get(base.len()..).unwrap_or(""))),
                preview_only: p.preview_only.clone(),
                preview_checked: p.preview_checked.clone(),
            })
        })
        .collect();
    let mut c = local.clone();
    for op in ops {
        if let Err(e) = c.apply(op) {
            log::warn!("sync: joining a file under both content hashes: {e}");
        }
    }
    std::borrow::Cow::Owned(c)
}

/// Does the file at `path` hash to `key` (a [`blob_key`]), by either content hash ([`lightcraft_preview::file_is`])? A
/// file that can't be read doesn't.
fn file_has_hash(path: &str, key: &str) -> bool {
    lightcraft_preview::file_is(std::path::Path::new(path), key).unwrap_or(false)
}

/// Is `key` (a [`blob_key`]) the content hash of `p`'s file? (No allocation: scans every photo.)
fn has_key(p: &Photo, key: &str) -> bool {
    p.content_hash.as_deref().and_then(|h| h.split(':').next()).is_some_and(|h| h.eq_ignore_ascii_case(key))
}

/// What this device is sending and receiving ([`Session::sync_transfers`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transfers {
    /// Changes made here and not yet sent.
    pub pending: usize,
    /// Photos queued to upload (a photo is its original and its previews), and how many finished
    /// since nothing was queued.
    pub uploads: usize,
    pub uploads_done: usize,
    /// Files queued to download (previews, originals), and how many finished likewise.
    pub downloads: usize,
    pub downloads_done: usize,
    /// What is moving at this moment.
    pub running: Vec<Transfer>,
    /// Files whose transfer failed and waits to be tried again, and why the last one failed.
    pub failing: usize,
    pub error: Option<String>,
}

/// One file moving ([`Transfers::running`]).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    pub upload: bool,
    /// `original`, `smart preview`, `preview` or `building previews`.
    pub what: &'static str,
    /// The photo's file name (empty when it isn't in the library any more).
    pub name: String,
}

/// Which of the sync sheet's counts [`Session::sync_queue`] lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueKind {
    /// Changes made here and not yet sent.
    Changes,
    /// Photo files waiting to go up.
    Uploads,
    /// Photo files waiting to come down.
    Downloads,
}

impl QueueKind {
    pub fn parse(s: &str) -> Option<QueueKind> {
        match s {
            "changes" => Some(QueueKind::Changes),
            "uploads" => Some(QueueKind::Uploads),
            "downloads" => Some(QueueKind::Downloads),
            _ => None,
        }
    }
}

/// One page of what is waiting to go or come ([`Session::sync_queue`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Queue {
    /// How many there are in all: records with changes for `Changes`, files for the transfers (the
    /// number `sync.status` gives as `uploads` / `downloads`).
    pub total: usize,
    /// The changes waiting to be sent (`sync.status`' `pending`): a record can hold several.
    pub changes: usize,
    pub items: Vec<QueueItem>,
}

/// One entry of a [`Queue`].
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueItem {
    /// `photo`, `album`, `stack`, `label`, `keyword` or `other`: what it is about (a transfer is always a photo's).
    pub kind: &'static str,
    /// The photo's, album's or stack's id (`None` for a label or keyword).
    pub id: Option<u64>,
    /// The file name (empty when the photo isn't in the library any more), the album's name, the keyword's path.
    pub name: String,
    /// What changes in it (`rating`, `develop`, `add`, `remove`…), or the file moving (`original`, `smart preview`,
    /// `preview`, `building previews`).
    pub what: Vec<String>,
    /// A transfer that is moving now.
    pub running: bool,
}

/// A synced photo's preview file names ([`Session::proxy_names`]), and which of them are here.
struct ProxyNames {
    smart: String,
    mini: String,
    has_smart: bool,
    has_mini: bool,
}

/// The mini preview's file name in the proxies folder (beside the smart preview's).
pub fn mini_file_name(p: &Photo) -> String {
    let mut n = crate::smart::synced_file_name(p);
    n.truncate(n.len().saturating_sub(".lcsp".len()));
    n + ".lcsm"
}

/// Preview file names in a [`BrowserStore`].
pub fn store_proxy_names(key: &str) -> (String, String) {
    (format!("{key}.lcsp"), format!("{key}.lcsm"))
}

/// Where to have a photo rendered on the sync server ([`Session::sync_render_target`]).
#[derive(Clone, Debug, PartialEq)]
pub struct RenderTarget {
    pub url: String,
    pub token: String,
    /// The photo original's content hash, the server's key for it.
    pub hash: String,
}

/// A photo whose file isn't on this device: the library has it by content (`web/<hash>/…`).
pub fn is_remote(p: &Photo) -> bool {
    matches!(&p.source, Source::File { path } if path.starts_with(PATH_PREFIX))
}

fn decode<T: serde::de::DeserializeOwned>(d: &Done) -> std::result::Result<T, String> {
    serde_json::from_str(&d.body).map_err(|e| format!("unexpected answer from the server ({e})"))
}

/// Why an answer to a pull that can't be read (`e`) isn't, for the user: one that is JSON has a value of a newer build.
fn unread(d: &Done, e: String) -> String {
    if serde_json::from_str::<serde::de::IgnoredAny>(&d.body).is_err() {
        return e;
    }
    log::warn!("sync: {e}");
    APP_TOO_OLD.into()
}

/// Does the answer to a preview's download say the server is making that preview (`previews: "queued"`)? A
/// server from before it did answers a plain `404`.
fn server_is_building(d: &Done) -> bool {
    serde_json::from_str::<Value>(&d.body).ok().is_some_and(|v| v["previews"].as_str() == Some("queued"))
}

/// Why a request failed, for the user.
/// How long to wait before asking the server for changes again, `quiet` after the last sign of life: [`POLL`] for the
/// first half minute, then a sixth of the quiet time, up to [`POLL_IDLE`] (reached after three minutes).
fn pull_gap(quiet: Duration) -> Duration {
    (quiet / 6).clamp(POLL, POLL_IDLE)
}

fn why(d: &Done) -> String {
    match d.status {
        0 => format!("can't reach the server: {}", d.body),
        401 => "the server refused this device's sign-in".into(),
        s => {
            let msg = serde_json::from_str::<Value>(&d.body).ok().and_then(|v| v["error"].as_str().map(str::to_string));
            format!("server error {s}: {}", msg.unwrap_or_else(|| d.body.chars().take(200).collect()))
        }
    }
}

fn is_removal(op: &Op) -> bool {
    matches!(op, Op::RemovePhoto { .. } | Op::RemoveAlbum { .. } | Op::RemoveStack { .. })
}

/// A server address as typed: `photos.example.com` means `https://photos.example.com`, while an
/// address on this computer or the home network without a scheme — `localhost`, a private or
/// Tailscale IP address, a one-word machine name (`nas`), `*.local` / `*.lan` / `*.home.arpa` /
/// `*.internal` — means plain `http://` (such servers rarely have a certificate; their traffic
/// stays at home or in the tailnet's tunnel). The scheme and host are lower-cased (phone keyboards
/// capitalise the first letter) and trailing `/`s go. `None`: not an `http(s)://` address.
pub fn server_address(typed: &str) -> Option<String> {
    let t = typed.trim();
    if t.contains(char::is_whitespace) {
        return None;
    }
    let (scheme, rest) = match t.split_once("://") {
        Some((scheme, rest)) => (Some(scheme.to_ascii_lowercase()), rest),
        None => (None, t),
    };
    let rest = rest.trim_end_matches('/');
    let (host, path) = match rest.split_once('/') {
        Some((host, path)) => (host, format!("/{path}")),
        None => (rest, String::new()),
    };
    let scheme = scheme.unwrap_or_else(|| if is_home_host(host) { "http".into() } else { "https".into() });
    if !matches!(scheme.as_str(), "http" | "https") || !is_host_port(host) || path.contains(['?', '#']) {
        return None;
    }
    Some(format!("{scheme}://{}{path}", host.to_ascii_lowercase()))
}

/// Is `host[:port]` this computer or on a home / private network (see [`server_address`])?
fn is_home_host(host_port: &str) -> bool {
    let host = match host_port.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host_port.rsplit_once(':').map_or(host_port, |(h, _)| h),
    }
    .to_ascii_lowercase();
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || (a == 100 && (64..128).contains(&b))
        }
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || ip.segments().first().is_some_and(|s| s & 0xfe00 == 0xfc00 || s & 0xffc0 == 0xfe80),
        Err(_) => {
            host == "localhost"
                || !host.contains('.')
                || [".local", ".lan", ".home.arpa", ".internal", ".localhost"].iter().any(|s| host.ends_with(s))
        }
    }
}

/// `name[:port]` or `[ipv6][:port]`.
fn is_host_port(a: &str) -> bool {
    let (name, port) = match a.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((ip, "")) => (ip, None),
            Some((ip, rest)) => match rest.strip_prefix(':') {
                Some(port) => (ip, Some(port)),
                None => return false,
            },
            None => return false,
        },
        None => match a.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (a, None),
        },
    };
    let v6 = a.starts_with('[');
    let name_ok = !name.is_empty()
        && name
            .chars()
            .all(|c| if v6 { c.is_ascii_hexdigit() || matches!(c, ':' | '.') } else { c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') });
    name_ok && port.is_none_or(|p| (1..=5).contains(&p.len()) && p.chars().all(|c| c.is_ascii_digit()))
}

impl Session {
    /// The server this library is signed in to: its URL and this device's token.
    pub(crate) fn sync_server(&self) -> Option<(String, String)> {
        let st = self.sync.as_ref().filter(|st| !st.config.token.is_empty() && !st.config.server.is_empty())?;
        Some((st.config.server.clone(), st.config.token.clone()))
    }

    /// The library's sync, when it was ever signed in.
    pub fn sync_state(&self) -> Option<&SyncState> {
        self.sync.as_ref()
    }

    /// Where `p` can be rendered on the sync server: this device is signed in and the photo has a content hash (the
    /// server only has it once its original was uploaded; the server says when it hasn't).
    pub fn sync_render_target(&self, p: &Photo) -> Option<RenderTarget> {
        let st = self.sync.as_ref().filter(|st| !st.config.token.is_empty())?;
        Some(RenderTarget { url: st.url("/api/render"), token: st.config.token.clone(), hash: blob_key(p)? })
    }

    /// Where a system player can stream `p`'s original from the sync server (`GET` with a `Range`, which the server answers):
    /// `url` is the file, `token` goes in `Authorization: Bearer`. `None` when this device isn't signed in or `p` has no hash.
    pub fn sync_stream_target(&self, p: &Photo) -> Option<RenderTarget> {
        let st = self.sync.as_ref().filter(|st| !st.config.token.is_empty())?;
        let hash = blob_key(p)?;
        Some(RenderTarget { url: st.url(&format!("/api/blobs/original/{hash}")), token: st.config.token.clone(), hash })
    }

    /// Queue an op this device applied for the server (`inverse` as [`Catalog::apply`] returned).
    /// Recorded while signed out too: signing in again sends them.
    pub(crate) fn sync_record(&mut self, op: &Op, inverse: &Op) {
        if let Some(st) = self.sync.as_mut().filter(|st| !st.config.library.is_empty()) {
            st.outbox.record(op, inverse, &self.catalog);
        }
        // (the photos it touches may have an iCloud edit record to send)
        if let Some(ic) = self.icloud.as_mut() {
            ic.note(op);
        }
    }

    /// Sign this library in to a server (sent by the next [`Session::sync_tasks`]). An empty server
    /// library gets this library's photos; a library with no photos gets the server's. When both
    /// have photos the sign-in waits for a choice ([`SyncState::conflict`], [`Session::sync_resolve`]):
    /// add this library's photos to the server's, or use the server's instead.
    pub fn sync_sign_in(&mut self, server: &str, user: &str, password: &str, device: &str) -> Result<()> {
        let typed = server;
        let Some(server) = server_address(typed) else {
            return Err(EngineError::Other(format!("not a server address: `{}` (https://… or http://…)", typed.trim())));
        };
        let server = server.as_str();
        if user.trim().is_empty() {
            return Err(EngineError::Other("a user name is needed".into()));
        }
        if self.library.is_none() {
            return Err(EngineError::Other("sync needs a library that is saved (open or create one first)".into()));
        }
        // (the library is still being emptied, or is waiting to be: another account's files would meet the old one's)
        if self.sync.as_ref().is_some_and(|st| st.config.leaving) || self.signing_out_rows() {
            return Err(EngineError::Other("this library is signing out: wait until it has, or cancel it in Settings › Sync".into()));
        }
        // (the last sign-out could not finish emptying the library: done now, or its photos would go up to this account)
        if self.sync.is_none() && self.wipe_pending() {
            self.reset_synced_library().map_err(|e| {
                EngineError::Other(format!("the library of the account that signed out is not removed from this device yet, and can't be: {e}"))
            })?;
        }
        let st = self.sync.get_or_insert_with(|| SyncState::new(SyncConfig::default()));
        let is_second = !st.config.fallback_server.is_empty() && st.config.fallback_server.eq_ignore_ascii_case(server);
        if !st.config.library.is_empty() && (!(st.config.server.eq_ignore_ascii_case(server) || is_second) || st.config.user != user) {
            return Err(EngineError::Other(format!(
                "this library is a copy of {}'s library on {}: sign in there, or remove it from this device (Settings › Sync) to sign in \
                 as someone else, or use a new library for another server or user",
                st.config.user, st.config.server
            )));
        }
        // (signing in at the library's second address keeps both addresses and uses that one)
        if is_second {
            st.on_fallback = true;
            st.switched_at = Some(Instant::now());
        } else {
            st.config.server = server.to_string();
            st.on_fallback = false;
        }
        st.config.user = user.to_string();
        st.login = Some(proto::Login { user: user.to_string(), password: password.to_string(), device: device.to_string() });
        st.conflict = None;
        st.error = None;
        st.retry_at = None;
        st.pull_at = None;
        // (the server keeps the albums now: the trips name them by id, before the documents go up)
        self.trips_follow_mode();
        self.persist()
    }

    /// Change the address(es) of the server this library is signed in to (it moved, its URL changed, or it has a local and an
    /// external one) without signing out: the user, this device's token, the library and what waits to be sent all stay.
    /// `server`: the address used first; `fallback`: a second one used while the first gets no answer (empty: none).
    /// `None` leaves each as it is. The next sync talks to the new address; a server that doesn't know this device's token
    /// signs it out there, and signing in again as the same user goes on.
    pub fn sync_set_server(&mut self, server: Option<&str>, fallback: Option<&str>) -> Result<()> {
        let not_an_address = |typed: &str| EngineError::Other(format!("not a server address: `{}` (https://… or http://…)", typed.trim()));
        let server = server.map(|t| server_address(t).ok_or_else(|| not_an_address(t))).transpose()?;
        let fallback = match fallback.map(str::trim) {
            Some("") => Some(String::new()),
            Some(t) => Some(server_address(t).ok_or_else(|| not_an_address(t))?),
            None => None,
        };
        let st = self.sync.as_mut().ok_or_else(|| EngineError::Other("this library isn't synced".into()))?;
        if st.config.leaving {
            return Err(EngineError::Other("this library is signing out: wait until it has, or cancel it in Settings › Sync".into()));
        }
        if let Some(server) = server {
            st.config.server = server;
        }
        if let Some(fallback) = fallback {
            st.config.fallback_server = fallback;
        }
        // (a second address that is the first one is none)
        if st.config.fallback_server.eq_ignore_ascii_case(&st.config.server) {
            st.config.fallback_server.clear();
        }
        st.on_fallback = false;
        st.switched_at = None;
        st.error = None;
        // (what failed at the old address is tried at the new one now)
        self.sync_soon();
        self.persist()
    }

    /// Combine this library with the server's when the sign-in finds both have photos (instead of
    /// refusing): matched by what the photos are, nothing removed on either side. Call it after
    /// [`Session::sync_sign_in`]; it holds for that sign-in only.
    pub fn sync_merge_on_join(&mut self, on: bool) {
        if let Some(st) = self.sync.as_mut() {
            st.merge = on;
        }
    }

    /// Pull now (instead of at the next poll), and try again the photo files that failed (their
    /// transfers are planned afresh: clearing their waits alone would leave them where they were).
    pub fn sync_soon(&mut self) {
        if let Some(st) = self.sync.as_mut() {
            st.pull_at = None;
            st.lively = Instant::now();
            st.retry_at = None;
            // (the server may have been updated since it refused them)
            st.outbox.try_refused();
            if !st.blob_retry.is_empty() || st.replan_at.is_some() {
                st.blob_retry.clear();
                st.building.clear();
                st.replan_at = None;
                st.plan_gen += 1;
            }
            let failed = std::mem::take(&mut st.minis_failed);
            st.minis.extend(failed.into_iter().map(|(_, job)| job));
        }
    }

    /// Download these photos' originals to this device (kept until made unavailable offline).
    pub fn sync_want_originals(&mut self, ids: &[PhotoId]) -> usize {
        let Some(st) = self.sync.as_mut() else { return 0 };
        let mut n = 0;
        // (not those kept where another device keeps them: the server never has their originals)
        for p in ids.iter().filter_map(|id| self.catalog.photo(*id)).filter(|p| is_remote(p) && p.origin.is_none()) {
            if let Some(key) = blob_key(p) {
                st.blob_retry.remove(&key);
                n += usize::from(st.want_originals.insert(key));
            }
        }
        st.plan_gen += 1;
        n
    }

    /// Stop talking to the server for now (or resume).
    pub fn sync_pause(&mut self, on: bool) -> Result<()> {
        let st = self.sync.as_mut().ok_or_else(|| EngineError::Other("this library isn't synced".into()))?;
        if on && st.config.leaving {
            return Err(EngineError::Other("this library is signing out: it can't be paused (cancel the sign out first)".into()));
        }
        st.config.paused = on;
        st.pull_at = None;
        st.retry_at = None;
        self.persist()
    }

    /// Keep the original of every photo on this device (or only the ones asked for).
    pub fn sync_store_originals(&mut self, on: bool) -> Result<()> {
        let st = self.sync.as_mut().ok_or_else(|| EngineError::Other("this library isn't synced".into()))?;
        st.config.store_originals = on;
        st.plan_gen += 1;
        self.persist()
    }

    /// Keep the originals downloaded from the server under `mb` megabytes, deleting the ones used longest ago
    /// (`None`: no limit).
    pub fn sync_originals_budget(&mut self, mb: Option<u64>) -> Result<()> {
        let st = self.sync.as_mut().ok_or_else(|| EngineError::Other("this library isn't synced".into()))?;
        st.config.originals_budget_mb = mb;
        st.evict_at = None;
        st.plan_gen += 1;
        self.persist()
    }

    /// Keep the smart previews of photos not kept offline under `mb` megabytes, deleting the ones used longest ago
    /// (`None`: no limit).
    pub fn sync_smart_budget(&mut self, mb: Option<u64>) -> Result<()> {
        let st = self.sync.as_mut().ok_or_else(|| EngineError::Other("this library isn't synced".into()))?;
        st.config.smart_budget_mb = Some(mb.unwrap_or(0));
        st.smart_room = None;
        self.persist()
    }

    /// Download the mini previews of these photos (synced ones whose original isn't here and that
    /// have no preview here) whatever the grid shows: for work that needs their pixels, like indexing
    /// them for search on this device. Returns how many are on their way.
    pub fn sync_want_minis(&mut self, ids: &[PhotoId]) -> usize {
        if self.sync.as_ref().is_some_and(|st| st.have.is_none()) {
            let have = self.read_have();
            if let Some(st) = self.sync.as_mut() {
                st.have = Some(have);
            }
        }
        let Some(st) = self.sync.as_ref() else { return 0 };
        let now = Instant::now();
        let jobs: Vec<Job> = ids.iter().filter_map(|id| self.catalog.photo(*id)).filter_map(|p| self.preview_get(st, p, Blob::Mini, now)).collect();
        let n = jobs.len();
        if let Some(st) = self.sync.as_mut() {
            st.minis.extend(jobs);
        }
        n
    }

    /// Download the mini previews of every photo (or only of the ones the grid shows).
    pub fn sync_all_previews(&mut self, on: bool) -> Result<()> {
        let st = self.sync.as_mut().ok_or_else(|| EngineError::Other("this library isn't synced".into()))?;
        st.config.all_previews = on;
        st.minis_gen += 1;
        if !on {
            st.minis.clear();
            st.minis_failed.clear();
        }
        self.persist()
    }

    /// The server address and this device's token while it is signed in (for a frontend's own server
    /// routes, such as the AI relay, sent by the host so the token never leaves the core); `None` when
    /// signed out.
    pub fn sync_credentials(&self) -> Option<(String, String)> {
        let st = self.sync.as_ref().filter(|st| !st.config.token.is_empty())?;
        Some((st.address().trim_end_matches('/').to_string(), st.config.token.clone()))
    }

    /// Have the server build the previews of what this device uploads (or build them here again).
    pub fn sync_server_previews(&mut self, on: bool) -> Result<()> {
        let st = self.sync.as_mut().ok_or_else(|| EngineError::Other("this library isn't synced".into()))?;
        st.config.server_previews = Some(on);
        self.persist()
    }

    /// Someone is looking at the storage numbers: have the server asked again (at most every
    /// [`USAGE_EVERY`]) by the next [`Session::sync_tasks`].
    pub fn sync_want_usage(&mut self) {
        if let Some(st) = self.sync.as_mut() {
            st.usage_wanted = true;
        }
    }

    /// Ask the server for the storage numbers again at once, instead of when the last answer is
    /// old.
    pub fn sync_refresh_usage(&mut self) {
        if let Some(st) = self.sync.as_mut() {
            st.usage_wanted = true;
            st.usage_at = None;
        }
    }

    /// Someone is looking at what the server is doing (the cloud popover): have it asked again (at
    /// most every [`ACTIVITY_EVERY`]) by the next [`Session::sync_tasks`].
    pub fn sync_want_activity(&mut self) {
        if let Some(st) = self.sync.as_mut() {
            st.activity_wanted = true;
        }
    }

    /// Ask the server what it keeps for this library now and wait for the answer (blocking: the
    /// CLI, tests), through `run`. Silent when signed out or paused: the last numbers stay.
    pub fn sync_fetch_usage_with(&mut self, run: &mut dyn FnMut(&Task) -> Done) {
        self.sync_refresh_usage();
        let Some(st) = self.sync.as_mut().filter(|st| !st.config.paused && !st.config.token.is_empty() && st.usage_task.is_none()) else {
            return;
        };
        st.usage_wanted = false;
        let t = st.http("GET", "/api/usage", Body::Empty, None);
        st.usage_task = Some(t.id());
        let d = run(&t);
        self.sync_done(d);
    }

    /// Ask the server what it is doing for this user now and wait for the answer (blocking: the CLI,
    /// tests), through `run`. Silent when signed out or paused: the last answer stays.
    pub fn sync_fetch_activity_with(&mut self, run: &mut dyn FnMut(&Task) -> Done) {
        let Some(st) = self.sync.as_mut().filter(|st| !st.config.paused && !st.config.token.is_empty() && st.activity_task.is_none()) else {
            return;
        };
        st.activity_wanted = false;
        let t = st.http("GET", "/api/activity", Body::Empty, None);
        st.activity_task = Some(t.id());
        let d = run(&t);
        self.sync_done(d);
    }

    /// What the host should do next: at most one request that orders the library (sign-in,
    /// reload, pull or push) plus photo file transfers. Cheap when there's nothing to do; call
    /// it once per frame (or after [`Session::sync_done`]).
    pub fn sync_tasks(&mut self) -> Vec<Task> {
        let t0 = Instant::now();
        let tasks = self.next_sync_tasks();
        lightcraft_catalog::slow::note(t0.elapsed(), format_args!("sync tasks ({} photos, {} tasks)", self.catalog.len(), tasks.len()));
        tasks
    }

    fn next_sync_tasks(&mut self) -> Vec<Task> {
        // (drawn again from previews built here even while syncing is paused: they are this device's own files)
        #[cfg(not(target_arch = "wasm32"))]
        self.sync_rebuild_upkeep();
        if self.sync.as_ref().is_none_or(|st| st.config.paused) {
            return Vec::new();
        }
        // (first: the piece moved goes out with this tick's push)
        self.process_update_step();
        let Some(mut st) = self.sync.take() else { return Vec::new() };
        st.prefer_first_address();
        self.note_open(&mut st);
        let revision = self.catalog.revision;
        self.media.thumb_tick = self.media.thumb_tick.wrapping_add(1);
        if self.interaction.is_none() {
            if let Some(page) = st.held_snapshot.take() {
                self.page_done(&mut st, page);
            }
            if !st.held.is_empty() {
                let held = std::mem::take(&mut st.held);
                self.apply_pulled(&mut st, held);
            }
        }
        if std::mem::take(&mut st.landed) {
            // renders that failed for want of a file try again once the catalog moves on
            let was_current = st.planned.is_some_and(|p| p.0 == self.catalog.revision);
            self.catalog.revision += 1;
            if was_current && let Some(p) = st.planned.as_mut() {
                p.0 = self.catalog.revision;
            }
        }
        let now = Instant::now();
        let mut tasks = Vec::new();
        // (search questions don't wait for the library's own sync to be idle)
        if !st.config.token.is_empty() {
            tasks.extend(st.aux_ready.drain(..));
            tasks.extend(st.shares.ready.drain(..));
        }
        let waiting = st.retry_at.is_some_and(|t| now < t);
        // a slider drag holds a preview value in the catalog: nothing changes it meanwhile; the choice at
        // sign-in comes first (this library isn't the server's yet: nothing may be pulled or pushed)
        if st.control.is_none() && !waiting && self.interaction.is_none() && st.conflict.is_none() {
            let sendable = st.has_changes_to_send(Some(&self.catalog));
            st.waits = !sendable && !st.outbox.is_empty();
            if let Some(login) = st.login.take() {
                let body = Body::Json(serde_json::to_string(&login).unwrap_or_default());
                let t = st.http("POST", "/api/login", body, None);
                st.control = Some((t.id(), Control::Login(login)));
                tasks.push(t);
            } else if !st.config.token.is_empty() {
                if st.needs_snapshot {
                    let next = match &st.config.filling {
                        Some(f) => f.next.as_deref(),
                        None => st.reading.as_ref().and_then(|r| r.next.as_deref()),
                    };
                    let path = match next {
                        Some(next) => format!("/api/snapshot?limit={SNAPSHOT_PAGE}&compact=1&cursor={next}"),
                        None => format!("/api/snapshot?limit={SNAPSHOT_PAGE}&compact=1"),
                    };
                    let t = st.http("GET", &path, Body::Empty, None);
                    st.control = Some((t.id(), Control::Snapshot));
                    tasks.push(t);
                } else if st.pull_at.is_none_or(|t| now >= t && !st.watch.waiting()) {
                    // (while a pull is held open at the server it answers the moment something moves: no timed pull)
                    let path = format!("/api/ops?since={}&limit={PULL_LIMIT}", st.config.cursor);
                    let t = st.http("GET", &path, Body::Empty, None);
                    st.control = Some((t.id(), Control::Pull));
                    tasks.push(t);
                } else if !st.outbox.is_empty() && st.server_too_old_for_hidden() && st.outbox.carries_hidden() {
                    // (it would show the photos on every other device: nothing is sent until the server is updated)
                    st.fail(SERVER_TOO_OLD_FOR_HIDDEN.into());
                } else if !st.outbox.is_empty() && st.server_too_old_for_album_veils() && st.outbox.carries_album_veils() {
                    // (an older server can't read the op, or drops the album's setting)
                    st.fail(SERVER_TOO_OLD_FOR_ALBUM_VEILS.into());
                } else if sendable {
                    let (ops, pushed) = st.outbox.take_push_for(st.push_limit, &self.catalog, st.keeps_format());
                    let body = serde_json::to_string(&proto::Push { base: st.config.cursor, ops, format: SYNC_VERSION }).unwrap_or_default();
                    let t = st.http("POST", "/api/ops", Body::Json(body), None);
                    st.control = Some((t.id(), Control::Push(pushed)));
                    tasks.push(t);
                } else if !st.config.library.is_empty() && st.presets_remote > st.config.presets_version {
                    let t = st.http("GET", "/api/presets", Body::Empty, None);
                    st.control = Some((t.id(), Control::GetPresets));
                    tasks.push(t);
                } else if !st.config.library.is_empty() && self.presets_changed(&mut st) {
                    let presets = self.presets_to_send(&st);
                    let body = serde_json::to_string(&proto::Presets { version: st.config.presets_version, presets: Value::Array(presets.clone()) })
                        .unwrap_or_default();
                    let t = st.http("PUT", "/api/presets", Body::Json(body), None);
                    st.control = Some((t.id(), Control::PutPresets(presets)));
                    tasks.push(t);
                } else if !st.config.library.is_empty()
                    && let Some((control, method, path, body)) = self.doc_request(&mut st)
                {
                    let t = st.http(method, &path, body, None);
                    st.control = Some((t.id(), control));
                    tasks.push(t);
                }
            }
        }
        if st.usage_wanted
            && st.usage_task.is_none()
            && !st.config.token.is_empty()
            && !waiting
            && st.usage_at.is_none_or(|t| t.elapsed() >= USAGE_EVERY)
        {
            st.usage_wanted = false;
            let t = st.http("GET", "/api/usage", Body::Empty, None);
            st.usage_task = Some(t.id());
            tasks.push(t);
        }
        if st.activity_wanted
            && st.activity_task.is_none()
            && !st.config.token.is_empty()
            && !waiting
            && st.activity_at.is_none_or(|t| t.elapsed() >= ACTIVITY_EVERY)
        {
            st.activity_wanted = false;
            let t = st.http("GET", "/api/activity", Body::Empty, None);
            st.activity_task = Some(t.id());
            tasks.push(t);
        }
        // (a side request, best-effort: it never takes the place of the library's own sync, and says nothing while that waits)
        if !st.config.token.is_empty() && !st.config.library.is_empty() && !waiting && st.conflict.is_none() && !st.config.leaving {
            tasks.extend(self.presence_task(&mut st, now));
        }
        if !st.config.token.is_empty() && !st.config.library.is_empty() && !waiting {
            self.blob_tasks(&mut st, now, &mut tasks);
        }
        // nothing queued or running: the next batch of transfers counts from zero
        if st.transfers() == (0, 0) {
            st.up_done = 0;
            st.down_done = 0;
        }
        // signing out: once everything has been sent, the device signs out on the server and the library is emptied
        if st.config.leaving && self.leave_step(&mut st, now) {
            return self.finish_leaving(st, tasks);
        }
        self.sync = Some(st);
        self.processes_after_sync(revision);
        tasks
    }

    /// Photos another device's changes brought in (or put back) on an older rendering process are due to move to the
    /// latest, as those the library opened with are ([`Session::process_update_step`]). Only noted here: this runs after
    /// every request that ends, dozens a tick while previews download, and the move itself runs once a tick.
    fn processes_after_sync(&mut self, revision: u64) {
        if self.catalog.revision != revision {
            self.process_update_due = true;
        }
    }

    /// Photos are still to move to the current process a piece a sync tick ([`Session::process_update_step`]): call
    /// [`Session::sync_tasks`] again soon, as when syncing, though the moves send nothing.
    pub fn sync_upkeep_due(&self) -> bool {
        self.process_update_due
    }

    /// Move a piece of `process_update::PIECE` photos on an older rendering process to the latest
    /// ([`Session::update_outdated_processes`]), once a sync tick, while some are due. The moves stay on this device
    /// (not queued for the server, HB-627). A piece run after every request that ended kept the engine thread busy while
    /// a phone's previews downloaded, and the loupe and the info panel waited (0.8.5, HB-626). Not while the server's
    /// library is still being read or waits for a choice, nor during a slider drag.
    fn process_update_step(&mut self) {
        let Some(st) = self.sync.as_ref() else { return };
        // (nor while its library is read again: the photos it replaces would move twice)
        let settled = st.config.filling.is_none() && !st.needs_snapshot && st.conflict.is_none() && !st.config.leaving && !st.config.wiping;
        if self.process_update_due && settled && self.interaction.is_none() && self.update_outdated_processes_upto(crate::process_update::PIECE) == 0
        {
            self.process_update_due = false;
        }
    }

    /// Plan photo file transfers (when the library or what to keep changed) and start some: what the photo on screen
    /// needs whatever else runs ([`open`]), then, [`BLOB_PARALLEL`] at a time, the smart previews of the photos beside it,
    /// the next steps of uploads under way, the small previews the grid asks for, and the plan.
    fn blob_tasks(&mut self, st: &mut SyncState, now: Instant, tasks: &mut Vec<Task>) {
        // the server's library is being read before it replaces this one's: what is asked for (the photo on
        // screen, the grid's cells) downloads meanwhile, but nothing is planned or sent from a library that is
        // about to be replaced
        let reading = st.needs_snapshot && st.config.filling.is_none();
        self.touch_active(st);
        if !reading && st.config.originals_budget_mb.is_some() && st.evict_at.is_none_or(|t| now >= t) {
            self.evict_originals(st);
            st.evict_at = Some(now + EVICT_EVERY);
        }
        if self.media.smart_dir.is_none() && self.sync_store.is_none() {
            return;
        }
        if st.have.is_none() {
            st.have = Some(self.read_have());
        }
        if !reading {
            self.limit_smart(st, now);
        }
        self.plan_transfers(st, reading, now);
        self.start_open(st, now, tasks);
        // (its preview has the line to itself but for small things: a phone's may be slow)
        let alone = self.open_preview_running(st);
        let near = if alone { Vec::new() } else { self.near_jobs(st, now) };
        let mut near = self.not_running(st, near).into_iter();
        let asked = self.asked_jobs(st, now);
        let mut asked = self.not_running(st, asked).into_iter();
        while st.running() < BLOB_PARALLEL {
            let next = near.next().or_else(|| if reading { None } else { st.ready.pop_front() }).or_else(|| asked.next());
            let next = if reading || alone { next } else { next.or_else(|| st.plan.pop_front()).or_else(|| st.minis.pop_front()) };
            let Some(job) = next else { break };
            self.start_job(st, job, tasks);
        }
        // (what waits, for the counts shown; asked for again next step)
        st.urgent = near.chain(asked).collect();
    }

    /// Make the transfer plan again when what it was made for has changed or a wait is over.
    fn plan_transfers(&mut self, st: &mut SyncState, reading: bool, now: Instant) {
        // a transfer that failed is tried again once its wait is over
        if st.blob_retry.values().any(|t| now >= *t) {
            st.blob_retry.retain(|_, t| now < *t);
            st.plan_gen += 1;
        }
        // (the grid asks for its own again; what is kept offline is planned again)
        st.building.retain(|_, t| now < *t);
        if st.replan_at.is_some_and(|t| now >= t) {
            st.replan_at = None;
            st.plan_gen += 1;
        }
        if st.minis_failed.iter().any(|(t, _)| now >= *t) {
            let (waited, waiting) = std::mem::take(&mut st.minis_failed).into_iter().partition::<Vec<_>, _>(|(t, _)| now >= *t);
            st.minis_failed = waiting;
            st.minis.extend(waited.into_iter().map(|(_, job)| job));
        }
        // (a slider drag changes the catalog every frame, and nothing a plan is made of)
        let key = (self.catalog.revision, st.plan_gen);
        if !reading && st.planned != Some(key) && (self.interaction.is_none() || st.planned.is_none()) {
            let (plan, due) = self.plan_blobs(st, now);
            st.plan = plan.into();
            st.planned = Some(key);
            // (at most every few seconds: a plan walks the whole library)
            st.replan_at = due.map(|t| t.max(now + BUILDING_RETRY));
        }
        let key = (self.catalog.len(), st.minis_gen);
        if !reading && st.config.all_previews && st.minis_planned != Some(key) && self.interaction.is_none() {
            st.minis = self.plan_minis(st, now).into();
            st.minis_planned = Some(key);
        }
    }

    /// Start one transfer, unless its file is on its way, came meanwhile, or signing out makes it pointless.
    fn start_job(&mut self, st: &mut SyncState, mut job: Job, tasks: &mut Vec<Task>) {
        // (signing out sends what is left and downloads nothing: the files would go with the library)
        if st.config.leaving && matches!(job, Job::Get { .. }) {
            return;
        }
        let target = job.target();
        if st.jobs.values().any(|j| j.target() == target) {
            return;
        }
        // (a preview of the lists that came meanwhile, asked for by the grid or the loupe)
        if let Job::Get { blob: Blob::Mini | Blob::Smart, dest, .. } = &job
            && let (Some(have), Some(name)) = (&st.have, Path::new(dest).file_name())
            && have.contains(&*name.to_string_lossy())
        {
            return;
        }
        if let Job::Proxies { key, id, .. } = &job {
            let Some((smart, mini)) = self.proxy_paths(*id) else { return };
            // built before (Build Smart Previews, or an earlier try): send them
            let built = match &self.media.smart_dir {
                Some(_) => crate::smart::is_valid(Path::new(&smart)) && crate::smart::is_valid(Path::new(&mini)),
                None => st.have.as_ref().is_some_and(|h| {
                    let (s, m) = store_proxy_names(key);
                    h.contains(&s) && h.contains(&m)
                }),
            };
            if built {
                job = Job::Put { key: key.clone(), blob: Blob::Smart, path: smart, id: *id, offset: 0 };
            }
        }
        let task = match &job {
            Job::Head { key, .. } => st.http("HEAD", &format!("/api/blobs/original/{key}"), Body::Empty, None),
            Job::Put { key, blob, path, offset, id } => {
                // (the server builds the previews of an original it is sent this way; one that doesn't know the
                // parameter ignores it and the device builds them, see `job_done`. A Panasonic raw's are the device's
                // to build: the frame they show is the photo's, which the server, with the file alone, cannot know)
                let by_device = self.catalog.photo(*id).is_some_and(|p| p.format.eq_ignore_ascii_case("RW2"));
                let ask = if *blob == Blob::Original && st.config.server_builds_previews() && !by_device { "?previews=1" } else { "" };
                let body = if *offset > 0 { Body::FileFrom(path.clone(), *offset) } else { Body::File(path.clone()) };
                st.http("PUT", &format!("/api/blobs/{}/{key}{ask}", blob.name()), body, None)
            }
            Job::Get { key, blob, dest, .. } => st.http("GET", &format!("/api/blobs/{}/{key}", blob.name()), Body::Empty, Some(dest.clone())),
            Job::Proxies { path, id, .. } => {
                let Some((smart, mini)) = self.proxy_paths(*id) else { return };
                let catalogued = self.catalog.photo(*id).map(|p| (p.width, p.height));
                Task::Proxies { id: NEXT_TASK.fetch_add(1, Ordering::Relaxed), original: path.clone(), smart, mini, catalogued }
            }
        };
        st.jobs.insert(task.id(), job);
        tasks.push(task);
    }

    /// The preview files in the previews folder, or in the host's storage.
    fn read_have(&self) -> HashSet<String> {
        match (&self.media.smart_dir, &self.sync_store) {
            (Some(d), _) => read_names(d),
            (None, Some(s)) => s.proxies.clone(),
            (None, None) => HashSet::new(),
        }
    }

    /// How much longer the server's building of `id`'s preview is waited for (tests).
    #[cfg(test)]
    pub(crate) fn sync_building_wait(&self, id: PhotoId) -> Option<Duration> {
        let key = blob_key(self.catalog.photo(id)?)?;
        self.sync.as_ref()?.building.get(&key)?.checked_duration_since(Instant::now())
    }

    /// The previews the server was building are asked for again (tests: instead of waiting seconds).
    #[cfg(test)]
    pub(crate) fn sync_end_building_waits(&mut self) {
        if let Some(st) = self.sync.as_mut() {
            st.building.clear();
            // (time has passed for the plan too, when it waits)
            if st.replan_at.is_some() {
                st.replan_at = Some(Instant::now());
            }
        }
    }

    /// Where a photo's smart and mini previews live on this device: files in the previews folder,
    /// else keys in the host's storage (`None`: neither).
    fn proxy_paths(&self, id: PhotoId) -> Option<(String, String)> {
        let p = self.catalog.photo(id)?;
        if let Some(dir) = &self.media.smart_dir {
            let s = |n: String| dir.join(n).to_string_lossy().to_string();
            return Some((s(crate::smart::synced_file_name(p)), s(mini_file_name(p))));
        }
        let store = self.sync_store.as_ref()?;
        let (smart, mini) = store_proxy_names(&blob_key(p)?);
        Some((format!("{}{smart}", store.prefix), format!("{}{mini}", store.prefix)))
    }

    /// Where a preview file named `name` ([`Session::proxy_names`]) goes: the previews folder, or the
    /// host's storage.
    fn proxy_dest(&self, name: &str) -> String {
        match (&self.media.smart_dir, &self.sync_store) {
            (Some(dir), _) => dir.join(name).to_string_lossy().to_string(),
            (None, Some(s)) => format!("{}{name}", s.prefix),
            (None, None) => name.to_string(),
        }
    }

    /// The file names [`Session::proxy_paths`] ends in, and which of them are here.
    fn proxy_names(&self, p: &Photo, key: &str, have: &HashSet<String>) -> ProxyNames {
        let (smart, mini) = match &self.sync_store {
            Some(_) if self.media.smart_dir.is_none() => store_proxy_names(key),
            _ => (crate::smart::synced_file_name(p), mini_file_name(p)),
        };
        ProxyNames { has_smart: have.contains(&smart), has_mini: have.contains(&mini), smart, mini }
    }

    /// The server's key for a synced photo whose original isn't on this device (`None`: any other photo).
    fn remote_key(&self, p: &Photo) -> Option<String> {
        if !is_remote(p) {
            return None;
        }
        let key = blob_key(p)?;
        let in_store = self.media.smart_dir.is_none() && self.sync_store.as_ref().is_some_and(|s| s.originals.contains(&key));
        (!in_store).then_some(key)
    }

    /// The face tile the sync server can cut for `p`, when that is how this device should get it ([`crate::face_tiles::ServerTile`]):
    /// a synced photo none of whose previews is here, as imported (upright, uncropped, unedited: the server renders its
    /// previews neutrally), for a user the server finds the faces of. `square` is the square around the face as
    /// [`Session::face_job`] cuts it, `edge` the tile's size.
    pub(crate) fn server_face_tile(&self, p: &Photo, square: lightcraft_geom::Rect, edge: usize) -> Option<crate::face_tiles::ServerTile> {
        // (the browser's own requests are the web build's; it renders from the preview it asks for)
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (p, square, edge);
            None
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let st = self.sync.as_ref().filter(|st| st.has_token() && !st.config.paused && !st.config.leaving)?;
            if !self.vision.server_faces() || p.develop.orientation != lightcraft_geom::Orientation::Normal || p.is_cropped() || p.is_edited() {
                return None;
            }
            let key = self.remote_key(p)?;
            if self.synced_tier(p) != Some(0) || ![square.x0, square.y0, square.x1, square.y1].iter().all(|v| v.is_finite()) {
                return None;
            }
            let path =
                format!("/api/faces/tile?hash={key}&x0={:.6}&y0={:.6}&x1={:.6}&y1={:.6}&edge={edge}", square.x0, square.y0, square.x1, square.y1);
            let url = st.url(&path);
            // (one the server could not give a moment ago: the photo's preview is asked for instead, and renders it)
            (!face_tile_unavailable(&url)).then(|| crate::face_tiles::ServerTile { url, token: st.config.token.clone(), edge })
        }
    }

    /// Which previews a synced photo whose original isn't on this device has here: 0 none, 1 the
    /// mini, 2 the smart preview (`None`: not such a photo). Part of render keys, so a view rendered
    /// from the mini preview renders again once the smart one arrives.
    pub fn synced_tier(&self, p: &Photo) -> Option<u8> {
        let st = self.sync.as_ref()?;
        let key = self.remote_key(p)?;
        let Some(have) = &st.have else { return Some(0) };
        let n = self.proxy_names(p, &key, have);
        Some(if n.has_smart { 2 } else { u8::from(n.has_mini) })
    }

    /// Whether `p` is a synced photo whose original and previews aren't here yet while this device is syncing:
    /// a render that failed for want of them is a wait, not an error (see [`Session::synced_tier`]).
    pub fn awaiting_preview(&self, p: &Photo) -> bool {
        self.sync.as_ref().is_some_and(|st| st.has_token() && !st.config.paused) && self.synced_tier(p) == Some(0)
    }

    /// The download of `p`'s preview `blob` (a smart or mini one) when `p` is a synced photo whose
    /// original isn't here, that preview isn't here (for a mini: nor the smart one), no failure of
    /// its files is being waited out and the server isn't building it right now.
    fn preview_get(&self, st: &SyncState, p: &Photo, blob: Blob, now: Instant) -> Option<Job> {
        let key = self.remote_key(p)?;
        if st.blob_retry.get(&key).is_some_and(|t| now < *t) || st.building.get(&key).is_some_and(|t| now < *t) {
            return None;
        }
        let n = self.proxy_names(p, &key, st.have.as_ref()?);
        let name = match blob {
            Blob::Smart if !n.has_smart => n.smart,
            Blob::Mini if !n.has_smart && !n.has_mini => n.mini,
            _ => return None,
        };
        Some(Job::Get { dest: self.proxy_dest(&name), key, blob, id: p.id })
    }

    /// The mini previews of the cells the grid asked for in its last [`ASK_TICKS`] steps — those on screen before those
    /// only in its reach, the most recent ask first (within a step, in the order the cells were drawn): the ones not
    /// here. Cells scrolled out of reach are forgotten.
    fn asked_jobs(&mut self, st: &SyncState, now: Instant) -> Vec<Job> {
        let tick = self.media.thumb_tick;
        self.media.thumb_asks.retain(|_, a| tick.saturating_sub(a.tick) <= ASK_TICKS);
        let mut asked: Vec<(bool, std::cmp::Reverse<u64>, u64, PhotoId)> =
            self.media.thumb_asks.iter().map(|(id, a)| (!a.shown, std::cmp::Reverse(a.tick), a.seq, *id)).collect();
        asked.sort_unstable();
        asked.into_iter().filter_map(|(_, _, _, id)| self.preview_get(st, self.catalog.photo(id)?, Blob::Mini, now)).collect()
    }

    /// The `jobs` whose files aren't on their way.
    fn not_running(&self, st: &SyncState, jobs: Vec<Job>) -> Vec<Job> {
        let running: HashSet<String> = st.jobs.values().map(Job::target).collect();
        jobs.into_iter().filter(|job| !running.contains(&job.target())).collect()
    }

    /// Where a synced photo's original stands on this device, for the photo screen: `"original"` (downloaded,
    /// the photo is edited from it), `"loading"` (on its way, with `progress` 0..1 once bytes arrive) or
    /// `"preview"` (not coming now: syncing is paused or signed out, or the download failed and waits). `None`
    /// for a photo this device has its own file of, or a library that isn't synced.
    pub fn original_status(&self, id: PhotoId) -> Option<Value> {
        let st = self.sync.as_ref()?;
        let p = self.catalog.photo(id)?;
        let Source::File { path } = &p.source else { return None };
        let Some(key) = self.remote_key(p) else {
            let downloaded = is_remote(p) || self.originals_dir().is_some_and(|d| Path::new(path).starts_with(d));
            return downloaded.then(|| json!({"state": "original"}));
        };
        // kept where its device keeps it: never on the server, edited from its previews here
        if let Some(o) = &p.origin {
            return Some(json!({"state": "preview", "kept": o}));
        }
        let running = st.jobs.values().find_map(|j| match j {
            Job::Get { key: k, blob: Blob::Original, dest, .. } if *k == key => Some(dest),
            _ => None,
        });
        if let Some(dest) = running {
            // (the download grows `<dest>.part`, see `http`)
            let got = std::fs::metadata(format!("{dest}.part")).map_or(0, |m| m.len());
            // (whole percents: each change is a state event for the frontends)
            let progress = (p.file_size > 0 && got > 0).then(|| (got as f64 * 100.0 / p.file_size as f64).floor().min(100.0) / 100.0);
            return Some(json!({"state": "loading", "progress": progress}));
        }
        // a clip's original comes only once the frontend asks for it (`sync.downloadOriginals`, `open_original_get`)
        if p.kind == lightcraft_catalog::MediaKind::Video && !st.want_originals.contains(&key) {
            return Some(json!({"state": "onRequest"}));
        }
        let coming = st.has_token()
            && !st.config.paused
            && !st.config.leaving
            && self.originals_dir().is_some()
            && st.blob_retry.get(&key).is_none_or(|t| Instant::now() >= *t);
        Some(json!({"state": if coming { "loading" } else { "preview" }}))
    }

    /// The download of the open photo's original, once its smart preview is here: the smart preview is
    /// an 8-bit proxy that bands when edited, so the photo is edited from the original as soon as it
    /// arrives (it then stays like any downloaded original, under [`SyncConfig::originals_budget_mb`]).
    /// Only into an originals folder on a disk, never the browser's storage. A clip's only once the frontend has asked
    /// for it (`sync.downloadOriginals`, when it stays on screen or plays): a clip paged past downloads nothing.
    fn open_original_get(&self, st: &SyncState, p: &Photo, now: Instant) -> Option<Job> {
        if p.origin.is_some() {
            return None;
        }
        let key = self.remote_key(p)?;
        // (asked for, it comes here, ahead of the planned transfers, as a picture's does)
        if p.kind == lightcraft_catalog::MediaKind::Video && !st.want_originals.contains(&key) {
            return None;
        }
        // (waiting for the smart preview also keeps a failed original from holding its download back: they share a key;
        // one the server can't make is no reason to wait: this device draws the photo from its original)
        let waits = st.blob_retry.get(&key).is_some_and(|t| now < *t) || !self.proxy_names(p, &key, st.have.as_ref()?).has_smart;
        if waits && !st.cant_preview(&key) {
            return None;
        }
        let Source::File { path } = &p.source else { return None };
        let dest = self.originals_dir()?.join(&key).join(file_name_of(path, &p.file_name));
        Some(Job::Get { key, blob: Blob::Original, dest: dest.to_string_lossy().to_string(), id: p.id })
    }

    /// Where downloaded originals are kept.
    pub(crate) fn originals_dir(&self) -> Option<PathBuf> {
        self.library.as_ref().filter(|l| l.on_disk).map(|l| l.dir.join("sync").join("originals"))
    }

    /// Photo file transfers this device needs besides the previews on screen: uploads of the
    /// originals it has that the server doesn't, the smart previews of what's available offline and
    /// wanted originals. Made again whenever the library changes, so a synced photo that needs
    /// none of these costs no allocation. With it, when a preview kept offline that the server is building
    /// is due again (it is left out until then).
    fn plan_blobs(&self, st: &SyncState, now: Instant) -> (Vec<Job>, Option<Instant>) {
        let retry_ok = |key: &str| st.blob_retry.get(key).is_none_or(|t| now >= *t);
        let offline::Kept { smart: offline, originals: offline_originals } = self.offline_kept(&st.config, true);
        let originals_dir = self.originals_dir();
        let store = self.sync_store.as_ref().filter(|_| self.media.smart_dir.is_none());
        let originals = st.config.store_originals || !st.want_originals.is_empty() || !offline_originals.is_empty();
        let (mut ups, mut smart, mut downloads) = (Vec::new(), Vec::new(), Vec::new());
        let mut due: Option<Instant> = None;
        // (a virtual copy shares its master's files: only what is kept of a copy alone is fetched for it, once)
        let mut for_copies = HashSet::new();
        for p in self.catalog.photos().filter(|p| !p.local) {
            let Source::File { path } = &p.source else { continue };
            let remote = path.starts_with(PATH_PREFIX);
            let pinned = remote && offline.contains(&p.id);
            let kept = remote && offline_originals.contains(&p.id);
            let copy = p.copy_of.is_some();
            if copy && (!pinned || p.copy_of.is_some_and(|m| offline.contains(&m) && (!kept || offline_originals.contains(&m)))) {
                continue;
            }
            if remote && store.is_none() && !pinned && !originals {
                continue;
            }
            let Some(key) = blob_key(p) else { continue };
            // this device has the file: on its disk, or in the host's storage
            let here = match (remote, store.is_some_and(|s| s.originals.contains(&key))) {
                (false, _) => Some(path.clone()),
                (true, true) => Some(BrowserStore::original_key(&key)),
                (true, false) => None,
            };
            if let Some(file) = here {
                if !copy && !st.uploaded.contains(&key) && !st.refused.contains(&key) && retry_ok(&key) {
                    match &p.origin {
                        None => ups.push(Job::Head { key, path: file, id: p.id }),
                        // kept where it is: the server gets its previews, never the original (built from the copy
                        // here, so not while that is gone: the photo library's copy comes back when it is opened)
                        Some(_) if remote || Path::new(&file).is_file() => ups.push(Job::Proxies { key, path: file, id: p.id }),
                        Some(_) => {}
                    }
                }
                continue;
            }
            if pinned && let Some(job) = self.preview_get(st, p, Blob::Smart, now) {
                if !copy || for_copies.insert(job.target()) {
                    smart.push(job);
                }
            } else if pinned && let Some(t) = st.building.get(&key) {
                due = Some(due.map_or(*t, |d| d.min(*t)));
            }
            let asked = st.config.store_originals || st.want_originals.contains(&key);
            let wanted = if copy { kept && !asked } else { kept || asked };
            if wanted && p.origin.is_none() && (retry_ok(&key) || st.cant_preview(&key)) {
                let dest = match (&originals_dir, store) {
                    (Some(odir), _) => Some(odir.join(&key).join(file_name_of(path, &p.file_name)).to_string_lossy().to_string()),
                    (None, Some(_)) => Some(BrowserStore::original_key(&key)),
                    (None, None) => None,
                };
                if let Some(dest) = dest
                    && (!copy || for_copies.insert(dest.clone()))
                {
                    downloads.push(Job::Get { key, blob: Blob::Original, dest, id: p.id });
                }
            }
        }
        (ups.into_iter().chain(smart).chain(downloads).collect(), due)
    }

    /// With [`SyncConfig::all_previews`]: the mini previews of every synced photo whose original
    /// isn't here and that has no preview here yet (one pass over the library: a while in a big one).
    fn plan_minis(&self, st: &SyncState, now: Instant) -> Vec<Job> {
        self.catalog.photos().filter(|p| p.copy_of.is_none()).filter_map(|p| self.preview_get(st, p, Blob::Mini, now)).collect()
    }

    /// Mini previews this device doesn't have yet (of synced photos whose original isn't here), and
    /// about how many bytes downloading them all would take, at what the server's minis weigh on
    /// average once it said so (`sync.usage`). Counted again when photos come or go (a while in a big
    /// library); `None` while the server's library is still being read.
    pub fn sync_previews_left(&mut self) -> Option<(usize, u64)> {
        let st = self.sync.as_ref().filter(|st| st.reading().is_none())?;
        let n = match st.minis_left {
            Some((photos, n)) if photos == self.catalog.len() => n,
            _ => {
                let none = HashSet::new();
                let have = st.have.as_ref().unwrap_or(&none);
                let missing = |p: &Photo| {
                    self.remote_key(p).is_some_and(|key| {
                        let n = self.proxy_names(p, &key, have);
                        !n.has_smart && !n.has_mini
                    })
                };
                self.catalog.photos().filter(|p| p.copy_of.is_none() && missing(p)).count()
            }
        };
        let each = st.usage.as_ref().map(|u| u.mini).filter(|m| m.files > 0).map_or(MINI_BYTES_GUESS, |m| m.bytes / m.files);
        let photos = self.catalog.len();
        if let Some(st) = self.sync.as_mut() {
            st.minis_left = Some((photos, n));
        }
        Some((n, (n as u64).saturating_mul(each)))
    }

    /// A finished task.
    pub fn sync_done(&mut self, done: Done) {
        let t0 = Instant::now();
        let Some(mut st) = self.sync.take() else { return };
        let revision = self.catalog.revision;
        // (what the step was, for the slow-step line)
        let mut step = ("answer", "");
        if st.control.as_ref().is_some_and(|(id, _)| *id == done.id) {
            if let Some((_, c)) = st.control.take() {
                step = (c.name(), "");
                let was_second = st.on_fallback;
                st.unreachable = done.status == 0;
                // (no answer from the server: its other address, if it has one, is tried next, without the wait of a failure)
                if done.status == 0 {
                    st.try_other_address();
                }
                self.control_done(&mut st, c, &done);
                if st.on_fallback != was_second {
                    st.retry_at = None;
                    st.backoff = Duration::from_secs(1);
                }
            }
        } else if let Some(aux) = st.aux.remove(&done.id) {
            step.0 = "vision";
            self.vision_server_done(&mut st, aux, &done);
        } else if let Some(kind) = st.shares.take_kind(done.id) {
            step.0 = "share";
            self.share_done(&mut st, kind, &done);
        } else if st.usage_task == Some(done.id) {
            step.0 = "usage";
            st.usage_task = None;
            st.usage_done(&done);
        } else if st.activity_task == Some(done.id) {
            step.0 = "activity";
            st.activity_task = None;
            st.activity_done(&done);
        } else if st.is_presence(done.id) {
            step.0 = "presence";
            st.presence_done(&done);
        } else if st.is_watch(done.id) {
            step.0 = "held pull";
            st.watch_done(&done);
        } else if let Some(job) = st.jobs.remove(&done.id) {
            let (sends, what, _) = job.what();
            step = (if sends { "upload: " } else { "download: " }, what);
            // (one told to stop didn't fail; one that was whole before it heard of it came)
            if !st.stopping.remove(&done.id) || done.ok() {
                self.job_done(&mut st, job, &done);
            } else {
                st.plan_gen += 1;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        flow::ended(done.id);
        self.sync = Some(st);
        self.processes_after_sync(revision);
        if let Err(e) = self.persist() {
            log::error!("sync: {e}");
        }
        lightcraft_catalog::slow::note(t0.elapsed(), format_args!("sync {}{} ({} photos)", step.0, step.1, self.catalog.len()));
    }

    #[allow(clippy::cognitive_complexity)]
    fn control_done(&mut self, st: &mut SyncState, c: Control, d: &Done) {
        if d.status == 401 && !matches!(c, Control::Login(_)) {
            st.signed_out("the server signed this device out: sign in again");
            return;
        }
        match c {
            Control::Login(login) => match (d.ok(), decode::<proto::Device>(d)) {
                (true, Ok(dev)) if dev.space == 0 || dev.space > MAX_SPACE => st.signed_out("the server gave this device an unusable id space"),
                (true, Ok(dev)) => {
                    if !st.config.library.is_empty() && st.config.library != dev.library {
                        st.signed_out(NOT_THIS_LIBRARY);
                        return;
                    }
                    st.config.token = dev.token;
                    st.config.device = dev.device;
                    st.config.space = dev.space;
                    self.catalog.set_id_space(dev.space);
                    st.needs_snapshot = true;
                    st.succeeded();
                }
                (true, Err(e)) => st.signed_out(&e),
                (false, _) if d.status == 401 => st.signed_out("wrong user name or password"),
                (false, _) if d.status == 0 || d.status >= 500 => {
                    // try again later: the server may be away
                    st.login = Some(login);
                    st.fail(why(d));
                }
                (false, _) => st.signed_out(&why(d)),
            },
            Control::Snapshot => {
                match (d.ok(), proto::Snapshot::from_json(&d.body).map_err(|e| format!("unexpected answer from the server ({e})"))) {
                    (true, Ok(page)) if self.interaction.is_some() => st.held_snapshot = Some(page),
                    (true, Ok(page)) => self.page_done(st, page),
                    (true, Err(e)) => st.fail(unread(d, e)),
                    // the copy being read is gone: from the start
                    (false, _) if d.status == 410 => {
                        st.reading = None;
                        if let Some(f) = st.config.filling.as_mut() {
                            f.next = None;
                        }
                    }
                    (false, _) => st.fail(why(d)),
                }
            }
            Control::Pull => match d.status {
                410 => st.needs_snapshot = true,
                _ if d.ok() => match decode::<proto::Ops>(d) {
                    Ok(ops) => {
                        let (more, any) = (ops.ops.len() >= PULL_LIMIT, !ops.ops.is_empty());
                        if st.server_format.replace(ops.format) != Some(ops.format) {
                            st.outbox.try_refused();
                        }
                        if st.config.read_as < SYNC_VERSION && ops.format > st.config.read_as.max(READ_AS_BEFORE_NOTED) {
                            st.needs_snapshot = true;
                        } else {
                            st.config.read_as = SYNC_VERSION;
                        }
                        st.server_hash = Some(ops.hash);
                        st.watch.wait = ops.wait;
                        st.presets_remote = ops.presets;
                        st.note_docs(&ops.docs);
                        if self.interaction.is_some() {
                            st.held.extend(ops.ops);
                        } else {
                            self.apply_pulled(st, ops.ops);
                        }
                        let now = Instant::now();
                        if any {
                            st.lively = now;
                        }
                        st.pull_at = (!more).then(|| now + pull_gap(now.duration_since(st.lively)));
                        // at the server's head, what was removed on other devices meanwhile is gone here too: the queue that
                        // couldn't be read is rebuilt from the library read now
                        st.needs_snapshot |= !more && st.config.requeue;
                        st.succeeded();
                    }
                    Err(e) => st.fail(unread(d, e)),
                },
                _ => st.fail(why(d)),
            },
            Control::Push(pushed) => match d.status {
                409 => st.pull_at = None,
                422 => {
                    let r = decode::<proto::Refused>(d);
                    log::warn!("sync: the server refused a change ({r:?}); reloading the library");
                    if let Ok(r) = r {
                        st.outbox.rejected(&pushed, r.index);
                    }
                    st.needs_snapshot = true;
                }
                400 | 413 | 426 => st.push_refused(&pushed, d),
                _ if d.ok() => match decode::<proto::Head>(d) {
                    Ok(h) => {
                        st.outbox.acked(&pushed);
                        st.push_limit = (st.push_limit * 2).min(PUSH_LIMIT);
                        st.config.cursor = h.head;
                        // (someone is working here: the other devices' answers are asked for at the fast rhythm again, from now)
                        let now = Instant::now();
                        st.lively = now;
                        st.pull_at = st.pull_at.map(|t| t.min(now + POLL));
                        st.succeeded();
                    }
                    Err(e) => st.fail(e),
                },
                _ => st.fail(why(d)),
            },
            Control::GetPresets => match (d.ok(), decode::<proto::Presets>(d)) {
                (true, Ok(p)) => {
                    self.take_presets(st, p);
                    st.succeeded();
                }
                (true, Err(e)) => st.fail(e),
                (false, _) => st.fail(why(d)),
            },
            Control::GetDoc(name) => self.doc_got(st, &name, d),
            Control::PutDoc(name, sent) => self.doc_put(st, &name, sent, d),
            Control::PutPresets(sent) => match d.status {
                // another device changed them first: the answer is theirs, merge and send again
                412 => match decode::<proto::Presets>(d) {
                    Ok(p) => self.take_presets(st, p),
                    Err(e) => st.fail(e),
                },
                _ if d.ok() => match serde_json::from_str::<Value>(&d.body).ok().and_then(|v| v["version"].as_u64()) {
                    Some(v) => {
                        st.config.presets_version = v;
                        st.presets_remote = st.presets_remote.max(v);
                        st.presets_base = sent;
                        st.presets_base_dirty = true;
                        st.presets_seen = None;
                        st.succeeded();
                    }
                    None => st.fail("unexpected answer from the server".into()),
                },
                _ => st.fail(why(d)),
            },
        }
    }

    /// This device's user presets, as synced.
    fn user_presets(&self) -> Vec<Value> {
        self.presets.iter().filter(|p| !p.builtin).filter_map(|p| serde_json::to_value(p).ok()).collect()
    }

    /// The ids of the built-in presets, and of this device's user presets.
    fn preset_ids(&self) -> (HashSet<String>, HashSet<String>) {
        let (builtin, user): (Vec<_>, Vec<_>) = self.presets.iter().partition(|p| p.builtin);
        (builtin.into_iter().map(|p| p.id.clone()).collect(), user.into_iter().map(|p| p.id.clone()).collect())
    }

    /// The presets document this device sends: its user presets, then what it left out of the
    /// server's as last synced ([`presets_left_out`]), as it came. Leaving a preset out (past
    /// [`PRESETS_MAX`], not readable here) then never deletes it for the user's other devices.
    fn presets_to_send(&self, st: &SyncState) -> Vec<Value> {
        let mut out = self.user_presets();
        let (builtin, own) = self.preset_ids();
        out.extend(presets_left_out(&st.presets_base, &builtin, &own, PRESETS_MAX));
        out
    }

    /// Did the user presets change since they were last synced? (Compared only after presets.json
    /// was written, which happens when they change.)
    fn presets_changed(&self, st: &mut SyncState) -> bool {
        let generation = self.library.as_ref().map(|l| l.presets_gen());
        if st.presets_seen != generation {
            st.presets_seen = generation;
            st.presets_changed = self.presets_to_send(st) != st.presets_base;
        }
        st.presets_changed
    }

    /// The server's presets document (`theirs`) merged into this device's.
    fn take_presets(&mut self, st: &mut SyncState, theirs: proto::Presets) {
        let remote: Vec<Value> = theirs.presets.as_array().cloned().unwrap_or_default();
        let merged = merge_presets(&st.presets_base, &self.user_presets(), &remote);
        let (builtin, own) = self.preset_ids();
        let users = hold_presets(&merged, &builtin, &own, PRESETS_MAX);
        self.presets.retain(|p| p.builtin);
        self.presets.extend(users);
        // (the whole document: what wasn't held is sent back from it, `presets_to_send`)
        st.presets_base = remote;
        st.presets_base_dirty = true;
        st.config.presets_version = theirs.version;
        st.presets_remote = st.presets_remote.max(theirs.version);
        st.presets_seen = None;
    }

    /// A page of the server's library (or all of it, from a server that doesn't page): into the
    /// library being filled in, or added to the pages read so far and, after the last, adopted.
    fn page_done(&mut self, st: &mut SyncState, page: proto::Snapshot) {
        if let Some(f) = st.config.filling.clone() {
            if page.library != st.config.library {
                // (the server's library was replaced meanwhile: that is said when it is adopted)
                st.config.filling = None;
            } else if f.next.is_none() {
                return self.start_filling(st, page, true);
            } else if page.seq != f.seq {
                if let Some(f) = st.config.filling.as_mut() {
                    f.next = None;
                }
                return st.fail("the server's library changed while it was read: reading it again".into());
            } else {
                return self.fill(st, page);
            }
        }
        let mut page = page;
        // this library read again: its photos that didn't change are the open library's, not a second copy of them
        // (both copies of a big library held at once filled the memory, HB-236)
        if !st.config.library.is_empty() && page.library == st.config.library {
            lightcraft_catalog::sync::share_unchanged(&self.catalog, &mut page.catalog);
        }
        let first = st.reading.is_none();
        let snap = match st.reading.take() {
            None => page,
            Some(mut read) => {
                if !read.add_page(page) {
                    return st.fail("the server's library changed while it was read: reading it again".into());
                }
                read
            }
        };
        // joining with nothing of its own: the server's library replaces this one, so it shows as it comes
        if first && snap.next.is_some() && st.config.library.is_empty() && !snap.library.is_empty() && !self.has_own_photos() {
            return self.start_filling(st, snap, false);
        }
        if snap.next.is_some() {
            // (the next page on the next round)
            st.reading = Some(snap);
            st.succeeded();
        } else {
            self.snapshot_done(st, snap);
        }
    }

    /// The first page of the server's library becomes this one, the rest goes in as it comes
    /// ([`Filling`]). `again`: a read that started over (its copy was gone).
    fn start_filling(&mut self, st: &mut SyncState, page: proto::Snapshot, again: bool) {
        let mut c = page.catalog;
        lightcraft_catalog::sync::sanitize(&mut c);
        c.set_id_space(st.config.space);
        let restarted = again || st.config.filling.as_ref().is_some_and(|f| f.restarted);
        st.config.filling = Some(Filling { seq: page.seq, next: page.next, read: c.len(), total: page.total.unwrap_or(0), restarted });
        st.config.library = page.library;
        st.planned = None;
        self.forget_selection();
        self.replace_catalog(c);
        self.filled_if_done(st);
    }

    /// The next page of a library being filled in: its photos are added (logged like pulled changes).
    fn fill(&mut self, st: &mut SyncState, page: proto::Snapshot) {
        for p in page.catalog.photos() {
            let op = Op::AddPhoto { photo: Box::new(Photo::clone(p)) };
            match self.catalog.apply(op.clone()) {
                Ok(_) => self.pending_log.push(op),
                Err(e) => log::warn!("sync: photo {} of the server's library doesn't go in here ({e})", p.id.0),
            }
        }
        if let Some(f) = st.config.filling.as_mut() {
            f.read = f.read.saturating_add(page.catalog.len());
            f.next = page.next;
        }
        self.filled_if_done(st);
    }

    /// After the last page: this library is at the copy's op, and pulls what changed since.
    fn filled_if_done(&mut self, st: &mut SyncState) {
        let Some(f) = st.config.filling.take_if(|f| f.next.is_none()) else {
            return st.succeeded();
        };
        if f.restarted {
            // what was changed here while it was read, made again on what was read the second time
            let mut c = self.catalog.clone();
            let dropped = st.outbox.rebase(&self.catalog, &mut c);
            if dropped > 0 {
                log::info!("sync: {dropped} change(s) made here no longer apply to the server's library");
            }
            self.replace_catalog(c);
        }
        st.config.cursor = f.seq;
        st.config.read_as = SYNC_VERSION;
        st.config.dropped_sent = true;
        st.needs_snapshot = false;
        st.planned = None;
        st.succeeded();
    }

    /// Photos the user put in this library (not the demo photos a new one starts with, nor Local
    /// records), or albums that hold some.
    fn has_own_photos(&self) -> bool {
        let user_photo = |p: &Photo| !p.local && !matches!(p.source, Source::Demo { .. });
        self.catalog.photos().any(|p| user_photo(p))
            || self.catalog.albums().any(|a| a.smart.is_some() || a.photos.iter().any(|id| self.catalog.photo(*id).is_some_and(|p| user_photo(p))))
    }

    fn snapshot_done(&mut self, st: &mut SyncState, snap: proto::Snapshot) {
        match self.adopt_snapshot(st, snap) {
            Ok(()) => st.succeeded(),
            Err(e) => st.signed_out(&e),
        }
    }

    /// Apply other devices' ops (merged with this device's pending changes).
    fn apply_pulled(&mut self, st: &mut SyncState, ops: Vec<(u64, Op)>) {
        // (first: another device's edit comes without what the server dropped, and is merged with what is queued)
        self.send_dropped(st);
        let mut removed = false;
        let mut applied = false;
        let shown = self.active();
        for (seq, op) in ops {
            if seq <= st.config.cursor {
                continue;
            }
            let merged = st.outbox.merge_remote(&op);
            if let Some(op) = merged {
                removed |= is_removal(&op);
                // (an edit of the photo shown here, made on a device that shows it too: the frontend may say so)
                if matches!(&op, Op::SetDevelop { id, .. } if Some(*id) == shown) {
                    st.presence.remote_edit();
                }
                match self.catalog.apply(op.clone()) {
                    Ok(_) => {
                        self.pending_log.push(op);
                        applied = true;
                    }
                    // our own photo coming back after a lost acknowledgement, already here
                    Err(_) if matches!(&op, Op::AddPhoto { photo } if self.catalog.photo(photo.id).is_some()) => {}
                    Err(e) => {
                        log::warn!("sync: a change from another device doesn't apply here ({e}); reloading the library");
                        st.needs_snapshot = true;
                    }
                }
            }
            st.config.cursor = seq;
        }
        if applied {
            // undo steps restore whole values: never let them silently revert another device's edit
            self.redo.clear();
            if removed {
                self.undo.clear();
            }
        }
    }

    /// Once, with the server's first answer to a build that holds back what an older server can't keep: queue again what
    /// such a server dropped of the edits older builds sent. One updated since has its library read
    /// again, to tell what it dropped from what another device changed ([`Session::adopt_snapshot`]).
    fn send_dropped(&self, st: &mut SyncState) {
        if st.config.dropped_sent || st.needs_snapshot {
            return;
        }
        if lightcraft_catalog::sync::may_have_dropped(&self.catalog) {
            if st.keeps_format() >= 28 {
                st.needs_snapshot = true;
                return;
            }
            let n = st.outbox.send_dropped(&self.catalog, None);
            log::info!("sync: {n} edit(s) this server dropped wait here until it is updated");
        }
        st.config.dropped_sent = true;
    }

    /// The server's library (`snap`) becomes this one: at sign-in, or to repair a copy that
    /// went wrong. This device's own state (Local records, where its files are, History) and its
    /// pending changes are kept on top.
    fn adopt_snapshot(&mut self, st: &mut SyncState, snap: proto::Snapshot) -> std::result::Result<(), String> {
        st.needs_snapshot = false;
        st.config.read_as = SYNC_VERSION;
        let dropped_sent = std::mem::replace(&mut st.config.dropped_sent, true);
        // (joining, every photo here is queued or chosen about anyway)
        let requeue = std::mem::take(&mut st.config.requeue);
        // joining: this library's ids name other photos than the server's
        let joining = st.config.library != snap.library;
        if joining {
            if !st.config.library.is_empty() {
                return Err(NOT_THIS_LIBRARY.into());
            }
            // the procedural demo photos a new library starts with don't count: the server's
            // library replaces them (an empty one too: they are never uploaded on their own)
            let has_photos = self.has_own_photos();
            let server_empty = snap.seq == 0 && snap.catalog.is_empty() && snap.catalog.albums().next().is_none();
            if server_empty && has_photos {
                // the first device: upload this library
                st.config.library = snap.library;
                st.config.cursor = 0;
                st.outbox.seed(&self.catalog);
                return Ok(());
            }
            if has_photos {
                if st.merge {
                    return self.join_by_merging(st, snap);
                }
                // two libraries that never met: the user chooses ([`Session::sync_resolve`]); nothing is
                // pulled or pushed meanwhile
                let same = same_files(&self.catalog, &snap.catalog);
                let info = ConflictInfo {
                    server: st.config.server.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/').to_string(),
                    user: st.config.user.clone(),
                    here: join::counts(&self.catalog),
                    there: join::counts(&snap.catalog),
                    shared: join::shared_photos(&same_files_joined(&self.catalog, &same), &snap.catalog),
                };
                st.conflict = Some(Conflict { snapshot: snap, info, same });
                return Ok(());
            }
            st.config.library = snap.library;
        }
        let mut c: Catalog = snap.catalog;
        lightcraft_catalog::sync::sanitize(&mut c);
        if joining {
            // nothing of the (empty or demo-only) library joining carries over by id
            self.forget_selection();
        } else {
            carry_local(&self.catalog, &mut c);
        }
        c.set_id_space(st.config.space);
        if requeue && !joining {
            let n = st.outbox.requeue_missing(&self.catalog, &c);
            log::info!("sync: the queue that couldn't be read is rebuilt: {n} photo(s) the server lacks queued again");
        }
        if !dropped_sent && !joining {
            let n = st.outbox.send_dropped(&self.catalog, Some(&c));
            log::info!("sync: {n} edit(s) an older server dropped queued again");
        }
        let dropped = st.outbox.rebase(&self.catalog, &mut c);
        if dropped > 0 {
            log::info!("sync: {dropped} change(s) made here no longer apply to the server's library");
        }
        if !joining {
            // photos added here and not pushed yet came back with the replay in their shared form: they are
            // still files on this disk (a library joined to the server's has a queue of them)
            carry_local(&self.catalog, &mut c);
        }
        st.config.cursor = snap.seq;
        st.planned = None;
        self.replace_catalog(c);
        Ok(())
    }

    /// A synced library was just read (`logged`: its catalog log's length, [`SyncConfig::logged`]). Its pending
    /// changes are made again on it: the queue is written before the log, so a crash in between leaves a change in
    /// the queue the catalog lacks. The first pull then merges what other devices changed since the cursor with them,
    /// as while the library is open (every open with a change waiting read the server's whole library again, HB-630).
    /// Only a log shorter than when `sync.json` was written reads it again: it lost changes pulled before the cursor
    /// (natively the log is written by a thread of its own, after `sync.json` may be).
    pub(crate) fn sync_opened(&mut self, logged: u64) {
        let Some(st) = self.sync.as_mut().filter(|st| !st.config.library.is_empty()) else { return };
        if logged < st.config.logged {
            log::warn!("sync: the catalog log holds {logged} changes, {} when last synced: reading the server's library again", st.config.logged);
            st.needs_snapshot = true;
        }
        if st.outbox.is_empty() {
            return;
        }
        let revision = self.catalog.revision;
        let made = st.outbox.replay(&mut self.catalog);
        if made.is_empty() {
            // (nothing changed: the catalog is still the one its snapshot holds, and closing doesn't write it again)
            self.catalog.revision = revision;
        } else {
            log::info!("sync: {} pending change(s) the catalog log lacked made again", made.len());
            self.pending_log.extend(made);
        }
    }

    /// This library has photos and the server already has a library: without the person's say-so say what a merge
    /// would do; with it, merge. The result is the server's library with this one's changes made on top, so they
    /// reach the server (and every other device) like any edit; what belongs to this device alone — where its
    /// files are, History, Local records — is carried over under the new ids.
    fn join_by_merging(&mut self, st: &mut SyncState, snap: proto::Snapshot) -> std::result::Result<(), String> {
        let same = same_files(&self.catalog, &snap.catalog);
        let merged = lightcraft_catalog::merge::merge(&same_files_joined(&self.catalog, &same), snap.catalog, st.config.space);
        let r = merged.report.clone();
        st.merge = false;
        let mut c = merged.catalog;
        lightcraft_catalog::merge::carry_local_mapped(&self.catalog, &mut c, &merged.photos);
        lightcraft_catalog::sync::sanitize(&mut c);
        st.config.library = snap.library;
        st.config.cursor = snap.seq;
        st.outbox = merged.outbox;
        // what this device keeps offline is named by the new ids
        st.config.offline_photos = st.config.offline_photos.iter().filter_map(|id| merged.photos.get(id).copied()).collect();
        st.config.offline_excluded = st.config.offline_excluded.iter().filter_map(|id| merged.photos.get(id).copied()).collect();
        st.config.offline_albums = st.config.offline_albums.iter().filter_map(|id| merged.albums.get(id).copied()).collect();
        st.config.offline_originals = st.config.offline_originals.iter().filter_map(|id| merged.albums.get(id).copied()).collect();
        st.planned = None;
        st.merged = Some(r);
        // views and selections named the old ids
        self.selection = crate::Selection::default();
        self.previous_active = None;
        self.before.clear();
        self.source = crate::LibrarySource::All;
        self.filter = Default::default();
        self.replace_catalog(c);
        Ok(())
    }

    /// The photos selected here (and what points at them) belong to a library that was replaced.
    fn forget_selection(&mut self) {
        self.selection = crate::Selection::default();
        self.previous_active = None;
        self.before.clear();
    }

    /// The choice waiting after signing in to a server that has a library already, when there is one
    /// ([`Session::sync_resolve`]).
    pub fn sync_conflict(&self) -> Option<&ConflictInfo> {
        self.sync.as_ref()?.conflict()
    }

    /// Settle the choice waiting after signing in to a server that has a library already:
    ///
    /// - [`Resolution::Upload`]: this library's photos, albums, stacks and edits are added to the
    ///   server's library — photos the server has too (the same file) are kept once, see
    ///   [`lightcraft_catalog::join`] — and the server's photos come here. This library's originals
    ///   upload in the background, as after any import.
    /// - [`Resolution::UseServer`]: this library becomes the server's. Photo files on this computer
    ///   are not touched; they are just no longer in the library.
    /// - [`Resolution::Cancel`]: sign out; this library stays as it is.
    ///
    /// Before either of the first two changes anything, a copy of this library's catalog is kept in
    /// the library folder (`catalog-before-sync-<time>.snap`, in the format of `catalog.snap`); if
    /// that can't be written nothing changes and the choice stays open.
    pub fn sync_resolve(&mut self, how: Resolution) -> Result<Value> {
        let Some(mut st) = self.sync.take() else {
            return Err(EngineError::Other("this library isn't synced".into()));
        };
        let result = self.resolve_conflict(&mut st, how);
        self.sync = Some(st);
        let v = result?;
        self.persist()?;
        Ok(v)
    }

    fn resolve_conflict(&mut self, st: &mut SyncState, how: Resolution) -> Result<Value> {
        let Some(conflict) = st.conflict.take() else {
            return Err(EngineError::Other("this library isn't waiting for a choice".into()));
        };
        if how == Resolution::Cancel {
            st.signed_out("signed out");
            st.error = None;
            return Ok(json!({"choice": how.id()}));
        }
        let backup = match self.keep_library_copy("sync") {
            Ok(name) => name,
            Err(e) => {
                st.conflict = Some(conflict);
                return Err(e);
            }
        };
        let Conflict { snapshot, same, .. } = conflict;
        let mut c = snapshot.catalog;
        lightcraft_catalog::sync::sanitize(&mut c);
        let joined = match how {
            Resolution::Upload => {
                let joined = join::join_libraries(&same_files_joined(&self.catalog, &same), &mut c, st.config.space, &mut st.outbox);
                Some(joined)
            }
            _ => {
                c.set_id_space(st.config.space);
                None
            }
        };
        st.config.library = snapshot.library;
        st.config.cursor = snapshot.seq;
        st.planned = None;
        // the photos here have new ids (or are gone): what pointed at the old ones doesn't
        self.forget_selection();
        self.source = crate::LibrarySource::All;
        self.filter = Default::default();
        self.replace_catalog(c);
        Ok(json!({"choice": how.id(), "backup": backup, "joined": joined}))
    }

    /// A copy of this library's catalog, kept beside it ([`SAFETY_COPY`]) before the server's library joins or replaces
    /// it (`what`: `sync`) or before it is removed on signing out (`signout`). Its file name.
    fn keep_library_copy(&mut self, what: &str) -> Result<String> {
        let stamp: String = (self.clock)().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let lib = self.library.as_mut().ok_or_else(|| EngineError::Other("sync needs a library that is saved (open or create one first)".into()))?;
        // (an earlier copy is never overwritten: the same second, or a host whose clock stands still)
        let mut name = format!("{SAFETY_COPY}{what}-{stamp}.snap");
        for n in 2..100 {
            if lib.files_mut().read(&name).ok().flatten().is_none() {
                break;
            }
            name = format!("{SAFETY_COPY}{what}-{stamp}-{n}.snap");
        }
        lightcraft_catalog::journal::write_backup(lib.files_mut(), &name, &self.catalog)
            .map_err(|e| EngineError::Other(format!("can't keep a copy of this library first ({e}): nothing was changed")))?;
        Ok(name)
    }

    /// What this device is sending and receiving now, for the cloud popover: the changes waiting to
    /// go, how many photos and files are queued (and done since the queue was last empty), and the
    /// few that are moving at this moment.
    pub fn sync_transfers(&self) -> Transfers {
        let Some(st) = &self.sync else { return Transfers::default() };
        let ((uploads_done, uploads), (downloads_done, downloads)) = st.progress();
        let file_name = |id: PhotoId| self.catalog.photo(id).map(|p| p.file_name.clone());
        let mut running: Vec<Transfer> = st
            .jobs
            .values()
            .map(|job| {
                let (upload, what, id) = job.what();
                Transfer { upload, what, name: file_name(id).unwrap_or_default() }
            })
            .collect();
        // (a stable order: the jobs are kept in a map)
        running.sort_by(|a, b| (!a.upload, &a.name, a.what).cmp(&(!b.upload, &b.name, b.what)));
        Transfers {
            pending: st.outbox.len(),
            uploads,
            uploads_done,
            downloads,
            downloads_done,
            running,
            failing: st.blob_retry.len(),
            error: st.transfer_error.clone(),
        }
    }

    /// One page of what the sync sheet counts (`kind`): the records with changes waiting to be sent (a
    /// photo, an album… with everything that changes in it), or the files of photos waiting to go up or
    /// come down, the ones moving now first. `total` is how many there are in all.
    pub fn sync_queue(&self, kind: QueueKind, offset: usize, limit: usize) -> Queue {
        let Some(st) = &self.sync else { return Queue::default() };
        let name = |id: PhotoId| self.catalog.photo(id).map(|p| p.file_name.clone()).unwrap_or_default();
        if kind == QueueKind::Changes {
            // (in the order they will be sent, a record where its first change is)
            // (the whole outbox is walked for the count, but only the records of the page asked for are kept:
            // after a big import the outbox holds tens of thousands of changes)
            let keep = offset.saturating_add(limit);
            let mut at: HashMap<Subject, usize> = HashMap::new();
            let mut groups: Vec<(Subject, Vec<&str>)> = Vec::new();
            for (subject, field) in st.outbox.changes() {
                let n = at.len();
                let i = *at.entry(subject.clone()).or_insert(n);
                if i >= keep {
                    continue;
                }
                match groups.get_mut(i) {
                    Some((_, fields)) => fields.push(field),
                    None => groups.push((subject, vec![field])),
                }
            }
            let total = at.len();
            let items = groups
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|(subject, fields)| {
                    let (kind, id, name) = match subject {
                        Subject::Photo(id) => ("photo", Some(id.0), name(id)),
                        Subject::Album(id) => ("album", Some(id.0), self.catalog.album(id).map(|a| a.name.clone()).unwrap_or_default()),
                        Subject::Stack(id) => ("stack", Some(id.0), String::new()),
                        Subject::LabelName(label) => ("label", None, label),
                        Subject::Keyword(path) => ("keyword", None, path),
                        Subject::Other(key) => ("other", None, key),
                    };
                    QueueItem { kind, id, name, what: fields.into_iter().map(str::to_string).collect(), running: false }
                })
                .collect();
            return Queue { total, changes: st.outbox.len(), items };
        }
        let downloads = kind == QueueKind::Downloads;
        let (uploads_left, downloads_left) = st.transfers();
        let items = st
            .queued(downloads)
            .filter(|(job, _)| job.what().0 != downloads)
            .skip(offset)
            .take(limit)
            .map(|(job, running)| {
                let (_, what, id) = job.what();
                QueueItem { kind: "photo", id: Some(id.0), name: name(id), what: vec![what.to_string()], running }
            })
            .collect();
        Queue { total: if downloads { downloads_left } else { uploads_left }, changes: st.outbox.len(), items }
    }

    /// Switch to another state of the library wholesale (a snapshot replaces the op log).
    fn replace_catalog(&mut self, c: Catalog) {
        if let Err(e) = self.replace_catalog_saved(c) {
            log::error!("sync: {e}");
        }
    }

    /// [`Session::replace_catalog`], saying when the new state could not be written (the old one is then still what
    /// is on disk).
    fn replace_catalog_saved(&mut self, mut c: Catalog) -> Result<()> {
        if let Err(e) = self.persist() {
            log::error!("sync: {e}");
        }
        // (both revisions move past the old catalog's: a view keyed on the library revision must not take the
        // new catalog for the one it was worked out from)
        c.set_revision(self.catalog.revision + 1);
        self.catalog = c;
        self.undo.clear();
        self.redo.clear();
        self.interaction = None;
        self.selection.ids.retain(|id| self.catalog.photo(*id).is_some());
        self.selection.active = self.selection.active.filter(|id| self.catalog.photo(*id).is_some());
        self.media.clear_sources();
        let unlogged = self.pending_log.len() as u64;
        if let Some(lib) = self.library.as_mut() {
            match lib.journal_mut().snapshot_with_unlogged(&self.catalog, unlogged) {
                Ok(()) => self.pending_log.clear(),
                Err(e) => return Err(EngineError::Other(format!("saving the library: {e}"))),
            }
        }
        Ok(())
    }

    #[allow(clippy::cognitive_complexity)] // fork code that predates the lint; split it when it is next reworked
    fn job_done(&mut self, st: &mut SyncState, job: Job, d: &Done) {
        // (planned again once the wait is over, see `blob_tasks`: not now, for a server that hasn't built
        // the previews of thousands of photos yet answers each of them at once)
        let retry = |st: &mut SyncState, key: &str, why: String| {
            log::warn!("sync: {key}: {why}");
            st.transfer_error = Some(why);
            st.blob_retry.insert(key.to_string(), Instant::now() + BLOB_RETRY);
        };
        if d.status == 401 {
            st.signed_out("the server signed this device out: sign in again");
            return;
        }
        match job {
            Job::Head { key, path, id } => match d.status {
                200 => st.ready.push_front(Job::Proxies { key, path, id }),
                // (a `HEAD` has no body: the host puts the `Upload-Offset` header there, the bytes of an
                // earlier, broken upload the server kept)
                404 => st.ready.push_front(Job::Put { key, blob: Blob::Original, path, id, offset: d.body.trim().parse().unwrap_or(0) }),
                _ => retry(st, &key, why(d)),
            },
            Job::Put { key, blob, path, id, .. } if d.ok() => match blob {
                Blob::Original => {
                    // the server answers `{"previews": "queued" | "built"}` when it is making them: nothing to build here
                    let by_server = st.config.server_builds_previews()
                        && serde_json::from_str::<Value>(&d.body).ok().is_some_and(|v| matches!(v["previews"].as_str(), Some("queued" | "built")));
                    if by_server {
                        self.upload_finished(st, key);
                    } else {
                        st.ready.push_front(Job::Proxies { key, path, id });
                    }
                }
                Blob::Smart => match self.proxy_paths(id) {
                    Some((_, mini)) => st.ready.push_front(Job::Put { key, blob: Blob::Mini, path: mini, id, offset: 0 }),
                    None => self.upload_finished(st, key),
                },
                Blob::Mini => self.upload_finished(st, key),
            },
            Job::Put { key, blob: Blob::Original, .. } if d.status == 422 => {
                log::warn!("sync: the server refused the original {key}: {}", why(d));
                st.refused.insert(key);
                st.unsent = None;
            }
            // the server has another number of bytes than the device thought (or is taking this file
            // from another request): go on from where it says, unless that is where this tried
            Job::Put { key, blob: Blob::Original, path, id, offset } if d.status == 409 => {
                match serde_json::from_str::<Value>(&d.body).ok().and_then(|v| v["offset"].as_u64()) {
                    Some(at) if at != offset => st.ready.push_front(Job::Put { key, blob: Blob::Original, path, id, offset: at }),
                    _ => retry(st, &key, why(d)),
                }
            }
            Job::Put { key, .. } => retry(st, &key, why(d)),
            Job::Proxies { key, id, .. } => match (d.ok(), self.proxy_paths(id)) {
                (true, Some((smart, mini))) => {
                    let names: Vec<String> =
                        [&smart, &mini].iter().filter_map(|p| Path::new(p).file_name()).map(|n| n.to_string_lossy().to_string()).collect();
                    if let Some(s) = self.sync_store.as_mut() {
                        s.proxies.extend(names.iter().cloned());
                    }
                    if let Some(have) = st.have.as_mut() {
                        have.extend(names);
                    }
                    st.smart_arrived(&smart);
                    st.ready.push_front(Job::Put { key, blob: Blob::Smart, path: smart, id, offset: 0 });
                }
                (_, None) => self.upload_finished(st, key),
                (false, _) => {
                    // an original that doesn't decode here: the server keeps it, others try
                    log::warn!("sync: can't build previews of {key}: {}", d.body);
                    self.upload_finished(st, key);
                }
            },
            Job::Get { key, blob, dest, id } => {
                // a preview the server hasn't built yet and now builds first: not a failure, asked for again soon
                // (the bulk of "download all previews" walks on, and comes back to it in its own time)
                if d.status == 404 && blob != Blob::Original && server_is_building(d) {
                    let due = Instant::now() + BUILDING_RETRY;
                    st.building.insert(key.clone(), due);
                    st.failures.remove(&key);
                    if blob == Blob::Smart {
                        st.replan_at = Some(st.replan_at.map_or(due, |t| t.min(due)));
                    }
                    if blob == Blob::Mini && st.config.all_previews {
                        st.minis_failed.push((Instant::now() + BLOB_RETRY, Job::Get { key, blob, dest, id }));
                    }
                    return;
                }
                if !d.ok() {
                    let failure = offline::Failure::of(d, st.failures.get(&key));
                    self.get_failed(st, id, &key, failure);
                    if blob == Blob::Mini && st.config.all_previews {
                        st.minis_failed.push((Instant::now() + BLOB_RETRY, Job::Get { key, blob, dest, id }));
                    }
                    return;
                }
                st.down_done += 1;
                st.transfer_error = None;
                let before = st.arrived(&key, blob);
                st.sizes.remove(&dest);
                self.media.availability.forget(&dest);
                // (a mini preview replaces nothing decoded: the photo had no preview here)
                let ids: Vec<PhotoId> =
                    if blob == Blob::Mini { vec![id] } else { self.catalog.photos().filter(|p| has_key(p, &key)).map(|p| p.id).collect() };
                for id in &ids {
                    self.media.forget(*id);
                    self.media.thumb_asks.remove(id);
                    // (a grid cell that remembers its render failed for want of the file asks again)
                    self.media.note_arrived(*id);
                }
                if blob == Blob::Mini
                    && let Some((_, left)) = st.minis_left.as_mut()
                {
                    *left = left.saturating_sub(1);
                }
                // a preview changes the photo's render keys ([`Session::synced_tier`]): renders that failed for
                // want of it are tried again without the library changing (which would redo every list of it)
                st.landed |= blob == Blob::Original;
                if blob == Blob::Original {
                    // (here now: the plan goes back to skipping the photos that want nothing)
                    st.want_originals.remove(&key);
                }
                if blob == Blob::Original && self.media.smart_dir.is_none() {
                    // in the host's storage now, where the photo's path already points
                    self.uploaded(st, key.clone());
                    if let Some(s) = self.sync_store.as_mut() {
                        s.originals.insert(key.clone());
                    }
                } else if blob == Blob::Original {
                    // a new original may put the device over its budget
                    st.evict_at = None;
                    // (a download that was resumed, or a folder file that changed on the server, may not be the
                    // photo it should be: the hash is the key)
                    if !file_has_hash(&dest, &key) {
                        let _ = std::fs::remove_file(&dest);
                        let why = format!("{dest} isn't the original it should be");
                        let failure = offline::Failure::new(Stage::Damaged, why, false, before.as_ref());
                        self.get_failed(st, id, &key, failure);
                        return;
                    }
                    // the file is here now: the photo points at it (on this device only); the
                    // server has it, so it's never sent back
                    self.uploaded(st, key.clone());
                    for id in ids {
                        let Some(p) = self.catalog.photo(id) else { continue };
                        if !is_remote(p) {
                            continue;
                        }
                        let op = Op::Relink {
                            id,
                            file_name: p.file_name.clone(),
                            source: Source::File { path: dest.clone() },
                            format: None,
                            kind: None,
                            converted_from: None,
                        };
                        if self.catalog.apply(op.clone()).is_ok() {
                            self.pending_log.push(op);
                        }
                    }
                } else if let Some(have) = st.have.as_mut()
                    && let Some(n) = Path::new(&dest).file_name()
                {
                    let n = n.to_string_lossy().to_string();
                    if let Some(s) = self.sync_store.as_mut() {
                        s.proxies.insert(n.clone());
                    }
                    have.insert(n);
                    if blob == Blob::Smart {
                        st.smart_arrived(&dest);
                    }
                }
            }
        }
    }

    /// A photo's file didn't come: why is kept until it does, and it is left alone for a while, longer each time
    /// ([`offline::Failure::wait`]); never longer than a minute while the photo is on screen or its cell is.
    fn get_failed(&mut self, st: &mut SyncState, id: PhotoId, key: &str, failure: offline::Failure) {
        log::warn!("sync: {key}: {}", failure.error);
        let looked_at = self.open_photo(st) == Some(id) || self.media.thumb_asks.get(&id).is_some_and(|a| a.shown);
        let wait = if looked_at { failure.wait().min(BLOB_RETRY) } else { failure.wait() };
        st.transfer_error = Some(failure.error.clone());
        st.blob_retry.insert(key.to_string(), Instant::now() + wait);
        st.failures.insert(key.to_string(), failure);
    }

    /// This device finished uploading a photo (counted for the progress shown).
    fn upload_finished(&mut self, st: &mut SyncState, key: String) {
        st.up_done += 1;
        st.transfer_error = None;
        self.uploaded(st, key);
    }

    /// The server has all of a photo's files.
    fn uploaded(&mut self, st: &mut SyncState, key: String) {
        if let Some(lib) = self.library.as_mut()
            && let Err(e) = lib.files_mut().append(UPLOADED, format!("{key}\n").as_bytes())
        {
            log::error!("sync: {UPLOADED}: {e}");
        }
        st.uploaded.insert(key);
        // (signing out counts the photos left again at its next step: one fewer)
        st.unsent = None;
    }

    /// Run the sync to completion here (blocking: the CLI, tests): sign-in, reload, pull, push
    /// and photo file transfers, until there's nothing left to do or `limit` tasks ran.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn sync_now(&mut self, limit: usize) -> Value {
        self.sync_now_with(limit, &mut run)
    }

    /// [`Session::sync_fetch_usage_with`] over the network.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn sync_fetch_usage(&mut self) {
        self.sync_fetch_usage_with(&mut run);
    }

    /// [`Session::sync_fetch_activity_with`] over the network.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn sync_fetch_activity(&mut self) {
        self.sync_fetch_activity_with(&mut run);
    }

    /// (tests) As if the last sign of life were `ago` ago, with a pull due now; and how long until the next pull.
    #[cfg(test)]
    pub(crate) fn sync_quiet_for(&mut self, ago: Duration) {
        if let Some(st) = self.sync.as_mut() {
            st.lively = Instant::now().checked_sub(ago).unwrap_or_else(Instant::now);
            st.pull_at = None;
        }
    }

    /// (tests) As if the server's last answer about its activity came `ago` ago.
    #[cfg(test)]
    pub(crate) fn sync_activity_aged(&mut self, ago: Duration) {
        if let Some(st) = self.sync.as_mut() {
            st.activity_at = Instant::now().checked_sub(ago);
        }
    }

    /// (tests) As if the timed pull were long overdue (`sync_quiet_for` asks for a pull now instead).
    #[cfg(test)]
    pub(crate) fn sync_pull_overdue(&mut self) {
        if let Some(st) = self.sync.as_mut() {
            st.pull_at = Instant::now().checked_sub(Duration::from_secs(60));
        }
    }

    /// (tests) The next held pull may go now.
    #[cfg(test)]
    pub(crate) fn sync_watch_now(&mut self) {
        if let Some(st) = self.sync.as_mut() {
            st.watch.expedite();
        }
    }

    /// (tests) How long until the next held pull may go.
    #[cfg(test)]
    pub(crate) fn sync_watch_due_in(&self) -> Option<Duration> {
        self.sync.as_ref()?.watch.due_in()
    }

    /// (tests) As if the held pull in flight had been sent `ago`, and the last sign of life were `quiet` ago.
    #[cfg(test)]
    pub(crate) fn sync_watch_held_for(&mut self, ago: Duration, quiet: Duration) {
        if let Some(st) = self.sync.as_mut() {
            st.watch.sent_ago(ago);
            st.lively = Instant::now().checked_sub(quiet).unwrap_or(st.lively);
        }
    }

    #[cfg(test)]
    pub(crate) fn sync_pull_due_in(&self) -> Option<Duration> {
        self.sync.as_ref()?.pull_at.map(|t| t.saturating_duration_since(Instant::now()))
    }

    /// [`Session::sync_now`] with another transport (tests).
    pub fn sync_now_with(&mut self, limit: usize, run: &mut dyn FnMut(&Task) -> Done) -> Value {
        self.sync_soon();
        let mut n = 0;
        // until nothing is left to do now (the next pull waits for the poll interval, a failure
        // for its retry time)
        while n < limit {
            let revision = self.catalog.revision;
            let tasks = self.sync_tasks();
            if tasks.is_empty() {
                // (photos moved to the current process send nothing: go on while pieces still move)
                if self.process_update_due && self.catalog.revision != revision {
                    continue;
                }
                break;
            }
            for t in tasks {
                n += 1;
                let d = run(&t);
                self.sync_done(d);
            }
        }
        self.sync.as_ref().map(SyncState::status).unwrap_or(Value::Null)
    }
}

/// Three-way merge of preset lists by preset id: what changed on this device since `base` (the
/// list both sides last agreed on) applied over `theirs`. A preset deleted on one side and
/// untouched on the other is gone; deleted on one and edited on the other, the edit stays; edited
/// on both, the settings merge field by field ([`lightcraft_catalog::sync::merge3`]). Theirs keep
/// their order; presets added here come after.
pub fn merge_presets(base: &[Value], ours: &[Value], theirs: &[Value]) -> Vec<Value> {
    merge_by(base, ours, theirs, &|v| v.get("id").and_then(Value::as_str).map(str::to_string))
}

/// One item of a synced presets document, as this device takes it (the document is untrusted).
enum SyncedPreset {
    /// A user preset this device can hold.
    Usable(lightcraft_develop::Preset),
    /// Not one it can hold: not readable as a preset, an unusable id or a built-in's id.
    Unusable,
    /// An id an earlier item has (the first one counts).
    Repeated,
}

fn classify_preset(v: &Value, builtin: &HashSet<String>, seen: &mut HashSet<String>) -> SyncedPreset {
    let Ok(mut p) = <lightcraft_develop::Preset as Deserialize>::deserialize(v) else { return SyncedPreset::Unusable };
    if p.id.trim().is_empty() || p.id.len() > PRESET_ID_MAX || builtin.contains(&p.id) {
        return SyncedPreset::Unusable;
    }
    if !seen.insert(p.id.clone()) {
        return SyncedPreset::Repeated;
    }
    p.builtin = false;
    SyncedPreset::Usable(p)
}

/// The user presets this device holds of a synced list (`items`, the server's document merged with
/// its own): the usable ones, its `own` (the ids it holds already) always and the others while it
/// holds fewer than `max`.
pub(crate) fn hold_presets(items: &[Value], builtin: &HashSet<String>, own: &HashSet<String>, max: usize) -> Vec<lightcraft_develop::Preset> {
    let mut seen = HashSet::new();
    let mut held = Vec::new();
    let mut count = own.len();
    for v in items {
        let SyncedPreset::Usable(p) = classify_preset(v, builtin, &mut seen) else { continue };
        if !own.contains(&p.id) {
            if count >= max {
                continue;
            }
            count += 1;
        }
        held.push(p);
    }
    held
}

/// The items of the server's presets document as last synced (`base`) that this device left out
/// ([`hold_presets`]: unusable here, or past `max`), as they came: they go back with what it sends,
/// so they stay for the user's other devices. One of its `own` ids is its own copy; a usable one
/// within `max` that it doesn't hold was deleted here, and isn't sent back.
pub(crate) fn presets_left_out(base: &[Value], builtin: &HashSet<String>, own: &HashSet<String>, max: usize) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut count = own.len();
    let mut out = Vec::new();
    for v in base {
        if v.get("id").and_then(Value::as_str).is_some_and(|id| own.contains(id)) {
            continue;
        }
        match classify_preset(v, builtin, &mut seen) {
            SyncedPreset::Unusable => out.push(v.clone()),
            SyncedPreset::Repeated => {}
            SyncedPreset::Usable(_) if count < max => count += 1,
            SyncedPreset::Usable(_) => out.push(v.clone()),
        }
    }
    out
}

/// [`merge_presets`] for lists whose items are told apart by `id(item)` (a name, an id).
pub(crate) fn merge_by(base: &[Value], ours: &[Value], theirs: &[Value], id: &dyn Fn(&Value) -> Option<String>) -> Vec<Value> {
    // (an id that repeats in a list: its first item counts)
    let index = |list: &[Value]| list.iter().rev().filter_map(|v| Some((id(v)?, v.clone()))).collect::<HashMap<String, Value>>();
    let (b, o, t) = (index(base), index(ours), index(theirs));
    let mut order: Vec<String> = theirs.iter().filter_map(id).collect();
    order.extend(ours.iter().filter_map(id).filter(|i| !t.contains_key(i)));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for i in order {
        if !seen.insert(i.clone()) {
            continue;
        }
        let kept = match (b.get(&i), o.get(&i), t.get(&i)) {
            (base, Some(o), Some(t)) => Some(lightcraft_catalog::sync::merge3(base.unwrap_or(&Value::Null), o, t)),
            // deleted here: unless changed there meanwhile
            (Some(b), None, Some(t)) => (t != b).then(|| t.clone()),
            // deleted there: unless changed here meanwhile
            (Some(b), Some(o), None) => (o != b).then(|| o.clone()),
            (None, Some(v), None) | (None, None, Some(v)) => Some(v.clone()),
            _ => None,
        };
        out.extend(kept);
    }
    out
}

/// The file names in a folder (none if it can't be read).
fn read_names(dir: &Path) -> HashSet<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return HashSet::new() };
    rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()
}

/// The file name an original is kept under (its name in the catalog path, else the photo's).
fn file_name_of(path: &str, fallback: &str) -> String {
    let n = path.rsplit(['/', '\\']).next().filter(|n| !n.is_empty() && *n != "." && *n != "..").unwrap_or(fallback);
    let n = n.replace(['/', '\\', ':'], "_");
    if n.is_empty() || n == "." || n == ".." { "photo".into() } else { n }
}

/// Path of a photo file kept by content (`web/<hash>/<name>`), for hosts.
pub fn content_path(p: &Photo) -> Option<String> {
    Some(original_path(&blob_key(p)?, &p.file_name))
}

/// How an export waits when the sync server is busy (`503`): the activity row it shows, the export's cancel flag, and
/// how long it keeps trying.
#[derive(Clone)]
pub struct RenderWait {
    pub activity: crate::activity::Activity,
    /// Set by the export's cancel (the row's ✕ sets the same flag): the wait ends with the error `cancelled`.
    pub cancel: Arc<AtomicBool>,
    /// The longest single pause, whatever `Retry-After` says.
    pub max_pause: Duration,
    /// Give up (with a message) once the server has stayed busy this long.
    pub give_up: Duration,
}

impl RenderWait {
    pub fn new(activity: crate::activity::Activity) -> RenderWait {
        RenderWait { activity, cancel: Arc::new(AtomicBool::new(false)), max_pause: Duration::from_secs(30), give_up: Duration::from_secs(15 * 60) }
    }
}

/// Have the sync server render a photo (`POST /api/render`): the encoded image. Blocking, and for as long as the
/// render takes (minutes for a big photo on a small server): run it off the UI thread. A busy server (`503`, or a
/// connection it dropped) is waited for as `wait` says, with a row in the activity stack.
#[cfg(not(target_arch = "wasm32"))]
pub fn render_on_server(target: &RenderTarget, request: &proto::Render, wait: &RenderWait) -> std::result::Result<Vec<u8>, String> {
    let json = serde_json::to_string(request).map_err(|e| e.to_string())?;
    let started = Instant::now();
    let mut row = None;
    loop {
        let hint = match net::render(&target.url, &target.token, &json) {
            Ok(bytes) => return Ok(bytes),
            Err(net::RenderError::Failed(why)) => return Err(why),
            Err(net::RenderError::Busy(hint)) => hint,
        };
        // (the server's own advice, within reason; a dropped connection has none)
        let pause =
            hint.map_or(Duration::from_secs(5), Duration::from_secs).clamp(Duration::from_secs(1), wait.max_pause.max(Duration::from_secs(1)));
        if started.elapsed().saturating_add(pause) > wait.give_up {
            return Err(format!(
                "the sync server stayed busy for {} minutes; try the export again later",
                started.elapsed().as_secs().div_ceil(60).max(1)
            ));
        }
        let guard = row.get_or_insert_with(|| {
            let g = wait.activity.start("export", "Waiting for the server", crate::activity::Cancel::Flag(wait.cancel.clone()));
            g.detail(&request.name);
            g
        });
        let until = Instant::now() + pause;
        while Instant::now() < until {
            if guard.is_cancelled() {
                return Err("cancelled".to_string());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Build a photo's smart and mini previews from its original (decodes it). `catalogued`: the size the photo is catalogued
/// with, which says the frame a raw its camera crops is developed in ([`crate::media::Catalogued`]).
#[cfg(not(target_arch = "wasm32"))]
pub fn build_proxies(original: &str, smart: &str, mini: &str, catalogued: crate::media::Catalogued) -> std::result::Result<(), String> {
    // (a clip is never read whole: its poster frame is decoded from the file in place)
    let (s, m) = if crate::files::is_video_file(Path::new(original)) {
        crate::smart::encode_pair_video(original, MINI_EDGE)?
    } else {
        // (a TIFF of several GB, mostly layers, is read in part)
        let bytes = crate::files::read_file(Path::new(original))?;
        crate::smart::encode_pair_of(Some(original), &bytes, MINI_EDGE, catalogued)?
    };
    let write = |path: &str, b: Vec<u8>| lightcraft_catalog::safe_file::write_atomic(Path::new(path), &b).map_err(|e| format!("{path}: {e}"));
    if let Some(dir) = Path::new(smart).parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    write(smart, s)?;
    write(mini, m)
}

/// How fast photo files are arriving on this device now, in bytes a second (0 where the host's own requests bring them).
fn arriving() -> u64 {
    #[cfg(not(target_arch = "wasm32"))]
    return flow::speed();
    #[cfg(target_arch = "wasm32")]
    0
}

/// Run a task here (blocking; native hosts call it on a worker thread). Never panics: a panic
/// in the HTTP or TLS stack is this task's failure.
#[cfg(not(target_arch = "wasm32"))]
pub fn run(task: &Task) -> Done {
    let id = task.id();
    crate::guard::catch("sync", || match task {
        Task::Proxies { id, original, smart, mini, catalogued } => match build_proxies(original, smart, mini, *catalogued) {
            Ok(()) => Done { id: *id, status: 200, body: String::new() },
            Err(e) => Done::failed(*id, e),
        },
        Task::Http { id, method, url, token, body, save_to } => match net::http(*id, method, url, token, body, save_to.as_deref()) {
            Ok((status, body)) => Done { id: *id, status, body },
            Err(e) => Done::failed(*id, e),
        },
    })
    .unwrap_or_else(|e| Done::failed(id, e))
}

/// [`run`] a request over a client that gives up after `quiet` without a byte.
#[cfg(test)]
pub(crate) fn run_quiet(task: &Task, quiet: Duration) -> Done {
    let Task::Http { id, method, url, token, body, save_to } = task else { return run(task) };
    match net::http_through(&net::agent_with(quiet), (*id, method), url, token, body, save_to.as_deref()) {
        Ok((status, body)) => Done { id: *id, status, body },
        Err(e) => Done::failed(*id, e),
    }
}

/// How long face tiles are left alone after the server could not be reached for one: each such request waits for a
/// connection on a render worker, and a screenful of faces would hold every worker for as long as that takes.
#[cfg(not(target_arch = "wasm32"))]
const TILE_PAUSE: Duration = Duration::from_secs(20);

/// How long a face tile the server could not give is not asked for again (the photo's own preview serves it meanwhile): its
/// previews may be built by then.
#[cfg(not(target_arch = "wasm32"))]
const TILE_RETRY: Duration = Duration::from_secs(60);

/// The most failed requests remembered.
#[cfg(not(target_arch = "wasm32"))]
const TILE_FAILED_MAX: usize = 512;

/// What face tile requests have taught about the servers they went to.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
struct TileServers {
    /// Servers with no such route (older than this app).
    old: Vec<String>,
    /// Servers that could not be reached: no request to them before then.
    paused_until: HashMap<String, Instant>,
    /// Requests that failed or were refused, and when.
    failed: HashMap<String, Instant>,
}

#[cfg(not(target_arch = "wasm32"))]
fn tile_servers() -> &'static std::sync::Mutex<TileServers> {
    static SERVERS: std::sync::OnceLock<std::sync::Mutex<TileServers>> = std::sync::OnceLock::new();
    SERVERS.get_or_init(Default::default)
}

/// The server a face tile request goes to: its address.
#[cfg(not(target_arch = "wasm32"))]
fn tile_server(url: &str) -> &str {
    url.split("/api/").next().unwrap_or(url)
}

/// Whether a face tile request is known not to be worth making now (an older server, one that can't be reached, this very
/// request refused a moment ago): [`Session::face_job`] then leaves the tile to the photo's preview, which it asks for.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn face_tile_unavailable(url: &str) -> bool {
    let servers = tile_servers().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    servers.old.iter().any(|s| s == tile_server(url))
        || servers.paused_until.get(tile_server(url)).is_some_and(|t| Instant::now() < *t)
        || servers.failed.get(url).is_some_and(|t| t.elapsed() < TILE_RETRY)
}

/// A face tile from the server (`GET /api/faces/tile`, a few KB of JPEG), asked for in place; `None` when it can't be had
/// now. Blocking: it runs in a render job ([`crate::face_tiles::ServerTile`]). A server that has no such route (older than
/// this app) is not asked again, one that can't be reached is left alone for [`TILE_PAUSE`], and a refusal about the photo
/// or the user (previews not built yet, finding people off) fails only this tile, for [`TILE_RETRY`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn fetch_face_tile(url: &str, token: &str) -> Option<Vec<u8>> {
    if url.is_empty() || face_tile_unavailable(url) {
        return None;
    }
    let failure = match net::get_bytes(url, token) {
        Ok(bytes) => return Some(bytes),
        Err(e) => e,
    };
    let mut servers = tile_servers().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match &failure {
        net::GetError::Status(status, body) => {
            log::debug!("sync: no face tile from the server ({status}): {body}");
            if *status == 404 && why_is_no_route(body) {
                servers.old.push(tile_server(url).to_string());
            }
        }
        net::GetError::Unreachable(why) => {
            log::debug!("sync: no face tile from the server: {why}");
            servers.paused_until.insert(tile_server(url).to_string(), Instant::now() + TILE_PAUSE);
        }
    }
    if servers.failed.len() >= TILE_FAILED_MAX {
        servers.failed.retain(|_, t| t.elapsed() < TILE_RETRY);
    }
    if servers.failed.len() >= TILE_FAILED_MAX {
        servers.failed.clear();
    }
    servers.failed.insert(url.to_string(), Instant::now());
    None
}

/// A server on the web build never has a tile asked of it from here (the browser's own requests do that work).
#[cfg(target_arch = "wasm32")]
pub(crate) fn fetch_face_tile(_url: &str, _token: &str) -> Option<Vec<u8>> {
    None
}

/// Whether a `404`'s body is the server saying it has no such route (not a file it hasn't got).
#[cfg(not(target_arch = "wasm32"))]
fn why_is_no_route(body: &str) -> bool {
    body.contains("no route")
}

/// The shared HTTP client (pure-Rust TLS, Mozilla roots): sync and map tiles use it.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn http_agent() -> &'static ureq::Agent {
    net::agent()
}

#[cfg(not(target_arch = "wasm32"))]
mod net {
    use std::io::Read;
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;

    use super::{Body, flow};

    /// Responses read into memory are capped (control answers, not photo files). The largest is a
    /// server from before paging sending the whole library at once (~4 KB a photo: 62,000 photos
    /// already pass 256 MiB); a page of it is ~8 MiB.
    const TEXT_MAX: u64 = 2 << 30;

    pub(super) fn agent() -> &'static ureq::Agent {
        static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
        AGENT.get_or_init(|| agent_with(flow::QUIET))
    }

    /// A client whose transfers give up after `quiet` without a byte ([`flow::Quiet`]).
    pub(super) fn agent_with(quiet: Duration) -> ureq::Agent {
        // pure-Rust TLS (no C crypto), with the Mozilla root certificates
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .root_certs(ureq::tls::RootCerts::WebPki)
            .unversioned_rustls_crypto_provider(Arc::new(rustls_rustcrypto::provider()))
            .build();
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_recv_response(Some(Duration::from_secs(120)))
            .tls_config(tls)
            .build();
        ureq::Agent::with_parts(config, flow::Quiet::after(quiet), ureq::unversioned::resolver::DefaultResolver::default())
    }

    /// Why a render request did not give a picture.
    pub(super) enum RenderError {
        /// The server is busy (`503`, or it dropped the connection), with the seconds `Retry-After` asked for.
        Busy(Option<u64>),
        Failed(String),
    }

    /// `POST` JSON and read the answer's bytes, waiting for a render ([`super::render_on_server`]).
    pub(super) fn render(url: &str, token: &str, json: &str) -> Result<Vec<u8>, RenderError> {
        let auth = format!("Bearer {token}");
        let sent = agent()
            .post(url)
            .header("Authorization", &auth)
            .header("Content-Type", "application/json")
            .config()
            .timeout_recv_response(Some(Duration::from_secs(900)))
            .build()
            .send(json.as_bytes());
        let mut resp = match sent {
            Ok(r) => r,
            // a server over its request cap closes the connection, which can reach us as a reset
            Err(ureq::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::UnexpectedEof
                ) =>
            {
                return Err(RenderError::Busy(None));
            }
            Err(e) => return Err(RenderError::Failed(e.to_string())),
        };
        let status = resp.status().as_u16();
        if status == 503 {
            let secs = resp.headers().get("Retry-After").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok());
            return Err(RenderError::Busy(secs));
        }
        let body = resp.body_mut().with_config().limit(1 << 30).read_to_vec().map_err(|e| RenderError::Failed(e.to_string()))?;
        if (200..300).contains(&status) {
            return Ok(body);
        }
        let why = serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v["error"].as_str().map(str::to_string));
        Err(RenderError::Failed(match (status, why) {
            (404, _) if body.is_empty() || why_is_route(&body) => "this server can't render (it is older than this app)".to_string(),
            (_, Some(why)) => why,
            (s, None) => format!("the server answered {s}"),
        }))
    }

    /// A `404` for the route itself (an older server), not for a missing original.
    fn why_is_route(body: &[u8]) -> bool {
        String::from_utf8_lossy(body).contains("no route")
    }

    /// Why a small file could not be had: the server could not be reached (or broke off), or it answered with a status.
    pub(super) enum GetError {
        Unreachable(String),
        Status(u16, String),
    }

    /// The most a face tile may weigh (they are a few KB).
    const TILE_MAX_BYTES: u64 = 1 << 20;

    /// `GET` a small file into memory, giving up soon (a render job waits for it).
    pub(super) fn get_bytes(url: &str, token: &str) -> Result<Vec<u8>, GetError> {
        let auth = format!("Bearer {token}");
        let mut resp = agent()
            .get(url)
            .header("Authorization", &auth)
            .config()
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_recv_response(Some(Duration::from_secs(15)))
            .build()
            .call()
            .map_err(|e| GetError::Unreachable(e.to_string()))?;
        let status = resp.status().as_u16();
        let body = resp.body_mut().with_config().limit(TILE_MAX_BYTES).read_to_vec().map_err(|e| GetError::Unreachable(e.to_string()))?;
        if (200..300).contains(&status) { Ok(body) } else { Err(GetError::Status(status, String::from_utf8_lossy(&body).into_owned())) }
    }

    /// Run the request of task `id`.
    pub(super) fn http(id: u64, method: &str, url: &str, token: &str, body: &Body, save_to: Option<&str>) -> Result<(u16, String), String> {
        http_through(agent(), (id, method), url, token, body, save_to)
    }

    pub(super) fn http_through(
        agent: &ureq::Agent,
        (id, method): (u64, &str),
        url: &str,
        token: &str,
        body: &Body,
        save_to: Option<&str>,
    ) -> Result<(u16, String), String> {
        let auth = format!("Bearer {token}");
        // An original that broke on its way down is kept as `<file>.part` and asked for again from
        // there. (Not the previews: the server may have built a new one since.)
        let part = save_to.filter(|_| method == "GET" && url.contains("/api/blobs/original/")).map(|d| format!("{d}.part"));
        let resume = part.as_ref().and_then(|p| std::fs::metadata(p).ok()).map_or(0, |m| m.len());
        let r = match (method, body) {
            ("GET", _) if resume > 0 => agent.get(url).header("Authorization", &auth).header("Range", format!("bytes={resume}-")).call(),
            ("GET", _) => agent.get(url).header("Authorization", &auth).call(),
            ("HEAD", _) => agent.head(url).header("Authorization", &auth).call(),
            ("DELETE", _) => agent.delete(url).header("Authorization", &auth).call(),
            (m, b) => {
                let req = match m {
                    "PUT" => agent.put(url),
                    _ => agent.post(url),
                };
                let req = req.header("Authorization", &auth);
                match b {
                    Body::Empty => req.send_empty(),
                    Body::Json(j) => req.header("Content-Type", "application/json").send(j.as_bytes()),
                    Body::File(path) => {
                        let f = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
                        let len = f.metadata().map(|m| m.len()).map_err(|e| format!("{path}: {e}"))?;
                        req.header("Content-Type", "application/octet-stream").header("Content-Length", len.to_string()).send(f)
                    }
                    Body::FileFrom(path, offset) => {
                        use std::io::{Seek, SeekFrom};
                        let mut f = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
                        let len = f.metadata().map(|m| m.len()).map_err(|e| format!("{path}: {e}"))?;
                        let req = req.header("Content-Type", "application/octet-stream");
                        if *offset == 0 || *offset >= len {
                            req.header("Content-Length", len.to_string()).send(f)
                        } else {
                            f.seek(SeekFrom::Start(*offset)).map_err(|e| format!("{path}: {e}"))?;
                            req.header("Content-Length", (len - offset).to_string())
                                .header("Content-Range", format!("bytes {offset}-{}/{len}", len - 1))
                                .send(f)
                        }
                    }
                }
            }
        };
        let mut resp = r.map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        if method == "HEAD" {
            // (no body to read: the one thing a HEAD can add, how far an unfinished upload got)
            let at = resp.headers().get("upload-offset").and_then(|v| v.to_str().ok()).unwrap_or("");
            return Ok((status, at.to_string()));
        }
        if resume > 0
            && status == 416
            && let Some(part) = &part
        {
            // what is kept doesn't fit what the server has now: start again
            let _ = std::fs::remove_file(part);
            return http_through(agent, (id, method), url, token, body, save_to);
        }
        if let (Some(dest), true) = (save_to, (200..300).contains(&status)) {
            let path = std::path::Path::new(dest);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            let from = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes "))
                .and_then(|v| v.split('-').next())
                .and_then(|v| v.trim().parse::<u64>().ok());
            let mut reader = resp.body_mut().with_config().limit(u64::MAX).reader();
            let Some(part) = part else {
                lightcraft_catalog::safe_file::write_atomic_with(path, &mut |w| flow::copy(id, &mut reader, w))
                    .map_err(|e| format!("{dest}: {e}"))?;
                return Ok((status, String::new()));
            };
            // 206 from where it was asked: carry on; the whole file: from the start
            let carry_on = status == 206 && resume > 0 && from == Some(resume);
            let mut f = if carry_on { std::fs::OpenOptions::new().append(true).open(&part) } else { std::fs::File::create(&part) }
                .map_err(|e| format!("{part}: {e}"))?;
            // (an error half-way leaves what arrived in the .part file)
            flow::copy(id, &mut reader, &mut f).map_err(|e| format!("{dest}: {e}"))?;
            f.sync_all().map_err(|e| format!("{part}: {e}"))?;
            drop(f);
            std::fs::rename(&part, path).map_err(|e| format!("{dest}: {e}"))?;
            return Ok((status, String::new()));
        }
        let mut text = String::new();
        resp.body_mut().with_config().limit(TEXT_MAX).reader().read_to_string(&mut text).map_err(|e| e.to_string())?;
        Ok((status, text))
    }
}
