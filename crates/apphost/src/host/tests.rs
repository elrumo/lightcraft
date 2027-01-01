use std::cell::RefCell;

use super::*;

/// A host with the events read so far and not yet asked for: one poll can bring several, and a test
/// waiting for one of them must not lose the others.
struct Watch {
    host: Host,
    backlog: RefCell<VecDeque<Value>>,
}

impl std::ops::Deref for Watch {
    type Target = Host;
    fn deref(&self) -> &Host {
        &self.host
    }
}

impl Watch {
    fn new(host: Host) -> Self {
        Watch { host, backlog: RefCell::new(VecDeque::new()) }
    }

    /// The first event, read now or before, that matches `want` (within 30 s).
    fn wait_for(&self, want: impl Fn(&Value) -> bool) -> Value {
        let t0 = Instant::now();
        loop {
            {
                let mut backlog = self.backlog.borrow_mut();
                if let Some(i) = backlog.iter().position(&want) {
                    return backlog.remove(i).unwrap();
                }
            }
            self.backlog.borrow_mut().extend(self.host.poll(Duration::from_millis(50)));
            assert!(t0.elapsed() < Duration::from_secs(30), "no matching event in {:?}", self.backlog.borrow());
        }
    }

    fn reply_to(&self, id: u64) -> Value {
        self.wait_for(|e| e["kind"] == "reply" && e["id"] == id)
    }
}

fn demo() -> Watch {
    let tmp = std::env::temp_dir().join(format!("lc-host-{}-{}", std::process::id(), lightcraft_preview::next_tick()));
    std::fs::create_dir_all(&tmp).unwrap();
    let config = OpenConfig { demo: true, tmp: Some(tmp.to_string_lossy().to_string()), render_threads: Some(2), ..Default::default() };
    Watch::new(Host::open(config).unwrap().0)
}

// A phone's host keeps the photo-understanding models where Super Resolution's go (caches iOS doesn't back up), laid
// out as on a computer, so a build with their code can download and run them
#[test]
fn a_phone_keeps_the_vision_models_in_its_caches() {
    let tmp = std::env::temp_dir().join(format!("lc-host-vision-{}-{}", std::process::id(), lightcraft_preview::next_tick()));
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config = OpenConfig {
        demo: true,
        tmp: Some(tmp.to_string_lossy().to_string()),
        home: Some(home.to_string_lossy().to_string()),
        render_threads: Some(2),
        ..Default::default()
    };
    let h = Watch::new(Host::open(config).unwrap().0);
    let list = h.call(&req(1, "engine.execute", json!({"command": "models.list"})), Duration::from_secs(60));
    let model = |id: &str| list["result"]["models"].as_array().unwrap().iter().find(|m| m["id"] == id).unwrap().clone();
    let models = home.join("Library/Caches/LightCraft/models/siglip2");
    assert_eq!(model("siglip2")["dir"], json!(models.to_string_lossy()), "{list}");
    assert_eq!(model("ppocr")["dir"], json!(models.join("ocr").to_string_lossy()));
    assert_eq!(model("nsfw")["dir"], json!(models.join("nsfw").to_string_lossy()));
    // (whether the search model fits a phone is the engine's to say, from the device: tests_catch_up)
    let _ = std::fs::remove_dir_all(&tmp);
}

fn req(id: u64, method: &str, params: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"id": id, "method": method, "params": params})).unwrap()
}

// The demo library opens on the engine thread and answers commands, in order, as reply events
#[test]
fn commands_are_answered_in_order_as_events() {
    let h = demo();
    h.submit(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 3}}))).unwrap();
    h.submit(&req(2, "engine.execute", json!({"command": "no.such.command"}))).unwrap();
    let first = h.reply_to(1);
    assert_eq!(first["result"]["photos"].as_array().map(Vec::len), Some(3), "{first}");
    let second = h.reply_to(2);
    assert_eq!(second["error"]["code"], "unknownCommand", "{second}");
    let commands = h.call(&req(3, "engine.commands", json!({})), Duration::from_secs(30));
    let ids: Vec<&str> = commands["result"].as_array().unwrap().iter().filter_map(|c| c["id"].as_str()).collect();
    assert!(ids.contains(&"develop.set") && ids.contains(&"app.export"), "{ids:?}");
}

// What the frontend sends that isn't a request is an answer, never a crash
#[test]
fn bad_requests_are_errors() {
    let h = demo();
    assert_eq!(h.submit(b"{not json").unwrap_err().code, "badRequest");
    let r = h.call(&req(4, "no.such.method", json!({})), Duration::from_secs(30));
    assert_eq!(r["error"]["code"], "unknownMethod", "{r}");
    let r = h.call(&req(5, "render.view", json!({"photo": 1})), Duration::from_secs(30));
    assert_eq!(r["error"]["code"], "badParams", "{r}");
    let r = h.call(&req(6, "render.cancel", json!({"slots": ["nope"]})), Duration::from_secs(30));
    assert_eq!(r["error"]["code"], "badParams", "{r}");
    let r = h.call(&req(7, "ui.screenshot", json!({})), Duration::from_secs(1));
    assert!(r["error"].is_object(), "nobody answers the UI in a test: {r}");
}

// A thumbnail arrives as an image event whose pixels are a lease the frontend takes and releases
#[test]
fn a_thumbnail_arrives_as_a_leased_image() {
    let h = demo();
    let state = h.call(&req(1, "host.state", json!({})), Duration::from_secs(30));
    assert!(state["result"]["visibleCount"].as_u64().unwrap() > 0, "{state}");
    let first = h.call(&req(2, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    h.submit(&req(3, "render.thumb", json!({"photo": photo, "edge": 128}))).unwrap();
    let img = h.wait_for(|e| e["kind"] == "image" && e["slot"] == format!("thumb:{photo}"));
    let token = img["token"].as_u64().unwrap();
    let pixels = h.leases().take_image(token).expect("the picture is there until released");
    assert_eq!((pixels.width, pixels.height), (img["width"].as_u64().unwrap() as u32, img["height"].as_u64().unwrap() as u32));
    assert!(pixels.width <= 128 && pixels.height <= 128 && pixels.len == (pixels.width * pixels.height * 4) as usize);
    h.leases().release(token);
    assert!(h.leases().take_image(token).is_none());
}

// A frontend that draws a thumbnail itself and now draws it differently, the photo's settings unchanged (a steadied clip once
// its camera's motion is measured, HB-809), says so: the thumbnail comes again without the cell asking
#[test]
fn a_thumbnail_the_frontend_redraws_comes_again_unasked() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    let slot = format!("thumb:{photo}");
    h.submit(&req(2, "render.thumb", json!({"photo": photo, "edge": 128}))).unwrap();
    let img = h.wait_for(|e| e["kind"] == "image" && e["slot"] == slot);
    h.leases().release(img["token"].as_u64().unwrap());
    let r = h.call(&req(3, "render.redrawThumb", json!({"photos": [photo]})), Duration::from_secs(30));
    assert!(r["error"].is_null(), "{r}");
    let again = h.wait_for(|e| e["kind"] == "image" && e["slot"] == slot);
    h.leases().release(again["token"].as_u64().unwrap());
    let r = h.call(&req(4, "render.redrawThumb", json!({})), Duration::from_secs(30));
    assert_eq!(r["error"]["code"], "badParams", "{r}");
}

// A frontend that lets thumbnails go says so (`render.retain` with `max`): asked for again, they come again. Without
// it the host takes them for still shown and sends nothing (a native grid's cells stayed blank zoomed out)
#[test]
fn thumbnails_let_go_come_again_when_asked() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 2}})), Duration::from_secs(30));
    let ids: Vec<u64> = first["result"]["photos"].as_array().unwrap().iter().filter_map(|p| p["id"].as_u64()).collect();
    assert_eq!(ids.len(), 2, "{first}");
    for id in &ids {
        h.submit(&req(2, "render.thumb", json!({"photo": id, "edge": 128}))).unwrap();
        h.wait_for(|e| e["kind"] == "image" && e["slot"] == format!("thumb:{id}"));
    }
    h.call(&req(3, "render.retain", json!({"thumbs": [], "max": 1})), Duration::from_secs(30));
    h.submit(&req(4, "render.thumb", json!({"photo": ids[0], "edge": 128}))).unwrap();
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == format!("thumb:{}", ids[0]));
}

// A native grid cell asks for its thumbnail once, when it appears. The host keeps asking while the cell is
// on screen (the engine downloads a synced photo's preview only while asked), and the render that
// failed for want of the preview runs again by itself once the preview has landed
#[test]
fn a_thumbnail_asked_once_renders_when_its_preview_lands() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let tmp = std::env::temp_dir().join(format!("lc-host-{}-{}", std::process::id(), lightcraft_preview::next_tick()));
    std::fs::create_dir_all(&tmp).unwrap();
    let config = OpenConfig { demo: true, tmp: Some(tmp.to_string_lossy().to_string()), render_threads: Some(1), ..Default::default() };
    let (events, (tx, _rx)) = (Arc::new(Events::default()), channel());
    let mut e = Engine::start(&config, events.clone(), Arc::new(Leases::default()), tx).unwrap();
    let landed = Arc::new(AtomicBool::new(false));
    let l = landed.clone();
    // (thumbnails load through the reduced loader when there is one: this test's loader is the plain one)
    e.session.media.reduced_loader = None;
    e.session.media.file_loader = Some(Arc::new(move |_, _, _| {
        if !l.load(Ordering::SeqCst) {
            return Err("still downloading".into());
        }
        let mut image = lightcraft_raster::Rgb32f::new(8, 8);
        image.data.fill([0.3, 0.2, 0.1]);
        Ok((image, Default::default()))
    }));
    let id = PhotoId(9_000_001);
    let photo = lightcraft_catalog::Photo::new(id, lightcraft_catalog::Source::File { path: "a.jpg".into() }, "a.jpg", "JPEG", 8, 8, "2026-01-01");
    e.session.catalog.apply(lightcraft_catalog::Op::AddPhoto { photo: Box::new(photo) }).unwrap();
    let slot = format!("thumb:{}", id.0);
    let seen = |e: &mut Engine, want: &dyn Fn(&Value) -> bool| {
        let t0 = Instant::now();
        loop {
            e.tick();
            if events.poll(Duration::from_millis(5)).iter().any(want) {
                return;
            }
            assert!(t0.elapsed() < Duration::from_secs(30), "no matching event");
        }
    };
    e.handle(Msg::Request(Request { id: 1, method: "render.thumb".into(), params: json!({"photo": id.0, "edge": 64}) }));
    seen(&mut e, &|ev| ev["kind"] == "renderFailed" && ev["slot"] == slot.as_str());
    assert!(e.thumbs_wanted.contains_key(&id), "a cell without a picture is asked for again");
    landed.store(true, Ordering::SeqCst);
    e.session.media.note_arrived(id);
    seen(&mut e, &|ev| ev["kind"] == "image" && ev["slot"] == slot.as_str());
    e.tick();
    assert!(!e.thumbs_wanted.contains_key(&id), "not asked for again once it has its picture");
    // a cell that scrolled away is let go
    e.thumbs_wanted.insert(id, (64, 10));
    e.handle(Msg::Request(Request { id: 2, method: "render.retain".into(), params: json!({"thumbs": []}) }));
    assert!(e.thumbs_wanted.is_empty());
}

