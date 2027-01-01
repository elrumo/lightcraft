//! What someone hostile sends the server over real HTTP: guesses sent all at once, a render that names a file of the
//! server, uploads that arrive together to get past a limit, links planted in a library folder. (The rules for visitors
//! of album links are in `shares.rs`, next to the album they need.)

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lightcraft_server::{Config, Server, accounts};
use serde_json::{Value, json};

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-server-hardening-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A flat picture of one colour.
fn png(rgb: [u8; 3]) -> Vec<u8> {
    let (w, h) = (160usize, 120usize);
    let img = lightcraft_raster::Rgba8 { width: w, height: h, data: vec![[rgb[0], rgb[1], rgb[2], 255]; w * h] };
    lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap()
}

fn config(data: &Path) -> Config {
    let mut cfg = Config::new(data, "127.0.0.1:0");
    cfg.scan_interval = None;
    cfg.preview_threads = Some(1);
    cfg
}

fn call(method: &str, url: &str, token: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let a: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    let auth = format!("Bearer {token}");
    let mut r = match method {
        "GET" => a.get(url).header("Authorization", &auth).call(),
        "PUT" => a.put(url).header("Authorization", &auth).send(body),
        _ => a.post(url).header("Authorization", &auth).send(body),
    }
    .unwrap();
    (r.status().as_u16(), r.body_mut().read_to_vec().unwrap_or_default())
}

