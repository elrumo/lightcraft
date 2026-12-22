//! The LightCraft engine façade.
//!
//! Every user-visible action is a command with a stable id (`photo.rate`, `develop.set`,
//! `album.create`, `mask.add`…) and JSON parameters. The egui UI, the CLI, the control channel and
//! the MCP server all go through [`Session::execute`].
//!
//! State: a [`Catalog`] (mutated only by ops, so every change is undoable and journaled), the
//! library view (filter/sort/source), the selection, the develop clipboard, presets, and caches
//! of decoded source proxies. Rendering is done by [`RenderJob`]s that are `Send` so frontends can
//! run them off the UI thread.
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

// Model/cache types remain available without linking the optional inference crate.
#[cfg(not(feature = "denoise"))]
extern crate lightcraft_denoise_core as lightcraft_denoise;

/// Synthetic files for other crates' tests (the `testdata` feature): the raw crate's.
#[cfg(feature = "testdata")]
pub use lightcraft_raw::testdata;

pub mod about;
pub mod activity;
pub mod aidefringe;
#[cfg(not(target_arch = "wasm32"))]
pub mod apple_photos;
pub mod availability;
pub(crate) mod camera_preview;
pub mod camera_profiles;
pub mod cloud_sync;
pub mod cmd;
pub mod config;
pub mod contact_sheet;
pub mod crs;
pub mod crs_masks;
pub mod demo;
pub mod denoise;
pub mod depth;
pub mod devices;
pub mod disk_space;
pub mod display;
pub mod doc_path;
#[cfg(any(feature = "sam", feature = "vision", feature = "enhance"))]
mod download;
pub mod enhance;
pub mod erase;
mod errors;
pub mod expand;
pub mod export;
pub mod face_download;
#[cfg(not(target_arch = "wasm32"))]
mod face_host;
pub mod face_tiles;
#[cfg(not(target_arch = "wasm32"))]
mod faces_index;
#[cfg(not(target_arch = "wasm32"))]
mod faces_worker;
pub mod files;
#[cfg(not(target_arch = "wasm32"))]
mod focus_scan;
pub mod focus_view;
pub mod fonts;
pub mod guard;
pub mod hardware;
pub mod hdr_view;
pub mod hidden;
pub mod icloud;
pub mod import;
mod import_move;
pub mod inline_files;
pub mod lens_profiles;
pub mod lensfun_download;
pub mod library;
pub mod lightroom_albums;
mod lightroom_archive;
pub mod lightroom_backup;
pub mod lightroom_catalog;
pub mod lightroom_cloud;
pub mod lightroom_companions;
pub mod lightroom_folder;
pub mod lightroom_job;
mod lightroom_smart;
mod lightroom_sqlite;
pub mod live_photo;
pub mod logging;
pub mod map;
pub mod media;
pub mod memory;
pub mod merge;
mod model_download;
pub mod models;
mod msgpack;
pub mod open_path;
pub mod originals;
mod pdf;
pub mod photo_library;
pub mod prep;
pub mod preset_import;
pub mod preset_luminar;
pub mod preset_review;
pub mod presets;
pub mod print;
pub mod print_color;
pub mod print_pdf;
mod process_update;
pub mod profile_db;
pub mod profile_refs;
pub mod proof;
pub(crate) mod read_file;
pub mod relocate;
pub mod rename;
pub mod render_dng;
pub mod rolls;
pub mod scene_level;
pub mod segment;
pub mod shader_effects;
pub mod share;
pub mod sidecar;
pub mod slide;
pub mod slide_overlay;
pub mod slide_template;
pub mod slide_title;
pub mod slideshow;
pub mod slideshow_export;
pub mod smart;
pub mod smart_import;
pub mod sync;
mod sync_same;
pub mod text;
pub mod tiles;
pub mod tracks;
pub mod trips;
pub mod upright_transfer;
pub mod usage;
pub mod video_export;
mod view;
pub mod vision;
pub mod walk;

use std::sync::Arc;

pub use cmd::{CommandInfo, CommandSpec, command_specs, find_command};
pub use errors::{AiModel, ErrorKind};
pub use fonts::{CRAFT_FONTS, CraftFont};
use lightcraft_catalog::{AlbumId, Catalog, CatalogError, Filter, Op, PhotoId, Sort};
use lightcraft_develop::DevelopSettings;
pub use media::{RenderJob, SourceLevel};
use serde_json::Value;
pub use view::{Browse, FilterChip, LibrarySource, Selection, SelectionState, filter_chips};
pub use {lightcraft_catalog as catalog, lightcraft_develop as develop, lightcraft_gpu as gpu, lightcraft_pipeline as pipeline};

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("unknown command `{0}`")]
    UnknownCommand(String),
    #[error("command `{0}` is not available right now: {1}")]
    Disabled(String, String),
    #[error("invalid parameters for `{cmd}`: {msg}")]
    BadParams { cmd: String, msg: String },
    #[error("{0}")]
    Catalog(#[from] lightcraft_catalog::CatalogError),
    /// The command's change is applied (in memory, undoable) but its journal records could not
    /// be written. They stay queued and are written by the next successful save.
    #[error("saved in memory but not written to disk: {0}; LightCraft will retry")]
    NotSaved(String),
    /// Another process (the app, `lightcraft-cli`, another computer) has the library open.
    #[error("{0}")]
    LibraryInUse(String),
    /// The folder (or file) asked for is a Lightroom Classic catalog or part of one, not a
    /// LightCraft library (issue #891): nothing was created or opened. `catalog`: the `.lrcat`
    /// to import with `library.importLightroom`, when one was found.
    #[error("{} is a Lightroom Classic catalog, not a LightCraft library; import it into a LightCraft library with File → Import Lightroom Catalog…{}", path.display(), catalog.as_ref().map_or(String::new(), |c| format!(" ({})", c.display())))]
    LightroomCatalog { path: std::path::PathBuf, catalog: Option<std::path::PathBuf> },
    /// The work was cancelled (by the person, an agent or a newer request): not a failure.
    #[error("{0}")]
    Cancelled(String),
    /// The feature needs `model`, which is not installed (or still downloading): a frontend
    /// offers its download (terms first) on [`ErrorKind::ModelMissing`], not on the message.
    #[error("{msg}")]
    ModelMissing { model: AiModel, msg: String },
    /// Hidden is locked: a frontend asks for the password (or Face ID) on [`ErrorKind::Locked`] and tries again.
    #[error("{0}")]
    Locked(String),
    /// A final output (an export, a print) of a photo whose look is an app pack's with its table not on this device
    /// (`pack.set` `absent`): nothing was written. A frontend fetches `profile`'s table on [`ErrorKind::LookMissing`],
    /// sets the pack again and tries again.
    #[error("{msg}")]
    LookMissing { profile: String, msg: String },
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, EngineError>;

/// One undo step: the inverse op and a label.
#[derive(Clone, Debug)]
pub struct UndoEntry {
    pub label: String,
    pub op: Op,
    /// A folder to rename on disk (`from` → `to`) before `op` is applied: Rename / Move Folder
    /// (whose `op` relinks the photos inside; a located folder, `on_disk: false`, renames nothing
    /// and only follows). Never overwrites; refused when `to` exists. An
    /// empty `to` removes the (empty) folder `from`, an empty `from` creates `to` (Create Folder).
    pub folder: Option<FolderMove>,
    /// Inverses of logged path corrections from a partially failed history step.
    pub(crate) retry_inverse: Vec<Op>,
    /// Sidecars still separated from their photo after a failed move or rollback.
    pub(crate) retry_sidecars: Vec<rename::SidecarMove>,
}

/// The one photo an undo step changes, when it changes exactly one through its edit, rating, flag,
/// label, metadata or versions (`depth` bounds nested batches).
fn single_photo(op: &Op, depth: usize) -> Option<PhotoId> {
    match op {
        Op::SetDevelop { id, .. }
        | Op::SetRating { id, .. }
        | Op::SetFlag { id, .. }
        | Op::SetLabel { id, .. }
        | Op::SetMeta { id, .. }
        | Op::SetVersions { id, .. }
        | Op::SetHistory { id, .. }
        | Op::PushHistory { id, .. }
        | Op::SetHistoryCursor { id, .. } => Some(*id),
        Op::Batch { ops } if depth < 8 => {
            let mut ids = ops.iter().map(|o| single_photo(o, depth + 1));
            let first = ids.next()??;
            ids.all(|id| id == Some(first)).then_some(first)
        }
        _ => None,
    }
}

/// A folder renamed or moved on disk as part of an undo step, or (`on_disk: false`) a folder
/// located where it already is, which moves no file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderMove {
    pub from: String,
    pub to: String,
    /// The step renames the folder on disk. `false` for a folder located where it already is
    /// (`folder.updateLocation`): only the photos and the view follow, no file is touched.
    pub on_disk: bool,
}

impl FolderMove {
    fn reversed(&self) -> Self {
        Self { from: self.to.clone(), to: self.from.clone(), on_disk: self.on_disk }
    }
}

/// An in-progress slider drag / brush stroke: one undo step when it ends.
#[derive(Clone, Debug)]
pub struct Interaction {
    pub label: String,
    pub photo: PhotoId,
    pub original: Arc<DevelopSettings>,
    /// Whether an edit during the interaction changed the crop itself. If none did, the crop the
    /// photo shows was fitted by Constrain Crop, and the final commit starts again from the original
    /// crop, so Auto Sync carries the edit and not the active photo's fitted crop.
    pub crop_edited: bool,
}

/// The most photos an edit may touch for the view to follow it photo by photo; a larger edit is worked out whole.
const MAX_FOLLOWED: usize = 256;

/// The established clock precision for relative-date views and sidebar counts.
fn clock_minute(now: &str) -> &str {
    now.get(..16).unwrap_or(now)
}

/// Whether a query can change membership without a catalog edit, including the smart albums it tests.
/// What [`Session::album_folder_view`] works out.
#[derive(Default)]
struct AlbumFolderView {
    ids: Vec<PhotoId>,
    stacked: std::collections::HashMap<PhotoId, usize>,
    /// Each album's run of `ids`: album, first index, how many.
    runs: Vec<(AlbumId, usize, usize)>,
    /// The photos before stacks were folded.
    photos: usize,
    /// A smart album in it asks about "the last N days".
    clocked: bool,
}

fn filter_depends_on_clock(filter: &Filter, catalog: &Catalog) -> bool {
    if filter.depends_on_now() {
        return true;
    }
    let mut pending = filter.albums_tested();
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(smart) = catalog.album(id).and_then(|album| album.smart.as_deref()) else { continue };
        if smart.depends_on_now() {
            return true;
        }
        pending.extend(smart.albums_tested());
    }
    false
}