// Against a live sync server, as a native grid asks: each thumbnail once, when its cell appears. Not run in
// CI: `LC_LIVE_LIBRARY=<a library signed in to the server> [LC_LIVE_THUMBS=120] cargo test -p lightcraft-apphost
// --release -- --ignored --nocapture live_thumbs` (the library's photos must not have their originals here)
#[test]
#[ignore = "needs a library signed in to a live sync server (LC_LIVE_LIBRARY)"]
fn live_thumbs_asked_once_all_arrive() {
    let Some(dir) = std::env::var("LC_LIVE_LIBRARY").ok() else { return };
    let want = std::env::var("LC_LIVE_THUMBS").ok().and_then(|n| n.parse::<usize>().ok()).unwrap_or(120);
    let tmp = std::env::temp_dir().join(format!("lc-live-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let config = OpenConfig { library: Some(dir), tmp: Some(tmp.to_string_lossy().to_string()), render_threads: Some(2), ..Default::default() };
    let h = Watch::new(Host::open(config).unwrap().0);
    let t0 = Instant::now();
    let ids: Vec<u64> = loop {
        let r = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": want}})), Duration::from_secs(30));
        let ids: Vec<u64> = r["result"]["photos"].as_array().into_iter().flatten().filter_map(|p| p["id"].as_u64()).collect();
        if ids.len() >= want || (t0.elapsed() > Duration::from_secs(60) && !ids.is_empty()) {
            break ids;
        }
        assert!(t0.elapsed() < Duration::from_secs(300), "the library stayed empty: nothing on the server?");
        std::thread::sleep(Duration::from_secs(1));
    };
    println!("{} photos listed after {:.1?}", ids.len(), t0.elapsed());
    for id in &ids {
        h.submit(&req(2, "render.thumb", json!({"photo": id, "edge": 256}))).unwrap();
    }
    h.submit(&req(3, "render.retain", json!({"thumbs": ids}))).unwrap();
    let (t1, mut last, mut got) = (Instant::now(), Instant::now(), std::collections::HashSet::new());
    while got.len() < ids.len() && t1.elapsed() < Duration::from_secs(90) {
        for ev in h.host.poll(Duration::from_millis(100)) {
            if ev["kind"] == "image" && ev["slot"].as_str().is_some_and(|s| s.starts_with("thumb:")) {
                got.insert(ev["slot"].as_str().unwrap_or_default().to_string());
            }
        }
        if last.elapsed() > Duration::from_secs(5) {
            println!("{:>5.1?}: {} of {} thumbnails", t1.elapsed(), got.len(), ids.len());
            last = Instant::now();
        }
    }
    println!("{} of {} thumbnails after {:.1?}", got.len(), ids.len(), t1.elapsed());
    assert_eq!(got.len(), ids.len(), "cells asked for once stay blank");
}

// A slider drag: drafts while it moves, one undo step and a final render when it ends
#[test]
fn a_drag_renders_drafts_then_a_final_view() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    h.call(&req(2, "engine.execute", json!({"command": "library.select", "params": {"ids": [photo]}})), Duration::from_secs(30));
    h.call(&req(3, "engine.execute", json!({"command": "develop.beginInteraction", "params": {"label": "Exposure"}})), Duration::from_secs(30));
    h.call(
        &req(4, "engine.execute", json!({"command": "develop.set", "params": {"control": "light.exposure", "value": 0.5}})),
        Duration::from_secs(30),
    );
    h.submit(&req(5, "render.view", json!({"width": 160, "height": 120, "draft": true}))).unwrap();
    let draft = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main");
    assert_eq!((draft["draft"].as_bool(), draft["final"].as_bool()), (Some(true), Some(false)), "{draft}");
    assert!(draft["histogram"]["luma"].as_array().is_some_and(|b| b.len() == 256), "the loupe's picture has its histogram");
    h.call(&req(6, "engine.execute", json!({"command": "develop.endInteraction", "params": {}})), Duration::from_secs(30));
    let state = h.wait_for(|e| e["kind"] == "state" && e["state"]["undo"].is_string() && e["state"]["interaction"].is_null());
    assert!(state["state"]["undo"].as_str().unwrap().contains("Exposure"), "{state}");
    h.submit(&req(7, "render.view", json!({"width": 160, "height": 120}))).unwrap();
    let full = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main" && e["draft"] == false);
    assert_eq!(full["final"], true, "{full}");
    // drafts are never larger, and smaller on the CPU, as egui's loupe draws them (`DraftBudget`): a full-size one
    // per tick lags on a phone. A GPU drafts a first drag at the view's own size, so once the device is up (other
    // tests in this process may have brought it up) only a device still being created proves a CPU draft
    assert!(draft["width"].as_u64() <= full["width"].as_u64(), "draft {draft} vs full {full}");
    if !lightcraft_engine::gpu::ready() {
        assert!(draft["width"].as_u64() < full["width"].as_u64(), "a CPU draft is smaller: draft {draft} vs full {full}");
    }
}

// `render.view` names the render it asked for: the loupe's picture is that one once its key is the reply's (the
// native frontend says Lens Blur is still rendering until then), and an edit asks for another
#[test]
fn render_view_names_the_render_it_asked_for() {
    let h = demo();
    let t = Duration::from_secs(30);
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), t);
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    h.call(&req(2, "engine.execute", json!({"command": "library.select", "params": {"ids": [photo]}})), t);
    let asked = h.call(&req(3, "render.view", json!({"photo": photo, "width": 160, "height": 120})), t);
    let key = asked["result"]["key"].as_str().unwrap_or_else(|| panic!("{asked}")).to_string();
    let shown = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main" && e["final"] == true);
    assert_eq!(shown["key"].as_u64().map(|k| k.to_string()), Some(key.clone()), "{shown}");
    // the same view again: the same render, nothing new to wait for
    let again = h.call(&req(4, "render.view", json!({"photo": photo, "width": 160, "height": 120})), t);
    assert_eq!(again["result"]["key"].as_str(), Some(key.as_str()), "{again}");
    h.call(&req(5, "engine.execute", json!({"command": "develop.set", "params": {"control": "light.exposure", "value": 0.7}})), t);
    let edited = h.call(&req(6, "render.view", json!({"photo": photo, "width": 160, "height": 120})), t);
    let next = edited["result"]["key"].as_str().unwrap_or_else(|| panic!("{edited}")).to_string();
    assert_ne!(next, key, "an edit is another render");
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main" && e["key"].as_u64().map(|k| k.to_string()) == Some(next.clone()));
    // a draft is a render of its own too
    let draft = h.call(&req(7, "render.view", json!({"photo": photo, "width": 160, "height": 120, "draft": true})), t);
    assert!(draft["result"]["key"].as_str().is_some_and(|k| k != next), "{draft}");
}

// Closing saves and stops; the host refuses what comes after, and dropping it again is fine
#[test]
fn close_stops_the_engine() {
    let h = demo();
    h.close(Duration::from_secs(30));
    h.wait_for(|e| e["kind"] == "closed");
    assert_eq!(h.submit(&req(1, "host.state", json!({}))).unwrap_err().code, "closed");
    assert_eq!(h.call(&req(2, "host.state", json!({})), Duration::from_secs(1))["error"]["code"], "closed");
    h.close(Duration::from_secs(1));
}

// A library on disk: an edit made through the host is there when the library is opened again
#[test]
fn edits_are_saved_on_close() {
    let root = std::env::temp_dir().join(format!("lc-host-lib-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = OpenConfig {
        library: Some(root.join("Lib").to_string_lossy().to_string()),
        tmp: Some(root.join("tmp").to_string_lossy().to_string()),
        ..Default::default()
    };
    let (h, opened) = Host::open(config.clone()).unwrap();
    assert_eq!(opened["demo"], false, "{opened}");
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    h.call(&req(2, "engine.execute", json!({"command": "library.select", "params": {"ids": [photo]}})), Duration::from_secs(30));
    let r = h.call(&req(3, "engine.execute", json!({"command": "photo.rate", "params": {"rating": 4}})), Duration::from_secs(30));
    assert!(r["error"].is_null(), "{r}");
    drop(h);
    let (h, _) = Host::open(config).unwrap();
    let again = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    assert_eq!(again["result"]["photos"][0]["rating"], 4, "{again}");
    drop(h);
    let _ = std::fs::remove_dir_all(&root);
}

// An automation script runs at start: engine requests are answered, UI ones go to the frontend
#[test]
fn a_script_runs_and_writes_its_replies() {
    let tmp = std::env::temp_dir().join(format!("lc-host-script-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(
        tmp.join("tour.jsonl"),
        "{\"method\": \"host.state\"}\nnot json\n{\"sleep\": 1}\n{\"method\": \"ui.screenshot\", \"params\": {\"path\": \"shot.png\"}}\n",
    )
    .unwrap();
    let config = OpenConfig { demo: true, tmp: Some(tmp.to_string_lossy().to_string()), script: Some("tour.jsonl".into()), ..Default::default() };
    let h = Watch::new(Host::open(config).unwrap().0);
    let ui = h.wait_for(|e| e["kind"] == "uiRequest");
    assert_eq!(ui["method"], "ui.screenshot");
    assert_eq!(ui["params"]["path"], tmp.join("shot.png").to_string_lossy().as_ref(), "a relative path is beside the script");
    h.submit(&req(1, "ui.reply", json!({"id": ui["id"], "result": {"width": 3}}))).unwrap();
    let out = tmp.join("tour.out");
    let t0 = Instant::now();
    let text = loop {
        let text = std::fs::read_to_string(&out).unwrap_or_default();
        if text.lines().count() >= 4 {
            break text;
        }
        assert!(t0.elapsed() < Duration::from_secs(30), "{text}");
        std::thread::sleep(Duration::from_millis(10));
    };
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].contains("visibleCount"), "{text}");
    assert!(lines[1].contains("not a request"), "{text}");
    assert!(lines[3].contains("\"width\":3"), "{text}");
    drop(h);
    let _ = std::fs::remove_dir_all(&tmp);
}

// #377: a frontend that prepares its exports (`host.prepareExports`) gets the control channel's (or a script's) `app.export` as a
// `ui.export` request and runs it as its own; its answer is the export's reply. Its own `app.export` is the engine's as before.
#[test]
fn a_frontend_that_prepares_exports_runs_the_control_channels_export() {
    use std::io::{BufRead, BufReader, Write};
    let (host, _) = Host::open(OpenConfig { demo: true, render_threads: Some(1), ..Default::default() }).unwrap();
    let addr = control::start(0, host.tx.clone()).unwrap();
    let h = Watch::new(host);
    h.submit(&req(1, "host.prepareExports", json!({"on": true}))).unwrap();
    assert_eq!(h.wait_for(|e| e["kind"] == "reply" && e["id"] == 1)["result"]["on"], true);

    let mut conn = std::net::TcpStream::connect(addr).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut lines = BufReader::new(conn.try_clone().unwrap()).lines();
    let dir = std::env::temp_dir().join(format!("lc-prepare-exports-{}", std::process::id()));
    let export = json!({"command": "app.export", "params": {"ids": [1], "format": "heic", "dir": dir.to_string_lossy()}});
    writeln!(conn, "{}", json!({"id": 7, "method": "engine.execute", "params": export})).unwrap();
    let ui = h.wait_for(|e| e["kind"] == "uiRequest");
    assert_eq!(ui["method"], "ui.export");
    assert_eq!(ui["params"], export["params"], "the export's own params");
    h.submit(&req(2, "ui.reply", json!({"id": ui["id"], "result": {"files": [{"photo": 1}]}}))).unwrap();
    let r: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!((r["id"].as_u64(), r["result"]["files"][0]["photo"].as_u64()), (Some(7), Some(1)), "{r}");

    // off again: the engine exports it itself (a HEIC, which it cannot write, is its error)
    h.submit(&req(3, "host.prepareExports", json!({"on": false}))).unwrap();
    assert_eq!(h.wait_for(|e| e["kind"] == "reply" && e["id"] == 3)["result"]["on"], false);
    writeln!(conn, "{}", json!({"id": 8, "method": "engine.execute", "params": export})).unwrap();
    let r: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(r["id"].as_u64(), Some(8), "{r}");
    assert!(r.to_string().contains("HEIC"), "{r}");
    let _ = std::fs::remove_dir_all(dir);
}

// The live control channel: engine requests are answered with the client's id, a `ui.*` one goes to
// the frontend as a `uiRequest`, and a web page's HTTP request is refused before anything runs
#[test]
fn the_control_channel_answers_engine_requests_and_forwards_ui_ones() {
    use std::io::{BufRead, BufReader, Write};
    let (host, _) = Host::open(OpenConfig { demo: true, render_threads: Some(1), ..Default::default() }).unwrap();
    let addr = control::start(0, host.tx.clone()).unwrap();
    let h = Watch::new(host);

    let mut conn = std::net::TcpStream::connect(addr).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut lines = BufReader::new(conn.try_clone().unwrap()).lines();
    writeln!(conn, "{}", json!({"id": "a", "method": "host.state"})).unwrap();
    let r: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!((r["id"].as_str(), r["ok"].as_bool()), (Some("a"), Some(true)), "{r}");
    assert!(r["result"]["visibleCount"].is_number(), "{r}");

    writeln!(conn, "{}", json!({"id": 2, "method": "nope.nothing"})).unwrap();
    let r: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!((r["id"].as_u64(), r["ok"].as_bool(), r["code"].as_str()), (Some(2), Some(false), Some("unknownMethod")), "{r}");

    writeln!(conn, "{}", json!({"id": 3, "method": "ui.inspect"})).unwrap();
    let ui = h.wait_for(|e| e["kind"] == "uiRequest");
    assert_eq!(ui["method"], "ui.inspect");
    h.submit(&req(1, "ui.reply", json!({"id": ui["id"], "result": {"screen": "grid"}}))).unwrap();
    let r: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!((r["id"].as_u64(), r["result"]["screen"].as_str()), (Some(3), Some("grid")), "{r}");

    // a browser's cross-origin POST: the request line is refused and the body never runs
    let mut web = std::net::TcpStream::connect(addr).unwrap();
    web.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    write!(web, "POST / HTTP/1.1\r\nHost: x\r\n\r\n{}\n", json!({"id": 1, "method": "engine.execute", "params": {"command": "photo.delete"}}))
        .unwrap();
    let mut first = String::new();
    BufReader::new(web).read_line(&mut first).unwrap();
    let r: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(r["ok"], false, "{r}");
    drop(h);
}

// Export Now runs on a worker: the engine keeps answering meanwhile, the activity stack shows it,
// and the files come in the reply when it ends; a second export waits its turn
#[test]
fn exports_run_in_the_background_and_answer_when_done() {
    let h = demo();
    let dir = std::env::temp_dir().join(format!("lc-host-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let ids: Vec<u64> =
        h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 4}})), Duration::from_secs(30))["result"]["photos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_u64().unwrap())
            .collect();
    let params = json!({"dir": dir.to_string_lossy(), "ids": ids, "longEdge": 64, "format": "png"});
    h.submit(&req(2, "engine.execute", json!({"command": "app.export", "params": params}))).unwrap();
    h.submit(&req(3, "engine.execute", json!({"command": "app.export", "params": params}))).unwrap();
    h.submit(&req(4, "host.state", json!({}))).unwrap();
    // the state answers while the export runs; the second export is refused
    let state = h.reply_to(4);
    assert!(state["result"]["visibleCount"].as_u64().unwrap() > 0, "{state}");
    let second = h.reply_to(3);
    assert!(second["error"]["message"].as_str().unwrap().contains("already running"), "{second}");
    let done = h.reply_to(2);
    let files = done["result"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 4, "{done}");
    assert_eq!(done["result"]["cancelled"], false);
    assert!(Path::new(files[0]["path"].as_str().unwrap()).is_file());
    // a photo dragged out is exported without becoming what Export with Previous repeats
    let drag = json!({"dir": dir.to_string_lossy(), "ids": [ids[1]], "longEdge": 32, "format": "jpeg", "remember": false});
    let dragged = h.call(&req(7, "engine.execute", json!({"command": "app.export", "params": drag})), Duration::from_secs(60));
    assert_eq!(dragged["result"]["files"].as_array().map(Vec::len), Some(1), "{dragged}");
    // Export with Previous: the same options again, for the photo chosen now
    let one = ids[0];
    h.call(&req(5, "engine.execute", json!({"command": "library.select", "params": {"ids": [one], "active": one}})), Duration::from_secs(30));
    let again = h.call(&req(6, "host.exportPrevious", json!({})), Duration::from_secs(60));
    assert_eq!(again["result"]["files"].as_array().map(Vec::len), Some(1), "{again}");
    let png = again["result"]["files"][0]["path"].as_str().unwrap_or_default().to_lowercase();
    assert!(png.ends_with(".png"), "the PNG export is the one repeated, not the dragged JPEG: {again}");
    let _ = std::fs::remove_dir_all(&dir);
}