fn sign_in(server: &Server) -> String {
    let body = json!({"user": "ann", "password": "correct horse", "device": "t"}).to_string();
    let (s, b) = call("POST", &format!("http://{}/api/login", server.addr()), "", body.as_bytes());
    assert_eq!(s, 200, "{}", String::from_utf8_lossy(&b));
    serde_json::from_slice::<Value>(&b).unwrap()["token"].as_str().unwrap().to_string()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Thirty guesses sent at the same moment: the free ones are looked at, the rest wait, as if they had come in turn.
#[test]
fn guesses_sent_together_are_throttled_like_ones_sent_in_turn() {
    let root = temp("guesses");
    let burst = |server: &Server, path: &str, body: Value| -> Vec<u16> {
        let (url, body) = (format!("http://{}{path}", server.addr()), body.to_string());
        std::thread::scope(|s| {
            let all: Vec<_> = (0..30).map(|_| s.spawn(|| call("POST", &url, "", body.as_bytes()).0)).collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        })
    };
    let looked_at = |statuses: &[u16], refused: u16| {
        assert!(statuses.iter().all(|s| *s == refused || *s == 429), "{statuses:?}");
        statuses.iter().filter(|s| **s == refused).count()
    };
    // (up to five are free and the sixth starts the wait; one more may come after the first second on a slow machine)
    let most = 8;
    for path in ["/api/login", "/api/admin/login"] {
        let data = root.join(path.replace('/', "-"));
        accounts::set_user(&data, "ann", "correct horse", false).unwrap();
        accounts::set_admin(&data, "ann", true).unwrap();
        let server = Server::start(config(&data)).unwrap();
        let statuses = burst(&server, path, json!({"user": "ann", "password": "a wrong guess", "device": "t"}));
        assert!(looked_at(&statuses, 401) <= most, "{path}: {statuses:?}");
    }
    // the setup code of a server without an admin
    let server = Server::start(config(&root.join("new"))).unwrap();
    let code = server.setup_code().unwrap();
    let statuses = burst(&server, "/api/admin/setup", json!({"code": "0000-0000", "user": "eve", "password": "correct horse"}));
    assert!(looked_at(&statuses, 403) <= most, "{statuses:?}");
    assert_eq!(server.setup_code().unwrap(), code, "and the code didn't change under the person typing it");
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A watermark's graphic is a path on the device: here it would be a file of the server, or of another user.
#[test]
fn a_render_never_opens_a_file_the_request_names() {
    let root = temp("watermark");
    let data = root.join("data");
    accounts::set_user(&data, "ann", "correct horse", false).unwrap();
    let secret = root.join("someone-elses.png");
    std::fs::write(&secret, png([250, 10, 10])).unwrap();
    let server = Server::start(config(&data)).unwrap();
    let (base, token) = (format!("http://{}", server.addr()), sign_in(&server));
    let original = png([10, 10, 10]);
    let hash = lightcraft_preview::hash_bytes(&original).to_string();
    assert_eq!(call("PUT", &format!("{base}/api/blobs/original/{hash}"), &token, &original).0, 200);
    let render = |watermark: Value| {
        let r = json!({"hash": hash, "name": "p.png", "settings": {}, "export": {"format": "png", "watermark": watermark}});
        call("POST", &format!("{base}/api/render"), &token, r.to_string().as_bytes())
    };
    let mut answers = Vec::new();
    for path in [&secret, &root.join("not-there.png")] {
        let (s, b) = render(json!({"image": path.to_string_lossy(), "imageWidth": 1.0, "opacity": 1.0}));
        assert_eq!(s, 422, "{}", text(&b[..b.len().min(300)]));
        assert!(!text(&b).contains(&*root.to_string_lossy()), "{}", text(&b));
        answers.push(b);
    }
    assert_eq!(answers[0], answers[1], "nor does it say which files there are");
    assert_eq!(render(json!({"text": "Ann"})).0, 200, "a text watermark is drawn");
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// `PUT` of `body` as `hash`, stopping after its first `send` bytes: the connection, to go on with or to drop.
fn begin_upload(server: &Server, token: &str, hash: &str, body: &[u8], send: usize) -> TcpStream {
    let mut c = TcpStream::connect(server.addr()).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let head = format!(
        "PUT /api/blobs/original/{hash} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    c.write_all(head.as_bytes()).unwrap();
    c.write_all(&body[..send]).unwrap();
    c
}

fn until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A storage limit holds for uploads that arrive together, and for the bytes of ones that broke off.
#[test]
fn uploads_sent_together_do_not_get_past_a_storage_limit() {
    let root = temp("quota");
    let data = root.join("data");
    accounts::set_user(&data, "ann", "correct horse", false).unwrap();
    let mut f: Value = serde_json::from_slice(&std::fs::read(data.join("users.json")).unwrap()).unwrap();
    f["users"]["ann"]["quota"] = json!(1_500_000);
    std::fs::write(data.join("users.json"), f.to_string()).unwrap();
    let server = Server::start(config(&data)).unwrap();
    let token = sign_in(&server);
    let blob = |seed: u8| {
        let b = vec![seed; 1_000_000];
        (lightcraft_preview::hash_bytes(&b).to_string(), b)
    };
    let put = |(hash, body): &(String, Vec<u8>)| call("PUT", &format!("http://{}/api/blobs/original/{hash}", server.addr()), &token, body);
    let part = |hash: &str| data.join("users/ann/blobs/tmp").join(format!("original-{hash}.part"));
    let (one, two) = (blob(1), blob(2));
    let mut first = begin_upload(&server, &token, &one.0, &one.1, 600_000);
    until("the first upload to be on its way", || part(&one.0).is_file());
    let (s, b) = put(&two);
    assert_eq!(s, 507, "both together are over it: {}", text(&b));
    first.write_all(&one.1[600_000..]).unwrap();
    let mut answer = String::new();
    first.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert_eq!(put(&two).0, 507, "still no room for the second");
    // one that breaks off keeps its bytes here for the next try, so they count
    std::fs::remove_file(data.join("users/ann/blobs/original").join(&one.0[..2]).join(&one.0)).unwrap();
    drop(server);
    let server = Server::start(config(&data)).unwrap();
    let put = |(hash, body): &(String, Vec<u8>)| call("PUT", &format!("http://{}/api/blobs/original/{hash}", server.addr()), &token, body);
    drop(begin_upload(&server, &token, &one.0, &one.1, 900_000));
    until("the broken upload to be kept", || {
        std::fs::metadata(part(&one.0)).is_ok_and(|m| m.len() > 800_000)
            && call("GET", &format!("http://{}/api/blobs/original/{}", server.addr(), one.0), &token, &[]).0 == 404
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(put(&two).0, 507, "900 KB of the first are still here");
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// Uploads leave room on the disk: a full one would stop every library from being saved.
#[test]
fn an_upload_that_would_fill_the_disk_is_refused() {
    let root = temp("disk");
    let data = root.join("data");
    accounts::set_user(&data, "ann", "correct horse", false).unwrap();
    let mut cfg = config(&data);
    cfg.keep_free = 1 << 60;
    let server = Server::start(cfg).unwrap();
    let token = sign_in(&server);
    let body = png([1, 2, 3]);
    let hash = lightcraft_preview::hash_bytes(&body).to_string();
    for path in [format!("blobs/original/{hash}"), format!("companions/{hash}?name=a.tif")] {
        let (s, b) = call("PUT", &format!("http://{}/api/{path}", server.addr()), &token, &body);
        assert!(s == 507 && text(&b).contains("disk"), "{path}: {s} {}", text(&b));
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// Someone who can write in a library folder (it is on a NAS they use) plants links there. The server writes through
/// none and sends nothing that is outside the folder.
#[cfg(unix)]
#[test]
fn links_planted_in_a_library_folder_lead_nowhere() {
    use std::os::unix::fs::symlink;
    let root = temp("links");
    let (data, photos) = (root.join("data"), root.join("nas/photos"));
    std::fs::create_dir_all(photos.join("trip")).unwrap();
    let (a, b) = (png([200, 0, 0]), png([0, 200, 0]));
    std::fs::write(photos.join("a.png"), &a).unwrap();
    std::fs::write(photos.join("trip/b.png"), &b).unwrap();
    accounts::set_user(&data, "ann", "correct horse", false).unwrap();
    accounts::add_folder(&data, "ann", &photos.to_string_lossy(), Some("Photos")).unwrap();
    accounts::set_folder_mode(&data, "ann", "Photos", Some(true), None).unwrap();
    let server = Server::start(config(&data)).unwrap();
    until("the scan", || {
        let s = server.folder_status("ann");
        s.scans > 0 && !s.scanning && s.previews == 0
    });
    let (base, token) = (format!("http://{}", server.addr()), sign_in(&server));
    // (the content hash the scan names a file by)
    let hash = |b: &[u8]| lightcraft_preview::content_hash(b).to_string();
    let companion = |photo: &[u8], name: &str| {
        let (s, b) = call("PUT", &format!("{base}/api/companions/{}?name={name}", hash(photo)), &token, b"an edit");
        assert_eq!(s, 200, "{}", text(&b));
        serde_json::from_slice::<Value>(&b).unwrap()["placed"].as_u64().unwrap()
    };

    // under the temporary name a file sent for a photo used to be copied to: a file of the server's own
    let victim = root.join("the-servers-own-file");
    std::fs::write(&victim, "as it was").unwrap();
    symlink(&victim, photos.join(".a-Edit.tif.lightcraft-part")).unwrap();
    assert_eq!(companion(&a, "a-Edit.tif"), 1);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "as it was");
    assert_eq!(std::fs::read(photos.join("a-Edit.tif")).unwrap(), b"an edit", "the file is where it belongs");

    // a folder of the library swapped for a link out of it, to a file with the size and time the index knows
    let original = format!("{base}/api/blobs/original/{}", hash(&b));
    assert_eq!(call("GET", &original, &token, &[]), (200, b.clone()));
    std::fs::rename(photos.join("trip"), root.join("elsewhere")).unwrap();
    symlink(root.join("elsewhere"), photos.join("trip")).unwrap();
    assert_eq!(call("GET", &original, &token, &[]).0, 404);
    assert_eq!(companion(&b, "b-Edit.tif"), 0);
    assert!(!root.join("elsewhere/b-Edit.tif").exists());
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A server that can't write in its data folder says so and doesn't start: it used to report itself healthy and fail
/// at everything it was asked to keep (a new Docker volume that belongs to another user).
#[cfg(unix)]
#[test]
fn a_data_folder_the_server_may_not_write_in_stops_it_from_starting() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp("unwritable");
    let mut data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::write(data.join("x"), "x").is_ok() {
        // (root may write anywhere, but not in here)
        data = PathBuf::from("/sys");
    }
    let e = Server::start(config(&data)).err().expect("it must not start");
    assert!(e.contains("can't write in its data folder") && e.contains(&*data.to_string_lossy()), "{e}");
    let e = accounts::set_user(&data, "ann", "correct horse", false).unwrap_err();
    assert!(e.contains(&*data.join("users").to_string_lossy()), "says which folder: {e}");
    let _ = std::fs::set_permissions(root.join("data"), std::fs::Permissions::from_mode(0o700));
    let _ = std::fs::remove_dir_all(&root);
}
