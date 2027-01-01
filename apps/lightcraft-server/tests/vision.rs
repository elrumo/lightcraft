//! Search by description on the server end to end, over real HTTP: photos in a library folder get
//! their previews built and are indexed, a sentence finds them, a device sends vectors it computed,
//! and everything that must be refused is. The model is a deterministic stand-in (colours).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lightcraft_server::{Config, Server, accounts};
use lightcraft_vision::fake::FakeReader;
use lightcraft_vision::fake::{FAKE_DIM, FAKE_ID, FakeEmbedder};
use lightcraft_vision::{Embedder, EmbeddingIndex, Key, TextIndex, TextReader};
use serde_json::{Value, json};

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-server-vision-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write_flat(path: &Path, rgb: [u8; 3]) {
    let img = lightcraft_raster::Rgba8 { width: 64, height: 48, data: vec![[rgb[0], rgb[1], rgb[2], 255]; 64 * 48] };
    let bytes = lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// Someone signed in: where and with which token.
struct Who {
    url: String,
    token: String,
}

struct Fixture {
    server: Server,
    ann: Who,
    data: PathBuf,
    nas: PathBuf,
}

fn start(data: &Path, model: Option<Arc<dyn Embedder>>) -> Server {
    start_with(data, model, None, None)
}

fn start_with(
    data: &Path,
    model: Option<Arc<dyn Embedder>>,
    reader: Option<Arc<dyn TextReader>>,
    classifier: Option<Arc<dyn lightcraft_vision::Classifier>>,
) -> Server {
    let mut cfg = Config::new(data, "127.0.0.1:0");
    cfg.classifier = classifier;
    cfg.scan_interval = None;
    cfg.preview_threads = Some(1);
    cfg.embedder = model;
    cfg.text_reader = reader;
    // (never the machine's real model folder)
    cfg.vision_dir = Some(data.join("no-model-here"));
    Server::start(cfg).unwrap()
}

/// A server with `ann`, whose library folder holds a red, a green, a blue and a grey photo, and `bob`.
fn fixture(tag: &str, model: Option<Arc<dyn Embedder>>) -> Fixture {
    fixture_with(tag, model, None)
}

fn fixture_with(tag: &str, model: Option<Arc<dyn Embedder>>, reader: Option<Arc<dyn TextReader>>) -> Fixture {
    fixture_classified(tag, model, reader, None)
}

/// [`fixture_with`], checking photos for sensitive content with `classifier` too.
fn fixture_classified(
    tag: &str,
    model: Option<Arc<dyn Embedder>>,
    reader: Option<Arc<dyn TextReader>>,
    classifier: Option<Arc<dyn lightcraft_vision::Classifier>>,
) -> Fixture {
    let root = temp(tag);
    let nas = root.join("nas");
    for (name, rgb) in [("red", [220, 20, 20]), ("green", [20, 200, 40]), ("blue", [20, 40, 220]), ("grey", [128, 128, 128])] {
        write_flat(&nas.join(format!("{name}.png")), rgb);
    }
    let data = root.join("data");
    accounts::set_user(&data, "ann", "correct horse", false).unwrap();
    accounts::set_user(&data, "bob", "battery staple", false).unwrap();
    accounts::add_folder(&data, "ann", &nas.to_string_lossy(), Some("Photos")).unwrap();
    let server = start_with(&data, model, reader, classifier);
    let ann = login(&server, "ann", "correct horse");
    let f = Fixture { server, ann, data, nas };
    wait_scan(&f);
    f
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).build().into()
}

fn login(server: &Server, user: &str, password: &str) -> Who {
    let url = format!("http://{}", server.addr());
    let body = json!({"user": user, "password": password, "device": "test"}).to_string();
    let mut r = agent().post(format!("{url}/api/login")).header("Content-Type", "application/json").send(body.as_bytes()).unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let token = json_body(&mut r)["token"].as_str().unwrap().to_string();
    Who { url, token }
}

fn json_body(r: &mut ureq::http::Response<ureq::Body>) -> Value {
    serde_json::from_slice(&r.body_mut().read_to_vec().unwrap_or_default()).unwrap_or(Value::Null)
}

fn get(w: &Who, path: &str) -> (u16, Value) {
    let mut r = agent().get(format!("{}{path}", w.url)).header("Authorization", format!("Bearer {}", w.token)).call().unwrap();
    let status = r.status().as_u16();
    (status, json_body(&mut r))
}

fn post(w: &Who, path: &str, body: &[u8]) -> (u16, Value) {
    let mut r = agent().post(format!("{}{path}", w.url)).header("Authorization", format!("Bearer {}", w.token)).send(body).unwrap();
    let status = r.status().as_u16();
    (status, json_body(&mut r))
}

