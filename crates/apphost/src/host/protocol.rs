//! The messages between a frontend and the engine thread, as JSON: [`Request`]s in, [`Event`]s out
//! (`docs/engine-host.md` → *Protocol*).

use lightcraft_catalog::PhotoId;
use lightcraft_engine::activity::TaskInfo;
use lightcraft_engine::work::HeldWork;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::startup::Profile;

/// A request: `{"id": 7, "method": "engine.execute", "params": {...}}`. The reply event carries
/// the same `id`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Request {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// How to start: [`super::Host::open`]'s argument, as JSON from the frontend.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenConfig {
    /// The app's home folder (on iOS its container): the library goes in `Documents/`, AI models
    /// in `Library/Caches/`.
    #[serde(default)]
    pub home: Option<String>,
    /// The app's tmp folder: staging for picks and exports, the automation script. Default: the
    /// process's temp dir.
    #[serde(default)]
    pub tmp: Option<String>,
    /// The library folder (instead of the one in `home`); `~/…` is inside `home` (an iOS app's container,
    /// whose path changes with each update, keeps its libraries' paths that way: `host.libraries`).
    #[serde(default)]
    pub library: Option<String>,
    /// The in-memory demo library: nothing saved (previews, tests).
    #[serde(default)]
    pub demo: bool,
    /// The device's name, as sync shows it ("iPhone", "iPad").
    #[serde(default)]
    pub device_name: Option<String>,
    /// A control-protocol script to run at start (`LIGHTCRAFT_SCRIPT`; relative to `tmp`).
    #[serde(default)]
    pub script: Option<String>,
    /// Render worker threads (1–6; default: the machine's cores less one, at most 6).
    #[serde(default)]
    pub render_threads: Option<usize>,
    /// Bytes the system lets the app use (iOS: `os_proc_available_memory`); sizes the caches.
    /// Default: what `lightcraft-sysmem` reports.
    #[serde(default)]
    pub available_memory: Option<u64>,
    /// Whose rules start the engine: a phone's (default) or a Mac's ([`Profile`]).
    #[serde(default)]
    pub profile: Profile,
    /// A new library starts empty, without the demo photos (an app that shows its own empty screen).
    #[serde(default)]
    pub empty: bool,
    /// `library` is one the user chose (not the default one): it is never made anew where its folder
    /// isn't (moved, or on a disk or network share that isn't connected), and one that won't open is an
    /// error to act on, also on a phone, never the demo library in its place.
    #[serde(default)]
    pub chosen: bool,
    /// Models the frontend runs itself (the engine's `HOST_RUN` ids: Core ML conversions on Apple's systems), each with
    /// the base URLs it is downloaded from (`https://`; file `f` at `<base>/<f>`). The engine lists, downloads and deletes
    /// them with the others (`models.*`) and never runs them; one left out is not offered.
    #[serde(default)]
    pub host_models: std::collections::BTreeMap<String, Vec<String>>,
}

/// An error answer: `code` is the kind (the engine's error variants in camelCase —
/// `unknownCommand`, `disabled`, `badParams`, `catalog`, `notSaved`, `libraryInUse`,
/// `lightroomCatalog`, `cancelled`, `modelMissing`, `other` — or the host's own: `badRequest`, `unknownMethod`, `panic`,
/// `closed`, `timeout`), `message` what to tell the user.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

impl ErrorBody {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        ErrorBody { code: code.into(), message: message.into() }
    }

    /// The answer for an engine error.
    pub fn engine(e: &lightcraft_engine::EngineError) -> Self {
        use lightcraft_engine::EngineError as E;
        let code = match e {
            E::UnknownCommand(_) => "unknownCommand",
            E::Disabled(..) => "disabled",
            E::BadParams { .. } => "badParams",
            E::Catalog(_) => "catalog",
            E::NotSaved(_) => "notSaved",
            E::LibraryInUse(_) => "libraryInUse",
            E::LightroomCatalog { .. } => "lightroomCatalog",
            E::Cancelled(_) => "cancelled",
            E::ModelMissing { .. } => "modelMissing",
            E::Locked(_) => "locked",
            E::LookMissing { .. } => "lookMissing",
            E::Other(_) => "other",
        };
        ErrorBody::new(code, e.to_string())
    }
}

