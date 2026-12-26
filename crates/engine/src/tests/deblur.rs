//! Deblur's work around its networks (`crate::deblur`): undo steps, cancelling, what is refused, and the commands.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use lightcraft_develop::{Deblur, DeblurKind, Mask};
use lightcraft_geom::Point;
use serde_json::{Value, json};

use crate::Session;
use crate::deblur::Network;

/// A session with one photo of `w × h` pixels, from a file.
fn session(name: &str, w: usize, h: usize) -> (Session, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("lc-deblur-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let data: Vec<[u8; 4]> = (0..w * h).map(|i| [(40 + i % w % 97) as u8, (60 + i / w % 83) as u8, (90 + i % 61) as u8, 255]).collect();
    let img = lightcraft_raster::Rgba8 { width: w, height: h, data };
    let bytes = lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap();
    std::fs::write(dir.join("photo.png"), bytes).unwrap();
    let mut s = Session::new().with_fs();
    s.execute("library.import", &json!({"paths": [dir.join("photo.png").to_string_lossy()]})).unwrap();
    let id = s.catalog.photos().next().unwrap().id;
    s.execute("library.select", &json!({"ids": [id.0], "active": id.0})).unwrap();
    (s, dir)
}

fn small(name: &str) -> (Session, std::path::PathBuf) {
    session(name, 480, 360)
}

fn areas(s: &Session) -> Vec<Deblur> {
    s.develop_of(s.active().unwrap()).unwrap().deblur.clone()
}

/// A network that answers what it is given.
fn same() -> Network {
    Arc::new(|tile, _| Ok(Some(tile)))
}

fn failing() -> Network {
    Arc::new(|_, _| Err("the system said no".into()))
}

/// A network that says when it was entered and answers once it is let go, or stops when it is told to.
#[derive(Default)]
struct Held {
    entered: AtomicBool,
    go: AtomicBool,
}

impl Held {
    fn network(self: &Arc<Self>) -> Network {
        let held = self.clone();
        Arc::new(move |tile, cancelled| {
            held.entered.store(true, Ordering::SeqCst);
            while !held.go.load(Ordering::SeqCst) {
                if cancelled() {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(Some(tile))
        })
    }

    fn wait_entered(&self) {
        while !self.entered.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
    }
}

/// An area at (`x`, 0.5) added as `deblur.add {wait: false}` does, restored by `network`.
fn add(s: &mut Session, x: f64, network: Network) {
    let id = s.active().unwrap();
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.deblur.push(Deblur { points: vec![Point::new(x, 0.5)], size: 0.04, ..Default::default() });
    let job = s.deblur_job_with(id, &d, d.deblur.len() - 1, DeblurKind::Focus, network).unwrap();
    s.add_deblur(id, d, job).unwrap();
}

/// Area `index` restored again for `kind`, as `deblur.run {wait: false}` does.
fn again(s: &mut Session, index: usize, kind: DeblurKind, network: Network) {
    let id = s.active().unwrap();
    let d = (*s.develop_of(id).unwrap()).clone();
    let job = s.deblur_job_with(id, &d, index, kind, network).unwrap();
    s.spawn_deblur(job).unwrap();
}

fn poll_all(s: &mut Session) -> Vec<String> {
    let mut errors = Vec::new();
    for _ in 0..4000 {
        errors.extend(s.poll_deblur());
        if s.deblur_running() == 0 {
            return errors;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the area was never done");
}

fn rows(s: &Session) -> usize {
    s.activity.list().iter().filter(|t| t.kind == "deblur").count()
}

fn cancel_newest(s: &mut Session) {
    let row = s.activity.list().into_iter().filter(|t| t.kind == "deblur").max_by_key(|t| t.id).expect("a row while it works");
    s.execute("activity.cancel", &json!({"id": row.id})).unwrap();
}

/// Everything a cancelled area must leave as it was.
fn as_it_was(s: &Session) -> String {
    let p = s.catalog.photo(s.active().unwrap()).unwrap();
    let undo: Vec<_> = s.undo.iter().map(|e| (&e.label, &e.op)).collect();
    format!("{:?}", (&p.develop, &p.edited, &p.history, p.history_cursor, undo, s.redo.len(), s.active_deblur))
}

#[test]
fn an_area_restored_on_a_worker_is_one_undo_step() {
    let (mut s, dir) = small("step");
    let steps = s.undo.len();
    let held = Arc::new(Held::default());
    add(&mut s, 0.4, held.network());
    assert_eq!((rows(&s), s.active_deblur, areas(&s)[0].fill.is_none()), (1, Some(0), true));
    held.go.store(true, Ordering::SeqCst);
    assert!(poll_all(&mut s).is_empty());
    assert_eq!(rows(&s), 0);
    assert!(areas(&s)[0].fill.as_ref().unwrap().pixels().is_some());
    assert_eq!((s.undo.len(), s.undo.last().unwrap().label.as_str()), (steps + 1, "Deblur"));
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(areas(&s).is_empty(), "one Undo takes it back whole");
    s.execute("edit.redo", &json!({})).unwrap();
    assert!(areas(&s)[0].fill.is_some(), "and one Redo brings it back whole");

    // an edit made meanwhile stays a step of its own, between the area and its picture
    let held = Arc::new(Held::default());
    add(&mut s, 0.7, held.network());
    s.execute("develop.set", &json!({"control": "light.exposure", "value": 0.5})).unwrap();
    held.go.store(true, Ordering::SeqCst);
    assert!(poll_all(&mut s).is_empty());
    assert_eq!(s.undo.len(), steps + 4);
    s.execute("edit.undo", &json!({})).unwrap();
    let d = s.develop_of(s.active().unwrap()).unwrap();
    assert_eq!((d.light.exposure, d.deblur.len()), (0.5, 2));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_cancelled_area_leaves_the_photo_as_it_was_in_every_phase() {
    let (mut s, dir) = small("cancel");
    s.execute("develop.set", &json!({"control": "light.exposure", "value": 0.5})).unwrap();
    let before = as_it_was(&s);
    let turn = s.eraser.turn.clone();

    // waiting for its turn (AI Remove paints)
    let other = turn.lock().unwrap();
    add(&mut s, 0.3, same());
    cancel_newest(&mut s);
    assert!(s.poll_deblur().is_empty(), "cancelling is not an error");
    assert_eq!((rows(&s), s.deblur_running()), (0, 0));
    assert!(as_it_was(&s) == before);
    drop(other);

    // in the network
    let held = Arc::new(Held::default());
    add(&mut s, 0.4, held.network());
    held.wait_entered();
    cancel_newest(&mut s);
    assert!(s.poll_deblur().is_empty());
    assert!(rows(&s) == 0 && as_it_was(&s) == before);

    // restored, but not stored yet
    let held = Arc::new(Held::default());
    add(&mut s, 0.4, held.network());
    held.wait_entered();
    held.go.store(true, Ordering::SeqCst);
    // (the worker gives the turn back once its answer is sent)
    drop(turn.lock().unwrap());
    cancel_newest(&mut s);
    assert!(s.poll_deblur().is_empty());
    assert!(rows(&s) == 0 && as_it_was(&s) == before);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_cancelled_or_failed_second_run_leaves_the_area_and_a_new_one_that_failed_goes() {
    let (mut s, dir) = small("again");
    add(&mut s, 0.4, same());
    assert!(poll_all(&mut s).is_empty());
    let before = as_it_was(&s);
    let held = Arc::new(Held::default());
    again(&mut s, 0, DeblurKind::Shake, held.network());
    held.wait_entered();
    cancel_newest(&mut s);
    assert!(s.poll_deblur().is_empty());
    assert!(as_it_was(&s) == before, "the area, its kind and its picture");
    again(&mut s, 0, DeblurKind::Shake, failing());
    assert_eq!(poll_all(&mut s), ["Deblur failed unexpectedly"]);
    assert!(as_it_was(&s) == before);
    s.active_deblur = None;
    let before = as_it_was(&s);
    add(&mut s, 0.7, failing());
    assert_eq!(poll_all(&mut s), ["Deblur failed unexpectedly"]);
    assert!(as_it_was(&s) == before, "an area without a picture would draw nothing");
    // and one that works: the same picture from the same original, as the other kind
    let first = areas(&s)[0].fill.clone();
    again(&mut s, 0, DeblurKind::Shake, same());
    assert!(poll_all(&mut s).is_empty());
    assert_eq!((areas(&s)[0].kind, &areas(&s)[0].fill), (DeblurKind::Shake, &first));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_area_deleted_while_it_is_restored_stays_deleted() {
    let (mut s, dir) = small("deleted");
    let held = Arc::new(Held::default());
    add(&mut s, 0.4, held.network());
    s.execute("deblur.delete", &json!({})).unwrap();
    held.go.store(true, Ordering::SeqCst);
    assert!(poll_all(&mut s).is_empty());
    assert!(areas(&s).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_deblur_without_its_model_its_original_or_its_size_adds_nothing() {
    let (mut s, dir) = session("refused", 1600, 400);
    let before = as_it_was(&s);
    let e = s.execute("deblur.add", &json!({"points": [[0.4, 0.5]]})).unwrap_err().to_string();
    assert!(e.contains("Deblur doesn't run on this device"), "{e}");
    assert!(s.execute("deblur.add", &json!({"points": [[0.4, 0.5]], "wait": false})).is_err());
    for wrong in
        [json!({}), json!({"points": []}), json!({"points": [["a", 1]]}), json!({"kind": "motion", "points": [[0.4, 0.5]]}), json!({"mask": 9})]
    {
        assert!(s.execute("deblur.add", &wrong).is_err(), "{wrong}");
    }
    let id = s.active().unwrap();
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.deblur.push(Deblur { points: vec![Point::new(0.1, 0.5), Point::new(0.9, 0.5)], ..Default::default() });
    let job = |s: &mut Session, d: &lightcraft_develop::DevelopSettings| s.deblur_job_with(id, d, 0, DeblurKind::Focus, same()).err();
    assert_eq!(job(&mut s, &d).unwrap(), "The area is too large: paint a smaller part of the photo");
    d.deblur[0].points = vec![Point::new(0.5, 0.5)];
    assert_eq!(job(&mut s, &d), None);
    // a phone without room for the original, then a file that is gone: never the preview's pixels
    s.set_export_limit(Some(1 << 20));
    assert_eq!(job(&mut s, &d).unwrap(), crate::deblur::NO_ORIGINAL);
    s.set_export_limit(None);
    s.media.forget(id);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(job(&mut s, &d).unwrap(), crate::deblur::NO_ORIGINAL);
    assert!(as_it_was(&s) == before);
}

#[test]
fn areas_are_selected_edited_deleted_and_cleared() {
    let (mut s, dir) = small("edit");
    for x in [0.2, 0.5, 0.8] {
        add(&mut s, x, same());
        assert!(poll_all(&mut s).is_empty());
    }
    let state = |s: &mut Session| s.execute("library.state", &json!({})).unwrap()["activeDeblur"].clone();
    assert_eq!(state(&mut s), 2);
    s.execute("deblur.select", &json!({"index": 1})).unwrap();
    assert!(s.execute("deblur.select", &json!({"index": 3})).is_err());
    assert!(s.execute("deblur.update", &json!({"index": 9, "opacity": 1})).is_err());

    // a drag is one step, and the picture stays
    let steps = s.undo.len();
    let fill = areas(&s)[1].fill.clone();
    s.begin_interaction("Deblur").unwrap();
    for v in [80, 40, -5] {
        s.execute("deblur.update", &json!({"opacity": v, "feather": 500})).unwrap();
    }
    s.end_interaction().unwrap();
    assert_eq!(s.undo.len(), steps + 1);
    let a = &areas(&s)[1];
    assert_eq!((a.opacity, a.feather, &a.fill), (0.0, 100.0, &fill));

    s.execute("deblur.delete", &json!({"index": 0})).unwrap();
    assert_eq!((areas(&s).len(), s.active_deblur), (2, Some(0)));
    s.execute("deblur.delete", &json!({})).unwrap();
    assert_eq!((areas(&s).len(), state(&mut s)), (1, Value::Null));
    assert!(s.execute("deblur.delete", &json!({})).is_err(), "nothing is selected");
    s.execute("edit.undo", &json!({})).unwrap();
    let steps = s.undo.len();
    s.execute("deblur.clear", &json!({})).unwrap();
    assert_eq!((areas(&s).len(), s.undo.len(), s.undo.last().unwrap().label.as_str()), (0, steps + 1, "Delete Deblur"));
    s.execute("deblur.clear", &json!({})).unwrap();
    assert_eq!(s.undo.len(), steps + 1, "nothing to clear is no step");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_photo_holds_at_most_32_areas() {
    let (mut s, dir) = small("many");
    let id = s.active().unwrap();
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.deblur = vec![Deblur { points: vec![Point::new(0.5, 0.5)], ..Default::default() }; 32];
    s.set_develop(id, d, "test").unwrap();
    let e = s.execute("deblur.add", &json!({"points": [[0.4, 0.5]]})).unwrap_err().to_string();
    assert!(e.contains("at most 32"), "{e}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A mask's selection becomes an area over the same part of the photo, and its size is what the limit measures.
#[test]
fn a_mask_is_an_area_and_its_size_is_told() {
    let (mut s, dir) = small("mask");
    let id = s.active().unwrap();
    s.execute("mask.add", &json!({"kind": "radial", "center": [0.3, 0.5], "rx": 0.1, "ry": 0.1, "feather": 0})).unwrap();
    let mut d = (*s.develop_of(id).unwrap()).clone();
    let mask = d.masks[0].id;
    d.masks.push(Mask { id: mask + 1, ..Default::default() });
    // (an adjustment, a crop and another area change nothing in where the mask is)
    d.light.exposure = 2.0;
    d.crop.geometry.rect = lightcraft_geom::Rect { x0: 0.1, y0: 0.1, x1: 0.6, y1: 0.9 };
    s.set_develop(id, d, "test").unwrap();
    let area = crate::deblur::area_of(s.mask_selection(id, mask).unwrap().unwrap());
    let (c, lo, hi) = (area.points[0], area.points[1], area.points[2]);
    assert!((c.x - 0.3).abs() < 0.02 && (c.y - 0.5).abs() < 0.02, "{c:?}");
    assert!(lo.x < c.x && hi.x > c.x && hi.x < 0.6 && area.shape.is_some(), "{lo:?} {hi:?}");
    assert!(s.mask_selection(id, mask + 1).unwrap().is_none());
    let e = s.execute("deblur.add", &json!({"mask": mask + 1})).unwrap_err().to_string();
    assert!(e.contains("The mask selects nothing here"), "{e}");

    let r = s.execute("deblur.status", &json!({})).unwrap();
    assert_eq!((&r["maxSide"], r.get("masks")), (&json!(1024), None), "{r}");
    assert_eq!((&r["focus"]["model"], &r["shake"]["model"]), (&json!("restormer-defocus-coreml"), &json!("mlwnet-realblurj-coreml")));
    assert_eq!((&r["focus"]["available"], &r["focus"]["ready"]), (&json!(false), &json!(false)));
    let r = s.execute("deblur.status", &json!({"masks": true})).unwrap();
    let side = ((hi.x - lo.x) * 480.0).max((hi.y - lo.y) * 360.0).round();
    assert_eq!(r["masks"], json!([{"id": mask, "side": side}, {"id": mask + 1, "side": 0.0}]));
    let _ = std::fs::remove_dir_all(dir);
}

/// Turning the photo turns its areas with it; Auto Sync and copied settings leave them, they hold this photo's pixels.
#[test]
fn areas_turn_with_the_photo_and_stay_with_it() {
    let (mut s, dir) = small("turn");
    add(&mut s, 0.25, same());
    assert!(poll_all(&mut s).is_empty());
    let (w, h) = areas(&s)[0].fill.as_ref().map(|f| (f.w, f.h)).unwrap();
    s.execute("photo.rotateRight", &json!({})).unwrap();
    let a = &areas(&s)[0];
    assert!((a.points[0].x - 0.5).abs() < 1e-6 && (a.points[0].y - 0.25).abs() < 1e-6, "{:?}", a.points);
    assert_eq!(a.fill.as_ref().map(|f| (f.w, f.h)), Some((h, w)));
    let _ = std::fs::remove_dir_all(dir);

    let mut s = Session::with_demo();
    let ids: Vec<_> = s.visible().iter().copied().take(2).collect();
    s.execute("library.select", &json!({"ids": [ids[0].0, ids[1].0], "active": ids[0].0})).unwrap();
    s.execute("develop.autoSync", &json!({"on": true})).unwrap();
    let mut d = (*s.develop_of(ids[0]).unwrap()).clone();
    d.deblur.push(Deblur { points: vec![Point::new(0.5, 0.5)], ..Default::default() });
    d.light.exposure = 0.7;
    s.set_develop(ids[0], d, "test").unwrap();
    let other = s.develop_of(ids[1]).unwrap();
    assert_eq!((other.light.exposure, other.deblur.len()), (0.7, 0));
}

/// The whole photo, restored on a worker as [`add`] does an area.
fn add_whole(s: &mut Session, network: Network) {
    let id = s.active().unwrap();
    let mut d = (*s.develop_of(id).unwrap()).clone();
    d.deblur.push(Deblur { whole: true, ..Default::default() });
    let job = s.deblur_job_with(id, &d, d.deblur.len() - 1, DeblurKind::Shake, network).unwrap();
    s.add_deblur(id, d, job).unwrap();
}

/// A network that makes a checkerboard of the photo's detail: every second pixel brighter, the others darker.
fn checked() -> Network {
    Arc::new(|t, _| Ok(Some(t.iter().enumerate().map(|(i, v)| if (i % 512 / 4 + i / 512 / 4) % 2 == 0 { v * 1.1 } else { v * 0.9 }).collect())))
}

#[test]
fn the_whole_photo_is_one_undo_step_whatever_its_size_and_every_render_shows_it() {
    // (wider than an area may be)
    let (mut s, dir) = session("whole", 1500, 700);
    let id = s.active().unwrap();
    let picture = |s: &mut Session, edge: usize| {
        let d = (*s.develop_of(id).unwrap()).clone();
        s.preview_job(id, edge, edge, false, &d).unwrap().run().rendered.unwrap().image
    };
    let apart = |a: &lightcraft_raster::Rgba8, b: &lightcraft_raster::Rgba8| {
        a.data.iter().zip(&b.data).map(|(a, b)| f64::from(a[1].abs_diff(b[1]))).sum::<f64>() / a.data.len() as f64
    };
    let (plain, plain_small) = (picture(&mut s, 1500), picture(&mut s, 750));
    let steps = s.undo.len();
    let held = Arc::new(Held::default());
    add_whole(&mut s, held.network());
    assert_eq!((rows(&s), s.active_deblur, areas(&s)[0].is_made()), (1, Some(0), false));
    assert_eq!(picture(&mut s, 750).data, plain_small.data, "nothing is drawn before it is done");
    let e = s.execute("deblur.add", &json!({"whole": true})).unwrap_err().to_string();
    assert!(e.contains("the whole photo has Deblur already"), "{e}");
    cancel_newest(&mut s);
    assert!(s.poll_deblur().is_empty() && areas(&s).is_empty() && s.undo.len() == steps, "a cancel takes it back");

    add_whole(&mut s, checked());
    assert!(poll_all(&mut s).is_empty());
    assert_eq!((s.undo.len(), areas(&s)[0].kind, areas(&s)[0].is_made()), (steps + 1, DeblurKind::Shake, true));
    let full = picture(&mut s, 1500);
    assert!(apart(&full, &plain) > 4.0 && apart(&picture(&mut s, 750), &plain_small) > 1.0, "{}", apart(&full, &plain));

    // its opacity is a slider, and Remove reads the photo as it is shown while a new run reads it as it was
    s.execute("deblur.update", &json!({"opacity": 50})).unwrap();
    let half = apart(&picture(&mut s, 1500), &plain) / apart(&full, &plain);
    assert!((0.3..0.7).contains(&half), "{half}");
    let d = (*s.develop_of(id).unwrap()).clone();
    let shown = s.plain_source_now(id, &d, crate::media::SourceLevel::Full).unwrap().0;
    let original = s.plain_original_now(id, &d).unwrap().0;
    assert!(shown.view().get(8, 8) != original.view().get(8, 8));
    let first = areas(&s)[0].detail.clone();
    again(&mut s, 0, DeblurKind::Shake, checked());
    assert!(poll_all(&mut s).is_empty());
    assert_eq!(areas(&s)[0].detail, first, "the same from the same original");
    assert_eq!(areas(&s)[0].opacity, 50.0);

    // turned, it lies on the photo as before
    s.execute("deblur.update", &json!({"opacity": 100})).unwrap();
    s.execute("photo.rotateRight", &json!({})).unwrap();
    let turned = picture(&mut s, 1500);
    assert_eq!((turned.width, turned.height, &areas(&s)[0].detail), (700, 1500, &first));
    let same = (0..1500).step_by(7).all(|x| {
        let (a, b) = (full.data[300 * 1500 + x], turned.data[x * 700 + 399]);
        a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 1)
    });
    assert!(same, "each pixel where the turn puts it");
    s.execute("deblur.delete", &json!({})).unwrap();
    s.execute("photo.rotateLeft", &json!({})).unwrap();
    assert_eq!(picture(&mut s, 1500).data, plain.data);
    let _ = std::fs::remove_dir_all(dir);
}
