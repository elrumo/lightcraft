//! The work a device does by itself, for hours sometimes, and how the person holds it back: finding people, indexing
//! the photos, preparing previews, bringing smart previews up to date, reading focus points, and each kind of work it does
//! for its sync server.
//!
//! A row of the activity stack that belongs to such work says so ([`crate::activity::TaskInfo::work`]). It can then be
//! - **paused** (`activity.pause`): it stops after the photo in hand and goes on once it is resumed;
//! - **stopped** (`activity.stop`): the same, meant to last: nothing starts it but the person;
//! - **resumed** (`activity.resume`), which also starts work that was stopped.
//!
//! Both are kept with the library (`prefs.json`), so they hold after the app is restarted, and nothing that was found is
//! lost: every one of these jobs takes the photos that are still missing when it starts. Work that is held has no row (it
//! isn't running: no spinner, nothing to keep a device awake for); [`Session::held_work`] lists it for the frontends to
//! show with its Resume.
//!
//! Work for the server (`helper:<part>`) is held by the helper's own state: a paused part stays this device's
//! (`vision.setHelperPaused`), a stopped one is given back to the server (`vision.setHelper` without it).
//!
//! One job the person asks for is paused too, as it takes hours for many photos: Rebuild Previews ([`REBUILD_PREVIEWS`]).
//! Only the job knows which photos those are, so the hold keeps the ones not begun. Stopped, it is over, like any job.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Session;

/// Looking for people in the photos on this device (`faces.pump`).
pub const PEOPLE: &str = "people";
/// The photo-understanding models looking at the library's photos (`vision.index`).
pub const INDEX: &str = "index";
/// The previews prepared in the background ([`crate::prep`]).
pub const PREVIEWS: &str = "previews";
/// Reading focus points (`focus.pump`).
pub const FOCUS: &str = "focus";
/// The smart previews that an older camera look or decoder made, built again once the library is open
/// (`refresh_stale_smart_previews`).
pub const SMART_PREVIEWS: &str = "smartPreviews";
/// Rebuild Previews (`sync.rebuildPreviews`): photos the person chose, for the sync server.
pub const REBUILD_PREVIEWS: &str = "rebuildPreviews";
/// The work done for the sync server: `helper:` and the part (`search`, `text`, `faces`, `sensitive`, `previews`).
pub const HELPER: &str = "helper:";

/// This device's own work: its key, and its row's kind and label.
const OWN: [(&str, &str, &str); 6] = [
    (PEOPLE, "faces", "Finding people"),
    (INDEX, "index", "Indexing photos"),
    (PREVIEWS, "previews", "Preparing photos in the background"),
    (FOCUS, "focus", "Reading focus points"),
    (SMART_PREVIEWS, "smartPreviews", "Building smart previews"),
    (REBUILD_PREVIEWS, "sync", "Rebuilding previews"),
];

/// How work that isn't running came to be held.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HeldState {
    /// The person paused it.
    Paused,
    /// The person stopped it.
    Stopped,
    /// The sync server does it, and hasn't answered: this device doesn't start on it meanwhile
    /// ([`Session::people_place`]).
    Server,
}

/// One held piece of work, as the frontends see it (`activity.list` → `held`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldWork {
    /// What `activity.resume {work}` takes.
    pub work: String,
    /// Its row's kind and label ([`crate::activity::TaskInfo`]).
    pub kind: &'static str,
    pub label: &'static str,
    pub state: HeldState,
    /// How far it was when it was held (`total` 0: not known).
    pub done: u64,
    pub total: u64,
}

/// A hold as it is saved.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Held {
    pub stopped: bool,
    pub done: u64,
    pub total: u64,
    /// The photos left to do, by id, of a job that nothing else says the photos of ([`REBUILD_PREVIEWS`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub photos: Vec<u64>,
}

/// The library's held work by key (`prefs.json` → `workHeld`). For the server's work only how far it was: whether it is
/// held is the helper's (see the module).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Holds(BTreeMap<String, Held>);

impl Holds {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// `prefs.json`'s, read leniently: a hold this build can't read is no hold, and the rest of the file is kept.
pub(crate) fn lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Holds, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).unwrap_or_default())
}

