//! Every photo renders with the latest process (`docs/process-versions.md` → Automatic update): a photo on an older one
//! is moved to it when the library opens and when another device's changes arrive, unless a developer pinned it to that
//! process (`develop.setProcess`). A photo left on V5 drew Highlights and Shadows by the old window, which on a dark frame
//! barely moved them, while the photos beside it, imported later on V9, answered as Lightroom does.

use std::sync::Arc;

use lightcraft_catalog::{Op, PhotoId};
use lightcraft_develop::{DevelopSettings, ProcessVersion};

use crate::Session;

/// Photos moved per op written to the log.
pub(crate) const CHUNK: usize = 1000;
/// Photos a synced library moves per sync tick: small, as the tick runs on the thread that answers the app's commands
/// (pieces of 1,000 held a tap on a photo, then the loupe and the info panel, on a phone, 0.8.5).
pub(crate) const PIECE: usize = 100;

impl Session {
    /// Moves every photo on an older rendering process than [`ProcessVersion::LATEST`] to it, as LightCraft's own
    /// bookkeeping (saved but not synced: each device moves its own copy, and the server's keeps its process until an edit
    /// carries the latest; not an undo step, no History entry, its edit time kept: the process is not an edit). Photos pinned to the process they are on (`develop.setProcess`) stay; a pin whose photo is gone or has
    /// moved off it since (Reset, Update to Current Process, an undo) is dropped. Returns how many photos moved.
    pub(crate) fn update_outdated_processes(&mut self) -> usize {
        self.update_outdated_processes_upto(usize::MAX)
    }

    /// [`Session::update_outdated_processes`] for at most `limit` photos: a synced library's piece
    /// ([`Session::process_update_step`]).
    pub(crate) fn update_outdated_processes_upto(&mut self, limit: usize) -> usize {
        let before = self.process_pins.len();
        let catalog = &self.catalog;
        self.process_pins.retain(|id, v| catalog.photo(*id).is_some_and(|p| p.develop.process == *v));
        if self.process_pins.len() != before
            && let Err(e) = self.save_prefs()
        {
            log::warn!("process: {e}");
        }
        let pins = &self.process_pins;
        let ids: Vec<PhotoId> =
            self.catalog.photos().filter(|p| p.develop.process.is_outdated() && !pins.contains_key(&p.id)).map(|p| p.id).take(limit).collect();
        let mut moved = 0;
        // (in pieces, each written to the log before the next: a library of 200,000 photos on V1 is one op per photo, and
        // as one batch the copies of every photo's settings it holds until written cost hundreds of MB, too much on a phone)
        for chunk in ids.chunks(CHUNK) {
            let ops: Vec<Op> = chunk
                .iter()
                .filter_map(|id| self.catalog.photo(*id))
                .map(|p| Op::SetDevelop {
                    id: p.id,
                    settings: Arc::new(DevelopSettings { process: ProcessVersion::LATEST, ..(*p.develop).clone() }),
                    label: "Update to Current Process".into(),
                    edited: p.edited.clone(),
                })
                .collect();
            let n = ops.len();
            // (applied here only, not queued for the server: a move is bookkeeping every device does for itself, and
            // queued it carried each photo's whole settings, 669 MB for 228,000 photos, written at every save, HB-627)
            let op = Op::Batch { ops };
            if let Err(e) = self.catalog.apply(op.clone()) {
                log::warn!("process: can't move {n} photo(s) to the current process: {e}");
                break;
            }
            self.pending_log.push(op);
            moved += n;
            if ids.len() > CHUNK
                && let Err(e) = self.persist()
            {
                log::warn!("process: {e}");
            }
        }
        if moved > 0 {
            log::info!("process: {moved} photo(s) moved to the current process (version {})", ProcessVersion::LATEST.0);
        }
        // (and a log that long folded into a snapshot)
        if ids.len() > CHUNK {
            self.compact_soon();
        }
        moved
    }

    /// Pins photo `id` to `process` (a developer's choice, `develop.setProcess`): the automatic update leaves it there.
    /// The latest process needs no pin.
    pub(crate) fn pin_process(&mut self, id: PhotoId, process: ProcessVersion) {
        let changed = if process == ProcessVersion::LATEST {
            self.process_pins.remove(&id).is_some()
        } else {
            self.process_pins.insert(id, process) != Some(process)
        };
        if changed && let Err(e) = self.save_prefs() {
            log::warn!("process: {e}");
        }
    }
}
