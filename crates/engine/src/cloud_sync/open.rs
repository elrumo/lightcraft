//! The photo on screen comes first (HB-1027). However many files wait, and whatever is on its way already, the photo a
//! person has just opened is asked for at once: its small preview (something to look at in a moment) together with its
//! smart preview, then its original, in places of their own beside the [`super::BLOB_PARALLEL`] everything else shares.
//! When those are taken too, a big download under way is stopped for it and goes on later from where it was. Next come
//! the smart previews of the photos beside it, then what the grid shows, then the rest.
//!
//! Which photo that is: the one the frontend says it has open ([`Session::sync_show`], which also says that none is), or
//! the active photo for a frontend that doesn't say. Moving on to another photo gives the place to that one.

use lightcraft_catalog::{Photo, PhotoId};
use serde_json::{Value, json};
use web_time::Instant;

use super::offline::{Connection, Kept, Stage};
use super::{BLOB_PARALLEL, Blob, Job, SyncState, Task, blob_key};
use crate::Session;

/// Places for the open photo's files beside [`BLOB_PARALLEL`].
const OPEN_PLACES: usize = 2;
/// The most transfers at once when nothing can be stopped to make room.
const PLACES_MAX: usize = 12;
/// Photos beside the open one whose smart previews come next.
const NEAR_MAX: usize = 4;

/// The photo a frontend has on screen (`None`: none, the grid shows) and the ones beside it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Focus {
    pub open: Option<PhotoId>,
    pub near: Vec<PhotoId>,
}

impl SyncState {
    /// The transfers under way, without those told to stop.
    pub(super) fn running_jobs(&self) -> impl Iterator<Item = &Job> {
        self.jobs.iter().filter(|(id, _)| !self.stopping.contains(id)).map(|(_, j)| j)
    }

    pub(super) fn running(&self) -> usize {
        self.running_jobs().count()
    }

    /// Stop the download with task id `id` at its next bytes; what it was for is planned again when it is still wanted.
    fn stop(&mut self, id: u64) {
        self.stopping.insert(id);
        #[cfg(not(target_arch = "wasm32"))]
        super::flow::stop(id);
        self.plan_gen += 1;
    }
}

impl Session {
    /// The frontend shows `open` on its photo screen, with `near` beside it (the next page first), or no photo.
    /// The view holds its photos meanwhile ([`Session::hold_for_open_photo`]).
    pub fn sync_show(&mut self, open: Option<PhotoId>, near: Vec<PhotoId>) {
        self.hold_for_open_photo(open.is_some());
        if let Some(st) = self.sync.as_mut() {
            st.focus = Some(Focus { open, near });
        }
    }

    /// The photo on screen, whose files come first.
    pub(super) fn open_photo(&self, st: &SyncState) -> Option<PhotoId> {
        match &st.focus {
            Some(f) => f.open.filter(|id| self.catalog.photo(*id).is_some()),
            None => self.active(),
        }
    }

    /// Another photo is on screen: what its files waited for is over (they are asked for now), and a photo with nothing to
    /// show doesn't wait for the server's next turn either.
    pub(super) fn note_open(&self, st: &mut SyncState) {
        let open = self.open_photo(st);
        if open == st.opened {
            return;
        }
        st.opened = open;
        let Some(p) = open.and_then(|id| self.catalog.photo(id)) else { return };
        let Some(key) = self.remote_key(p) else { return };
        st.building.remove(&key);
        if st.blob_retry.remove(&key).is_some() {
            st.plan_gen += 1;
        }
        let shown = st.have.as_ref().is_some_and(|have| {
            let n = self.proxy_names(p, &key, have);
            n.has_smart || n.has_mini
        });
        if !shown {
            st.retry_at = None;
        }
    }

    /// The photos beside the open one, as the frontend named them. (One that never says what is open has none: its active
    /// photo may only be the one selected in the grid, and those beside it nobody asked for.)
    pub(super) fn near_open(&self, st: &SyncState) -> Vec<PhotoId> {
        st.focus.as_ref().filter(|f| f.open.is_some()).map(|f| f.near.iter().copied().take(NEAR_MAX).collect()).unwrap_or_default()
    }

    /// What the open photo still needs, the first to be shown first: its small preview when it has none, its smart
    /// preview, then its original ([`Session::open_original_get`]).
    fn open_jobs(&self, st: &SyncState, now: Instant) -> Vec<Job> {
        let Some(p) = self.open_photo(st).and_then(|id| self.catalog.photo(id)) else { return Vec::new() };
        self.jobs_for(st, p, now)
    }

    fn jobs_for(&self, st: &SyncState, p: &Photo, now: Instant) -> Vec<Job> {
        [self.preview_get(st, p, Blob::Mini, now), self.preview_get(st, p, Blob::Smart, now), self.open_original_get(st, p, now)]
            .into_iter()
            .flatten()
            .collect()
    }

    /// Start what the open photo needs, whatever else runs.
    pub(super) fn start_open(&mut self, st: &mut SyncState, now: Instant, tasks: &mut Vec<Task>) {
        if st.config.leaving {
            return;
        }
        for job in self.open_jobs(st, now) {
            let target = job.target();
            if st.running_jobs().any(|j| j.target() == target) {
                continue;
            }
            // (told to stop a moment ago, when another photo was open: asked for again once it has)
            if st.jobs.values().any(|j| j.target() == target) || !self.make_room(st) {
                continue;
            }
            self.start_job(st, job, tasks);
        }
    }

