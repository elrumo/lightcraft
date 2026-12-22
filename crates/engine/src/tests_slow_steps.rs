//! Steps that take long get a line in the log (card #631): a command that takes [`SLOW_STEP`] or longer is logged
//! with its id and the library's counts, a fast one is not.

use std::sync::{Mutex, PoisonError};

use lightcraft_catalog::slow::{SLOW_STEP, TARGET};
use serde_json::Value;

use crate::Session;

/// Every slow-step line logged in this test binary (tests run side by side: each looks for its own step).
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.target() == TARGET
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            LINES.lock().unwrap_or_else(PoisonError::into_inner).push(r.args().to_string());
        }
    }
    fn flush(&self) {}
}

fn lines(what: &str) -> Vec<String> {
    static LOGGER: Capture = Capture;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
    LINES.lock().unwrap_or_else(PoisonError::into_inner).iter().filter(|l| l.contains(what)).cloned().collect()
}

#[test]
fn a_slow_command_is_logged_with_its_id_and_a_fast_one_is_not() {
    lines("");
    let mut s = Session::new();
    s.execute_fn("test.fastStep", |_| Ok(Value::Null)).unwrap();
    s.execute_fn("test.slowStep", |_| {
        std::thread::sleep(SLOW_STEP);
        Ok(Value::Null)
    })
    .unwrap();
    assert!(lines("test.fastStep").is_empty());
    let slow = lines("test.slowStep");
    assert_eq!(slow.len(), 1, "{slow:?}");
    assert!(slow[0].starts_with("command test.slowStep (0 photos, 0 selected) took "), "{slow:?}");
}
