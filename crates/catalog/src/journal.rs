//! Crash-safe catalog persistence: an append-only op log plus periodic snapshots.
//!
//! Files (in a [`Store`]):
//! - `catalog.snap` — `{"format":"lightcraft-catalog","version":V,"seq":N,"defaults":{…},"catalog":{…}}`,
//!   the state after op `N` in catalog format `V` ([`VERSION`]); replaced atomically (temp + fsync +
//!   rename). `defaults` (from v13) are the develop defaults the photos' settings are written against
//!   ([`crate::compact`]); a snapshot without them holds every settings object whole.
//! - `catalog.log` — JSON lines, one per op applied after the snapshot:
//!   `{"seq":N,"crc":C,"op":{…}}` where `C` is the CRC-32 of the op's JSON text. Appends are
//!   fsynced before [`Journal::append`] returns, except natively: [`crate::FsStore`] hands them to
//!   a thread of its own that writes and syncs them in order right after (so a flag never waits
//!   for the drive), holds and retries whatever fails ([`Journal::unwritten`]) and refuses later
//!   appends meanwhile, so the log never has a gap and nothing handed over is dropped.
//!
//! Loading = snapshot + replay of the records with `seq > snapshot seq`. Recovery rules:
//! - a **torn final record** (crash mid-append: truncated line or bad CRC at the end) is dropped
//!   and the file is cut back to the last good record, so later appends start on a clean line;
//! - a **failed append** (disk full, a dropped network share) may leave part of its batch in the
//!   file: [`Journal::append`] cuts the log back to the last whole record before returning the
//!   error (or, if that fails too, before the next append), so the retry — the same ops with the
//!   same `seq`s — starts on a clean line. Logs written by builds without that cut-back hold the
//!   fragment glued to the first retried record on one line; the loader recognises the whole,
//!   CRC-valid record at the end of such a line and skips only the fragment;
//! - records already covered by the snapshot (crash between writing the snapshot and resetting
//!   the log) are skipped;
//! - a bad record **followed by good ones** is real damage: replay stops there, the log is kept
//!   as `catalog.log.damaged-<seq>`, and a fresh snapshot is written so the library stays usable.
//!
//! Segmentation grids are shared within a snapshot (issue #2154): each distinct grid is written
//! once into `Catalog.grids` and the masks of the photo's develop settings, versions, history
//! steps and import look refer to it by index, so an unchanged mask no longer repeats with every
//! history step. The table lives only in the snapshot file; log records keep the full grids
//! inline.
//!
//! **Background compaction** ([`Journal::snapshot_in_background`], when the store offers a
//! [`Store::background_writer`]): a worker thread writes the snapshot of a copy of the catalog at
//! op `N` while appends go on (durably, as always) to the same log. Once the snapshot is durable,
//! [`Journal::poll`] atomically replaces the log with the records appended since the snapshot
//! started (`seq > N`, kept in memory). Every crash point is covered by the rules above:
//! - before the rename of `catalog.snap`: the old snapshot + the whole log (nothing was removed);
//! - between the rename and the log rewrite: the new snapshot + the whole log, whose records
//!   `<= N` are skipped as stale;
//! - after the log rewrite: the new snapshot + exactly the records `> N`.
//!
//! At most one snapshot is in flight; a synchronous [`Journal::snapshot`] and dropping the journal
//! first wait for it, so an older snapshot can never replace a newer one.
//!
//! # Format versions
//!
//! The snapshot's `version` is the catalog format, and it covers the log beside it: the log has
//! no header of its own, and is appended to under a snapshot of this build's format. (Except
//! for a library left in an older format because its files could not be kept or its upgrade
//! written: it goes on as it is, and its log gets this build's ops until a snapshot upgrades it.)
//!
//! | Version | Written by | Adds |
//! |---|---|---|
//! | (none) | early builds: a log without a snapshot | |
//! | 1 | up to v0.2.0 | |
//! | 2 | after v0.2.0 | `Op::SetBrowsed`, `Catalog.browsed`, `Photo.local_baseline` |
//! | 3 | albums by hand | `Op::SetAlbumOrder`, `Album.order` |
//! | 4 | Reload reads lens data | `Op::SetEmbeddedLens` |
//! | 5 | the keyword list | `Op::SetKeyword`, `Catalog.keyword_list` |
//! | 6 | folder labels | `Op::SetFolderRecord`, `Catalog.folder_records` |
//! | 7 | Kelvin white balance for raws whose camera has matrices (#730) | `Op::SetAsShotWb`, `WhiteBalance.scale` |
//! | 8 | History cursor: Go to History Step adds no step | `Op::SetHistoryCursor`, `Photo.history_cursor` |
//! | 9 | preview-only recheck (#662, upstream) | `Photo.preview_checked`, `Op::SetContent.preview_checked` |
//! | 10 | library folders on the sync server (this fork) | `Op::SetServerPath`, `Photo.server_path`. This fork wrote `SetServerPath` as format 3, then 8, then 9, before upstream's own format 9 made it 10; those libraries still open and are upgraded, as every op in them is known |
//! | 11 | the Hidden album (this fork) | `Op::SetHidden`, `Photo.hidden` |
//! | 12 | video clips: trim and poster frame (this fork) | `DevelopSettings.video` |
//! | 13 | compact snapshots (this fork) | `catalog.snap`'s `defaults`; a photo's settings as what differs from them, or `[{…}]` whole ([`crate::compact`]) |
//! | 14 | Keep Originals Where They Are (this fork) | `Photo.origin` |
//! | 15 | upstream's formats 10 to 13, merged into this fork: masks stay on the photo under lens corrections, Upright and Transform; lens database profiles named in the Optics panel; history steps and versions share segmentation grids in the snapshot (#2154); upstream's Lens Blur fields | `Mask.on_photo`, `EmbeddedLens.source`, `Catalog.grids` / `SegMask.grid`, `LensBlur`'s `focus_mask` / `transition` / `shape` / `area`, `Mask.adjust.lens_blur`. Upstream's own files of formats 10 to 13 open too: every field they add is `#[serde(default)]` |
//! | 16 | compositing (this fork, card #446): text layers and layers behind the photo's subject | `ExposureLayer.text`, `ExposureLayer.behind` (an older build would drop them, and its next edit of the photo would sync the layer back without them) |
//! | 17 | compositing tools (this fork, card #446): shape and drawing layers | `ExposureLayer.shape`, `ExposureLayer.drawing` (as v16: an older build would turn them into empty photo layers and sync that back) |
//! | 18 | type options (this fork, card #446): a text layer's font family, weight, italic, underline, strikethrough, alignment and spacing | `LayerText.family`, `weight`, `italic`, `underline`, `strike`, `align`, `tracking`, `leading` (an older build would drop them and sync the words back plain) |
//! | 19 | layer styles (this fork): a layer's border, shadow, rounded corners and effect | `ExposureLayer.style` (an older build would drop it and sync the layer back plain) |
//! | 20 | layer subjects and names (this fork): what covers a layer behind the subject (the people, or objects chosen with taps) and a layer's own name | `ExposureLayer.subject`, `ExposureLayer.name` (an older build would drop them and sync the layer back behind the whole subject, unnamed) |
//! | 21 | layer groups (this fork): a group's header and the layers in it | `ExposureLayer.group`, `ExposureLayer.parent` (an older build would draw a header as a photo that is gone and sync the layers back in no group) |
//! | 22 | hidden albums and albums left out of All Photos (this fork) | `Op::SetAlbumHidden`, `Op::SetAlbumLeftOut`, `Album.hidden`, `Album.left_out` (an older build would show a hidden album's photos everywhere) |
//! | 23 | a double exposure layer's own edits (this fork, card #452) | `ExposureLayer.edits` (an older build would drop them and sync the layer back following its photo's edits) |
//! | 24 | stand-ins in the catalog (this fork, card #573): the file a photo developed through a stand-in DNG was developed from | `Op::SetStandIn`, `Photo.stand_in_for` (it was the engine's `stand-ins.json`; an older build would drop it and show the photo in the library's Derived folder). Device-local, never synced: `SYNC_VERSION` stays 23 |
//! | 28 | upstream's formats 14 and 15, merged into this fork (numbered above upstream's 27; 25 to 27 name none here): bursts arranged by hand in Assisted Culling; the denoiser chosen per photo | `Analysis.rank`, `DevelopSettings.enhance.denoise_model` (an older build would drop them) |
//!
//! Rules:
//! - **Bump [`VERSION`]** (and add a row above) in the change that adds an [`Op`] variant or a
//!   serialized field to the catalog, a photo, an album, a stack or develop settings that an older
//!   build would misread or silently drop. New fields must deserialize from older data
//!   (`#[serde(default)]`), so newer builds keep reading every older format.
//! - **Raise [`SYNC_VERSION`] with it** when the change is an op or a field (what devices and the server send each
//!   other), not when it is only how a file is written (v13).
//! - **Opening an older format upgrades it**: right after loading, [`Journal::open`] writes a
//!   snapshot in this build's format (also for a new library), before anything is appended — so a
//!   library is never a mix, and older builds refuse it from then on instead of reading part of it.
//!   (Except where the upgrade can't be written or its files can't be kept: see the next rule.)
//!   [`LoadReport::upgraded_from`] says when the upgrade happened at open.
//! - **An upgrade keeps what it replaces**: older builds can't read the upgraded library, so the
//!   files it was are first kept beside it as `catalog.snap.v<format>-<seq>` and
//!   `catalog.log.v<format>-<seq>` (`seq`: the last change they hold), byte for byte
//!   ([`LoadReport::kept`]; a damaged log is kept under its own name instead, as it always was).
//!   A file already there under one of the names above is never replaced or removed (a library
//!   restored from an older backup can reach the same format and change as a set kept before):
//!   other bytes make both names end `-2` (then `-3`, … up to 100 sets, then the upgrade is
//!   refused), the same bytes are the copy already. Put back under
//!   their own names, they are the library as the older build left it (what a later snapshot
//!   keeps is the library as it was at open: a torn tail already cut, and what a session of this
//!   build appended while it stayed in its old format, which an older build may refuse). They stay unless the
//!   library on disk is known to be in its old format still: an upgrade at open that did not
//!   happen leaves none of the copies it wrote (one that was there before stays), and one that was written keeps its copy whatever fails after it.
//!   Nothing removes them afterwards: they are the user's to delete. (Not where the store says
//!   there is no going back, [`Store::keeps_replaced_formats`].) A library left in its old format
//!   at open (its files couldn't be kept, or the upgrade couldn't be written) is upgraded by a
//!   later snapshot (compaction, or closing), which first keeps the files as they were at open
//!   (the snapshot, and the log up to where it ended then) and is not written when it can't. Those
//!   files stay even if that snapshot then fails and the library is still in its old format.
//!   Until the new snapshot is written, ops carrying a denoiser pin use a journal tag older
//!   builds refuse. Otherwise they would accept the op and silently drop the new field.
//! - **A newer format is refused, untouched**: a snapshot whose `version` is above [`VERSION`],
//!   or a log record whose CRC matches (so it is exactly what was written) but whose op doesn't
//!   parse, fails [`Journal::open`] with [`CatalogError::Newer`] before any file is modified — it
//!   is never mistaken for a torn tail or damage. (Builds up to v0.2.0 refuse a v2 snapshot with
//!   "unsupported format".)

