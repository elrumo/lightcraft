//! Generative Expand: the crop's Expand and Generate (`crop.expand`, `crop.generate`,
//! `crop.expandModels`). Classic needs no download, so most of this runs everywhere; the model
//! paths run when a copy of MI-GAN (`$LIGHTCRAFT_MIGAN`) or LaMa (`$LIGHTCRAFT_LAMA`) is given.

use lightcraft_geom::{CropGeometry, EXPAND_MAX, Rect};
use serde_json::json;

use crate::Session;
use crate::expand::{ExpandModel, ExpandStage};
use crate::hardware::{DeviceClass, DeviceProfile, GB};

/// A computer with `gb` GB, `gpu`, `cores` threads.
fn computer(gb: u64, gpu: bool, cores: usize) -> DeviceProfile {
    DeviceProfile { class: DeviceClass::Computer, memory_bytes: Some(gb * GB), gpu, cores }
}

/// A demo session on a mid-range computer without a GPU (the tests don't depend on the machine).
fn session() -> Session {
    let mut s = Session::with_demo();
    s.set_device(computer(16, false, 8));
    s
}

fn crop(s: &Session) -> CropGeometry {
    s.develop_of(s.active().unwrap()).unwrap().crop.geometry
}

fn dims(s: &Session) -> (f64, f64) {
    let p = s.catalog.photo(s.active().unwrap()).unwrap();
    let (w, h) = (p.width as f64, p.height as f64);
    if p.develop.orientation.swaps_axes() { (h, w) } else { (w, h) }
}

fn has_fill(s: &Session) -> bool {
    s.develop_of(s.active().unwrap()).unwrap().expand_fill.is_some()
}

#[test]
fn expand_lets_the_crop_reach_past_the_photo() {
    let mut s = session();
    let (w, h) = dims(&s);
    // off: a drag stops at the photo's edge
    s.execute("crop.drag", &json!({"handle": "left", "from": [0.0, 0.5], "to": [-0.3, 0.5]})).unwrap();
    assert!(crop(&s).rect.x0 >= 0.0);
    // on: the same drag goes past it, up to the limit
    assert_eq!(s.execute("crop.expand", &json!({})).unwrap()["on"], true);
    s.execute("crop.drag", &json!({"handle": "left", "from": [0.0, 0.5], "to": [-0.3, 0.5]})).unwrap();
    assert!((crop(&s).rect.x0 + 0.3).abs() < 1e-6, "{:?}", crop(&s));
    s.execute("crop.drag", &json!({"handle": "right", "from": [1.0, 0.5], "to": [9.0, 0.5]})).unwrap();
    assert!((crop(&s).rect.x1 - (1.0 + EXPAND_MAX)).abs() < 1e-6);
    assert!(crop(&s).reaches_past(w, h));
    // crop.set keeps a rect within the grown photo, and shrinks one beyond it
    s.execute("crop.set", &json!({"rect": [-0.2, -0.1, 1.1, 1.0]})).unwrap();
    assert_eq!(crop(&s).rect, Rect::new(-0.2, -0.1, 1.1, 1.0));
    s.execute("crop.set", &json!({"rect": [-5.0, 0.0, 1.0, 1.0]})).unwrap();
    assert!(crop(&s).is_within(w, h, true));
    // straightening keeps the crop (the corners it uncovers are for the fill)
    s.execute("crop.set", &json!({"rect": [0.0, 0.0, 1.0, 1.0]})).unwrap();
    s.execute("crop.straighten", &json!({"angle": 8.0})).unwrap();
    assert_eq!(crop(&s).rect, Rect::UNIT);
    // choosing an aspect adds canvas around the whole photo
    s.execute("crop.straighten", &json!({"angle": 0.0})).unwrap();
    s.execute("crop.aspect", &json!({"aspect": "1x1"})).unwrap();
    let r = crop(&s).rect_px(w, h);
    assert!((r.width() - r.height()).abs() < 1e-6 && r.width() >= w.max(h) - 1e-6, "{r:?}");
    // off: back inside the photo, in one undo step
    assert_eq!(s.execute("crop.expand", &json!({"on": false})).unwrap()["changed"], true);
    assert!(crop(&s).is_within_image(w, h));
    assert_eq!(s.execute("crop.expand", &json!({"on": false})).unwrap()["changed"], false);
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(s.develop_of(s.active().unwrap()).unwrap().crop.expand);
}

#[test]
fn classic_generate_fills_the_new_area_as_one_undo_step() {
    let mut s = session();
    let id = s.active().unwrap();
    // nothing to fill yet: Expand off, then nothing past the photo
    let e = s.execute("crop.generate", &json!({"model": "classic"})).unwrap_err().to_string();
    assert!(e.contains("Expand"), "{e}");
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    let e = s.execute("crop.generate", &json!({"model": "classic"})).unwrap_err().to_string();
    assert!(e.contains("nothing past the photo"), "{e}");
    assert!(s.execute("crop.generate", &json!({"model": "dall-e"})).is_err());
    s.execute("crop.set", &json!({"rect": [-0.15, 0.0, 1.15, 1.0]})).unwrap();
    // before: the new area is transparent in a render
    let before = s.render_now(id, 400, 400).unwrap().image;
    assert!(before.data.iter().any(|p| p[3] == 0));
    let done = s.execute("crop.generate", &json!({"model": "classic"})).unwrap();
    assert_eq!(done["model"], "classic");
    assert!(done["width"].as_u64().unwrap() > 0 && done["storedBytes"].as_u64().unwrap() > 0, "{done}");
    assert!(has_fill(&s));
    let d = s.develop_of(id).unwrap();
    let f = d.expand_fill.as_ref().unwrap();
    assert_eq!(f.model, "classic");
    let [x0, _, x1, _] = f.fill.bounds().unwrap();
    assert!(x0 <= -0.15 && x1 >= 1.15);
    // after: nothing transparent, and the history says what happened
    let after = s.render_now(id, 400, 400).unwrap().image;
    assert!(after.data.iter().all(|p| p[3] == 255));
    assert_eq!(s.catalog.photo(id).unwrap().history.last().map(|h| h.label.as_str()), Some("Generative Expand"));
    // the fill is a picture of this photo: Copy Settings leaves it behind
    let copied = lightcraft_develop::extract_groups(&d, &lightcraft_develop::SettingsGroup::ALL);
    assert!(copied.get("expand_fill").is_none());
    // one undo step
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(!has_fill(&s));
    s.execute("edit.redo", &json!({})).unwrap();
    assert!(has_fill(&s));
    // Expand off drops it
    s.execute("crop.expand", &json!({"on": false})).unwrap();
    assert!(!has_fill(&s));
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(has_fill(&s));
}