impl Session {
    /// Whether the person paused or stopped this device's own work `key`.
    pub fn work_held(&self, key: &str) -> bool {
        self.holds.0.contains_key(key)
    }

    /// Whether the person stopped it: some frontends show only what is paused, so what is stopped starts again where it is
    /// asked for.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn work_stopped(&self, key: &str) -> bool {
        self.holds.0.get(key).is_some_and(|h| h.stopped)
    }

    /// How far `key`'s row is now, else how far it was when it was held.
    fn work_progress(&self, key: &str) -> (u64, u64) {
        let row = self.activity.list().into_iter().find(|t| t.work == Some(key)).map(|t| (t.done, t.total));
        row.or_else(|| self.holds.0.get(key).map(|h| (h.done, h.total))).unwrap_or_default()
    }

    /// Pause (`stop`: stop) the work `key`: it ends after the photo in hand, keeps what it found, and doesn't start by
    /// itself again, not after a restart either, until [`Session::work_resume`].
    pub fn work_hold(&mut self, key: &str, stop: bool) -> Result<(), String> {
        if key == REBUILD_PREVIEWS {
            return self.hold_rebuild(stop);
        }
        let (done, total) = self.work_progress(key);
        let held = Held { stopped: stop, done, total, photos: Vec::new() };
        if let Some(part) = key.strip_prefix(HELPER) {
            if !self.vision_helper_parts().iter().any(|p| p == part) {
                return Err(format!("this device doesn't do `{part}` for a server"));
            }
            if stop {
                // (the server does it again)
                let rest: Vec<String> = self.vision_helper_parts().iter().filter(|p| *p != part).cloned().collect();
                self.holds.0.remove(key);
                return self.vision_helper_set(&rest).map(|_| ());
            }
            self.holds.0.insert(key.to_string(), held);
            let mut paused = self.vision.helper_paused.clone();
            if !paused.iter().any(|p| p == part) {
                paused.push(part.to_string());
            }
            return self.vision_helper_set_paused(&paused).map(|_| ());
        }
        let key = own(key)?.0;
        self.holds.0.insert(key.to_string(), held);
        self.work_end_run(key);
        self.save_prefs().map_err(|e| e.to_string())
    }

    /// The run of `key` that is going, if one is, ends after the photo in hand (the pumps of the others see the hold).
    fn work_end_run(&mut self, key: &str) {
        match key {
            INDEX => self.vision_hold_index(),
            #[cfg(not(target_arch = "wasm32"))]
            PEOPLE => self.faces.task = None,
            #[cfg(not(target_arch = "wasm32"))]
            SMART_PREVIEWS => {
                if let Some(run) = self.smart_refresh.take() {
                    run.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }

    /// [`Session::work_hold`] for Rebuild Previews. Paused, the photos not begun are kept in the hold; stopped, they are
    /// forgotten, as when any job is cancelled.
    #[cfg(not(target_arch = "wasm32"))]
    fn hold_rebuild(&mut self, stop: bool) -> Result<(), String> {
        if stop {
            self.sync_rebuild_cancel();
            self.holds.0.remove(REBUILD_PREVIEWS);
        } else if let Some(held) = self.sync_rebuild_hold() {
            // (only the photos in hand left: it ends by itself in a moment, with nothing to go on with)
            if !held.photos.is_empty() {
                self.holds.0.insert(REBUILD_PREVIEWS.into(), held);
            }
        } else if !self.work_held(REBUILD_PREVIEWS) {
            return Err("no previews are being rebuilt".into());
        }
        self.save_prefs().map_err(|e| e.to_string())
    }

    #[cfg(target_arch = "wasm32")]
    fn hold_rebuild(&mut self, _: bool) -> Result<(), String> {
        Err("previews are built again by the apps, not in a browser".into())
    }

    /// The photos a paused Rebuild Previews has left and how far it was, taken out of the hold to go on with.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn take_held_rebuild(&mut self) -> Option<Held> {
        self.holds.0.remove(REBUILD_PREVIEWS)
    }

    /// Take up the work `key` again, paused or stopped (nothing to do when it is neither). For work the server got back
    /// ([`Session::work_hold`]) this device takes it over again.
    pub fn work_resume(&mut self, key: &str) -> Result<(), String> {
        if let Some(part) = key.strip_prefix(HELPER) {
            self.holds.0.remove(key);
            let mut parts = self.vision_helper_parts().to_vec();
            if !parts.iter().any(|p| p == part) {
                parts.push(part.to_string());
                return self.vision_helper_set(&parts).map(|_| ());
            }
            let paused: Vec<String> = self.vision.helper_paused.iter().filter(|p| *p != part).cloned().collect();
            return self.vision_helper_set_paused(&paused).map(|_| ());
        }
        let key = own(key)?.0;
        #[cfg(not(target_arch = "wasm32"))]
        if key == REBUILD_PREVIEWS && self.work_held(key) {
            // (asked for again, with no photos but the hold's: it stays held when that can't be done, signed out)
            return self.sync_rebuild_previews(&[]).map(|_| ()).map_err(|e| e.to_string());
        }
        if !self.work_release(key) {
            return Ok(());
        }
        match key {
            INDEX => self.vision_resume_index(),
            #[cfg(not(target_arch = "wasm32"))]
            SMART_PREVIEWS => drop(crate::cmd::previews::refresh_stale_smart_previews(self)),
            _ => {}
        }
        self.save_prefs().map_err(|e| e.to_string())
    }

    /// Something the person asked for starts `key` itself (Index Photos, switching recognition on): the hold goes, and is
    /// saved. A preferences file that can't be written is only logged: the work is what was asked for.
    pub(crate) fn work_asked_for(&mut self, key: &str) {
        if self.work_release(key)
            && let Err(e) = self.save_prefs()
        {
            log::warn!("{key}: {e}");
        }
    }

    /// Forgets the hold on `key`; whether there was one.
    fn work_release(&mut self, key: &str) -> bool {
        let Some(held) = self.holds.0.remove(key) else { return false };
        #[cfg(not(target_arch = "wasm32"))]
        match key {
            // (the bar goes on from where it was, not from nothing)
            PEOPLE => self.faces.resume(held.total),
            FOCUS => self.focus_scan.start_again(),
            SMART_PREVIEWS => self.activity.work_goal(key, held.total),
            _ => {}
        }
        let _ = held;
        true
    }

    /// The work that is held: paused or stopped by the person, or left to a server that doesn't answer.
    pub fn held_work(&self) -> Vec<HeldWork> {
        let mut out = Vec::new();
        for (work, kind, label) in OWN {
            let on = match work {
                PEOPLE => self.finds_people_here() != Some(false),
                INDEX => self.vision_has_models() != Some(false),
                REBUILD_PREVIEWS => self.sync.as_ref().is_some_and(|st| st.signed_in()),
                _ => true,
            };
            if !on {
                continue;
            }
            if let Some(h) = self.holds.0.get(work) {
                let state = if h.stopped { HeldState::Stopped } else { HeldState::Paused };
                out.push(HeldWork { work: work.into(), kind, label, state, done: h.done, total: h.total });
            } else if work == PEOPLE && self.waits_for_the_servers_people() {
                out.push(HeldWork { work: work.into(), kind, label, state: HeldState::Server, done: 0, total: 0 });
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        for part in crate::vision::HelperPart::ALL.into_iter().filter(|p| self.vision.helper_paused.iter().any(|h| h == p.key())) {
            let h = self.holds.0.get(part.work()).cloned().unwrap_or_default();
            out.push(HeldWork {
                work: part.work().into(),
                kind: "helper",
                label: part.label(),
                state: HeldState::Paused,
                done: h.done,
                total: h.total,
            });
        }
        out
    }
}

/// This device's own work called `key`.
fn own(key: &str) -> Result<(&'static str, &'static str, &'static str), String> {
    OWN.into_iter().find(|o| o.0 == key).ok_or_else(|| {
        format!("`{key}` is not work that can be paused (people, index, previews, focus, smartPreviews, rebuildPreviews, helper:<part>)")
    })
}

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests;