// A contact sheet is made on a worker: a newer preview takes the place of the one being drawn (answered
// `cancelled` when it had not finished), and a JPEG sheet answers with a file per page
#[test]
fn contact_sheets_are_made_in_the_background() {
    let h = demo();
    let dir = std::env::temp_dir().join(format!("lc-host-sheet-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ids: Vec<u64> =
        h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 6}})), Duration::from_secs(30))["result"]["photos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_u64().unwrap())
            .collect();
    let file = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let sheet = |params: Value| json!({"command": "export.contactSheet", "params": params});
    let preview =
        |style: &str| sheet(json!({"path": file(&format!("{style}.jpg")), "ids": ids, "preview": true, "style": style, "columns": 2, "rows": 2}));
    h.submit(&req(2, "engine.execute", preview("classic"))).unwrap();
    h.submit(&req(3, "engine.execute", preview("film"))).unwrap();
    h.submit(&req(4, "host.state", json!({}))).unwrap();
    assert!(h.reply_to(4)["result"]["visibleCount"].as_u64().is_some());
    let first = h.reply_to(2);
    assert!(first["result"]["path"].is_string() || first["error"]["code"] == "cancelled", "{first}");
    let second = h.reply_to(3);
    assert_eq!((second["result"]["pages"].as_u64(), second["result"]["photos"].as_u64()), (Some(2), Some(6)), "{second}");
    assert!(Path::new(&file("film.jpg")).is_file());
    let made = h.call(
        &req(5, "engine.execute", sheet(json!({"path": file("Sheet.jpg"), "ids": ids, "columns": 2, "rows": 2, "format": "jpg"}))),
        Duration::from_secs(60),
    );
    assert_eq!(made["result"]["paths"], json!([file("Sheet.jpg"), file("Sheet 2.jpg")]), "{made}");
    assert!(Path::new(&file("Sheet 2.jpg")).is_file());
    let refused = h.call(&req(6, "engine.execute", sheet(json!({"path": file("x.pdf"), "ids": ids, "style": "poster"}))), Duration::from_secs(30));
    assert_eq!(refused["error"]["code"], "badParams", "{refused}");
    let _ = std::fs::remove_dir_all(&dir);
}

// Import as the phone does it: scan for the review (a thumbnail for a candidate), then import the
// chosen ones in the background — one undo step, the first photo selected
#[test]
fn photos_are_scanned_reviewed_and_imported_in_the_background() {
    let base = std::env::temp_dir().join(format!("lc-host-import-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (src, lib, tmp) = (base.join("src"), base.join("lib"), base.join("tmp"));
    std::fs::create_dir_all(&tmp).unwrap();
    let mut demo = Session::with_demo();
    let ids: Vec<u64> = demo.visible_cloned().iter().take(3).map(|id| id.0).collect();
    crate::export::export_now(&mut demo, &json!({"dir": src.to_string_lossy(), "ids": ids, "longEdge": 48, "format": "png"}), &mut |_, _, _| true)
        .unwrap();
    let config = OpenConfig {
        library: Some(lib.to_string_lossy().to_string()),
        tmp: Some(tmp.to_string_lossy().to_string()),
        render_threads: Some(2),
        ..Default::default()
    };
    let h = Watch::new(Host::open(config).unwrap().0);
    let before = h.call(&req(9, "host.state", json!({})), Duration::from_secs(30))["result"]["visibleCount"].as_u64().unwrap();
    h.submit(&req(1, "import.scan", json!({"paths": [src.to_string_lossy()]}))).unwrap();
    let scan = h.reply_to(1);
    let candidates = scan["result"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 3, "{scan}");
    assert_eq!(candidates[0]["inTrash"], false);
    h.submit(&req(2, "render.candidate", json!({"index": 0, "edge": 64}))).unwrap();
    assert_eq!(h.reply_to(2)["result"]["slot"], "import:0");
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == "import:0");
    h.submit(&req(3, "import.start", json!({"indexes": [0, 1, 2], "mode": "add", "albumName": "Trip"}))).unwrap();
    let done = h.reply_to(3);
    assert_eq!(done["result"]["imported"], 3, "{done}");
    assert_eq!(done["result"]["cancelled"], false);
    assert!(done["result"]["album"].as_u64().is_some(), "a new album: {done}");
    let state = h.call(&req(4, "host.state", json!({})), Duration::from_secs(30));
    assert_eq!(state["result"]["visibleCount"].as_u64(), Some(before + 3), "{state}");
    assert_eq!(state["result"]["undo"], "Add 3 Photos");
    let _ = std::fs::remove_dir_all(&base);
}

// The state's `presetsGeneration` moves when the preset list changes (a native frontend's Presets panel
// reads the list again then: presets the sync brings show without reopening it), and not otherwise
#[test]
fn the_state_says_when_the_presets_change() {
    let h = demo();
    let generation = |h: &Host, id: u64| h.call(&req(id, "host.state", json!({})), Duration::from_secs(30))["result"]["presetsGeneration"].clone();
    let before = generation(&h, 1);
    assert!(before.as_u64().is_some(), "{before}");
    h.call(&req(2, "engine.execute", json!({"command": "photo.rate", "params": {"rating": 3}})), Duration::from_secs(30));
    assert_eq!(generation(&h, 3), before, "a rating leaves the presets alone");
    let r = h.call(&req(4, "engine.execute", json!({"command": "preset.create", "params": {"name": "Mine"}})), Duration::from_secs(30));
    assert!(r["result"].is_object(), "{r}");
    let after = generation(&h, 5);
    assert_ne!(after, before);
    let state = h.wait_for(|e| e["kind"] == "state" && e["state"]["presetsGeneration"] == after);
    assert_eq!(state["state"]["presetsGeneration"], after);
    // hiding a preset moves it too (the panel leaves it out)
    h.call(&req(40, "engine.execute", json!({"command": "preset.hide", "params": {"id": "lc.moody"}})), Duration::from_secs(30));
    let hidden = generation(&h, 41);
    assert_ne!(hidden, after, "a hidden preset");
    let after = hidden;
    // an imported profile moves it too (the profile browser reads its list again)
    let dir = std::env::temp_dir().join(format!("lc-host-profile-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cube = dir.join("Warm.cube");
    std::fs::write(&cube, "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n").unwrap();
    let r = h.call(&req(6, "engine.execute", json!({"command": "profile.import", "params": {"paths": [cube]}})), Duration::from_secs(30));
    assert_eq!(r["result"]["imported"].as_array().map(Vec::len), Some(1), "{r}");
    assert_ne!(generation(&h, 7), after);
    let _ = std::fs::remove_dir_all(&dir);
}

// The state's `shaderEffectsGeneration` moves when a native frontend's own shader effects change (added, removed, or brought
// by the sync), and not otherwise: the frontend reads `shaderEffects.list` again then
#[test]
fn the_state_says_when_the_shader_effects_change() {
    let h = demo();
    let generation =
        |h: &Host, id: u64| h.call(&req(id, "host.state", json!({})), Duration::from_secs(30))["result"]["shaderEffectsGeneration"].clone();
    let before = generation(&h, 1);
    assert!(before.as_u64().is_some(), "{before}");
    h.call(&req(2, "engine.execute", json!({"command": "photo.rate", "params": {"rating": 3}})), Duration::from_secs(30));
    assert_eq!(generation(&h, 3), before, "a rating leaves them alone");
    let effect = json!({"id": "user_0123456789abcdef", "fx": "@effect user_0123456789abcdef | Mine | Yours | test\nreturn c;\n"});
    let r = h.call(&req(4, "engine.execute", json!({"command": "shaderEffects.add", "params": {"effects": [effect]}})), Duration::from_secs(30));
    assert_eq!(r["result"]["added"], json!(["user_0123456789abcdef"]), "{r}");
    let added = generation(&h, 5);
    assert_ne!(added, before);
    let state = h.wait_for(|e| e["kind"] == "state" && e["state"]["shaderEffectsGeneration"] == added);
    assert_eq!(state["state"]["shaderEffectsGeneration"], added);
    h.call(
        &req(6, "engine.execute", json!({"command": "shaderEffects.remove", "params": {"ids": ["user_0123456789abcdef"]}})),
        Duration::from_secs(30),
    );
    assert_ne!(generation(&h, 7), added, "a removal");
}

// A camera profile (`.dcp`) imported or deleted moves `presetsGeneration` too: the profile browser reads its list again
#[test]
fn camera_profiles_move_the_presets_generation() {
    let mut s = Session::new();
    let before = presets_generation(&s);
    s.dcp_profiles.push(lightcraft_engine::cmd::dcp_profiles::DcpEntry {
        id: "dcp:mine".into(),
        name: "Mine".into(),
        camera_model: "Canon EOS R6".into(),
        file: "Profiles/Mine.dcp".into(),
    });
    let imported = presets_generation(&s);
    assert_ne!(imported, before, "imported");
    s.dcp_profiles.clear();
    assert_ne!(presets_generation(&s), imported, "deleted");
}

// Marking a photo sensitive is no catalog change, so the state's `catalogRevision` stays: its `sensitiveRev` moves instead (a
// native frontend reads the grid's photos again then, for their `sensitive` flag), and not for a rating
#[test]
fn the_state_says_when_photos_are_marked_sensitive() {
    let h = demo();
    let state = |h: &Host, id: u64| h.call(&req(id, "host.state", json!({})), Duration::from_secs(30))["result"].clone();
    let before = state(&h, 1);
    assert!(before["sensitiveRev"].as_u64().is_some(), "{before}");
    assert!(before["peopleRev"].as_u64().is_some(), "the people's revision is in the state too: {before}");
    h.call(&req(2, "engine.execute", json!({"command": "photo.rate", "params": {"rating": 3}})), Duration::from_secs(30));
    assert_eq!(state(&h, 3)["sensitiveRev"], before["sensitiveRev"], "a rating leaves the flags alone");
    let rows = h.call(&req(4, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let first = rows["result"]["photos"][0]["id"].clone();
    assert_ne!(rows["result"]["photos"][0]["sensitive"], true, "{rows}");
    let rated = state(&h, 5);
    let r = h.call(&req(6, "engine.execute", json!({"command": "photo.markSensitive", "params": {"ids": [first]}})), Duration::from_secs(30));
    assert_eq!(r["result"]["changed"], 1, "{r}");
    let after = state(&h, 7);
    assert_ne!(after["sensitiveRev"], rated["sensitiveRev"], "marking moves it");
    assert_eq!(after["catalogRevision"], rated["catalogRevision"], "and it is no catalog change");
    let pushed = h.wait_for(|e| e["kind"] == "state" && e["state"]["sensitiveRev"] == after["sensitiveRev"]);
    assert_eq!(pushed["state"]["sensitiveRev"], after["sensitiveRev"]);
    let rows = h.call(&req(8, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    assert_eq!(rows["result"]["photos"][0]["sensitive"], true, "{rows}");
    h.call(&req(9, "engine.execute", json!({"command": "photo.unmarkSensitive", "params": {"ids": [first]}})), Duration::from_secs(30));
    assert_ne!(state(&h, 10)["sensitiveRev"], after["sensitiveRev"], "taking the mark off moves it too");
}

// Previews of a preset, a profile and a version on the active photo come as `variant:` pictures
#[test]
fn presets_profiles_and_versions_preview() {
    let h = demo();
    let preset = h.call(&req(1, "engine.execute", json!({"command": "presets.list"})), Duration::from_secs(30))["result"][0]["id"].clone();
    h.submit(&req(2, "render.variant", json!({"preset": preset, "edge": 96}))).unwrap();
    let slot = h.reply_to(2)["result"]["slot"].as_str().unwrap().to_string();
    assert!(slot.starts_with("variant:"), "{slot}");
    let img = h.wait_for(|e| e["kind"] == "image" && e["slot"] == slot.as_str());
    assert!(img["width"].as_u64().unwrap() <= 96, "{img}");
    h.submit(&req(3, "render.variant", json!({"profile": "lc.mono", "edge": 96}))).unwrap();
    let mono = h.reply_to(3)["result"]["slot"].as_str().unwrap().to_string();
    assert_ne!(mono, slot, "another look, another picture");
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == mono.as_str());
    h.call(&req(4, "engine.execute", json!({"command": "version.create", "params": {"name": "A"}})), Duration::from_secs(30));
    h.submit(&req(5, "render.variant", json!({"version": 0, "edge": 96}))).unwrap();
    assert!(h.reply_to(5)["result"]["slot"].as_str().unwrap().starts_with("variant:"));
    h.submit(&req(6, "render.variant", json!({"edge": 96}))).unwrap();
    assert!(h.reply_to(6)["error"].is_object(), "nothing to preview");
    // settings someone shared, over the photo as it is: a picture of their own, and a value that is no object is no preview
    h.submit(&req(7, "render.variant", json!({"merge": {"light": {"exposure": 1.0}}, "edge": 96}))).unwrap();
    let shared = h.reply_to(7)["result"]["slot"].as_str().unwrap().to_string();
    assert!(shared.starts_with("variant:") && shared != slot, "{shared}");
    h.submit(&req(8, "render.variant", json!({"merge": 5, "edge": 96}))).unwrap();
    assert!(h.reply_to(8)["error"].is_object(), "a merge is an object");
}

// A preset's preview is of the original photo: applying presets (a B&W one) leaves every preset's picture as it was.
// Resting on a preset renders the loupe with it (`hover`, told by its key), over the last step when `replacing`.
#[test]
fn preset_previews_ignore_the_edit_and_hover_renders_the_loupe() {
    let h = demo();
    let (bw, warm) = ("lc.bw-high-contrast", "lc.warm-glow");
    let slot = |h: &Watch, n: u64| {
        h.submit(&req(n, "render.variant", json!({"preset": warm, "edge": 96}))).unwrap();
        h.reply_to(n)["result"]["slot"].as_str().unwrap().to_string()
    };
    let before = slot(&h, 2);
    let r = h.call(&req(3, "engine.execute", json!({"command": "preset.apply", "params": {"id": bw}})), Duration::from_secs(30));
    assert!(r["error"].is_null(), "{r}");
    assert_eq!(slot(&h, 4), before, "the same picture after a B&W preset was applied");

    let ask = |h: &Watch, n: u64, replacing: bool| {
        h.submit(&req(n, "render.view", json!({"width": 120, "height": 80, "preset": warm, "replacing": replacing}))).unwrap();
        let r = h.reply_to(n);
        assert_eq!(r["result"]["slot"], "hover", "{r}");
        // (a string in the reply: a u64 doesn't survive every JSON reader)
        r["result"]["key"].as_str().unwrap().parse::<u64>().unwrap()
    };
    let over = ask(&h, 5, false);
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == "hover" && e["key"] == over);
    // in place of the B&W preset: another picture (over the photo as it was before it)
    let instead = ask(&h, 6, true);
    assert_ne!(instead, over);
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == "hover" && e["key"] == instead);
    // nothing was committed
    let state = h.call(&req(7, "host.state", json!({})), Duration::from_secs(30));
    assert_eq!(state["result"]["undo"].as_str().map(|l| l.starts_with("Preset: ")), Some(true), "{state}");
    h.submit(&req(8, "render.view", json!({"width": 120, "height": 80, "preset": "nope"}))).unwrap();
    assert!(h.reply_to(8)["error"].is_object(), "no such preset");
}

/// `render.view`'s overlay: the selected mask with its colour, Visualize Spots, nothing for nonsense.
#[test]
fn view_overlays_parse() {
    use lightcraft_pipeline::{MaskView, Overlay};
    assert_eq!(
        overlay(Some(&json!({"kind": "mask", "id": 3, "color": [1, 2, 3], "opacity": 80}))),
        Overlay::Mask { id: 3, view: MaskView::default(), color: [1, 2, 3], opacity: 80 }
    );
    assert_eq!(
        overlay(Some(&json!({"kind": "allMasks", "opacity": 30}))),
        Overlay::AllMasks { view: MaskView::default(), color: [230, 30, 40], opacity: 30 },
        "every mask at once (Show All Mask Overlays)"
    );
    assert_eq!(overlay(Some(&json!({"kind": "spots", "threshold": 900}))), Overlay::Spots(100));
    assert_eq!(overlay(Some(&json!({"kind": "mask"}))), Overlay::None, "a mask overlay needs its id");
    assert_eq!(overlay(Some(&json!("hdr"))), Overlay::None);
    assert_eq!(overlay(None), Overlay::None);
}

// Zoomed in: what is on screen comes sharp, as a window of the zoomed frame that says where it goes;
// back at fit no window is asked for
#[test]
fn a_zoomed_view_gets_a_window_of_what_is_on_screen() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    h.call(&req(2, "engine.execute", json!({"command": "library.select", "params": {"ids": [photo]}})), Duration::from_secs(30));
    // a 400 px canvas showing the photo 1200 px long: the middle third on screen
    let zoom = json!({"drawn": 1200, "visible": [0.333, 0.333, 0.667, 0.667]});
    h.submit(&req(3, "render.view", json!({"width": 400, "height": 300, "zoom": zoom}))).unwrap();
    let region = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "region");
    let w = &region["window"];
    let n = |v: &Value| v.as_u64().unwrap();
    let (fw, fh, x, y, ww, wh) = (n(&w["full"][0]), n(&w["full"][1]), n(&w["x"]), n(&w["y"]), n(&w["w"]), n(&w["h"]));
    assert!(fw.max(fh) <= 1200 && fw.max(fh) > 400, "a frame larger than the canvas: {region}");
    assert!(x <= fw / 3 && x + ww >= fw * 2 / 3 && y <= fh / 3 && y + wh >= fh * 2 / 3, "it covers what is on screen: {region}");
    assert_eq!((n(&region["width"]), n(&region["height"])), (ww, wh), "the picture is the window");
    // the whole-frame render stays canvas-sized and has no window
    let main = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main");
    assert!(n(&main["width"]).max(n(&main["height"])) <= 512 && main["window"].is_null(), "{main}");
}

// The window over a zoomed photo says which edit it shows, as the picture under it does: a drag redraws that picture alone, and a
// frontend that kept the window on top showed the photo with a patch of the edit before in its middle
#[test]
fn a_zoom_window_and_the_picture_under_it_say_which_edit_they_show() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    h.call(&req(2, "engine.execute", json!({"command": "library.select", "params": {"ids": [photo]}})), Duration::from_secs(30));
    // (on a wide-gamut screen, where a render's key is not the one its job was made with: the window came without its place and was never drawn)
    h.call(&req(10, "render.displaySpace", json!({"space": "displayP3"})), Duration::from_secs(30));
    let zoom = json!({"drawn": 1200, "visible": [0.333, 0.333, 0.667, 0.667]});
    let view = |id: u64, draft: bool| req(id, "render.view", json!({"width": 400, "height": 300, "draft": draft, "zoom": zoom}));
    // the picture `render.view` answers for: the slots' events in whatever order they come
    let shown = |id: u64, draft: bool| {
        let r = h.call(&view(id, draft), Duration::from_secs(30));
        let key = r["result"]["key"].as_str().unwrap().parse::<u64>().unwrap();
        h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main" && e["key"].as_u64() == Some(key))["edit"].as_u64().unwrap()
    };
    let expose = |id: u64, ev: f64| {
        let r = h.call(
            &req(id, "engine.execute", json!({"command": "develop.set", "params": {"control": "light.exposure", "value": ev}})),
            Duration::from_secs(30),
        );
        assert!(r["error"].is_null(), "{r}");
    };
    let before = shown(3, false);
    let window = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "region");
    assert_eq!(window["edit"].as_u64(), Some(before), "{window}");
    assert!(window["window"].is_object(), "{window}");
    // a drag: the picture alone is drawn again, and it is of another edit than the window left over it
    expose(4, 1.0);
    let drafted = shown(5, true);
    assert_ne!(drafted, before);
    // the sharp render after it is of the draft's edit, and so is its window
    assert_eq!(shown(6, false), drafted);
    let window = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "region" && e["edit"].as_u64() != Some(before));
    assert_eq!(window["edit"].as_u64(), Some(drafted), "{window}");
}

