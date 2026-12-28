//! What this device keeps offline: albums, and photos by themselves, each with their smart previews only or with
//! their originals too ([`SyncConfig::offline_albums`], [`SyncConfig::offline_photos`]…). Nothing here is part of the
//! library's history: it is this device's choice, saved in `sync.json`.
//!
//! **Every photo ends as here, or with a reason** (HB-1039). A photo that isn't here is on its way ([`Stage::Downloading`],
//! [`Stage::Queued`], [`Stage::Building`]: the server is making its preview) or has a reason ([`Failure`]): the server
//! doesn't have it yet, can't make its preview, this device is full, or what the last try said. It is tried again
//! by itself, less and less often ([`Failure::wait`]), and at once when asked ([`Session::sync_offline_retry`]). An album's
//! downloads, or those of the photos kept by themselves, can wait until the user goes on with them
//! ([`Session::sync_offline_pause`]), and their files be deleted ([`Session::sync_offline_remove`]).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use lightcraft_catalog::{AlbumId, Photo, PhotoId, Source};
use serde::Serialize;
use serde_json::Value;

use super::{BLOB_RETRY, Blob, Done, Job, SyncConfig, SyncState, blob_key, is_remote, why};
use crate::{EngineError, Result, Session};

/// The longest wait before a file that didn't come is asked for again.
const RETRY_MAX: Duration = Duration::from_secs(600);
/// ... and after an answer that never came (the connection went): the network may be back at once.
const LOST_RETRY: Duration = Duration::from_secs(10);

/// Where a photo kept offline stands on this device; those that need the user first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Stage {
    /// This device has no room for the file.
    NoSpace,
    /// The original that came isn't the photo's (changed or damaged on the server).
    Damaged,
    /// The last try failed otherwise (the error says how).
    Failed,
    /// The server can't make the photo's preview.
    CantPreview,
    /// The server doesn't have the photo's file: the device that has it hasn't sent it yet.
    NotUploaded,
    /// The server is making the preview.
    Building,
    Downloading,
    /// In line, or waiting to be tried again.
    Queued,
    Here,
}

/// Why a photo's file didn't come the last time it was asked for.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Failure {
    pub stage: Stage,
    pub error: String,
    /// Tries in a row that failed.
    pub tries: u32,
    /// No answer came at all.
    lost: bool,
}

impl Failure {
    /// What the answer `d` to the download of a photo's file says, after `before`.
    pub(super) fn of(d: &Done, before: Option<&Failure>) -> Failure {
        let said = serde_json::from_str::<Value>(&d.body).ok();
        let stage = match d.status {
            404 if said.as_ref().is_some_and(|v| v["previews"].as_str() == Some("failed")) => Stage::CantPreview,
            404 => Stage::NotUploaded,
            0 if no_room(&d.body) => Stage::NoSpace,
            _ => Stage::Failed,
        };
        let error = match stage {
            Stage::NoSpace => d.body.clone(),
            // (`cloud_sync::flow::Quiet` gave it up)
            _ if d.status == 0 && d.body.contains("timeout: ") => "the connection to the server was lost".into(),
            _ => why(d),
        };
        Failure::new(stage, error, d.status == 0 && stage == Stage::Failed, before)
    }

    pub(super) fn new(stage: Stage, error: String, lost: bool, before: Option<&Failure>) -> Failure {
        Failure { stage, error, tries: before.map_or(0, |f| f.tries).saturating_add(1), lost }
    }

    /// How long to leave the file alone: a minute, then twice as long each time it fails again, up to [`RETRY_MAX`] (a
    /// phone that keeps asking for a thousand files the server doesn't have never lets its radio rest); sooner when
    /// the connection was lost.
    pub(super) fn wait(&self) -> Duration {
        let (first, most) = if self.lost { (LOST_RETRY, BLOB_RETRY) } else { (BLOB_RETRY, RETRY_MAX) };
        first.saturating_mul(1u32 << self.tries.saturating_sub(1).min(8)).min(most)
    }
}

/// Does an error from writing a file say the disk is full? (The text is all a [`Done`] carries. 28 is every Unix' ENOSPC;
/// 112 is Windows' own, and on Linux a server that is down.)
fn no_room(error: &str) -> bool {
    error.contains("(os error 28)") || error.contains("No space left on device") || (cfg!(windows) && error.contains("(os error 112)"))
}