/// Regenerate (`crop.generate` with a `seed`): another fill for the same crop. The same request paints the same fill, and the
/// seed is for one Generate: the next one without it paints the fill a crop always got.
#[test]
fn a_seed_paints_another_fill_for_the_same_crop() {
    let mut s = session();
    let id = s.active().unwrap();
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    s.execute("crop.set", &json!({"rect": [-0.15, 0.0, 1.15, 1.0]})).unwrap();
    let mut fill = |p: serde_json::Value| {
        s.execute("crop.generate", &p).unwrap();
        s.develop_of(id).unwrap().expand_fill.clone().unwrap().fill.data
    };
    let first = fill(json!({"model": "classic"}));
    let again = fill(json!({"model": "classic"}));
    let other = fill(json!({"model": "classic", "seed": 7}));
    let back = fill(json!({"model": "classic"}));
    assert_eq!(first, again, "the same request paints the same fill");
    assert_ne!(first, other, "another seed paints another fill");
    assert_eq!(first, back, "the seed is for one Generate");
    assert_eq!(crop(&s).rect, Rect::new(-0.15, 0.0, 1.15, 1.0));
}

/// Reset Crop brings the crop back to the whole photo and keeps Expand on with what it painted: a crop drawn past the photo
/// again shows the painted area with no new Generate (a double tap in the crop tool lost the fill).
#[test]
fn reset_crop_keeps_the_painted_area_for_a_crop_drawn_out_again() {
    let mut s = session();
    let id = s.active().unwrap();
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    s.execute("crop.set", &json!({"rect": [-0.15, 0.0, 1.15, 1.0]})).unwrap();
    s.execute("crop.generate", &json!({"model": "classic"})).unwrap();
    let fill = s.develop_of(id).unwrap().expand_fill.clone();
    assert!(fill.is_some());
    s.execute("crop.reset", &json!({})).unwrap();
    let d = s.develop_of(id).unwrap();
    assert_eq!(d.crop.geometry.rect, Rect::UNIT);
    assert!(d.crop.expand && d.expand_fill == fill, "Expand and its fill stay");
    assert_eq!(s.catalog.photo(id).unwrap().history.last().map(|h| h.label.as_str()), Some("Reset Crop"));
    // drawn out again: the painted area is there, nothing transparent
    s.execute("crop.set", &json!({"rect": [-0.1, 0.0, 1.1, 1.0]})).unwrap();
    let again = s.render_now(id, 400, 400).unwrap().image;
    assert!(again.data.iter().all(|p| p[3] == 255), "the kept fill covers the crop drawn out again");
}