fn wait_scan(f: &Fixture) {
    for _ in 0..1200 {
        let s = f.server.folder_status("ann");
        if s.scans > 0 && !s.scanning && s.previews == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("no scan: {:?}", f.server.folder_status("ann"));
}

/// Wait until `ann` has `want` photos indexed.
fn indexed(f: &Fixture, want: u64) -> Value {
    for _ in 0..1200 {
        f.server.index_for_search();
        let (_, s) = get(&f.ann, "/api/search/status");
        if s["indexed"].as_u64() == Some(want) {
            return s;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("not indexed: {:?}", get(&f.ann, "/api/search/status"));
}

/// `file name → photo id`, from the snapshot.
fn ids_by_name(f: &Fixture) -> HashMap<String, u64> {
    let (_, snap) = get(&f.ann, "/api/snapshot");
    let photos = snap["catalog"]["photos"].as_object().expect("photos in the snapshot");
    photos.values().map(|p| (p["file_name"].as_str().unwrap().trim_end_matches(".png").to_string(), p["id"].as_u64().unwrap())).collect()
}

fn ranked(r: &Value) -> Vec<u64> {
    r["ids"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect()
}

#[test]
fn a_sentence_finds_the_photos_of_a_library_folder() {
    let f = fixture("find", Some(Arc::new(FakeEmbedder)));
    let s = indexed(&f, 4);
    assert_eq!((s["available"].clone(), s["installed"].clone(), s["total"].clone()), (json!(true), json!(true), json!(4)), "{s}");
    assert_eq!((s["model"].as_str(), s["dim"].as_u64()), (Some(FAKE_ID), Some(FAKE_DIM as u64)));
    let ids = ids_by_name(&f);
    assert_eq!(ids.len(), 4, "{ids:?}");

    for (q, want) in [("red", "red"), ("a%20GREEN+field", "green"), ("the%20blue%20sea", "blue")] {
        let (status, r) = get(&f.ann, &format!("/api/search?q={q}"));
        assert_eq!(status, 200, "{r}");
        let found = ranked(&r);
        assert_eq!(found.first(), Some(&ids[want]), "{q}: {r}");
        assert_eq!(found.len(), 4, "every indexed photo is ranked");
        let scores: Vec<f64> = r["scores"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert!(scores.windows(2).all(|w| w[0] >= w[1]), "best first: {scores:?}");
        assert_eq!((r["indexed"].as_u64(), r["total"].as_u64()), (Some(4), Some(4)));
    }
    // a limit; a non-ASCII query is fine
    assert_eq!(ranked(&get(&f.ann, "/api/search?q=red&limit=2").1).len(), 2);
    assert_eq!(get(&f.ann, "/api/search?q=%E7%8C%AB%E3%81%AE%E5%86%99%E7%9C%9F").0, 200);
    // the vectors are on disk, filed by the user and the model
    assert!(f.data.join("users/ann/search").join(format!("{FAKE_ID}.bin")).is_file());
}

#[test]
fn search_is_refused_without_a_sign_in_a_query_or_a_model() {
    let f = fixture("refuse", Some(Arc::new(FakeEmbedder)));
    indexed(&f, 4);
    let a = agent();
    for path in ["/api/search?q=red", "/api/search/status", "/api/index/embeddings/keys"] {
        assert_eq!(a.get(format!("{}{path}", f.ann.url)).call().unwrap().status().as_u16(), 401, "{path}");
    }
    for path in ["/api/search", "/api/search?q=", "/api/search?q=%20%20", "/api/search?limit=3"] {
        let (status, r) = get(&f.ann, path);
        assert_eq!(status, 400, "{path}: {r}");
    }
    // hostile input is data: bad escapes, odd limits, a very long query
    for path in ["/api/search?q=%", "/api/search?q=%zz%f", "/api/search?q=a&limit=-1", "/api/search?q=a&limit=99999999999999999999999"] {
        assert_eq!(get(&f.ann, path).0, 200, "{path}");
    }
    assert_eq!(get(&f.ann, &format!("/api/search?q={}", "red%20".repeat(5000))).0, 200);
    assert!(ranked(&get(&f.ann, "/api/search?q=red&limit=9999").1).len() <= 2000);

    // another user has their own (empty) index and finds none of ann's photos
    let bob = login(&f.server, "bob", "battery staple");
    let (status, r) = get(&bob, "/api/search?q=red");
    assert_eq!((status, r["ids"].clone()), (200, json!([])), "{r}");
    assert_eq!(get(&bob, "/api/search/status").1["indexed"], 0);

    // no model installed: every route says so instead of failing
    let none = fixture("nomodel", None);
    let (status, s) = get(&none.ann, "/api/search/status");
    assert_eq!((status, s["installed"].clone(), s["indexed"].clone()), (200, json!(false), json!(0)), "{s}");
    let (status, r) = get(&none.ann, "/api/search?q=a%20sunset");
    assert_eq!(status, 503, "{r}");
    assert!(r["error"].as_str().unwrap().contains("model download"), "{r}");
}

#[test]
fn a_device_sends_the_vectors_it_computed() {
    let f = fixture("upload", Some(Arc::new(FakeEmbedder)));
    indexed(&f, 4);
    let ids = ids_by_name(&f);
    assert_eq!(ids.len(), 4);

    // the keys the server has: four, for this model
    let (status, keys) = get(&f.ann, "/api/index/embeddings/keys");
    assert_eq!((status, keys["model"].as_str(), keys["dim"].as_u64()), (200, Some(FAKE_ID), Some(FAKE_DIM as u64)), "{keys}");
    assert_eq!(keys["keys"].as_array().unwrap().len(), 4);
    assert!(keys["keys"].as_array().unwrap().iter().all(|k| Key::from_hex(k.as_str().unwrap()).is_some()));

    // a photo that is not in ann's library is skipped, never kept
    let mut device = EmbeddingIndex::in_memory(FAKE_ID, FAKE_DIM).unwrap();
    device.insert(Key::of("not-in-the-library"), &[1.0, 0.0, 0.0, 0.05]).unwrap();
    let (status, r) = post(&f.ann, "/api/index/embeddings", &device.export(|_| false, 100));
    assert_eq!((status, r["added"].clone(), r["skipped"].clone()), (200, json!(0), json!(1)), "{r}");
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 4);
}

#[test]
fn a_device_fills_a_server_that_has_no_model() {
    // the server can't embed (no model) but takes vectors a device computed; it can't answer
    // searches without the model either, but keeps them for when it can
    let f = fixture("device-only", None);
    let ids = ids_by_name(&f);
    let (_, snap) = get(&f.ann, "/api/snapshot");
    // the device knows these photos by content hash
    let hashes: HashMap<String, String> = snap["catalog"]["photos"]
        .as_object()
        .unwrap()
        .values()
        .map(|p| (p["file_name"].as_str().unwrap().trim_end_matches(".png").to_string(), p["content_hash"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!((ids.len(), hashes.len()), (4, 4));
    // (a server without a model is a SigLIP 2 server: vectors of that model's size)
    let mut device = EmbeddingIndex::in_memory(lightcraft_vision::siglip::MODEL_ID, lightcraft_vision::siglip::DIM).unwrap();
    for (i, name) in ["red", "blue"].into_iter().enumerate() {
        let mut v = vec![0f32; lightcraft_vision::siglip::DIM];
        v[i] = 1.0;
        device.insert(Key::from_hex(&hashes[name]).unwrap(), &v).unwrap();
    }
    let (status, r) = post(&f.ann, "/api/index/embeddings", &device.export(|_| false, 100));
    assert_eq!((status, r["added"].clone(), r["skipped"].clone()), (200, json!(2), json!(0)), "{r}");
    let (_, s) = get(&f.ann, "/api/search/status");
    assert_eq!((s["indexed"].clone(), s["installed"].clone()), (json!(2), json!(false)), "{s}");
    // sending them again changes nothing
    let (_, r) = post(&f.ann, "/api/index/embeddings", &device.export(|_| false, 100));
    assert_eq!((r["added"].clone(), r["skipped"].clone()), (json!(0), json!(2)), "{r}");
}

#[test]
fn an_upload_is_checked_before_it_is_kept() {
    let f = fixture("badup", Some(Arc::new(FakeEmbedder)));
    indexed(&f, 4);
    let up = |bytes: &[u8]| post(&f.ann, "/api/index/embeddings", bytes).0;
    let mut other = EmbeddingIndex::in_memory("other-model", FAKE_DIM).unwrap();
    other.insert(Key::of("x"), &[1.0, 0.0, 0.0, 0.05]).unwrap();
    assert_eq!(up(&other.export(|_| false, 10)), 409, "another model");
    let mut mine = EmbeddingIndex::in_memory(FAKE_ID, FAKE_DIM).unwrap();
    mine.insert(Key::of("y"), &[1.0, 0.0, 0.0, 0.05]).unwrap();
    let good = mine.export(|_| false, 10);
    assert_eq!(up(&good[..good.len() - 3]), 422, "truncated");
    assert_eq!(up(b"not an index"), 422);
    assert_eq!(up(b""), 422);
    let mut nan = good.clone();
    let n = nan.len();
    nan[n - 2..].copy_from_slice(&0x7e00u16.to_le_bytes());
    assert_eq!(up(&nan), 422, "not finite");
    // the server still has exactly its four
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 4);
}

#[test]
fn photos_added_later_are_indexed_and_restarts_keep_the_index() {
    let f = fixture("later", Some(Arc::new(FakeEmbedder)));
    indexed(&f, 4);
    write_flat(&f.nas.join("yellow.png"), [230, 220, 20]);
    f.server.scan("ann");
    indexed(&f, 5);
    let ids = ids_by_name(&f);
    let (_, r) = get(&f.ann, "/api/search?q=yellow");
    assert_eq!(ranked(&r).first(), Some(&ids["yellow"]), "{r}");
    let data = f.data.clone();
    drop(f);

    // a new server on the same data: nothing is indexed again, search works at once
    let server = start(&data, Some(Arc::new(FakeEmbedder)));
    let ann = login(&server, "ann", "correct horse");
    assert_eq!(get(&ann, "/api/search/status").1["indexed"], 5);
    assert_eq!(get(&ann, "/api/search?q=blue").0, 200);
}

// ---------------------------------------------------------------- devices (the engine's side)

use lightcraft_engine::Session;
use lightcraft_vision::Error as VisionError;
use lightcraft_vision::siglip::{DIM as SIGLIP_DIM, MODEL_ID as SIGLIP_ID};

/// The colour stand-in at SigLIP 2's size and name: a device with it matches a server that has no
/// model installed (which is a SigLIP 2 server), so the two can exchange vectors.
struct Padded;

fn pad(mut v: Vec<f32>) -> Vec<f32> {
    v.resize(SIGLIP_DIM, 0.0);
    v
}

impl Embedder for Padded {
    fn model_id(&self) -> &str {
        SIGLIP_ID
    }
    fn dim(&self) -> usize {
        SIGLIP_DIM
    }
    fn encode_text(&self, t: &str) -> Result<Vec<f32>, VisionError> {
        FakeEmbedder.encode_text(t).map(pad)
    }
    fn encode_images(&self, i: &[&lightcraft_raster::Rgba8]) -> Result<Vec<Vec<f32>>, VisionError> {
        FakeEmbedder.encode_images(i).map(|v| v.into_iter().map(pad).collect())
    }
}

/// A device signed in to `f`'s server, with its library in `dir`.
fn device_in(f: &Fixture, dir: &Path, model: Option<Arc<dyn Embedder>>) -> Session {
    let mut s = Session::new().with_fs();
    s.open_library(dir, false).unwrap();
    match model {
        Some(m) => s.vision.set_embedder(m),
        // (a device with no model of its own: the web build, iOS; whatever this build could do)
        None => s.vision.thin = true,
    }
    // (below high the helper's threads run at background priority, which a busy machine never schedules: the tests
    // would wait on the load, not on the helper)
    s.execute("vision.setHelperUsage", &json!({"usage": "high"})).unwrap();
    s.execute("sync.signIn", &json!({"server": f.ann.url, "user": "ann", "password": "correct horse", "device": "test"})).unwrap();
    sync(&mut s);
    assert_eq!(s.catalog.len(), 4, "the library arrived");
    s
}

fn device(f: &Fixture, tag: &str, model: Option<Arc<dyn Embedder>>) -> Session {
    device_in(f, &temp(tag).join("device"), model)
}

fn sync(s: &mut Session) {
    let st = s.execute("sync.now", &json!({"wait": true})).unwrap();
    assert_eq!(st["state"], "idle", "{st}");
}

fn photo_named(s: &Session, name: &str) -> lightcraft_engine::catalog::PhotoId {
    s.catalog.photos().find(|p| p.file_name == format!("{name}.png")).map(|p| p.id).unwrap_or_else(|| panic!("no photo {name}"))
}

#[test]
fn a_thin_client_searches_through_the_server() {
    let f = fixture("thin", Some(Arc::new(FakeEmbedder)));
    indexed(&f, 4);
    // a device with no model of its own (the web build, iOS)
    let mut s = device(&f, "thin-device", None);
    assert!(!s.vision.available(), "nothing to search with until the server says it can");
    // (a word no file name holds: a file name is found without any model)
    let e = s.execute("library.search", &json!({"q": "crimson", "wait": true})).unwrap_err().to_string();
    assert!(e.contains("server"), "{e}");

    // it asks, the answer comes with the next sync round, and now the switch would show
    s.vision_probe_server();
    sync(&mut s);
    assert!(s.vision.available() && s.vision.server_ready(), "{:?}", s.vision.server_status());
    let st = s.execute("vision.model.status", &json!({})).unwrap();
    assert_eq!(
        (st["localAvailable"].clone(), st["server"]["ready"].clone(), st["server"]["status"]["indexed"].clone()),
        (json!(false), json!(true), json!(4)),
        "{st}"
    );

    for (q, want) in [("red", "red"), ("a GREEN field", "green"), ("猫 blue", "blue")] {
        let r = s.execute("library.search", &json!({"q": q, "wait": true})).unwrap();
        assert_eq!(r["source"], "server", "{r}");
        let first = r["photos"][0]["id"].as_u64().unwrap();
        assert_eq!(first, photo_named(&s, want).0, "{q}: {r}");
        assert_eq!(r["photos"].as_array().unwrap().len(), 4);
        // it is the view's filter, in the server's order
        assert_eq!(s.visible_cloned().first().map(|i| i.0), Some(first));
        assert_eq!(s.filter.semantic.as_deref(), Some(q));
    }
    // this device can't search on its own
    let e = s.execute("library.search", &json!({"q": "crimson", "wait": true, "source": "local"})).unwrap_err().to_string();
    assert!(e.contains("server") && e.contains("model"), "{e}");
    assert!(s.execute("library.search", &json!({"q": "red", "wait": true, "source": "nowhere"})).is_err());

    // a server that can't search (no model) says why, in words
    let none = fixture("thin-none", None);
    let mut s2 = device(&none, "thin-device-2", None);
    s2.vision_probe_server();
    sync(&mut s2);
    assert!(s2.vision.available() && !s2.vision.server_ready(), "it can, once its admin installs the model");
    let e = s2.execute("library.search", &json!({"q": "a sunset", "wait": true, "source": "server"})).unwrap_err().to_string();
    assert!(e.contains("not installed"), "{e}");
}

/// `GET /api/search/similar`: the photos most like one, from the vectors there are, for the library's owner alone.
#[test]
fn a_photo_finds_the_ones_like_it() {
    let f = fixture("similar", Some(Arc::new(FakeEmbedder)));
    write_flat(&f.nas.join("crimson.png"), [200, 10, 40]);
    f.server.scan("ann");
    indexed(&f, 5);
    let ids = ids_by_name(&f);
    let (status, r) = get(&f.ann, &format!("/api/search/similar?id={}", ids["red"]));
    assert_eq!((status, r["described"].as_bool(), r["indexed"].as_u64(), r["total"].as_u64()), (200, Some(true), Some(5), Some(5)), "{r}");
    let found = ranked(&r);
    assert_eq!(found[..2], [ids["red"], ids["crimson"]], "itself, then the one most like it: {r}");
    assert_eq!(found.len(), 5);
    let s = scores(&r);
    assert!(s[0] > 0.999 && s.windows(2).all(|w| w[0] >= w[1]), "best first: {s:?}");
    let (_, few) = get(&f.ann, &format!("/api/search/similar?id={}&limit=2", ids["red"]));
    assert_eq!(ranked(&few), found[..2]);
    // devices are told it can
    assert_eq!(get(&f.ann, "/api/search/status").1["similar"], true);

    // refused: no photo named, one nobody has, and someone else's
    assert_eq!(get(&f.ann, "/api/search/similar").0, 400);
    assert_eq!(get(&f.ann, "/api/search/similar?id=x").0, 400);
    assert_eq!(get(&f.ann, "/api/search/similar?id=999999").0, 404);
    let bob = login(&f.server, "bob", "battery staple");
    assert_eq!(get(&bob, &format!("/api/search/similar?id={}", ids["red"])).0, 404, "ann's photo is not bob's to ask about");
    assert_eq!(get(&Who { url: f.ann.url.clone(), token: "nope".into() }, "/api/search/similar?id=1").0, 401);

    // a photo that has no vector yet: said, not an error
    let none = fixture("similar-none", None);
    let id = ids_by_name(&none)["red"];
    let (status, r) = get(&none.ann, &format!("/api/search/similar?id={id}"));
    assert_eq!((status, r["described"].as_bool(), ranked(&r).len()), (200, Some(false), 0), "{r}");
}

/// A device with no vectors of its own asks its server, and reads the photos itself when the server can't be reached.
#[test]
fn a_thin_client_finds_similar_photos_through_the_server() {
    let f = fixture("similar-thin", Some(Arc::new(FakeEmbedder)));
    write_flat(&f.nas.join("crimson.png"), [200, 10, 40]);
    f.server.scan("ann");
    indexed(&f, 5);
    let mut s = Session::new().with_fs();
    s.open_library(temp("similar-thin-device").join("device"), false).unwrap();
    s.vision.thin = true;
    s.execute("sync.signIn", &json!({"server": f.ann.url, "user": "ann", "password": "correct horse", "device": "test"})).unwrap();
    sync(&mut s);
    let red = photo_named(&s, "red").0;
    s.vision_probe_server();
    sync(&mut s);
    let r = s.execute("library.findSimilar", &json!({"id": red})).unwrap();
    assert_eq!((r["by"].as_str(), r["source"].as_str(), r["compared"].as_u64()), (Some("content"), Some("server"), Some(5)), "{r}");
    let found: Vec<u64> = r["photos"].as_array().unwrap().iter().map(|p| p["id"].as_u64().unwrap()).collect();
    assert_eq!(found, [red, photo_named(&s, "crimson").0], "{r}");
    assert_eq!(s.visible_cloned().iter().map(|i| i.0).collect::<Vec<_>>(), found, "the view shows them, best first");

    // kept on the device: nothing is asked of the server
    s.vision.local_only = true;
    assert!(s.execute("library.findSimilar", &json!({"id": red, "by": "content"})).is_err());
    s.vision.local_only = false;
    // the server is gone: what the photos show can't be told
    drop(f);
    let e = s.execute("library.findSimilar", &json!({"id": red, "by": "content"})).unwrap_err().to_string();
    assert!(e.contains("server"), "{e}");
}

#[test]
fn a_desktop_sends_the_server_the_vectors_it_computed() {
    // the server has no model: it can only be given vectors
    let f = fixture("share", None);
    let mut s = device(&f, "desktop", Some(Arc::new(Padded)));
    let r = s.execute("vision.index", &json!({"wait": true})).unwrap();
    assert_eq!((r["done"].clone(), r["failed"].clone()), (json!(4), json!(0)), "{r}");
    s.vision_probe_server();
    sync(&mut s);

    // nothing leaves the device unless the user asked
    assert!(!s.vision.share_with_server);
    s.vision_poll();
    sync(&mut s);
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 0, "not sent by itself");

    // `vision.share` sends them
    let r = s.execute("vision.share", &json!({"wait": true})).unwrap();
    assert_eq!((r["running"].clone(), r["sent"].clone(), r["error"].clone()), (json!(false), json!(4), Value::Null), "{r}");
    let (_, st) = get(&f.ann, "/api/search/status");
    assert_eq!((st["indexed"].clone(), st["installed"].clone()), (json!(4), json!(false)), "{st}");
    // and only what the server lacks
    let r = s.execute("vision.share", &json!({"wait": true})).unwrap();
    assert_eq!(r["sent"], 0, "{r}");

    // a device whose model isn't the server's is refused before anything is sent
    let mut s3 = device(&f, "desktop-3", Some(Arc::new(FakeEmbedder)));
    s3.execute("vision.index", &json!({"wait": true})).unwrap();
    let r = s3.execute("vision.share", &json!({"wait": true})).unwrap();
    assert_eq!((r["running"].clone(), r["sent"].clone()), (json!(false), json!(0)), "{r}");
    assert!(r["error"].as_str().unwrap().contains("nothing was sent"), "{r}");
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 4);

    // no photos indexed: nothing to send
    let mut s4 = device(&f, "desktop-4", Some(Arc::new(Padded)));
    assert!(s4.execute("vision.share", &json!({"wait": true})).is_err());
}

/// An embedder that counts the photos it was given.
struct CountedEmbedder(Arc<std::sync::atomic::AtomicUsize>);

impl Embedder for CountedEmbedder {
    fn model_id(&self) -> &str {
        Padded.model_id()
    }
    fn dim(&self) -> usize {
        SIGLIP_DIM
    }
    fn encode_text(&self, t: &str) -> Result<Vec<f32>, VisionError> {
        Padded.encode_text(t)
    }
    fn encode_images(&self, i: &[&lightcraft_raster::Rgba8]) -> Result<Vec<Vec<f32>>, VisionError> {
        self.0.fetch_add(i.len(), std::sync::atomic::Ordering::SeqCst);
        Padded.encode_images(i)
    }
}

/// A device forgets what its own model found and indexes again, and can ask the server to forget this user's too.
#[test]
fn a_device_processes_its_photos_again_and_can_have_the_server_forget() {
    let f = fixture("reprocess-device", None);
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut s = device(&f, "reprocess-dev", Some(Arc::new(CountedEmbedder(seen.clone()))));
    s.execute("vision.index", &json!({"wait": true})).unwrap();
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 4);
    s.vision_probe_server();
    s.execute("vision.share", &json!({"wait": true})).unwrap();
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 4);

    assert!(s.execute("vision.reprocess", &json!({"part": "nonsense"})).is_err());
    let r = s.execute("vision.reprocess", &json!({"part": "search", "scope": "device"})).unwrap();
    assert_eq!((&r["device"], &r["server"], &r["indexing"]), (&json!(true), &json!(false), &json!(true)), "{r}");
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 8, "every photo was embedded again");
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 4, "the server's was left alone");

    // the server's forgets too (nothing of its own to do it with here: it stays empty)
    let r = s.execute("vision.reprocess", &json!({"part": "search", "scope": "server"})).unwrap();
    assert_eq!(r["server"], true, "{r}");
    sync(&mut s);
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 0);
}