    /// A place for one more file of the open photo: stops a download that isn't its when all are taken. An original first
    /// (it takes the most of the line and goes on from where it was), then a preview.
    fn make_room(&self, st: &mut SyncState) -> bool {
        if st.running() < BLOB_PARALLEL + OPEN_PLACES {
            return true;
        }
        let open = self.open_photo(st);
        let other = |blobs: &[Blob]| {
            st.jobs
                .iter()
                .filter(|(id, _)| !st.stopping.contains(id))
                .find(|(_, j)| matches!(j, Job::Get { blob, id, .. } if blobs.contains(blob) && Some(*id) != open))
                .map(|(id, _)| *id)
        };
        match other(&[Blob::Original]).or_else(|| other(&[Blob::Smart, Blob::Mini])) {
            Some(id) => {
                st.stop(id);
                true
            }
            None => st.jobs.len() < PLACES_MAX,
        }
    }

    /// Is a preview of the open photo on its way? (Nothing big starts beside it.)
    pub(super) fn open_preview_running(&self, st: &SyncState) -> bool {
        let Some(open) = self.open_photo(st) else { return false };
        st.running_jobs().any(|j| matches!(j, Job::Get { blob: Blob::Mini | Blob::Smart, id, .. } if *id == open))
    }

    /// The smart previews of the photos beside the open one, then (none being open on the frontend's photo screen) what
    /// the active photo needs.
    pub(super) fn near_jobs(&self, st: &SyncState, now: Instant) -> Vec<Job> {
        let near = self.near_open(st).into_iter().filter_map(|id| self.preview_get(st, self.catalog.photo(id)?, Blob::Smart, now));
        let closed = st.focus.as_ref().is_some_and(|f| f.open.is_none());
        let active = self.active().filter(|_| closed).and_then(|id| self.catalog.photo(id));
        near.chain(active.map(|p| self.jobs_for(st, p, now)).unwrap_or_default()).collect()
    }

    /// Stop the downloads under way that nothing wants any more (an album paused or taken out of offline use).
    pub(super) fn stop_unwanted(&self, st: &mut SyncState) {
        if !st.jobs.values().any(|j| matches!(j, Job::Get { blob: Blob::Smart | Blob::Original, .. })) {
            return;
        }
        let Kept { smart, originals } = self.offline_kept(&st.config, true);
        let mut near = self.near_open(st);
        near.extend(self.open_photo(st));
        near.extend(self.active());
        let keys = |ids: &mut dyn Iterator<Item = PhotoId>| -> std::collections::HashSet<String> {
            ids.filter_map(|id| self.catalog.photo(id)).filter_map(|p| blob_key(p)).collect()
        };
        let smart = keys(&mut smart.into_iter().chain(near.iter().copied()));
        let originals = keys(&mut originals.into_iter().chain(near));
        let unwanted: Vec<u64> = st
            .jobs
            .iter()
            .filter(|(_, j)| match j {
                Job::Get { key, blob: Blob::Smart, .. } => !smart.contains(key),
                Job::Get { key, blob: Blob::Original, .. } => {
                    !st.config.store_originals && !originals.contains(key) && !st.want_originals.contains(key)
                }
                _ => false,
            })
            .map(|(id, _)| *id)
            .collect();
        for id in unwanted {
            st.stop(id);
        }
    }

    /// Where the preview of a synced photo with nothing to show on this device stands, for a photo screen that has to say
    /// something: `{state}` of `coming`, `building` (the server is making it), `notUploaded` (the device that has the photo
    /// hasn't sent it), `cantPreview` (the server can't make one), `offline` (no answer from the server), `error` (the
    /// server refuses), `paused`, `signedOut`, `noSpace` (this device is full) or `failed`, with the `error` in words. `None`:
    /// there is something to show, or the photo is this device's own.
    pub fn sync_preview_status(&self, id: PhotoId) -> Option<Value> {
        let st = self.sync.as_ref()?;
        let p = self.catalog.photo(id)?;
        let key = self.remote_key(p).filter(|_| self.synced_tier(p) == Some(0))?;
        let failure = st.failures.get(&key);
        let running = st.running_jobs().any(|j| matches!(j, Job::Get { key: k, .. } if *k == key));
        let (state, error) = match (st.connection(), failure) {
            (Connection::SignedOut, _) => ("signedOut", None),
            (Connection::Paused, _) => ("paused", None),
            // (what the server said of this photo is known, whether it answers now or not)
            (_, Some(f)) if f.stage == Stage::NotUploaded => ("notUploaded", None),
            (_, Some(f)) if f.stage == Stage::CantPreview && !running && self.open_original_get(st, p, Instant::now()).is_none() => {
                ("cantPreview", None)
            }
            (Connection::Offline, _) if !running => ("offline", st.error.clone()),
            (Connection::Error, _) if !running => ("error", st.error.clone()),
            (_, Some(f)) if f.stage == Stage::NoSpace => ("noSpace", None),
            (_, Some(f)) if !running => ("failed", Some(f.error.clone())),
            _ if st.building.contains_key(&key) => ("building", None),
            _ => ("coming", None),
        };
        Some(match error {
            Some(e) => json!({"state": state, "error": e}),
            None => json!({"state": state}),
        })
    }
}