// A photo as high as a wide canvas is drawn from a picture only as long as the canvas is high: magnified past that it needs a window,
// though it is not longer than the canvas is wide yet
#[test]
fn a_photo_narrower_than_the_canvas_gets_its_window_as_soon_as_it_is_magnified() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    let zoom = json!({"drawn": 1200, "visible": [0.2, 0.2, 0.8, 0.8]});
    h.submit(&req(2, "render.view", json!({"photo": photo, "width": 1200, "height": 300, "zoom": zoom}))).unwrap();
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == "region");
}

// Zoomed to 1:1, the original the windows are cut from stays decoded while the view is zoomed, over the
// cache budget (a 48 MP one is 560 MB, more than a phone's share): before, every pan decoded it again.
// Zoomed out, it goes.
#[test]
fn a_zoomed_view_keeps_its_original_decoded() {
    let h = demo();
    let budget = |h: &Watch, id: u64, p: Value| {
        h.call(&req(id, "engine.execute", json!({"command": "app.memoryBudget", "params": p})), Duration::from_secs(30))
    };
    let default_mb = budget(&h, 1, json!({}))["result"]["budget"].as_f64().unwrap() / 1048576.0;
    let first = h.call(&req(2, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let p = &first["result"]["photos"][0];
    let (photo, long) = (p["id"].as_u64().unwrap(), p["width"].as_u64().unwrap().max(p["height"].as_u64().unwrap()));
    // a cache share (half the budget) smaller than the demo photo's decoded original
    assert!(long * long * 12 / 2 > 128 << 20, "{p}");
    budget(&h, 3, json!({"mb": 256}));
    let full = |h: &Watch, id: u64| {
        let m = h.call(&req(id, "host.memory", json!({})), Duration::from_secs(30));
        m["result"]["engine"]["fullSource"]["count"].as_u64().unwrap()
    };
    let zoom = json!({"drawn": long, "visible": [0.45, 0.45, 0.55, 0.55]});
    h.submit(&req(4, "render.view", json!({"photo": photo, "width": 400, "height": 300, "zoom": zoom}))).unwrap();
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == "region");
    let t0 = std::time::Instant::now();
    while full(&h, 5) == 0 && t0.elapsed() < Duration::from_secs(10) {}
    assert_eq!(full(&h, 6), 1, "the original stays while zoomed");
    h.call(&req(7, "render.view", json!({"photo": photo, "width": 400, "height": 300})), Duration::from_secs(30));
    assert_eq!(full(&h, 8), 0, "and goes at fit");
    budget(&h, 9, json!({"mb": default_mb}));
}

// Back at the grid, the photo that was zoomed on is not kept: the decoded original (which the cache would keep, under its
// budget, after the view is back at fit) and the view's stages go with the loupe.
#[test]
fn closing_the_photo_frees_the_original() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let p = &first["result"]["photos"][0];
    let (photo, long) = (p["id"].as_u64().unwrap(), p["width"].as_u64().unwrap().max(p["height"].as_u64().unwrap()));
    let full = |h: &Watch, id: u64| {
        let m = h.call(&req(id, "host.memory", json!({})), Duration::from_secs(30));
        m["result"]["engine"]["fullSource"]["count"].as_u64().unwrap()
    };
    let zoom = json!({"drawn": long, "visible": [0.45, 0.45, 0.55, 0.55]});
    h.submit(&req(2, "render.view", json!({"photo": photo, "width": 400, "height": 300, "zoom": zoom}))).unwrap();
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == "region");
    let t0 = std::time::Instant::now();
    while full(&h, 3) == 0 && t0.elapsed() < Duration::from_secs(10) {}
    assert_eq!(full(&h, 4), 1, "the original is decoded while zoomed");
    let r = h.call(&req(5, "host.lifecycle", json!({"event": "photoClosed"})), Duration::from_secs(30));
    assert!(r["error"].is_null(), "{r}");
    assert_eq!(full(&h, 6), 0, "and goes with the loupe");
    // (the grid's thumbnails stay: only the loupe's pictures went)
    let again = h.call(&req(7, "render.view", json!({"photo": photo, "width": 400, "height": 300})), Duration::from_secs(30));
    assert!(again["error"].is_null(), "{again}");
    h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main");
}

// People's faces: a face box renders as its own small picture
#[test]
fn a_face_renders_on_its_own() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    let r = h.call(&req(2, "render.face", json!({"photo": photo, "rect": [0.3, 0.3, 0.5, 0.6], "edge": 96})), Duration::from_secs(30));
    let slot = r["result"]["slot"].as_str().unwrap().to_string();
    assert!(slot.starts_with("variant:"), "{r}");
    let image = h.wait_for(|e| e["kind"] == "image" && e["slot"] == slot.as_str());
    assert!(image["width"].as_u64().unwrap() <= 96 && image["height"].as_u64().unwrap() <= 96, "{image}");
    let bad = h.call(&req(3, "render.face", json!({"photo": photo, "rect": {"x0": "a"}})), Duration::from_secs(30));
    assert_eq!(bad["error"]["code"], "badParams", "{bad}");
    // the photo as it is, at a size of its own (Compare, Survey)
    let r = h.call(&req(4, "render.variant", json!({"photo": photo, "edited": true, "edge": 200})), Duration::from_secs(30));
    let slot = r["result"]["slot"].as_str().unwrap().to_string();
    let image = h.wait_for(|e| e["kind"] == "image" && e["slot"] == slot.as_str());
    assert!(image["width"].as_u64().unwrap() <= 200 && image["height"].as_u64().unwrap() <= 200, "{image}");
    // the photo as imported, and a history step (the edit video's frames)
    let r = h.call(&req(5, "render.variant", json!({"photo": photo, "original": true, "edge": 200})), Duration::from_secs(30));
    // (an unedited demo photo renders the same as imported: that picture is already there, so no new one comes)
    assert!(r["result"]["slot"].as_str().unwrap().starts_with("variant:"), "{r}");
    let none = h.call(&req(6, "render.variant", json!({"photo": photo, "history": 999, "edge": 200})), Duration::from_secs(30));
    assert_eq!(none["error"]["code"], "badParams", "{none}");
    // past a thumbnail's 512 px, from the preview-level source when asked for (the edit video's frames)
    let info = h.call(&req(7, "engine.execute", json!({"command": "photo.inspect", "params": {"id": photo}})), Duration::from_secs(30));
    let native = info["result"]["width"].as_u64().unwrap().max(info["result"]["height"].as_u64().unwrap());
    let r = h.call(&req(8, "render.variant", json!({"photo": photo, "edited": true, "level": "preview", "edge": 1200})), Duration::from_secs(30));
    let slot = r["result"]["slot"].as_str().unwrap().to_string();
    let image = h.wait_for(|e| e["kind"] == "image" && e["slot"] == slot.as_str());
    let long = image["width"].as_u64().unwrap().max(image["height"].as_u64().unwrap());
    assert!(long <= 1200 && (native <= 600 || long > 512), "native {native}, drawn {long}: {image}");
    let bad_level =
        h.call(&req(9, "render.variant", json!({"photo": photo, "edited": true, "level": "huge", "edge": 1200})), Duration::from_secs(30));
    assert_eq!(bad_level["error"]["code"], "badParams", "{bad_level}");
}