/// How the last answer from the server leaves the downloads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Connection {
    #[default]
    Ok,
    SignedOut,
    /// Syncing is paused altogether ([`SyncConfig::paused`]).
    Paused,
    /// The server gave no answer: no network, or it is away.
    Offline,
    /// It answered with an error.
    Error,
}

/// What a device keeps offline and how much is here ([`Session::sync_offline_status`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfflineStatus {
    /// The albums kept offline, with their progress.
    pub albums: Vec<OfflineRow>,
    /// The photos kept offline by themselves, as one row (`None`: none are).
    pub photos: Option<OfflineRow>,
    /// The photos kept offline that have all that is kept of them on this device, by id.
    pub ready: Vec<u64>,
    /// The photos kept offline that are still to come.
    pub waiting: Vec<u64>,
    /// The photos of both whose originals are kept too.
    pub originals: Vec<u64>,
    pub connection: Connection,
    /// How fast files are arriving, in bytes a second (all of this device's downloads).
    pub speed: u64,
}

/// An album kept offline, or the photos kept offline by themselves: the photos it holds and where they stand.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfflineRow {
    /// The album (`None`: the photos kept by themselves).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// The photos kept offline that the album holds (less the ones taken out one by one), and how many of them have all
    /// that is kept of them here.
    pub total: usize,
    pub done: usize,
    /// The originals are kept too (for the photos by themselves: of some).
    pub originals: bool,
    /// The user has its downloads wait.
    pub paused: bool,
    /// The photos that aren't here, by where they stand.
    #[serde(flatten)]
    pub stages: Stages,
    /// What the server or this device said about the last of them to fail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What the originals still to come weigh (the previews' size isn't known before they come).
    pub left_bytes: u64,
    /// What its files take on this device, when asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// How many photos of an [`OfflineRow`] are at each [`Stage`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stages {
    pub downloading: usize,
    pub queued: usize,
    pub building: usize,
    pub not_uploaded: usize,
    pub cant_preview: usize,
    pub no_space: usize,
    pub damaged: usize,
    pub failed: usize,
}

impl Stages {
    fn count(&mut self, stage: Stage) {
        let n = match stage {
            Stage::Here => return,
            Stage::Downloading => &mut self.downloading,
            Stage::Queued => &mut self.queued,
            Stage::Building => &mut self.building,
            Stage::NotUploaded => &mut self.not_uploaded,
            Stage::CantPreview => &mut self.cant_preview,
            Stage::NoSpace => &mut self.no_space,
            Stage::Damaged => &mut self.damaged,
            Stage::Failed => &mut self.failed,
        };
        *n += 1;
    }
}

/// Which photos kept offline a question or an action is about.
#[derive(Clone, Debug, PartialEq)]
pub enum OfflineScope {
    Album(AlbumId),
    /// The photos kept by themselves.
    Photos,
    Ids(Vec<PhotoId>),
    All,
}

/// One page of the photos kept offline that aren't here ([`Session::sync_offline_items`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfflineItems {
    pub total: usize,
    pub items: Vec<OfflineItem>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfflineItem {
    pub id: u64,
    pub name: String,
    pub stage: Stage,
    /// The original is what is missing: the smart preview is here.
    pub original: bool,
    pub error: Option<String>,
}

/// What deleting offline copies frees, or freed ([`Session::sync_offline_remove`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfflineRemoval {
    /// Photos whose files go.
    pub photos: usize,
    pub files: usize,
    pub bytes: u64,
    /// Photos that stay offline: an album, or the photo kept by itself, still keeps them.
    pub kept: usize,
}

/// The photos whose smart previews this device keeps, and those of them whose originals it keeps too.
#[derive(Clone, Debug, Default)]
pub(super) struct Kept {
    pub smart: HashSet<PhotoId>,
    pub originals: HashSet<PhotoId>,
}

/// Which files are here and which are on their way, for [`Session::offline_stage`].
struct Look<'a> {
    have: &'a HashSet<String>,
    running: HashSet<&'a str>,
}

impl SyncState {
    pub(super) fn connection(&self) -> Connection {
        if !self.has_token() {
            Connection::SignedOut
        } else if self.config.paused {
            Connection::Paused
        } else if self.error.is_some() {
            if self.unreachable { Connection::Offline } else { Connection::Error }
        } else {
            Connection::Ok
        }
    }

    /// The server can't make this photo's previews: its original is all there is to ask for.
    pub(super) fn cant_preview(&self, key: &str) -> bool {
        self.failures.get(key).is_some_and(|f| f.stage == Stage::CantPreview)
    }

