//! Keeping the originals downloaded from the server under a size budget
//! ([`SyncConfig::originals_budget_mb`](super::SyncConfig::originals_budget_mb)): the ones used
//! longest ago go first, and a photo whose original goes is the server's again (its smart and mini
//! previews stay; Download Originals brings the original back).
//!
//! Only files this folder holds are ever deleted — `<library>/sync/originals/<hash>/…`, which
//! sync made — and only when the server has the photo's original (so a deletion never loses the
//! last copy). A photo that is open, selected or kept offline keeps its original.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use lightcraft_catalog::{Op, Source};

use super::{Job, SyncState, blob_key, content_path};
use crate::Session;

/// What eviction leaves of the budget, so it doesn't run again after the next download.
const LEAVE: u64 = 90;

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

impl Session {
    /// The photo being worked on has been used now: its original (if downloaded) is the last to go.
    pub(super) fn touch_active_original(&mut self, st: &mut SyncState) {
        let active = self.active();
        if active == st.touched {
            return;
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
