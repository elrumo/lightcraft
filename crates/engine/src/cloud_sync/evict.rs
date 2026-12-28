//! Keeping the originals downloaded from the server under a size budget
//! ([`SyncConfig::originals_budget_mb`](super::SyncConfig::originals_budget_mb)): the ones used
//! longest ago go first, and a photo whose original goes is the server's again (its smart and mini
//! previews stay; Download Originals brings the original back).
//!
//! Only files this folder holds are ever deleted — `<library>/sync/originals/<hash>/…`, which
//! sync made — and only when the server has the photo's original (so a deletion never loses the
//! last copy). A photo that is open, selected or kept offline keeps its original.
//!
//! The smart previews of photos not kept offline have a budget of their own, on by default
//! ([`SyncConfig::smart_limit_mb`](super::SyncConfig::smart_limit_mb)). Only what comes back by itself goes: the preview of
//! a photo of the server's, and that of a photo whose original is in this library's folder and on the server. Those of
//! files kept elsewhere (a drive that may be unplugged, the photo library) stay, as do those Build Smart Previews made.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use lightcraft_catalog::{Op, Photo, PhotoId, Source};
use web_time::Instant;

use super::{Blob, Job, SyncState, blob_key, content_path, is_remote};
use crate::Session;

/// What eviction leaves of the budget, so it doesn't run again after the next download.
const LEAVE: u64 = 90;
/// The most smart previews deleted in one step: the first limit on a full device never holds the engine for long.
const PIECE: usize = 500;
/// A smart preview is marked as used again only once its last mark is this old: its date is part of what decoded copies
/// of it are kept under, and a new one has them made again.
const MARK_EVERY: Duration = Duration::from_secs(7 * 24 * 3600);

/// A downloaded original: `<originals>/<hash>/<name>`.
pub(super) struct Held {
    key: String,
    dir: PathBuf,
    pub(super) bytes: u64,
    /// When it was last opened or downloaded.
    used: SystemTime,
}

/// What an originals folder holds, one entry per hash (a download that hasn't finished — `.part` —
/// is not an original yet).
fn held(dir: &Path) -> Vec<Held> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .filter_map(|e| {
            let key = e.file_name().to_string_lossy().to_string();
            // (only what a download made: a folder named by a content hash)
            if key.len() != 32 || !key.bytes().all(|b| b.is_ascii_hexdigit()) || !e.path().is_dir() {
                return None;
            }
            held_in(&key, e.path())
        })
        .collect()
}

/// The downloaded original in `dir`, the folder of the content hash `key`, when it has one that is whole.
pub(super) fn held_in(key: &str, dir: PathBuf) -> Option<Held> {
    let (mut bytes, mut used) = (0u64, SystemTime::UNIX_EPOCH);
    for f in std::fs::read_dir(&dir).ok()?.flatten() {
        let m = f.metadata().ok()?;
        if !m.is_file() || f.file_name().to_string_lossy().ends_with(".part") {
            continue;
        }
        bytes = bytes.saturating_add(m.len());
        used = used.max(m.modified().unwrap_or(SystemTime::UNIX_EPOCH));
    }
    (bytes > 0).then(|| Held { key: key.to_string(), dir, bytes, used })
}

/// A smart preview sync keeps in the previews folder.
#[derive(Debug)]
pub(super) struct SmartFile {
    name: String,
    bytes: u64,
    /// When it came, or was last marked as used.
    used: SystemTime,
}

/// The smart previews in `dir` itself (Build Smart Previews keeps its own in folders inside it).
fn smart_files(dir: &Path) -> Vec<SmartFile> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let m = name.ends_with(".lcsp").then(|| e.metadata().ok())??;
            m.is_file().then(|| SmartFile { name, bytes: m.len(), used: m.modified().unwrap_or(SystemTime::UNIX_EPOCH) })
        })
        .collect()
}

/// A smart preview that may go: the photo it is of, and whether that is in use now.
struct Spare {
    file: SmartFile,
    id: PhotoId,
    in_use: bool,
}

impl SyncState {
    /// A smart preview was written at `path`: that much less may come before the folder is measured again.
    pub(super) fn smart_arrived(&mut self, path: &str) {
        let bytes = std::fs::metadata(path).map_or(0, |m| m.len());
        self.smart_room = self.smart_room.and_then(|room| room.checked_sub(bytes));
    }
}