    /// A file of the photo came. Returns the failure it ends: a small preview's coming says only that the server has the
    /// photo now, so what it was asked for besides isn't left waiting for that any more.
    pub(super) fn arrived(&mut self, key: &str, blob: Blob) -> Option<Failure> {
        let had = self.failures.get(key)?;
        if blob == Blob::Mini && had.stage != Stage::NotUploaded {
            return None;
        }
        if blob == Blob::Mini && self.blob_retry.remove(key).is_some() {
            self.plan_gen += 1;
        }
        self.failures.remove(key)
    }

    /// The downloads of the photos whose key is in `keys` are due now, whatever they waited for.
    fn due_now(&mut self, keys: &HashSet<String>) {
        self.blob_retry.retain(|k, _| !keys.contains(k));
        self.building.retain(|k, _| !keys.contains(k));
        self.failures.retain(|k, _| !keys.contains(k));
        self.plan_gen += 1;
    }
}

impl Session {
    /// Make an album or photos available offline on this device (or not). A photo kept by itself that an offline
    /// album holds too stays until both are off: taken out once it is the album's only, taken out again it is left out of
    /// the album's copy.
    pub fn sync_offline(&mut self, albums: &[AlbumId], photos: &[PhotoId], on: bool) -> Result<()> {
        let st = self.sync.as_ref().ok_or_else(not_synced)?;
        let mut cfg = st.config.clone();
        if on {
            fn add<T: PartialEq + Copy + Eq + std::hash::Hash>(list: &mut Vec<T>, items: &[T]) {
                let asked: HashSet<T> = items.iter().copied().collect();
                list.retain(|x| !asked.contains(x));
                let mut seen = HashSet::new();
                list.extend(items.iter().copied().filter(|x| seen.insert(*x)));
            }
            add(&mut cfg.offline_albums, albums);
            add(&mut cfg.offline_photos, photos);
            // (what is asked for again is kept again; an album switched on starts afresh)
            let again: HashSet<PhotoId> = photos.iter().copied().chain(albums.iter().flat_map(|a| self.catalog.album_photos(*a))).collect();
            cfg.offline_excluded.retain(|id| !again.contains(id));
            cfg.offline_paused.retain(|a| !albums.contains(a));
            cfg.offline_photos_paused &= photos.is_empty();
        } else {
            self.offline_take_out(&mut cfg, albums, photos);
        }
        self.offline_tidy(&mut cfg);
        self.set_offline_config(cfg)
    }

    /// Take `albums` and `photos` out of what `cfg` keeps offline.
    fn offline_take_out(&self, cfg: &mut SyncConfig, albums: &[AlbumId], photos: &[PhotoId]) {
        let out: HashSet<PhotoId> = photos.iter().copied().collect();
        let single: HashSet<PhotoId> = cfg.offline_photos.iter().copied().filter(|id| out.contains(id)).collect();
        cfg.offline_albums.retain(|a| !albums.contains(a));
        cfg.offline_photos.retain(|id| !out.contains(id));
        let excluded: HashSet<PhotoId> = cfg.offline_excluded.iter().copied().collect();
        cfg.offline_excluded.extend(out.into_iter().filter(|id| !single.contains(id) && !excluded.contains(id)));
    }

    /// Drop what `cfg` says of albums and photos it doesn't keep offline any more.
    fn offline_tidy(&self, cfg: &mut SyncConfig) {
        let covered: HashSet<PhotoId> = if cfg.offline_excluded.is_empty() {
            HashSet::new()
        } else {
            cfg.offline_albums.iter().flat_map(|a| self.catalog.album_photos(*a)).collect()
        };
        cfg.offline_excluded.retain(|id| covered.contains(id));
        // (an album taken out keeps no originals either)
        let albums = &cfg.offline_albums;
        cfg.offline_originals.retain(|a| albums.contains(a));
        cfg.offline_paused.retain(|a| albums.contains(a));
        let photos: HashSet<PhotoId> = cfg.offline_photos.iter().copied().collect();
        cfg.offline_photo_originals.retain(|id| photos.contains(id));
        cfg.offline_photos_paused &= !photos.is_empty();
    }