// Photo Merge as the phone does it: previews that a newer one replaces, then the full merge in the
// background, which says how it went (the demo's photos may not merge: either way it answers)
#[test]
fn merges_preview_and_run_in_the_background() {
    let h = demo();
    // two photo files (a merge needs files, not the demo's drawn photos): the demo's, exported
    let dir = std::env::temp_dir().join(format!("lc-host-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 2}})), Duration::from_secs(30));
    let demo_ids: Vec<u64> = first["result"]["photos"].as_array().unwrap().iter().map(|p| p["id"].as_u64().unwrap()).collect();
    let exported = h.call(
        &req(
            10,
            "engine.execute",
            json!({"command": "app.export", "params": {"dir": dir.to_string_lossy(), "ids": demo_ids, "longEdge": 96, "format": "png"}}),
        ),
        Duration::from_secs(60),
    );
    let files: Vec<String> = exported["result"]["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap().to_string()).collect();
    let imported = h.call(&req(11, "engine.execute", json!({"command": "library.import", "params": {"paths": files}})), Duration::from_secs(60));
    let ids: Vec<u64> = imported["result"]["imported"].as_array().map(|a| a.iter().filter_map(|v| v.as_u64()).collect()).unwrap_or_default();
    assert_eq!(ids.len(), 2, "{imported}");
    h.submit(&req(2, "host.merge.preview", json!({"command": "merge.hdr", "ids": ids}))).unwrap();
    h.submit(&req(3, "host.merge.preview", json!({"command": "merge.hdr", "ids": ids, "options": {"deghost": "low"}}))).unwrap();
    // the first is answered too: dropped for the second, or drawn before it came
    let older = h.reply_to(2);
    assert!(older["error"]["code"] == "cancelled" || older["result"].is_object(), "{older}");
    let newer = h.reply_to(3);
    assert!(newer["result"]["slot"] == "merge" || newer["error"]["message"].is_string(), "{newer}");
    if newer["result"].is_object() {
        h.wait_for(|e| e["kind"] == "image" && e["slot"] == "merge");
    }
    let one = h.call(&req(4, "host.merge.start", json!({"command": "merge.hdr", "ids": [ids[0]]})), Duration::from_secs(30));
    assert!(one["error"]["message"].as_str().unwrap().contains("at least 2"), "{one}");
    let first_time = h.call(&req(6, "host.merge.lastOptions", json!({"command": "merge.hdr"})), Duration::from_secs(30));
    assert_eq!(first_time["result"]["deghost"], "none", "{first_time}");
    let started = h.call(
        &req(5, "host.merge.start", json!({"command": "merge.hdr", "ids": ids, "options": {"deghost": "medium", "align": false}})),
        Duration::from_secs(30),
    );
    assert_eq!(started["result"]["started"], true, "{started}");
    // the dialog opens with the options of the last merge of its kind, not of the others
    let last = h.call(&req(7, "host.merge.lastOptions", json!({"command": "merge.hdr"})), Duration::from_secs(30));
    assert_eq!((last["result"]["deghost"].as_str(), last["result"]["align"].as_bool()), (Some("medium"), Some(false)), "{last}");
    let pano = h.call(&req(8, "host.merge.lastOptions", json!({"command": "merge.panorama"})), Duration::from_secs(30));
    assert_eq!((pano["result"]["command"].as_str(), pano["result"]["deghost"].as_str()), (Some("merge.panorama"), Some("none")), "{pano}");
    let said = h.wait_for(|e| e["kind"] == "message" && e["text"].as_str().is_some_and(|t| t.starts_with("HDR merge")));
    assert!(said["text"].as_str().unwrap().contains("merge"), "{said}");
    let _ = std::fs::remove_dir_all(&dir);
}

// A panorama held to the device's memory, or to the largest size, says so when it is added
#[test]
fn a_smaller_panorama_says_why() {
    let added = |info: Value| super::merge_added("Panorama", &info);
    assert_eq!(
        added(json!({"limit": "memory", "megapixels": 54.2, "nativeMegapixels": 93.0})),
        "Panorama merge added at 54 MP: its full size, 93 MP, needs more memory than this device has"
    );
    assert_eq!(
        added(json!({"limit": "size", "megapixels": 512.0, "nativeMegapixels": 700.4})),
        "Panorama merge added at 512 MP, the largest a panorama can be (its full size is 700 MP)"
    );
    // its own size, a size asked for, an HDR merge (which has none)
    for info in [json!({"limit": null, "megapixels": 90.0, "nativeMegapixels": 90.0}), json!({"limit": "asked", "megapixels": 20.0}), json!({})] {
        assert_eq!(added(info), "Panorama merge added");
    }
}

// The photos a frontend developed go with the merge: what isn't one is said at once, before anything runs
#[test]
fn a_merge_checks_the_photos_a_frontend_developed() {
    let h = demo();
    let start = |id: u64, developed: Value| {
        let r = h
            .call(&req(id, "host.merge.start", json!({"command": "merge.panorama", "ids": [1, 2], "developed": developed})), Duration::from_secs(30));
        r["error"].clone()
    };
    let bad = start(1, json!({"id": 1}));
    assert!(bad["code"] == "badParams" && bad["message"].as_str().unwrap().contains("developed"), "{bad}");
    assert!(start(2, json!([{"id": 1, "path": "/nowhere.tif"}])).is_object());
}

// The UI commands' table, for a native frontend's menu bar and keys: egui's own, shortcuts included
#[test]
fn the_ui_commands_are_listed_with_their_keys() {
    let h = demo();
    let r = h.call(&req(1, "host.uiCommands", json!({})), Duration::from_secs(30));
    let list = r["result"].as_array().unwrap();
    assert_eq!(list.len(), crate::ui_commands::UI_COMMANDS.len());
    let grid = list.iter().find(|c| c["id"] == "view.gridToggle").unwrap();
    assert_eq!((grid["shortcut"].as_str(), grid["label"].as_str()), (Some("G"), Some("Grid")), "{grid}");
}

// The keys no command declares itself, for a native frontend's key map: the rating digits among them
#[test]
fn the_fixed_keys_are_listed_for_a_hosts_key_map() {
    let h = demo();
    let r = h.call(&req(1, "host.keyBindings", json!({})), Duration::from_secs(30));
    let fixed = r["result"]["fixed"].as_array().unwrap();
    assert_eq!(fixed.len(), crate::keys::FIXED_KEYS.len());
    let three = fixed.iter().find(|k| k["shortcut"] == "3").unwrap();
    assert_eq!((three["command"].as_str(), &three["params"]), (Some("photo.rate"), &json!({"rating": 3})), "{three}");
    let shifted = fixed.iter().find(|k| k["shortcut"] == "Shift+X").unwrap();
    assert_eq!(shifted["params"], json!({"flag": "reject", "advance": true}), "{shifted}");
    assert_eq!(r["result"]["contextual"], json!([["photo.reject", "crop.rotateAspect"], ["view.visualizeSpots", "crop.lockAspect"]]));
}

#[test]
fn export_with_previous_needs_an_export_first() {
    let h = demo();
    let r = h.call(&req(1, "host.exportPrevious", json!({})), Duration::from_secs(30));
    assert!(r["error"]["message"].as_str().unwrap().contains("nothing exported yet"), "{r}");
}

// Soft proofing the loupe: a proof in another space gives another picture; a bad one is refused
#[test]
fn the_loupe_can_be_soft_proofed() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    h.call(&req(2, "render.view", json!({"photo": photo, "width": 160, "height": 120})), Duration::from_secs(30));
    let plain = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main" && e["final"] == true);
    h.call(
        &req(3, "render.view", json!({"photo": photo, "width": 160, "height": 120, "proof": {"space": "srgb", "destWarning": true}})),
        Duration::from_secs(30),
    );
    let proofed = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main" && e["final"] == true && e["key"] != plain["key"]);
    assert_ne!(proofed["key"], plain["key"], "{proofed}");
    let bad = h.call(&req(4, "render.view", json!({"photo": photo, "width": 160, "height": 120, "proof": {"space": 7}})), Duration::from_secs(30));
    assert_eq!(bad["error"]["code"], "badParams", "{bad}");
}

// The sidebar's sections: hidden, folded and moved by the shared commands, on the arrangement the app keeps
#[test]
fn the_sidebar_is_arranged_by_the_shared_commands() {
    let h = demo();
    let r = h.call(&req(1, "host.sidebar", json!({})), Duration::from_secs(30));
    assert_eq!(r["result"]["shown"][0], "albums", "{r}");
    let hide = json!({"command": "view.sidebarSection", "params": {"section": "albums", "show": false}});
    let r = h.call(&req(2, "host.sidebar", hide), Duration::from_secs(30));
    assert!(!r["result"]["shown"].as_array().unwrap().contains(&json!("albums")), "{r}");
    let layout = r["result"]["layout"].clone();
    let up = json!({"layout": layout, "command": "view.sidebarMoveSection", "params": {"section": "keywords", "before": "byDate"}});
    let r = h.call(&req(3, "host.sidebar", up), Duration::from_secs(30));
    let shown: Vec<&str> = r["result"]["shown"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(shown.iter().position(|s| *s == "keywords") < shown.iter().position(|s| *s == "byDate"), "{r}");
    assert_eq!(r["result"]["layout"][0]["hidden"], true, "albums stays hidden: {r}");
    let reset = json!({"layout": r["result"]["layout"], "command": "view.sidebarReset"});
    let r = h.call(&req(4, "host.sidebar", reset), Duration::from_secs(30));
    assert_eq!(r["result"]["shown"][0], "albums", "{r}");
    let wrong = h.call(&req(5, "host.sidebar", json!({"command": "view.sidebarSection", "params": {"section": "nope"}})), Duration::from_secs(30));
    assert_eq!(wrong["error"]["code"], "badParams", "{wrong}");
}

// A Lightroom catalog is read on a worker and answered when that ends (found from the folder
// holding it): a broken one is an error, the status keeps what last ran, and a folder without a
// catalog is refused at once
#[test]
fn a_lightroom_catalog_is_read_in_the_background() {
    let h = demo();
    let dir = std::env::temp_dir().join(format!("lc-host-lightroom-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("Lightroom")).unwrap();
    std::fs::write(dir.join("Lightroom").join("Lightroom Catalog.lrcat"), b"bad catalog").unwrap();
    let inspect =
        |n: u64, p: Value| h.call(&req(n, "engine.execute", json!({"command": "library.inspectLightroom", "params": p})), Duration::from_secs(60));
    let r = inspect(1, json!({"path": dir.to_string_lossy()}));
    assert!(r["error"]["message"].is_string(), "{r}");
    let status = inspect(2, json!({"status": true}));
    assert!(status["result"]["error"].is_string(), "{status}");
    assert!(status["result"]["path"].as_str().unwrap().ends_with("Lightroom Catalog.lrcat"), "{status}");
    std::fs::create_dir_all(dir.join("Empty")).unwrap();
    let none = inspect(3, json!({"path": dir.join("Empty").to_string_lossy()}));
    assert!(none["error"]["message"].as_str().unwrap().contains("no Lightroom catalog"), "{none}");
    let _ = std::fs::remove_dir_all(&dir);
}

// Generative Expand started without waiting (as the phone's Generate does): the host stores the fill
// when the job ends and says so, and the engine answers meanwhile
#[test]
fn a_background_generate_is_stored_when_it_ends() {
    let h = demo();
    let ask = |id: u64, command: &str, params: Value| {
        h.call(&req(id, "engine.execute", json!({"command": command, "params": params})), Duration::from_secs(30))
    };
    ask(1, "crop.expand", json!({"on": true}));
    ask(2, "crop.set", json!({"rect": [0.0, -0.2, 1.0, 1.0]}));
    let started = ask(3, "crop.generate", json!({"model": "classic", "wait": false}));
    assert_eq!(started["result"]["started"], true, "{started}");
    let said = h.wait_for(|e| e["kind"] == "message");
    assert!(said["text"].as_str().unwrap_or_default().starts_with("New area painted with"), "{said}");
    let got = ask(4, "develop.get", json!({}));
    assert_eq!(got["result"]["expand_fill"]["model"], "classic", "{got}");
    let models = ask(5, "crop.expandModels", json!({}));
    assert!(models["result"]["running"].is_null(), "nothing left running: {models}");
}

// An HDR edit on a display that can show it comes with its HDR picture, a second lease (RGBA16F); an SDR
// display, or an SDR edit, gets the 8-bit picture alone (LR-VIEW-HDR-DISPLAY)
#[test]
fn an_hdr_edit_on_an_hdr_display_comes_with_its_hdr_picture() {
    let h = demo();
    let t = Duration::from_secs(30);
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), t);
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    h.call(&req(2, "engine.execute", json!({"command": "library.select", "params": {"ids": [photo]}})), t);
    h.call(&req(3, "engine.execute", json!({"command": "develop.hdr", "params": {"enabled": true, "maxEv": 3}})), t);
    h.call(&req(4, "engine.execute", json!({"command": "develop.set", "params": {"control": "light.exposure", "value": 1.0}})), t);
    // a display without headroom: the SDR rendition
    h.submit(&req(5, "render.view", json!({"width": 160, "height": 120}))).unwrap();
    let sdr = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main" && e["draft"] == false);
    assert!(sdr.get("hdr").is_none(), "{sdr}");
    // a display with: the same edit, rendered again, with its float picture
    assert_eq!(h.call(&req(6, "render.hdrDisplay", json!({"on": true})), t)["result"], json!({}));
    h.submit(&req(7, "render.view", json!({"width": 160, "height": 120}))).unwrap();
    let hdr = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main" && e["draft"] == false && e.get("hdr").is_some());
    assert_ne!(hdr["key"], sdr["key"], "the HDR picture is its own render");
    let info = &hdr["hdr"];
    assert_eq!((info["width"].as_u64(), info["height"].as_u64()), (hdr["width"].as_u64(), hdr["height"].as_u64()), "{hdr}");
    assert_eq!(info["peak"].as_f64(), Some(8.0), "3 stops of headroom: {hdr}");
    let leased = h.leases().take_image(info["token"].as_u64().unwrap()).expect("the HDR lease");
    let (w, h_px) = (hdr["width"].as_u64().unwrap() as u32, hdr["height"].as_u64().unwrap() as usize);
    assert_eq!((leased.width, leased.stride, leased.len), (w, w * 8, leased.stride as usize * h_px));
    let sdr_lease = h.leases().take_image(hdr["token"].as_u64().unwrap()).expect("the 8-bit picture too");
    assert_eq!(sdr_lease.stride, sdr_lease.width * 4);
    // the display went away (the window moved to another): the SDR rendition again, no hdr
    h.call(&req(8, "render.hdrDisplay", json!({"on": false})), t);
    h.submit(&req(9, "render.view", json!({"width": 160, "height": 120}))).unwrap();
    let back = h.wait_for(|e| e["kind"] == "image" && e["slot"] == "main" && e["draft"] == false && e["key"] == sdr["key"]);
    assert!(back.get("hdr").is_none(), "{back}");
    assert_eq!(h.call(&req(10, "render.hdrDisplay", json!({})), t)["error"]["code"], "badParams");
}

// A Display P3 screen (`render.displaySpace`): the pictures are made for it and say so (`space`); the histogram
// is of the picture as shown; `srgb` goes back
#[test]
fn a_display_p3_screen_gets_display_p3_pictures_and_their_histogram() {
    let h = demo();
    let t = Duration::from_secs(30);
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), t);
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    h.call(&req(2, "engine.execute", json!({"command": "library.select", "params": {"ids": [photo]}})), t);
    let main = |e: &Value| e["kind"] == "image" && e["slot"] == "main" && e["draft"] == false;
    h.submit(&req(3, "render.view", json!({"width": 160, "height": 120}))).unwrap();
    let srgb = h.wait_for(main);
    assert!(srgb.get("space").is_none(), "{srgb}");
    // (taken now: a newer picture of the slot replaces a lease nobody took)
    let pixels = |e: &Value| h.leases().image(e["token"].as_u64().unwrap()).expect("the picture").data.clone();
    let srgb_pixels = pixels(&srgb);
    assert_eq!(h.call(&req(4, "render.displaySpace", json!({"space": "displayP3"})), t)["result"], json!({}));
    h.submit(&req(5, "render.view", json!({"width": 160, "height": 120}))).unwrap();
    let p3 = h.wait_for(|e| main(e) && e["space"] == "displayP3");
    assert_ne!(p3["key"], srgb["key"], "the Display P3 picture is its own render");
    assert_ne!(srgb_pixels, pixels(&p3), "the same colours in another space are other values");
    // the histogram (and its clipping warnings) counts the picture as shown, not its sRGB version, which would clip
    // every colour outside sRGB
    let shown = h.leases().image(p3["token"].as_u64().unwrap()).expect("the P3 picture");
    let own = serde_json::to_value(lightcraft_raster::Histogram::of_srgb8(&shown)).unwrap();
    assert_eq!(p3["histogram"]["luma"], own["luma"], "the histogram is the picture's own");
    assert_eq!(h.call(&req(6, "render.displaySpace", json!({"space": "srgb"})), t)["result"], json!({}));
    h.submit(&req(7, "render.view", json!({"width": 160, "height": 120}))).unwrap();
    let back = h.wait_for(|e| main(e) && e["key"] == srgb["key"]);
    assert!(back.get("space").is_none(), "{back}");
    assert_eq!(h.call(&req(8, "render.displaySpace", json!({"space": "adobeRgb"})), t)["error"]["code"], "badParams");
}

/// A one-thread HTTP server for the admin API: logs each request (head and body) and answers by
/// `reply(first line, whole request)` with `(status, body)`.
fn fake_admin_server(reply: impl Fn(&str, &str) -> (u16, String) + Send + 'static) -> (u16, Arc<Mutex<Vec<String>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let text = String::from_utf8_lossy(&got).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let want =
                        head.to_ascii_lowercase().split("content-length:").nth(1).and_then(|l| l.split_whitespace().next()?.parse::<usize>().ok());
                    if body.len() >= want.unwrap_or(0) {
                        break;
                    }
                }
                match s.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                }
            }
            let request = String::from_utf8_lossy(&got).to_string();
            let line = request.lines().next().unwrap_or_default().to_string();
            log.lock().unwrap().push(request.clone());
            let (status, body) = reply(&line, &request);
            let _ = write!(
                s,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (port, seen)
}

