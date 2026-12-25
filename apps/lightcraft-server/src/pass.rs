//! One turn of a model over some of a user's photos, and whose fault it is when a photo fails.
//!
//! A photo a model can't take is filed in the [`crate::ledger`] and tried again later. A model that can't take any photo (a
//! damaged file, no memory left) must cost no photo its tries: a failure is held until the model has done something else,
//! and when nothing else comes, the model is given a plain grey picture. If it fails on that too, it is the model: no photo
//! is filed, and the work waits a while before it is tried again ([`crate::vision::Search::broke`]).

use std::time::Instant;

use lightcraft_raster::Rgba8;
use lightcraft_vision::{Error as VisionError, Key};

use crate::State;
use crate::counts::Ready;
use crate::ledger::Kind;
use crate::switch::Part;

/// Failures in a row before the model itself is tried.
const HELD_MAX: usize = 8;

/// Why a turn ended early.
#[derive(Debug)]
pub(crate) enum Stop {
    /// The model can't be loaded, or fails whatever it is given.
    Model(String),
    /// This user's photos or results can't be read or kept.
    User(String),
}

impl From<String> for Stop {
    fn from(e: String) -> Stop {
        Stop::User(e)
    }
}

/// A picture any model takes.
pub(crate) fn grey() -> Rgba8 {
    Rgba8::filled(64, 64, [128, 128, 128, 255])
}

/// A turn: what came of its photos.
pub(crate) struct Pass<'a> {
    st: &'a State,
    user: &'a str,
    part: Part,
    /// Tries the model on [`grey`].
    probe: &'a dyn Fn() -> Result<(), String>,
    /// Photos the model couldn't take since it last did one: their fault only if the model works.
    held: Vec<(Key, String, String)>,
    done: usize,
}

impl<'a> Pass<'a> {
    pub(crate) fn new(st: &'a State, user: &'a str, part: Part, probe: &'a dyn Fn() -> Result<(), String>) -> Pass<'a> {
        Pass { st, user, part, probe, held: Vec::new(), done: 0 }
    }

    pub(crate) fn kind(&self) -> Kind {
        Kind::Model(self.part)
    }

    /// Whether to take the next photos: not when the server stops, or an admin paused this work.
    pub(crate) fn goes_on(&self) -> bool {
        !self.st.vision.stopping() && self.st.vision.switch.may_run(self.part)
    }

    /// This photo's preview can't be read: that is no fault of the model. The preview is built again when its original is here.
    pub(crate) fn unreadable(&self, r: &Ready, why: &str) {
        unreadable(self.st, self.user, self.kind(), r, why);
    }

    /// The model did this photo in `secs`; `kept`: whether its result is.
    pub(crate) fn keep(&mut self, r: &Ready, kept: Result<(), VisionError>, secs: f64) -> Result<(), Stop> {
        match kept {
            Ok(()) => {}
            // (a full disk is not the photo's fault)
            Err(VisionError::Io(e)) => return Err(Stop::User(format!("what was found can't be kept: {e}"))),
            Err(e) => return self.failed(r, e.to_string()),
        }
        self.st.ledger.done(self.user, self.kind(), &r.key);
        self.st.vision.switch.record(self.part, self.user, 1, secs);
        self.st.vision.touch();
        self.done += 1;
        self.blame_photos();
        Ok(())
    }

    /// The model couldn't take this photo.
    pub(crate) fn failed(&mut self, r: &Ready, why: String) -> Result<(), Stop> {
        log::debug!("{}: {} failed on {}: {why}", self.user, self.part.key(), r.photo.file_name);
        self.held.push((r.key, r.photo.file_name.clone(), why));
        if self.held.len() >= HELD_MAX { self.judge() } else { Ok(()) }
    }

    /// The failures are the photos'.
    fn blame_photos(&mut self) {
        for (key, name, why) in self.held.drain(..) {
            self.st.ledger.failed(self.user, Kind::Model(self.part), key, &name, &why);
        }
    }

    /// Whose fault the failures held are.
    fn judge(&mut self) -> Result<(), Stop> {
        let Some((_, _, why)) = self.held.last() else { return Ok(()) };
        if let Err(e) = (self.probe)() {
            log::warn!("{} fails on every picture ({e}): it is tried again later", self.part.what());
            return Err(Stop::Model(format!("{} fails on every photo: {why}", self.part.what())));
        }
        self.blame_photos();
        Ok(())
    }

    /// The turn is over: how many photos were done.
    pub(crate) fn finish(mut self) -> Result<usize, Stop> {
        self.judge()?;
        Ok(self.done)
    }
}

/// `r`'s preview can't be read: filed for `kind`, and built again (while the photo has tries left, so that one that is
/// never right ends too).
pub(crate) fn unreadable(st: &State, user: &str, kind: Kind, r: &Ready, why: &str) {
    log::debug!("{user}: the preview {} can't be read: {why}", r.file.display());
    if st.ledger.failed(user, kind, r.key, &r.photo.file_name, &format!("its preview can't be read: {why}")) {
        st.folders.mend(st, user, &r.photo);
    }
}

/// What a model that takes a photo at a time does with one.
pub(crate) struct Look<'a, T> {
    pub part: Part,
    /// Long edge of the rendering it looks at.
    pub edge: usize,
    pub look: &'a dyn Fn(&Rgba8) -> Result<T, String>,
    pub keep: &'a dyn Fn(Key, T) -> Result<(), VisionError>,
}

/// Do `work`, a photo at a time. How many were done.
pub(crate) fn one_by_one<T>(st: &State, user: &str, work: &[Ready], m: &Look<T>) -> Result<usize, Stop> {
    let probe = || (m.look)(&grey()).map(drop);
    let mut pass = Pass::new(st, user, m.part, &probe);
    for r in work {
        if !pass.goes_on() {
            break;
        }
        let _alone = st.ledger.alone(user, pass.kind(), &r.key);
        let _turn = st.ledger.begin(user, pass.kind(), &[(r.key, &r.photo.file_name)]);
        let began = Instant::now();
        let img = match lightcraft_engine::vision::neutral_from_preview(&r.photo, &r.file, m.edge) {
            Ok(img) => img,
            Err(e) => {
                pass.unreadable(r, &e);
                continue;
            }
        };
        match (m.look)(&img) {
            Ok(found) => pass.keep(r, (m.keep)(r.key, found), began.elapsed().as_secs_f64())?,
            Err(e) => pass.failed(r, e)?,
        }
    }
    pass.finish()
}