    fn set_offline_config(&mut self, cfg: SyncConfig) -> Result<()> {
        let Some(mut st) = self.sync.take() else { return Err(not_synced()) };
        st.config = cfg;
        st.plan_gen += 1;
        // (what is no longer kept offline counts against the smart previews' limit now)
        st.smart_room = None;
        self.stop_unwanted(&mut st);
        self.sync = Some(st);
        self.persist()
    }

    /// An offline album keeps its photos' originals on this device too (`on`), or only their smart previews again. The
    /// originals already here stay until the size limit or the user removes them; the album must be offline already.
    pub fn sync_offline_originals(&mut self, album: AlbumId, on: bool) -> Result<()> {
        let mut cfg = self.sync.as_ref().ok_or_else(not_synced)?.config.clone();
        cfg.offline_originals.retain(|a| *a != album);
        if on && cfg.offline_albums.contains(&album) {
            cfg.offline_originals.push(album);
        }
        self.set_offline_config(cfg)
    }

    /// The same for photos kept offline by themselves.
    pub fn sync_offline_photo_originals(&mut self, photos: &[PhotoId], on: bool) -> Result<()> {
        let mut cfg = self.sync.as_ref().ok_or_else(not_synced)?.config.clone();
        let asked: HashSet<PhotoId> = photos.iter().copied().collect();
        cfg.offline_photo_originals.retain(|id| !asked.contains(id));
        if on {
            let new: Vec<PhotoId> = cfg.offline_photos.iter().copied().filter(|id| asked.contains(id)).collect();
            cfg.offline_photo_originals.extend(new);
        }
        self.set_offline_config(cfg)
    }

    /// The photos kept on this device even offline: those asked for and those of the offline albums, less the ones
    /// taken out of an album one by one.
    pub(crate) fn offline_set(&self, st: &SyncState) -> HashSet<PhotoId> {
        self.offline_kept(&st.config, false).smart
    }

    /// What `cfg` keeps offline; `now`: only what may be downloaded now (not what the user has wait).
    pub(super) fn offline_kept(&self, cfg: &SyncConfig, now: bool) -> Kept {
        let mut kept = Kept::default();
        for a in cfg.offline_albums.iter().filter(|a| !now || !cfg.offline_paused.contains(a)) {
            let photos = self.catalog.album_photos(*a);
            if cfg.offline_originals.contains(a) {
                kept.originals.extend(photos.iter().copied());
            }
            kept.smart.extend(photos);
        }
        for id in &cfg.offline_excluded {
            kept.smart.remove(id);
            kept.originals.remove(id);
        }
        if !now || !cfg.offline_photos_paused {
            kept.smart.extend(cfg.offline_photos.iter().copied());
            kept.originals.extend(cfg.offline_photo_originals.iter().copied());
        }
        kept
    }

    /// Is photo `id` kept on this device even offline?
    pub fn sync_is_offline(&self, id: PhotoId) -> bool {
        let Some(st) = &self.sync else { return false };
        st.config.offline_photos.contains(&id)
            || (!st.config.offline_excluded.contains(&id) && st.config.offline_albums.iter().any(|a| self.catalog.album_photos(*a).contains(&id)))
    }

    /// How many of `ids` this device has files of its own of: there is no copy of the server's to keep or delete.
    pub fn sync_own_files(&self, ids: &[PhotoId]) -> usize {
        let dir = self.originals_dir();
        let own = |p: &Photo| match &p.source {
            Source::File { path } => !is_remote(p) && !dir.as_ref().is_some_and(|d| Path::new(path).starts_with(d)),
            _ => true,
        };
        ids.iter().filter_map(|id| self.catalog.photo(*id)).filter(|p| own(p)).count()
    }

    fn offline_look<'a>(&self, st: &'a SyncState, none: &'a HashSet<String>) -> Look<'a> {
        let running = st
            .running_jobs()
            .filter_map(|j| match j {
                Job::Get { key, blob: Blob::Smart | Blob::Original, .. } => Some(key.as_str()),
                _ => None,
            })
            .collect();
        Look { have: st.have.as_ref().unwrap_or(none), running }
    }

