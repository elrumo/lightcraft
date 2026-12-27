//! What was under way when the app closed goes on at the next launch (see `crate::unfinished`).
//!
//! * Builds running and waiting when the app quits are built after it is opened again, in the order asked.
//! * One that was cancelled isn't.
//! * The device's own work counts on from where its bar was, and from nothing once it has finished.
//! * A job that brings the app down is given up after a few launches; leaving the app, or quitting it, starts the count
//!   again.
//! * A tool that only opens the library leaves the file alone.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::Session;
use crate::activity::{Cancel, Request};
use crate::unfinished::FILE;
use crate::work::{FOCUS, PEOPLE};

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-unfinished-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// The app opened on `dir`.
fn launch(dir: &Path) -> Session {
    let mut s = Session::new().with_fs();
    s.open_library(dir, true).unwrap();
    s.resume_unfinished();
    s
}

fn build(ids: &[u64]) -> Request {
    Request { command: "library.buildPreviews".into(), params: json!({"ids": ids, "edge": 256}) }
}

fn saved(dir: &Path) -> serde_json::Value {
    std::fs::read(dir.join(FILE)).map_or(json!({}), |b| serde_json::from_slice(&b).unwrap())
}

#[test]
fn builds_under_way_at_a_quit_are_built_after_the_next_launch() {
    let dir = temp_dir("builds");
    let mut s = launch(&dir);
    let ids: Vec<u64> = s.catalog.photos().take(3).map(|p| p.id.0).collect();
    let running = s.activity.start("previews", "Building previews", Cancel::Yes);
    running.set_request(build(&ids[..2]));
    s.activity.enqueue("previews", "Building previews", build(&ids[2..])).unwrap();
    let (gone, _) = s.activity.enqueue("previews", "Building previews", build(&ids)).unwrap();
    s.activity.cancel(gone).unwrap();
    // (any command saves what is under way; then the app quits, and the worker's row goes after it)
    s.execute("activity.list", &json!({})).unwrap();
    assert_eq!(saved(&dir)["tasks"].as_array().map(Vec::len), Some(2), "{}", saved(&dir));
    s.close_library().unwrap();
    drop(running);
    s.execute("activity.list", &json!({})).unwrap();
    drop(s);

    let mut s = launch(&dir);
    let rows = s.activity.waiting();
    assert_eq!(rows.len(), 2, "the running one and the one behind it, not the cancelled one: {rows:?}");
    let t0 = std::time::Instant::now();
    let mut totals = Vec::new();
    while !s.execute("activity.list", &json!({})).unwrap()["tasks"].as_array().unwrap().is_empty() {
        let total = s.execute("library.previewProgress", &json!({})).unwrap()["total"].as_u64().unwrap_or(0);
        if totals.last() != Some(&total) {
            totals.push(total);
        }
        assert!(t0.elapsed().as_secs() < 60, "the builds never ended");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let last = s.execute("library.previewProgress", &json!({})).unwrap();
    assert_eq!((last["total"].as_u64(), last["done"].as_u64()), (Some(1), Some(1)), "the one that waited ran last: {last}, {totals:?}");
    assert_eq!(saved(&dir)["tasks"], json!([]), "nothing is left for another launch");
    s.close_library().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_devices_own_work_counts_on_from_where_it_was() {
    let dir = temp_dir("goals");
    let shown = |s: &Session| s.activity.list().first().map(|r| (r.done, r.total)).unwrap();
    let mut s = launch(&dir);
    let row = s.activity.start("faces", "Finding people", Cancel::No);
    row.set_work(PEOPLE);
    row.progress(300, 1000);
    s.execute("activity.list", &json!({})).unwrap();
    s.close_library().unwrap();
    drop((row, s));

    // 700 photos are still missing, 20 of them new: the run knows only of those
    let mut s = launch(&dir);
    let row = s.activity.start("faces", "Finding people", Cancel::No);
    row.set_work(PEOPLE);
    row.progress(0, 700);
    assert_eq!(shown(&s), (300, 1000));
    row.progress(700, 700);
    assert_eq!(shown(&s), (1000, 1000));
    drop(row);
    // finished: the next photos are counted from nothing; and other work was never part of it
    for key in [PEOPLE, FOCUS] {
        let row = s.activity.start("faces", "Finding people", Cancel::No);
        row.set_work(key);
        row.progress(0, 10);
        assert_eq!(shown(&s), (0, 10));
        row.progress(10, 10);
    }
    // a row of the library before says nothing about the one opened since
    let old = s.activity.start("focus", "Reading focus points", Cancel::No);
    old.set_work(FOCUS);
    old.progress(1, 500);
    let other = temp_dir("goals-other");
    s.open_library(&other, true).unwrap();
    s.resume_unfinished();
    drop(old);
    assert!(s.activity.goals().is_empty(), "{:?}", s.activity.goals());
    s.close_library().unwrap();
    let _ = (std::fs::remove_dir_all(&dir), std::fs::remove_dir_all(&other));
}

#[test]
fn a_job_that_brings_the_app_down_is_given_up() {
    let dir = temp_dir("crash");
    let mut s = launch(&dir);
    let row = s.activity.start("previews", "Building previews", Cancel::Yes);
    row.set_request(build(&[1]));
    s.execute("activity.list", &json!({})).unwrap();
    // (nothing is asked of the launches below, so none starts the build: each only looks whether it would)
    let would_run = |settle: bool| {
        let mut s = launch(&dir);
        if settle {
            s.settle_unfinished();
        }
        s.activity.waiting().len()
    };
    // (a crash closes nothing: the lock goes with the process, here with the session)
    std::mem::take(&mut s.library);
    assert_eq!((would_run(false), would_run(true)), (1, 1));
    assert_eq!((would_run(false), would_run(false)), (1, 1), "left once, the count starts again");
    assert_eq!((would_run(false), would_run(false)), (1, 0), "it is not tried for ever");
    drop(row);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_tool_that_only_opens_the_library_leaves_the_file_alone() {
    let dir = temp_dir("tool");
    launch(&dir).close_library().unwrap();
    let text = br#"{"tasks":[{"kind":"previews","label":"Building previews","request":{"command":"x","params":{}}}]}"#;
    std::fs::write(dir.join(FILE), text).unwrap();
    let mut s = Session::new().with_fs();
    s.open_library(&dir, true).unwrap();
    s.execute("activity.list", &json!({})).unwrap();
    assert!(s.activity.waiting().is_empty());
    s.close_library().unwrap();
    drop(s);
    assert_eq!(std::fs::read(dir.join(FILE)).unwrap(), text);
    // and one that can't be read is no work left, not an error
    std::fs::write(dir.join(FILE), b"{\"tasks\": 7").unwrap();
    let mut s = launch(&dir);
    assert!(s.activity.waiting().is_empty());
    s.close_library().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