use std::borrow::Cow;
use std::collections::HashMap;

use crate::store::Store;
use crate::{Catalog, CatalogError, Op, Result};

pub const SNAPSHOT: &str = "catalog.snap";
pub const LOG: &str = "catalog.log";
const FORMAT: &str = "lightcraft-catalog";
/// The catalog format this build writes (and the newest it reads). See the module docs →
/// *Format versions*; bump it whenever an [`Op`] variant or a serialized field is added.
pub const VERSION: u32 = 28;

/// The newest catalog format a sync peer must understand: what a server says it keeps (`format` of
/// [`crate::sync::proto::Ops`]), which a device compares with its own before it sends changes. It moves with [`VERSION`]
/// for a new op or field, which go over the sync protocol, and not for a change to how a file is written: v13 only
/// changed `catalog.snap`, so it stayed 12 (a server saying 13 would have made every device of v12 stop sending);
/// v14's `Photo.origin` goes over the protocol, so it is 14; v15's mask, lens and Lens Blur fields do too, so it is
/// 15 (its shared grid table is only in `catalog.snap`); v16's text and behind-the-subject layers do too, v17's shape and drawing layers, v18's type options, v19's layer styles, v20's layer subjects and names and v21's layer groups, so it is 21; v22's hidden and left-out albums
/// too, so it is 22; v23's layer edits too, so it is 23. v24's stand-ins are this device's (a path, like a photo's file), never
/// sent: it stayed 23. v28 brings upstream's `Analysis.rank` and `Enhance.denoise_model`, which go over the protocol: 28.
pub const SYNC_VERSION: u32 = 28;

/// How far into `catalog.snap` its header may reach: `"catalog":` comes after the develop defaults (a few KB).
pub(crate) const HEADER_BYTES: usize = 64 << 10;

/// [`Journal::records_since`] finds its place in the log through an index with one entry per this
/// many records.
const INDEX_STEP: u64 = 256;
/// How much of the log [`Journal::records_since`] reads at a time.
const PULL_WINDOW: usize = 4 << 20;
/// A log line longer than this is not read (a record is a few KiB at most).
const PULL_WINDOW_MAX: usize = 256 << 20;

/// When [`Journal::wants_snapshot`] says it's time to compact the log.
#[derive(Clone, Copy, Debug)]
pub struct SnapshotPolicy {
    pub max_records: u64,
    pub max_bytes: u64,
}

impl Default for SnapshotPolicy {
    fn default() -> Self {
        SnapshotPolicy { max_records: 2000, max_bytes: 16 << 20 }
    }
}

/// How much an upgrade to this build's format is needed (see [`Journal::upgrade`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Upgrade {
    /// The library may go on as it is if it can't be upgraded now.
    May,
    /// The library can't be used as it is: its damaged log would be appended to after the damage,
    /// so the snapshot must also have replaced that log.
    Repair,
}

/// The files kept for one upgrade (see [`Journal::keep_replaced`]).
#[derive(Default)]
struct Kept {
    /// All of them: the snapshot, then the log.
    names: Vec<String>,
    /// Those this attempt wrote. The others were there already, byte for byte the same.
    created: Vec<String>,
}

/// How many sets of kept files with the same format and change can stand side by side before a
/// further one is refused (an upgrade that can't keep its files is not done).
const MAX_KEPT_COPIES: u32 = 100;

/// What happened while loading.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoadReport {
    /// `seq` of the snapshot that was loaded (0 = none).
    pub snapshot_seq: u64,
    /// Log records applied on top of the snapshot.
    pub replayed: usize,
    /// Records skipped because the snapshot already contained them.
    pub stale: usize,
    /// Records whose op failed to apply (should never happen; reported, not fatal).
    pub failed: usize,
    /// Bytes of a torn final record that were dropped.
    pub torn_bytes: u64,
    /// Partial records left mid-log by a failed append that was retried (written by builds that
    /// didn't cut the log back after a failed write): skipped, the retried records were replayed.
    pub torn_fragments: usize,
    /// The damaged log was preserved under this name.
    pub damaged: Option<String>,
    /// No catalog files existed (a new library).
    pub created: bool,
    /// The library was in an older catalog format (`0` = before format versions: a log without a
    /// snapshot) and was rewritten in this version's format ([`VERSION`]).
    pub upgraded_from: Option<u32>,
    /// What [`Catalog::repair`] changed in a damaged snapshot (empty for a sound one).
    pub repaired: Vec<String>,
    /// The files that upgrade replaced, kept beside the library under these names (the snapshot,
    /// then the log; a file there was none of has no copy).
    pub kept: Vec<String>,
    /// The store keeps the files an upgrade replaces ([`Store::keeps_replaced_formats`]): a
    /// store that doesn't (the browser's) has no copy of the library as it was, whatever else it
    /// set aside (a damaged log).
    pub kept_files: bool,
}

/// Where persistence time goes (reported by `library.info` → `persistence`; printed to stderr
/// per write under `LIGHTCRAFT_PROFILE`). Times are wall-clock milliseconds on the calling
/// thread, i.e. how long the caller (the UI thread, for the app) was blocked.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistStats {
    /// [`Journal::append`] calls that wrote something.
    pub appends: u64,
    /// Encode + write + `sync_data` of the last / slowest append.
    pub last_append_ms: f64,
    pub max_append_ms: f64,
    /// Snapshots written (compactions, plus the ones on close / repair).
    pub snapshots: u64,
    /// The last snapshot, by stage.
    pub last_snapshot: SnapshotTiming,
    /// Total time of the slowest snapshot.
    pub max_snapshot_ms: f64,
    /// Longest time a snapshot blocked the caller (for background snapshots: copying the catalog
    /// and starting the worker, plus rewriting the log when it is done).
    pub max_blocking_ms: f64,
    /// A background snapshot is being written.
    pub snapshot_running: bool,
    /// Background snapshots that failed (the log was kept whole; retried later).
    pub failed_snapshots: u64,
}

/// One snapshot (compaction), by stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotTiming {
    /// Serialising the catalog to JSON, streamed into the temp file (buffered writes included).
    pub serialize_ms: f64,
    /// Flushing, `sync_all` and the atomic rename of `catalog.snap`.
    pub write_sync_ms: f64,
    /// Resetting `catalog.log` (an atomic rewrite to empty, or to the records appended while a
    /// background snapshot ran; fsynced).
    pub reset_ms: f64,
    /// Start to finish (for a background snapshot: until [`Journal::poll`] saw it done).
    pub total_ms: f64,
    /// How long the caller was blocked (equal to `total_ms` unless `background`).
    pub blocking_ms: f64,
    /// Written by a worker thread.
    pub background: bool,
    /// Size of `catalog.snap`.
    pub bytes: u64,
    /// Log records the snapshot compacted.
    pub records: u64,
}

/// `LIGHTCRAFT_PROFILE` is set: print persistence timings to stderr.
fn profiling() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LIGHTCRAFT_PROFILE").is_some())
}