    /// Where `p` stands, kept offline with its original (`original`) or its smart preview alone.
    fn offline_stage(&self, st: &SyncState, look: &Look, p: &Photo, original: bool) -> Stage {
        // (an original kept where another device keeps it never comes: its preview is all there is)
        let Some(key) = self.remote_key(p) else { return Stage::Here };
        if !(original && p.origin.is_none()) && self.proxy_names(p, &key, look.have).has_smart {
            return Stage::Here;
        }
        // (a preview the server can't make doesn't matter where the original is kept too)
        let failed = st.failures.get(&key).map(|f| f.stage).filter(|s| *s != Stage::CantPreview || !original || p.origin.is_some());
        match failed {
            // (asked for again now and then: it is no news until the answer is another one)
            Some(s @ (Stage::NotUploaded | Stage::CantPreview)) => s,
            _ if look.running.contains(key.as_str()) => Stage::Downloading,
            Some(s) => s,
            None if st.building.contains_key(&key) => Stage::Building,
            None => Stage::Queued,
        }
    }

    /// What this device keeps offline and how much of it is here: for each offline album, and for the photos kept by
    /// themselves, the photos it holds and where they stand, and the photos kept offline by whether they are here yet.
    /// `sizes`: what each takes on this device too (the files are asked once, then remembered). Walks every photo kept
    /// offline, so a big album costs a while: ask when something changed, not every frame.
    pub fn sync_offline_status(&mut self, sizes: bool) -> OfflineStatus {
        let Some(mut st) = self.sync.take() else { return OfflineStatus::default() };
        let mut known = std::mem::take(&mut st.sizes);
        let out = self.offline_rows(&st, sizes.then_some(&mut known));
        st.sizes = known;
        self.sync = Some(st);
        out
    }

    fn offline_rows(&self, st: &SyncState, mut sizes: Option<&mut HashMap<String, u64>>) -> OfflineStatus {
        let none = HashSet::new();
        let look = self.offline_look(st, &none);
        let kept = self.offline_kept(&st.config, false);
        let (mut ready, mut waiting) = (Vec::new(), Vec::new());
        for id in &kept.smart {
            let Some(p) = self.catalog.photo(*id).filter(|p| p.in_library()) else { continue };
            let here = self.offline_stage(st, &look, p, kept.originals.contains(id)) == Stage::Here;
            if here { &mut ready } else { &mut waiting }.push(id.0);
        }
        let mut originals: Vec<u64> = kept.originals.iter().map(|id| id.0).collect();
        ready.sort_unstable();
        waiting.sort_unstable();
        originals.sort_unstable();
        let mut row = |photos: Vec<PhotoId>, original: &dyn Fn(PhotoId) -> bool| {
            let mut r = OfflineRow { bytes: sizes.is_some().then_some(0), ..OfflineRow::default() };
            for p in photos.iter().filter_map(|id| self.catalog.photo(*id)).filter(|p| p.in_library()) {
                self.offline_count(st, &look, p, original(p.id), &mut r, sizes.as_deref_mut());
            }
            r
        };
        let albums = st
            .config
            .offline_albums
            .iter()
            .map(|a| {
                let held = self.catalog.album_photos(*a).into_iter().filter(|id| kept.smart.contains(id));
                let originals = st.config.offline_originals.contains(a);
                OfflineRow { id: Some(a.0), originals, paused: st.config.offline_paused.contains(a), ..row(held.collect(), &|_| originals) }
            })
            .collect();
        let single: HashSet<PhotoId> = st.config.offline_photo_originals.iter().copied().collect();
        let photos = (!st.config.offline_photos.is_empty())
            .then(|| OfflineRow {
                originals: !single.is_empty(),
                paused: st.config.offline_photos_paused,
                ..row(st.config.offline_photos.clone(), &|id| single.contains(&id))
            })
            .filter(|r| r.total > 0);
        OfflineStatus { albums, photos, ready, waiting, originals, connection: st.connection(), speed: super::arriving() }
    }

    /// Count `p` in the row `r`.
    fn offline_count(&self, st: &SyncState, look: &Look, p: &Photo, original: bool, r: &mut OfflineRow, sizes: Option<&mut HashMap<String, u64>>) {
        let stage = self.offline_stage(st, look, p, original);
        r.total += 1;
        r.done += usize::from(stage == Stage::Here);
        r.stages.count(stage);
        if stage != Stage::Here {
            if original && p.origin.is_none() {
                r.left_bytes = r.left_bytes.saturating_add(p.file_size);
            }
            if let Some(f) = blob_key(p).and_then(|k| st.failures.get(&k)) {
                r.error = Some(f.error.clone());
            }
        }
        if let (Some(known), Some(total)) = (sizes, r.bytes.as_mut()) {
            for path in self.offline_files(p, look.have) {
                let n = *known.entry(path).or_insert_with_key(|path| std::fs::metadata(path).map_or(0, |m| m.len()));
                *total = total.saturating_add(n);
            }
        }
    }