/// What the library and the view look like now: sent as a `state` event whenever any of it changes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostState {
    /// Changes with every catalog change (an edit, a rating, an import…).
    pub catalog_revision: u64,
    /// A journal shadow is current only after it has read through this sequence; `None` means it cannot be used.
    #[serde(default)]
    pub journal_seq: Option<u64>,
    /// Identifies the grid's photo list (source, filter, sort): a new value when it changes.
    pub visible_gen: u64,
    pub visible_count: usize,
    /// Changes when another library is opened (photo ids change meaning).
    pub library_generation: u64,
    /// Changes whenever the preset list or the imported profiles may have (created, imported,
    /// renamed, or brought by the sync from another device): a presets view reads `presets.list`
    /// again, a profile browser `profiles.menu`.
    #[serde(default)]
    pub presets_generation: u64,
    /// Changes whenever the library's shader effects of a native frontend may have (`shaderEffects.add` / `remove`, brought
    /// by the sync, another library opened): the frontend reads `shaderEffects.list` again.
    #[serde(default)]
    pub shader_effects_generation: u64,
    /// Changes whenever the photos flagged as possibly sensitive may have (the person marked some, the server's list or
    /// this device's scores came in). It is no catalog change, so `catalogRevision` stays: a frontend reads the grid's
    /// photos again when this moves, for their `sensitive` flag.
    #[serde(default)]
    pub sensitive_rev: u64,
    /// Changes whenever the people found in the photos may have (the sync server listed others, this device's finder added
    /// faces). It is no catalog change, so `catalogRevision` stays: a People view reads `people.list` again when this moves
    /// (the people somebody named are in the catalog, and move its revision).
    #[serde(default)]
    pub people_rev: u64,
    /// The photo the loupe and the edit tools work on.
    pub active: Option<PhotoId>,
    pub selection_count: usize,
    /// What Undo and Redo would undo and redo.
    pub undo: Option<String>,
    pub redo: Option<String>,
    /// A slider drag in progress (its label).
    pub interaction: Option<String>,
    /// The Masking tool's selected mask and the Remove tool's selected spot.
    #[serde(default)]
    pub active_mask: Option<u32>,
    #[serde(default)]
    pub active_spot: Option<usize>,
    /// The Deblur tool's selected area.
    #[serde(default)]
    pub active_deblur: Option<usize>,
    /// Changes the photo's catalog not on disk yet: the count (0 when everything is saved).
    pub unsaved: usize,
    /// The server sync, for the cloud icon (`None`: a local library, no server):
    /// `{state: signedOut|signingOut|conflict|paused|error|syncing|idle, server, pending, uploads, downloads,
    /// reading: [read, total]|null, error}` (`sync.status` has the rest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<Value>,
    /// Face recognition's background scan while it is on: `{pendingPhotos, indexedFaces}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faces: Option<Value>,
    /// iCloud sync while it is on for this library (`lightcraft_engine::icloud`): `{rev, epoch, folder}`. A new `rev`: there
    /// may be records to send (`icloud.changes`); a new `epoch`: the engine forgot what the cloud has, so the host's
    /// own sync state goes too and it fetches everything again. `folder`: the library syncs through a cloud folder
    /// (`icloud.useFolder`), whose passes this host runs itself: a CloudKit transport stays out of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icloud: Option<Value>,
    /// The library's photos live in the system photo library (`library.preferences {photoLibrary}`): the frontend shows
    /// that, not a library of its own, and keeps the two in step (`photoLibrary.state`).
    #[serde(default)]
    pub photo_library: bool,
}