fn ms_since(t: web_time::Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

pub struct Journal {
    store: Box<dyn Store>,
    /// `seq` of the last durable op.
    seq: u64,
    snapshot_seq: u64,
    /// The snapshot in the store is still in an older format (`Some(format)`): the library was
    /// not upgraded at open, because its files could not be kept or the upgrade could not be
    /// written. A later snapshot (a compaction, or closing) writes the upgrade then,
    /// and keeps the files first ([`Journal::keep_before_upgrade`]).
    behind: Option<u32>,
    /// What the library was at open while `behind` is set: the `seq` its files held and the
    /// length of its log. Appends only add to the log after that, so the first `log_len` bytes
    /// and the snapshot are the library as this session opened it, whatever is appended
    /// meanwhile (an earlier session of this build may have appended already, while the library
    /// stayed in its old format: that is in them, and an older build may refuse it).
    behind_at: (u64, u64),
    /// The files [`Journal::keep_before_upgrade`] kept for a snapshot that is not written yet,
    /// and, once that snapshot is, the names for [`Journal::take_kept`].
    kept_pending: Option<Vec<String>>,
    kept_written: Vec<String>,
    log_records: u64,
    log_bytes: u64,
    pub policy: SnapshotPolicy,
    stats: PersistStats,
    /// The background snapshot in flight.
    pending: Option<Pending>,
    /// After a failed background snapshot: don't retry before the log has this many records.
    retry_at_records: u64,
    /// A failed append may have left part of its records after `log_bytes`, and cutting them off
    /// failed too: the next append cuts the log back to `log_bytes` first.
    tail_dirty: bool,
    /// Every op after this one is in the log ([`Journal::records_since`] can serve it). At most
    /// `snapshot_seq`: [`Journal::snapshot_keeping`] leaves the end of the log in place.
    floor: u64,
    /// `(seq, byte offset)` of every [`INDEX_STEP`]th record of the log, oldest first.
    index: Vec<(u64, u64)>,
    /// How much of the log one read takes (tests make it small).
    pull_window: usize,
    /// The [`Catalog::revision`] of the catalog the last snapshot was written from, or of the one loaded at open
    /// (`None`: unknown, or the catalog loaded differs from the files: repaired at open, or `catalog.snap` is in an
    /// older format). Revisions count every applied op and a catalog replaced wholesale gets a newer one, so a
    /// catalog still at this revision, with no op logged after the snapshot ([`Journal::holds`]), is what the
    /// snapshot holds, whatever path changed it.
    saved_revision: Option<u64>,
    /// An append failed (natively that can be the store's own log thread failing to write records
    /// handed over before, which it holds and retries): the next chance writes a snapshot, a fresh
    /// file holding everything, in case only the log's file is broken.
    snapshot_due: bool,
}

/// A background snapshot in flight.
struct Pending {
    /// The snapshot holds the state after this op.
    seq: u64,
    /// The revision of the catalog it was copied from.
    revision: u64,
    /// Log bytes / records appended since it started (all `> seq`): the log once it's done.
    tail: Vec<u8>,
    tail_records: u64,
    /// Log records it compacts.
    records: u64,
    started: web_time::Instant,
    /// Time the caller spent starting it.
    start_ms: f64,
    worker: std::thread::JoinHandle<std::io::Result<SnapshotTiming>>,
}

fn io(e: std::io::Error) -> CatalogError {
    CatalogError::Io(e.to_string())
}

/// One log line (without the newline) for op number `seq`.
pub fn encode_record(seq: u64, op: &Op) -> String {
    record(seq, serde_json::to_string(op).unwrap_or_default())
}

fn record(seq: u64, body: String) -> String {
    let crc = crc32fast::hash(body.as_bytes());
    format!("{{\"seq\":{seq},\"crc\":{crc},\"op\":{body}}}")
}

/// A log-only tag for an edit whose snapshot does not yet protect its denoiser pin.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum ProtectedOp<T> {
    PinnedDenoise { change: T },
}

fn has_denoiser_pin(op: &Op) -> bool {
    match op {
        Op::AddPhoto { photo } => photo.settings_holders().any(|s| s.enhance.denoise_model.is_some()),
        Op::SetDevelop { settings, .. } => settings.enhance.denoise_model.is_some(),
        Op::SetVersions { versions, .. } => versions.iter().any(|v| v.settings.enhance.denoise_model.is_some()),
        Op::SetHistory { history, .. } => history.iter().any(|h| h.settings.enhance.denoise_model.is_some()),
        Op::PushHistory { step, .. } => step.settings.enhance.denoise_model.is_some(),
        Op::Batch { ops } => ops.iter().any(has_denoiser_pin),
        _ => false,
    }
}

/// Parse one log line (without the newline). `None` if it's malformed, the CRC doesn't match, or
/// the op is one this version doesn't know (see [`Journal::open`]).
pub fn decode_record(line: &str) -> Option<(u64, Op)> {
    match decode_line(line) {
        Line::Record(seq, op) => Some((seq, op)),
        Line::Newer(_) | Line::Bad => None,
    }
}

/// One log line, decoded.
enum Line {
    Record(u64, Op),
    /// The CRC matches — the line is exactly what was written — but the op doesn't parse: it
    /// was written by a newer LightCraft (an op or field this version doesn't know), not damaged.
    Newer(u64),
    /// Malformed or a CRC mismatch: torn or damaged.
    Bad,
}

fn decode_line(line: &str) -> Line {
    let parts = || {
        let rest = line.strip_prefix("{\"seq\":")?;
        let (seq, rest) = rest.split_once(",\"crc\":")?;
        let (crc, rest) = rest.split_once(",\"op\":")?;
        let body = rest.strip_suffix('}')?;
        Some((seq.parse::<u64>().ok()?, crc.parse::<u32>().ok()?, body))
    };
    let Some((seq, crc, body)) = parts() else { return Line::Bad };
    if crc32fast::hash(body.as_bytes()) != crc {
        return Line::Bad;
    }
    match serde_json::from_str(body).or_else(|_| serde_json::from_str(body).map(|ProtectedOp::PinnedDenoise { change }| change)) {
        Ok(op) => Line::Record(seq, op),
        Err(_) => Line::Newer(seq),
    }
}

/// The error for a library written by a newer LightCraft.
fn newer(what: String) -> CatalogError {
    CatalogError::Newer(format!("{what}; this version reads catalog format v{VERSION} and older"))
}