    /// The files of `p` on this device that came from the server: its smart preview, its downloaded original. None of a
    /// photo whose own file is here (the smart preview of such a photo isn't an offline copy).
    fn offline_files(&self, p: &Photo, have: &HashSet<String>) -> Vec<String> {
        let mut files = Vec::new();
        let Source::File { path } = &p.source else { return files };
        let downloaded = self.originals_dir().is_some_and(|d| Path::new(path).starts_with(d));
        if downloaded {
            files.push(path.clone());
        }
        if (downloaded || is_remote(p))
            && let (Some(dir), Some(key)) = (&self.media.smart_dir, blob_key(p))
        {
            let n = self.proxy_names(p, &key, have);
            if n.has_smart {
                files.push(dir.join(n.smart).to_string_lossy().to_string());
            }
        }
        files
    }

    /// The photos kept offline that `scope` is about, each with whether its original is kept too.
    fn offline_in(&self, st: &SyncState, scope: &OfflineScope) -> Vec<(PhotoId, bool)> {
        let cfg = &st.config;
        let one = |f: &dyn Fn(&mut SyncConfig)| {
            let mut c = SyncConfig { offline_excluded: cfg.offline_excluded.clone(), ..SyncConfig::default() };
            f(&mut c);
            self.offline_kept(&c, false)
        };
        let kept = match scope {
            OfflineScope::All => self.offline_kept(cfg, false),
            OfflineScope::Album(a) if cfg.offline_albums.contains(a) => one(&|c| {
                c.offline_albums = vec![*a];
                c.offline_originals = cfg.offline_originals.iter().copied().filter(|x| x == a).collect();
            }),
            OfflineScope::Album(_) => Kept::default(),
            OfflineScope::Photos => one(&|c| {
                c.offline_photos = cfg.offline_photos.clone();
                c.offline_photo_originals = cfg.offline_photo_originals.clone();
            }),
            OfflineScope::Ids(ids) => {
                let all = self.offline_kept(cfg, false);
                let mut seen = HashSet::new();
                return ids.iter().copied().filter(|id| seen.insert(*id)).map(|id| (id, all.originals.contains(&id))).collect();
            }
        };
        let mut photos: Vec<(PhotoId, bool)> = kept.smart.iter().map(|id| (*id, kept.originals.contains(id))).collect();
        photos.sort_unstable();
        photos
    }