/// An event, `{"kind": "...", ...}`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Event {
    /// The answer to the request with this `id`: `result`, or `error`.
    Reply {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<ErrorBody>,
    },
    /// A new picture for a slot (`thumb:42`, `main`, `preview`, `before`…): its pixels are
    /// `token`'s lease (RGBA8, sRGB, straight alpha) until released. `final` is false for a
    /// stand-in (`quick`: where it came from) or a draft (a slider drag in progress).
    #[serde(rename_all = "camelCase")]
    Image {
        slot: String,
        photo: PhotoId,
        key: u64,
        token: u64,
        width: u32,
        height: u32,
        #[serde(rename = "final")]
        is_final: bool,
        draft: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        quick: Option<String>,
        ms: f64,
        /// For `main`: the 256-bin histogram (`r`, `g`, `b`, `luma`, `total`).
        #[serde(skip_serializing_if = "Option::is_none")]
        histogram: Option<Value>,
        /// For `region` (a zoom window): `{full: [w, h], x, y, w, h}`, the zoomed frame it is cut
        /// from and where it goes in it.
        #[serde(skip_serializing_if = "Option::is_none")]
        window: Option<Value>,
        /// For `main` and `region`: the edit the picture shows, the same number for the two (and for a draft and the sharp
        /// render after it) while the photo looks the same. A window is drawn over `main` only while they are equal: a
        /// drag redraws `main` alone, and the window it leaves is of the edit before.
        #[serde(skip_serializing_if = "Option::is_none")]
        edit: Option<u64>,
        /// For `main` and `region` of an HDR edit on a display that can show it
        /// (`render.hdrDisplay`): `{token, width, height, peak}`, the same picture as float pixels:
        /// `token`'s lease is RGBA16F (half floats, 8 bytes a pixel, Display P3 encoded with the sRGB
        /// curve extended past 1: SDR white = 1, highlights up to the encoding of `peak`, which is
        /// linear light); the 8-bit picture is then in Display P3 too.
        #[serde(skip_serializing_if = "Option::is_none")]
        hdr: Option<Value>,
        /// `"displayP3"` when the 8-bit pixels are Display P3 (sRGB curve) rather than sRGB: every
        /// picture after `render.displaySpace {space: "displayP3"}`, and an HDR edit's (`hdr`).
        #[serde(skip_serializing_if = "Option::is_none")]
        space: Option<&'static str>,
    },
    /// A render failed (an unreadable file, a missing original…).
    RenderFailed { slot: String, photo: PhotoId, key: u64, error: String },
    /// The library or the view changed.
    State { state: HostState },
    /// The background tasks (import, export, sync…) and the device's own work that is paused, stopped or left to the
    /// sync server, as `activity.list` gives them.
    Activity { tasks: Vec<TaskInfo>, held: Vec<HeldWork> },
    /// Something to tell the user (English: the key the frontend translates).
    Message { text: String, level: String },
    /// Put `text` on the clipboard (a share link just made).
    Copy { text: String },
    /// Show a dialog the engine needs an answer from: `syncChoice` (signing in met a server that has
    /// a library already: `sync.resolveConflict`).
    Ask { dialog: String, params: Value },
    /// An automation script asks the UI (`ui.screenshot`, `ui.inspect`…): answer with
    /// `ui.reply {id, result | error}`.
    UiRequest { id: u64, method: String, params: Value },
    /// The engine stopped (after `close`).
    Closed,
}

impl Event {
    pub fn ok(id: u64, result: Value) -> Self {
        Event::Reply { id, result: Some(result), error: None }
    }

    pub fn err(id: u64, error: ErrorBody) -> Self {
        Event::Reply { id, result: None, error: Some(error) }
    }

    /// As JSON (an event that can't be written becomes a `message`: never lost silently).
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self)
            .unwrap_or_else(|e| serde_json::json!({"kind": "message", "text": format!("an event could not be written: {e}"), "level": "error"}))
    }
}