#[cfg(test)]
thread_local! {
    /// Start markers that `resync` decoded on this thread (test builds only; see the cost test).
    pub(crate) static RESYNC_CANDIDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Total bytes of candidate suffixes `resync` may decode per damaged line: every attempt reads
/// the rest of the line, so trying every candidate of a crafted line would make
/// [`Journal::open`] quadratic in the line length (CWE-407). The budget is far above any
/// fragment-plus-retry a failed append can leave, but caps the stall; past it the line reads as
/// damage, which is handled safely.
pub(crate) const MAX_SCAN: usize = 64 << 20;

/// A line that doesn't decode but ends with a whole record: a fragment of a failed append followed
/// by the record that retried it (the retry re-encodes the same ops with the same `seq`s). Returns
/// the fragment's length and the record, if that record continues the log (`seq <= last + 1`).
/// The record's CRC must match, so damage is never mistaken for it.
fn resync(line: &[u8], last: u64) -> Option<(usize, (u64, Op))> {
    const START: &[u8] = b"{\"seq\":";
    // The retry record starts with the `{"seq":` marker, but that marker can also occur inside
    // the op body (a smart-album rule value such as `{"seq":1}`); then the last occurrence is
    // nested, not the record start, and decoding it rejects a valid retry. Scan every marker
    // once, left to right, then try them from the end. A candidate must match the record header
    // shape — `{"seq":<digits>,"crc":<digits>,"op":`, what `encode_record` writes — so a marker
    // nested inside the op body (followed by `}` or `,`) or plain junk never reaches
    // `decode_record`; only a real record start does. This imposes no fixed limit on how many
    // nested markers a valid record may contain. Each attempt then decodes the rest of the line,
    // so the scan budget bounds the total when a hostile line still holds many header-shaped
    // markers, keeping the work near-linear instead of quadratic. The fragment that precedes the
    // record stays to its left (`i > 0`).
    let digits = |b: &[u8]| b.iter().take_while(|x| x.is_ascii_digit()).count();
    let mut candidates: Vec<usize> = Vec::new();
    let mut from = 0;
    while let Some(i) = line[from..].windows(START.len()).position(|w| w == START) {
        let pos = from + i;
        let Some(after) = line.get(pos + START.len()..) else { break };
        let seq_digits = digits(after);
        let crc_field = after.get(seq_digits..).and_then(|rest| rest.strip_prefix(b",\"crc\":"));
        let crc_digits = crc_field.map(digits).unwrap_or(0);
        let op_field = crc_field.and_then(|rest| rest.get(crc_digits..)).and_then(|rest| rest.strip_prefix(b",\"op\":"));
        if seq_digits > 0 && crc_digits > 0 && op_field.is_some() {
            candidates.push(pos);
        }
        from = pos + START.len();
    }
    let mut scanned = 0usize;
    for &i in candidates.iter().rev() {
        if i == 0 {
            break; // the record must follow a fragment
        }
        let Some(suffix) = line.get(i..) else { continue };
        scanned = match scanned.checked_add(suffix.len()) {
            Some(total) if total <= MAX_SCAN => total,
            _ => break, // the budget is spent: stop trying further candidates
        };
        let Ok(text) = std::str::from_utf8(suffix) else { continue };
        #[cfg(test)]
        RESYNC_CANDIDATES.with(|c| c.set(c.get() + 1));
        if let Some((seq, op)) = decode_record(text.trim_end_matches('\u{0D}'))
            && seq <= last.saturating_add(1)
        {
            return Some((i, (seq, op)));
        }
    }
    None
}

/// `seq` of a log line, without checking the rest of it.
fn line_seq(line: &str) -> Option<u64> {
    line.strip_prefix("{\"seq\":")?.split_once(',')?.0.parse().ok()
}

/// What [`Journal`] remembers of a log's contents, from reading the log once (no JSON parsing):
/// its index ([`INDEX_STEP`]), and the `seq` of the first record of its last run of consecutive
/// records (the oldest op the log can serve is the one after it).
fn index_log(log: &[u8]) -> (Vec<(u64, u64)>, Option<u64>) {
    let (mut index, mut first, mut prev, mut records, mut at) = (Vec::new(), None, 0u64, 0u64, 0u64);
    for line in log.split(|b| *b == b'\n') {
        let start = at;
        at = at.saturating_add(line.len() as u64 + 1);
        let Some(seq) = std::str::from_utf8(line).ok().and_then(line_seq) else { continue };
        if records.is_multiple_of(INDEX_STEP) {
            index.push((seq, start));
        }
        records += 1;
        if first.is_none() || seq > prev.saturating_add(1) {
            first = Some(seq);
        }
        prev = prev.max(seq);
    }
    (index, first)
}

/// Write `catalog.snap` for the state after op `seq`, streaming the JSON into the store (no
/// whole-file string). The bytes are exactly
/// `{"format":"lightcraft-catalog","version":V,"seq":N,"defaults":<develop defaults>,"catalog":<the catalog>}\n`,
/// the catalog's photos' settings written as what differs from the defaults ([`crate::compact`]). Each distinct
/// segmentation grid of the photos' settings holders (see `Photo::settings_holders`) is written once
/// (`Catalog.grids`), with the masks referring to it by index, so an unchanged mask does not repeat with every
/// history step (issue #2154). Fills in the serialise / write+sync times and the size.
fn write_snapshot(store: &mut dyn Store, seq: u64, catalog: &Catalog) -> std::io::Result<SnapshotTiming> {
    write_snapshot_as(store, SNAPSHOT, seq, Cow::Borrowed(catalog))
}

/// The same write, taking the catalog by value: the background path hands over the copy it
/// already made, so a snapshot in flight holds one catalog, not two ([`Catalog::clone`] copies
/// the photo pointers and the small tables, and the derived indexes start empty: real work on a
/// large library).
fn write_snapshot_owned(store: &mut dyn Store, seq: u64, snapshot: Catalog) -> std::io::Result<SnapshotTiming> {
    write_snapshot_as(store, SNAPSHOT, seq, Cow::Owned(snapshot))
}

/// A copy of `catalog` in the format of `catalog.snap`, kept under `name` (the sync's safety copy of
/// a library it replaces): put in an empty folder as `catalog.snap`, it opens as a library again.
/// Returns its size in bytes.
pub fn write_backup(store: &mut dyn Store, name: &str, catalog: &Catalog) -> std::io::Result<u64> {
    write_snapshot_as(store, name, 0, Cow::Borrowed(catalog)).map(|t| t.bytes)
}

/// The distinct segmentation grids of `catalog`'s photos' settings holders, in first-appearance order, and each
/// one's position: the snapshot's shared table (issue #2154).
fn shared_grids(catalog: &Catalog) -> (Vec<std::sync::Arc<str>>, HashMap<String, u32>) {
    let mut pool: Vec<std::sync::Arc<str>> = Vec::new();
    let mut index: HashMap<String, u32> = HashMap::new();
    let mut see = |s: &lightcraft_develop::DevelopSettings| {
        s.visit_seg_masks(&mut |m| {
            // borrowed lookup: a grid every history step shares is not cloned just to
            // find it already indexed (only a new grid is copied, into pool and table)
            if !m.data.is_empty() && !index.contains_key(&*m.data) {
                index.insert(m.data.to_string(), u32::try_from(pool.len()).unwrap_or(u32::MAX));
                pool.push(m.data.clone());
            }
        });
    };
    for p in catalog.photos.values() {
        for settings in p.settings_holders() {
            see(settings);
        }
    }
    (pool, index)
}

fn write_snapshot_as(store: &mut dyn Store, name: &str, seq: u64, catalog: Cow<'_, Catalog>) -> std::io::Result<SnapshotTiming> {
    // The shared grids. The table is a serialization detail: only the copy written holds it (log records,
    // presets and XMP keep their grids inline), and a library without masks is written as it is, not copied.
    let (pool, mut index) = shared_grids(&catalog);
    let snapshot = if pool.is_empty() {
        catalog
    } else {
        let mut owned = catalog.into_owned();
        owned.grids = pool;
        Cow::Owned(owned)
    };
    let t0 = web_time::Instant::now();
    let mut serialize_ms = 0.0;
    let bytes = store.write_atomic_with(name, &mut |w| {
        use std::io::Write;
        let t = web_time::Instant::now();
        // serde_json emits many tiny writes: buffer them in a concrete writer (inlined), so only
        // 1 MiB chunks go through the store's `dyn Write`
        let mut b = std::io::BufWriter::with_capacity(1 << 20, w);
        let compact = crate::compact::Writing::enter();
        write!(b, "{{\"format\":\"{FORMAT}\",\"version\":{VERSION},\"seq\":{seq},")?;
        if let Some(defaults) = compact.defaults() {
            b.write_all(b"\"defaults\":")?;
            serde_json::to_writer(&mut b, defaults).map_err(std::io::Error::other)?;
            b.write_all(b",")?;
        }
        b.write_all(b"\"catalog\":")?;
        match lightcraft_develop::with_grid_interner(std::mem::take(&mut index), || serde_json::to_writer(&mut b, &*snapshot)) {
            // no interner can be active here (snapshot writes don't nest), so `None` is a bug:
            // fail the write rather than store a truncated or reference-less snapshot
            Some(Ok(())) => {}
            Some(Err(e)) => return Err(std::io::Error::other(e)),
            None => return Err(std::io::Error::other("nested grid interner while writing a snapshot")),
        }
        drop(compact);
        b.write_all(b"}\n")?;
        b.flush()?;
        serialize_ms = ms_since(t);
        Ok(())
    })?;
    Ok(SnapshotTiming { serialize_ms, write_sync_ms: (ms_since(t0) - serialize_ms).max(0.0), bytes, ..Default::default() })
}

/// The highest `seq` a snapshot may hold; beyond it the counter is treated as corrupt, far from overflow.
const MAX_SEQ: u64 = u64::MAX / 2;

/// Just the identification of `catalog.snap` (read before the catalog itself).
#[derive(serde::Deserialize)]
struct SnapHeader {
    format: String,
    version: u32,
    /// The develop defaults a v13 snapshot's settings are diffs against ([`crate::compact`]).
    #[serde(default)]
    defaults: Option<serde_json::Value>,
}

impl SnapHeader {
    /// The reader of the photos' settings this header calls for.
    fn reader(&self) -> std::result::Result<Option<std::sync::Arc<crate::compact::Reader>>, serde_json::Error> {
        self.defaults.clone().map(|d| crate::compact::Reader::new(d).map(std::sync::Arc::new)).transpose()
    }
}

/// Read [`SnapHeader`] without parsing the catalog: both writers put `{"format":…,"version":…,"seq":…,` (and the
/// `"defaults":{…},` of v13) before `"catalog":`, so the bytes before it (closed with a `}`) are the header. A file laid out any other way (or
/// damaged there) is parsed whole, as before, so the answer is the same either way (a full parse of a big
/// library took a quarter of its open).
fn snap_header(bytes: &[u8]) -> std::result::Result<SnapHeader, serde_json::Error> {
    const KEY: &[u8] = b"\"catalog\":";
    let head = bytes.get(..bytes.len().min(HEADER_BYTES)).unwrap_or(bytes);
    let prefix = head.windows(KEY.len()).position(|w| w == KEY).and_then(|at| head.get(..at));
    if let Some(prefix) = prefix {
        let mut closed = prefix.trim_ascii_end().to_vec();
        if closed.last() == Some(&b',') {
            closed.pop();
            closed.push(b'}');
            if let Ok(h) = serde_json::from_slice(&closed) {
                return Ok(h);
            }
        }
    }
    serde_json::from_slice(bytes)
}

/// The whole `catalog.snap` (after [`SnapHeader`] was checked; `format` and `version` are ignored).
#[derive(serde::Deserialize)]
pub(crate) struct SnapFile {
    pub(crate) seq: u64,
    pub(crate) catalog: Catalog,
}

/// `catalog.snap` read whole, and its catalog format: the header first (a newer snapshot may not parse as this
/// version's catalog), then the catalog, its settings patched onto the header's defaults when it names them.
pub(crate) fn read_whole(bytes: &[u8]) -> Result<(SnapFile, u32)> {
    let corrupt = |e: serde_json::Error| CatalogError::Corrupt(format!("{SNAPSHOT}: {e}"));
    let h = snap_header(bytes).map_err(corrupt)?;
    if h.format != FORMAT {
        return Err(CatalogError::Corrupt(format!("{SNAPSHOT}: not a LightCraft catalog (format {:?})", h.format)));
    }
    if h.version > VERSION {
        return Err(newer(format!("{SNAPSHOT} is catalog format v{}", h.version)));
    }
    let _reading = crate::compact::Reading::enter(h.reader().map_err(corrupt)?);
    let s: SnapFile = serde_json::from_slice(bytes).map_err(corrupt)?;
    Ok((s, h.version))
}

impl Journal {
    /// The snapshot read by several threads in pieces ([`crate::snapload`]) and its catalog format, when the store
    /// can read ranges, the snapshot is a big one of this build's format or older, and the pieces read well.
    /// `None` for everything else, including a snapshot that is damaged or newer: [`Journal::open`] reads those whole,
    /// and says what is wrong with them.
    pub(crate) fn read_in_pieces(store: &dyn Store) -> Option<(SnapFile, u32)> {
        let (size, read_at) = store.ranged_reader(SNAPSHOT)?;
        let h = snap_header(&read_at(0, usize::try_from(size).ok()?.min(HEADER_BYTES)).ok()?).ok()?;
        if h.format != FORMAT || h.version > VERSION {
            return None;
        }
        Some((crate::snapload::read(size, &read_at, h.reader().ok()?)?, h.version))
    }

    /// Open (or create) the catalog in `store`: load the snapshot, replay the log, repair a torn
    /// tail. Fails if the snapshot is unreadable or a newer LightCraft's (then nothing is
    /// modified), or if the library is in an older format and its damaged log can't be replaced,
    /// its snapshot can't be kept, or it can't be told whether its upgrade was written (see the
    /// module docs → *Format versions*).
    /// When unassigned denoise edits in an old library need their previous global model,
    /// use [`Self::open_with_legacy_denoise`] to supply it.
    pub fn open(store: Box<dyn Store>) -> Result<(Journal, Catalog, LoadReport)> {
        Self::open_with_legacy_denoise(store, || Err(CatalogError::Invalid("opening this older library requires its previous denoise model".into())))
    }

    /// Open a library with access to the previous globally selected denoiser. The resolver
    /// runs only if an older catalog holds denoise settings that need that model's identity.
    /// The pins are written in the same snapshot as the format upgrade and add no history.
    pub fn open_with_legacy_denoise(
        store: Box<dyn Store>,
        resolve: impl FnOnce() -> Result<lightcraft_develop::DenoiseModelPin>,
    ) -> Result<(Journal, Catalog, LoadReport)> {
        Self::open_resolving(store, || resolve().map(Some))
    }

    /// Open a library leaving an older library's denoise edits without a model: what a sync server does, which has
    /// no denoise models to name (the devices pin their own copies when they upgrade theirs).
    pub fn open_unpinned(store: Box<dyn Store>) -> Result<(Journal, Catalog, LoadReport)> {
        Self::open_resolving(store, || Ok(None))
    }

    /// [`Self::open_with_legacy_denoise`], with a resolver that may give no model (then nothing is pinned).
    #[allow(clippy::cognitive_complexity)] // Fork code that predates the lint; split it when it is next reworked.
    fn open_resolving(
        mut store: Box<dyn Store>,
        resolve: impl FnOnce() -> Result<Option<lightcraft_develop::DenoiseModelPin>>,
    ) -> Result<(Journal, Catalog, LoadReport)> {
        let mut report = LoadReport::default();
        // a big snapshot is read in pieces by the threads that parse them; anything unusual about it, and it is read whole
        let pieces = Self::read_in_pieces(store.as_ref());
        let mut snap = if pieces.is_some() { None } else { store.read(SNAPSHOT).map_err(io)? };
        let log = store.read(LOG).map_err(io)?;
        report.created = snap.is_none() && pieces.is_none() && log.is_none();
        report.kept_files = store.keeps_replaced_formats();
        let loaded = match (pieces, snap.as_deref()) {
            (Some((s, version)), _) => Some((s, version, false)),
            (None, Some(bytes)) => {
                let (s, version) = read_whole(bytes)?;
                Some((s, version, true))
            }
            (None, None) => None,
        };
        let (mut catalog, snapshot_seq, snapshot_version) = match loaded {
            Some((s, version, check_photo_ids)) => {
                // a seq this high can't come from real use; the next record's seq would wrap
                if s.seq > MAX_SEQ {
                    return Err(CatalogError::Corrupt(format!("{SNAPSHOT}: seq {} is out of range", s.seq)));
                }
                let mut catalog = s.catalog;
                report.repaired = catalog.repair_with(check_photo_ids);
                for r in &report.repaired {
                    log::warn!("{SNAPSHOT}: {r}");
                }
                (catalog, s.seq, Some(version))
            }
            None => (Catalog::new(), 0, None),
        };
        report.snapshot_seq = snapshot_seq;
        let mut j = Journal {
            store,
            seq: snapshot_seq,
            snapshot_seq,
            behind: None,
            behind_at: (0, 0),
            kept_pending: None,
            kept_written: Vec::new(),
            log_records: 0,
            log_bytes: 0,
            policy: SnapshotPolicy::default(),
            stats: PersistStats::default(),
            pending: None,
            retry_at_records: 0,
            tail_dirty: false,
            floor: snapshot_seq,
            index: Vec::new(),
            pull_window: PULL_WINDOW,
            saved_revision: None,
            snapshot_due: false,
        };
        let log = log.unwrap_or_default();

        // Scan records; `good_end` is the byte offset just past the last good record.
        let mut pos = 0usize;
        let mut good_end = 0usize;
        let mut damaged_at: Option<usize> = None;
        let mut needs_newline = false;
        while pos < log.len() {
            let (line_end, next, has_nl) = match log[pos..].iter().position(|b| *b == b'\n') {
                Some(i) => (pos + i, pos + i + 1, true),
                None => (log.len(), log.len(), false),
            };
            let line = std::str::from_utf8(&log[pos..line_end]).ok().map(|l| l.trim_end_matches('\r'));
            if line.is_some_and(|l| l.trim().is_empty()) {
                pos = next;
                good_end = next;
                continue;
            }
            let mut record = line.and_then(decode_record);
            if record.is_none()
                && let Some((at, r)) = resync(&log[pos..line_end], j.seq)
            {
                // the torn start of a failed append, then the retried records (older builds
                // appended them right after the fragment)
                log::warn!("catalog log: skipped a partial record ({at} bytes) left by a failed write");
                report.torn_fragments += 1;
                record = Some(r);
            }
            if record.is_none()
                && let Some(Line::Newer(seq)) = line.map(decode_line)
            {
                return Err(newer(format!("{LOG} record {seq} holds a change this version doesn't know")));
            }
            match record {
                Some((seq, op)) if seq <= j.seq => {
                    // already in the snapshot
                    let _ = op;
                    report.stale += 1;
                }
                Some((seq, op)) if j.seq.checked_add(1) == Some(seq) => {
                    // (a batch that was only partly taken back when it was applied is logged as it was: replaying it is
                    // not damage, see `Catalog::replay_op`)
                    if catalog.replay_op(op).is_err() {
                        report.failed += 1;
                    } else {
                        report.replayed += 1;
                    }
                    j.seq = seq;
                }
                _ => {
                    // bad record (or a gap): torn tail if nothing good follows, else damage
                    let mut rest_has_good = false;
                    for l in log[next..].split(|b| *b == b'\n') {
                        match std::str::from_utf8(l).map(|l| decode_line(l.trim_end_matches('\r'))) {
                            Ok(Line::Record(..)) => rest_has_good = true,
                            // refused before anything is modified
                            Ok(Line::Newer(seq)) => return Err(newer(format!("{LOG} record {seq} holds a change this version doesn't know"))),
                            Ok(Line::Bad) | Err(_) => {}
                        }
                    }
                    if rest_has_good {
                        damaged_at = Some(pos);
                    }
                    break;
                }
            }
            j.log_records += 1;
            pos = next;
            good_end = next;
            needs_newline = !has_nl;
        }

        // (a damaged log is replaced by a snapshot below, which resets both)
        let (index, first) = index_log(log.get(..good_end).unwrap_or_default());
        j.index = index;
        j.floor = first.map_or(j.snapshot_seq, |f| f.saturating_sub(1).min(j.snapshot_seq));

        // An older (or snapshot-less) library is brought to this build's format before anything
        // is appended: a snapshot in this format makes older builds refuse the library instead
        // of misreading ops or dropping fields they don't know.
        let older = (!report.created && snapshot_version != Some(VERSION)).then(|| snapshot_version.unwrap_or(0));
        if older.is_some() {
            catalog.pin_legacy_denoise(resolve)?;
            // (a snapshot read in pieces is read whole once more, to be kept byte for byte before the upgrade)
            if snap.is_none() && snapshot_version.is_some() {
                snap = j.store.read(SNAPSHOT).map_err(io)?;
            }
        }
        if let Some(at) = damaged_at {
            let name = format!("{LOG}.damaged-{}", j.seq);
            j.store.write_atomic(&name, &log).map_err(io)?;
            log::warn!("catalog log damaged at byte {at}; kept as {name}; state recovered up to op {}", j.seq);
            report.damaged = Some(name);
            match older {
                // (its log goes either way: the snapshot it was is kept like any other upgrade's)
                Some(from) => {
                    report.kept = j.upgrade(&catalog, from, snap.as_deref(), &[], Upgrade::Repair)?.unwrap_or_default();
                    report.upgraded_from = Some(from);
                }
                None => j.snapshot(&catalog)?,
            }
        } else {
            if good_end < log.len() {
                report.torn_bytes = (log.len() - good_end) as u64;
                log::warn!("catalog log: dropped a torn final record ({} bytes)", report.torn_bytes);
                j.store.truncate(LOG, good_end as u64).map_err(io)?;
                j.log_bytes = good_end as u64;
            } else if needs_newline {
                j.store.append(LOG, b"\n").map_err(io)?;
                j.log_bytes = good_end as u64 + 1;
            } else {
                j.log_bytes = good_end as u64;
            }
        }
        // (`saved`: catalog.snap now holds the catalog loaded, repairs included, in this format; a damaged log's
        // snapshot above failed the open if it wasn't written)
        let saved = if report.created {
            // tiny: written directly, not counted as a compaction
            let empty = format!("{{\"format\":\"{FORMAT}\",\"version\":{VERSION},\"seq\":0,\"catalog\":{}}}\n", catalog.to_snapshot());
            match j.store.write_atomic(SNAPSHOT, empty.as_bytes()) {
                Ok(()) => true,
                Err(e) => {
                    log::warn!("catalog: can't write the new library's snapshot: {e}");
                    // Until its first snapshot is durable, even a new library is log-only.
                    j.behind = Some(0);
                    false
                }
            }
        } else if let (Some(from), None) = (older, &report.damaged) {
            // The library may go on as it is when it can't be upgraded now (the next open tries
            // again). Appends are not refused meanwhile: refusing them would leave a library
            // whose files can't be copied (little room left) unable to save anything. What is
            // appended is this build's ops; the files kept when a later snapshot upgrades it are
            // the library as it is here (`behind_at`), which an older build reads.
            if let Some(kept) = j.upgrade(&catalog, from, snap.as_deref(), &log, Upgrade::May)? {
                report.upgraded_from = Some(from);
                report.kept = kept;
                // (a snapshot that reported a failure but landed all the same leaves this unknown)
                j.saved_revision.is_some()
            } else {
                j.behind = Some(from);
                j.behind_at = (j.seq, j.log_bytes);
                false
            }
        } else {
            report.damaged.is_some() || report.repaired.is_empty()
        };
        catalog.set_revision(0);
        j.saved_revision = saved.then_some(0);
        Ok((j, catalog, report))
    }

    /// Bring a library in format `from` to this build's: keep the files it was (`snap` and `log`,
    /// see [`Journal::keep_replaced`]), then write the snapshot. `Some`: upgraded, with the names
    /// of the files kept. `None` (only with [`Upgrade::May`]): not upgraded, and as it was, with
    /// nothing kept. Otherwise that is an error: the library can't be used as it is.
    ///
    /// The kept files stay unless the library on disk is known to be in its old format still:
    /// also when the snapshot was committed and something after it failed (emptying the log),
    /// and when what is on disk can't be read to say.
    fn upgrade(&mut self, catalog: &Catalog, from: u32, snap: Option<&[u8]>, log: &[u8], how: Upgrade) -> Result<Option<Vec<String>>> {
        let refused = |what: &str, e: String| CatalogError::Io(format!("the library is in an older format (v{from}) and {what}: {e}"));
        let kept = match self.keep_replaced(from, snap, log) {
            Ok(kept) => kept,
            Err(e) if how == Upgrade::May => {
                // not upgraded without its way back: it opens as it is; retried on next open
                log::warn!("catalog: can't keep the format v{from} files, so the library is not upgraded: {e}");
                return Ok(None);
            }
            Err(e) => return Err(refused("its files can't be kept before it is upgraded", e.to_string())),
        };
        if let Err(e) = self.snapshot(catalog) {
            match self.on_disk_version() {
                // Committed all the same (the log could not be emptied): the library is upgraded,
                // and its way back stays. Its log's records are in the snapshot and are passed
                // over when it is read. Not so a damaged log, which would be appended to after
                // its damage: the next open has to deal with it first.
                Some(Some(VERSION)) if how != Upgrade::Repair => log::warn!("catalog: upgraded to format v{VERSION}, but: {e}"),
                Some(Some(VERSION)) => return Err(refused("was upgraded, but its damaged log is still in place", e.to_string())),
                // what is on disk can't be read to say: the way back stays
                None => return Err(refused("it can't be told whether its upgrade was written", e.to_string())),
                // Nothing lost: the old files are intact and still load. No copy of them from this
                // attempt stays: there is nothing to go back from.
                Some(_) => {
                    self.forget_kept(&kept.created);
                    if how != Upgrade::May {
                        return Err(refused("can't be upgraded", e.to_string()));
                    }
                    log::warn!("catalog: can't write the format v{VERSION} snapshot: {e}");
                    return Ok(None);
                }
            }
        }
        log::info!("catalog: upgraded from format v{from} to v{VERSION}; the files it was are kept as {:?}", kept.names);
        Ok(Some(kept.names))
    }

    /// The format of the snapshot in the store: `Some(None)` where there is none, `None` where
    /// it can't be read to say.
    fn on_disk_version(&mut self) -> Option<Option<u32>> {
        match self.store.read(SNAPSHOT) {
            Ok(None) => Some(None),
            Ok(Some(bytes)) => snap_header(&bytes).ok().map(|h| Some(h.version)),
            Err(_) => None,
        }
    }

    /// Keep the files of a library in format `from` before an upgrade replaces them: `snap` and
    /// `log` as they were read, under names that say their format and the last change they hold.
    /// Returns the names (none where the store keeps none). All or nothing: on an error, what
    /// this call wrote is removed again.
    ///
    /// A file that is in the way is never replaced or removed: a library restored from an older
    /// backup can reach the same format and change as a set kept before, with other bytes. The
    /// names then end `-2`, `-3`, … (for both files alike), the first that holds nothing, or
    /// these very bytes (that file is reused, and is not this call's to remove).
    fn keep_replaced(&mut self, from: u32, snap: Option<&[u8]>, log: &[u8]) -> std::io::Result<Kept> {
        let mut kept = Kept::default();
        if !self.store.keeps_replaced_formats() {
            return Ok(kept);
        }
        let seq = self.seq;
        let files: Vec<(&str, &[u8])> =
            [(SNAPSHOT, snap), (LOG, (!log.is_empty()).then_some(log))].into_iter().filter_map(|(name, bytes)| Some((name, bytes?))).collect();
        // (nothing is written until every name of the set is known to be free or ours)
        let mut plan: Vec<(String, &[u8], bool)> = Vec::new();
        'sets: for copy in 1..=MAX_KEPT_COPIES {
            plan.clear();
            for &(name, bytes) in &files {
                let name = if copy == 1 { format!("{name}.v{from}-{seq}") } else { format!("{name}.v{from}-{seq}-{copy}") };
                match self.store.read(&name)? {
                    None => plan.push((name, bytes, true)),
                    Some(there) if there == bytes => plan.push((name, bytes, false)),
                    Some(_) => continue 'sets,
                }
            }
            break;
        }
        if plan.len() != files.len() {
            return Err(std::io::Error::other(format!("{MAX_KEPT_COPIES} sets of files kept as format v{from} at change {seq} are in the way")));
        }
        for (name, bytes, write) in plan {
            if write {
                if let Err(e) = self.store.write_atomic(&name, bytes) {
                    // (a write that says it failed may have landed all the same, a network share that
                    // dropped its answer: the name was free, so what is there now is this call's)
                    kept.created.push(name);
                    self.forget_kept(&kept.created);
                    return Err(e);
                }
                kept.created.push(name.clone());
            }
            kept.names.push(name);
        }
        Ok(kept)
    }

    /// Remove kept files that keep nothing (the upgrade they were for did not happen): only
    /// those a call of [`Journal::keep_replaced`] wrote, never one that was there before.
    fn forget_kept(&mut self, created: &[String]) {
        for name in created {
            if let Err(e) = self.store.remove(name) {
                log::warn!("catalog: can't remove {name}: {e}");
            }
        }
    }

    /// A library that was left in an older format at open (see `behind`) keeps its files, as
    /// they were then, before a snapshot upgrades it: the snapshot as it is (nothing writes it
    /// until the upgrade) and the log up to its length at open (what was appended since is this
    /// build's, which an older build may refuse). The names are those the open would have kept
    /// them under (a name taken since ends `-2`, … as there), so files kept for an upgrade that
    /// did not land are not left behind under other names. Kept once: when a snapshot failed and is tried again, they stay as they are
    /// (the failed one may have landed all the same, and the snapshot is then no longer what
    /// could be kept). A snapshot that is already in this build's format (that landed after its
    /// files were kept, or before them, reporting a failure) is the upgrade done, with nothing
    /// to keep. An error means they could not be kept (or read): the snapshot is not written, so
    /// the library stays as it was, with its way back.
    fn keep_before_upgrade(&mut self) -> Result<()> {
        let Some(from) = self.behind else { return Ok(()) };
        if self.kept_pending.is_some() {
            return Ok(());
        }
        let snap = self.store.read(SNAPSHOT).map_err(io)?;
        if let Some(bytes) = snap.as_deref() {
            match snap_header(bytes).ok().map(|h| h.version) {
                Some(v) if v == from => {}
                // the upgrade is written already: the snapshot after it is a plain one
                Some(VERSION) => {
                    self.upgraded_later();
                    return Ok(());
                }
                _ => return Err(CatalogError::Io(format!("the snapshot is no longer in format v{from}, and can't be kept as it was"))),
            }
        }
        let mut log = self.store.read(LOG).map_err(io)?.unwrap_or_default();
        let (seq, log_len) = self.behind_at;
        log.truncate(usize::try_from(log_len).unwrap_or(usize::MAX));
        let at = std::mem::replace(&mut self.seq, seq);
        let kept = self.keep_replaced(from, snap.as_deref(), &log);
        self.seq = at;
        let kept = kept.map_err(io)?;
        log::info!("catalog: the files of format v{from} are kept as {:?} before the upgrade", kept.names);
        self.kept_pending = Some(kept.names);
        Ok(())
    }

    /// The snapshot that upgrades a library left behind is durable: the files kept for it are
    /// now the library's way back, for [`Journal::take_kept`] to tell.
    fn upgraded_later(&mut self) {
        self.behind = None;
        if let Some(kept) = self.kept_pending.take() {
            self.kept_written.extend(kept);
        }
    }

    /// A snapshot reported a failure: one that landed all the same (a share that dropped its answer) and is in this
    /// build's format did the upgrade, so the files kept for it are the way back now, to be told without waiting for
    /// a later snapshot that succeeds.
    fn upgraded_despite_error(&mut self) {
        if self.behind.is_some() && self.on_disk_version() == Some(Some(VERSION)) {
            self.upgraded_later();
        }
    }

    /// The files a snapshot kept when it upgraded a library that was left in an older format at
    /// open (see `behind`), once, after it was written: [`LoadReport::kept`] has only what the
    /// open kept. Empty when there are none.
    pub fn take_kept(&mut self) -> Vec<String> {
        std::mem::take(&mut self.kept_written)
    }

    /// Append ops (already applied to the live catalog) durably, in order.
    pub fn append(&mut self, ops: &[Op]) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let t0 = web_time::Instant::now();
        let mut buf = String::new();
        let mut seq = self.seq;
        let mut indexed = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            seq = seq.checked_add(1).ok_or_else(|| CatalogError::Corrupt(format!("{LOG}: op counter overflow")))?;
            if (self.log_records + i as u64).is_multiple_of(INDEX_STEP) {
                indexed.push((seq, self.log_bytes + buf.len() as u64));
            }
            let line = if self.behind.is_some() && has_denoiser_pin(op) {
                record(seq, serde_json::to_string(&ProtectedOp::PinnedDenoise { change: op }).unwrap_or_default())
            } else {
                encode_record(seq, op)
            };
            buf.push_str(&line);
            buf.push('\n');
        }
        if self.tail_dirty {
            self.store.truncate(LOG, self.log_bytes).map_err(io)?;
            self.tail_dirty = false;
        }
        if let Err(e) = self.store.append(LOG, buf.as_bytes()) {
            self.snapshot_due = true;
            // Part of the batch may be in the file. Cut it back to the last whole record, so the
            // retry (same seqs) starts on a clean line instead of after a fragment that would
            // read back as damage.
            if let Err(t) = self.store.truncate(LOG, self.log_bytes) {
                log::error!("catalog: can't cut the log back after a failed append: {t}");
                self.tail_dirty = true;
            }
            return Err(io(e));
        }
        if let Some(p) = self.pending.as_mut() {
            p.tail.extend_from_slice(buf.as_bytes());
            p.tail_records += ops.len() as u64;
        }
        self.seq = seq;
        self.log_records += ops.len() as u64;
        self.log_bytes += buf.len() as u64;
        self.index.extend(indexed);
        let ms = ms_since(t0);
        self.stats.appends += 1;
        self.stats.last_append_ms = ms;
        self.stats.max_append_ms = self.stats.max_append_ms.max(ms);
        if profiling() {
            eprintln!("catalog: append {} op(s), {} B: {ms:.2} ms", ops.len(), buf.len());
        }
        Ok(())
    }

    /// Write a snapshot of `catalog` (which must reflect every appended op) and reset the log.
    pub fn snapshot(&mut self, catalog: &Catalog) -> Result<()> {
        self.snapshot_with_unlogged(catalog, 0)
    }

    /// [`Journal::snapshot`] of a catalog that also reflects `unlogged` ops applied after the
    /// last appended one but never written to the log (their append failed). The snapshot counts
    /// them (it holds the state after op `seq + unlogged`), so they are saved and must not be
    /// appended afterwards. Once the snapshot is durable [`Journal::seq`] includes them, even if
    /// resetting the log then fails (the error is still returned).
    pub fn snapshot_with_unlogged(&mut self, catalog: &Catalog, unlogged: u64) -> Result<()> {
        self.compact(catalog, unlogged, 0)
    }

    /// [`Journal::snapshot`], but the last `keep_bytes` of the log (whole records) stay in it, so
    /// [`Journal::records_since`] still serves the ops they hold: a reader a little behind the
    /// snapshot pulls them instead of reloading ([`Journal::log_floor`]). The kept records are
    /// covered by the snapshot, so loading skips them as stale.
    pub fn snapshot_keeping(&mut self, catalog: &Catalog, keep_bytes: u64) -> Result<()> {
        self.compact(catalog, 0, keep_bytes)
    }

    fn compact(&mut self, catalog: &Catalog, unlogged: u64, keep_bytes: u64) -> Result<()> {
        // never two snapshot writers; the one in flight is older, so it must land first
        if let Err(e) = self.wait() {
            log::warn!("catalog: background snapshot failed ({e}); writing one now");
        }
        let t0 = web_time::Instant::now();
        let seq = self.seq.checked_add(unlogged).ok_or_else(|| CatalogError::Corrupt(format!("{SNAPSHOT}: op counter overflow")))?;
        if let Err(e) = self.keep_before_upgrade() {
            // not upgraded without its way back; try again later like any failed snapshot
            self.stats.failed_snapshots += 1;
            self.retry_at_records = self.log_records + self.policy.max_records;
            return Err(e);
        }
        let mut timing = match write_snapshot(self.store.as_mut(), seq, catalog) {
            Ok(t) => t,
            Err(e) => {
                // nothing lost (the log is whole); don't retry on every append
                self.upgraded_despite_error();
                self.stats.failed_snapshots += 1;
                self.retry_at_records = self.log_records + self.policy.max_records;
                return Err(io(e));
            }
        };
        // the snapshot is durable: it holds every op up to `seq`
        self.seq = seq;
        self.snapshot_seq = seq;
        self.saved_revision = Some(catalog.revision);
        self.upgraded_later();
        let t2 = web_time::Instant::now();
        let kept = if keep_bytes == 0 { Vec::new() } else { self.log_tail(keep_bytes) };
        // A crash here leaves old records in the log; they are skipped by seq on load.
        self.store.write_atomic(LOG, &kept).map_err(io)?;
        timing.reset_ms = ms_since(t2);
        timing.total_ms = ms_since(t0);
        timing.blocking_ms = timing.total_ms;
        timing.records = self.log_records;
        self.record_snapshot(timing);
        let (index, first) = index_log(&kept);
        self.index = index;
        self.floor = first.map_or(seq, |f| f.saturating_sub(1).min(seq));
        self.log_records = kept.split(|b| *b == b'\n').filter(|l| !l.is_empty()).count() as u64;
        self.log_bytes = kept.len() as u64;
        self.retry_at_records = 0;
        self.tail_dirty = false;
        Ok(())
    }

    /// The last `keep_bytes` of the log, from the start of a record (empty if it can't be read).
    fn log_tail(&mut self, keep_bytes: u64) -> Vec<u8> {
        let log = match self.store.read(LOG) {
            Ok(l) => l.unwrap_or_default(),
            Err(e) => {
                log::warn!("catalog: can't read the log to keep its end ({e}); keeping none");
                return Vec::new();
            }
        };
        let mut from = log.len().saturating_sub(usize::try_from(keep_bytes).unwrap_or(usize::MAX));
        // on to the next line start, unless the cut already is one
        if from > 0 && log.get(from - 1) != Some(&b'\n') {
            from = log.get(from..).and_then(|rest| rest.iter().position(|b| *b == b'\n')).map_or(log.len(), |i| from + i + 1);
        }
        log.get(from..).unwrap_or_default().to_vec()
    }

    /// Compact like [`Journal::snapshot`], but write the snapshot on a worker thread from a copy
    /// of `catalog` (cheap: photos are shared) when the store supports it (else synchronously).
    /// `catalog` must reflect every appended op. Appends go on meanwhile; [`Journal::poll`]
    /// finishes the compaction. No-op while a snapshot is already in flight.
    pub fn snapshot_in_background(&mut self, catalog: &Catalog) -> Result<()> {
        if self.pending.is_some() {
            return Ok(());
        }
        let t0 = web_time::Instant::now();
        if let Err(e) = self.keep_before_upgrade() {
            self.stats.failed_snapshots += 1;
            self.retry_at_records = self.log_records + self.policy.max_records;
            return Err(e);
        }
        let Some(mut writer) = self.store.background_writer() else { return self.snapshot(catalog) };
        let copy = catalog.clone();
        let (seq, revision) = (self.seq, catalog.revision);
        let spawned = std::thread::Builder::new().name("catalog-snapshot".into()).spawn(move || write_snapshot_owned(writer.as_mut(), seq, copy));
        let worker = match spawned {
            Ok(w) => w,
            Err(e) => {
                log::warn!("catalog: can't start a snapshot thread ({e}); writing it now");
                return self.snapshot(catalog);
            }
        };
        self.pending = Some(Pending {
            seq,
            revision,
            tail: Vec::new(),
            tail_records: 0,
            records: self.log_records,
            started: t0,
            start_ms: ms_since(t0),
            worker,
        });
        Ok(())
    }

    /// Finish a background snapshot if its worker is done (cheap otherwise). Returns whether one
    /// finished. An error means the snapshot failed: nothing was lost (the log is whole), and
    /// compaction is retried once the log has grown by another [`SnapshotPolicy::max_records`].
    pub fn poll(&mut self) -> Result<bool> {
        if !self.pending.as_ref().is_some_and(|p| p.worker.is_finished()) {
            return Ok(false);
        }
        self.finish().map(|()| true)
    }

    /// Wait for the background snapshot in flight, if any, and finish it.
    pub fn wait(&mut self) -> Result<()> {
        if self.pending.is_none() {
            return Ok(());
        }
        self.finish()
    }

    /// A background snapshot is in flight (until [`Journal::poll`] or [`Journal::wait`] finish it).
    pub fn snapshot_running(&self) -> bool {
        self.pending.is_some()
    }

    /// The background worker is done (its result not yet applied by [`Journal::poll`]).
    pub fn snapshot_written(&self) -> bool {
        self.pending.as_ref().is_some_and(|p| p.worker.is_finished())
    }

    /// Join the worker; on success replace the log with the records appended meanwhile.
    fn finish(&mut self) -> Result<()> {
        let Some(p) = self.pending.take() else { return Ok(()) };
        let t0 = web_time::Instant::now();
        let written = p.worker.join().unwrap_or_else(|_| Err(std::io::Error::other("snapshot thread panicked")));
        let mut timing = match written {
            Ok(t) => t,
            Err(e) => {
                // the log still holds every record: nothing lost, retry later
                self.upgraded_despite_error();
                self.stats.failed_snapshots += 1;
                self.retry_at_records = self.log_records + self.policy.max_records;
                log::error!("catalog: background snapshot failed: {e}");
                return Err(io(e));
            }
        };
        // `catalog.snap` (op `p.seq`) is durable; the log's records `<= p.seq` are now stale.
        // Keep exactly the ones appended since (a crash before this rewrite skips the stale ones).
        let t1 = web_time::Instant::now();
        self.snapshot_seq = p.seq;
        self.saved_revision = Some(p.revision);
        self.upgraded_later();
        if let Err(e) = self.store.write_atomic(LOG, &p.tail) {
            // the log stays whole (stale records are skipped on load); compact again later
            self.retry_at_records = self.log_records + self.policy.max_records;
            log::error!("catalog: can't trim the log after a snapshot: {e}");
            return Err(io(e));
        }
        timing.reset_ms = ms_since(t1);
        timing.total_ms = ms_since(p.started);
        timing.blocking_ms = p.start_ms + ms_since(t0);
        timing.background = true;
        timing.records = p.records;
        self.record_snapshot(timing);
        self.index = index_log(&p.tail).0;
        self.floor = p.seq;
        self.log_records = p.tail_records;
        self.log_bytes = p.tail.len() as u64;
        self.retry_at_records = 0;
        self.tail_dirty = false;
        Ok(())
    }

    fn record_snapshot(&mut self, t: SnapshotTiming) {
        self.snapshot_due = false;
        self.stats.snapshots += 1;
        self.stats.last_snapshot = t;
        self.stats.max_snapshot_ms = self.stats.max_snapshot_ms.max(t.total_ms);
        self.stats.max_blocking_ms = self.stats.max_blocking_ms.max(t.blocking_ms);
        if profiling() {
            eprintln!(
                "catalog: {}snapshot of {} records, {} B: serialize {:.1} ms, write+sync {:.1} ms, log reset {:.1} ms, total {:.1} ms, blocking {:.1} ms",
                if t.background { "background " } else { "" },
                t.records,
                t.bytes,
                t.serialize_ms,
                t.write_sync_ms,
                t.reset_ms,
                t.total_ms,
                t.blocking_ms
            );
        }
    }

    /// Wait until every appended record is in the file and synced (natively the store writes the
    /// log on a thread of its own, [`crate::FsStore`]): before the files are read or copied from
    /// outside. An error says why some aren't yet: they are held and retried, never dropped.
    pub fn flush(&mut self) -> Result<()> {
        self.store.flush().map_err(io)
    }

    /// Appended records the store holds because writing them failed (retried), and why; `None`
    /// when nothing is held back. Never waits for the drive.
    pub fn unwritten(&self) -> Option<(usize, String)> {
        // a snapshot that holds every op holds whatever the log's thread still holds
        if self.snapshot_seq >= self.seq && self.pending.is_none() {
            return None;
        }
        self.store.unwritten()
    }

    /// Where persistence time went so far.
    pub fn stats(&self) -> PersistStats {
        PersistStats { snapshot_running: self.pending.is_some(), ..self.stats }
    }

    /// The log is long enough to be worth compacting.
    pub fn wants_snapshot(&self) -> bool {
        self.pending.is_none()
            && self.log_records >= self.retry_at_records
            && (self.snapshot_due
                || self.unwritten().is_some()
                || self.log_records >= self.policy.max_records
                || self.log_bytes >= self.policy.max_bytes)
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// `catalog.snap` already holds `catalog` as it is, so another snapshot would write the same: every logged op is
    /// in it, `catalog` has not changed since it was written (or loaded unchanged) and no background snapshot is
    /// being written. What closing a library checks before writing one (issue HB-402: 263 MB on every quit). (An id
    /// counter moved by an allocation no op used is not saved, as after a crash: that id was never used, and the
    /// ops that add records raise the counters again when they are replayed.)
    pub fn holds(&self, catalog: &Catalog) -> bool {
        self.pending.is_none() && self.seq == self.snapshot_seq && self.log_records == 0 && self.saved_revision == Some(catalog.revision)
    }

    /// Count `catalog`'s revisions from `at` ([`Catalog::set_revision`]) and keep [`Journal::holds`] right: a host
    /// numbers each catalog it loads in a range of its own.
    pub fn set_revision(&mut self, catalog: &mut Catalog, at: u64) {
        self.saved_revision = (self.saved_revision == Some(catalog.revision)).then_some(at);
        catalog.set_revision(at);
    }

    /// The logged ops after op `after`, oldest first, at most `limit` of them. Only ops still in
    /// the log are there: `after` must be at least [`Journal::log_floor`]. Reads the log from the
    /// index entry just before the first op wanted, a window at a time, so the cost follows what
    /// is asked for, not how long the log is.
    pub fn records_since(&mut self, after: u64, limit: usize) -> Result<Vec<(u64, Op)>> {
        let mut out = Vec::new();
        if limit == 0 || after >= self.seq {
            return Ok(out);
        }
        let place = self.index.partition_point(|e| e.0 <= after.saturating_add(1));
        let mut offset = place.checked_sub(1).and_then(|i| self.index.get(i)).map_or(0, |e| e.1);
        let mut window = self.pull_window.max(1);
        while let Some(chunk) = self.store.read_range(LOG, offset, window).map_err(io)? {
            // a window ends mid-record unless it reached the end of the log
            let at_end = chunk.len() < window;
            let used = if at_end {
                chunk.len()
            } else if let Some(i) = chunk.iter().rposition(|b| *b == b'\n') {
                i + 1
            } else if window < PULL_WINDOW_MAX {
                window = window.saturating_mul(2);
                continue;
            } else {
                return Err(CatalogError::Corrupt(format!("{LOG}: a record longer than {PULL_WINDOW_MAX} bytes")));
            };
            for line in chunk.get(..used).unwrap_or_default().split(|b| *b == b'\n') {
                let Ok(line) = std::str::from_utf8(line) else { continue };
                let line = line.trim_end_matches('\r');
                // (a fragment of a failed append may precede the record on its line: `resync`)
                let Some((seq, op)) = decode_record(line).or_else(|| resync(line.as_bytes(), u64::MAX - 1).map(|(_, r)| r)) else { continue };
                if seq > after && seq <= self.seq {
                    out.push((seq, op));
                    if out.len() >= limit {
                        return Ok(out);
                    }
                }
            }
            if at_end || used == 0 {
                break;
            }
            offset = offset.saturating_add(used as u64);
        }
        Ok(out)
    }

    /// Every op after this one is in the log ([`Journal::records_since`]); `after` below it needs
    /// the snapshot. At most [`Journal::snapshot_seq`].
    pub fn log_floor(&self) -> u64 {
        self.floor
    }

    /// Read the log `bytes` at a time (tests make it small to cross windows).
    pub fn set_pull_window(&mut self, bytes: usize) {
        self.pull_window = bytes;
    }

    pub fn snapshot_seq(&self) -> u64 {
        self.snapshot_seq
    }
    pub fn log_records(&self) -> u64 {
        self.log_records
    }
    pub fn log_bytes(&self) -> u64 {
        self.log_bytes
    }
    pub fn describe(&self) -> String {
        self.store.describe()
    }
}