    /// One page of the photos `scope` keeps offline that aren't here, those that need the user first, each with why.
    pub fn sync_offline_items(&self, scope: &OfflineScope, offset: usize, limit: usize) -> OfflineItems {
        let Some(st) = &self.sync else { return OfflineItems::default() };
        let none = HashSet::new();
        let look = self.offline_look(st, &none);
        let mut missing: Vec<(Stage, &std::sync::Arc<Photo>)> = self
            .offline_in(st, scope)
            .into_iter()
            .filter_map(|(id, original)| {
                let p = self.catalog.photo(id).filter(|p| p.in_library())?;
                let stage = self.offline_stage(st, &look, p, original);
                (stage != Stage::Here).then_some((stage, p))
            })
            .collect();
        missing.sort_by(|(a, p), (b, q)| (a, &p.file_name, p.id).cmp(&(b, &q.file_name, q.id)));
        let items = missing
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(stage, p)| {
                let key = blob_key(p).unwrap_or_default();
                let original = self.proxy_names(p, &key, look.have).has_smart;
                let error = st.failures.get(&key).map(|f| f.error.clone());
                OfflineItem { id: p.id.0, name: p.file_name.clone(), stage: *stage, original, error }
            })
            .collect();
        OfflineItems { total: missing.len(), items }
    }

    /// Have the downloads of an offline album, of the photos kept by themselves or of all of them wait (`on`), or go on.
    /// Saved: they wait after a restart too.
    pub fn sync_offline_pause(&mut self, scope: &OfflineScope, on: bool) -> Result<()> {
        let mut cfg = self.sync.as_ref().ok_or_else(not_synced)?.config.clone();
        let albums: Vec<AlbumId> = match scope {
            OfflineScope::Album(a) if cfg.offline_albums.contains(a) => vec![*a],
            OfflineScope::Album(_) => return Err(EngineError::Other("this album isn't available offline".into())),
            OfflineScope::All => cfg.offline_albums.clone(),
            OfflineScope::Photos => Vec::new(),
            OfflineScope::Ids(_) => return Err(EngineError::Other("only albums and the photos kept by themselves can be paused".into())),
        };
        cfg.offline_paused.retain(|a| !albums.contains(a));
        if on {
            cfg.offline_paused.extend(albums);
        }
        if matches!(scope, OfflineScope::Photos | OfflineScope::All) {
            cfg.offline_photos_paused = on;
        }
        self.offline_tidy(&mut cfg);
        self.set_offline_config(cfg)
    }

    /// Ask for what `scope` lacks again now, whatever it waited for. Returns how many photos aren't here.
    pub fn sync_offline_retry(&mut self, scope: &OfflineScope) -> Result<usize> {
        let left = self.sync_offline_items(scope, 0, 0).total;
        let Some(mut st) = self.sync.take() else { return Err(not_synced()) };
        let keys: HashSet<String> =
            self.offline_in(&st, scope).into_iter().filter_map(|(id, _)| self.catalog.photo(id)).filter_map(|p| blob_key(p)).collect();
        st.due_now(&keys);
        // (and the server, which may have been away)
        st.retry_at = None;
        st.pull_at = None;
        self.sync = Some(st);
        Ok(left)
    }

    /// Take `scope` out of offline use and delete its files on this device: smart previews and downloaded originals.
    /// Only files the server has (previews that came from it, originals it is known to hold), only those no other
    /// offline album or photo keeps, never a file of this device's own and never of the photo on screen; the small
    /// previews the grid draws stay. `preview`: say what would go and change nothing.
    pub fn sync_offline_remove(&mut self, scope: &OfflineScope, preview: bool) -> Result<OfflineRemoval> {
        let Some(mut st) = self.sync.take() else { return Err(not_synced()) };
        let mut cfg = st.config.clone();
        match scope {
            OfflineScope::Album(a) => self.offline_take_out(&mut cfg, &[*a], &[]),
            OfflineScope::Photos => cfg.offline_photos.clear(),
            OfflineScope::Ids(ids) => self.offline_take_out(&mut cfg, &[], ids),
            OfflineScope::All => {
                cfg.offline_albums.clear();
                cfg.offline_photos.clear();
            }
        }
        self.offline_tidy(&mut cfg);
        let photos = self.offline_in(&st, scope);
        let gone = self.offline_leftovers(&st, &cfg, &photos);
        let after = self.offline_kept(&cfg, false).smart;
        let mut out = OfflineRemoval { kept: photos.iter().filter(|(id, _)| after.contains(id)).count(), ..OfflineRemoval::default() };
        if preview {
            for g in &gone {
                out.count(g.original.as_ref().map(|h| h.bytes), g.smart.as_ref().map(|(_, n)| *n));
            }
            self.sync = Some(st);
            return Ok(out);
        }
        st.config = cfg;
        st.plan_gen += 1;
        self.stop_unwanted(&mut st);
        for g in gone {
            let original = g.original.as_ref().filter(|h| self.remove_original(&mut st, h)).map(|h| h.bytes);
            let smart = g.smart.as_ref().filter(|(name, _)| self.remove_smart(&mut st, g.id, name)).map(|(_, n)| *n);
            out.count(original, smart);
        }
        st.minis_left = None;
        self.sync = Some(st);
        self.persist()?;
        Ok(out)
    }

    /// The files of `photos` that nothing `cfg` keeps offline needs.
    fn offline_leftovers(&self, st: &SyncState, cfg: &SyncConfig, photos: &[(PhotoId, bool)]) -> Vec<Leftover> {
        let after = self.offline_kept(cfg, false);
        let keys =
            |ids: &HashSet<PhotoId>| -> HashSet<String> { ids.iter().filter_map(|id| self.catalog.photo(*id)).filter_map(|p| blob_key(p)).collect() };
        let (smart, originals) = (keys(&after.smart), keys(&after.originals));
        let open = self.open_photo(st).and_then(|id| self.catalog.photo(id)).and_then(|p| blob_key(p));
        let none = HashSet::new();
        let have = st.have.as_ref().unwrap_or(&none);
        let mut seen = HashSet::new();
        photos
            .iter()
            .filter_map(|(id, original)| {
                let p = self.catalog.photo(*id)?;
                let key = blob_key(p)?;
                if Some(&key) == open.as_ref() || !seen.insert(key.clone()) {
                    return None;
                }
                let Source::File { path } = &p.source else { return None };
                let downloaded = self.originals_dir().filter(|d| Path::new(path).starts_with(d)).map(|d| d.join(&key));
                // (this device's own file, or an original the server isn't known to have: nothing of it is a copy)
                if !is_remote(p) && (downloaded.is_none() || !st.uploaded.contains(&key)) {
                    return None;
                }
                let original = downloaded
                    .filter(|_| !st.config.store_originals && !originals.contains(&key) && (*original || !smart.contains(&key)))
                    .and_then(|dir| super::evict::held_in(&key, dir));
                let n = self.proxy_names(p, &key, have);
                let smart = (n.has_smart && !smart.contains(&key))
                    .then(|| self.media.smart_dir.as_ref().map(|d| d.join(&n.smart)))
                    .flatten()
                    .and_then(|path| std::fs::metadata(path).ok())
                    .map(|m| (n.smart, m.len()));
                (original.is_some() || smart.is_some()).then_some(Leftover { id: *id, original, smart })
            })
            .collect()
    }

    /// Delete the smart preview `name` of photo `id`.
    pub(super) fn remove_smart(&mut self, st: &mut SyncState, id: PhotoId, name: &str) -> bool {
        let Some(path) = self.media.smart_dir.as_ref().map(|d| d.join(name)) else { return false };
        if let Err(e) = std::fs::remove_file(&path) {
            log::warn!("sync: can't remove the preview {}: {e}", path.display());
            return false;
        }
        if let Some(have) = st.have.as_mut() {
            have.remove(name);
        }
        let path = path.to_string_lossy();
        st.sizes.remove(&*path);
        self.media.availability.forget(&path);
        self.media.forget(id);
        true
    }
}