// The server's admin API from the phone: sign in (a wrong password is the server's own words), calls carry
// the admin token and nothing else does, a session the server forgot ends with `unauthorized`, and signing
// out tells the server. All on a worker: the host answers when the server has.
#[test]
fn the_admin_api_is_called_on_a_worker() {
    let (port, seen) = fake_admin_server(|line, request| {
        let signed = request.to_ascii_lowercase().contains("authorization: bearer t1");
        match line {
            l if l.starts_with("POST /api/admin/login") && request.contains(r#""password":"right""#) => {
                (200, r#"{"token":"T1","user":"ann"}"#.into())
            }
            l if l.starts_with("POST /api/admin/login") => (401, r#"{"error":"wrong user name or password, or not an admin"}"#.into()),
            l if l.starts_with("GET /api/admin/users/ann/folders/My%20Photos") && signed => (200, r#"{"folders":[]}"#.into()),
            l if l.starts_with("GET /api/admin/gone") => (401, r#"{"error":"sign in as an admin"}"#.into()),
            l if l.starts_with("POST /api/admin/logout") && signed => (200, "{}".into()),
            _ => (404, r#"{"error":"no admin route"}"#.into()),
        }
    });
    let server = format!("127.0.0.1:{port}");
    let h = demo();
    let ask = |n: u64, method: &str, params: Value| h.call(&req(n, method, params), Duration::from_secs(30));
    let call = |n: u64, verb: &str, path: Value| ask(n, "host.admin.call", json!({"method": verb, "path": path}));

    assert_eq!(ask(1, "host.admin.session", json!({}))["result"]["signedIn"], false);
    let early = call(2, "GET", json!(["users"]));
    assert_eq!(early["error"]["code"], "unauthorized", "{early}");

    let wrong = ask(3, "host.admin.signIn", json!({"server": server, "user": "ann", "password": "wrong"}));
    assert_eq!(wrong["error"]["message"], "Wrong user name or password, or not an admin", "{wrong}");
    assert_eq!(ask(4, "host.admin.session", json!({}))["result"]["signedIn"], false);

    let right = ask(5, "host.admin.signIn", json!({"server": server, "user": "ann", "password": "right"}));
    assert_eq!(right["result"]["user"], "ann", "{right}");
    assert_eq!(right["result"]["server"], format!("http://{server}"), "{right}");
    assert_eq!(ask(6, "host.admin.session", json!({}))["result"]["signedIn"], true);

    let folders = call(7, "GET", json!(["users", "ann", "folders", "My Photos"]));
    assert_eq!(folders["result"]["folders"], json!([]), "{folders}");
    assert!(seen.lock().unwrap().iter().any(|r| r.starts_with("GET /api/admin/users/ann/folders/My%20Photos ")), "{:?}", seen.lock().unwrap());

    let ended = call(8, "GET", json!(["gone"]));
    assert_eq!(ended["error"]["code"], "unauthorized", "{ended}");
    assert_eq!(ask(9, "host.admin.session", json!({}))["result"]["signedIn"], false);

    ask(10, "host.admin.signIn", json!({"server": server, "user": "ann", "password": "right"}));
    assert_eq!(ask(11, "host.admin.signOut", json!({}))["result"], json!({}));
    assert_eq!(ask(12, "host.admin.session", json!({}))["result"]["signedIn"], false);
    assert!(seen.lock().unwrap().iter().any(|r| r.starts_with("POST /api/admin/logout")), "the server was told");
}

// Signing out through the host, as a native frontend does it: the sync loop sends what is left, the device logs out on the
// server, and the state event after that says it is another library (a new generation) with no server
#[test]
fn signing_out_ends_in_an_empty_library_and_a_state_event_that_says_so() {
    let root = std::env::temp_dir().join(format!("lc-host-signout-{}-{}", std::process::id(), lightcraft_preview::next_tick()));
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    let config = OpenConfig {
        library: Some(root.join("lib").to_string_lossy().to_string()),
        tmp: Some(root.join("tmp").to_string_lossy().to_string()),
        render_threads: Some(1),
        ..Default::default()
    };
    let (events, (tx, _rx)) = (Arc::new(Events::default()), channel());
    let mut e = Engine::start(&config, events.clone(), Arc::new(Leases::default()), tx).unwrap();
    // a server whose library is empty, and what it is asked
    let seen: Arc<Mutex<Vec<String>>> = Default::default();
    let log = seen.clone();
    e.sync_exec = Box::new(move |task, tx| {
        let id = task.id();
        let Task::Http { method, url, .. } = &task else {
            let _ = tx.send(Done::failed(id, "no previews here"));
            return;
        };
        let path = url.strip_prefix("http://fake").unwrap_or("");
        log.lock().unwrap().push(format!("{method} {}", path.split('?').next().unwrap_or(path)));
        let ok = |v: Value| Done { id, status: 200, body: v.to_string() };
        let done = match (*method, path) {
            ("POST", "/api/login") => ok(json!({"token": "t1", "device": 1, "space": 1, "library": "lib-1"})),
            ("GET", p) if p.starts_with("/api/snapshot") => {
                let catalog: Value = serde_json::from_str(&lightcraft_catalog::Catalog::new().to_snapshot()).unwrap();
                ok(json!({"library": "lib-1", "seq": 0, "catalog": catalog}))
            }
            ("POST", "/api/ops") => ok(json!({"head": 1})),
            ("GET", p) if p.starts_with("/api/ops") => ok(json!({"head": 1, "ops": [], "presets": 0})),
            ("GET", "/api/presets") => ok(json!({"version": 0, "presets": []})),
            ("POST", "/api/logout") => ok(json!({})),
            _ => Done { id, status: 404, body: json!({"error": "not here"}).to_string() },
        };
        let _ = tx.send(done);
    });
    let mut states: Vec<Value> = Vec::new();
    // ticks until `until`, keeping the state events
    fn pump(e: &mut Engine, events: &Events, states: &mut Vec<Value>, until: &dyn Fn(&Engine) -> bool) {
        let t0 = Instant::now();
        while !until(e) {
            e.tick();
            states.extend(events.poll(Duration::from_millis(5)).into_iter().filter(|ev| ev["kind"] == "state"));
            assert!(t0.elapsed() < Duration::from_secs(30), "stuck: {:?}", e.session.sync_state().map(|s| s.status()));
        }
        e.tick();
        states.extend(events.poll(Duration::from_millis(5)).into_iter().filter(|ev| ev["kind"] == "state"));
    }
    let execute = |e: &mut Engine, id: u64, command: &str, params: Value| {
        e.handle(Msg::Request(Request { id, method: "engine.execute".into(), params: json!({"command": command, "params": params}) }));
    };
    execute(&mut e, 1, "sync.signIn", json!({"server": "http://fake", "user": "ann", "password": "pw", "device": "test"}));
    pump(&mut e, &events, &mut states, &|e| e.session.sync_state().is_some_and(|s| s.signed_in() && s.state() == "idle"));
    // a change the server hasn't got, then sign out
    execute(&mut e, 2, "album.create", json!({"name": "Trips"}));
    execute(&mut e, 3, "sync.signOut", json!({"confirm": true}));
    assert!(e.session.sync_state().is_some_and(|s| s.config.leaving), "waiting for the change to be sent");
    let before = states.last().and_then(|s| s["state"]["libraryGeneration"].as_u64()).expect("a state event was sent");
    assert!(states.last().is_some_and(|s| s["state"]["sync"].is_object()), "signed in: the cloud has its summary");
    pump(&mut e, &events, &mut states, &|e| e.session.sync_state().is_none());
    // the change went first, then the device logged out
    let asked = seen.lock().unwrap().clone();
    let at = |what: &str| asked.iter().rposition(|r| r == what).unwrap_or_else(|| panic!("{what} not asked: {asked:?}"));
    assert!(at("POST /api/ops") < at("POST /api/logout"), "{asked:?}");
    assert!(e.session.catalog.is_empty());
    // the state event the frontends reset on
    let after = states.last().expect("a state event after the wipe");
    assert_ne!(after["state"]["libraryGeneration"].as_u64(), Some(before), "another library: {after}");
    assert!(after["state"].get("sync").is_none(), "no server any more: {after}");
    assert_eq!(after["state"]["visibleCount"], 0, "{after}");
    let _ = std::fs::remove_dir_all(&root);
}

// Zoomed in on a phone, the original is decoded for the window only while it fits in the memory the
// system still allows (iOS ends the app past it: zoomed into a 48 MP ProRAW)
#[test]
fn a_zoom_decodes_the_original_only_when_it_fits_in_memory() {
    let mp48 = 8064.0 * 6048.0;
    // a desktop: no limit
    assert!(original_fits(None, false, mp48));
    // an iPhone 17 Pro with a 48 MP ProRAW open: 1.4 GB left is not enough, the 2 GB it has is
    assert!(!original_fits(Some(1_400 << 20), false, mp48));
    assert!(original_fits(Some(2_000 << 20), false, mp48));
    // decoded already: nothing more to hold
    assert!(original_fits(Some(64 << 20), true, mp48));
    // a 12 MP photo fits where a 48 MP one doesn't
    assert!(original_fits(Some(1_400 << 20), false, 4032.0 * 3024.0));
    // nonsense sizes never decode
    assert!(!original_fits(Some(1 << 30), false, f64::NAN));
    assert!(!original_fits(Some(1 << 30), false, f64::INFINITY));
}

/// A flat 16-bit PSD of `w` × `h`: what an editor saves.
fn write_psd(path: &Path, w: u32, h: u32) {
    let px = vec![30000u16; (w * h * 3) as usize];
    let img = lightcraft_codecs::EncodeImage::new(w, h, 3, lightcraft_codecs::Samples::U16(&px));
    std::fs::write(path, lightcraft_codecs::encode_psd(&img, &Default::default()).unwrap()).unwrap();
}

// Photo ▸ Edit In through the host: a copy rendered next to the photo and stacked with it; what the
// editor saves comes back when the app is active again, and the watch outlives a restart; a Save As is
// stacked on top; a file shared back under the copy's name (a phone) replaces it
#[test]
fn edit_in_brings_back_what_the_editor_saved() {
    let base = std::env::temp_dir().join(format!("lc-host-editin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (src, lib, tmp) = (base.join("src"), base.join("lib"), base.join("tmp"));
    std::fs::create_dir_all(&tmp).unwrap();
    let mut demo = Session::with_demo();
    let one: Vec<u64> = demo.visible_cloned().iter().take(1).map(|id| id.0).collect();
    crate::export::export_now(&mut demo, &json!({"dir": src.to_string_lossy(), "ids": one, "longEdge": 48, "format": "png"}), &mut |_, _, _| true)
        .unwrap();
    let png = std::fs::read_dir(&src).unwrap().flatten().next().unwrap().path();
    let config = OpenConfig {
        library: Some(lib.to_string_lossy().to_string()),
        tmp: Some(tmp.to_string_lossy().to_string()),
        render_threads: Some(2),
        ..Default::default()
    };
    let h = Watch::new(Host::open(config.clone()).unwrap().0);
    let run = |h: &Host, id: u64, method: &str, params: Value| h.call(&req(id, method, params), Duration::from_secs(60));
    let exec = |h: &Host, id: u64, command: &str, params: Value| run(h, id, "engine.execute", json!({"command": command, "params": params}));
    let rows = |h: &Host| exec(h, 90, "catalog.query", json!({"limit": 20}))["result"]["photos"].as_array().cloned().unwrap_or_default();
    let imported = exec(&h, 1, "library.import", json!({"paths": [png.to_string_lossy()]}));
    let id = imported["result"]["imported"][0].as_u64().unwrap_or_else(|| panic!("{imported}"));
    exec(&h, 2, "library.select", json!({"ids": [id]}));

    // an image file asked for without a mode is not copied: the frontend is asked how to hand it over
    assert_eq!(run(&h, 3, "host.editIn", json!({"format": "psd"}))["result"]["ask"], true);
    // Edit In: a PSD copy beside the photo, stacked with it
    let edit = run(&h, 3, "host.editIn", json!({"mode": "render", "format": "psd", "bitDepth": 8}));
    assert!(edit["error"].is_null(), "{edit}");
    let copy = edit["result"]["copies"][0]["path"].as_str().unwrap().to_string();
    let new = edit["result"]["copies"][0]["id"].as_u64().unwrap();
    assert!(copy.ends_with("-Edit.psd") && Path::new(&copy).is_file(), "{edit}");
    let row = |h: &Host, id: u64| rows(h).into_iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(row(&h, new)["stack"]["count"], 2, "stacked with the photo");
    assert_eq!(row(&h, new)["stack"]["collapsed"], false);
    // nothing saved yet
    assert_eq!(run(&h, 4, "host.editIn.check", json!({}))["result"]["reloaded"], json!([]));

    // the editor saves over it, then the app comes to the front: the photo is read again and the user told
    write_psd(Path::new(&copy), 30, 20);
    run(&h, 5, "host.lifecycle", json!({"event": "active"}));
    let told = h.wait_for(|e| e["kind"] == "message" && e["text"].as_str().is_some_and(|t| t.contains("external editor")));
    assert_eq!(told["text"], "Updated the edits saved in the external editor");
    assert_eq!((row(&h, new)["width"].as_u64(), row(&h, new)["height"].as_u64()), (Some(30), Some(20)));

    // a restart keeps the watch: a save made while the app was closed still comes back
    drop(h);
    write_psd(Path::new(&copy), 24, 16);
    let h = Watch::new(Host::open(config).unwrap().0);
    run(&h, 6, "host.lifecycle", json!({"event": "active"}));
    h.wait_for(|e| e["kind"] == "message");
    assert_eq!(row(&h, new)["width"].as_u64(), Some(24));

    // a Save As under the same name is added on top of the stack
    let as_png = Path::new(&copy).with_extension("png");
    // (not a copy of the original: the same bytes would be a duplicate and not imported)
    let px = vec![20000u16; 24 * 16 * 3];
    let img = lightcraft_codecs::EncodeImage::new(24, 16, 3, lightcraft_codecs::Samples::U16(&px));
    std::fs::write(&as_png, lightcraft_codecs::encode_png(&img, &Default::default()).unwrap()).unwrap();
    let check = run(&h, 7, "host.editIn.check", json!({}));
    let added = check["result"]["added"][0]["id"].as_u64().unwrap_or_else(|| panic!("{check}"));
    assert_eq!(row(&h, added)["stack"]["count"], 3, "{check}");

    // a phone cannot be told: the editor's file arrives shared into the app, named as the copy (" 2" added)
    let shared = tmp.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    let stem = Path::new(&copy).file_stem().unwrap().to_string_lossy().to_string();
    let back = shared.join(format!("{stem} 2.psd"));
    write_psd(&back, 18, 12);
    let other = shared.join("holiday.psd");
    write_psd(&other, 18, 12);
    let claim = run(&h, 8, "host.editIn.claim", json!({"paths": [back.to_string_lossy(), other.to_string_lossy()]}));
    assert_eq!(claim["result"]["claimed"], json!([back.to_string_lossy()]), "{claim}");
    assert!(!back.exists() && other.exists(), "the claimed file moved, the other stayed");
    assert_eq!(row(&h, new)["width"].as_u64(), Some(18));

    // a missing editor file or a photo with no file is an error, not a crash
    let none = run(&h, 9, "host.editIn.originals", json!({"ids": [999_999]}));
    assert!(none["error"].is_object(), "{none}");
    let some = run(&h, 10, "host.editIn.originals", json!({"ids": [id]}));
    assert_eq!(some["result"]["files"][0]["path"], png.to_string_lossy().as_ref(), "{some}");
    drop(h);
    let _ = std::fs::remove_dir_all(&base);
}

// A Mac's Local: a folder is read on a worker (`library.browse`, answered when done, its row in the activity stack
// meanwhile), its places come from `host.local` and its subfolders from `host.local.subfolders`
#[test]
fn a_local_folder_is_read_in_the_background_with_its_places() {
    let base = std::env::temp_dir().join(format!("lc-host-browse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let (src, lib, tmp) = (base.join("Pictures"), base.join("lib"), base.join("tmp"));
    std::fs::create_dir_all(src.join("Trip")).unwrap();
    std::fs::create_dir_all(&tmp).unwrap();
    let mut demo = Session::with_demo();
    let ids: Vec<u64> = demo.visible_cloned().iter().take(2).map(|id| id.0).collect();
    crate::export::export_now(&mut demo, &json!({"dir": src.to_string_lossy(), "ids": ids, "longEdge": 48, "format": "png"}), &mut |_, _, _| true)
        .unwrap();
    let config = OpenConfig {
        library: Some(lib.to_string_lossy().to_string()),
        tmp: Some(tmp.to_string_lossy().to_string()),
        render_threads: Some(2),
        ..Default::default()
    };
    let h = Watch::new(Host::open(config).unwrap().0);
    h.submit(&req(1, "engine.execute", json!({"command": "library.browse", "params": {"path": src.to_string_lossy()}}))).unwrap();
    let done = h.reply_to(1);
    assert_eq!((done["result"]["photos"].as_u64(), done["result"]["new"].as_u64()), (Some(2), Some(2)), "{done}");
    let state = h.call(&req(2, "engine.execute", json!({"command": "library.state"})), Duration::from_secs(30));
    assert_eq!(state["result"]["browse"]["local"], 2, "{state}");
    let places = h.call(
        &req(3, "host.local", json!({"roots": [], "hidden": [], "command": "addRoot", "path": src.to_string_lossy()})),
        Duration::from_secs(30),
    );
    assert_eq!(places["result"]["roots"].as_array().map(Vec::len), Some(1), "{places}");
    assert!(places["result"]["places"].as_array().unwrap().iter().any(|p| p["label"] == "Pictures"), "{places}");
    assert_eq!(places["result"]["current"].as_str(), src.to_str(), "{places}");
    let subs = h.call(&req(4, "host.local.subfolders", json!({"path": src.to_string_lossy()})), Duration::from_secs(30));
    assert_eq!(subs["result"][0]["name"], "Trip", "{subs}");
    let bad = h.call(&req(5, "host.local", json!({"command": "nonsense"})), Duration::from_secs(30));
    assert!(bad["error"].is_object(), "{bad}");
    let _ = std::fs::remove_dir_all(&base);
}

/// An engine on a phone's rules whose home folder is `root/home` (its libraries in `Documents`), the default
/// library open, and the server it syncs with a fake that has an empty library.
fn engine_at_home(root: &Path, profile: Profile) -> (Engine, Arc<Events>) {
    let config = OpenConfig {
        home: Some(root.join("home").to_string_lossy().to_string()),
        tmp: Some(root.join("tmp").to_string_lossy().to_string()),
        render_threads: Some(1),
        profile,
        empty: true,
        ..Default::default()
    };
    let (events, (tx, _rx)) = (Arc::new(Events::default()), channel());
    let mut e = Engine::start(&config, events.clone(), Arc::new(Leases::default()), tx).unwrap();
    e.sync_exec = Box::new(|task, tx| {
        let id = task.id();
        let Task::Http { method, url, .. } = &task else {
            let _ = tx.send(Done::failed(id, "no previews here"));
            return;
        };
        let path = url.strip_prefix("http://fake").unwrap_or("");
        let ok = |v: Value| Done { id, status: 200, body: v.to_string() };
        let done = match (*method, path) {
            ("POST", "/api/login") => ok(json!({"token": "t1", "device": 1, "space": 1, "library": "lib-1"})),
            ("GET", p) if p.starts_with("/api/snapshot") => {
                let catalog: Value = serde_json::from_str(&lightcraft_catalog::Catalog::new().to_snapshot()).unwrap();
                ok(json!({"library": "lib-1", "seq": 0, "catalog": catalog}))
            }
            ("POST", "/api/ops") => ok(json!({"head": 1})),
            ("GET", p) if p.starts_with("/api/ops") => ok(json!({"head": 1, "ops": [], "presets": 0})),
            ("GET", "/api/presets") => ok(json!({"version": 0, "presets": []})),
            _ => Done { id, status: 404, body: json!({"error": "not here"}).to_string() },
        };
        let _ = tx.send(done);
    });
    (e, events)
}

fn albums(e: &mut Engine) -> Vec<String> {
    let r = e.session.execute("albums.list", &json!({})).unwrap();
    let list = r.get("albums").cloned().unwrap_or(r);
    list.as_array().into_iter().flatten().filter_map(|a| a["name"].as_str().map(str::to_string)).collect()
}

/// Libraries side by side without a restart: a new one is made and opened, the one before comes back with what
/// it had, the list says which is open and which syncs with a server (a synced library and a local one, mixed),
/// and the paths in the app's home folder are `~/…`.
#[test]
#[allow(clippy::cognitive_complexity)] // fork code that predates the lint; split it when it is next reworked
fn libraries_are_switched_made_and_listed_without_a_restart() {
    let root = std::env::temp_dir().join(format!("lc-host-libraries-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (mut e, events) = engine_at_home(&root, Profile::Mobile);
    let first = "~/Documents/LightCraft Library";
    let list = e.dispatch("host.libraries", &json!({"recent": []})).unwrap();
    assert_eq!(list["recent"], json!([first]), "{list}");
    assert_eq!(list["location"], "~/Documents");
    assert_eq!((list["libraries"][0]["path"].as_str(), list["libraries"][0]["open"].as_bool()), (Some(first), Some(true)), "{list}");
    // the first library syncs with a server and has an album
    e.session.execute("sync.signIn", &json!({"server": "http://fake", "user": "ann", "password": "pw", "device": "test"})).unwrap();
    let t0 = Instant::now();
    while !e.session.sync_state().is_some_and(|s| s.signed_in() && s.state() == "idle") {
        e.tick();
        assert!(t0.elapsed() < Duration::from_secs(30), "{:?}", e.session.sync_state().map(|s| s.status()));
    }
    e.session.execute("album.create", &json!({"name": "Trips"})).unwrap();
    e.tick();
    let generation = e.session.library_generation();
    // a new, local library: opened at once, empty
    let made = e.dispatch("host.library.new", &json!({"name": "Work", "recent": list["recent"]})).unwrap();
    assert_eq!((made["path"].as_str(), made["name"].as_str(), made["photos"].as_u64()), (Some("~/Documents/Work"), Some("Work"), Some(0)), "{made}");
    assert_eq!(made["recent"], json!(["~/Documents/Work", first]), "{made}");
    assert!(made["library"]["sync"].is_null(), "{made}");
    assert!(root.join("home/Documents/Work/catalog.snap").is_file() || root.join("home/Documents/Work/catalog.log").is_file());
    assert_ne!(e.session.library_generation(), generation);
    assert!(albums(&mut e).is_empty());
    assert!(e.session.sync_state().is_none(), "the new library has no server");
    // the state event the frontends reset on
    e.tick();
    let states: Vec<Value> = events.poll(Duration::from_millis(5)).into_iter().filter(|ev| ev["kind"] == "state").collect();
    let last = states.last().expect("a state event");
    assert_eq!(last["state"]["libraryGeneration"].as_u64(), Some(e.session.library_generation()), "{last}");
    assert!(last["state"].get("sync").is_none(), "{last}");
    // both listed: the open one first, the synced one with its server (never its token)
    let list = e.dispatch("host.libraries", &json!({"recent": made["recent"]})).unwrap();
    let libs = list["libraries"].as_array().unwrap();
    assert_eq!(libs.len(), 2, "{list}");
    assert_eq!((libs[0]["name"].as_str(), libs[0]["open"].as_bool()), (Some("Work"), Some(true)));
    assert_eq!(libs[1]["path"], first);
    assert_eq!(libs[1]["sync"]["server"], "http://fake", "{list}");
    assert_eq!(libs[1]["sync"]["signedIn"], true, "{list}");
    assert!(!list.to_string().contains("t1"), "{list}");
    // back to the first: its album, still signed in
    let back = e.dispatch("host.library.open", &json!({"path": first, "recent": list["recent"]})).unwrap();
    assert_eq!(back["recent"], json!([first, "~/Documents/Work"]), "{back}");
    assert_eq!(albums(&mut e), ["Trips"]);
    assert!(e.session.sync_state().is_some_and(|s| s.signed_in()));
    assert_eq!(e.opened["library"].as_str().map(|l| l.ends_with("LightCraft Library")), Some(true), "{}", e.opened);
    // a name taken, one no folder can have, a library that is gone: refused, the open one stays
    for (params, method) in [
        (json!({"name": "Work"}), "host.library.new"),
        (json!({"name": "a/b"}), "host.library.new"),
        (json!({"path": "~/Documents/Gone"}), "host.library.open"),
    ] {
        let err = e.dispatch(method, &params).unwrap_err();
        assert!(err.code == "badParams" || err.message.contains("no longer there"), "{params}: {err:?}");
    }
    assert!(!root.join("home/Documents/Gone").exists(), "no empty library made in its place");
    assert_eq!(albums(&mut e), ["Trips"]);
    // a library another program has open: refused before anything is closed
    let held = lightcraft_catalog::LibraryLock::acquire(&root.join("home/Documents/Work"), "someone else").unwrap();
    let generation = e.session.library_generation();
    let err = e.dispatch("host.library.open", &json!({"path": "~/Documents/Work"})).unwrap_err();
    assert_eq!(err.code, "libraryInUse", "{err:?}");
    assert_eq!(e.session.library_generation(), generation);
    drop(held);
    let _ = std::fs::remove_dir_all(&root);
}

/// A row that starts or ends is in the next tick's `activity` event, however soon after the last one, so a short
/// export's row reaches the frontend's activity stack; progress alone still waits `ACTIVITY_EVERY`, and a row whose age alone
/// moved is not sent again.
#[test]
fn an_activity_row_that_starts_or_ends_is_sent_at_once() {
    let root = std::env::temp_dir().join(format!("lc-host-activity-{}-{}", std::process::id(), lightcraft_preview::next_tick()));
    let _ = std::fs::remove_dir_all(&root);
    let (mut e, events) = engine_at_home(&root, Profile::Mobile);
    let tick = |e: &mut Engine| -> Vec<Value> {
        e.tick();
        events.poll(Duration::from_millis(5)).into_iter().filter(|ev| ev["kind"] == "activity").map(|ev| ev["tasks"].clone()).collect()
    };
    let exporting = |tasks: &Value| tasks.as_array().is_some_and(|rows| rows.iter().any(|t| t["kind"] == "export"));
    tick(&mut e);
    let task = e.session.activity.start("export", "Exporting", lightcraft_engine::activity::Cancel::No);
    let started = tick(&mut e);
    assert!(started.last().is_some_and(exporting), "the row is sent at once: {started:?}");
    // (a row whose age alone moved is not sent again: the frontend redrew for every one, card #516)
    std::thread::sleep(ACTIVITY_EVERY + Duration::from_millis(20));
    let aged = tick(&mut e);
    assert!(aged.is_empty(), "only its age moved: {aged:?}");
    task.progress(1, 2);
    let moved = tick(&mut e);
    let at = Instant::now();
    assert!(moved.last().is_some_and(|tasks| tasks[0]["done"] == 1), "progress goes once ACTIVITY_EVERY has passed: {moved:?}");
    task.progress(2, 2);
    let again = tick(&mut e);
    if at.elapsed() < ACTIVITY_EVERY {
        assert!(again.is_empty(), "progress alone waits: {again:?}");
    }
    drop(task);
    let ended = tick(&mut e);
    assert!(ended.last().is_some_and(|tasks| !exporting(tasks)), "its end is sent at once: {ended:?}");
    drop(e);
    let _ = std::fs::remove_dir_all(&root);
}

/// Paused work isn't running, so it has no row: the frontend hears of it beside the rows, at once, and again when it is
/// resumed.
#[test]
fn paused_work_is_sent_beside_the_rows() {
    let root = std::env::temp_dir().join(format!("lc-host-held-{}-{}", std::process::id(), lightcraft_preview::next_tick()));
    let _ = std::fs::remove_dir_all(&root);
    let (mut e, events) = engine_at_home(&root, Profile::Mobile);
    let tick = |e: &mut Engine| -> Vec<Value> {
        e.tick();
        events.poll(Duration::from_millis(5)).into_iter().filter(|ev| ev["kind"] == "activity").collect()
    };
    let first = tick(&mut e);
    assert!(first.iter().all(|ev| ev["held"] == json!([])), "{first:?}");
    let row = e.session.activity.start("focus", "Reading focus points", lightcraft_engine::activity::Cancel::No);
    row.set_work("focus");
    row.progress(3, 9);
    let started = tick(&mut e);
    assert!(started.last().is_some_and(|ev| ev["tasks"][0]["work"] == "focus"), "{started:?}");
    e.dispatch("engine.execute", &json!({"command": "activity.pause", "params": {"id": row.id()}})).unwrap();
    drop(row);
    let paused = tick(&mut e);
    let said = json!([{"work": "focus", "kind": "focus", "label": "Reading focus points", "state": "paused", "done": 3, "total": 9}]);
    assert!(paused.last().is_some_and(|ev| ev["tasks"] == json!([]) && ev["held"] == said), "{paused:?}");
    assert!(tick(&mut e).is_empty(), "said once");
    e.dispatch("engine.execute", &json!({"command": "activity.resume", "params": {"work": "focus"}})).unwrap();
    let resumed = tick(&mut e);
    assert!(resumed.last().is_some_and(|ev| ev["held"] == json!([])), "{resumed:?}");
    drop(e);
    let _ = std::fs::remove_dir_all(&root);
}

/// Work that adds photos to the open library would land in the next one: switching waits for it.
#[test]
fn a_library_is_not_left_while_work_runs_on_it() {
    let root = std::env::temp_dir().join(format!("lc-host-libraries-busy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (mut e, _events) = engine_at_home(&root, Profile::Mobile);
    let task = e.session.activity.start("export", "Exporting", lightcraft_engine::activity::Cancel::No);
    let err = e.dispatch("host.library.new", &json!({"name": "Later"})).unwrap_err();
    assert!(err.message.contains("Exporting") && err.message.contains("before switching"), "{err:?}");
    assert!(!root.join("home/Documents/Later").exists());
    drop(task);
    // a model downloading is for no library: it doesn't hold the switch
    let _download = e.session.activity.start("download", "Downloading a model", lightcraft_engine::activity::Cancel::No);
    e.dispatch("host.library.new", &json!({"name": "Later"})).unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

/// A phone deletes a library it keeps (not the open one, not one elsewhere), saying first what would go; a
/// computer leaves that to the Finder's Trash.
#[test]
fn a_phone_deletes_a_library_that_isnt_open() {
    let root = std::env::temp_dir().join(format!("lc-host-libraries-delete-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (mut e, _events) = engine_at_home(&root, Profile::Mobile);
    let made = e.dispatch("host.library.new", &json!({"name": "Old"})).unwrap();
    let err = e.dispatch("host.library.delete", &json!({"path": "~/Documents/Old"})).unwrap_err();
    assert!(err.message.contains("is open"), "{err:?}");
    e.dispatch("host.library.open", &json!({"path": "~/Documents/LightCraft Library"})).unwrap();
    let check = e.dispatch("host.library.delete", &json!({"path": "~/Documents/Old", "check": true})).unwrap();
    assert_eq!((check["name"].as_str(), check["unsent"].as_u64(), check["capped"].as_bool()), (Some("Old"), Some(0), Some(false)), "{check}");
    assert!(check["bytes"].as_u64().is_some_and(|b| b > 0), "{check}");
    assert!(root.join("home/Documents/Old").is_dir(), "a check deletes nothing");
    let gone = e.dispatch("host.library.delete", &json!({"path": "~/Documents/Old", "recent": made["recent"]})).unwrap();
    assert!(!root.join("home/Documents/Old").exists());
    assert_eq!(gone["recent"], json!(["~/Documents/LightCraft Library"]), "{gone}");
    // not a library, or not where the app keeps them
    std::fs::create_dir_all(root.join("home/Documents/Notes")).unwrap();
    assert!(e.dispatch("host.library.delete", &json!({"path": "~/Documents/Notes"})).is_err());
    let elsewhere = root.join("elsewhere");
    let mut s = lightcraft_engine::Session::new().with_fs();
    s.open_library(&elsewhere, false).unwrap();
    s.close_library().unwrap();
    drop(s);
    let err = e.dispatch("host.library.delete", &json!({"path": elsewhere.to_string_lossy()})).unwrap_err();
    assert!(err.message.contains("only the libraries"), "{err:?}");
    assert!(elsewhere.is_dir());
    // a computer's: the Finder
    let (mut mac, _events) = engine_at_home(&root.join("mac"), Profile::Desktop);
    mac.dispatch("host.library.new", &json!({"name": "Old"})).unwrap();
    mac.dispatch("host.library.open", &json!({"path": "~/Pictures/LightCraft Library"})).unwrap();
    let err = mac.dispatch("host.library.delete", &json!({"path": "~/Pictures/Old"})).unwrap_err();
    assert!(err.message.contains("Trash"), "{err:?}");
    assert!(root.join("mac/home/Pictures/Old").is_dir());
    let _ = std::fs::remove_dir_all(&root);
}

/// A library on a network share, opened with Open Library… on the share's top folder: the library in it opens, and
/// its answer carries the library's warnings. With `existing`, or for a library opened before (its share gone, an
/// empty mount point left), a folder with no library in it is never made one; a new library is never made in a
/// folder that isn't there (a share that isn't connected).
#[test]
fn a_library_on_a_share_opens_from_the_folder_it_is_in_and_none_is_made() {
    let root = std::env::temp_dir().join(format!("lc-host-libraries-share-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (mut e, _events) = engine_at_home(&root, Profile::Desktop);
    let share = root.join("Volumes").join("photos");
    let mut s = lightcraft_engine::Session::new().with_fs();
    s.open_library(share.join("Studio Library"), false).unwrap();
    s.close_library().unwrap();
    drop(s);
    std::fs::create_dir_all(share.join("2019")).unwrap();
    let opened = e.dispatch("host.library.open", &json!({"path": share.to_string_lossy()})).unwrap();
    assert_eq!(opened["name"], "Studio Library", "{opened}");
    assert!(opened["warnings"].is_array(), "{opened}");
    let err = e.dispatch("host.library.open", &json!({"path": share.join("2019").to_string_lossy(), "existing": true})).unwrap_err();
    assert!(err.message.contains("no library here"), "{err:?}");
    let mount = root.join("mnt").join("nas");
    std::fs::create_dir_all(&mount).unwrap();
    let err = e.dispatch("host.library.open", &json!({"path": mount.to_string_lossy(), "recent": [mount.to_string_lossy()]})).unwrap_err();
    assert!(err.message.contains("no library here"), "{err:?}");
    for folder in [share.join("2019"), mount] {
        assert!(!lightcraft_engine::library::is_library(&folder), "{} isn't made a library", folder.display());
    }
    let err = e.dispatch("host.library.new", &json!({"name": "New", "location": root.join("Volumes/gone").to_string_lossy()})).unwrap_err();
    assert!(err.message.contains("isn't there"), "{err:?}");
    assert!(!root.join("Volumes/gone").exists());
    let _ = std::fs::remove_dir_all(&root);
}

// A library the user chose, on a share that isn't connected at start: an error that says so and nothing made in
// its place, also with a phone's rules; one another program has open is an error too, never the demo library
#[test]
fn a_chosen_library_that_isnt_there_is_an_error_at_start() {
    let base = std::env::temp_dir().join(format!("lc-host-chosen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("tmp")).unwrap();
    let tmp = Some(base.join("tmp").to_string_lossy().to_string());
    let open = |library: &Path, chosen: bool| {
        Host::open(OpenConfig { library: Some(library.to_string_lossy().to_string()), tmp: tmp.clone(), chosen, ..Default::default() })
    };
    let gone = base.join("share").join("Library");
    match open(&gone, true) {
        Ok(_) => panic!("opened a library that isn't there"),
        Err(e) => assert!(e.contains("isn't connected"), "{e}"),
    }
    assert!(!base.join("share").exists(), "nothing made in its place");
    let held = base.join("Held");
    std::fs::create_dir_all(&held).unwrap();
    let lock = lightcraft_catalog::LibraryLock::acquire(&held, "someone else").unwrap();
    assert!(open(&held, true).is_err(), "a chosen library in use is the user's to act on");
    // (the default library on a phone still falls back to the demo library, as before)
    let (h, opened) = open(&held, false).unwrap();
    assert_eq!(opened["demo"], true, "{opened}");
    drop(h);
    drop(lock);
    let (h, opened) = open(&held, true).unwrap();
    assert_eq!((opened["demo"].as_bool(), opened["library"].as_str()), (Some(false), held.to_str()), "{opened}");
    drop(h);
    let _ = std::fs::remove_dir_all(&base);
}

// An engine nothing happens to looks around less often (each look wakes the processor: an app left open spends most of
// its life here), a busy one never does, and a sleepy one still answers (a request ends its wait: no tick is waited for)
#[test]
fn an_engine_left_alone_sleeps_longer_and_still_answers() {
    assert_eq!(tick_wait(true, u32::MAX), BUSY_TICK);
    assert_eq!(tick_wait(false, 0), IDLE_TICK);
    assert_eq!(tick_wait(false, SLEEPY_AFTER - 1), IDLE_TICK);
    assert_eq!(tick_wait(false, SLEEPY_AFTER), SLEEPY_TICK);
    assert_eq!(tick_wait(false, DEEP_AFTER - 1), SLEEPY_TICK);
    assert_eq!(tick_wait(false, DEEP_AFTER), DEEP_TICK);
    assert_eq!(tick_wait(true, DEEP_AFTER), BUSY_TICK);
    let h = demo();
    // (the demo's thumbnails and first state settle, then SLEEPY_AFTER idle ticks pass)
    std::thread::sleep(IDLE_TICK * (SLEEPY_AFTER + 8));
    for id in 1..=2 {
        let r = h.call(&req(id, "host.state", json!({})), Duration::from_secs(30));
        assert!(r["error"].is_null() && r["result"].is_object(), "{r}");
    }
}

// Find Similar Photos runs on a worker under its activity row: asked for while it reads, the engine answers other
// requests, and the search itself when it ends, with the view set to what it found
#[test]
fn similar_photos_are_found_while_the_engine_goes_on() {
    let h = demo();
    let first = h.call(&req(1, "engine.execute", json!({"command": "catalog.query", "params": {"limit": 1}})), Duration::from_secs(30));
    let photo = first["result"]["photos"][0]["id"].as_u64().unwrap();
    let all = h.call(&req(2, "host.state", json!({})), Duration::from_secs(30))["result"]["visibleCount"].as_u64().unwrap();
    h.submit(&req(3, "engine.execute", json!({"command": "library.findSimilar", "params": {"id": photo, "similarity": 0.5}}))).unwrap();
    h.submit(&req(4, "engine.execute", json!({"command": "library.findSimilar", "params": {"id": photo}}))).unwrap();
    let busy = h.reply_to(4);
    assert!(busy["error"]["message"].as_str().is_some_and(|e| e.contains("already running")), "one at a time: {busy}");
    let found = h.reply_to(3);
    let photos = found["result"]["photos"].as_array().unwrap_or_else(|| panic!("{found}"));
    assert_eq!(photos[0]["id"], photo, "itself first: {found}");
    assert!((photos.len() as u64) < all, "{found}");
    let state = h.call(&req(5, "host.state", json!({})), Duration::from_secs(30));
    assert_eq!(state["result"]["visibleCount"], photos.len() as u64, "the view shows them");
    // refused at once: nothing to go by
    let r = h.call(&req(6, "engine.execute", json!({"command": "library.findSimilar", "params": {"id": 999_999}})), Duration::from_secs(30));
    assert!(r["error"].is_object(), "{r}");
}