/// Source of [`Session::visible_shared`] generations (process-wide, so two sessions never share one).
static VISIBLE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static LIBRARY_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub struct Session {
    library_generation: u64,
    /// Auto Sync: edits to the active photo also change the other selected photos (the settings
    /// that changed, nothing else).
    pub auto_sync: bool,
    /// Auto Sync's sliders move each photo by as much as the active photo's moved (+0.5 exposure on each), not to the
    /// active photo's value: a batch edit of photos that differ (`develop.autoSync {relative}`).
    pub auto_sync_relative: bool,
    pub catalog: Catalog,
    pub source: LibrarySource,
    pub filter: Filter,
    /// The filter `library.toggleFilters` put aside (Library > Enable Filters off); not persisted.
    pub(crate) shelved_filter: Option<Filter>,
    pub sort: Sort,
    pub selection: Selection,
    /// The grid order for the current source/filter/sort (cached by library revision, and by the
    /// full catalog revision when the filter, sort or source reads develop state).
    /// Shared, so frontends can hold it across frames without copying ([`Session::visible_shared`]).
    visible: Arc<[PhotoId]>,
    /// What `visible` was worked out from: the catalog's [`ViewRevision`] (the library revision, and the full
    /// revision as well when the view reads develop state) and the view's description.
    visible_key: Option<(lightcraft_catalog::ViewRevision, String)>,
    /// The minute used for a cached view whose rules depend on the session clock.
    visible_clock_minute: Option<String>,
    /// A view holds the photos it shows until it is refreshed (`library.holdView`): an edit that makes a photo stop
    /// matching a smart album's rules, Picks or the filter bar leaves it where it is. Off: the photo goes at once.
    pub hold_view: bool,
    /// The Hidden album's lock and Show Hidden ([`hidden`]): never saved.
    pub hidden: hidden::HiddenLock,
    /// Blur the photos the sensitive-content model flagged in the grid (`library.setBlurSensitive`; synced).
    pub blur_sensitive: bool,
    /// Photos a developer pinned to an older rendering process (`develop.setProcess`), which the automatic update to the
    /// latest one leaves where they are ([`process_update`]). Saved with the library's preferences.
    pub(crate) process_pins: std::collections::BTreeMap<PhotoId, lightcraft_develop::ProcessVersion>,
    /// A synced library may have photos on an older process left to move: they go a piece at a time, as the server
    /// takes them ([`Session::process_update_step`]).
    pub(crate) process_update_due: bool,
    /// The view last worked out, the catalog's revision then, and the photos in it before stacks are arranged.
    /// A small edit is followed from it: only the photos the edit touched are asked about again and put at their
    /// place in the order ([`Session::visible`]). It is also what a held view holds ([`Session::hold_view`]).
    /// Another source, filter or sort is another view, and so is a smart album whose rules were changed.
    base: Option<(String, u64, Vec<PhotoId>)>,
    /// How many times the view followed an edit from the list it had, and how many times it was worked out from
    /// every photo (`ui.inspect` → `perf`): what tells a slow library from a slow edit.
    pub view_followed: u64,
    pub view_worked_out: u64,
    /// Tests: work the view out whole every time (what following has to equal).
    #[cfg(test)]
    never_follow: bool,
    /// Identifies the current `visible` list: a new value (unique in the process) every time it
    /// is recomputed, so frontends can key their per-view caches on it instead of hashing the ids.
    visible_gen: u64,
    /// How many photos each collapsed stack's shown photo in `visible` stands for (two or more).
    visible_stacked: Arc<std::collections::HashMap<PhotoId, usize>>,
    /// For a [`LibrarySource::AlbumFolder`] view: each album's run of `visible` (album, first index, how many).
    visible_albums: Arc<Vec<(AlbumId, usize, usize)>>,
    /// Show every photo of a stack in the grid, none folded away (View > Stacks off).
    pub stacks_off: bool,
    /// Photos in the current source with no filter on (cached like `visible`).
    total: Option<((lightcraft_catalog::ViewRevision, String), usize, Option<String>)>,
    pub undo: Vec<UndoEntry>,
    /// Undo steps committed in this session, ever (the history drops its oldest past 1000, so
    /// its length can't tell how many steps a command just made; see [`Session::commits`]).
    commits: u64,
    /// The last step [`Session::join_repeated`] saw: its photo and label, and `commits` and the
    /// history's length right after it.
    repeated: Option<(PhotoId, &'static str, u64, usize)>,
    /// The step the AI work a paste left to be made again joins (`develop.paste` → `ai`): `commits` and the history's
    /// length right after the paste, moved on by each edit made [`Session::joining`] it.
    paste_step: Option<(u64, usize)>,
    pub redo: Vec<UndoEntry>,
    /// Exact filesystem repairs from discarded history; catalog inverses stay discarded.
    pub(crate) pending_sidecar_repairs: Vec<rename::SidecarMove>,
    pub interaction: Option<Interaction>,
    /// Set by a command whose change must not rewrite the photo's XMP sidecar even with auto-write on
    /// (a catalog-only edit of data the sidecar writer does not emit); consumed when the command ends.
    pub(crate) skip_auto_write: bool,
    /// When LightCraft last read or wrote each XMP sidecar (`sidecars.json` in the library).
    pub(crate) sidecar_times: sidecar::SidecarTimes,
    /// Photos opened from the system photo library (`photo-library.json`; see [`photo_library`]).
    pub(crate) photo_library: photo_library::PhotoLibraryMap,
    /// Where the app stages photo-library originals ([`Session::set_photo_library_staging`]).
    pub(crate) photo_library_staging: Option<std::path::PathBuf>,
    /// Live Photos' motion clips (`live-photos.json`; see [`live_photo`]).
    pub(crate) live_photos: live_photo::LivePhotos,
    /// Recorded tracks and the tracking preferences (`tracks.json`; see [`tracks`]).
    pub(crate) tracks: tracks::Tracks,
    /// Trips and their notes (`trips.json`, `trip-notes.json`; see [`trips`]).
    pub(crate) trips: trips::Trips,
    /// Items of the shared `prefs` document this build doesn't know, kept and sent on as they came.
    pub(crate) prefs_kept: Vec<Value>,
    /// A native frontend's own shader effects (`shader-effects.json`; see [`shader_effects`]), and a count that moves when
    /// they change.
    pub(crate) shader_effects: Vec<Value>,
    pub(crate) shader_effects_gen: u64,
    /// What was selected before a photo-library photo was opened, to come back to when it is left.
    pub(crate) photo_library_return: Option<Selection>,
    /// The order of Reload from Disk runs, so an older one finishing late is dropped ([`cmd::reload`]).
    pub(crate) reload_tickets: cmd::reload::Tickets,
    /// Photos whose automatic XMP sidecar write failed (their folder offline, read-only or full), written again by
    /// [`Session::retry_unsaved_sidecars`] once their file is reachable.
    pub(crate) unsaved_sidecars: std::collections::BTreeSet<PhotoId>,
    /// AI denoise: the model in use, the photos that have their picture and the work in progress.
    pub(crate) denoise: denoise::State,
    /// AI Defringe: the installed model, the corrections in memory and the one being made.
    pub(crate) aidefringe: aidefringe::State,
    /// Where the host keeps face models (one folder each); `None` where there is no file system (the web).
    pub face_models_dir: Option<std::path::PathBuf>,
    /// Face model downloads started this session (the staged files wait in `<face_models_dir>/.downloads`).
    pub face_downloads: face_download::Downloads,
    /// The lens database download ([`lensfun_download`]).
    pub lensfun: lensfun_download::Download,
    /// The host may offer the lens database at its start, and fetch it after the user's yes
    /// ([`Session::with_lens_auto_download`]; when: [`lensfun_download::fetch_on_start`]).
    pub lens_auto_download: bool,
    /// Reverse geocoding: the parsed place names and their download (`metadata.*PlaceNames`).
    pub place_names: cmd::geocode::PlaceNames,
    /// Updates of the camera and lens profile database (`profileDb.*`).
    pub profile_db: cmd::profile_db::Updates,
    /// The user's own list of models to download (`catalog.json` in the models folder), as last read.
    pub(crate) face_catalog: lightcraft_faces::catalog::Catalog,
    /// The loaded recognition model and the face embeddings made with it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) faces: faces_index::FacesState,
    /// Reading focus points for photos imported before they were read (`photo.readFocusPoints`, `focus.pump`).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) focus_scan: focus_scan::FocusScan,
    /// Copied develop settings (partial JSON) for Paste.
    pub clipboard: Option<Value>,
    /// The photo the clipboard was copied from (an Upright correction moves only between entries of
    /// the same file: [`crate::upright_transfer`]).
    pub clipboard_source: Option<crate::upright_transfer::UprightSource>,
    /// What of the clipboard a model made on the photo it came from: pasting makes it again on each photo it lands on.
    pub clipboard_ai: lightcraft_develop::AiWork,
    /// The folder on disk the [`LibrarySource::Folder`] view browses.
    pub browse: Option<Browse>,
    /// The folder the [`LibrarySource::LibraryFolder`] view shows: the library's photos imported
    /// from it and from the folders inside it.
    pub library_folder: Option<String>,
    /// Copied metadata (`photo.copyMetadata`): photo.setMeta params.
    pub meta_clipboard: Option<Value>,
    /// The photo that was active before the current one (Paste Settings from Previous).
    pub previous_active: Option<PhotoId>,
    /// Groups last used for Copy (Lightroom remembers them).
    pub copy_groups: Vec<lightcraft_develop::SettingsGroup>,
    /// Built-in then user presets; its generation tells savers and caches when it changed.
    pub presets: presets::PresetList,
    /// The order the user dragged the preset groups into (`preset.moveGroup`; groups not listed follow
    /// by name, see [`Session::preset_groups`]). Persisted in prefs.json and synced.
    pub preset_group_order: Vec<String>,
    /// The order the user dragged presets and profiles into (`preset.reorder`, `profile.reorder`). Persisted in
    /// prefs.json and synced inside the `preset-groups` document.
    pub item_order: presets::ItemOrder,
    /// The presets and preset groups the user hid (`preset.hide`, `preset.hideGroup`): the Presets panels leave
    /// them out unless asked to show hidden ones. Persisted in prefs.json and synced.
    pub hidden_presets: presets::Hidden,
    /// The built-in presets and groups the sync server's admin hid for all its users: not in
    /// [`Session::presets`] (see [`Session::set_server_presets`]). Persisted in presets.json.
    pub server_hidden: presets::Hidden,
    /// The packs the app set (`pack.set`): its own looks, never saved or synced ([`cmd::packs`]).
    pub packs: Vec<cmd::packs::Pack>,
    /// Built-in presets that were favourites when the library was read (a pack's are among them, and its
    /// presets come after the library).
    pub(crate) pack_favorites: Vec<String>,
    /// Favourite profile ids (persisted with the library, like preset favourites).
    pub profile_favorites: Vec<String>,
    /// Recently applied profile ids, newest first (at most [`presets::RECENT_PROFILES`]).
    pub profile_recent: Vec<String>,
    /// Executed commands (actions / debugging / replay).
    pub journal: Vec<(String, Value)>,
    /// Ops applied since the last `drain_log` (for persistence).
    pending_log: Vec<Op>,
    pub media: media::MediaCache,
    /// Current time provider (ISO 8601); injectable for tests and wasm.
    pub clock: Box<dyn Fn() -> String + Send>,
    depth: u32,
    /// [`Session::start_waiting`] is starting tasks (the commands it runs don't start more themselves).
    starting_waiting: bool,
    /// Selected mask (Masking panel), by mask id.
    pub active_mask: Option<u32>,
    /// AI masks (SAM 3): the model and the last photo prepared for it.
    pub segmenter: segment::Segmenter,
    /// AI Super Resolution: the models and where they live.
    pub enhancer: enhance::Enhancer,
    /// AI Remove's model, once loaded.
    pub eraser: erase::EraseModel,
    /// Lens Blur's depth model, once loaded.
    pub depth_model: depth::DepthModel,
    /// Generative Expand: LaMa once loaded, the model the user chose, and the running Generate.
    pub expand: expand::ExpandState,
    /// What this device is (Generative Expand offers its models by it).
    pub device: hardware::DeviceProfile,
    /// Search by description: the model, the library's index of photo vectors and the work in flight.
    pub vision: vision::Vision,
    /// Selected spot (Remove panel), by index into the active photo's spots.
    pub active_spot: Option<usize>,
    /// The persistent library this session writes to (`None` = in-memory only).
    pub library: Option<library::Library>,
    /// Identity of current library opening; refreshed only after a successful open.
    pub(crate) library_identity: Arc<()>,
    /// XMP sidecar preferences (persisted with the library).
    pub xmp: sidecar::XmpPrefs,
    /// Parameters of the last export (`app.export` params, minus targets), persisted in prefs.json.
    pub last_export: Option<serde_json::Value>,
    /// The options of the last Photo Merge started, per command (`merge.hdr`, `merge.panorama`,
    /// `merge.hdrPanorama`): the merge dialog opens with them and "… with Last Settings" uses
    /// them. Persisted in prefs.json.
    pub last_merge: std::collections::BTreeMap<String, serde_json::Value>,
    /// The user's export presets (built-ins: [`export::builtin_presets`]), persisted in prefs.json.
    pub export_presets: Vec<export::ExportPreset>,
    /// The Print module's current layout, image settings, page, guides and job (`print.*`). Lives
    /// with the session, so the app, CLI, control channel and MCP all see the same print.
    pub print: print::template::PrintSettings,
    /// Saved print templates (`print.template.*`), persisted in prefs.json.
    pub print_templates: Vec<print::template::PrintTemplate>,
    /// The Template Browser's folders besides [`print::template::DEFAULT_FOLDER`], sorted by name
    /// (`print.template.folder.*`), persisted in prefs.json.
    pub print_template_folders: Vec<String>,
    /// Metadata presets (`metadata.*`), persisted in prefs.json.
    pub metadata_presets: Vec<cmd::metadata::MetadataPreset>,
    /// Saved filter-bar settings (`filter.*`), persisted in prefs.json.
    pub filter_presets: Vec<cmd::filters::FilterPreset>,
    /// The user's point-curve presets (`curve.*`; built-ins: [`cmd::curves::builtin_presets`]),
    /// persisted in prefs.json.
    pub curve_presets: Vec<cmd::curves::CurvePreset>,
    /// Imported camera profiles (`.dcp`).
    pub dcp_profiles: Vec<cmd::dcp_profiles::DcpEntry>,
    /// Mask effect presets (the Masking panel's Effect menu).
    pub mask_effects: Vec<cmd::mask_effects::MaskEffect>,
    /// The effect a new mask of each kind (`brush`, `linear`…) starts with: the one last applied
    /// to a mask of that kind.
    pub mask_tool_effects: std::collections::BTreeMap<String, String>,
    /// Saved colour-label name sets.
    pub label_sets: Vec<cmd::manage::LabelSet>,
    /// Look-alike signatures by content key (Find Similar).
    pub signatures: std::collections::HashMap<String, [f32; 64]>,
    /// Imported `.cube` LUT profiles.
    pub lut_profiles: Vec<cmd::lut_profiles::LutProfile>,
    /// The target album B adds to (`None` = the Quick Collection).
    pub target_album: Option<lightcraft_catalog::AlbumId>,
    /// Auto import: files seen in the watched folder and their size then (a file is imported once
    /// its size held between two scans).
    pub auto_import_seen: std::collections::HashMap<String, u64>,
    /// Keyword sets (⌥1–⌥9 apply the current set's keywords), the one in use (`None` = Recent
    /// Keywords) and the recently added keywords, newest first.
    pub keyword_sets: Vec<cmd::keywords::KeywordSet>,
    pub keyword_set: Option<String>,
    pub recent_keywords: Vec<String>,
    /// Before/After: the "before" settings chosen per photo (this session; default: the photo's
    /// import state). See `cmd/before.rs`.
    pub before: std::collections::HashMap<PhotoId, Arc<DevelopSettings>>,
    /// File probes from the last import review (`library.importPreview`), reused by the import.
    pub import_probes: std::collections::HashMap<String, media::ProbeInfo>,
    /// The last Synchronize Folder scan, which `folder.synchronize` acts on while it is current
    /// (see [`Session::take_folder_changes`]).
    pub folder_changes: Option<sync::FolderChanges>,
    /// Background tasks in flight (imports, exports, preview builds…), for the activity stack and
    /// `activity.list` / `activity.cancel`.
    pub activity: activity::Activity,
    /// Work the app does by itself and reports (`activity.external`: a native frontend's Apple model
    /// download), by the id of its row; dropping a guard removes the row.
    pub(crate) external_tasks: std::collections::BTreeMap<u64, activity::TaskGuard>,
    /// The last (or running) slideshow export (`slideshow.export`).
    pub slideshow_export: Option<std::sync::Arc<slideshow_export::ExportRun>>,
    /// The video export running or last run (`video.export`).
    pub video_export: Option<std::sync::Arc<slideshow_export::ExportRun>>,
    /// The last (or running) Build Previews.
    pub preview_build: Option<std::sync::Arc<cmd::previews::PreviewBuild>>,
    /// Preparing photos in the background: settings (app-wide and this library's) and the build
    /// it runs ([`prep`]).
    pub prep: prep::PrepState,
    /// The long edge (px) the loupe renders at on this screen, as the frontend last said
    /// (0: not known). Standard previews are built at least this big, so the loupe can use them.
    pub loupe_edge: usize,
    /// Builds that ended and were replaced by the next one before a frontend announced them
    /// ([`Session::take_unreported_builds`]).
    unreported_builds: Vec<std::sync::Arc<cmd::previews::PreviewBuild>>,
    /// Develop defaults applied on import (persisted in prefs.json).
    pub import_defaults: import::ImportDefaults,
    /// Disk budget of the library's thumbnail cache in MB (0 = default; persisted in prefs.json).
    pub cache_mb: u32,
    /// The once-per-session alert for a drive running low under the preview cache ([`disk_space`]).
    pub(crate) disk_alert: disk_space::DiskAlertState,
    /// Slideshow playback settings (`slideshow.playback`; persisted in prefs.json).
    pub slideshow: slideshow::PlaybackSettings,
    /// Slideshow slide layout: Layout, Options and Backdrop (`slideshow.layout`; persisted in
    /// prefs.json).
    pub slide_layout: slide::SlideSettings,
    /// Slideshow overlays (identity plate, rating stars, text overlays, watermark).
    pub slide_overlays: slide_overlay::OverlaySettings,
    /// Slideshow intro and ending screens (`slideshow.titles`; persisted in prefs.json).
    pub slide_titles: slide_title::TitleSettings,
    /// Where user slideshow templates are kept (`<config>/slideshow-templates`;
    /// [`Session::with_default_slide_templates`]). `None`: the built-in templates only.
    pub slide_templates_dir: Option<std::path::PathBuf>,
    /// The slideshow settings before the last template was applied ("Previous settings"; this
    /// session only: library preferences have no undo).
    pub slide_templates_previous: Option<slide_template::SlideLook>,
    /// The templates as last listed.
    pub(crate) slide_templates_cache: slide_template::Cache,
    /// The background image the slides last rendered (shared by slide jobs: rendered once).
    pub slide_backdrop: std::sync::Arc<slide::BackdropCache>,
    /// Where smart previews are kept when not in the library folder (persisted in prefs.json).
    pub smart_previews_dir: Option<std::path::PathBuf>,
    /// What an export may take in memory, when the host said ([`Session::set_export_limit`]); `None`: the platform's.
    pub export_limit: Option<Option<usize>>,
    /// Where the thumbnail cache is kept when not in the library's `thumbs` folder (persisted in
    /// prefs.json; see [`Session::thumb_cache_dir`]).
    pub thumbs_dir: Option<std::path::PathBuf>,
    /// Untouched Local records of folders not browsed for this many days are forgotten when the
    /// library opens (0 = never; persisted in prefs.json). See `cmd/browse.rs`.
    pub forget_local_days: u32,
    /// Keep Originals Where They Are: photos added from Apple Photos or in place from a folder keep their original
    /// where it is (never copied into the library nor uploaded; [`lightcraft_catalog::Photo::origin`]). Persisted in
    /// prefs.json; see [`Session::keeps_in_place`].
    pub keep_in_place: bool,
    /// Sharing this library with other devices through a server (see [`cloud_sync`]).
    sync: Option<cloud_sync::SyncState>,
    /// Sharing this library's presets, settings and photo-library edits through the host's iCloud (see [`icloud`]):
    /// `None` while it is off.
    pub(crate) icloud: Option<icloud::ICloud>,
    /// Set by a host that keeps synced photo files in its own storage instead of a previews folder
    /// (the browser).
    pub sync_store: Option<cloud_sync::BrowserStore>,
    /// Storage keys of the host's synced files that signing out left to delete (the browser's previews), until the host
    /// takes them ([`Session::take_sync_purge`]).
    sync_purge: Vec<String>,
    /// Adds exported files to Apple Photos ([`apple_photos`]): `/usr/bin/osascript`, installed by
    /// [`Session::with_fs`] on macOS; `None` elsewhere and in sessions without a file system. Tests
    /// put a fake here.
    #[cfg(not(target_arch = "wasm32"))]
    pub apple_photos: Option<apple_photos::Runner>,
    /// This session's Apple Photos imports, running or finished (`export.photosImports`).
    #[cfg(not(target_arch = "wasm32"))]
    pub apple_photos_imports: apple_photos::Imports,
    /// Apple Photos imports run on a worker by default (`export.addToPhotos` without `wait`,
    /// `app.export` without `background`): set by the desktop app, which answers control requests
    /// on its UI thread. Off (the default), they wait for Photos, so a one-shot process
    /// (lightcraft-cli, a script) never ends in the middle of one.
    #[cfg(not(target_arch = "wasm32"))]
    pub apple_photos_background: bool,
}

impl Default for Session {
    fn default() -> Self {
        Session::new()
    }
}

impl Session {
    pub fn library_generation(&self) -> u64 {
        self.library_generation
    }

    pub fn new() -> Session {
        Session {
            library_generation: LIBRARY_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            auto_sync: false,
            auto_sync_relative: false,
            catalog: Catalog::new(),
            source: LibrarySource::All,
            filter: Filter::default(),
            shelved_filter: None,
            sort: Sort::default(),
            selection: Selection::default(),
            visible: Vec::new().into(),
            visible_key: None,
            visible_clock_minute: None,
            hold_view: false,
            hidden: Default::default(),
            blur_sensitive: true,
            process_pins: Default::default(),
            process_update_due: false,
            base: None,
            view_followed: 0,
            view_worked_out: 0,
            #[cfg(test)]
            never_follow: false,
            visible_gen: 0,
            visible_stacked: Default::default(),
            visible_albums: Default::default(),
            stacks_off: false,
            total: None,
            undo: Vec::new(),
            commits: 0,
            repeated: None,
            paste_step: None,
            redo: Vec::new(),
            pending_sidecar_repairs: Vec::new(),
            interaction: None,
            skip_auto_write: false,
            sidecar_times: Default::default(),
            photo_library: Default::default(),
            photo_library_staging: None,
            live_photos: Default::default(),
            tracks: Default::default(),
            trips: Default::default(),
            prefs_kept: Vec::new(),
            shader_effects: Vec::new(),
            shader_effects_gen: 0,
            photo_library_return: None,
            reload_tickets: Default::default(),
            unsaved_sidecars: Default::default(),
            denoise: Default::default(),
            aidefringe: Default::default(),
            face_models_dir: None,
            face_downloads: Default::default(),
            lensfun: Default::default(),
            lens_auto_download: false,
            place_names: Default::default(),
            profile_db: Default::default(),
            face_catalog: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            faces: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            focus_scan: Default::default(),
            clipboard: None,
            clipboard_source: None,
            clipboard_ai: Default::default(),
            meta_clipboard: None,
            browse: None,
            library_folder: None,
            previous_active: None,
            copy_groups: lightcraft_develop::SettingsGroup::default_copy(),
            presets: presets::PresetList::new(presets::builtin()),
            preset_group_order: Vec::new(),
            item_order: presets::ItemOrder::default(),
            hidden_presets: presets::Hidden::default(),
            server_hidden: presets::Hidden::default(),
            packs: Vec::new(),
            pack_favorites: Vec::new(),
            profile_favorites: Vec::new(),
            profile_recent: Vec::new(),
            journal: Vec::new(),
            pending_log: Vec::new(),
            media: media::MediaCache::default(),
            clock: Box::new(|| "2026-09-30T12:00:00".to_string()),
            depth: 0,
            starting_waiting: false,
            active_mask: None,
            segmenter: segment::Segmenter::default(),
            enhancer: enhance::Enhancer::default(),
            eraser: erase::EraseModel::default(),
            depth_model: depth::DepthModel::default(),
            expand: expand::ExpandState::default(),
            device: hardware::DeviceProfile::detect(),
            vision: vision::Vision::for_device(&hardware::DeviceProfile::detect()),
            active_spot: None,
            library: None,
            library_identity: Arc::new(()),
            xmp: sidecar::XmpPrefs::default(),
            last_export: None,
            last_merge: Default::default(),
            export_presets: Vec::new(),
            print: Default::default(),
            print_templates: Vec::new(),
            print_template_folders: Vec::new(),
            metadata_presets: Vec::new(),
            filter_presets: Vec::new(),
            curve_presets: Vec::new(),
            dcp_profiles: Vec::new(),
            mask_effects: Vec::new(),
            mask_tool_effects: Default::default(),
            label_sets: Vec::new(),
            signatures: Default::default(),
            lut_profiles: Vec::new(),
            target_album: None,
            auto_import_seen: Default::default(),
            keyword_sets: Vec::new(),
            keyword_set: None,
            recent_keywords: Vec::new(),
            before: Default::default(),
            import_probes: Default::default(),
            folder_changes: None,
            activity: Default::default(),
            external_tasks: Default::default(),
            preview_build: None,
            prep: Default::default(),
            loupe_edge: 0,
            unreported_builds: Vec::new(),
            slideshow_export: None,
            video_export: None,
            import_defaults: import::ImportDefaults::default(),
            cache_mb: 0,
            disk_alert: Default::default(),
            slideshow: slideshow::PlaybackSettings::default(),
            slide_layout: slide::SlideSettings::default(),
            slide_overlays: slide_overlay::OverlaySettings::default(),
            slide_titles: slide_title::TitleSettings::default(),
            slide_templates_dir: None,
            slide_templates_previous: None,
            slide_templates_cache: None,
            slide_backdrop: Default::default(),
            smart_previews_dir: None,
            export_limit: None,
            thumbs_dir: None,
            forget_local_days: lightcraft_catalog::DEFAULT_FORGET_DAYS,
            keep_in_place: false,
            sync: None,
            icloud: None,
            sync_store: None,
            sync_purge: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            apple_photos: None,
            #[cfg(not(target_arch = "wasm32"))]
            apple_photos_imports: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            apple_photos_background: false,
        }
    }

    /// A session with the procedurally generated demo library loaded.
    pub fn with_demo() -> Session {
        let mut s = Session::new();
        demo::load(&mut s);
        s
    }

    /// Run a command by id. THE entry point for every frontend.
    pub fn execute(&mut self, id: &str, params: &Value) -> Result<Value> {
        let r = self.dispatch(id, params, true);
        // a task this command freed the lane of starts now, not at the next frame
        self.start_waiting();
        r
    }

    /// [`Session::execute`] without starting waiting tasks; `journal`: record the call when the command is journaled
    /// (not for a task that waited: the call that asked for it is recorded already).
    fn dispatch(&mut self, id: &str, params: &Value, journal: bool) -> Result<Value> {
        let spec = find_command(id).ok_or_else(|| EngineError::UnknownCommand(id.to_string()))?;
        // a command that validates the photos a call names isn't held back by the selection
        if !(spec.explicit_targets && cmd::names_photos(params)) {
            (spec.enabled)(self).map_err(|why| EngineError::Disabled(id.to_string(), why))?;
        }
        let empty = Value::Object(Default::default());
        let params = if params.is_null() { &empty } else { params };
        self.run_command(id, (journal && spec.journal).then_some(params), |s| (spec.run)(s, params)).map_err(|e| match e {
            // a shared parameter check ([`Session::targets`]) names the command it ran for
            EngineError::BadParams { cmd, msg } if cmd.is_empty() => EngineError::BadParams { cmd: id.to_string(), msg },
            e => e,
        })
    }

    /// The selected mask is one the active photo has: an undo or redo of "Add Mask", a history restore or a
    /// paste of settings takes masks away without saying so, and a frontend would go on showing (and painting
    /// into) a mask that is gone.
    fn forget_missing_mask(&mut self) {
        let Some(mask) = self.active_mask else { return };
        let has = self.active().and_then(|id| self.develop_of(id)).is_some_and(|d| d.masks.iter().any(|m| m.id == mask));
        if !has {
            self.active_mask = None;
        }
    }

    /// A build that ended is replaced by the next one before a frontend announced it: keep it (at most 16; the oldest
    /// goes first) for [`Session::take_unreported_builds`].
    pub(crate) fn keep_unreported_build(&mut self, build: std::sync::Arc<cmd::previews::PreviewBuild>) {
        const KEEP: usize = 16;
        if self.unreported_builds.len() >= KEEP {
            self.unreported_builds.remove(0);
        }
        self.unreported_builds.push(build);
    }

    /// The builds that ended and were replaced before a frontend announced them, oldest first, once. The frontend
    /// announces each (and sets its `reported`) like the current build's end.
    pub fn take_unreported_builds(&mut self) -> Vec<std::sync::Arc<cmd::previews::PreviewBuild>> {
        std::mem::take(&mut self.unreported_builds)
    }

    /// Start the tasks waiting in line whose lane is free ([`crate::activity`]), each by running the command it was
    /// asked with. One that can't start is logged and the next in line goes on. Every frontend gets this after each
    /// command; the app also calls it every frame, for a lane that frees while nothing is asked.
    pub fn start_waiting(&mut self) {
        if self.depth > 0 || self.starting_waiting {
            return;
        }
        self.starting_waiting = true;
        // (bounded: each turn takes one task out of a line that is at most this long)
        for _ in 0..activity::MAX_WAITING {
            let Some(w) = self.activity.take_ready() else { break };
            let r = self.dispatch(&w.request.command, &w.request.params, false);
            self.activity.started();
            if let Err(e) = r {
                log::warn!("{}: a task that waited could not start: {e}", w.request.command);
            }
        }
        self.starting_waiting = false;
    }

    /// Run `f` as command `id` with what [`Session::execute`] does around every command: the
    /// panic guard, auto versions, XMP sidecar auto-write and the durable save (a failed save is
    /// `NotSaved`). Not journaled. The app's import task commits its batches this way.
    pub fn execute_fn(&mut self, id: &str, f: impl FnOnce(&mut Session) -> Result<Value>) -> Result<Value> {
        self.run_command(id, None, f)
    }

    fn run_command(&mut self, id: &str, journal: Option<&Value>, f: impl FnOnce(&mut Session) -> Result<Value>) -> Result<Value> {
        let t0 = web_time::Instant::now();
        let log_start = self.pending_log.len();
        let (was_active, was_library) = (self.active(), self.library_generation);
        self.depth += 1;
        // last-resort guard: a panic in a command is that command's error, not a crash
        let mut r = guard::catch(&format!("`{id}`"), || f(self)).unwrap_or_else(|e| Err(EngineError::Other(e)));
        self.depth -= 1;
        if self.depth == 0 {
            self.forget_missing_mask();
        }
        if self.depth == 0 && was_active.is_some() && self.active() != was_active {
            // (a photo that is gone, or a library emptied for another account, has nothing to paste settings from: the
            // number could name another photo now)
            self.previous_active = was_active.filter(|id| self.library_generation == was_library && self.catalog.photo(*id).is_some());
            if let Some(left) = self.previous_active {
                self.auto_version(left);
            }
        }
        if r.is_ok()
            && let Some(params) = journal
            && self.depth == 0
        {
            self.journal.push((id.to_string(), params.clone()));
            if self.journal.len() > 10_000 {
                self.journal.drain(..1000);
            }
        }
        if self.depth == 0 {
            let skip = std::mem::take(&mut self.skip_auto_write);
            if r.is_ok() && !skip && self.interaction.is_none() && self.pending_log.len() > log_start {
                self.auto_write_sidecars_since(log_start);
            }
        }
        if self.depth == 0 && self.library.is_some() {
            // Make the command durable before reporting success (natively: handed to the catalog
            // log's own thread, which syncs it right after and holds it until it can). When the command's own records
            // can't be appended, it fails with `NotSaved`: the change stays applied in memory and
            // queued, and the next save (any later command, or the frame loop) retries it. Other
            // persistence trouble (a failed compaction, an older queued change still unwritten by
            // a command that changed nothing) doesn't fail the command; `library.info` reports it.
            let produced = self.pending_log.len() > log_start;
            if let Err(e @ EngineError::NotSaved(_)) = self.persist()
                && produced
                && r.is_ok()
            {
                r = Err(e);
            }
        }
        lightcraft_catalog::slow::note(
            t0.elapsed(),
            format_args!("command {id} ({} photos, {} selected)", self.catalog.len(), self.selection.ids.len()),
        );
        r
    }

    pub fn commands(&self) -> Vec<CommandInfo> {
        command_specs().iter().map(|c| c.info(self)).collect()
    }

    // ---------------------------------------------------------------- ops, undo

    /// Apply an op as one undoable step. A new edit: one that would make a smart album include
    /// itself is refused here, whichever command, task or caller asked ([`Catalog::apply_new`]);
    /// undo, redo and opening a library bring back what was and are not held to that.
    ///
    /// A batch that fails and cannot be rolled back whole ([`CatalogError::PartlyApplied`]) did change the catalog, so
    /// it is journaled all the same (replaying it leaves the same changes), and what is left of its rollback is the
    /// undo step: undoing it finishes the rollback. The error still reaches the caller.
    pub fn commit(&mut self, label: &str, op: Op) -> Result<()> {
        let fwd = op.clone();
        // (a new edit: refused when it would put a smart album on a loop, `Catalog::apply_new`)
        let (inv, failure) = match self.apply_through(op, Catalog::apply_new) {
            Ok(inv) => (inv, None),
            Err(EngineError::Catalog(CatalogError::PartlyApplied { cause, remaining })) => {
                let remaining = *remaining;
                (remaining.clone(), Some(EngineError::Catalog(CatalogError::PartlyApplied { cause, remaining: Box::new(remaining) })))
            }
            Err(e) => return Err(e),
        };
        // a photo-library photo the user changes joins the library in this same step (not after a batch that failed)
        let (fwd, inv) = if failure.is_none() { self.adopt_changed(fwd, inv) } else { (fwd, inv) };
        self.sync_record(&fwd, &inv);
        self.pending_log.push(fwd);
        self.undo.push(UndoEntry { label: label.to_string(), op: inv, folder: None, retry_inverse: Vec::new(), retry_sidecars: Vec::new() });
        self.commits = self.commits.wrapping_add(1);
        if self.undo.len() > 1000 {
            let mut dropped = self.undo.remove(0);
            self.pending_sidecar_repairs.append(&mut dropped.retry_sidecars);
        }
        for mut dropped in self.redo.drain(..) {
            self.pending_sidecar_repairs.append(&mut dropped.retry_sidecars);
        }
        failure.map_or(Ok(()), Err)
    }

    /// [`Catalog::apply`] for what brings back what was (an undo or a redo).
    fn apply_catalog(&mut self, op: Op) -> Result<Op> {
        self.apply_through(op, Catalog::apply)
    }

    /// Apply `op` with `apply` (the catalog's way in for a new edit or for bringing back what
    /// was), then forget what the session cached of the photos it replaced.
    fn apply_through(&mut self, op: Op, apply: fn(&mut Catalog, Op) -> std::result::Result<Op, lightcraft_catalog::CatalogError>) -> Result<Op> {
        // Retain only cache IDs while the catalog consumes the operation. Cloning an import
        // batch here also cloned every photo, although commit already keeps the journal copy.
        let mut invalidated = Vec::new();
        let mut denoise_changed = Vec::new();
        // photos whose file was replaced: the faces made from the old pixels go too (issue #1524)
        let mut replaced = Vec::new();
        let mut pending = vec![&op];
        while let Some(op) = pending.pop() {
            match op {
                Op::SetContent { id, .. } => {
                    invalidated.push(*id);
                    replaced.push(*id);
                }
                Op::SetDevelop { id, settings, .. }
                    if self.catalog.photo(*id).is_some_and(|p| p.develop.enhance.denoise_model != settings.enhance.denoise_model) =>
                {
                    denoise_changed.push(*id);
                }
                Op::SetFile { id, .. } | Op::Relink { id, .. } | Op::RemovePhoto { id } => invalidated.push(*id),
                Op::AddPhoto { photo } => invalidated.push(photo.id),
                Op::Batch { ops } => pending.extend(ops),
                _ => {}
            }
        }
        // (a batch that was only partly taken back changed the catalog all the same: what hangs on its photos goes too)
        let applied = apply(&mut self.catalog, op);
        if applied.is_err() && !matches!(applied, Err(CatalogError::PartlyApplied { .. })) {
            return applied.map_err(Into::into);
        }
        for id in denoise_changed {
            self.denoise_photo_changed(id);
        }
        for id in invalidated {
            self.media.forget(id);
        }
        #[cfg(not(target_arch = "wasm32"))]
        for id in replaced {
            self.faces.content_replaced(id);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = replaced;
        Ok(applied?)
    }

    /// [`Session::commit`] for an op that goes with a folder already renamed on disk; the undo
    /// step renames it back (`folder` is the undo direction: current place → old place).
    pub(crate) fn commit_with_folder(&mut self, label: &str, op: Op, folder: FolderMove) -> Result<()> {
        let result = self.commit(label, op);
        // (a batch only partly taken back is journaled and has its undo step too: that step moves the folder back)
        if (result.is_ok() || matches!(result, Err(EngineError::Catalog(CatalogError::PartlyApplied { .. }))))
            && let Some(e) = self.undo.last_mut()
        {
            e.folder = Some(folder);
        }
        result
    }

    /// The box to cut a face's picture from: the detector's, when the scan has looked at the face (every face is then shown
    /// equally close, however loosely or tightly its own region was drawn), else the region's own box.
    pub fn face_view(&self, id: PhotoId, rect: lightcraft_geom::Rect) -> lightcraft_geom::Rect {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(v) = self.faces.index.view(id.0, &rect) {
            return v;
        }
        let _ = id;
        rect
    }

    /// Apply an op that is LightCraft's own bookkeeping rather than something the user did (faces found by the background
    /// scan, a raw's as-shot white read by a decode, raws rechecked after an update): journaled and synced like any op,
    /// but not an undo step, and it leaves the redo stack alone.
    pub(crate) fn apply_system(&mut self, op: Op) -> Result<()> {
        let fwd = op.clone();
        let applied = self.catalog.apply(op);
        // (a batch only partly taken back changed the catalog all the same: the journal and sync have to say so, with
        // what is left of its rollback as what it replaced)
        let inv = match &applied {
            Ok(inv) => Some(inv),
            Err(CatalogError::PartlyApplied { remaining, .. }) => Some(&**remaining),
            Err(_) => None,
        };
        if let Some(inv) = inv {
            self.sync_record(&fwd, inv);
            self.pending_log.push(fwd);
        }
        applied?;
        Ok(())
    }

    /// Leaving photo `id` after editing it: keep its settings as an automatic version (when they
    /// differ from its latest version; at most [`AUTO_VERSIONS`] auto versions, oldest dropped).
    /// Saved with the library but not an undo step.
    pub fn auto_version(&mut self, id: PhotoId) {
        let Some(p) = self.catalog.photo(id) else { return };
        if !p.is_edited() || p.versions.last().is_some_and(|v| *v.settings == *p.develop) || self.interaction.is_some() {
            return;
        }
        let mut versions = p.versions.clone();
        let created = (self.clock)();
        let name = lightcraft_catalog::dates::display_time(&created);
        versions.push(lightcraft_catalog::Version { name, created, settings: p.develop.clone(), auto: true });
        let autos = versions.iter().filter(|v| v.auto).count();
        if autos > AUTO_VERSIONS
            && let Some(i) = versions.iter().position(|v| v.auto)
        {
            versions.remove(i);
        }
        let op = Op::SetVersions { id, versions };
        if let Ok(inv) = self.catalog.apply(op.clone()) {
            self.sync_record(&op, &inv);
            self.pending_log.push(op);
        }
    }

    /// Apply an op that is saved and synced but not an undo step (the app catching up with a file,
    /// nothing the user did).
    pub(crate) fn apply_quiet(&mut self, op: Op) -> Result<()> {
        self.apply_system(op)
    }

    /// Fold the last `n` undo steps into one (commands that commit step by step because each op
    /// depends on the state the previous one left).
    /// How many undo steps were committed in this session so far: what a command that commits
    /// several steps compares before and after to merge them ([`Session::merge_undo`]).
    pub fn commits(&self) -> u64 {
        self.commits
    }

    /// Several edits of one kind to one photo in a row are one undo step (trimming a clip): call right
    /// after the edit, with `before` = ([`Session::commits`], the history's length) from just before it.
    /// The step it made joins the one before when that was the same `label` on the same photo and
    /// nothing came between: no other step, undo or redo.
    pub(crate) fn join_repeated(&mut self, id: PhotoId, label: &'static str, before: (u64, usize)) {
        let committed = self.commits == before.0.wrapping_add(1) && self.undo.len() == before.1.saturating_add(1);
        if !committed {
            self.repeated = None;
            return;
        }
        if self.repeated == Some((id, label, before.0, before.1)) && self.undo.len() >= 2 {
            let n = self.undo.len();
            let plain = |e: &UndoEntry| e.folder.is_none() && e.retry_inverse.is_empty() && e.retry_sidecars.is_empty();
            if self.undo.get(n.saturating_sub(2)..).is_some_and(|both| both.iter().all(plain))
                && let Some(newer) = self.undo.pop()
                && let Some(older) = self.undo.last_mut()
            {
                // undone together: this edit's inverse first, then the earlier ones (kept flat)
                let mut ops = vec![newer.op];
                match std::mem::replace(&mut older.op, Op::Batch { ops: Vec::new() }) {
                    Op::Batch { ops: earlier } => ops.extend(earlier),
                    earlier => ops.push(earlier),
                }
                older.op = Op::Batch { ops };
            }
        }
        self.repeated = Some((id, label, self.commits, self.undo.len()));
    }

    /// The step just committed is a paste whose AI work is made again after it (`develop.paste` → `ai`): the edits that
    /// make it again ([`Session::joining`]) join its undo step.
    pub(crate) fn open_paste_step(&mut self) {
        self.paste_step = Some((self.commits, self.undo.len()));
    }

    /// Run `edit`, which commits at most one step, as part of the paste whose AI work it makes again (card #898): when
    /// nothing else was done since the paste (no other step, undo or redo), its step joins the paste's, so one Undo takes
    /// back the paste and what was made again for it, and one Redo brings both back. Otherwise it stays a step of its
    /// own, which the next edit made joining joins.
    pub(crate) fn joining<T>(&mut self, edit: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let before = (self.commits, self.undo.len());
        let out = edit(self)?;
        if self.commits == before.0.wrapping_add(1) {
            let older = self.undo.len().checked_sub(2).and_then(|i| self.undo.get(i)).map(|e| e.label.clone());
            if let (true, Some(label)) = (self.paste_step == Some(before), older) {
                self.merge_undo(2, &label);
            }
            self.paste_step = Some((self.commits, self.undo.len()));
        }
        Ok(out)
    }

    pub fn merge_undo(&mut self, n: usize, label: &str) {
        if n < 2 || n > self.undo.len() {
            return;
        }
        let Some(entries) = self.undo.get(self.undo.len() - n..) else { return };
        // Folder moves and partially applied file steps stay on their own.
        if entries.iter().any(|e| e.folder.is_some() || !e.retry_inverse.is_empty() || !e.retry_sidecars.is_empty()) {
            return;
        }
        let tail = self.undo.split_off(self.undo.len() - n);
        let ops = tail.into_iter().rev().map(|e| e.op).collect();
        self.undo.push(UndoEntry {
            label: label.to_string(),
            op: Op::Batch { ops },
            folder: None,
            retry_inverse: Vec::new(),
            retry_sidecars: Vec::new(),
        });
    }

    /// Apply without recording undo (interactive previews).
    fn apply_silent(&mut self, op: Op) -> Result<()> {
        self.apply_catalog(op)?;
        Ok(())
    }

    pub fn undo_step(&mut self) -> Result<String> {
        self.undo_step_with(&rename::RealFs)
    }

    pub(crate) fn undo_step_with(&mut self, fs: &dyn rename::MoveFs) -> Result<String> {
        let mut e = self.undo.pop().ok_or_else(|| EngineError::Other("nothing to undo".into()))?;
        let redo = match self.apply_with_files(&mut e, fs) {
            Ok(r) => r,
            Err(err) => {
                // (a step that was only partly applied cannot be tried again: what is left of it goes to the other
                // stack, where taking it back returns the catalog to where it was before the attempt)
                match self.rest_of_partial_step(&mut e, &err) {
                    Some(rest) => self.redo.push(rest),
                    None => self.undo.push(e),
                }
                return Err(err);
            }
        };
        self.sync_record(&e.op, &redo);
        self.show_undone(&e.op);
        self.pending_log.push(e.op);
        self.redo.push(UndoEntry {
            label: e.label.clone(),
            op: redo,
            folder: e.folder.as_ref().map(FolderMove::reversed),
            retry_inverse: Vec::new(),
            retry_sidecars: Vec::new(),
        });
        Ok(e.label)
    }

    /// The step that takes back what an undo or redo step (`e`) left in the catalog when it failed part-way
    /// ([`CatalogError::PartlyApplied`]); `None` when it failed without changing anything. The step itself cannot be
    /// tried again from where the catalog now is, so its sidecars to repair are handed on.
    fn rest_of_partial_step(&mut self, e: &mut UndoEntry, err: &EngineError) -> Option<UndoEntry> {
        let EngineError::Catalog(CatalogError::PartlyApplied { remaining, .. }) = err else { return None };
        self.pending_sidecar_repairs.append(&mut e.retry_sidecars);
        // (the inverses of path corrections it kept come after what is left, as when a step succeeds)
        let op = match (**remaining).clone() {
            op if e.retry_inverse.is_empty() => op,
            Op::Batch { mut ops } => {
                ops.append(&mut e.retry_inverse);
                Op::Batch { ops }
            }
            op => Op::Batch { ops: std::iter::once(op).chain(std::mem::take(&mut e.retry_inverse)).collect() },
        };
        Some(UndoEntry { label: e.label.clone(), op, folder: None, retry_inverse: Vec::new(), retry_sidecars: Vec::new() })
    }

    pub fn redo_step(&mut self) -> Result<String> {
        self.redo_step_with(&rename::RealFs)
    }

    pub(crate) fn redo_step_with(&mut self, fs: &dyn rename::MoveFs) -> Result<String> {
        let mut e = self.redo.pop().ok_or_else(|| EngineError::Other("nothing to redo".into()))?;
        let undo = match self.apply_with_files(&mut e, fs) {
            Ok(r) => r,
            Err(err) => {
                match self.rest_of_partial_step(&mut e, &err) {
                    Some(rest) => self.undo.push(rest),
                    None => self.redo.push(e),
                }
                return Err(err);
            }
        };
        self.sync_record(&e.op, &undo);
        self.show_undone(&e.op);
        self.pending_log.push(e.op);
        self.undo.push(UndoEntry {
            label: e.label.clone(),
            op: undo,
            folder: e.folder.as_ref().map(FolderMove::reversed),
            retry_inverse: Vec::new(),
            retry_sidecars: Vec::new(),
        });
        Ok(e.label)
    }

    /// After an undo or redo that changed one photo (its edit, rating, flag, label, metadata or
    /// versions), that photo becomes the active one, as in Lightroom Classic, so the change is on
    /// screen (issue #293). It joins the selection if it isn't in it; nothing changes for steps
    /// that touch several photos, albums or files, or for a photo not in the current view.
    fn show_undone(&mut self, op: &Op) {
        let Some(id) = single_photo(op, 0) else { return };
        if self.selection.active == Some(id) || !self.visible().contains(&id) {
            return;
        }
        if !self.selection.contains(id) {
            self.selection = Selection { ids: vec![id], active: Some(id) };
        } else {
            self.selection.active = Some(id);
        }
        self.active_mask = None;
        self.active_spot = None;
    }

    /// Apply an undo/redo op, first renaming the step's folder and moving the files its renames
    /// imply (all or nothing). Files that can't be moved back after a failure are reported and the
    /// library follows them (a logged change outside the undo history), so none goes missing; the
    /// folder is only moved back when no file was left behind at its new path.
    fn apply_with_files(&mut self, entry: &mut UndoEntry, fs: &dyn rename::MoveFs) -> Result<Op> {
        // The entry is detached from self.undo/self.redo: include it before any global
        // repair can retire, then retry revalidates it before moving its own packets.
        rename::validate_sidecars(fs, &entry.retry_sidecars).map_err(|e| EngineError::Other(format!("can't move the files back: {e}")))?;
        // Repair discarded file steps before another path change can stale their exact paths.
        // Unrelated metadata history must remain usable while a sidecar is still unwritable.
        // the folder to rename on disk, if the step has one
        let on_disk = entry.folder.as_ref().filter(|f| f.on_disk);
        if on_disk.is_some() || !entry.retry_sidecars.is_empty() || !self.file_moves(&entry.op).is_empty() {
            self.repair_sidecars_with(fs).map_err(|e| EngineError::Other(format!("can't move the files back: {e}")))?;
        }
        rename::retry_sidecars(fs, &mut entry.retry_sidecars).map_err(|e| EngineError::Other(format!("can't move the files back: {e}")))?;
        let op = &entry.op;
        let folder = entry.folder.as_ref();
        if let Some(f) = on_disk {
            cmd::browse::folder_on_disk(&f.from, &f.to).map_err(|e| EngineError::Other(format!("can't move the folder back: {e}")))?;
        }
        let undo_folder = || {
            if let Some(f) = on_disk {
                let _ = cmd::browse::folder_on_disk(&f.to, &f.from);
            }
        };
        let moves = self.file_moves(op);
        if let Err(mut e) = rename::move_all(fs, &moves) {
            entry.retry_sidecars.append(&mut e.pending_sidecars);
            if e.stuck.is_empty() {
                undo_folder();
            }
            let (message, mut inverses) = self.follow_stuck(op, e, false);
            // A later successful retry observes the corrected paths. Retain their old paths
            // now, so the opposite history direction still restores the entire original step.
            inverses.append(&mut entry.retry_inverse);
            entry.retry_inverse = inverses;
            return Err(EngineError::Other(format!("can't move the files back: {message}")));
        }
        match self.apply_catalog(op.clone()) {
            Ok(inv) => {
                match folder {
                    Some(f) if f.on_disk => cmd::browse::follow_folder(self, &f.from, &f.to),
                    Some(f) => relocate::follow_located(self, &f.from, &f.to),
                    None => {}
                }
                if entry.retry_inverse.is_empty() {
                    Ok(inv)
                } else {
                    let mut ops = match inv {
                        Op::Batch { ops } => ops,
                        op => vec![op],
                    };
                    ops.append(&mut entry.retry_inverse);
                    Ok(Op::Batch { ops })
                }
            }
            Err(e) => {
                if matches!(e, EngineError::Catalog(CatalogError::PartlyApplied { .. })) {
                    // the step changed the catalog in part: the journal has to say so
                    self.pending_log.push(entry.op.clone());
                }
                let back: Vec<(String, String)> = moves.iter().rev().map(|(a, b)| (b.clone(), a.clone())).collect();
                let moved_back = rename::move_all(fs, &back);
                // (what is left of a rollback that failed part-way must follow the files as far as they went back,
                // not move them again)
                let e = match e {
                    EngineError::Catalog(CatalogError::PartlyApplied { cause, remaining }) => EngineError::Catalog(CatalogError::PartlyApplied {
                        cause,
                        remaining: Box::new(rename::rest_after_move_back(*remaining, &moved_back)),
                    }),
                    e => e,
                };
                if let Err(mut be) = moved_back {
                    entry.retry_sidecars.append(&mut be.pending_sidecars);
                    let moved = format!("the files could not all be moved back: {}", be.message);
                    return Err(match e {
                        // (what is left of the rollback must reach the undo and redo stacks all the same)
                        EngineError::Catalog(CatalogError::PartlyApplied { cause, remaining }) => EngineError::Catalog(CatalogError::PartlyApplied {
                            cause: Box::new(CatalogError::Invalid(format!("{cause}; {moved}"))),
                            remaining,
                        }),
                        e => EngineError::Other(format!("{e}; {moved}")),
                    });
                }
                undo_folder();
                Err(e)
            }
        }
    }

    /// Ops applied since the last call, for the op-log store.
    pub fn drain_log(&mut self) -> Vec<Op> {
        std::mem::take(&mut self.pending_log)
    }

    // ---------------------------------------------------------------- develop edits

    /// The photo being edited (the active photo).
    pub fn active(&self) -> Option<PhotoId> {
        self.selection.active.filter(|id| self.catalog.photo(*id).is_some())
    }

    pub fn develop_of(&self, id: PhotoId) -> Option<Arc<DevelopSettings>> {
        self.catalog.photo(id).map(|p| p.develop.clone())
    }

    /// Change a photo's develop settings. During an interaction the change is previewed without an
    /// undo step; otherwise it is committed with a history entry.
    pub fn set_develop(&mut self, id: PhotoId, mut settings: DevelopSettings, label: &str) -> Result<()> {
        self.pin_denoiser(id, &mut settings);
        let now = (self.clock)();
        // Auto Sync carries the edit as asked; each photo then fits its own crop (review of #1990)
        let requested = settings;
        let settings = Arc::new(self.fit_constrained_crop(id, requested.clone()));
        let crop_edited = self.develop_of(id).is_some_and(|d| d.crop.geometry != requested.crop.geometry);
        if let Some(i) = &mut self.interaction
            && i.photo == id
        {
            i.crop_edited |= crop_edited;
            return self.apply_silent(Op::SetDevelop { id, settings, label: label.into(), edited: Some(now) });
        }
        let own_auto = self.own_auto_wb(id, &requested, label);
        let mut ops = vec![self.develop_op(id, (*settings).clone(), label).ok_or(lightcraft_catalog::CatalogError::NoPhoto(id))?];
        ops.extend(self.auto_sync_ops(id, &requested, label, &own_auto));
        let op = if ops.len() == 1 { ops.remove(0) } else { Op::Batch { ops } };
        self.commit(label, op)
    }

    /// "Constrain Crop" keeps the stored crop inside the warped photo, as Lightroom does (issue
    /// #1927): turning it on, or an edit that changes the warp (Geometry, Upright, lens corrections,
    /// their sections' eyes) while it is on, shrinks the crop about its centre until no blank corner
    /// is left, so the Crop tool shows what the render keeps. An edit of the crop itself is left as
    /// drawn (the render still constrains it).
    fn fit_constrained_crop(&self, id: PhotoId, mut d: DevelopSettings) -> DevelopSettings {
        if !d.constrains_crop() {
            return d;
        }
        let Some(photo) = self.catalog.photo(id) else { return d };
        let before = &photo.develop;
        let turned_on = !before.constrains_crop();
        let warp_changed = before.geometry != d.geometry
            || before.optics != d.optics
            || before.orientation != d.orientation
            || ["geometry", "optics"].iter().any(|s| before.section_enabled(s) != d.section_enabled(s));
        let crop_edited = before.crop.geometry != d.crop.geometry;
        if !(turned_on || (warp_changed && !crop_edited)) {
            return d;
        }
        let frame = lightcraft_pipeline::geometry::Frame::with_lens(
            photo.width.max(1) as usize,
            photo.height.max(1) as usize,
            &d,
            true,
            photo.embedded_lens.as_deref(),
        );
        d.crop.geometry.rect = frame.crop.rect;
        d
    }

    /// With Auto Sync on, the ops that carry an edit of the active photo `id` (to `new`, as asked,
    /// before its crop is fitted) over to the other selected photos: only the settings that changed;
    /// never spot removal or red eye (they belong to one photo's pixels), nor the rendering process
    /// (Sync doesn't carry it either), nor history / snapshot restores. Constrain Crop then fits each
    /// photo's own crop: the active photo's fitted crop is never copied over another's.
    ///
    /// White balance goes on each photo as the active photo's mode or value on the photo's own
    /// scale ([`sync_same`]): As Shot its own camera white, Auto its own (`own_auto`, worked out on
    /// its pixels), a Temp or Tint the same number, only the slider that moved.
    fn auto_sync_ops(&self, id: PhotoId, new: &DevelopSettings, label: &str, own_auto: &std::collections::HashMap<PhotoId, (f64, f64)>) -> Vec<Op> {
        if !self.auto_sync_applies(id, label) {
            return Vec::new();
        }
        let Some(old) = self.develop_of(id) else { return Vec::new() };
        // (Remove Hot Pixels, omitted when off, is stated: switching it off is a change)
        let mut old_json = old.to_json_for_merge();
        let mut new_json = new.to_json_for_merge();
        // False is omitted from stored profile JSON. Keep it explicit for this comparison so
        // switching camera local tone mapping off is a change without copying untouched values.
        old_json["profile"]["camera_local_tone"] = Value::Bool(old.profile.camera_local_tone);
        new_json["profile"]["camera_local_tone"] = Value::Bool(new.profile.camera_local_tone);
        // Compare actual HDR, Relight and Depth Map leaves even when persisted defaults omit the whole object
        // (turning one of them back to its defaults is a change too).
        old_json["hdr"] = serde_json::json!(old.hdr);
        new_json["hdr"] = serde_json::json!(new.hdr);
        old_json["relight"] = serde_json::json!(old.relight);
        new_json["relight"] = serde_json::json!(new.relight);
        old_json["flash"] = serde_json::json!(old.flash);
        new_json["flash"] = serde_json::json!(new.flash);
        old_json["depth_map"] = serde_json::json!(old.depth_map);
        new_json["depth_map"] = serde_json::json!(new.depth_map);
        old_json["film"] = serde_json::json!(old.film);
        new_json["film"] = serde_json::json!(new.film);
        old_json["negative"] = serde_json::json!(old.negative);
        new_json["negative"] = serde_json::json!(new.negative);
        // (and the grain's style, left out while it is film's: going back to film grain is a change)
        old_json["grain"]["style"] = serde_json::json!(old.grain.style);
        new_json["grain"]["style"] = serde_json::json!(new.grain.style);
        // (and Density, left out while 0)
        old_json["color"]["density"] = serde_json::json!(old.color.density);
        new_json["color"]["density"] = serde_json::json!(new.color.density);
        // (and SDR to HDR, left out of the HDR group while 0)
        old_json["hdr"]["expand"] = serde_json::json!(old.hdr.expand);
        new_json["hdr"]["expand"] = serde_json::json!(new.hdr.expand);
        let Some(mut delta) = json_delta(&old_json, &new_json) else { return Vec::new() };
        if let Some(o) = delta.as_object_mut() {
            // (a double exposure's layers are photos of this library drawn over this photo: they stay with it)
            for k in ["spots", "red_eye", "version", "process", "exposure_layers"] {
                o.remove(k);
            }
            // (an estimated depth, surface or material map is a picture of this photo: each photo has its own, as copies leave them behind)
            for (group, k) in [("lens_blur", "depth"), ("relight", "normals"), ("relight", "material"), ("flash", "subject")] {
                if let Some(g) = o.get_mut(group).and_then(Value::as_object_mut) {
                    g.remove(k);
                    if g.is_empty() {
                        o.remove(group);
                    }
                }
            }
            // Automatic assignment follows each photo's own choice. Explicit Detail copy/paste can carry it.
            if let Some(enhance) = o.get_mut("enhance").and_then(Value::as_object_mut) {
                enhance.remove("denoise_model");
                if enhance.is_empty() {
                    o.remove("enhance");
                }
            }
            // AI Defringe is per photo, like AI Denoise's switch: its switch and Amount stay with the photo they were set on
            if let Some(optics) = o.get_mut("optics").and_then(Value::as_object_mut) {
                optics.remove("ai_defringe");
                optics.remove("ai_defringe_on");
                if optics.is_empty() {
                    o.remove("optics");
                }
            }
            if o.is_empty() {
                return Vec::new();
            }
        }
        // an Upright correction moves only between entries of the same file
        let source = self.catalog.photo(id).map(|p| crate::upright_transfer::source_of(p, new, &self.library_identity));
        let ainfo = self.source_info(id);
        let wb_changed = old.wb != new.wb;
        self.selection
            .ids
            .iter()
            .filter(|x| **x != id)
            .filter_map(|x| self.develop_of(*x).map(|d| (*x, d)))
            .filter_map(|(x, d)| {
                let mut synced = match self.catalog.photo(x) {
                    Some(p) => crate::upright_transfer::transferred(p, &d, &delta, source.as_ref()),
                    None => lightcraft_develop::apply_partial(&d, &delta, 1.0),
                };
                // (relative: a slider that moved moves each photo's own value as far, kept in its range; curves, masks,
                // switches and the rest are set as on the active photo, white balance below on each photo's own scale)
                if self.auto_sync_relative {
                    use lightcraft_develop::controls;
                    for c in lightcraft_develop::CONTROLS {
                        if let (Some(a), Some(b), Some(t)) = (controls::get(&old, c.id), controls::get(new, c.id), controls::get(&d, c.id))
                            && a != b
                        {
                            controls::set(&mut synced, c.id, t + (b - a));
                        }
                    }
                }
                if wb_changed {
                    sync_same::synced_wb(&ainfo, &old, new, &self.source_info(x), &d, own_auto.get(&x).copied(), &mut synced);
                }
                let synced = self.fit_constrained_crop(x, synced);
                (synced != *d).then(|| self.develop_op(x, synced, label)).flatten()
            })
            .collect()
    }

    /// What `preset` at `amount` makes of photo `id`'s settings, as Apply Preset stores it (its
    /// Upright correction settled: [`crate::upright_transfer::apply_preset`]); for previews too.
    pub fn preset_look(&self, id: PhotoId, preset: &lightcraft_develop::Preset, amount: f64) -> Option<DevelopSettings> {
        let p = self.catalog.photo(id)?;
        Some(crate::upright_transfer::apply_preset(p, &p.develop, preset, amount))
    }

    /// A preset's picture of photo `id`, as the presets panel shows it: preset `pid` at `amount` (0..2) over the photo's
    /// original framed as the photo is (its crop and orientation), not over its edit, so the panel's pictures stay put
    /// while presets are applied. `render.variant` draws it; `preset.settings` gives it to a renderer of the frontend's.
    pub fn preset_variant(&self, id: PhotoId, pid: &str, amount: f64) -> std::result::Result<DevelopSettings, String> {
        let preset = self.presets.iter().find(|x| x.id == pid).ok_or_else(|| format!("no preset `{pid}`"))?;
        let photo = self.catalog.photo(id).ok_or("no such photo")?;
        let base = DevelopSettings { crop: photo.develop.crop, orientation: photo.develop.orientation, ..photo.import_defaults() };
        Ok(preset.apply(&base, amount.clamp(0.0, 2.0)))
    }

    /// Auto Sync carries an edit of photo `id` labelled `label` to the other selected photos: it is
    /// on, `id` is the active photo of a selection of two or more, and the edit is not a History or
    /// snapshot restore.
    fn auto_sync_applies(&self, id: PhotoId, label: &str) -> bool {
        self.auto_sync
            && self.active() == Some(id)
            && self.selection.ids.len() >= 2
            && !label.starts_with("History:")
            && !label.starts_with("Restore ")
    }

    /// Amount edits, presets and the first toggle all remember which denoiser made the picture.
    fn pin_denoiser(&self, id: PhotoId, settings: &mut DevelopSettings) {
        if settings.enhance.needs_denoise_model() && self.catalog.photo(id).is_some_and(|photo| denoise::eligible(photo)) {
            settings.enhance.denoise_model = Some(self.denoise_assignment_pin());
        }
    }

    /// The op that sets a photo's develop settings and appends a History entry (for batches).
    pub fn develop_op(&self, id: PhotoId, settings: DevelopSettings, label: &str) -> Option<Op> {
        self.catalog.photo(id)?;
        let mut settings = settings;
        self.pin_denoiser(id, &mut settings);
        // old masks (on the corrected frame) go onto the photo, from the frame they were drawn on:
        // masks this edit kept, under the photo's settings before it (a geometry edit then moves
        // the photo, not them); masks it brought in (paste, sync, a preset, a history step, a
        // sidecar), under the settings they came with, where they render now. Kept masks also
        // turn with an orientation change the edit makes (a sync or paste of the Crop group).
        let before = match &self.interaction {
            Some(i) if i.photo == id => Some(i.original.clone()),
            _ => self.develop_of(id),
        };
        let turn = before.as_ref().and_then(|b| orientation_change(b.orientation, settings.orientation));
        if settings.masks.iter().any(|m| !m.on_photo) || turn.is_some() {
            let kept_frame = before.as_ref().and_then(|b| self.mask_frame(id, b));
            let new_frame = self.mask_frame(id, &settings);
            for m in &mut settings.masks {
                let kept = before.as_ref().is_some_and(|b| b.masks.contains(m));
                if let Some(f) = if kept { kept_frame.as_ref() } else { new_frame.as_ref() } {
                    lightcraft_pipeline::mask_space::attach(m, f);
                }
                if let (true, Some(t)) = (kept, turn) {
                    lightcraft_pipeline::mask_space::turn(m, t);
                }
            }
        }
        let settings = Arc::new(settings);
        let now = (self.clock)();
        let step = lightcraft_catalog::HistoryStep { label: label.into(), settings: settings.clone(), at: Some(now.clone()) };
        Some(Op::Batch { ops: vec![Op::SetDevelop { id, settings, label: label.into(), edited: Some(now) }, Op::PushHistory { id, step }] })
    }

    /// Put the old masks of `d` (on the corrected frame, `Mask::on_photo` false) on photo `id`
    /// before the warp, from the frame of `drawn` (the settings they were drawn under): they
    /// render where they did and from then on stay on their content when lens corrections,
    /// Upright or Transform change.
    pub fn attach_masks(&self, id: PhotoId, drawn: &DevelopSettings, d: &mut DevelopSettings) {
        if d.masks.iter().all(|m| m.on_photo) {
            return;
        }
        let Some(frame) = self.mask_frame(id, drawn) else { return };
        for m in &mut d.masks {
            lightcraft_pipeline::mask_space::attach(m, &frame);
        }
    }

    /// The uncropped frame of photo `id` under settings `d`, with its lens: where mask
    /// coordinates go through its warp ([`lightcraft_pipeline::geometry::Frame::for_mask`]).
    pub(crate) fn mask_frame(&self, id: PhotoId, d: &DevelopSettings) -> Option<lightcraft_pipeline::geometry::Frame> {
        let p = self.catalog.photo(id)?;
        Some(lightcraft_pipeline::geometry::Frame::with_lens(
            p.width.max(1) as usize,
            p.height.max(1) as usize,
            &d.effective(),
            false,
            p.embedded_lens.as_deref(),
        ))
    }

    pub fn begin_interaction(&mut self, label: &str) -> Result<()> {
        if self.interaction.is_some() {
            self.end_interaction()?;
        }
        let id = self.active().ok_or_else(|| EngineError::Other("no active photo".into()))?;
        // old masks go onto the photo before a drag moves the frame under them (they then stay on
        // their content while it does, not only once it ends)
        if let Some(d) = self.develop_of(id).filter(|d| d.masks.iter().any(|m| !m.on_photo)) {
            let mut on = (*d).clone();
            self.attach_masks(id, &d, &mut on);
            self.apply_silent(Op::SetDevelop { id, settings: Arc::new(on), label: label.into(), edited: None })?;
        }
        let original = self.develop_of(id).unwrap_or_default();
        self.interaction = Some(Interaction { label: label.into(), photo: id, original, crop_edited: false });
        Ok(())
    }

    /// Commit the interaction as one undo step (no-op if nothing changed).
    pub fn end_interaction(&mut self) -> Result<()> {
        let Some(i) = self.interaction.take() else { return Ok(()) };
        let Some(cur) = self.develop_of(i.photo) else { return Ok(()) };
        if *cur == *i.original {
            return Ok(());
        }
        // Restore the original silently, then commit the final value as one step. A crop nobody
        // edited goes back to the original's: Constrain Crop fits it again for the final warp, and
        // Auto Sync carries the edit, not the active photo's fitted crop (review of #1990).
        self.apply_silent(Op::SetDevelop { id: i.photo, settings: i.original.clone(), label: i.label.clone(), edited: None })?;
        let mut last = (*cur).clone();
        if !i.crop_edited {
            last.crop.geometry = i.original.crop.geometry;
        }
        self.set_develop(i.photo, last, &i.label)
    }

    pub fn cancel_interaction(&mut self) -> Result<()> {
        if let Some(i) = self.interaction.take() {
            self.apply_silent(Op::SetDevelop { id: i.photo, settings: i.original, label: i.label, edited: None })?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------- library view

    /// Library > Enable Filters is off: a filter is put aside (`library.toggleFilters`).
    pub fn filters_off(&self) -> bool {
        self.shelved_filter.is_some()
    }

    /// Photos shown in the grid/filmstrip for the current source, filter and sort.
    pub fn visible(&mut self) -> &[PhotoId] {
        // a develop edit (a slider tick) only redoes the query when the filter, sort or source reads develop state
        let reads_develop = self.source_reads_develop() || self.sort.reads_develop() || self.catalog.filter_reads_develop(&self.filter);
        let mut key = (
            self.catalog.view_revision(reads_develop),
            format!(
                "{:?}|{:?}|{:?}|{:?}|{:?}|{}|{:?}",
                self.source,
                self.filter,
                self.sort,
                self.browse,
                self.library_folder,
                self.stacks_off,
                self.hidden.mode()
            ),
        );
        if self.source == LibrarySource::Sensitive {
            // (new scores change what it shows, edits or not)
            key.1.push_str(&format!("|{}", self.vision.sensitive_rev()));
        }
        // What a held view is told apart by: what is shown and how, and for a smart album its rules (rules that were
        // changed ask something else). Not the checks of Missing Photos below: they fill the view in, they are
        // no other view.
        let asks = matches!(self.source, LibrarySource::Picks)
            || matches!(self.source, LibrarySource::Album(a) if self.catalog.album(a).is_some_and(|al| al.is_smart()));
        let rules = match self.source {
            LibrarySource::Album(a) if asks => self.catalog.album(a).map(|al| format!("{:?}", al.smart)).unwrap_or_default(),
            _ => String::new(),
        };
        let view = format!("{}|{rules}", key.1);
        if self.source == LibrarySource::Missing && self.media.availability.is_background() {
            // the view fills in as the background checks find files gone (a file found there at
            // its first check changes nothing it shows)
            key.1.push_str(&format!("|{}", self.media.availability.gone_generation()));
        }
        // a slider drag changes the active photo's settings every frame: a view that doesn't read develop state keeps
        // its key through it (`view_revision`), and the list stays as it was even when something else changes the
        // library meanwhile, until the drag ends (one rebuild, not one per frame of a big library). A view that reads
        // develop state (the filter bar's Edited, Edit Date, a smart album testing Cropped…) follows every tick
        // instead (`tests_invalidation`), from what the edit touched, which is cheap
        let dragging = !reads_develop && self.interaction.is_some() && self.visible_key.as_ref().is_some_and(|k| k.1 == key.1);
        let key_changed = !dragging && self.visible_key.as_ref() != Some(&key);
        // A time-dependent cache needs one clock read to test its minute stamp. A new view also
        // needs one value for the query, even when its previous cached view did not use the clock.
        let current_now = (key_changed || self.visible_clock_minute.is_some()).then(|| (self.clock)());
        let current_minute = current_now.as_deref().map(clock_minute);
        let clock_changed = !dragging && self.visible_clock_minute.as_deref().is_some_and(|cached| current_minute != Some(cached));
        if key_changed || clock_changed {
            // Use this same value to evaluate relative rules ("in the last N days") and stamp the result.
            let now = current_now.unwrap_or_else(|| (self.clock)());
            lightcraft_catalog::rules::set_now(Some(now.clone()));
            if let LibrarySource::AlbumFolder(folder) = self.source {
                // (worked out whole each time: no edit is followed, no photo held)
                let view = self.album_folder_view(folder, &self.filter);
                self.base = None;
                self.visible = view.ids.into();
                self.visible_stacked = Arc::new(view.stacked);
                self.visible_albums = Arc::new(view.runs);
                self.visible_gen = VISIBLE_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.visible_key = Some(key);
                self.visible_clock_minute = view.clocked.then(|| clock_minute(&now).to_owned());
                return &self.visible;
            }
            let mut f = self.view_filter(self.source, &self.filter);
            if self.source == LibrarySource::Sensitive {
                // the flagged photos, most likely first (an empty list: none, not all of them)
                f.only = self.sensitive_photos().iter().map(|(id, _)| *id).collect();
                f.semantic = Some("sensitive".into());
            }
            // A held view keeps the photos it shows that stopped matching what is asked of them (a smart album's
            // rules, a flag, the filter bar), as long as they are still where the view looks: in the library for
            // a view that is only a question, else in the album or folder shown. Taking a photo out of an album
            // or the library takes it out of the view at once, held or not.
            // (only a view that asks something can lose a photo to an edit: the others are queried as ever, at no
            // cost for the hold)
            let holds = self.hold_view && (asks || self.filter != Filter::default());
            let within = holds.then(|| {
                if asks {
                    self.view_filter(LibrarySource::All, &Filter::default())
                } else if self.source == LibrarySource::RecentlyAdded {
                    // (how far back it reaches was worked out for `f`: not a second pass over the library)
                    Filter { imported_from: f.imported_from.clone(), ..Default::default() }
                } else {
                    self.view_filter(self.source, &Filter::default())
                }
            });
            // Views whose photos are not the query's alone are worked out whole each time: Recently Added (how far back
            // it reaches moves with every import), Missing Photos.
            let whole = matches!(self.source, LibrarySource::RecentlyAdded | LibrarySource::Missing | LibrarySource::Sensitive);
            // A view that asks about "the last N days" (itself, or through a smart album it looks into) changes
            // with the clock as well as with edits: a photo nobody touched can stop matching. It is asked whole.
            let clocked = filter_depends_on_clock(&f, &self.catalog);
            let base = self.base.take().filter(|(of, _, _)| *of == view);
            // A small edit to the same view: the photos it touched are taken out, asked about again, and put back
            // at their place in the order. The others neither stopped matching nor moved.
            #[cfg(test)]
            let clocked = clocked || self.never_follow;
            let followed = base.as_ref().filter(|_| !whole && !clocked).and_then(|(_, revision, ids)| {
                let touched = self.catalog.touched_since(*revision).filter(|touched| touched.len() <= MAX_FOLLOWED)?;
                Some(self.catalog.follow(ids, &touched, &f, &self.sort, within.as_ref()))
            });
            match followed {
                Some(_) => self.view_followed += 1,
                None => self.view_worked_out += 1,
            }
            let mut visible = match (followed, &base, &within) {
                (Some(ids), _, _) => ids,
                (None, Some((_, _, held)), Some(within)) => {
                    let keep: std::collections::HashSet<PhotoId> = held.iter().copied().collect();
                    self.catalog.query_keeping(&f, &self.sort, &keep, within)
                }
                _ => self.catalog.query(&f, &self.sort),
            };
            // what the view shows now is what the next edit is followed from, and what it holds until it is
            // refreshed (taken before stacks are arranged, so a photo folded into a stack is held with it)
            self.base = (!whole || holds).then(|| (view, self.catalog.revision, visible.clone()));
            if visible.is_empty() && self.source == LibrarySource::LibraryFolder && !self.folder_holds_photos() {
                // the shown folder lost its last photo (deleted, moved, removed): everything, not
                // an empty grid under the name of a folder that is gone from the sidebar
                self.source = LibrarySource::All;
                self.library_folder = None;
                return self.visible();
            }
            if self.filter.semantic.is_some() || self.source == LibrarySource::Sensitive {
                // a search by description: best match first, whatever the sort (the flagged photos: most likely first)
                let order = if self.source == LibrarySource::Sensitive { &f.only } else { &self.filter.only };
                let rank: std::collections::HashMap<PhotoId, usize> = order.iter().enumerate().map(|(i, id)| (*id, i)).collect();
                visible.sort_by_key(|id| rank.get(id).copied().unwrap_or(usize::MAX));
            }
            if self.source == LibrarySource::RecentlyAdded {
                // newest import first, whatever the sort direction (the grid groups by import day);
                // a batch stays in file order (name, then id)
                let cat = &self.catalog;
                visible.sort_by(|a, b| {
                    let key = |id: &PhotoId| cat.photo(*id).map(|p| p.imported.clone()).unwrap_or_default();
                    let name = |id: &PhotoId| cat.photo(*id).map(|p| p.file_name.as_str());
                    let by_name = match (name(a), name(b)) {
                        (Some(x), Some(y)) => lightcraft_catalog::query::cmp_name(x, y),
                        _ => std::cmp::Ordering::Equal,
                    };
                    key(b).cmp(&key(a)).then(by_name).then(a.cmp(b))
                });
            }
            if self.source == LibrarySource::Missing {
                // only the photos the query kept (library photos, not Local browse records) are checked
                let (cat, avail) = (&self.catalog, &self.media.availability);
                visible.retain(|id| cmd::missing::is_missing(cat, avail, *id));
            }
            // several people and no rule: each combination of them together, most of them first (HB-939)
            self.catalog.order_by_people(&self.filter, &mut visible);
            let mut stacked = Default::default();
            if self.source != LibrarySource::RecentlyDeleted {
                // (with View ▸ Stacks off, a virtual copy's stack still shows: a copy is always with its original)
                (visible, stacked) = if self.stacks_off {
                    self.catalog.arrange_stacks_counted_if(&visible, |st| self.catalog.stack_of_copies(st))
                } else {
                    self.catalog.arrange_stacks_counted(&visible)
                };
            }
            self.visible = visible.into();
            self.visible_stacked = Arc::new(stacked);
            self.visible_gen = VISIBLE_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.visible_key = Some(key);
            self.visible_clock_minute = clocked.then(|| clock_minute(&now).to_owned());
        }
        &self.visible
    }

    /// What a [`LibrarySource::AlbumFolder`] view of `folder` shows through filter `base`: each album's photos in the
    /// sort's order, album after album, each photo once (in the first album that has it), stacks arranged within an
    /// album.
    fn album_folder_view(&self, folder: AlbumId, base: &Filter) -> AlbumFolderView {
        let mut view = AlbumFolderView::default();
        let mut seen = std::collections::HashSet::new();
        let folder_under_hidden = self.catalog.album_in_hidden(folder);
        for album in self.catalog.albums_in_folder(folder) {
            // (a hidden album in a folder that is not shows under Hidden only)
            if !folder_under_hidden && self.catalog.album_in_hidden(album) {
                continue;
            }
            let f = self.view_filter(LibrarySource::Album(album), base);
            view.clocked |= filter_depends_on_clock(&f, &self.catalog);
            let ids: Vec<PhotoId> = self.catalog.query(&f, &self.sort).into_iter().filter(|id| seen.insert(*id)).collect();
            view.photos += ids.len();
            let (ids, stacked) = if self.stacks_off {
                self.catalog.arrange_stacks_counted_if(&ids, |st| self.catalog.stack_of_copies(st))
            } else {
                self.catalog.arrange_stacks_counted(&ids)
            };
            if !ids.is_empty() {
                view.runs.push((album, view.ids.len(), ids.len()));
                view.ids.extend(ids);
                view.stacked.extend(stacked);
            }
        }
        view
    }

    /// The album headers of a [`LibrarySource::AlbumFolder`] view (`library.groups`): one per album with photos
    /// shown, keyed `album:<id>` and labelled with its name. Empty for any other source.
    pub fn album_runs(&mut self) -> Vec<lightcraft_catalog::dates::DateRun> {
        if !matches!(self.source, LibrarySource::AlbumFolder(_)) {
            return Vec::new();
        }
        let _ = self.visible();
        let (visible, stacked) = (&self.visible, &self.visible_stacked);
        self.visible_albums
            .iter()
            .map(|&(album, start, count)| lightcraft_catalog::dates::DateRun {
                key: format!("album:{}", album.0),
                label: self.catalog.album(album).map(|a| a.name.clone()).unwrap_or_default(),
                start,
                count,
                photos: visible
                    .get(start..start.saturating_add(count))
                    .unwrap_or_default()
                    .iter()
                    .map(|id| stacked.get(id).copied().unwrap_or(1))
                    .sum(),
            })
            .collect()
    }

    /// The headers of a view of several people with no rule (`library.groups`, HB-939): one per combination of them,
    /// see [`lightcraft_catalog::Catalog::people_runs`]. None when the view doesn't head them (a folder of albums heads
    /// its albums).
    pub fn people_runs(&mut self) -> Option<Vec<lightcraft_catalog::dates::DateRun>> {
        if !self.filter.people_sections() || matches!(self.source, LibrarySource::AlbumFolder(_)) {
            return None;
        }
        let _ = self.visible();
        Some(self.catalog.people_runs(&self.filter, &self.visible, &self.visible_stacked))
    }

    /// `source` as a filter over `base` (the filter bar's, or none), with the folder it shows.
    fn view_filter(&self, source: LibrarySource, base: &Filter) -> Filter {
        let mut f = source.to_filter(base, &self.catalog);
        // (the Hidden album asks for hidden photos itself, and an album under Hidden shows every photo it has; every
        // other view shows them only with Show Hidden)
        let under_hidden = matches!(source, LibrarySource::Album(a) | LibrarySource::AlbumFolder(a) if self.catalog.album_in_hidden(a));
        if under_hidden {
            f.hidden = lightcraft_catalog::HiddenMode::Include;
        } else if source != LibrarySource::Hidden {
            f.hidden = self.hidden.mode();
        }
        if source == LibrarySource::Folder {
            // no folder chosen: nothing (an empty path matches nothing)
            let b = self.browse.clone().unwrap_or_default();
            f.folder = Some(b.path);
            f.subfolders = b.subfolders;
        }
        if source == LibrarySource::LibraryFolder {
            // no folder chosen: nothing (`.` names no folder)
            f.library_folder = Some(self.library_folder.clone().unwrap_or_else(|| ".".into()));
        }
        f
    }

    /// Let go of what a held view kept: the view shows what matches now ([`Session::hold_view`]).
    pub fn refresh_view(&mut self) {
        self.base = None;
        self.visible_key = None;
    }

    /// [`Session::visible`] worked out from every photo, whatever was followed before: what following an edit
    /// has to equal.
    /// Nothing the session keeps is changed by asking: the next edit is followed from where the last one left the
    /// view, so a list followed many times over is compared, not only one followed once.
    #[cfg(test)]
    pub(crate) fn visible_in_full(&mut self) -> Vec<PhotoId> {
        let kept = (
            self.base.clone(),
            self.visible_key.clone(),
            self.visible_clock_minute.clone(),
            self.visible.clone(),
            self.visible_gen,
            self.view_followed,
            self.view_worked_out,
        );
        self.never_follow = true;
        self.visible_key = None;
        let whole = self.visible().to_vec();
        self.never_follow = false;
        (self.base, self.visible_key, self.visible_clock_minute, self.visible, self.visible_gen, self.view_followed, self.view_worked_out) = kept;
        whole
    }

    /// Whether the library still holds a photo imported from the folder a `LibraryFolder` source
    /// shows.
    fn folder_holds_photos(&self) -> bool {
        let f = Filter { library_folder: self.library_folder.clone(), ..Default::default() };
        self.library_folder.is_some() && !self.catalog.query(&f, &Sort::default()).is_empty()
    }

    /// Photos in the current source (folder, album, …) before the filter bar and search narrow
    /// them; `None` where that is not a separate number (Missing Photos).
    pub fn source_total(&mut self) -> Option<usize> {
        if self.source == LibrarySource::Missing {
            return None;
        }
        if self.filter == Filter::default() && !self.hold_view {
            // nothing narrows the source: what the view lists is all of it, and is counted already (not a view
            // that holds photos that stopped matching: those are not of the source any more)
            let _ = self.visible();
            if let Some((_, revision, ids)) = &self.base
                && *revision == self.catalog.revision
            {
                return Some(ids.len());
            }
        }
        let reads_develop = self.source_reads_develop();
        let key = (self.catalog.view_revision(reads_develop), format!("{:?}|{:?}|{:?}", self.source, self.browse, self.library_folder));
        let dragging = !reads_develop && self.interaction.is_some() && self.total.as_ref().is_some_and(|t| t.0.1 == key.1);
        let key_changed = !dragging && self.total.as_ref().map(|total| &total.0) != Some(&key);
        let cached_minute = self.total.as_ref().and_then(|total| total.2.as_deref());
        let current_now = cached_minute.map(|_| (self.clock)());
        let current_minute = current_now.as_deref().map(clock_minute);
        let clock_changed = !dragging && cached_minute.is_some_and(|cached| current_minute != Some(cached));
        if key_changed || clock_changed {
            // The source count can be requested before `visible`; bind it to the session's clock itself.
            let now = current_now.unwrap_or_else(|| (self.clock)());
            lightcraft_catalog::rules::set_now(Some(now.clone()));
            if let LibrarySource::AlbumFolder(folder) = self.source {
                // (a folder of albums: its albums' photos, each once, counted as its view lists them)
                let view = self.album_folder_view(folder, &Filter::default());
                self.total = Some((key, view.photos, view.clocked.then(|| clock_minute(&now).to_owned())));
                return self.total.as_ref().map(|t| t.1);
            }
            let mut f = self.source.to_filter(&Filter::default(), &self.catalog);
            if self.source == LibrarySource::Folder {
                let b = self.browse.clone().unwrap_or_default();
                f.folder = Some(b.path);
                f.subfolders = b.subfolders;
            }
            if self.source == LibrarySource::LibraryFolder {
                f.library_folder = Some(self.library_folder.clone().unwrap_or_else(|| ".".into()));
            }
            // (how many, not which: nothing to put in order)
            let n = self.catalog.count(&f);
            let clocked = filter_depends_on_clock(&f, &self.catalog);
            self.total = Some((key, n, clocked.then(|| clock_minute(&now).to_owned())));
        }
        self.total.as_ref().map(|t| t.1)
    }

    /// How many photos each collapsed stack's shown photo in [`Session::visible`] stands for (only
    /// those standing for two or more), as of the last time the list was computed.
    pub fn visible_stacked(&self) -> &std::collections::HashMap<PhotoId, usize> {
        &self.visible_stacked
    }

    /// How many photos [`Session::visible`] stands for: its own and the ones inside its collapsed
    /// stacks, as of the last time the list was computed.
    pub fn visible_photos(&self) -> usize {
        self.visible_stacked.values().fold(self.visible.len(), |n, k| n.saturating_add(k.saturating_sub(1)))
    }

    /// Whether what the current source holds can change with a develop edit (a smart album
    /// whose rules read develop state; see [`lightcraft_catalog::revision`]).
    fn source_reads_develop(&self) -> bool {
        match self.source {
            LibrarySource::Album(a) => self.catalog.album_reads_develop(a),
            LibrarySource::AlbumFolder(f) => self.catalog.albums_in_folder(f).into_iter().any(|a| self.catalog.album_reads_develop(a)),
            _ => false,
        }
    }

    pub fn visible_cloned(&mut self) -> Vec<PhotoId> {
        self.visible().to_vec()
    }

    /// After the source changes, the active photo follows the rule every source shares: it stays
    /// when the view shows it, else the view's first photo becomes the active (and only selected)
    /// one, or nothing when the view is empty. A view never keeps an active photo it doesn't show
    /// (issue #1447: a Local folder kept a library photo active, so Detail and the info showed a
    /// photo the grid didn't).
    pub fn keep_active_in_view(&mut self) {
        let active = self.selection.active;
        let vis = self.visible();
        if active.is_some_and(|a| vis.contains(&a)) {
            return;
        }
        let first = vis.first().copied();
        self.selection = first.map(Selection::single).unwrap_or_default();
    }

    /// The visible photos without copying them, with their generation: equal generations mean
    /// the very same list (same library, source, filter, sort), so a frontend can cache
    /// whatever it derives from the list under that number.
    pub fn visible_shared(&mut self) -> (u64, Arc<[PhotoId]>) {
        self.visible();
        (self.visible_gen, self.visible.clone())
    }

    /// Targets of photo commands: the explicit `ids` (photo ids) or `id` (a photo id) param, else [`Self::selected`].
    /// An `ids` or `id` that is there but isn't photo ids is an error, never the selection or part of the list
    /// (issue #1506): a mistyped target mustn't turn a command meant for one photo into one for every selected photo.
    pub fn targets(&self, p: &Value) -> Result<Vec<PhotoId>> {
        let invalid = |what: &str| EngineError::BadParams { cmd: String::new(), msg: format!("`{what}` must be photo ids (whole numbers)") };
        match p.get("ids") {
            None | Some(Value::Null) => {}
            Some(Value::Array(a)) => return a.iter().map(|v| v.as_u64().map(PhotoId).ok_or_else(|| invalid("ids"))).collect(),
            Some(_) => return Err(invalid("ids")),
        }
        match p.get("id") {
            None | Some(Value::Null) => Ok(self.selected()),
            Some(v) => v.as_u64().map(|id| vec![PhotoId(id)]).ok_or_else(|| invalid("id")),
        }
    }

    /// The photos commands act on when a call names none: the selection, else the active photo.
    pub fn selected(&self) -> Vec<PhotoId> {
        if self.selection.ids.is_empty() { self.selection.active.into_iter().collect() } else { self.selection.ids.clone() }
    }
}

/// Automatic versions kept per photo.
pub const AUTO_VERSIONS: usize = 20;

/// Starts rayon's global pool, where nothing has yet, with its threads named `lc-rayon-N`: a profile, and a frontend's list of its
/// threads (a native frontend's `ui.inspect {threads}`), then tell its decodes and renders apart from the system's unnamed
/// threads (card #521). Its threads run at the calling thread's quality of service ([`pool_builder`]). Its size is rayon's own
/// default; a pool already running (a server sized its own) stays as it is. Not on the web, where rayon falls back to the
/// calling thread only when it builds the pool itself.
#[cfg(not(target_arch = "wasm32"))]
pub fn name_pool_threads() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = pool_builder(lightcraft_sysmem::Qos::current()).build_global();
    });
}

/// The global pool's builder: threads named `lc-rayon-N` that run at `qos` (HB-936). A thread std starts runs at the default
/// class, below the user-initiated one a native frontend opens the engine at, so the engine thread waited on the decodes of
/// the photo on screen at a lower class (a priority inversion, [`lightcraft_sysmem::Qos`]). The size stays rayon's: every
/// core, performance and efficiency (`hw.perflevel0` and `perflevel1`'s logical CPUs), whose work stealing gives each core
/// what it takes, with no fixed share per thread (Apple Silicon CPU Optimization Guide 5.0, chapter 7).
#[cfg(not(target_arch = "wasm32"))]
fn pool_builder(qos: lightcraft_sysmem::Qos) -> rayon::ThreadPoolBuilder {
    rayon::ThreadPoolBuilder::new().thread_name(|i| format!("lc-rayon-{i}")).start_handler(move |_| {
        qos.apply();
    })
}

#[cfg(all(test, any(target_os = "macos", target_os = "ios")))]
mod pool_tests {
    // The pool's threads run at the class of the thread that starts it, not std's default (HB-936).
    #[test]
    fn the_pool_runs_at_its_starters_class() {
        let (starter, seen) = std::thread::spawn(|| {
            lightcraft_sysmem::utility_thread_priority();
            let starter = lightcraft_sysmem::Qos::current();
            let pool = super::pool_builder(starter).num_threads(3).build().unwrap();
            (starter, pool.broadcast(|_| lightcraft_sysmem::Qos::current()))
        })
        .join()
        .unwrap();
        let default = std::thread::spawn(lightcraft_sysmem::Qos::current).join().unwrap();
        assert_ne!(starter, default, "the starter left std's default class");
        assert_eq!(seen, vec![starter; 3]);
    }
}

/// The parts of `new` that differ from `old` (objects recurse; anything else is taken whole).
pub fn json_delta(old: &Value, new: &Value) -> Option<Value> {
    match (old, new) {
        (Value::Object(a), Value::Object(b)) => {
            let m: serde_json::Map<String, Value> =
                b.iter().filter_map(|(k, nv)| json_delta(a.get(k).unwrap_or(&Value::Null), nv).map(|d| (k.clone(), d))).collect();
            (!m.is_empty()).then_some(Value::Object(m))
        }
        (a, b) if a == b => None,
        (_, b) => Some(b.clone()),
    }
}

#[cfg(test)]
mod lightroom_fixture;
#[cfg(test)]
mod tests;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use tests::face_recognize as tests_face_recognize;
#[cfg(test)]
use tests::xmp as tests_xmp;
#[cfg(test)]
mod tests_auto_import;
#[cfg(test)]
mod tests_bitmap_mask;
#[cfg(test)]
mod tests_cloud_sync;
#[cfg(test)]
mod tests_colorize;
#[cfg(test)]
mod tests_crop_autoframe;
#[cfg(test)]
mod tests_describe;
#[cfg(test)]
mod tests_enhance;
#[cfg(test)]
mod tests_enhance_levels;
#[cfg(test)]
mod tests_expand;
#[cfg(test)]
mod tests_external_edit;
#[cfg(test)]
mod tests_flash;
#[cfg(test)]
mod tests_hdr_sources;
#[cfg(test)]
mod tests_hidden;
#[cfg(test)]
mod tests_hidden_albums;
#[cfg(test)]
mod tests_icloud;
#[cfg(test)]
mod tests_invalidation;
#[cfg(test)]
mod tests_lensblur;
#[cfg(test)]
mod tests_live_companion;
#[cfg(test)]
mod tests_live_photo;
#[cfg(test)]
mod tests_map;
#[cfg(test)]
mod tests_mask_feel;
#[cfg(test)]
mod tests_models;
#[cfg(test)]
mod tests_negative;
#[cfg(test)]
mod tests_olympus;
#[cfg(test)]
mod tests_pack;
#[cfg(test)]
mod tests_panasonic;
#[cfg(test)]
mod tests_path;
#[cfg(test)]
mod tests_photo_library;
#[cfg(test)]
mod tests_relight;
#[cfg(test)]
mod tests_rolls;
#[cfg(test)]
mod tests_sliders;
#[cfg(test)]
mod tests_sliders_raw;
#[cfg(test)]
mod tests_sliders_store;
#[cfg(test)]
mod tests_slow_steps;
#[cfg(test)]
mod tests_tracks;
#[cfg(test)]
mod tests_trips;
#[cfg(test)]
mod tests_upright;
#[cfg(test)]
mod tests_video;

/// The turn or flip that takes orientation `from` to `to` (`None` when they are the same): what the
/// masks, on the oriented photo, must follow ([`lightcraft_pipeline::mask_space::turn`]).
pub(crate) fn orientation_change(from: lightcraft_geom::Orientation, to: lightcraft_geom::Orientation) -> Option<lightcraft_geom::Orientation> {
    use lightcraft_geom::Orientation;
    if from == to {
        return None;
    }
    let inv = from.inverse();
    let probes = [(0.2, 0.3), (0.7, 0.1), (0.4, 0.9)];
    let close = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9;
    (0..8u8).map(|k| Orientation::from_parts(k >= 4, k % 4)).find(|t| {
        probes.iter().all(|&(x, y)| {
            let (rx, ry) = inv.map(x, y, 1.0, 1.0);
            let (tx, ty) = from.map(rx, ry, 1.0, 1.0);
            close(t.map(tx, ty, 1.0, 1.0), to.map(rx, ry, 1.0, 1.0))
        })
    })
}