impl Drop for Journal {
    /// Wait for a background snapshot (never leave a writer behind that could replace a newer
    /// snapshot of a journal reopened on the same files). The log is left whole: the snapshot's
    /// records in it are skipped as stale on the next load.
    fn drop(&mut self) {
        if let Some(p) = self.pending.take()
            && let Ok(Err(e)) = p.worker.join()
        {
            log::error!("catalog: background snapshot failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests_resync {
    use super::*;

    /// A torn first line may end at any byte and a failed append's retried records may follow its
    /// own start `{"seq":` more than once: `resync` finds the CRC-valid record after a fragment of
    /// many record starts. UTF-8 is validated once for a valid line, and for a line that isn't
    /// wholly valid only up to the budget instead of the suffix length per candidate (CWE-407).
    #[test]
    fn resync_finds_the_retried_record_after_a_fragment_of_many_starts() {
        let op = Op::Batch { ops: vec![] };
        let record = encode_record(5, &op);
        let mut line = Vec::from(b"\xf2" as &[u8]); // an invalid byte, so the whole line is not UTF-8
        for i in 0..1024 {
            line.extend_from_slice(format!("{{\"seq\":{},\"crc\":{{", i).as_bytes());
        }
        let fragment = line.len();
        line.extend_from_slice(record.as_bytes());
        assert_eq!(resync(&line, 4).map(|(at, (seq, _))| (at, seq)), Some((fragment, 5)));
        // a retry is still recognised past `last`: the fragment logs nothing valid, but the CRC
        // matches, so the double `Some` is only reached with `last >= 4`
        assert_eq!(resync(&line, 100).map(|(at, (seq, _))| (at, seq)), Some((fragment, 5)));
    }

    /// A retry record whose op body holds more than eight nested `{"seq":` markers (a
    /// `SetAlbumRules` with nine rule values of `{"seq":1}`) exhausts `resync`'s fixed
    /// `MAX_DECODES = 8` decode budget on the nested markers, so the outer record's real
    /// start is never decoded and the valid operation is truncated as damage.
    #[test]
    fn resync_recovers_retry_beyond_eight_nested_markers() {
        let mut c = Catalog::new();
        let album_id = c.alloc_album_id();
        let mut rules = Vec::new();
        for _ in 0..9 {
            rules.push(crate::Rule::Field { field: "title".into(), op: "isEmpty".into(), value: serde_json::json!({ "seq": 1 }) });
        }
        let retry_op = Op::SetAlbumRules {
            id: album_id,
            rules: Box::new(crate::Filter { rule_set: Some(crate::RuleSet { mode: crate::Match::All, rules }), ..Default::default() }),
        };
        let body = serde_json::to_string(&retry_op).unwrap();
        let crc = crc32fast::hash(body.as_bytes());
        let record = format!("{{\"seq\":5,\"crc\":{crc},\"op\":{body}}}");
        let mut line = Vec::from(b"torn fragment" as &[u8]);
        let fragment = line.len();
        line.extend_from_slice(record.as_bytes());
        assert_eq!(resync(&line, 4).map(|(at, (seq, _))| (at, seq)), Some((fragment, 5)));
    }
}