/// The files of a photo that nothing keeps offline any more: its downloaded original, its smart preview's name and size.
struct Leftover {
    id: PhotoId,
    original: Option<super::evict::Held>,
    smart: Option<(String, u64)>,
}

impl OfflineRemoval {
    /// A photo whose original and smart preview (each with its bytes, when it goes) go.
    fn count(&mut self, original: Option<u64>, smart: Option<u64>) {
        let files = usize::from(original.is_some()) + usize::from(smart.is_some());
        self.photos += usize::from(files > 0);
        self.files += files;
        self.bytes = self.bytes.saturating_add(original.unwrap_or(0)).saturating_add(smart.unwrap_or(0));
    }
}

fn not_synced() -> EngineError {
    EngineError::Other("this library isn't synced".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(status: u16, body: &str) -> Done {
        Done { id: 1, status, body: body.into() }
    }

    #[test]
    fn an_answer_says_why_a_file_did_not_come() {
        let stage = |s, b| Failure::of(&answer(s, b), None).stage;
        assert_eq!(stage(404, r#"{"error":"the server doesn't have this file yet","offset":0}"#), Stage::NotUploaded);
        assert_eq!(stage(404, r#"{"error":"the server can't make this preview","previews":"failed"}"#), Stage::CantPreview);
        assert_eq!(stage(0, "/lib/a.lcsp: No space left on device (os error 28)"), Stage::NoSpace);
        assert_eq!(stage(0, "timeout: receive body"), Stage::Failed);
        assert_eq!(stage(500, r#"{"error":"disk"}"#), Stage::Failed);
        assert_eq!(Failure::of(&answer(500, r#"{"error":"disk"}"#), None).error, "server error 500: disk");
        assert_eq!(Failure::of(&answer(0, "/lib/a.cr3: timeout: receive body"), None).error, "the connection to the server was lost");
        // (a body that isn't JSON is no crash)
        assert_eq!(stage(404, "<html>"), Stage::NotUploaded);
    }

    #[test]
    fn a_file_that_keeps_failing_is_asked_for_less_and_less_often() {
        let mut waits = Vec::new();
        let mut f: Option<Failure> = None;
        for _ in 0..12 {
            let next = Failure::of(&answer(404, "{}"), f.as_ref());
            waits.push(next.wait().as_secs());
            f = Some(next);
        }
        assert_eq!(&waits[..6], [60, 120, 240, 480, 600, 600]);
        assert_eq!(waits[11], 600);
        // a lost connection is tried again soon
        let lost = Failure::of(&answer(0, "timeout: receive body"), None);
        assert_eq!(lost.wait().as_secs(), 10);
        let many = Failure { tries: u32::MAX, ..lost };
        assert_eq!(many.wait().as_secs(), 60);
    }
}