/// A Generate that finishes while a slider is held (an interaction open on the photo) stores its fill as a step of its
/// own under the drag: cancelling the drag, as a frontend does when another tool opens, keeps the fill, and ending one
/// commits only the drag's edit. (The fill went into the drag's preview, and the cancel took it away.)
#[test]
fn a_fill_that_comes_during_a_drag_outlives_the_drags_cancel() {
    let exposure = |s: &Session, id| s.develop_of(id).unwrap().light.exposure;
    for end in [false, true] {
        let mut s = session();
        let id = s.active().unwrap();
        s.execute("crop.expand", &json!({"on": true})).unwrap();
        s.execute("crop.set", &json!({"rect": [-0.15, 0.0, 1.15, 1.0]})).unwrap();
        let steps = s.undo.len();
        s.start_expand(id, Some(ExpandModel::Classic), false).unwrap();
        s.execute("develop.beginInteraction", &json!({"label": "Exposure"})).unwrap();
        s.execute("develop.set", &json!({"control": "light.exposure", "value": 0.7})).unwrap();
        let res = loop {
            if let Some(r) = s.poll_expand() {
                break r;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(res, Ok(ExpandModel::Classic));
        assert!(has_fill(&s) && exposure(&s, id) == 0.7, "the drag shows the fill and its own edit");
        s.execute("develop.set", &json!({"control": "light.exposure", "value": 0.9})).unwrap();
        assert!(has_fill(&s), "the drag goes on with the fill");
        if end {
            s.execute("develop.endInteraction", &json!({})).unwrap();
            assert!(has_fill(&s) && exposure(&s, id) == 0.9);
            assert_eq!(s.undo.len(), steps + 2, "the fill and the drag, a step each");
            s.execute("edit.undo", &json!({})).unwrap();
            assert!(has_fill(&s) && exposure(&s, id) == 0.0, "the drag's undo keeps the fill");
            s.execute("edit.undo", &json!({})).unwrap();
            assert!(!has_fill(&s), "the fill's own undo takes it");
        } else {
            s.execute("develop.cancelInteraction", &json!({})).unwrap();
            assert!(has_fill(&s), "the drag's cancel keeps the fill");
            assert_eq!(exposure(&s, id), 0.0, "and takes back the drag");
            assert_eq!(s.undo.len(), steps + 1, "the fill is a step of its own");
        }
    }
}

/// The Before side keeps the framing, the area painted past the photo's edges included (it is part of the crop, not
/// an edit): without it the long press and Before / After showed the new area as empty.
#[test]
fn the_before_side_keeps_the_new_area() {
    let mut s = session();
    let id = s.active().unwrap();
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    s.execute("crop.set", &json!({"rect": [-0.15, 0.0, 1.15, 1.0]})).unwrap();
    s.execute("crop.generate", &json!({"model": "classic"})).unwrap();
    assert!(s.before_settings(s.catalog.photo(id).unwrap()).expand_fill.is_some());
    let before = s.render_job(id, 400, 400, true, true).unwrap().run().rendered.unwrap().image;
    assert!(before.data.iter().all(|p| p[3] == 255), "no empty area on the Before side");
}

#[test]
fn generate_in_the_background_shows_in_the_activity_stack() {
    let mut s = session();
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    s.execute("crop.set", &json!({"rect": [0.0, -0.2, 1.0, 1.0]})).unwrap();
    let r = s.execute("crop.generate", &json!({"model": "classic", "wait": false})).unwrap();
    assert_eq!(r["started"], true);
    assert!(s.execute("crop.generate", &json!({"model": "classic", "wait": false})).is_err(), "one at a time");
    let models = s.execute("crop.expandModels", &json!({})).unwrap();
    assert_eq!(models["running"]["model"], "classic");
    // what it is doing, for the frontend to say: a stage, and no steps (Classic has none)
    assert!(["starting", "loading", "painting", "finishing"].contains(&models["running"]["stage"].as_str().unwrap()), "{models}");
    assert_eq!((models["running"]["steps"].as_u64(), models["running"]["stopping"].as_bool()), (Some(0), Some(false)));
    let mut saw_row = false;
    let res = loop {
        saw_row |= s.activity.list().iter().any(|t| t.kind == "expand");
        if let Some(r) = s.poll_expand() {
            break r;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert_eq!(res, Ok(ExpandModel::Classic));
    assert!(saw_row, "the job had a row in the activity stack");
    assert!(s.activity.list().iter().all(|t| t.kind != "expand"), "the row is gone");
    assert!(has_fill(&s) && s.expand_running().is_none());
}

#[test]
fn a_cancelled_generate_stores_nothing() {
    let mut s = session();
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    s.execute("crop.set", &json!({"rect": [-0.3, -0.3, 1.3, 1.3]})).unwrap();
    s.start_expand(s.active().unwrap(), Some(ExpandModel::Classic), false).unwrap();
    assert!(s.cancel_expand());
    assert_eq!(s.expand_state().map(|r| r.stopping), Some(true), "the frontend can say it is stopping");
    let res = loop {
        if let Some(r) = s.poll_expand() {
            break r;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    // (Classic checks once before it starts: a cancel that lands later lets it finish, and its fill is dropped)
    assert!(res.is_err_and(|e| e.contains("cancelled")));
    assert!(!has_fill(&s));
    assert!(!s.cancel_expand(), "nothing runs now");
}

/// Stop pressed when the job had just finished, before its fill was stored (the frame between them): the row is still
/// there to take the Stop, and nothing is stored. (The ✕ of the crop takes the crop back after a Stop: a fill stored
/// after that was a half-applied edit.)
#[test]
fn a_generate_stopped_after_it_finished_stores_nothing() {
    let mut s = session();
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    s.execute("crop.set", &json!({"rect": [-0.3, 0.0, 1.3, 1.0]})).unwrap();
    s.start_expand(s.active().unwrap(), Some(ExpandModel::Classic), false).unwrap();
    // the worker is done once it is finishing and its progress is full; the result waits for poll_expand
    let row = |s: &Session| s.activity.list().into_iter().find(|t| t.kind == "expand");
    let start = std::time::Instant::now();
    while !(s.expand_state().is_some_and(|r| r.stage == ExpandStage::Finishing) && row(&s).is_some_and(|t| t.done == 100)) {
        assert!(start.elapsed().as_secs() < 30, "Classic never finished");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    let id = row(&s).expect("the row stays until the fill is stored").id;
    s.execute("activity.cancel", &json!({"id": id})).unwrap();
    let res = loop {
        if let Some(r) = s.poll_expand() {
            break r;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert!(res.is_err_and(|e| e.contains("cancelled")));
    assert!(!has_fill(&s), "no fill after a Stop");
    assert!(row(&s).is_none() && s.expand_state().is_none(), "the row ends with the job");
}

#[test]
fn the_models_are_offered_per_device_and_a_missing_one_says_so() {
    let mut s = session();
    let list = s.execute("crop.expandModels", &json!({})).unwrap();
    let ids: Vec<&str> = list["models"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect();
    assert_eq!(ids, ["migan", "lama", "sd15-inpaint", "kandinsky22-inpaint", "sdxl-inpaint", "classic"]);
    let at = |id: &str| list["models"].as_array().unwrap().iter().find(|m| m["id"] == id).unwrap().clone();
    let classic = at("classic");
    assert_eq!((classic["ready"].as_bool(), classic["default"].as_bool(), classic["downloadBytes"].as_u64()), (Some(true), Some(true), Some(0)));
    // a 16 GB computer without a GPU: LaMa and the 512- and 768-pixel diffusion models, not SDXL
    let diffusion = crate::enhance::Enhancer::AVAILABLE;
    for (id, available) in [("migan", true), ("lama", true), ("sd15-inpaint", diffusion), ("kandinsky22-inpaint", diffusion), ("sdxl-inpaint", false)]
    {
        assert_eq!(at(id)["available"], available, "{id}");
        assert_eq!(at(id)["ready"], false, "{id}");
    }
    assert_eq!((at("sd15-inpaint")["restricted"].as_bool(), at("kandinsky22-inpaint")["restricted"].as_bool()), (Some(true), Some(false)));
    assert_eq!(at("sdxl-inpaint")["diffusion"], true);
    // Automatic: LaMa on a CPU with 8 threads; nothing is downloaded, so Generate falls back to Classic
    assert_eq!((list["automatic"].as_bool(), list["device"]["class"].as_str()), (Some(true), Some("computer")));
    assert_eq!((at("lama")["recommended"].as_bool(), at("lama")["chosen"].as_bool()), (Some(true), Some(true)));
    assert_eq!(s.default_expand_model(), ExpandModel::Classic);
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    s.execute("crop.set", &json!({"rect": [-0.2, 0.0, 1.0, 1.0]})).unwrap();
    for m in ["migan", "lama", "sd15-inpaint", "kandinsky22-inpaint", "sdxl-inpaint"] {
        let e = s.execute("crop.generate", &json!({"model": m})).unwrap_err().to_string();
        assert!(e.contains("not downloaded") || e.contains("isn't available"), "{m}: {e}");
    }
    if diffusion {
        let e = s.execute("crop.generate", &json!({"model": "sd15-inpaint"})).unwrap_err().to_string();
        assert!(e.contains("2.1 GB") && e.contains("OpenRAIL-M") && e.contains("models.download"), "{e}");
    }
    let e = s.execute("crop.generate", &json!({"model": "sdxl-inpaint"})).unwrap_err().to_string();
    assert!(e.contains("isn't available on this device") && e.contains("16 GB"), "{e}");
    assert!(!has_fill(&s));
    // Settings → AI Models lists every model, offered by the device
    if diffusion {
        let models = s.models();
        let find = |id: &str| models.iter().find(|m| m.id == id).unwrap();
        assert!(find("lama").available && find("migan").available && find("sd15-inpaint").available && !find("sdxl-inpaint").available);
        assert!(find("sd15-inpaint").restricted && !find("kandinsky22-inpaint").restricted);
        assert!(find("sd15-inpaint").download_bytes > 2_000_000_000);
    }
}

/// What each device is offered, and what Automatic picks there.
#[test]
fn the_device_profile_decides_what_is_offered_and_picked() {
    let phone = |gb: u64, gpu: bool| DeviceProfile { class: DeviceClass::Phone, memory_bytes: Some(gb * GB), gpu, cores: 6 };
    let browser = DeviceProfile { class: DeviceClass::Browser, memory_bytes: None, gpu: false, cores: 4 };
    let offered = |p: &DeviceProfile| ExpandModel::ALL.into_iter().filter(|m| m.fits(p)).map(|m| m.id()).collect::<Vec<_>>();
    let d = crate::enhance::Enhancer::AVAILABLE && !cfg!(target_arch = "wasm32");
    let with = |ids: &[&'static str], diffusion: &[&'static str]| -> Vec<&'static str> {
        ExpandModel::ALL.into_iter().map(|m| m.id()).filter(|i| ids.contains(i) || (d && diffusion.contains(i))).collect()
    };
    // a phone: MI-GAN always, LaMa with 2 GB, the engine's Stable Diffusion 1.5 with a GPU and 8 GB (an iPhone 17 Pro, 6 GB
    // for the app, was ended by the system loading it: card #616)
    assert_eq!(offered(&phone(1, true)), with(&["migan", "classic"], &[]));
    assert_eq!(offered(&phone(3, true)), with(&["migan", "lama", "classic"], &[]));
    assert_eq!(offered(&phone(6, true)), with(&["migan", "lama", "classic"], &[]));
    assert_eq!(offered(&phone(8, false)), with(&["migan", "lama", "classic"], &[]));
    assert_eq!(offered(&phone(8, true)), with(&["migan", "lama", "classic"], &["sd15-inpaint"]));
    assert_eq!(ExpandModel::recommended(&phone(1, true)), ExpandModel::MiGan);
    assert_eq!(ExpandModel::recommended(&phone(3, true)), ExpandModel::Lama);
    assert_eq!(ExpandModel::recommended(&phone(6, true)), ExpandModel::Lama);
    assert_eq!(ExpandModel::recommended(&phone(8, true)), if d { ExpandModel::Sd15 } else { ExpandModel::Lama });
    // an unknown phone memory offers no more than MI-GAN
    assert_eq!(offered(&DeviceProfile { memory_bytes: None, ..phone(5, true) }), with(&["migan", "classic"], &[]));
    // computers
    assert_eq!(offered(&computer(8, false, 4)), with(&["migan", "lama", "classic"], &["sd15-inpaint"]));
    assert_eq!(offered(&computer(16, true, 8)), with(&["migan", "lama", "classic"], &["sd15-inpaint", "kandinsky22-inpaint", "sdxl-inpaint"]));
    assert_eq!(offered(&computer(32, false, 8)), with(&["migan", "lama", "classic"], &["sd15-inpaint", "kandinsky22-inpaint", "sdxl-inpaint"]));
    let pick = |p: DeviceProfile| ExpandModel::recommended(&p);
    assert_eq!(pick(computer(8, false, 4)), ExpandModel::Lama);
    assert_eq!(pick(computer(16, false, 16)), if d { ExpandModel::Sd15 } else { ExpandModel::Lama });
    assert_eq!(pick(computer(16, true, 8)), if d { ExpandModel::Sd15 } else { ExpandModel::Lama });
    assert_eq!(pick(computer(64, true, 12)), if d { ExpandModel::Sdxl } else { ExpandModel::Lama });
    // a computer that doesn't say how much memory it has gets every model offered
    assert_eq!(
        offered(&DeviceProfile { memory_bytes: None, ..computer(1, false, 4) }),
        with(&["migan", "lama", "classic"], &["sd15-inpaint", "kandinsky22-inpaint", "sdxl-inpaint"])
    );
    // the browser: MI-GAN and Classic
    assert_eq!(offered(&browser), ["migan", "classic"]);
    assert_eq!(ExpandModel::recommended(&browser), ExpandModel::MiGan);
    // a phone's host gives its memory limit
    let mut s = Session::with_demo();
    s.set_device(DeviceProfile { memory_bytes: None, ..phone(1, true) });
    s.set_app_memory(Some(5 << 30));
    assert_eq!(s.device.memory_bytes, Some(5 * GB));
    s.set_device(computer(16, false, 8));
    s.set_app_memory(Some(1 << 30));
    assert_eq!(s.device.memory_bytes, Some(16 * GB), "a computer counts its RAM");
}

#[test]
fn the_chosen_model_is_kept_and_automatic_follows_the_device() {
    let mut s = session();
    assert_eq!(s.chosen_expand_model(), ExpandModel::Lama);
    let r = s.execute("crop.expandModel", &json!({"model": "migan"})).unwrap();
    assert_eq!((r["model"].as_str(), r["automatic"].as_bool(), r["ready"].as_bool()), (Some("migan"), Some(false), Some(false)));
    assert_eq!(s.expand.preferred, Some(ExpandModel::MiGan));
    let list = s.execute("crop.expandModels", &json!({})).unwrap();
    assert_eq!(list["automatic"], false);
    assert!(list["models"].as_array().unwrap().iter().any(|m| m["id"] == "migan" && m["chosen"] == true));
    // a model this device doesn't run is refused, an unknown one too
    let e = s.execute("crop.expandModel", &json!({"model": "sdxl-inpaint"})).unwrap_err().to_string();
    assert!(e.contains("doesn't run on this device"), "{e}");
    assert!(s.execute("crop.expandModel", &json!({"model": "dall-e"})).is_err());
    assert!(s.execute("crop.expandModel", &json!({})).is_err());
    assert_eq!(s.expand.preferred, Some(ExpandModel::MiGan));
    // Classic chosen: Generate uses it without a model named
    s.execute("crop.expandModel", &json!({"model": "classic"})).unwrap();
    assert_eq!(s.default_expand_model(), ExpandModel::Classic);
    // back to Automatic; a choice the device stops running falls back to Automatic's
    let r = s.execute("crop.expandModel", &json!({"model": "auto"})).unwrap();
    assert_eq!((r["model"].as_str(), r["automatic"].as_bool()), (Some("lama"), Some(true)));
    s.execute("crop.expandModel", &json!({"model": "lama"})).unwrap();
    s.set_device(DeviceProfile { class: DeviceClass::Phone, memory_bytes: Some(GB), gpu: false, cores: 4 });
    assert_eq!(s.chosen_expand_model(), ExpandModel::MiGan);
}

/// With the real models (never part of the repository): each paints the strip and stores it.
/// MI-GAN and LaMa from their files (`$LIGHTCRAFT_MIGAN`, `$LIGHTCRAFT_LAMA`); a diffusion model
/// from a models folder holding its folder (`$LIGHTCRAFT_MODELS/sd15-inpaint/unet/…`), named by
/// `$LIGHTCRAFT_DIFFUSION` (`sd15-inpaint`, `kandinsky22-inpaint`, `sdxl-inpaint`). On a CPU a
/// diffusion model takes minutes.
#[test]
fn the_models_paint_the_new_area() {
    let migan = std::env::var_os("LIGHTCRAFT_MIGAN");
    let lama = std::env::var_os("LIGHTCRAFT_LAMA");
    let diffusion = std::env::var("LIGHTCRAFT_DIFFUSION").ok().and_then(|id| ExpandModel::from_id(&id)).filter(|m| m.diffusion());
    let models = std::env::var_os("LIGHTCRAFT_MODELS");
    let mut todo = vec![(ExpandModel::MiGan, migan), (ExpandModel::Lama, lama)];
    if let (Some(m), Some(dir)) = (diffusion, models) {
        todo.push((m, Some(dir)));
    }
    for (model, path) in todo {
        let Some(path) = path else { continue };
        let mut s = Session::with_demo();
        // (whatever this machine is, it runs every model here)
        s.set_device(computer(64, false, 16));
        match model {
            ExpandModel::MiGan => s.install_eraser(&std::fs::read(&path).unwrap()).unwrap(),
            ExpandModel::Lama => {
                let dir = std::env::temp_dir().join(format!("lc-expand-{}", std::process::id()));
                std::fs::create_dir_all(dir.join("lama")).unwrap();
                let file = dir.join("lama").join(lightcraft_erase::lama::FILE);
                if std::fs::hard_link(&path, &file).is_err() {
                    std::fs::copy(&path, &file).unwrap();
                }
                s.enhancer.dir = Some(dir);
            }
            _ => s.enhancer.dir = Some(path.into()),
        }
        if !s.expand_ready(model) {
            continue;
        }
        s.execute("crop.expand", &json!({"on": true})).unwrap();
        s.execute("crop.aspect", &json!({"aspect": "1x1"})).unwrap();
        let done = s.execute("crop.generate", &json!({"model": model.id()})).unwrap();
        assert_eq!(done["model"], model.id());
        assert!(done["passes"].as_u64().unwrap() >= 1);
        let id = s.active().unwrap();
        assert!(s.render_now(id, 300, 300).unwrap().image.data.iter().all(|p| p[3] == 255));
    }
}

/// A picture of `rgb` pixels as PNG bytes.
fn png(w: usize, h: usize, f: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
    let img = lightcraft_raster::Rgba8::from_fn(w, h, |x, y| {
        let p = f(x, y);
        [p[0], p[1], p[2], 255]
    });
    lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap()
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn unb64(text: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(text).unwrap()
}

/// A painter outside the engine (Apple Image Playground in a native frontend) is given the canvas as a
/// picture and its answer becomes the fill, stored like any model's: one undo step, the photo as it is.
#[test]
fn an_outside_painter_gets_the_canvas_and_its_picture_becomes_the_fill() {
    let mut s = Session::with_demo();
    s.execute("crop.expand", &json!({})).unwrap();
    // nothing past the photo yet: no canvas
    let e = s.execute("crop.expandCanvas", &json!({})).unwrap_err().to_string();
    assert!(e.contains("nothing past the photo"), "{e}");
    s.execute("crop.set", &json!({"rect": [-0.2, 0.0, 1.0, 1.0]})).unwrap();
    let c = s.execute("crop.expandCanvas", &json!({"maxEdge": 400})).unwrap();
    let (w, h) = (c["width"].as_u64().unwrap() as usize, c["height"].as_u64().unwrap() as usize);
    assert!(w.max(h) <= 400 && w.min(h) > 16, "{w} x {h}");
    let canvas = lightcraft_codecs::decode(&unb64(c["png"].as_str().unwrap()), Default::default()).unwrap().to_srgb8();
    assert_eq!((canvas.width, canvas.height), (w, h));
    let key = c["key"].as_u64().unwrap();
    // its answer: the canvas again, bluer, at twice the size (a painter's own size)
    let answer = png(w * 2, h * 2, |x, y| {
        let p = canvas.get(x / 2, y / 2);
        [p[0] / 2, p[1], p[2].saturating_add(60)]
    });
    let done = s.execute("crop.applyExpandPicture", &json!({"key": key, "model": "appleCloud", "png": b64(&answer)})).unwrap();
    assert_eq!(done["model"], "appleCloud");
    assert_eq!(done["passes"], 0);
    let d = s.develop_of(s.active().unwrap()).unwrap();
    assert_eq!(d.expand_fill.as_ref().map(|f| f.model.as_str()), Some("appleCloud"));
    // the picture can come as a file, too
    let file = std::env::temp_dir().join(format!("lc-expand-picture-{}.png", std::process::id()));
    std::fs::write(&file, &answer).unwrap();
    s.execute("crop.applyExpandPicture", &json!({"key": key, "path": file.to_string_lossy()})).unwrap();
    let _ = std::fs::remove_file(&file);
    // each is one undo step, "Generative Expand"
    s.execute("edit.undo", &json!({})).unwrap();
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(!has_fill(&s));
}

#[test]
fn an_outside_picture_is_refused_when_it_does_not_fit() {
    let mut s = Session::with_demo();
    s.execute("crop.expand", &json!({})).unwrap();
    s.execute("crop.set", &json!({"rect": [-0.2, 0.0, 1.0, 1.0]})).unwrap();
    let c = s.execute("crop.expandCanvas", &json!({"maxEdge": 300})).unwrap();
    let (w, h, key) = (c["width"].as_u64().unwrap() as usize, c["height"].as_u64().unwrap() as usize, c["key"].as_u64().unwrap());
    let good = png(w, h, |_, _| [120, 130, 140]);
    let apply = |s: &mut Session, p: serde_json::Value| s.execute("crop.applyExpandPicture", &p).unwrap_err().to_string();
    // not a picture; a picture of another shape; a painter that isn't one
    assert!(apply(&mut s, json!({"key": key, "png": b64(b"not a picture")})).contains("couldn't be read"));
    assert!(apply(&mut s, json!({"key": key, "png": b64(&png(w / 4, h, |_, _| [1, 2, 3]))})).contains("shape"));
    assert!(apply(&mut s, json!({"key": key, "model": "dall-e", "png": b64(&good)})).contains("unknown painter"));
    assert!(apply(&mut s, json!({"png": b64(&good)})).contains("key"));
    assert!(apply(&mut s, json!({"key": key})).contains("path"));
    assert!(apply(&mut s, json!({"key": key, "path": "/definitely/not/here.png"})).contains("couldn't be read"));
    // the crop moved while the picture was being made
    s.execute("crop.set", &json!({"rect": [-0.3, 0.0, 1.0, 1.0]})).unwrap();
    assert!(apply(&mut s, json!({"key": key, "png": b64(&good)})).contains("crop changed"));
    assert!(!has_fill(&s));
    // Generate itself doesn't take it: the app's sheet does
    let e = s.execute("crop.generate", &json!({"model": "appleCloud"})).unwrap_err().to_string();
    assert!(e.contains("crop.applyExpandPicture"), "{e}");
}

#[test]
fn a_phone_without_the_room_refuses_a_diffusion_model_instead_of_being_ended() {
    use crate::expand::room_error;
    // 1.5 GB left on a phone: Stable Diffusion 1.5 would be ended by the system, so it says why
    let e = room_error(ExpandModel::Sd15, Some(3 * GB as usize / 2)).expect("too little room");
    assert!(e.contains("Not enough memory") && e.contains("Stable Diffusion 1.5") && e.contains("1.5 GB free"), "{e}");
    // what an iPhone 17 Pro has free at launch: the system ended it at its limit (card #616)
    let e = room_error(ExpandModel::Sd15, Some(6_000 << 20)).expect("an iPhone's 6 GB is too little");
    assert!(e.contains("7.0 GB needed"), "{e}");
    assert!(room_error(ExpandModel::Sd15, Some(8 * GB as usize)).is_none());
    // no limit (a computer), and models that need no room check
    assert!(room_error(ExpandModel::Sd15, None).is_none());
    assert!(room_error(ExpandModel::Lama, Some(0)).is_none());
}

/// Where a frontend runs Stable Diffusion 1.5 (Core ML, 6-bit, the neural accelerator), a phone that may use 2 GB is offered it
/// for a download of about 0.95 GB, and once it is downloaded it paints in place of the engine's own copy. (One test: the
/// runner is process-wide.)
#[cfg(feature = "enhance")]
#[test]
fn a_frontends_stable_diffusion_is_offered_downloaded_and_used_first() {
    use lightcraft_vision::host::{Request, set_runner};
    let _runner = crate::expand::HOST_RUNNER_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let id = "sd15-inpaint-coreml";
    let root = std::env::temp_dir().join(format!("lc-sd15-host-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let phone = |gb: u64| DeviceProfile { class: DeviceClass::Phone, memory_bytes: Some(gb * GB), gpu: true, cores: 6 };
    let mut s = Session::with_demo();
    s.enhancer.dir = Some(root.clone());
    s.set_device(phone(3));
    let choice = |s: &Session| s.expand_choices().into_iter().find(|c| c.label == ExpandModel::Sd15.label()).unwrap();
    // no frontend runs models: the engine's own copy needs 4 GB, which this phone may not use
    set_runner(None);
    assert!(!s.expand_available(ExpandModel::Sd15) && !choice(&s).available);
    set_runner(Some(std::sync::Arc::new(|_: &Request<'_>| Err("not run here".to_string()))));
    // (the app's `hostModels` offers it)
    s.enhancer.host_models.insert(id.into(), Vec::new());
    assert!(s.expand_available(ExpandModel::Sd15), "the accelerator's copy needs 2 GB, not 4");
    s.set_device(phone(1));
    assert!(!s.expand_available(ExpandModel::Sd15), "1 GB is too little even for it");
    s.set_device(phone(3));
    let c = choice(&s);
    assert!(c.available && !c.ready);
    assert_eq!(c.download_id, id);
    assert!((900_000_000..1_000_000_000).contains(&c.download_bytes), "{}", c.download_bytes);
    assert!(c.restricted, "the licence lists uses that aren't allowed");
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    let e = s.expand_job(s.active().unwrap(), Some(ExpandModel::Sd15)).map(|_| ()).unwrap_err();
    assert!(e.contains(id) && e.contains("1.0 GB"), "the download that is asked for is the conversion: {e}");
    // downloaded (every file in place): ready, and the engine's own loader isn't used
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    for f in lightcraft_enhance::models::SD15_COREML.files {
        std::fs::write(dir.join(f.name), b"x").unwrap();
    }
    if !crate::expand::HOST_MODELS_LISTED {
        assert!(!s.expand_ready(ExpandModel::Sd15) && s.sd15_host_dir().is_none(), "not a model of this system: its files don't count");
        set_runner(None);
        let _ = std::fs::remove_dir_all(&root);
        lightcraft_testkit::skip!(System, "the Core ML conversions are models of Apple's systems only");
        return;
    }
    assert!(s.expand_ready(ExpandModel::Sd15) && choice(&s).ready);
    assert_eq!(s.sd15_host_dir(), Some(dir.clone()));
    let load = crate::expand::load_diffusion_for_test(ExpandModel::Sd15, &dir);
    assert!(load.contains("CLIP vocabulary"), "it went to the frontend's painter (these tokenizer files are not real): {load}");
    // turned off: not ready (the engine's copy isn't here)
    s.execute("models.setEnabled", &json!({"id": id, "enabled": false})).unwrap();
    assert!(!s.expand_ready(ExpandModel::Sd15));
    set_runner(None);
    let _ = std::fs::remove_dir_all(&root);
}

/// Card #616: a phone whose frontend runs Stable Diffusion 1.5 (Core ML) but that still holds the engine's own copy (fp16 on
/// the GPU, downloaded by an older version or from Settings) never loads the engine's: on an iPhone 17 Pro that went past the
/// app's 6.6 GB limit and iOS ended the app. Generate, Ready, Remove's Ultra and Settings all ask for the frontend's copy.
#[cfg(feature = "enhance")]
#[test]
fn a_phone_never_loads_the_engines_own_stable_diffusion() {
    use lightcraft_vision::host::{Request, set_runner};
    let _runner = crate::expand::HOST_RUNNER_TEST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let host_id = "sd15-inpaint-coreml";
    let root = std::env::temp_dir().join(format!("lc-sd15-phone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mut s = Session::with_demo();
    s.enhancer.dir = Some(root.clone());
    // an iPhone 17 Pro: 6 GB for the app, a GPU
    s.set_device(DeviceProfile { class: DeviceClass::Phone, memory_bytes: Some(6 * GB), gpu: true, cores: 6 });
    // the engine's own copy, every file in place
    let own = root.join(ExpandModel::Sd15.id());
    for part in lightcraft_diffuse::models::SD15.parts {
        std::fs::create_dir_all(own.join(part.dir)).unwrap();
        for f in part.files {
            std::fs::write(own.join(part.dir).join(f.name), b"x").unwrap();
        }
    }
    assert!(s.enhancer.installed(ExpandModel::Sd15.id()), "the engine's files are in place");
    // no frontend runs models (the egui app): Stable Diffusion 1.5 isn't offered here at all
    set_runner(None);
    assert!(!s.expand_available(ExpandModel::Sd15) && !s.expand_ready(ExpandModel::Sd15));
    assert_eq!(s.recommended_expand_model(), ExpandModel::Lama);
    // the native app runs it on the neural accelerator, not downloaded yet
    set_runner(Some(std::sync::Arc::new(|_: &Request<'_>| Err("not run here".to_string()))));
    s.enhancer.host_models.insert(host_id.into(), Vec::new());
    assert!(s.expand_available(ExpandModel::Sd15));
    assert_eq!(s.recommended_expand_model(), ExpandModel::Sd15, "Automatic still picks it on the phone");
    assert!(!s.expand_ready(ExpandModel::Sd15), "the engine's files don't make it ready here");
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    s.execute("crop.set", &json!({"rect": [-0.2, 0.0, 1.0, 1.0]})).unwrap();
    let e = s.expand_job(s.active().unwrap(), Some(ExpandModel::Sd15)).map(|_| ()).unwrap_err();
    assert!(e.contains(crate::expand::NOT_INSTALLED) && e.contains(host_id), "Generate asks for the frontend's copy: {e}");
    let e = s.execute("crop.generate", &json!({"model": "sd15-inpaint"})).unwrap_err().to_string();
    assert!(e.contains(host_id), "{e}");
    // Remove's Ultra doesn't paint with it either
    assert_eq!(s.ultra_model(), None);
    assert_eq!(s.ultra_pick(), Some(ExpandModel::Sd15));
    // Settings → AI Models doesn't offer the engine's copy on the phone
    let models = s.models();
    let find = |id: &str| models.iter().find(|m| m.id == id).unwrap();
    assert!(!find(ExpandModel::Sd15.id()).available, "the engine's copy isn't offered");
    if !crate::expand::HOST_MODELS_LISTED {
        assert!(!models.iter().any(|m| m.id == host_id), "not a model of this system");
        set_runner(None);
        let _ = std::fs::remove_dir_all(&root);
        lightcraft_testkit::skip!(System, "the Core ML conversions are models of Apple's systems only");
        return;
    }
    assert!(find(host_id).available, "the frontend's is");
    // once the frontend's copy is downloaded, that one is used
    let dir = root.join(host_id);
    std::fs::create_dir_all(&dir).unwrap();
    for f in lightcraft_enhance::models::SD15_COREML.files {
        std::fs::write(dir.join(f.name), b"x").unwrap();
    }
    assert!(s.expand_ready(ExpandModel::Sd15));
    assert_eq!(s.ultra_model(), Some(ExpandModel::Sd15));
    assert!(s.expand_job(s.active().unwrap(), Some(ExpandModel::Sd15)).is_ok());
    set_runner(None);
    let _ = std::fs::remove_dir_all(&root);
}

/// A Generate a paste left to be made again, run on a photo other than the active one, joins the paste's undo step: one
/// Undo takes back the paste and its fill (card #898).
#[test]
fn a_pasted_expand_generated_again_joins_the_paste() {
    let mut s = session();
    let ids = s.visible().to_vec();
    s.execute("library.select", &json!({"ids": [ids[0].0]})).unwrap();
    s.execute("crop.expand", &json!({"on": true})).unwrap();
    s.execute("crop.set", &json!({"rect": [-0.3, 0.0, 1.3, 1.0]})).unwrap();
    s.execute("crop.generate", &json!({"model": "classic"})).unwrap();
    s.execute("develop.copy", &json!({"groups": ["crop"]})).unwrap();
    let r = s.execute("develop.paste", &json!({"ids": [ids[1].0]})).unwrap();
    assert_eq!(r["ai"][0]["expand"], true, "{r}");
    let steps = s.undo.len();
    s.execute("crop.generate", &json!({"photo": ids[1].0, "model": "classic", "wait": false, "join": true})).unwrap();
    let start = std::time::Instant::now();
    let res = loop {
        if let Some(r) = s.poll_expand() {
            break r;
        }
        assert!(start.elapsed().as_secs() < 60, "Classic never finished");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert_eq!(res, Ok(ExpandModel::Classic));
    assert_eq!(s.active(), Some(ids[0]));
    assert!(s.develop_of(ids[1]).unwrap().expand_fill.is_some(), "painted on the photo pasted onto");
    assert_eq!(s.undo.len(), steps, "its step joined the paste's");
    s.execute("edit.undo", &json!({})).unwrap();
    let d = s.develop_of(ids[1]).unwrap();
    assert!(d.expand_fill.is_none() && !d.crop.expand, "one Undo takes back the paste and its fill");
}

/// A phone that leaves Generate to a computer: its canvas says in its alpha what the model paints, the computer paints
/// it (MI-GAN when `$LIGHTCRAFT_MIGAN` names a copy) without touching its own library, and the phone stores the answer
/// as that model's fill, as a Generate of its own would.
#[test]
fn a_canvas_painted_on_another_device_becomes_that_models_fill() {
    let mut phone = Session::with_demo();
    phone.execute("crop.expand", &json!({})).unwrap();
    phone.execute("crop.set", &json!({"rect": [-0.2, 0.0, 1.0, 1.0]})).unwrap();
    let c = phone.execute("crop.expandCanvas", &json!({"maxEdge": 300, "mask": true})).unwrap();
    let (w, h, key) = (c["width"].as_u64().unwrap() as usize, c["height"].as_u64().unwrap() as usize, c["key"].as_u64().unwrap());
    let canvas = lightcraft_codecs::decode(&unb64(c["png"].as_str().unwrap()), Default::default()).unwrap().to_srgb8();
    // the new area is on the left, the photo on the right
    assert_eq!((canvas.get(1, h / 2)[3], canvas.get(w - 2, h / 2)[3]), (0, 255));

    // the computer refuses what it can't paint, and nothing runs
    let mut mac = session();
    let start = |s: &mut Session, p: serde_json::Value| s.execute("crop.paintCanvas", &p).unwrap_err().to_string();
    assert!(start(&mut mac, json!({"model": "classic", "png": c["png"]})).contains("Classic"));
    assert!(start(&mut mac, json!({"model": "migan", "png": b64(b"not a picture")})).contains("PNG"));
    assert!(start(&mut mac, json!({"model": "migan", "png": b64(&png(1100, 8, |_, _| [9, 9, 9]))})).contains("at most"));
    assert!(start(&mut mac, json!({"model": "nope", "png": c["png"]})).contains("unknown model"));
    assert_eq!(mac.execute("crop.paintCanvasState", &json!({})).unwrap()["state"], "idle");

    // its answer: blue over the new area; a diffusion model's is stored as it was painted
    let answer = png(w, h, |x, y| {
        let p = canvas.get(x, y);
        if p[3] == 0 { [20, 40, 200] } else { [p[0], p[1], p[2]] }
    });
    let done = phone.execute("crop.applyExpandPicture", &json!({"key": key, "model": "sdxl-inpaint", "png": b64(&answer)})).unwrap();
    assert_eq!(done["model"], "sdxl-inpaint");
    let d = phone.develop_of(phone.active().unwrap()).unwrap();
    assert_eq!(d.expand_fill.as_ref().map(|f| f.model.as_str()), Some("sdxl-inpaint"));
    assert!(phone.execute("crop.applyExpandPicture", &json!({"key": key, "model": "classic", "png": b64(&answer)})).is_err());

    // an answer that came back once another photo was open is stored on the photo it was painted for
    let first = phone.active().unwrap();
    phone.execute("crop.set", &json!({"rect": [-0.25, 0.0, 1.0, 1.0]})).unwrap();
    let again = phone.execute("crop.expandCanvas", &json!({"maxEdge": 300, "mask": true})).unwrap();
    let (aw, ah) = (again["width"].as_u64().unwrap() as usize, again["height"].as_u64().unwrap() as usize);
    let other = phone.catalog.photos().map(|p| p.id).find(|id| *id != first).unwrap();
    phone.execute("library.select", &json!({"ids": [other.0], "active": other.0})).unwrap();
    assert_eq!(phone.active(), Some(other));
    let late = json!({"key": again["key"], "model": "migan", "png": b64(&png(aw, ah, |_, _| [200, 40, 20])), "photo": first.0});
    assert_eq!(phone.execute("crop.applyExpandPicture", &late).unwrap()["photo"], first.0);
    assert_eq!(phone.develop_of(first).unwrap().expand_fill.as_ref().map(|f| f.model.as_str()), Some("migan"));
    assert!(phone.develop_of(other).unwrap().expand_fill.is_none());
    assert!(phone.execute("crop.applyExpandPicture", &json!({"key": 1, "png": b64(&answer), "photo": 999_999})).is_err());

    // the whole way, with a model this machine has
    let Some(file) = std::env::var_os("LIGHTCRAFT_MIGAN") else { return };
    mac.set_device(computer(64, false, 16));
    mac.install_eraser(&std::fs::read(file).unwrap()).unwrap();
    let before = mac.develop_of(mac.active().unwrap()).unwrap();
    mac.execute("crop.paintCanvas", &json!({"model": "migan", "png": c["png"]})).unwrap();
    assert!(mac.execute("crop.paintCanvas", &json!({"model": "migan", "png": c["png"]})).unwrap_err().to_string().contains("already"));
    let painted = loop {
        let st = mac.execute("crop.paintCanvasState", &json!({})).unwrap();
        match st["state"].as_str().unwrap() {
            "running" => std::thread::sleep(std::time::Duration::from_millis(20)),
            "done" => break st["png"].as_str().unwrap().to_string(),
            other => panic!("{other}: {st}"),
        }
    };
    assert_eq!(mac.execute("crop.paintCanvasState", &json!({})).unwrap()["state"], "idle");
    assert_eq!(mac.develop_of(mac.active().unwrap()).unwrap(), before);
    let done = phone.execute("crop.applyExpandPicture", &json!({"key": key, "model": "migan", "png": painted})).unwrap();
    assert_eq!(done["model"], "migan");
}
