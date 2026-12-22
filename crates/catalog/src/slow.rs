//! Steps that take long get a line in the log, with their name and time, so a person's log shows where the time went
//! (a library that opens slowly, sliders that stop answering). The steps that every caller passes through call
//! [`note`]: commands (`Session::run_command`), library saves (`Session::persist`), the catalog log's disk writes
//! and the sync loop's steps (`Session::sync_tasks`, `Session::sync_done`). A line names the step and counts (photos,
//! changes, bytes), never a path, a name or a place.

use std::fmt::Arguments;
use std::time::Duration;

/// A step this long or longer is logged.
pub const SLOW_STEP: Duration = Duration::from_millis(250);

/// The log target of those lines.
pub const TARGET: &str = "lightcraft::slow";

/// Log `what` (the step, and counts that help find a stall) when it `took` [`SLOW_STEP`] or longer. Nothing is
/// formatted below it.
pub fn note(took: Duration, what: Arguments<'_>) {
    if took >= SLOW_STEP {
        log::warn!(target: TARGET, "{what} took {} ms", took.as_millis());
    }
}

/// Tests: every slow-step line logged in this test binary, on any thread (the catalog log's thread too). Tests run
/// side by side, so each looks for its own step (a name or a count only it uses).
#[cfg(test)]
pub(crate) mod capture {
    use std::sync::{Mutex, PoisonError};

    struct Capture;

    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    impl log::Log for Capture {
        fn enabled(&self, m: &log::Metadata) -> bool {
            m.target() == super::TARGET
        }
        fn log(&self, r: &log::Record) {
            if self.enabled(r.metadata()) {
                LINES.lock().unwrap_or_else(PoisonError::into_inner).push(r.args().to_string());
            }
        }
        fn flush(&self) {}
    }

    /// Start capturing (once per binary; again: nothing).
    pub(crate) fn start() {
        static LOGGER: Capture = Capture;
        if log::set_logger(&LOGGER).is_ok() {
            log::set_max_level(log::LevelFilter::Warn);
        }
    }

    /// The lines that contain `what`.
    pub(crate) fn lines(what: &str) -> Vec<String> {
        LINES.lock().unwrap_or_else(PoisonError::into_inner).iter().filter(|l| l.contains(what)).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_step_is_logged_and_a_fast_one_is_not() {
        capture::start();
        note(Duration::from_millis(10), format_args!("command fast.one"));
        note(SLOW_STEP, format_args!("command slow.one ({} photos)", 3));
        assert!(capture::lines("fast.one").is_empty());
        assert_eq!(capture::lines("slow.one"), vec![format!("command slow.one (3 photos) took {} ms", SLOW_STEP.as_millis())]);
    }
}
