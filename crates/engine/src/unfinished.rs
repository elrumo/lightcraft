//! What was under way when the app closed goes on at the next launch (`unfinished.json` in the library's folder).
//!
//! Two things are kept, for the open library only:
//! - the jobs that can be asked again ([`crate::activity::TaskGuard::set_request`]) and those waiting in line, as the
//!   [`Request`] each is: they are put back in line, and skip what they had done;
//! - how many photos each kind of the device's own work ([`crate::work`]) has in all, so that its bar goes on from where
//!   it was. That work starts again by itself and keeps what it found, so nothing else of it is needed.
//!
//! The file is written when that changes (a job starts, ends, joins the line), not only on quit: a crash, or a phone
//! ending the app, loses nothing either. A job that is cancelled is forgotten.
//!
//! A job that brings the app down must not do so at every launch: [`MAX_CRASHES`] launches in a row that ended without
//! the app being left or quit ([`Session::settle_unfinished`]) and the jobs are given up.
//!
//! Only a session that takes the work up again ([`Session::resume_unfinished`]: the apps) writes the file; a command
//! line tool that opens the library leaves it alone.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Session;
use crate::activity::{Lane, Request};

pub(crate) const FILE: &str = "unfinished.json";
/// Launches in a row that may end in a crash with jobs taken up again, before those are given up.
const MAX_CRASHES: u32 = 2;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Unfinished {
    /// Launches in a row since the app was last left or quit, this one included.
    launches: u32,
    tasks: Vec<Task>,
    work: BTreeMap<String, u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Task {
    kind: String,
    label: String,
    request: Request,
}

/// What the file holds, told by the tasks' ids (their requests can name every photo of the library).
#[derive(Debug, Default)]
pub(crate) struct Saved {
    /// This session keeps the file.
    on: bool,
    launches: u32,
    tasks: Vec<u64>,
    work: BTreeMap<String, u64>,
}

impl Session {
    /// Go on with what the open library's last launch left unfinished, and keep what this one leaves. For an app, once
    /// its library is open. A file that can't be read is no work left, and is replaced.
    pub fn resume_unfinished(&mut self) {
        let Some(lib) = self.library.as_mut().filter(|l| l.on_disk) else { return };
        let left = match lib.files.read(FILE) {
            Ok(Some(bytes)) => serde_json::from_slice::<Unfinished>(&bytes).unwrap_or_else(|e| {
                log::warn!("library: {FILE}: {e}");
                Unfinished::default()
            }),
            Ok(None) => Unfinished::default(),
            Err(e) => {
                log::warn!("library: {FILE}: {e}");
                Unfinished::default()
            }
        };
        self.activity.set_goals(left.work);
        let given_up = left.launches > MAX_CRASHES;
        if given_up && !left.tasks.is_empty() {
            log::warn!("library: {} unfinished task(s) given up: the app ended with them {} times in a row", left.tasks.len(), left.launches);
        }
        for t in left.tasks.into_iter().filter(|_| !given_up) {
            let Some(kind) = Lane::kind_named(&t.kind) else { continue };
            log::info!("{}: goes on from the last launch", t.request.command);
            if let Err(e) = self.activity.enqueue(kind, &t.label, t.request) {
                log::warn!("library: {FILE}: {e}");
            }
        }
        self.unfinished = Saved { on: true, launches: if given_up { 1 } else { left.launches.saturating_add(1) }, ..Default::default() };
        // (now, before any of it runs: a crash from here on counts)
        let tasks = self.activity.repeatable();
        if given_up || !tasks.is_empty() {
            self.write_unfinished(tasks, self.activity.goals());
        }
    }

    /// The app is left, or quits: it did not crash with what it took up again.
    pub fn settle_unfinished(&mut self) {
        if !self.unfinished.on || std::mem::take(&mut self.unfinished.launches) == 0 {
            return;
        }
        let tasks = self.activity.repeatable();
        if !tasks.is_empty() {
            self.write_unfinished(tasks, self.activity.goals());
        }
    }

    /// Write the file when what is under way has changed. Called often: it compares ids, and writes only then.
    pub(crate) fn save_unfinished(&mut self) {
        if !self.unfinished.on {
            return;
        }
        let (tasks, work) = (self.activity.repeatable(), self.activity.goals());
        if tasks != self.unfinished.tasks || work != self.unfinished.work {
            self.write_unfinished(tasks, work);
        }
    }

    fn write_unfinished(&mut self, tasks: Vec<u64>, work: BTreeMap<String, u64>) {
        let Some(lib) = self.library.as_mut().filter(|l| l.on_disk) else { return };
        let left = Unfinished {
            launches: self.unfinished.launches,
            tasks: self.activity.requests(&tasks).into_iter().map(|(kind, label, request)| Task { kind: kind.into(), label, request }).collect(),
            work: work.clone(),
        };
        let written = serde_json::to_vec(&left).map_err(std::io::Error::other).and_then(|v| lib.files.write_atomic(FILE, &v));
        if let Err(e) = written {
            log::warn!("library: {FILE}: {e}");
        }
        // (a file that couldn't be written is tried again at the next change, not at every look)
        (self.unfinished.tasks, self.unfinished.work) = (tasks, work);
    }

    /// The library closes: the file holds what is under way now, whatever ends from here on.
    pub(crate) fn close_unfinished(&mut self) {
        self.settle_unfinished();
        self.save_unfinished();
        self.unfinished.on = false;
    }
}