#[test]
fn a_device_that_turned_sharing_on_sends_by_itself_and_remembers_the_choice() {
    let f = fixture("auto-share", None);
    let dir = temp("auto-share-device").join("device");
    let mut s = device_in(&f, &dir, Some(Arc::new(Padded)));
    s.execute("vision.setShare", &json!({"on": true})).unwrap();
    s.execute("vision.index", &json!({"wait": true})).unwrap();
    s.vision_probe_server();
    sync(&mut s);
    // the frame loop's upkeep notices the new vectors and queues the send; the sync round runs it
    s.vision_poll();
    sync(&mut s);
    assert!(!s.vision.sharing(), "{:?}", s.vision.share_error());
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 4, "sent without being asked each time");
    assert_eq!(s.execute("vision.model.status", &json!({})).unwrap()["share"]["enabled"], true);

    // the choice is saved with the library
    s.close_library().unwrap();
    drop(s);
    let mut again = Session::new().with_fs();
    again.open_library(&dir, false).unwrap();
    assert!(again.vision.share_with_server);
    again.execute("vision.setShare", &json!({"on": false})).unwrap();
    assert!(!again.vision.share_with_server);
}

// ---------------------------------------------------------------- the text printed in photos

/// Wait until the text of `want` of `ann`'s photos has been read (or sent).
fn read(f: &Fixture, want: u64) -> Value {
    for _ in 0..1200 {
        f.server.index_for_search();
        let (_, s) = get(&f.ann, "/api/search/status");
        if s["text"]["indexed"].as_u64() == Some(want) {
            return s;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("text not read: {:?}", get(&f.ann, "/api/search/status"));
}

fn scores(r: &Value) -> Vec<f64> {
    r["scores"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect()
}

/// The stand-in reader under the real reader's name: a server without a reader of its own expects
/// that engine.
struct Ocrish;

impl TextReader for Ocrish {
    fn engine(&self) -> &str {
        lightcraft_vision::ocr::ENGINE
    }
    fn text(&self, img: &lightcraft_raster::Rgba8) -> Result<String, VisionError> {
        FakeReader.text(img)
    }
}

#[test]
fn words_printed_in_photos_are_read_and_found_first() {
    let f = fixture_with("words", Some(Arc::new(FakeEmbedder)), Some(Arc::new(FakeReader)));
    let s = read(&f, 4);
    indexed(&f, 4);
    assert_eq!((s["text"]["installed"].clone(), s["text"]["engine"].as_str()), (json!(true), Some("fake-reader")), "{s}");
    let ids = ids_by_name(&f);

    // "stop" is printed on the red photo only: it is first, as a text match
    let (status, r) = get(&f.ann, "/api/search?q=stop");
    assert_eq!(status, 200, "{r}");
    let (found, sc) = (ranked(&r), scores(&r));
    assert_eq!(found[0], ids["red"], "{r}");
    assert!(sc[0] >= 2.0 && sc[1..].iter().all(|s| *s < 2.0), "only the first is a text match: {sc:?}");
    assert_eq!(found.len(), 4, "the others follow, by how they look");

    // case, and one slip in a long word
    let (_, r) = get(&f.ann, "/api/search?q=HARBOR%20hotel");
    assert_eq!(ranked(&r)[0], ids["blue"], "{r}");
    // the word and the colour agree: nothing is listed twice
    let (_, r) = get(&f.ann, "/api/search?q=stop%20red");
    let found = ranked(&r);
    assert_eq!(found.len(), 4, "{r}");
    assert_eq!(found.iter().collect::<std::collections::BTreeSet<_>>().len(), 4);

    // words nobody printed: only look-alikes
    let (_, r) = get(&f.ann, "/api/search?q=xylophone");
    assert!(scores(&r).iter().all(|s| *s < 2.0), "{r}");
    // the text is on disk, filed by the user and the reader
    assert!(f.data.join("users/ann/search/text-fake-reader.bin").is_file());
}

#[test]
fn a_server_that_only_reads_text_still_answers() {
    let f = fixture_with("text-only", None, Some(Arc::new(FakeReader)));
    let s = read(&f, 4);
    assert_eq!((s["installed"].clone(), s["text"]["installed"].clone()), (json!(false), json!(true)), "{s}");
    let ids = ids_by_name(&f);
    let (status, r) = get(&f.ann, "/api/search?q=stop");
    assert_eq!((status, ranked(&r)), (200, vec![ids["red"]]), "{r}");
    // no words found and nothing that could look like it: an empty answer, not an error
    let (status, r) = get(&f.ann, "/api/search?q=xylophone");
    assert_eq!((status, r["ids"].clone()), (200, json!([])), "{r}");
}

#[test]
fn a_device_sends_the_text_it_read_and_the_server_checks_it() {
    // a server with no models at all: nothing to read with, but it keeps what a device sends
    let f = fixture("text-upload", None);
    let (_, snap) = get(&f.ann, "/api/snapshot");
    let hashes: HashMap<String, String> = snap["catalog"]["photos"]
        .as_object()
        .unwrap()
        .values()
        .map(|p| (p["file_name"].as_str().unwrap().trim_end_matches(".png").to_string(), p["content_hash"].as_str().unwrap().to_string()))
        .collect();
    let ids = ids_by_name(&f);
    let engine = lightcraft_vision::ocr::ENGINE;
    let (_, s) = get(&f.ann, "/api/search/status");
    assert_eq!((s["text"]["installed"].clone(), s["text"]["indexed"].clone()), (json!(false), json!(0)), "{s}");
    assert!(!f.data.join("users/ann/search").join(format!("text-{engine}.bin")).exists(), "asking creates nothing");
    let (status, k) = get(&f.ann, "/api/index/text/keys");
    assert_eq!((status, k["engine"].as_str(), k["keys"].clone()), (200, Some(engine), json!([])), "{k}");

    let mut device = TextIndex::in_memory(engine).unwrap();
    device.insert(Key::from_hex(&hashes["grey"]).unwrap(), "Pharmacy open late").unwrap();
    device.insert(Key::of("not-in-the-library"), "secret").unwrap();
    let good = device.export(|_| false, 100);
    let (status, r) = post(&f.ann, "/api/index/text", &good);
    assert_eq!((status, r["added"].clone(), r["skipped"].clone()), (200, json!(1), json!(1)), "{r}");
    let (_, k) = get(&f.ann, "/api/index/text/keys");
    assert_eq!(k["keys"].as_array().unwrap().len(), 1, "{k}");
    // the server finds it by the words, with no model of its own
    let (status, r) = get(&f.ann, "/api/search?q=PHARMACY");
    assert_eq!((status, ranked(&r)), (200, vec![ids["grey"]]), "{r}");
    // sending again changes nothing
    let (_, r) = post(&f.ann, "/api/index/text", &good);
    assert_eq!((r["added"].clone(), r["skipped"].clone()), (json!(0), json!(2)), "{r}");

    // refused whole: another reader's, cut short, damaged, empty
    let mut other = TextIndex::in_memory("other-reader").unwrap();
    other.insert(Key::of("x"), "text").unwrap();
    let up = |bytes: &[u8]| post(&f.ann, "/api/index/text", bytes).0;
    assert_eq!(up(&other.export(|_| false, 10)), 409, "another reader");
    assert_eq!(up(&good[..good.len() - 3]), 422, "truncated");
    assert_eq!(up(b"not an index"), 422);
    assert_eq!(up(b""), 422);
    assert_eq!(get(&f.ann, "/api/search/status").1["text"]["indexed"], 1);
    // and nobody else sees it
    let bob = login(&f.server, "bob", "battery staple");
    // (bob has no text and the server no models: nothing to answer with)
    let (status, r) = get(&bob, "/api/search?q=pharmacy");
    assert!(status == 503 && r["ids"].is_null(), "{status} {r}");
    assert_eq!(get(&bob, "/api/index/text/keys").1["keys"], json!([]));
}

#[test]
fn a_desktop_sends_the_server_the_text_it_read() {
    let f = fixture("text-share", None);
    let mut s = device(&f, "text-desktop", None);
    s.vision.set_text_reader(Arc::new(Ocrish));
    s.vision.text_edge = 192;
    // text search is off until it is turned on; nothing to send before it has been read
    s.execute("vision.setText", &json!({"on": true})).unwrap();
    assert!(s.execute("vision.share", &json!({"wait": true})).is_err(), "nothing read yet");
    let r = s.execute("vision.index", &json!({"wait": true})).unwrap();
    assert_eq!((r["done"].clone(), r["total"].clone(), r["failed"].clone(), r["error"].clone()), (json!(8), json!(8), json!(0), Value::Null), "{r}");
    s.vision_probe_server();
    sync(&mut s);

    let r = s.execute("vision.share", &json!({"wait": true})).unwrap();
    assert_eq!((r["running"].clone(), r["sent"].clone(), r["error"].clone()), (json!(false), json!(4), Value::Null), "{r}");
    let (_, st) = get(&f.ann, "/api/search/status");
    assert_eq!(st["text"]["indexed"], 4, "{st}");
    // and only what the server lacks
    let r = s.execute("vision.share", &json!({"wait": true})).unwrap();
    assert_eq!(r["sent"], 0, "{r}");

    // another device finds the photo by its words through the server, with no reader of its own
    let mut thin = device(&f, "text-thin", None);
    thin.vision_probe_server();
    sync(&mut thin);
    assert!(thin.vision.server_ready(), "a server that has text can search: {:?}", thin.vision.server_status());
    let r = thin.execute("library.search", &json!({"q": "stop", "wait": true})).unwrap();
    assert_eq!(r["source"], "server", "{r}");
    assert_eq!(r["photos"][0]["id"].as_u64(), Some(photo_named(&thin, "red").0), "{r}");
    assert_eq!(r["photos"][0]["text"], true, "{r}");

    // a reader the server doesn't use is refused before anything is sent
    let mut odd = device(&f, "text-odd", None);
    odd.vision.set_text_reader(Arc::new(FakeReader));
    odd.vision.text_edge = 192;
    odd.execute("vision.setText", &json!({"on": true})).unwrap();
    odd.execute("vision.index", &json!({"wait": true})).unwrap();
    let r = odd.execute("vision.share", &json!({"wait": true})).unwrap();
    assert!(r["error"].as_str().is_some_and(|e| e.contains("nothing was sent")), "{r}");
}

// ---------------------------------------------------------------- the people in photos

/// Wait until the server has looked at `want` of `ann`'s photos for faces.
fn looked(f: &Fixture, want: u64) -> Value {
    for _ in 0..1200 {
        f.server.index_for_search();
        let (_, s) = get(&f.ann, "/api/people/status");
        if s["photos"].as_u64() == Some(want) {
            return s;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("faces not found: {:?}", get(&f.ann, "/api/people/status"));
}

fn delete(w: &Who, path: &str) -> (u16, Value) {
    let mut r = agent().delete(format!("{}{path}", w.url)).header("Authorization", format!("Bearer {}", w.token)).call().unwrap();
    let status = r.status().as_u16();
    (status, json_body(&mut r))
}

fn fixture_full(
    tag: &str,
    model: Option<Arc<dyn Embedder>>,
    reader: Option<Arc<dyn TextReader>>,
    finder: Option<Arc<dyn lightcraft_vision::FaceEngine>>,
) -> Fixture {
    let root = temp(tag);
    let nas = root.join("nas");
    for (name, rgb) in [("red", [220, 20, 20]), ("green", [20, 200, 40]), ("blue", [20, 40, 220]), ("grey", [128, 128, 128])] {
        write_flat(&nas.join(format!("{name}.png")), rgb);
    }
    let data = root.join("data");
    accounts::set_user(&data, "ann", "correct horse", false).unwrap();
    accounts::set_user(&data, "bob", "battery staple", false).unwrap();
    accounts::add_folder(&data, "ann", &nas.to_string_lossy(), Some("Photos")).unwrap();
    let mut cfg = Config::new(&data, "127.0.0.1:0");
    cfg.scan_interval = None;
    cfg.preview_threads = Some(1);
    cfg.embedder = model;
    cfg.text_reader = reader;
    cfg.face_finder = finder;
    cfg.vision_dir = Some(data.join("no-model-here"));
    let server = Server::start(cfg).unwrap();
    let ann = login(&server, "ann", "correct horse");
    let f = Fixture { server, ann, data, nas };
    wait_scan(&f);
    f
}

/// The stand-in finder under the real models' name (a server without a finder of its own expects it).
struct Yunetish;

impl lightcraft_vision::FaceEngine for Yunetish {
    fn engine(&self) -> &str {
        lightcraft_vision::faces::ENGINE
    }
    fn faces(&self, img: &lightcraft_raster::Rgba8) -> Result<Vec<lightcraft_vision::faces::FaceFound>, VisionError> {
        lightcraft_vision::fake::FakeFaces.faces(img)
    }
}

#[test]
fn faces_are_found_only_for_a_user_an_admin_turned_them_on() {
    let f = fixture_full("faces-flag", None, None, Some(Arc::new(lightcraft_vision::fake::FakeFaces)));
    let (status, s) = get(&f.ann, "/api/people/status");
    assert_eq!((status, s["enabled"].clone(), s["installed"].clone(), s["photos"].clone()), (200, json!(false), json!(true), json!(0)), "{s}");
    // off: nothing is looked at, nothing is served, and the user can still delete
    f.server.index_for_search();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(get(&f.ann, "/api/people/status").1["photos"], 0, "no faces were looked for");
    for path in ["/api/people/clusters", "/api/index/faces/keys"] {
        let (status, r) = get(&f.ann, path);
        assert_eq!(status, 403, "{path}: {r}");
        assert!(r["error"].as_str().unwrap().contains("user faces"), "{r}");
    }
    assert_eq!(post(&f.ann, "/api/index/faces", b"x").0, 403);
    assert_eq!(delete(&f.ann, "/api/index/faces").0, 200);
    // the search status says it too (that is what devices ask)
    assert_eq!(get(&f.ann, "/api/search/status").1["faces"]["enabled"], false);

    // an admin turns it on for ann only
    accounts::set_faces(&f.data, "ann", true).unwrap();
    let s = looked(&f, 4);
    assert_eq!((s["enabled"].clone(), s["engine"].as_str()), (json!(true), Some("fake-faces")), "{s}");
    assert_eq!(get(&f.ann, "/api/search/status").1["faces"]["enabled"], true);
    let (status, c) = get(&f.ann, "/api/people/clusters");
    assert_eq!(status, 200, "{c}");
    let clusters = c["clusters"].as_array().unwrap();
    let members: usize = clusters.iter().map(|c| c["members"].as_array().unwrap().len()).sum();
    assert_eq!((members as u64, c["faces"].as_u64()), (c["faces"].as_u64().unwrap(), Some(8)), "two faces in each of four photos: {c}");
    assert_eq!(clusters.len(), 3, "red, green, and blue with grey: {c}");
    let m = &clusters[0]["members"][0];
    assert!(m[0].as_u64().is_some() && m[5].as_f64().unwrap() > m[3].as_f64().unwrap(), "photo, face, box, score: {m}");
    assert_eq!(get(&f.ann, "/api/index/faces/keys").1["keys"].as_array().unwrap().len(), 4);
    assert!(f.data.join("users/ann/search/faces-fake-faces.bin").is_file());

    // bob's is off, and his own
    let bob = login(&f.server, "bob", "battery staple");
    assert_eq!(get(&bob, "/api/people/clusters").0, 403);
    assert_eq!(get(&bob, "/api/people/status").1["photos"], 0);

    // forgetting empties it (the flag is off first, or the sweep would look again)
    accounts::set_faces(&f.data, "ann", false).unwrap();
    let (status, r) = delete(&f.ann, "/api/index/faces");
    assert_eq!((status, r["photos"].clone()), (200, json!(4)), "{r}");
    f.server.index_for_search();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(get(&f.ann, "/api/people/status").1["photos"], 0);
}

#[test]
fn a_device_sends_the_faces_it_found_and_the_server_checks_them() {
    // a server with no face models: it keeps what a device sends (for a user it may find people for)
    let f = fixture_full("faces-upload", None, None, None);
    accounts::set_faces(&f.data, "ann", true).unwrap();
    let mut s = device(&f, "faces-desktop", None);
    s.vision.set_face_finder(Arc::new(Yunetish));
    s.vision.text_edge = 192;
    s.execute("vision.setFaces", &json!({"on": true})).unwrap();
    assert!(s.execute("vision.share", &json!({"wait": true})).is_err(), "nothing found yet");
    let r = s.execute("vision.index", &json!({"wait": true})).unwrap();
    assert_eq!((r["done"].clone(), r["total"].clone(), r["failed"].clone(), r["error"].clone()), (json!(8), json!(8), json!(0), Value::Null), "{r}");
    s.vision_probe_server();
    sync(&mut s);
    assert!(s.vision.server_faces(), "the server says it finds people for this user: {:?}", s.vision.server_status());

    let r = s.execute("vision.share", &json!({"wait": true})).unwrap();
    assert_eq!((r["running"].clone(), r["sent"].clone(), r["error"].clone()), (json!(false), json!(4), Value::Null), "{r}");
    assert_eq!(get(&f.ann, "/api/people/status").1["photos"], 4);
    // and only what the server lacks
    assert_eq!(s.execute("vision.share", &json!({"wait": true})).unwrap()["sent"], 0);

    // refused whole: other models, cut short, damaged, empty
    use lightcraft_vision::faces::index::FaceIndex;
    let mut other = FaceIndex::in_memory();
    other.insert_photo(Key::of("x"), &[]).unwrap();
    let good = {
        let mut ix = FaceIndex::in_memory();
        let e: Vec<f32> = (0..128).map(|i| if i == 0 { 1.0 } else { 0.0 }).collect();
        ix.insert_photo(Key::of("y"), &[lightcraft_vision::faces::FaceFound { rect: [0.1, 0.1, 0.5, 0.5], score: 0.9, embedding: e }]).unwrap();
        ix.export(|_| false, 10)
    };
    let up = |bytes: &[u8]| post(&f.ann, "/api/index/faces", bytes).0;
    assert_eq!(up(&good[..good.len() - 3]), 422, "truncated");
    assert_eq!(up(b"not an index"), 422);
    assert_eq!(up(b""), 422);
    let mut wrong = good.clone();
    wrong[16] = b'Z';
    assert_eq!(up(&wrong), 409, "another pair of models");
    // a photo that is not in the library is skipped, never kept
    let (_, r) = post(&f.ann, "/api/index/faces", &good);
    assert_eq!((r["added"].clone(), r["skipped"].clone()), (json!(0), json!(1)), "{r}");
    assert_eq!(get(&f.ann, "/api/people/status").1["photos"], 4);
}

#[test]
fn a_thin_client_lists_and_names_the_servers_people_and_can_make_it_forget() {
    let f = fixture_full("faces-thin", None, None, Some(Arc::new(lightcraft_vision::fake::FakeFaces)));
    accounts::set_faces(&f.data, "ann", true).unwrap();
    looked(&f, 4);

    // a device with no face models of its own (the web build, iOS)
    let mut s = device(&f, "faces-thin-device", None);
    s.vision_probe_server();
    sync(&mut s);
    assert!(s.vision.server_faces());
    let r = s.execute("people.list", &json!({"wait": true})).unwrap();
    assert_eq!(r["source"], "server", "{r}");
    let people = r["people"].as_array().unwrap();
    assert_eq!(people.len(), 3, "{r}");
    assert!(people.iter().all(|p| p["name"].is_null() && p["faces"].as_u64().unwrap() >= 2));
    // the faces are of photos this device has
    let ours: std::collections::HashSet<u64> = s.catalog.photos().map(|p| p.id.0).collect();
    assert!(people.iter().all(|p| ours.contains(&p["cover"]["photo"].as_u64().unwrap())));

    // naming is an ordinary catalog edit, made here
    let red = people.iter().find(|p| p["photoIds"].as_array().unwrap().iter().any(|i| i.as_u64() == Some(photo_named(&s, "red").0))).unwrap();
    let named = s.execute("people.name", &json!({"cluster": red["id"], "name": "Ada"})).unwrap();
    assert_eq!((named["faces"].clone(), named["photos"].clone()), (json!(2), json!(1)), "{named}");
    assert!(s.catalog.people().iter().any(|p| p.name == "Ada"));
    let shown = s.execute("people.show", &json!({"cluster": red["id"]})).unwrap();
    assert_eq!(shown["person"], "Ada");

    // and the name reaches the server's catalog with the next sync
    sync(&mut s);
    let (_, snap) = get(&f.ann, "/api/snapshot");
    let has_ada = snap["catalog"]["photos"].as_object().unwrap().values().any(|p| p["meta"]["regions"].to_string().contains("Ada"));
    assert!(has_ada, "the server's catalog has the region");

    // forgetting reaches the server too
    let r = s.execute("people.deleteData", &json!({"wait": true})).unwrap();
    assert_eq!(r["server"], true, "{r}");
    accounts::set_faces(&f.data, "ann", false).unwrap();
    assert_eq!(get(&f.ann, "/api/people/status").1["photos"], 0, "the server forgot");
}

/// `GET` a file: the status and the bytes.
fn get_bytes(w: &Who, path: &str) -> (u16, Vec<u8>) {
    let mut r = agent().get(format!("{}{path}", w.url)).header("Authorization", format!("Bearer {}", w.token)).call().unwrap();
    let status = r.status().as_u16();
    (status, r.body_mut().read_to_vec().unwrap_or_default())
}

#[test]
fn the_server_cuts_a_face_tile_from_its_preview_for_a_device_that_has_none() {
    let f = fixture_full("faces-tile", None, None, Some(Arc::new(lightcraft_vision::fake::FakeFaces)));
    let (_, snap) = get(&f.ann, "/api/snapshot");
    let hash_of = |name: &str| {
        snap["catalog"]["photos"].as_object().unwrap().values().find(|p| p["file_name"] == name).unwrap()["content_hash"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (red, green) = (hash_of("red.png"), hash_of("green.png"));
    // (a square around a face, as a device asks: 32 pixels across on this 64 x 48 photo)
    let square = "x0=0.1&y0=0.1&x1=0.6&y1=0.7667";
    let tile = |hash: &str, edge: usize| get_bytes(&f.ann, &format!("/api/faces/tile?hash={hash}&{square}&edge={edge}"));

    // finding people is off for ann until an admin turns it on: nothing is served
    let (status, body) = tile(&red, 32);
    assert_eq!(status, 403, "{}", String::from_utf8_lossy(&body));
    accounts::set_faces(&f.data, "ann", true).unwrap();
    looked(&f, 4);

    // a tile is a few KB of JPEG of the face, in the photo's colours, at the size asked for
    for (hash, want) in [(&red, [220.0, 20.0, 20.0]), (&green, [20.0, 200.0, 40.0])] {
        let (status, jpeg) = tile(hash, 32);
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&jpeg));
        assert!(jpeg.len() < 20_000, "{} bytes", jpeg.len());
        let img = lightcraft_preview::decode_jpeg(&jpeg).expect("a JPEG");
        assert_eq!((img.width, img.height), (32, 32));
        let mean = |c: usize| img.data.iter().map(|p| f64::from(p[c])).sum::<f64>() / img.data.len() as f64;
        for (c, want) in want.iter().enumerate() {
            assert!((mean(c) - want).abs() < 25.0, "channel {c}: {} is not near {want}", mean(c));
        }
    }
    let big = lightcraft_preview::decode_jpeg(&tile(&red, 96).1).expect("a JPEG");
    assert_eq!((big.width, big.height), (96, 96), "the size a device renders its tiles at");

    // what is refused: no sign-in, a request that is no tile, a photo the server doesn't have
    let anon = agent().get(format!("{}/api/faces/tile?hash={red}&{square}", f.ann.url)).call().unwrap();
    assert_eq!(anon.status().as_u16(), 401);
    for (what, path) in [
        ("no hash", format!("/api/faces/tile?{square}")),
        ("a hash that is none", format!("/api/faces/tile?hash=xyz&{square}")),
        ("no square", format!("/api/faces/tile?hash={red}")),
        ("a square that is not a number", format!("/api/faces/tile?hash={red}&x0=a&y0=0&x1=1&y1=1")),
        ("an empty square", format!("/api/faces/tile?hash={red}&x0=0.5&y0=0.5&x1=0.5&y1=0.9")),
        ("a square outside the photo", format!("/api/faces/tile?hash={red}&x0=2&y0=2&x1=3&y1=3")),
        ("a square that is not finite", format!("/api/faces/tile?hash={red}&x0=NaN&y0=0&x1=1&y1=1")),
    ] {
        let (status, body) = get_bytes(&f.ann, &path);
        assert_eq!(status, 400, "{what}: {}", String::from_utf8_lossy(&body));
    }
    let (status, body) = tile(&"0".repeat(32), 32);
    assert_eq!(status, 404, "{}", String::from_utf8_lossy(&body));
    // (an edge nobody renders tiles at is brought into range, not refused or trusted)
    let tiny = lightcraft_preview::decode_jpeg(&tile(&red, 1).1).expect("a JPEG");
    assert_eq!((tiny.width, tiny.height), (16, 16));
    let huge = lightcraft_preview::decode_jpeg(&tile(&red, 100_000).1).expect("a JPEG");
    assert_eq!((huge.width, huge.height), (512, 512));

    // bob has nothing: finding people is off for him, and this is his library, not ann's
    let bob = login(&f.server, "bob", "battery staple");
    assert_eq!(get_bytes(&bob, &format!("/api/faces/tile?hash={red}&{square}")).0, 403);
}

#[test]
fn a_device_with_no_preview_gets_a_synced_photos_face_tile_from_the_server() {
    let f = fixture_full("faces-tile-device", None, None, Some(Arc::new(lightcraft_vision::fake::FakeFaces)));
    accounts::set_faces(&f.data, "ann", true).unwrap();
    looked(&f, 4);
    let mut s = device(&f, "faces-tile-device-dir", None);
    s.vision_probe_server();
    sync(&mut s);
    assert!(s.vision.server_faces(), "the server finds people for this user");
    let (red, green) = (photo_named(&s, "red"), photo_named(&s, "green"));
    let face = lightcraft_geom::Rect { x0: 0.1, y0: 0.2, x1: 0.45, y1: 0.8 };

    // none of its previews is here, so the server cuts the tile: the job carries the request, and the picture is the face's
    let job = s.face_job(red, face, 48).unwrap();
    let ask = job.server_tile.clone().expect("the server is asked for this tile");
    assert!(ask.url.contains("/api/faces/tile?hash=") && ask.url.contains("edge=48"), "{}", ask.url);
    // (asked for directly too: the job falls back to rendering the preview itself, which is red as well)
    let sent = ask.fetch().expect("the server answers with the tile");
    assert_eq!((sent.width, sent.height), (48, 48));
    let img = job.run().rendered.expect("a tile").image;
    assert_eq!((img.width, img.height), (48, 48));
    let centre = img.data[24 * 48 + 24];
    assert!(centre[0] > 180 && centre[1] < 70 && centre[2] < 70, "red.png's face: {centre:?}");

    // an edited photo's tile is its own render, not the server's neutral one
    s.execute("library.select", &json!({"ids": [green.0]})).unwrap();
    s.execute("develop.set", &json!({"control": "light.exposure", "value": 1.0})).unwrap();
    assert!(s.face_job(green, face, 48).unwrap().server_tile.is_none());
    assert!(s.face_job(red, face, 48).unwrap().server_tile.is_some(), "the others still come from the server");

    // finding people off for the user: the server refuses, and the tile is rendered the way it always was
    accounts::set_faces(&f.data, "ann", false).unwrap();
    let ask = s.face_job(red, face, 64).unwrap().server_tile.expect("(this device has not heard of the change yet)");
    assert!(ask.fetch().is_none(), "refused: no tile, the job's own source renders it");
    assert!(s.face_job(red, face, 64).unwrap().server_tile.is_none(), "not asked for again for a while: the photo's preview is asked for instead");
}

fn admin_login(server: &Server, user: &str, password: &str) -> Who {
    let url = format!("http://{}", server.addr());
    let body = json!({"user": user, "password": password}).to_string();
    let mut r = agent().post(format!("{url}/api/admin/login")).header("Content-Type", "application/json").send(body.as_bytes()).unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let token = json_body(&mut r)["token"].as_str().unwrap().to_string();
    Who { url, token }
}

fn put(w: &Who, path: &str, body: Value) -> (u16, Value) {
    let mut r =
        agent().put(format!("{}{path}", w.url)).header("Authorization", format!("Bearer {}", w.token)).send(body.to_string().as_bytes()).unwrap();
    let status = r.status().as_u16();
    (status, json_body(&mut r))
}

/// The colour stand-in, except that a batch with a red photo in it fails: one photo the model
/// can't take.
struct NoRed;

impl Embedder for NoRed {
    fn model_id(&self) -> &str {
        FAKE_ID
    }
    fn dim(&self) -> usize {
        FAKE_DIM
    }
    fn encode_text(&self, t: &str) -> Result<Vec<f32>, VisionError> {
        FakeEmbedder.encode_text(t)
    }
    fn encode_images(&self, imgs: &[&lightcraft_raster::Rgba8]) -> Result<Vec<Vec<f32>>, VisionError> {
        let vectors = FakeEmbedder.encode_images(imgs)?;
        if vectors.iter().any(|v| v[0] > 0.2) {
            return Err(VisionError::Invalid("image size"));
        }
        Ok(vectors)
    }
}

#[test]
fn a_photo_the_model_cant_take_does_not_hold_up_the_others() {
    // (it used to fail its whole batch on every pass, so nothing after it was ever described)
    let f = fixture("nored", Some(Arc::new(NoRed)));
    indexed(&f, 3);
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");
    // (the worker writes the three down before it tries the red one by itself: at most a minute more, on a busy machine)
    let mut s = get(&admin, "/api/admin/search").1;
    for _ in 0..1200 {
        if s["users"][0]["work"]["search"]["failed"] == json!(1) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        s = get(&admin, "/api/admin/search").1;
    }
    let w = &s["users"][0]["work"]["search"];
    assert_eq!((&w["failed"], &w["waiting"], &w["problem"]), (&json!(1), &json!(0), &Value::Null), "{s}");
    // (the red one counts as failed only: counted as left too, the page said "1 to go" for ever)
    assert_eq!((&s["schedule"]["left"], &s["schedule"]["ready"]), (&json!(0), &json!(0)), "nothing is left to do: {s}");
    assert_eq!((&s["users"][0]["indexed"], &s["users"][0]["total"]), (&json!(3), &json!(4)), "the page counts it: {s}");
    // the devices are told it is done, not that one photo is still being worked on (HB-1024)
    let (_, a) = get(&f.ann, "/api/activity");
    assert_eq!((&a["search"]["done"], &a["search"]["total"], &a["moved"]), (&json!(3), &json!(3), &json!([])), "{a}");
}

#[test]
fn an_admin_turns_search_on_and_off_for_every_device() {
    let f = fixture("switch", Some(Arc::new(FakeEmbedder)));
    indexed(&f, 4);
    // (the colours are worked out before the descriptions, so a photo whose preview comes in between has them a turn later)
    colored(&f, 4);
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");

    // with the model in place it is on, and the page can see how far each user's photos are
    let s = get(&admin, "/api/admin/search").1;
    assert_eq!((&s["enabled"], &s["installed"], &s["active"]), (&json!(true), &json!(true), &json!(true)), "{s}");
    let (ann, bob) = (
        json!({"name": "ann", "faces": false, "total": 4, "indexed": 4, "read": null, "found": null, "checked": null, "colors": 4}),
        json!({"name": "bob", "faces": false, "total": 0, "indexed": 0, "read": null, "found": null, "checked": null, "colors": 0}),
    );
    let mut users = s["users"].clone();
    users.as_array_mut().unwrap().iter_mut().for_each(|u| drop(u.as_object_mut().unwrap().remove("work")));
    assert_eq!(users, json!([ann, bob]), "{s}");
    // and how the worker gets on: ann's four were described just now, nothing waits or failed
    let w = &s["users"][0]["work"]["search"];
    assert!(w["perMinute"].as_f64().is_some_and(|m| m > 0.0), "{s}");
    assert_eq!((&w["waiting"], &w["failed"], &w["problem"]), (&json!(0), &json!(0), &Value::Null), "{s}");
    assert_eq!((&s["schedule"]["left"], &s["schedule"]["ready"]), (&json!(0), &json!(0)), "{s}");
    assert!(s["schedule"]["lastSecs"].as_u64().is_some_and(|t| t < 60), "{s}");
    // a device's token never opens the admin routes
    assert_eq!(get(&f.ann, "/api/admin/search").0, 401);

    // off: devices are told the server can't search (they stop asking), and a search says why
    let (status, s) = put(&admin, "/api/admin/search", json!({"enabled": false}));
    assert_eq!((status, &s["active"], &s["installed"]), (200, &json!(false), &json!(true)), "{s}");
    let (_, s) = get(&f.ann, "/api/search/status");
    assert_eq!((&s["installed"], &s["enabled"]), (&json!(false), &json!(false)), "{s}");
    let (status, r) = get(&f.ann, "/api/search?q=a%20sunset");
    assert_eq!(status, 503, "{r}");
    assert!(r["error"].as_str().unwrap().contains("turned off"), "{r}");
    // (the colours of the photos need no model: a colour word is still answered)
    let (status, r) = get(&f.ann, "/api/search?q=red");
    assert_eq!(status, 200, "{r}");

    // on again: the vectors are still there, nothing is described twice
    put(&admin, "/api/admin/search", json!({"enabled": true}));
    let s = indexed(&f, 4);
    assert_eq!(s["installed"], true, "{s}");
    assert!(!ranked(&get(&f.ann, "/api/search?q=red").1).is_empty());

    // fetching the model is only after the licence was agreed to; with it in place there is nothing to fetch
    let (status, r) = post(&admin, "/api/admin/search/download", b"{}");
    assert_eq!(status, 400, "{r}");
    assert!(r["error"].as_str().unwrap().contains("acknowledged"), "{r}");
    put(&admin, "/api/admin/search", json!({"enabled": false}));
    let (status, s) = post(&admin, "/api/admin/search/download", br#"{"acknowledged": true}"#);
    assert_eq!((status, &s["enabled"], &s["download"]["running"]), (200, &json!(true), &json!(false)), "{s}");

    // a restart keeps the choice
    put(&admin, "/api/admin/search", json!({"enabled": false}));
    let Fixture { server, data, .. } = f;
    drop(server);
    let server = start(&data, Some(Arc::new(FakeEmbedder)));
    let ann = login(&server, "ann", "correct horse");
    assert_eq!(get(&ann, "/api/search/status").1["installed"], false);
    assert!(!admin_login(&server, "ann", "correct horse").token.is_empty(), "the admin can still sign in");
}

#[test]
fn an_admin_turns_text_reading_and_people_on_from_the_admin_page() {
    let f = fixture_full("switch-more", Some(Arc::new(FakeEmbedder)), Some(Arc::new(FakeReader)), Some(Arc::new(lightcraft_vision::fake::FakeFaces)));
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");

    // with the reader in place it is on; people have no switch of their own, only per user
    let s = get(&admin, "/api/admin/search").1;
    assert_eq!((&s["text"]["enabled"], &s["text"]["installed"], &s["text"]["active"]), (&json!(true), &json!(true), &json!(true)), "{s}");
    assert_eq!((&s["faces"]["installed"], &s["users"][0]["faces"]), (&json!(true), &json!(false)), "{s}");
    assert_eq!(get(&f.ann, "/api/search/status").1["text"]["installed"], true);

    // text off: devices are told the server doesn't read (and the describing switch is its own)
    let (status, s) = put(&admin, "/api/admin/search/text", json!({"enabled": false}));
    assert_eq!((status, &s["text"]["active"], &s["text"]["installed"], &s["active"]), (200, &json!(false), &json!(true), &json!(true)), "{s}");
    assert_eq!(get(&f.ann, "/api/search/status").1["text"]["installed"], false);
    put(&admin, "/api/admin/search/text", json!({"enabled": true}));
    assert_eq!(get(&f.ann, "/api/search/status").1["text"]["installed"], true);

    // the licence comes first, for each set of models
    for path in ["/api/admin/search/text/download", "/api/admin/search/faces/download"] {
        let (status, r) = post(&admin, path, b"{}");
        assert_eq!(status, 400, "{path}: {r}");
        assert!(r["error"].as_str().unwrap().contains("acknowledged"), "{r}");
        let (status, r) = post(&admin, path, br#"{"acknowledged": true}"#);
        assert_eq!((status, &r["text"]["download"]["running"]), (200, &json!(false)), "{path}: nothing to fetch, they are there: {r}");
    }

    // people: per user, and only when an admin says so
    assert_eq!(get(&f.ann, "/api/people/status").1["enabled"], false);
    let (status, s) = put(&admin, "/api/admin/users/ann/faces", json!({"enabled": true}));
    assert_eq!((status, &s["users"][0]["faces"], &s["users"][1]["faces"]), (200, &json!(true), &json!(false)), "{s}");
    looked(&f, 4);
    assert_eq!(get(&f.ann, "/api/people/status").1["enabled"], true);
    assert_eq!(get(&admin, "/api/admin/search").1["users"][0]["found"], 4);
    let bob = login(&f.server, "bob", "battery staple");
    assert_eq!(get(&bob, "/api/people/clusters").0, 403, "bob's is off, and his own");
    assert_eq!(put(&admin, "/api/admin/users/nobody/faces", json!({"enabled": true})).0, 404);
    assert_eq!(put(&admin, "/api/admin/users/..%2Fx/faces", json!({"enabled": true})).0, 400);
    assert_eq!(put(&admin, "/api/admin/users/ann/faces", json!({"enabled": false})).0, 200);
    assert_eq!(get(&f.ann, "/api/people/status").1["enabled"], false);
}

/// The server checks each photo for sensitive content and lists the flagged ones for devices that can't
/// (the stand-in classifier flags the mostly red photo).
#[test]
fn photos_that_might_be_sensitive_are_flagged_for_devices() {
    let f = fixture_classified("sensitive", None, None, Some(Arc::new(lightcraft_vision::fake::FakeClassifier)));
    // (the red photo's content hash, which the server's list names it by)
    let (_, snap) = get(&f.ann, "/api/snapshot");
    let red = snap["catalog"]["photos"].as_object().unwrap().values().find(|p| p["file_name"] == "red.png").unwrap()["content_hash"]
        .as_str()
        .unwrap()
        .to_string();
    let mut r = Value::Null;
    for _ in 0..1200 {
        f.server.index_for_search();
        r = get(&f.ann, "/api/sensitive").1;
        if r["checked"].as_u64() == Some(4) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(r["checked"].as_u64(), Some(4), "{r}");
    let keys: Vec<&str> = r["keys"].as_array().unwrap().iter().filter_map(|k| k[0].as_str()).collect();
    assert_eq!(keys, [red.as_str()], "{r}");
    let (_, s) = get(&f.ann, "/api/search/status");
    assert_eq!(s["sensitive"]["enabled"], true, "{s}");
}

/// An admin deletes a model's files from the admin page: only the files the model is made of go, what it found
/// stays, the part reads as not installed, and it can be fetched again.
#[test]
fn an_admin_deletes_a_downloaded_model_and_only_its_files() {
    let f = fixture("remove-models", None);
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");
    let s = get(&admin, "/api/admin/search").1;
    assert_eq!(s["sensitive"]["installed"], false, "{s}");

    // the model's file, a partial download of it, and a file of something else in the same folder
    let dir = std::path::PathBuf::from(s["dir"].as_str().unwrap()).join(lightcraft_engine::vision::SENSITIVE_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    for name in ["model_int8.onnx", "model_int8.onnx.part", "keep.txt"] {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
    assert_eq!(get(&admin, "/api/admin/search").1["sensitive"]["installed"], true);

    assert_eq!(delete(&admin, "/api/admin/search/models/nonsense").0, 404);
    let (status, s) = delete(&admin, "/api/admin/search/models/sensitive");
    assert_eq!((status, &s["sensitive"]["installed"]), (200, &json!(false)), "{s}");
    assert!(!dir.join("model_int8.onnx").exists() && !dir.join("model_int8.onnx.part").exists());
    assert!(dir.join("keep.txt").exists(), "the folder's other contents stay");
    // deleting again is not an error
    assert_eq!(delete(&admin, "/api/admin/search/models/sensitive").0, 200);
    // only an admin may
    assert_eq!(delete(&f.ann, "/api/admin/search/models/sensitive").0, 401);
}

/// What a part found is forgotten, for one user (by the user) or for everyone (by an admin), and the worker does
/// every photo again. The classifier counts its calls: four photos, then four more after each reset.
#[test]
fn forgetting_what_a_part_found_has_the_server_do_it_again() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let f = fixture_classified("reprocess", None, None, Some(Arc::new(Counting(calls.clone()))));
    let wait_calls = |want: usize| {
        for _ in 0..1200 {
            f.server.index_for_search();
            if calls.load(std::sync::atomic::Ordering::SeqCst) >= want {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the photos were not checked again: {} calls, wanted {want}", calls.load(std::sync::atomic::Ordering::SeqCst));
    };
    wait_calls(4);
    assert_eq!(get(&f.ann, "/api/sensitive").1["checked"].as_u64(), Some(4));

    // the user's own
    assert_eq!(delete(&f.ann, "/api/index/sensitive").0, 200);
    wait_calls(8);
    assert_eq!(get(&f.ann, "/api/sensitive").1["checked"].as_u64(), Some(4));

    // an admin's, for every user
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");
    assert_eq!(delete(&admin, "/api/admin/search/results/nonsense").0, 404);
    assert_eq!(delete(&admin, "/api/admin/search/results/sensitive").0, 200);
    wait_calls(12);
    assert_eq!(get(&f.ann, "/api/sensitive").1["checked"].as_u64(), Some(4));
    // (only an admin may)
    assert_eq!(delete(&f.ann, "/api/admin/search/results/sensitive").0, 401);
}

// ---------------------------------------------------------------- a device as the processing unit

/// A classifier that counts the photos it was asked about (the server's own work).
struct Counting(Arc<std::sync::atomic::AtomicUsize>);

impl lightcraft_vision::Classifier for Counting {
    fn engine(&self) -> &str {
        lightcraft_vision::fake::FAKE_CLASSIFIER_ID
    }
    fn score(&self, img: &lightcraft_raster::Rgba8) -> Result<f32, VisionError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        lightcraft_vision::fake::FakeClassifier.score(img)
    }
}

/// A server with no search or text model, a sensitive-content classifier that counts its calls, and `ann`'s
/// faces on, whose `ann` had already moved `moved` off it before it started.
fn helper_fixture(tag: &str, moved: &[&str]) -> (Fixture, Arc<std::sync::atomic::AtomicUsize>) {
    let root = temp(tag);
    let nas = root.join("nas");
    for (name, rgb) in [("red", [220, 20, 20]), ("green", [20, 200, 40]), ("blue", [20, 40, 220]), ("grey", [128, 128, 128])] {
        write_flat(&nas.join(format!("{name}.png")), rgb);
    }
    let data = root.join("data");
    accounts::set_user(&data, "ann", "correct horse", false).unwrap();
    accounts::set_faces(&data, "ann", true).unwrap();
    accounts::add_folder(&data, "ann", &nas.to_string_lossy(), Some("Photos")).unwrap();
    let mine = accounts::user_dir(&data, "ann");
    std::fs::create_dir_all(&mine).unwrap();
    std::fs::write(mine.join("offload.json"), json!({"moved": moved}).to_string()).unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut cfg = Config::new(&data, "127.0.0.1:0");
    cfg.scan_interval = None;
    cfg.preview_threads = Some(1);
    cfg.classifier = Some(Arc::new(Counting(calls.clone())));
    cfg.vision_dir = Some(data.join("no-model-here"));
    let server = Server::start(cfg).unwrap();
    let ann = login(&server, "ann", "correct horse");
    let f = Fixture { server, ann, data, nas };
    wait_scan(&f);
    (f, calls)
}

fn claim(w: &Who, parts: Value, max: u64) -> (u16, Value) {
    post(w, "/api/work/claim", json!({"parts": parts, "max": max}).to_string().as_bytes())
}

fn keys_of(r: &Value) -> Vec<String> {
    r["items"].as_array().unwrap().iter().map(|i| i["key"].as_str().unwrap().to_string()).collect()
}

#[test]
fn photos_are_handed_out_once_and_only_for_what_the_server_keeps() {
    let (f, calls) = helper_fixture("work-claim", &["sensitive"]);
    let fake = lightcraft_vision::fake::FAKE_CLASSIFIER_ID;
    assert_eq!(post(&Who { url: f.ann.url.clone(), token: "nope".into() }, "/api/work/claim", b"{}").0, 401);

    // two photos, then the other two, then none: a photo is with one device at a time
    let (status, first) = claim(&f.ann, json!({"sensitive": fake}), 2);
    assert_eq!(status, 200, "{first}");
    let a = keys_of(&first);
    assert_eq!(a.len(), 2, "{first}");
    let item = &first["items"][0];
    assert_eq!((item["part"].as_str(), item["kind"].as_str()), (Some("sensitive"), Some("smart")), "{item}");
    assert!(item["photo"]["content_hash"].is_string(), "the device gets what it needs to render: {item}");
    let (_, second) = claim(&f.ann, json!({"sensitive": fake}), 10);
    let b = keys_of(&second);
    assert_eq!(b.len(), 2, "{second}");
    assert!(a.iter().all(|k| !b.contains(k)), "handed out twice: {a:?} {b:?}");
    assert!(keys_of(&claim(&f.ann, json!({"sensitive": fake}), 10).1).is_empty());

    // one is given back, one can't be done by that device: only the first is offered again
    let release = json!({"items": [{"part": "sensitive", "key": a[0]}, {"part": "sensitive", "key": a[1], "failed": true}]});
    assert_eq!(post(&f.ann, "/api/work/release", release.to_string().as_bytes()).0, 200);
    assert_eq!(keys_of(&claim(&f.ann, json!({"sensitive": fake}), 10).1), [a[0].clone()]);

    // the engine must be the server's, faces need the admin's yes, and a part that is off says so
    let (_, r) = claim(&f.ann, json!({"sensitive": "another-model", "faces": lightcraft_vision::faces::ENGINE}), 4);
    assert!(r["refused"]["sensitive"].as_str().unwrap().contains(fake), "{r}");
    assert!(r["items"].as_array().unwrap().iter().all(|i| i["part"] == "faces"), "{r}");
    accounts::set_faces(&f.data, "ann", false).unwrap();
    let (_, r) = claim(&f.ann, json!({"faces": lightcraft_vision::faces::ENGINE}), 4);
    assert!(r["refused"]["faces"].as_str().unwrap().contains("off for this user"), "{r}");

    // an admin who paused a part paused it for the devices that do it too
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");
    let off = json!({"paused": true, "from": null, "to": null});
    assert_eq!(put(&admin, "/api/admin/search/schedule/sensitive", off).0, 200);
    let (_, r) = claim(&f.ann, json!({"sensitive": fake}), 4);
    assert!(r["refused"]["sensitive"].as_str().unwrap().contains("paused"), "{r}");
    assert!(keys_of(&r).is_empty(), "{r}");
    let on = json!({"paused": false, "from": null, "to": null});
    assert_eq!(put(&admin, "/api/admin/search/schedule/sensitive", on).0, 200);
    assert!(claim(&f.ann, json!({"sensitive": fake}), 4).1["refused"]["sensitive"].is_null());
    // (and the admin page says a device does it, and when it last asked)
    let s = get(&admin, "/api/admin/search").1;
    assert!(s["users"][0]["work"]["sensitive"]["device"]["seenSecs"].is_u64(), "{s}");

    // what a user moved is theirs to change, and only parts are accepted
    let (_, s) = get(&f.ann, "/api/work/settings");
    assert_eq!(s["moved"], json!(["sensitive"]), "{s}");
    assert_eq!(put(&f.ann, "/api/work/settings", json!({"add": ["text"], "remove": ["sensitive"]})).1["moved"], json!(["text"]));
    assert_eq!(put(&f.ann, "/api/work/settings", json!({"moved": ["video"]})).0, 400);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "the server did none of it itself");
}

#[test]
fn start_now_takes_a_part_back_from_idle_devices_and_tells_them() {
    let (f, _) = helper_fixture("work-take-back", &["sensitive"]);
    let fake = lightcraft_vision::fake::FAKE_CLASSIFIER_ID;
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");

    // no device of ann's has come since the server started: Start now is the server's, and ann's setting follows
    assert_eq!(post(&admin, "/api/admin/search/first/sensitive", b"{}").0, 200);
    let (_, s) = get(&f.ann, "/api/work/settings");
    assert_eq!((&s["moved"], &s["takenBack"]), (&json!([]), &json!(["sensitive"])), "{s}");
    // (the device that asks next is told, and handed nothing)
    let (_, r) = claim(&f.ann, json!({"sensitive": fake}), 4);
    assert_eq!(r["takenBack"], json!(["sensitive"]), "{r}");
    assert!(keys_of(&r).is_empty() && r["refused"]["sensitive"].as_str().unwrap().contains("took it back"), "{r}");
    // a device starting on its own does not undo it; the person choosing the part does
    assert_eq!(put(&f.ann, "/api/work/settings", json!({"add": ["sensitive"]})).1["moved"], json!([]));
    let (_, s) = put(&f.ann, "/api/work/settings", json!({"add": ["sensitive"], "chosen": true}));
    assert_eq!((&s["moved"], &s["takenBack"]), (&json!(["sensitive"]), &json!([])), "{s}");
    assert!(claim(&f.ann, json!({"sensitive": fake}), 4).1["takenBack"].as_array().unwrap().is_empty());

    // a device that is claiming keeps its part
    assert_eq!(post(&admin, "/api/admin/search/first/sensitive", b"{}").0, 200);
    assert_eq!(get(&f.ann, "/api/work/settings").1["moved"], json!(["sensitive"]));
}

#[test]
fn a_device_follows_the_server_taking_its_work_back() {
    let (f, _) = helper_fixture("work-device-follows", &[]);
    let mut s = device(&f, "helper-follows", Some(Arc::new(Padded)));
    s.vision.set_classifier(Arc::new(lightcraft_vision::fake::FakeClassifier));
    s.execute("vision.setHelper", &json!({"parts": ["sensitive"]})).unwrap();
    for _ in 0..600 {
        s.vision_poll();
        sync(&mut s);
        if s.execute("vision.helper", &json!({})).unwrap()["done"]["sensitive"] == 4 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(get(&f.ann, "/api/work/settings").1["moved"], json!(["sensitive"]));

    // the admin has the server do it: the device's own setting follows, and stays off
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");
    assert_eq!(post(&admin, "/api/admin/users/ann/search/sensitive/here", b"{}").0, 200);
    let mut parts = json!(null);
    for _ in 0..600 {
        s.vision_poll();
        sync(&mut s);
        parts = s.execute("vision.helper", &json!({})).unwrap()["parts"].clone();
        if parts == json!([]) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(parts, json!([]), "the device stopped doing it");
    assert_eq!(get(&f.ann, "/api/work/settings").1["moved"], json!([]), "and the server does it");
    // (choosing it again on the device is a choice: it is the device's again)
    s.execute("vision.setHelper", &json!({"parts": ["sensitive"]})).unwrap();
    let mut taken = json!(null);
    for _ in 0..200 {
        s.vision_poll();
        sync(&mut s);
        taken = get(&f.ann, "/api/work/settings").1["takenBack"].clone();
        if taken == json!([]) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(taken, json!([]), "the choice reached the server");
}

#[test]
fn a_device_does_the_models_work_and_the_photos_never_stay_on_it() {
    let (f, calls) = helper_fixture("work-device", &["sensitive"]);
    let mut s = device(&f, "helper", Some(Arc::new(Padded)));
    s.vision.set_text_reader(Arc::new(Ocrish));
    s.vision.set_face_finder(Arc::new(Yunetish));
    s.vision.set_classifier(Arc::new(lightcraft_vision::fake::FakeClassifier));
    // (the server's own worker has nothing to do for these: no search model, no reader, a moved classifier)
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 0);

    let r = s.execute("vision.setHelper", &json!({"parts": ["search", "text", "faces", "sensitive"]})).unwrap();
    assert_eq!(r["parts"], json!(["search", "text", "faces", "sensitive"]), "{r}");
    let scratch = std::path::PathBuf::from(r["scratch"].as_str().unwrap());
    let mut last = Value::Null;
    for _ in 0..600 {
        s.vision_poll();
        sync(&mut s);
        last = s.execute("vision.helper", &json!({})).unwrap();
        let d = &last["done"];
        if ["search", "text", "faces", "sensitive"].iter().all(|p| d[p] == 4) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(last["error"], Value::Null, "{last}");
    assert!(["search", "text", "faces", "sensitive"].iter().all(|p| last["done"][p] == 4), "{last}");
    // each part says how far it is (the server's count, plus what this device did since)
    assert!(["search", "text", "faces", "sensitive"].iter().all(|p| last["progress"][p]["done"] == 4 && last["progress"][p]["total"] == 4), "{last}");

    // the server has all four results, from a device, with its own models idle
    assert_eq!(get(&f.ann, "/api/search/status").1["indexed"], 4);
    assert_eq!(get(&f.ann, "/api/index/text/keys").1["keys"].as_array().unwrap().len(), 4);
    assert_eq!(get(&f.ann, "/api/people/status").1["photos"], 4);
    let (_, flagged) = get(&f.ann, "/api/sensitive");
    assert_eq!((flagged["checked"].clone(), flagged["keys"].as_array().unwrap().len()), (json!(4), 1), "only the red photo: {flagged}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "the server's classifier never ran");
    assert_eq!(get(&f.ann, "/api/work/settings").1["moved"], json!(["search", "text", "faces", "sensitive"]), "the server was told");
    // and every device of the user's reads from the server's activity that this work is not the server's (HB-1024)
    assert_eq!(get(&f.ann, "/api/activity").1["moved"], json!(["search", "text", "faces", "sensitive"]));

    // asking the server to do it again hands out nothing: all of it is done
    assert!(keys_of(&claim(&f.ann, json!({"sensitive": "fake-nsfw"}), 10).1).is_empty());

    // pausing it all holds the device back: the server is asked to forget what it has, and nothing is claimed
    let parts = json!(["search", "text", "faces", "sensitive"]);
    let r = s.execute("vision.setHelperPaused", &json!({"parts": parts})).unwrap();
    assert_eq!((&r["paused"], &r["state"]), (&parts, &json!("paused")), "{r}");
    let r = s.execute("vision.reprocess", &json!({"part": "sensitive", "scope": "server"})).unwrap();
    assert_eq!((&r["server"], &r["device"]), (&json!(true), &json!(false)), "{r}");
    sync(&mut s);
    std::thread::sleep(Duration::from_millis(1500));
    s.vision_poll();
    assert_eq!(get(&f.ann, "/api/sensitive").1["checked"], 0, "forgotten, and not redone while paused");
    assert_eq!(s.execute("vision.helper", &json!({})).unwrap()["running"], false);
    // resuming has the device check all four again
    s.execute("vision.setHelperPaused", &json!({"parts": []})).unwrap();
    for _ in 0..600 {
        s.vision_poll();
        if get(&f.ann, "/api/sensitive").1["checked"] == 4 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(get(&f.ann, "/api/sensitive").1["checked"], 4);
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "still not the server's classifier");

    // giving the work back stops the helper, removes its scratch folder and tells the server
    s.execute("vision.setHelper", &json!({"parts": []})).unwrap();
    for _ in 0..200 {
        s.vision_poll();
        if s.execute("vision.helper", &json!({})).unwrap()["running"] == false {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    sync(&mut s);
    assert_eq!(s.execute("vision.helper", &json!({})).unwrap()["running"], false);
    assert!(!scratch.exists(), "the previews were deleted with their folder: {}", scratch.display());
    assert_eq!(get(&f.ann, "/api/work/settings").1["moved"], json!([]));
}

/// How many files are under `dir` (the previews a user's folder keeps).
fn files_under(dir: &Path) -> usize {
    std::fs::read_dir(dir).map(|d| d.flatten().map(|e| if e.path().is_dir() { files_under(&e.path()) } else { 1 }).sum()).unwrap_or(0)
}

#[test]
fn a_device_builds_the_previews_the_server_left_to_it() {
    let (f, _) = helper_fixture("work-previews", &["previews"]);
    let blobs = accounts::user_dir(&f.data, "ann").join("blobs");
    // the server's own builders left them: the scan found four photos and built nothing
    assert_eq!((files_under(&blobs.join("smart")), files_under(&blobs.join("mini"))), (0, 0));

    // they are handed out once, as originals to fetch, and counted
    let (status, first) = claim(&f.ann, json!({"previews": "previews"}), 10);
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["items"].as_array().map(Vec::len), Some(4), "{first}");
    assert_eq!(first["items"][0]["part"], "previews");
    assert_eq!(first["items"][0]["kind"], "original");
    assert!(keys_of(&claim(&f.ann, json!({"previews": "previews"}), 10).1).is_empty(), "with a device already");
    let release: Vec<Value> = keys_of(&first).iter().map(|k| json!({"part": "previews", "key": k})).collect();
    assert_eq!(post(&f.ann, "/api/work/release", json!({"items": release}).to_string().as_bytes()).0, 200);

    // a device takes them: it fetches each original, builds both previews and puts them
    let mut s = device(&f, "work-previews-device", Some(Arc::new(Padded)));
    let r = s.execute("vision.setHelper", &json!({"parts": ["previews"]})).unwrap();
    assert_eq!(r["parts"], json!(["previews"]), "{r}");
    let scratch = std::path::PathBuf::from(r["scratch"].as_str().unwrap());
    let mut last = Value::Null;
    for _ in 0..600 {
        s.vision_poll();
        sync(&mut s);
        last = s.execute("vision.helper", &json!({})).unwrap();
        if files_under(&blobs.join("smart")) == 4 && files_under(&blobs.join("mini")) == 4 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(last["error"], Value::Null, "{last}");
    assert_eq!((files_under(&blobs.join("smart")), files_under(&blobs.join("mini"))), (4, 4), "{last}");
    assert!(last["done"]["previews"].as_u64().unwrap_or(0) > 0, "the device built them: {last}");
    // nothing is left for another device, and the originals the device fetched are gone from it
    assert!(keys_of(&claim(&f.ann, json!({"previews": "previews"}), 10).1).is_empty());
    // (the last photo's files go a moment after its previews arrive)
    for _ in 0..100 {
        if files_under(&scratch) == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(files_under(&scratch), 0, "no original or preview stays in the scratch folder");
    assert_eq!(get(&f.ann, "/api/work/settings").1["moved"], json!(["previews"]));
    // (and the admin's Previews page says a device builds them, and when it last asked)
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");
    let s = get(&admin, "/api/admin/search").1;
    assert!(s["previews"]["users"][0]["device"]["seenSecs"].is_u64(), "{s}");
}

#[test]
fn a_device_builds_the_previews_once_and_gives_the_work_back() {
    let (f, _) = helper_fixture("work-previews-once", &["previews"]);
    let blobs = accounts::user_dir(&f.data, "ann").join("blobs");
    let mut s = device(&f, "work-previews-once-device", Some(Arc::new(Padded)));
    let r = s.execute("vision.helperOnce", &json!({"part": "previews"})).unwrap();
    assert_eq!((&r["parts"], &r["once"]), (&json!(["previews"]), &json!(["previews"])), "{r}");
    assert!(s.execute("vision.helperOnce", &json!({"part": "video"})).is_err());
    // it builds them, finds nothing more to claim, and hands the work back to the server by itself
    let mut last = Value::Null;
    for _ in 0..600 {
        s.vision_poll();
        sync(&mut s);
        last = s.execute("vision.helper", &json!({})).unwrap();
        if last["parts"] == json!([]) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(last["parts"], json!([]), "given back: {last}");
    assert_eq!(last["once"], json!([]), "{last}");
    assert_eq!((files_under(&blobs.join("smart")), files_under(&blobs.join("mini"))), (4, 4), "{last}");
    assert_eq!(get(&f.ann, "/api/work/settings").1["moved"], json!([]), "the server was told");
}

#[test]
fn rebuild_all_goes_to_the_device_that_builds_the_previews() {
    // the server built them, then its user left building previews to a device
    let (f, _) = helper_fixture("rebuild-all-device", &[]);
    let blobs = accounts::user_dir(&f.data, "ann").join("blobs");
    assert_eq!((files_in(&blobs.join("smart")).len(), files_in(&blobs.join("mini")).len()), (4, 4));
    let mini_time = |b: &Path| files_in(&b.join("mini")).iter().map(|p| std::fs::metadata(p).unwrap().modified().unwrap()).max().unwrap();
    let before = mini_time(&blobs);
    assert_eq!(put(&f.ann, "/api/work/settings", json!({"moved": ["previews"]})).0, 200);
    assert!(keys_of(&claim(&f.ann, json!({"previews": "previews"}), 10).1).is_empty(), "all are there: nothing to build");

    // "Rebuild All" on the admin page: the server leaves them to the device, which is offered all four again
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");
    assert_eq!(post(&admin, "/api/admin/users/ann/previews/rebuild", b"").0, 200);
    let mut offered = Value::Null;
    for _ in 0..200 {
        offered = claim(&f.ann, json!({"previews": "previews"}), 10).1;
        // (the count of previews there runs in the background: it comes a moment later)
        if keys_of(&offered).len() == 4 && !offered["progress"]["previews"].is_null() {
            break;
        }
        let back: Vec<Value> = keys_of(&offered).iter().map(|k| json!({"part": "previews", "key": k})).collect();
        post(&f.ann, "/api/work/release", json!({"items": back}).to_string().as_bytes());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(keys_of(&offered).len(), 4, "{offered}");
    assert_eq!(offered["progress"]["previews"], json!({"done": 0, "total": 4}), "waiting to be built again: not done");
    let told = get(&f.ann, "/api/activity").1;
    assert_eq!((&told["previews"]["done"], &told["previews"]["total"]), (&json!(0), &json!(4)), "and her other devices hear it: {told}");
    let back: Vec<Value> = keys_of(&offered).iter().map(|k| json!({"part": "previews", "key": k})).collect();
    post(&f.ann, "/api/work/release", json!({"items": back}).to_string().as_bytes());
    assert_eq!(mini_time(&blobs), before, "the server built none of them itself");

    // the device builds them; then nothing is left and all are done
    std::thread::sleep(Duration::from_millis(1100));
    let mut s = device(&f, "rebuild-all-device-device", Some(Arc::new(Padded)));
    s.execute("vision.setHelper", &json!({"parts": ["previews"]})).unwrap();
    let mut last = Value::Null;
    for _ in 0..600 {
        s.vision_poll();
        sync(&mut s);
        last = claim(&f.ann, json!({"previews": "previews"}), 10).1;
        if last["progress"]["previews"]["done"] == 4 {
            break;
        }
        // (asking takes what is left, when the device hasn't yet: given back, or the device would wait for it in vain)
        let back: Vec<Value> = keys_of(&last).iter().map(|k| json!({"part": "previews", "key": k})).collect();
        post(&f.ann, "/api/work/release", json!({"items": back}).to_string().as_bytes());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(last["progress"]["previews"], json!({"done": 4, "total": 4}), "{last}");
    assert!(keys_of(&last).is_empty(), "{last}");
    assert!(files_in(&blobs.join("mini")).iter().all(|p| std::fs::metadata(p).unwrap().modified().unwrap() > before), "all new");
}

#[test]
fn rebuild_all_covers_uploaded_photos_and_goes_on_after_a_restart() {
    // ann's library folder has four photos the server built previews of; a device of hers adds a fifth no folder holds
    let (f, _) = helper_fixture("rebuild-all-restart", &[]);
    let Fixture { server, ann, data, nas } = f;
    let root = data.parent().unwrap().to_path_buf();
    let blobs = accounts::user_dir(&data, "ann").join("blobs");
    write_flat(&root.join("in/pink.png"), [240, 120, 200]);
    let device = |server: &Server, dir: &str| {
        let mut s = Session::new().with_fs();
        s.open_library(root.join(dir), false).unwrap();
        s.vision.set_embedder(Arc::new(Padded));
        let url = format!("http://{}", server.addr());
        s.execute("sync.signIn", &json!({"server": url, "user": "ann", "password": "correct horse", "device": "test"})).unwrap();
        sync(&mut s);
        s
    };
    let mut s = device(&server, "phone");
    s.execute("library.import", &json!({"paths": [root.join("in").to_string_lossy()]})).unwrap();
    sync(&mut s);
    assert_eq!((files_in(&blobs.join("original")).len(), files_in(&blobs.join("mini")).len()), (1, 5), "the fifth photo was uploaded");
    drop(s);
    let mini_time = |b: &Path| files_in(&b.join("mini")).iter().map(|p| std::fs::metadata(p).unwrap().modified().unwrap()).max().unwrap();
    let before = mini_time(&blobs);
    std::thread::sleep(Duration::from_millis(1100));

    // her previews are a device's to build; "Rebuild All" offers all five again, the uploaded one too
    assert_eq!(put(&ann, "/api/work/settings", json!({"moved": ["previews"]})).0, 200);
    accounts::set_admin(&data, "ann", true).unwrap();
    let admin = admin_login(&server, "ann", "correct horse");
    assert_eq!(post(&admin, "/api/admin/users/ann/previews/rebuild", b"").0, 200);
    let offered = |w: &Who| {
        let mut last = Value::Null;
        for _ in 0..200 {
            last = claim(w, json!({"previews": "previews"}), 10).1;
            let back: Vec<Value> = keys_of(&last).iter().map(|k| json!({"part": "previews", "key": k})).collect();
            post(w, "/api/work/release", json!({"items": back}).to_string().as_bytes());
            if keys_of(&last).len() == 5 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        keys_of(&last).len()
    };
    assert_eq!(offered(&ann), 5);
    let kept = accounts::user_dir(&data, "ann").join("previews-rebuild.json");
    assert!(kept.is_file(), "kept until it is done");

    // the server restarts before any is built: they are all still to build
    drop(server);
    let mut cfg = Config::new(&data, "127.0.0.1:0");
    cfg.scan_interval = None;
    cfg.preview_threads = Some(1);
    cfg.vision_dir = Some(data.join("no-model-here"));
    let server = Server::start(cfg).unwrap();
    let ann = login(&server, "ann", "correct horse");
    assert_eq!(offered(&ann), 5, "the rebuild goes on after a restart");

    // a device builds them; then none is left, all five are new, and the rebuild is over
    let mut s = device(&server, "phone-2");
    s.execute("vision.setHelper", &json!({"parts": ["previews"]})).unwrap();
    for _ in 0..600 {
        s.vision_poll();
        sync(&mut s);
        // (no claim here: it would take the photos from the device)
        if !kept.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let minis = files_in(&blobs.join("mini"));
    assert_eq!(minis.len(), 5);
    assert!(minis.iter().all(|p| std::fs::metadata(p).unwrap().modified().unwrap() > before), "all new");
    assert!(!kept.exists(), "the rebuild is over");
    assert!(keys_of(&claim(&ann, json!({"previews": "previews"}), 10).1).is_empty(), "none is left");
    drop(s);
    drop(server);
    let _ = (nas, std::fs::remove_dir_all(&root));
}

/// The files under `dir`, at any depth.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|d| d.flatten().flat_map(|e| if e.path().is_dir() { files_in(&e.path()) } else { vec![e.path()] }).collect())
        .unwrap_or_default()
}

/// Run sync rounds until `sync.status` lists nothing being rebuilt; its last `rebuilding`.
fn rebuilt(s: &mut Session) -> Value {
    let mut last = Value::Null;
    for _ in 0..600 {
        sync(s);
        last = s.execute("sync.status", &json!({})).unwrap()["rebuilding"].clone();
        if last["count"] == 0 && s.activity.list().iter().all(|t| t.label != "Rebuilding previews") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    last
}

#[test]
fn a_device_rebuilds_the_previews_of_chosen_photos_on_the_server() {
    let (f, _) = helper_fixture("rebuild-previews", &["previews"]);
    let blobs = accounts::user_dir(&f.data, "ann").join("blobs");
    let mut s = device(&f, "rebuild-previews-device", Some(Arc::new(Padded)));
    assert!(s.execute("sync.rebuildPreviews", &json!({"album": 999_999})).is_err(), "no such album");

    // two photos: each original is fetched, both previews are built here and put on the server
    let ids: Vec<u64> = s.catalog.photos().take(2).map(|p| p.id.0).collect();
    let r = s.execute("sync.rebuildPreviews", &json!({"ids": ids})).unwrap();
    assert_eq!(r["queued"], 2, "{r}");
    let st = s.execute("sync.status", &json!({})).unwrap();
    assert!(st["rebuilding"]["count"].as_u64().is_some_and(|n| n <= 2), "listed while they are built: {st}");
    let last = rebuilt(&mut s);
    assert_eq!((last["done"].as_u64(), last["error"].clone()), (Some(0), Value::Null), "a finished run counts from 0 again: {last}");
    assert_eq!((files_in(&blobs.join("smart")).len(), files_in(&blobs.join("mini")).len()), (2, 2));
    // …and this device has them too, and draws those photos again from them
    for id in &ids {
        let p = s.catalog.photo(lightcraft_engine::catalog::PhotoId(*id)).unwrap();
        let mini = s.media.smart_dir.as_ref().unwrap().join(lightcraft_engine::cloud_sync::mini_file_name(p));
        assert!(mini.is_file(), "{}", mini.display());
    }
    let mut again = s.media.take_rebuilt();
    again.sort_unstable();
    assert_eq!(again.iter().map(|id| id.0).collect::<Vec<_>>(), {
        let mut i = ids.clone();
        i.sort_unstable();
        i
    });

    // a folder: the photos of every album inside it
    s.execute("library.select", &json!({"ids": [ids[0]]})).unwrap();
    let folder = s.execute("album.create", &json!({"name": "Trips", "folder": true})).unwrap()["id"].as_u64().unwrap();
    s.execute("album.create", &json!({"name": "Best", "parent": folder, "addSelected": true})).unwrap();
    assert_eq!(s.execute("sync.rebuildPreviews", &json!({"album": folder})).unwrap()["queued"], 1);
    rebuilt(&mut s);

    // a preview the server has is replaced
    let stale = files_in(&blobs.join("smart")).into_iter().next().unwrap();
    std::fs::write(&stale, b"stale").unwrap();
    s.execute("sync.rebuildPreviews", &json!({"ids": ids})).unwrap();
    rebuilt(&mut s);
    assert_ne!(std::fs::read(&stale).unwrap(), b"stale", "the server's preview was built again");
}

#[test]
fn the_choice_is_kept_with_the_library_and_a_missing_model_is_said() {
    let (f, _) = helper_fixture("work-prefs", &[]);
    let dir = temp("work-prefs-device").join("device");
    let mut s = device_in(&f, &dir, Some(Arc::new(Padded)));
    assert!(s.execute("vision.setHelper", &json!({"parts": ["video"]})).is_err());
    // no reader on this device: it says so, and the server is not told to leave text to it
    let r = s.execute("vision.setHelper", &json!({"parts": ["search", "text"]})).unwrap();
    assert_eq!(r["parts"], json!(["search", "text"]));
    let mut r = r;
    for _ in 0..100 {
        s.vision_poll();
        r = s.execute("vision.helper", &json!({})).unwrap();
        if r["active"].is_array() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(r["active"], json!(["search"]), "{r}");
    // the status says what this device can run, for a screen that offers only that
    assert_eq!(r["available"]["search"], true, "{r}");
    assert!(r["available"]["faces"].is_string(), "no face finder here: why not, in words: {r}");
    assert!(!r["unavailable"]["text"].as_str().unwrap_or("").is_empty(), "{r}");
    sync(&mut s);
    assert_eq!(get(&f.ann, "/api/work/settings").1["moved"], json!(["search"]));
    s.close_library().unwrap();
    drop(s);
    let mut again = Session::new().with_fs();
    again.open_library(&dir, false).unwrap();
    assert_eq!(again.vision_helper_parts(), ["search", "text"]);
}

#[test]
fn the_admin_page_sees_which_models_are_in_memory_and_when_they_are_let_go() {
    let f = fixture("memory", Some(Arc::new(FakeEmbedder)));
    indexed(&f, 4);
    accounts::set_admin(&f.data, "ann", true).unwrap();
    let admin = admin_login(&f.server, "ann", "correct horse");
    let m = get(&admin, "/api/admin/search").1["memory"].clone();
    assert_eq!(m["unloadAfterSecs"], 180, "{m}");
    assert_eq!(
        (&m["search"]["loaded"], &m["text"]["loaded"], &m["faces"]["loaded"], &m["sensitive"]["loaded"]),
        (&json!(true), &json!(false), &json!(false), &json!(false)),
        "{m}"
    );
    assert_eq!(m["search"]["indexes"], 2, "ann's and bob's vectors are open: {m}");
    // (it was just used: the whole time is left, less the moment since)
    let (idle, left) = (m["idleSecs"].as_u64().unwrap(), m["unloadInSecs"].as_u64().unwrap());
    assert!(idle < 60 && idle + left == 180, "{m}");
    assert_eq!(get(&f.ann, "/api/admin/search").0, 401);
}

// ---------------------------------------------------------------- the colours of the photos

/// Wait until `ann` has `want` photos whose colours are worked out.
fn colored(f: &Fixture, want: u64) -> Value {
    for _ in 0..1200 {
        f.server.index_for_search();
        let (_, s) = get(&f.ann, "/api/search/status");
        if s["colors"]["analysed"].as_u64() == Some(want) {
            return s;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("colours not worked out: {:?}", get(&f.ann, "/api/search/status"));
}

#[test]
fn a_server_with_no_model_still_finds_photos_by_colour() {
    let f = fixture("colors", None);
    let s = colored(&f, 4);
    assert_eq!(s["colors"]["engine"], json!(lightcraft_vision::colors::ENGINE));
    let ids = ids_by_name(&f);
    for (q, want) in [("red", "red"), ("Green", "green"), ("grey", "grey"), ("blue%20and%20blue", "blue")] {
        let (status, r) = get(&f.ann, &format!("/api/search?q={q}"));
        assert_eq!(status, 200, "{r}");
        assert_eq!(ranked(&r), [ids[want]], "{q}: {r}");
        assert_eq!(r["colors"].as_array().map(Vec::len), Some(1), "{r}");
    }
    // no photo is purple: nothing, not everything
    let (status, r) = get(&f.ann, "/api/search?q=purple");
    assert_eq!((status, ranked(&r)), (200, vec![]), "{r}");
    // what a model has to answer, there is none to: it says so as it always did
    assert_eq!(get(&f.ann, "/api/search?q=red%20car").0, 503);
    // the colours are on disk, filed by the user and the algorithm
    assert!(f.data.join("users/ann/search").join(format!("colors-{}.bin", lightcraft_vision::colors::ENGINE)).is_file());
    // another user has none of ann's photos, and no colours of their own yet
    let bob = login(&f.server, "bob", "battery staple");
    assert_ne!(get(&bob, "/api/search?q=red").1["ids"], json!([ids["red"]]));
    // forgetting them has the server work them out again
    assert_eq!(delete(&f.ann, "/api/index/colors").0, 200);
    colored(&f, 4);
    assert_eq!(ranked(&get(&f.ann, "/api/search?q=red").1), [ids["red"]]);
    assert_eq!(delete(&f.ann, "/api/index/colors").0, 200);
}

#[test]
fn colour_and_description_together_and_a_thin_client_that_searches_by_colour() {
    let f = fixture("colors-both", Some(Arc::new(FakeEmbedder)));
    indexed(&f, 4);
    colored(&f, 4);
    let ids = ids_by_name(&f);
    // "the blue sea": the blue photo is brought to the front, the others follow as the model ranks them
    let (_, r) = get(&f.ann, "/api/search?q=the%20blue%20sea");
    assert_eq!((ranked(&r).len(), ranked(&r)[0]), (4, ids["blue"]), "{r}");
    assert_eq!((r["colors"].clone(), r["colorHits"].clone()), (json!(["blue"]), json!(1)), "{r}");
    // "green" first even where the model likes the red one better ("red green": both are colours: only a photo with both counts)
    let (_, r) = get(&f.ann, "/api/search?q=red%20green");
    assert_eq!((r["colorHits"].clone(), ranked(&r).len()), (json!(0), 4), "{r}");
    // no colour word: all four, none of them for a colour
    let (_, r) = get(&f.ann, "/api/search?q=the%20sea");
    assert_eq!((ranked(&r).len(), r["colors"].clone(), r["colorHits"].clone()), (4, json!([]), json!(0)), "{r}");

    let mut s = device(&f, "colors-thin", None);
    s.vision_probe_server();
    sync(&mut s);
    // ("greenish" is a colour word that is not in a file name: a file name is found first, as itself)
    let r = s.execute("library.search", &json!({"q": "greenish", "wait": true})).unwrap();
    assert_eq!(r["source"], "server", "{r}");
    assert_eq!(r["colors"], json!(["green"]), "{r}");
    let hits = r["photos"].as_array().unwrap();
    assert_eq!(hits.len(), 4, "the others follow: {r}");
    assert_eq!((hits[0]["id"].as_u64(), hits[0]["color"].clone()), (Some(photo_named(&s, "green").0), json!(true)), "{r}");
    assert!(hits[1..].iter().all(|h| h["color"] == false), "{r}");
}