impl Session {
    /// The photo being worked on has been used now: its original (if downloaded) is the last to go. So has the one left for
    /// it: its smart preview is marked then, not while it is on screen ([`MARK_EVERY`]).
    pub(super) fn touch_active(&mut self, st: &mut SyncState) {
        let active = self.active();
        if active == st.touched {
            return;
        }
        if let (Some(dir), Some(p)) = (&self.media.smart_dir, st.touched.and_then(|id| self.catalog.photo(id)))
            && let Ok(f) = std::fs::OpenOptions::new().append(true).open(dir.join(crate::smart::synced_file_name(p)))
            && f.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > MARK_EVERY))
        {
            #[allow(clippy::disallowed_methods)] // native only, as below
            let _ = f.set_modified(SystemTime::now());
        }
        st.touched = active;
        let (Some(dir), Some(p)) = (self.originals_dir(), active.and_then(|id| self.catalog.photo(id))) else { return };
        if let Source::File { path } = &p.source
            && Path::new(path).starts_with(&dir)
            && let Ok(f) = std::fs::OpenOptions::new().append(true).open(path)
        {
            #[allow(clippy::disallowed_methods)] // native only: the file is on a disk, and wasm has none
            let _ = f.set_modified(SystemTime::now());
        }
    }

    /// Delete downloaded originals, longest unused first, until they take no more than
    /// [`LEAVE`] percent of the budget. Returns how many went. Nothing is deleted without a
    /// budget, with "keep every original on this device" on, or when the originals aren't on a disk.
    pub(super) fn evict_originals(&mut self, st: &mut SyncState) -> usize {
        let Some(mb) = st.config.originals_budget_mb.filter(|_| !st.config.store_originals) else { return 0 };
        let Some(dir) = self.originals_dir() else { return 0 };
        let budget = mb.saturating_mul(1 << 20);
        let all = held(&dir);
        let total: u64 = all.iter().map(|h| h.bytes).fold(0, u64::saturating_add);
        if total <= budget {
            return 0;
        }
        let target = budget / 100 * LEAVE;
        self.evict_to(st, all, total, target)
    }

    /// Delete every downloaded original this device doesn't need and the server has (Disk Space's "Remove downloaded
    /// originals"): the budget is not asked, and neither is "keep every original on this device". Returns how many
    /// originals went and the bytes they took.
    pub fn clear_downloaded_originals(&mut self) -> crate::Result<(usize, u64)> {
        let Some(dir) = self.originals_dir() else {
            return Err(crate::EngineError::Other("this library has no folder for downloaded originals".into()));
        };
        let Some(mut st) = self.sync.take() else { return Err(crate::EngineError::Other("this library isn't synced".into())) };
        let all = held(&dir);
        let total: u64 = all.iter().map(|h| h.bytes).fold(0, u64::saturating_add);
        let gone = self.evict_to(&mut st, all, total, 0);
        self.sync = Some(st);
        let left: u64 = held(&dir).iter().map(|h| h.bytes).fold(0, u64::saturating_add);
        Ok((gone, total.saturating_sub(left)))
    }

    /// Delete what is in `all`, longest unused first, until `total` is down to `target`.
    fn evict_to(&mut self, st: &mut SyncState, mut all: Vec<Held>, mut total: u64, target: u64) -> usize {
        // the photos whose original this device needs: kept offline, open, selected
        let mut need = self.offline_set(st);
        need.extend(self.selection.ids.iter().copied());
        need.extend(self.active());
        let pinned: HashSet<String> = need.iter().filter_map(|id| self.catalog.photo(*id)).filter_map(|p| blob_key(p)).collect();
        all.sort_by_key(|h| h.used);
        let mut gone = 0;
        for h in all {
            if total <= target {
                break;
            }
            let downloading = st.jobs.values().any(|j| matches!(j, Job::Get { key, .. } if *key == h.key));
            if pinned.contains(&h.key) || !st.uploaded.contains(&h.key) || downloading {
                continue;
            }
            if !self.remove_original(st, &h) {
                continue;
            }
            total = total.saturating_sub(h.bytes);
            gone += 1;
        }
        if gone > 0 {
            st.plan_gen += 1;
            st.planned = None;
        }
        gone
    }

    /// Keep the smart previews of photos not kept offline under their limit. The folder is measured on a thread of its own
    /// (a file each, thousands of them), and only when it may have grown past the limit: after opening the library, when the
    /// limit or what is kept offline changes, and once as much has come as there was room for.
    pub(super) fn limit_smart(&mut self, st: &mut SyncState, now: Instant) {
        if st.smart_room.is_some() {
            return;
        }
        let Some(budget) = st.config.smart_limit_mb().map(|mb| mb.saturating_mul(1 << 20)) else { return };
        let look = match st.smart_look.take() {
            Some(look) => look,
            None => {
                let Some(dir) = self.media.smart_dir.clone() else { return };
                match std::thread::Builder::new().name("lc-smart-sizes".into()).spawn(move || smart_files(&dir)) {
                    Ok(look) => look,
                    Err(e) => {
                        log::warn!("sync: could not measure the smart previews: {e}");
                        st.smart_room = Some(budget / 10);
                        return;
                    }
                }
            }
        };
        // (tests wait for it: they count steps, not time)
        if !cfg!(test) && !look.is_finished() {
            st.smart_look = Some(look);
            return;
        }
        let files = look.join().unwrap_or_default();
        st.smart_room = self.evict_smart(st, files, budget, now);
    }

    /// Delete smart previews of `files`, longest unused first, until those of photos not kept offline take no more than
    /// [`LEAVE`] percent of `budget`. Returns how many bytes may come before the next look (`None`: there is more to delete).
    fn evict_smart(&mut self, st: &mut SyncState, files: Vec<SmartFile>, budget: u64, now: Instant) -> Option<u64> {
        let sum = |bytes: &mut dyn Iterator<Item = u64>| bytes.fold(0, u64::saturating_add);
        // (all of them fit: no need to know whose they are)
        if let Some(room) = budget.checked_sub(sum(&mut files.iter().map(|f| f.bytes))) {
            return Some(room);
        }
        let mut spare = self.spare_smart(st, files);
        let mut held = sum(&mut spare.iter().map(|s| s.file.bytes));
        // (what is in use may be over the budget by itself: looked at again once a tenth of it has come)
        let room = |held: u64| Some(budget.saturating_sub(held).max(budget / 10));
        if held <= budget {
            return room(held);
        }
        let target = budget / 100 * LEAVE;
        spare.sort_by_key(|s| s.file.used);
        let mut gone = 0;
        for s in spare.into_iter().filter(|s| !s.in_use) {
            if held <= target || gone == PIECE {
                break;
            }
            // (an original deleted by hand: the preview is what is left of the photo here)
            let there = |p: &Photo| is_remote(p) || matches!(&p.source, Source::File { path } if Path::new(path).is_file());
            if !self.catalog.photo(s.id).is_some_and(|p| there(p)) || !self.remove_smart(st, s.id, &s.file.name) {
                continue;
            }
            held = held.saturating_sub(s.file.bytes);
            gone += 1;
            // (one fetched for a photo the grid never showed has no small preview: the grid would have nothing offline)
            let mini = self.catalog.photo(s.id).and_then(|p| self.preview_get(st, p, Blob::Mini, now));
            st.minis.extend(mini);
        }
        if gone > 0 {
            st.minis_left = None;
            log::info!("sync: {gone} smart previews over the limit removed");
        }
        if gone == PIECE { None } else { room(held) }
    }

    /// Those of `files` that may go: of photos not kept offline, and that come back when they are wanted.
    fn spare_smart(&self, st: &SyncState, files: Vec<SmartFile>) -> Vec<Spare> {
        let offline = self.offline_set(st);
        let mut in_use: HashSet<PhotoId> = self.selection.ids.iter().copied().chain(self.active()).chain(self.open_photo(st)).collect();
        in_use.extend(self.near_open(st));
        let library = self.library.as_ref().map(|l| l.dir.clone());
        let comes_back = |p: &Photo| match &p.source {
            _ if is_remote(p) => true,
            Source::File { path } => {
                p.origin.is_none()
                    && library.as_ref().is_some_and(|dir| Path::new(path).starts_with(dir))
                    && blob_key(p).is_some_and(|key| st.uploaded.contains(&key))
            }
            _ => false,
        };
        let mut files: HashMap<String, SmartFile> = files.into_iter().map(|f| (f.name.clone(), f)).collect();
        let mut spare: HashMap<String, Spare> = HashMap::new();
        // (a virtual copy shares its master's preview: what one of them keeps stays)
        let mut kept: HashSet<String> = HashSet::new();
        for p in self.catalog.photos() {
            let name = crate::smart::synced_file_name(p);
            if let Some(s) = spare.get_mut(&name) {
                s.in_use |= in_use.contains(&p.id);
            } else if let Some(file) = files.remove(&name) {
                spare.insert(name.clone(), Spare { file, id: p.id, in_use: in_use.contains(&p.id) });
            } else {
                continue;
            }
            if offline.contains(&p.id) || !comes_back(p) {
                kept.insert(name);
            }
        }
        spare.into_iter().filter(|(name, _)| !kept.contains(name)).map(|(_, s)| s).collect()
    }

    /// Delete the downloaded original `h` (the server has it: the caller has made sure) and give the photos that point at
    /// it back to the server. `false`: it could not be deleted and nothing changed.
    pub(super) fn remove_original(&mut self, st: &mut SyncState, h: &Held) -> bool {
        // the photos that point into this folder go back to being the server's
        let back: Vec<(Op, String)> = self
            .catalog
            .photos()
            .filter(|p| blob_key(p).as_deref() == Some(h.key.as_str()))
            .filter_map(|p| match &p.source {
                Source::File { path } if Path::new(path).starts_with(&h.dir) => Some((
                    Op::Relink {
                        id: p.id,
                        file_name: p.file_name.clone(),
                        source: Source::File { path: content_path(p)? },
                        format: None,
                        kind: None,
                        converted_from: None,
                    },
                    path.clone(),
                )),
                _ => None,
            })
            .collect();
        if let Err(e) = std::fs::remove_dir_all(&h.dir) {
            log::warn!("sync: can't remove the original {}: {e}", h.dir.display());
            return false;
        }
        for (op, old) in back {
            let id = match &op {
                Op::Relink { id, .. } => *id,
                _ => continue,
            };
            if self.catalog.apply(op.clone()).is_ok() {
                self.pending_log.push(op);
            }
            st.sizes.remove(&old);
            self.media.availability.forget(&old);
            self.media.forget(id);
        }
        st.want_originals.remove(&h.key);
        true
    }
}
