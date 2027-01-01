//! Find Similar Photos in the background. Comparing what the photos show asks the library's server on a device that
//! has no description vectors, and comparing their look reads every photo of the library the first time, which on the
//! thread of a UI or the engine left everything else waiting for as long as that took: hours in a library of tens of
//! thousands of raws (issue #3468). It is done on a worker thread instead, under a row in the activity stack that
//! counts the photos read and can stop. What was read before a stop is kept, so the next search goes on from there.
//!
//! [`prepare`] splits a search into what the worker does ([`Work`]) and what the session does with it ([`Finish`]);
//! the egui app runs the two as one of its tasks, and the engine host as a [`Running`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use lightcraft_engine::activity::{Cancel, TaskGuard, TaskHandle};
use lightcraft_engine::cmd::similar;
use lightcraft_engine::{Session, guard};
use serde_json::Value;

/// The activity stack's label (the menu item's name).
pub const LABEL: &str = "Find Similar Photos";
/// The kind of its row.
pub const KIND: &str = similar::KIND;

const COMMAND: &str = "library.findSimilar";

/// How a search ended.
#[derive(Debug)]
pub enum End {
    /// The command's answer.
    Found(Value),
    /// Nothing was asked of the view any more: why.
    Dropped(&'static str),
    Failed(String),
}

/// What a worker thread does: ask who knows what the photos show, or read the photos.
pub struct Work {
    reads: similar::Reads,
    cancel: Arc<AtomicBool>,
}

/// What [`Work::run`] found, for [`Finish::apply`].
pub struct Measured(Result<similar::Found, String>);

/// What the session does with what the worker found.
pub struct Finish {
    search: similar::Search,
    library: u64,
    cancel: Arc<AtomicBool>,
}

/// The search `p` asks for, ready to run, or why it can't start (one is running, no photo, nothing to go by).
pub fn prepare(session: &mut Session, p: &Value) -> Result<(Work, Finish), String> {
    similar::no_search_running(session).map_err(|why| format!("{COMMAND}: {why}"))?;
    let (search, reads) = similar::plan(session, p).map_err(|e| e.to_string())?;
    let cancel = Arc::new(AtomicBool::new(false));
    Ok((Work { reads, cancel: cancel.clone() }, Finish { search, library: session.library_generation(), cancel }))
}

impl Work {
    /// How many photos (by content) it reads at most.
    pub fn count(&self) -> usize {
        self.reads.len()
    }

    /// What stops it, for its activity row.
    pub fn cancel(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    /// Do it (blocking), counting on the activity row.
    pub fn run(self, row: &TaskHandle) -> Measured {
        let Work { reads, cancel } = self;
        Measured(guard::catch(LABEL, || similar::measure(reads, &cancel, &|done, total| row.progress(done as u64, total as u64))))
    }
}

impl Finish {
    /// Keep what was read and, unless the search was stopped or another library opened since, show what it found.
    pub fn apply(self, session: &mut Session, measured: Measured) -> End {
        if session.library_generation() != self.library {
            return End::Dropped("another library was opened before the search ended");
        }
        let mut found = match measured.0 {
            Ok(found) => found,
            Err(e) => return End::Failed(e),
        };
        similar::keep(session, &mut found);
        if self.cancel.load(Ordering::Relaxed) {
            return End::Dropped("the search was stopped");
        }
        match session.execute_fn(COMMAND, |s| similar::apply(s, &self.search, &found)) {
            Ok(answer) => End::Found(answer),
            Err(e) => End::Failed(e.to_string()),
        }
    }
}

/// Another library was opened: stop a search of the one before, which has nothing left to find (it
/// could go on reading for hours). Its row goes when the photo being read is done.
pub fn library_changed(session: &Session) {
    for row in session.activity.list().into_iter().filter(|r| r.kind == KIND) {
        // (a row that has just ended can't be stopped: nothing to do)
        let _ = session.activity.cancel(row.id);
    }
}

/// A search on a worker thread of its own.
pub struct Running {
    finish: Option<Finish>,
    rx: Receiver<Measured>,
    /// Its activity row; goes with the search.
    _guard: TaskGuard,
}

impl Running {
    pub fn start(session: &mut Session, p: &Value) -> Result<Running, String> {
        let (work, finish) = prepare(session, p)?;
        let guard = session.activity.start(KIND, LABEL, Cancel::Flag(work.cancel()));
        let (row, (tx, rx)) = (guard.handle(), channel());
        let job = move || {
            let _ = tx.send(work.run(&row));
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::Builder::new().name("find-similar".into()).spawn(job).map_err(|e| format!("{LABEL}: could not start: {e}"))?;
        #[cfg(target_arch = "wasm32")]
        job();
        Ok(Running { finish: Some(finish), rx, _guard: guard })
    }

    /// Once it is over: how it ended, with the view set to what it found.
    pub fn poll(&mut self, session: &mut Session) -> Option<End> {
        let measured = match self.rx.try_recv() {
            Ok(m) => m,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => return Some(End::Failed("the search stopped unexpectedly".into())),
        };
        Some(self.finish.take().map_or(End::Dropped("the search has ended"), |f| f.apply(session, measured)))
    }
}
