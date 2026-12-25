//! Steps that take long get a line in the log (card #631): a command that takes [`SLOW_STEP`] or longer is logged
//! with its id and the library's counts, a fast one is not.

use lightcraft_catalog::slow::SLOW_STEP;
use serde_json::Value;

use crate::Session;

/// The records logged on this thread while `f` runs. A process has one logger and the engine's tests share one process, so
/// every test of what the engine logs goes through this one (two of their own: whichever ran second failed).
pub(crate) fn logged_during(f: impl FnOnce()) -> Vec<String> {
    use std::cell::RefCell;
    thread_local! { static LINES: RefCell<Option<Vec<String>>> = const { RefCell::new(None) }; }
    struct Capture;
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, r: &log::Record) {
            LINES.with(|l| {
                if let Some(v) = l.borrow_mut().as_mut() {
                    v.push(r.args().to_string());
                }
            });
        }
        fn flush(&self) {}
    }
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        log::set_logger(&Capture).expect("no other logger in the engine's tests");
        log::set_max_level(log::LevelFilter::Debug);
    });
    LINES.with(|l| *l.borrow_mut() = Some(Vec::new()));
    f();
    LINES.with(|l| l.borrow_mut().take()).unwrap_or_default()
}

#[test]
fn a_slow_command_is_logged_with_its_id_and_a_fast_one_is_not() {
    let mut s = Session::new();
    let lines = logged_during(|| {
        s.execute_fn("test.fastStep", |_| Ok(Value::Null)).unwrap();
        s.execute_fn("test.slowStep", |_| {
            std::thread::sleep(SLOW_STEP);
            Ok(Value::Null)
        })
        .unwrap();
    });
    assert!(!lines.iter().any(|l| l.contains("test.fastStep")), "{lines:?}");
    let slow: Vec<_> = lines.iter().filter(|l| l.contains("test.slowStep")).collect();
    assert_eq!(slow.len(), 1, "{lines:?}");
    assert!(slow[0].starts_with("command test.slowStep (0 photos, 0 selected) took "), "{slow:?}");
}
