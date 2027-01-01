//! The HTTP API (`/api/…`, JSON; see `lightcraft_catalog::sync::proto` and `docs/sync.md`) and
//! the web build at `/`.
//!
//! Every route but `POST /api/login` wants `Authorization: Bearer <token>`. Bodies are capped
//! ([`JSON_MAX`], [`BLOB_MAX`]); content hashes are parsed before they're used in a path; an
//! uploaded original is hashed while it streams to a temporary file and only kept when the hash is
//! the one its URL names. Nothing here panics on what a client sends.

use std::cell::Cell;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::http::{Header, Method, Request, Response, StatusCode};
use lightcraft_catalog::sync::{Pull, PushError, ServerCore, proto};
use lightcraft_catalog::{FsStore, LibraryLock};
use serde_json::{Value, json};

use crate::State;
use crate::accounts::{self, LoginError, Session};
use crate::admin::NoRoom;
use crate::folders::PreviewState;

/// Largest JSON body (a push is at most a few hundred ops).
pub const JSON_MAX: u64 = 64 << 20;
/// Largest body of the routes anyone can call (signing in, setting up): they are small.
pub const SMALL_JSON_MAX: u64 = 64 << 10;
/// Largest photo file: originals (raw files, videos) and previews.
pub const BLOB_MAX: u64 = 16 << 30;
const PREVIEW_MAX: u64 = 256 << 20;
/// Ops per pull at most.
const PULL_MAX: usize = 5000;
/// The longest a pull with nothing to bring is held open for a change (`GET /api/ops?wait=S`), in seconds: well
/// under the read timeouts of the usual reverse proxies (60 s and more) and of the devices (120 s).
pub const WAIT_MAX: u64 = 25;
/// A storage answer is reused this long: it walks every photo file the user has.
const USAGE_TTL: Duration = Duration::from_secs(5);
/// Smart and mini previews start with this.
const PREVIEW_MAGIC: &[u8] = b"LCSP1\n";

pub type Resp = Response<Box<dyn Read + Send>>;

pub(crate) fn header(k: &str, v: &str) -> Option<Header> {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).ok()
}

pub(crate) fn bytes(status: u16, ctype: &str, body: Vec<u8>) -> Resp {
    let len = body.len();
    Response::new(StatusCode(status), header("Content-Type", ctype).into_iter().collect(), Box::new(std::io::Cursor::new(body)), Some(len), None)
}

pub(crate) fn json(status: u16, v: &Value) -> Resp {
    bytes(status, "application/json", v.to_string().into_bytes())
}

/// A JSON answer that can be big (the library, pulled changes, the presets): gzipped when it is and the device
/// takes gzip, a tenth of the bytes.
fn big_json(req: &Request, body: Vec<u8>) -> Resp {
    let takes_gzip = header_value(req, "Accept-Encoding").is_some_and(|v| v.split(',').any(|e| e.trim().starts_with("gzip")));
    if takes_gzip && body.len() >= GZIP_MIN {
        let mut z = flate2::write::GzEncoder::new(Vec::with_capacity(body.len() / 4), flate2::Compression::fast());
        if z.write_all(&body).is_ok()
            && let Ok(z) = z.finish()
        {
            let mut resp = bytes(200, "application/json", z);
            if let Some(h) = header("Content-Encoding", "gzip") {
                resp.add_header(h);
            }
            return resp;
        }
    }
    bytes(200, "application/json", body)
}

/// Smaller answers aren't worth compressing.
const GZIP_MIN: usize = 16 << 10;

/// A JSON document that is already text.
pub(crate) fn raw_json(status: u16, body: String) -> Resp {
    bytes(status, "application/json", body.into_bytes())
}

pub(crate) fn error(status: u16, msg: impl std::fmt::Display) -> Resp {
    crate::telemetry::server_error(status);
    json(status, &json!({"error": msg.to_string()}))
}

/// A user's library on this server: the op log, the presets document, and the index of their
/// library folders.
pub struct UserLib {
    pub(crate) core: ServerCore,
    presets: proto::Presets,
    /// The other documents the user's devices share ([`crate::docs`]).
    docs: crate::docs::Docs,
    /// The user's folder.
    pub(crate) dir: PathBuf,
    pub(crate) index: crate::folders::Index,
    /// The last `GET /api/usage` answer and when it was made.
    usage: Option<(Instant, proto::Usage)>,
    /// The library counted by kind, and the [`Catalog::library_revision`] it was counted at (a pass over every photo,
    /// so it is redone only when the library changed).
    tally: Cell<Option<(u64, crate::stats::Tally)>>,
    /// The lighter copies of videos on disk and when they were listed.
    copies: Option<(Instant, Arc<Vec<(String, u64)>>)>,
    /// Rung when something the user's devices pull changes: the log, the presets, a shared document.
    pub(crate) bell: Arc<Bell>,
    _lock: LibraryLock,
}

/// What a pull held open waits on ([`WAIT_MAX`]). Rung while the library's lock is held, so a pull that saw
/// nothing new under that lock never misses the change that follows.
#[derive(Default)]
pub(crate) struct Bell {
    rung: Mutex<u64>,
    cv: Condvar,
}

impl Bell {
    pub(crate) fn ring(&self) {
        let mut n = self.rung.lock().unwrap_or_else(PoisonError::into_inner);
        *n = n.wrapping_add(1);
        self.cv.notify_all();
    }

    fn rung(&self) -> u64 {
        *self.rung.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until it rings past `seen`, or `until`.
    fn wait(&self, seen: u64, until: Instant) {
        let mut n = self.rung.lock().unwrap_or_else(PoisonError::into_inner);
        while *n == seen {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            n = self.cv.wait_timeout(n, left).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

/// A pull being held open, counted against the most there may be ([`hold`]).
struct Held<'a>(&'a AtomicUsize);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl UserLib {
    /// A file was added to or removed from `blobs`: the usage numbers and the listing of lighter copies are made again.
    pub(crate) fn forget_stats(&mut self) {
        self.usage = None;
        self.copies = None;
    }

    fn open(data: &Path, user: &str) -> Result<UserLib, String> {
        let dir = accounts::user_dir(data, user);
        let lib = dir.join("library");
        std::fs::create_dir_all(&lib).map_err(|e| format!("{}: {e}", lib.display()))?;
        let lock = LibraryLock::acquire(&lib, "lightcraft-server").map_err(|e| e.to_string())?;
        let store = FsStore::open(&lib).map_err(|e| format!("{}: {e}", lib.display()))?;
        let core = ServerCore::open(Box::new(store)).map_err(|e| format!("{user}'s library: {e}"))?;
        let presets = match std::fs::read(dir.join("presets.json")) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{user}'s presets.json is damaged: {e}"))?,
            Err(_) => proto::Presets { version: 0, presets: json!([]) },
        };
        let docs = crate::docs::Docs::load(&dir).map_err(|e| format!("{user}'s documents: {e}"))?;
        let index = crate::folders::Index::load(&dir);
        Ok(UserLib { core, presets, docs, dir, index, usage: None, tally: Cell::new(None), copies: None, bell: Arc::default(), _lock: lock })
    }

    /// What the library holds by kind: photos, videos (neither counts Recently Deleted or virtual copies) and albums.
    pub(crate) fn tally(&self) -> crate::stats::Tally {
        let c = self.core.catalog();
        match self.tally.get() {
            Some((at, t)) if at == c.library_revision => t,
            _ => {
                let t = crate::stats::tally(c);
                self.tally.set(Some((c.library_revision, t)));
                t
            }
        }
    }

    /// The library's catalog.
    pub fn catalog(&self) -> &lightcraft_catalog::Catalog {
        self.core.catalog()
    }

    /// Open a user's library (the command line, while the server isn't running).
    pub fn open_for(data: &Path, user: &str) -> Result<UserLib, String> {
        UserLib::open(data, user)
    }
}

pub(crate) fn lib(st: &State, user: &str) -> Result<Arc<Mutex<UserLib>>, String> {
    let mut libs = st.libs.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(l) = libs.get(user) {
        return Ok(l.clone());
    }
    let l = Arc::new(Mutex::new(UserLib::open(&st.data, user)?));
    libs.insert(user.to_string(), l.clone());
    Ok(l)
}

/// Read a body of at most `max` bytes.
pub(crate) fn read_body(req: &mut Request, max: u64) -> Result<Vec<u8>, Resp> {
    if req.body_length().is_some_and(|n| n as u64 > max) {
        return Err(error(413, format!("the request is larger than {max} bytes")));
    }
    let mut buf = Vec::new();
    match req.as_reader().take(max + 1).read_to_end(&mut buf) {
        Ok(n) if n as u64 > max => Err(error(413, format!("the request is larger than {max} bytes"))),
        Ok(_) => Ok(buf),
        Err(e) => Err(error(400, format!("reading the request: {e}"))),
    }
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(req: &mut Request) -> Result<T, Resp> {
    read_json_max(req, JSON_MAX)
}

/// [`read_json`] for the routes that need no sign-in.
pub(crate) fn read_small_json<T: serde::de::DeserializeOwned>(req: &mut Request) -> Result<T, Resp> {
    read_json_max(req, SMALL_JSON_MAX)
}

fn read_json_max<T: serde::de::DeserializeOwned>(req: &mut Request, max: u64) -> Result<T, Resp> {
    let b = read_body(req, max)?;
    serde_json::from_slice(&b).map_err(|e| error(400, format!("not the JSON this route takes: {e}")))
}

pub(crate) fn header_value<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

pub(crate) fn query<'a>(q: &'a str, key: &str) -> Option<&'a str> {
    q.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| v)
}

/// Answer one request.
pub fn handle(st: &State, req: &mut Request) -> Resp {
    let url = req.url().to_string();
    let (path, q) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let method = req.method().clone();
    let is_api = path == "/api" || path.starts_with("/api/");
    // (the admin page is never called from another site)
    let origin = header_value(req, "Origin").filter(|_| is_api && !path.starts_with("/api/admin/")).map(str::to_string);
    if let (Method::Options, Some(o)) = (&method, &origin) {
        return preflight(st, o);
    }
    let mut resp = if path == "/s" || path.starts_with("/s/") {
        // a shared album: for anyone with the link
        crate::shares::public(st, req, &method, path, q)
    } else if let Some(rest) = path.strip_prefix("/api/admin/") {
        crate::admin::api(st, req, &method, rest)
    } else if is_api {
        api(st, req, &method, path, q)
    } else if path == "/admin"
        || path.starts_with("/admin/")
        || path == "/welcome"
        || path.starts_with("/welcome/")
        || (path == "/" && st.web.is_none())
    {
        crate::admin::page(req, &method, path)
    } else {
        web(st, req, &method, path)
    };
    // what every answer says, unless it says otherwise: don't guess types, don't leak the URL,
    // and (the API) don't keep answers that hold a user's library
    let has = |r: &Resp, k: &'static str| r.headers().iter().any(|h| h.field.equiv(k));
    for (k, v, when) in [("X-Content-Type-Options", "nosniff", true), ("Referrer-Policy", "no-referrer", true), ("Cache-Control", "no-store", is_api)]
    {
        if when
            && !has(&resp, k)
            && let Some(h) = header(k, v)
        {
            resp.add_header(h);
        }
    }
    // a page from a site the server was told about may read the answer
    if let Some(o) = &origin {
        for h in st.cors.answer_headers(o) {
            resp.add_header(h);
        }
    }
    resp
}

/// The answer to a browser's question whether a page from `origin` may call the API.
fn preflight(st: &State, origin: &str) -> Resp {
    let headers = st.cors.preflight_headers(origin);
    if headers.is_empty() {
        return error(403, "this site may not call the server from a browser (start it with --cors-origin to allow it)");
    }
    Response::new(StatusCode(204), headers, Box::new(std::io::empty()), Some(0), None)
}

fn api(st: &State, req: &mut Request, method: &Method, path: &str, q: &str) -> Resp {
    if (method, path) == (&Method::Post, "/api/login") {
        return login(st, req);
    }
    if path == "/api/health" {
        return json(200, &json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}));
    }
    let token = header_value(req, "Authorization").and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("").trim().to_string();
    let Some(who) = st.accounts.lock().unwrap_or_else(PoisonError::into_inner).check(&token) else {
        return error(401, "sign in first");
    };
    let l = match lib(st, &who.user) {
        Ok(l) => l,
        Err(e) => {
            log::error!("{e}");
            return error(500, e);
        }
    };
    let parts: Vec<&str> = path.trim_start_matches("/api/").split('/').collect();
    let (began, sent) = (Instant::now(), req.body_length().unwrap_or(0) as u64);
    // (a pull held open waits, it doesn't work: that time isn't the device's busy time)
    let mut held = Duration::ZERO;
    let resp = match (method, parts.as_slice()) {
        (Method::Post, ["logout"]) => match st.accounts.lock().unwrap_or_else(PoisonError::into_inner).logout(&who) {
            Ok(()) => json(200, &json!({})),
            Err(e) => error(500, e),
        },
        (Method::Get, ["me"]) => me(st, &who),
        (Method::Get, ["snapshot"]) => snapshot(st, req, &l, &who, q),
        (Method::Get, ["usage"]) => usage(st, &l, &who),
        (Method::Get, ["activity"]) => activity(st, &l, &who),
        (Method::Get, ["ops"]) => ops(st, req, &l, q, &mut held),
        (Method::Post, ["ops"]) => push(st, req, &l, &who),
        (Method::Get, ["presets"]) => {
            // (a preset collection imported whole is tens of MB: gzipped, a tenth of that)
            let body = serde_json::to_vec(&l.lock().unwrap_or_else(PoisonError::into_inner).presets);
            match body {
                Ok(body) => big_json(req, body),
                Err(e) => error(500, e),
            }
        }
        (Method::Put, ["presets"]) => put_presets(req, &l),
        (Method::Get, ["shares"]) => crate::shares::list(st, &who.user),
        (Method::Post, ["shares"]) => crate::shares::create(st, &who.user, req),
        (Method::Delete, ["shares", id]) => crate::shares::revoke(st, &who.user, id),
        // (the presets shared with every user: the admin's to change)
        (Method::Get, ["docs", crate::server_presets::NAME]) => {
            // (the presets the admin disabled stay on the admin page: devices don't get them)
            let doc = crate::server_presets::for_devices(st.presets.lock().unwrap_or_else(PoisonError::into_inner).doc());
            match serde_json::to_vec(&doc) {
                Ok(body) => big_json(req, body),
                Err(e) => error(500, e),
            }
        }
        (Method::Put, ["docs", crate::server_presets::NAME]) => error(403, "the shared presets are changed from /admin"),
        (Method::Get, ["docs", name]) => get_doc(&l, name),
        (Method::Put, ["docs", name]) => put_doc(req, &l, name),
        (m, ["blobs", kind, hash]) => blob(st, req, m, &l, &who.user, kind, hash),
        // a file that goes beside a photo (an XMP sidecar, an edit file)
        (Method::Put, ["companions", hash]) => crate::companions::put(st, req, &who.user, hash, q),
        // search by description (see `vision`)
        (Method::Get, ["search", "status"]) => crate::vision::status(st, &l, &who.user),
        (Method::Get, ["search"]) => crate::vision::search(st, &l, &who.user, q),
        (Method::Get, ["search", "similar"]) => crate::vision::similar(st, &l, &who.user, q),
        (Method::Get, ["index", "embeddings", "keys"]) => crate::vision::keys(st, &who.user),
        (Method::Post, ["index", "embeddings"]) => crate::vision::upload(st, req, &l, &who.user),
        (Method::Get, ["index", "text", "keys"]) => crate::vision::text_keys(st, &who.user),
        (Method::Post, ["index", "text"]) => crate::vision::text_upload(st, req, &l, &who.user),
        (Method::Get, ["people", "status"]) => crate::vision::people_status(st, &l, &who.user),
        (Method::Get, ["people", "clusters"]) => crate::vision::people_clusters(st, &l, &who.user),
        (Method::Get, ["faces", "tile"]) => crate::vision::face_tile(st, &l, &who.user, q),
        (Method::Get, ["sensitive"]) => crate::sensitive::list(st, &l, &who.user),
        (Method::Get, ["index", "faces", "keys"]) => crate::vision::face_keys(st, &who.user),
        (Method::Post, ["index", "faces"]) => crate::vision::face_upload(st, req, &l, &who.user),
        (Method::Delete, ["index", "faces"]) => crate::vision::face_delete(st, &who.user),
        (Method::Post, ["index", "sensitive"]) => crate::sensitive::upload(st, req, &l, &who.user),
        // the colours of the photos are the server's own to make (no model): a user can have them made again
        (Method::Delete, ["index", "colors"]) => match st.vision.colors.reset(&st.data, &st.ledger, &who.user) {
            Ok(_) => {
                st.vision.wake();
                json(200, &serde_json::json!({}))
            }
            Err(e) => error(500, e),
        },
        // Forget what a part found for this user, to have it done again (faces have their own, above)
        (Method::Delete, ["index", kind @ ("embeddings" | "text" | "sensitive")]) => {
            let part = match *kind {
                "embeddings" => crate::switch::Part::Search,
                "text" => crate::switch::Part::Text,
                _ => crate::switch::Part::Sensitive,
            };
            match st.vision.reset_results(&st.data, &st.ledger, &who.user, part) {
                Ok(_) => json(200, &serde_json::json!({})),
                Err(e) => error(500, e),
            }
        }
        // devices as processing units (see `work`)
        (Method::Post, ["work", "claim"]) => crate::work::claim(st, req, &who.user),
        (Method::Post, ["work", "release"]) => crate::work::release(st, req, &who.user),
        (Method::Get, ["work", "settings"]) => crate::work::settings(st, &who.user),
        (Method::Put, ["work", "settings"]) => crate::work::set_settings(st, req, &who.user),
        // encrypted AI jobs between this user's devices; the server never opens them (see `ai`)
        (Method::Post, ["ai", "jobs"]) => crate::ai::submit(st, req, &who.user),
        (Method::Get, ["ai", "hosts", host, "jobs"]) => crate::ai::claim(st, &who.user, host),
        (Method::Post, ["ai", "hosts", host]) => crate::ai::publish(st, req, &who.user, host),
        (Method::Get, ["ai", "hosts"]) => crate::ai::directory(st, &who.user),
        (Method::Get, ["ai", "jobs", id]) => crate::ai::status(st, &who.user, id),
        (Method::Post, ["ai", "jobs", id, "progress"]) => crate::ai::progress(st, req, &who.user, id),
        (Method::Post, ["ai", "jobs", id, "result"]) => crate::ai::result(st, req, &who.user, id),
        (Method::Post, ["ai", "jobs", id, "cancel"]) => crate::ai::cancel(st, &who.user, id),
        // which photo this device shows, and who else shows it (see `presence`)
        (Method::Post, ["presence"]) => crate::presence::heartbeat(st, req, &l, &who),
        (Method::Post, ["render"]) => render(st, req, &l, &who.user),
        _ => error(404, format!("no route {method} {path}")),
    };
    // (what this device asks of the server: the admin page's Overview)
    st.usage.note(&who.user, who.device, sent, resp.data_length().unwrap_or(0) as u64, began.elapsed().saturating_sub(held));
    resp
}

/// The throttle's keys for a sign-in: the client's address and the user name.
pub(crate) fn throttle_keys(req: &Request, user: &str) -> Vec<String> {
    let ip = crate::throttle::client(req.remote_addr().copied(), header_value(req, "X-Forwarded-For"));
    vec![format!("ip:{ip}"), format!("user:{}", user.chars().take(64).collect::<String>().to_lowercase())]
}

fn throttle(st: &State) -> std::sync::MutexGuard<'_, crate::throttle::Throttle> {
    st.throttle.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `429` while these sign-in keys must wait.
pub(crate) fn throttled(st: &State, keys: &[String]) -> Option<Resp> {
    let wait = throttle(st).wait(keys)?;
    Some(wait_first(wait))
}

fn wait_first(wait: Duration) -> Resp {
    let secs = wait.as_secs().max(1);
    let mut r = error(429, format!("too many wrong passwords: try again in {secs} s"));
    if let Some(h) = header("Retry-After", &secs.to_string()) {
        r.add_header(h);
    }
    r
}

/// Check a password with `check`, throttled by `keys`: `429` while they must wait; else the try is counted before the
/// check, so tries sent together don't all get one, and taken back when the password was right (or the server failed).
pub(crate) fn guarded<T>(st: &State, keys: &[String], check: impl FnOnce() -> Result<T, LoginError>) -> Result<Result<T, LoginError>, Resp> {
    throttle(st).attempt(keys).map_err(wait_first)?;
    let r = check();
    match &r {
        Ok(_) => throttle(st).succeeded(keys),
        Err(LoginError::Failed(_)) => throttle(st).refund(keys),
        Err(LoginError::Refused) => {}
    }
    Ok(r)
}

fn login(st: &State, req: &mut Request) -> Resp {
    let l: proto::Login = match read_small_json(req) {
        Ok(l) => l,
        Err(r) => return r,
    };
    let keys = throttle_keys(req, &l.user);
    let r = guarded(st, &keys, || {
        let who = accounts::check_password(&st.data, &l.user, &l.password, false)?;
        st.accounts.lock().unwrap_or_else(PoisonError::into_inner).login(&who, &l.device)
    });
    let r = match r {
        Ok(r) => r,
        Err(wait) => return wait,
    };
    match r {
        Ok((token, d, library)) => {
            if let Err(e) = lib(st, &l.user) {
                log::error!("{e}");
                return error(500, e);
            }
            log::info!("{}: signed in device {} ({}), id space {}", l.user, d.id, d.name, d.space);
            json(200, &json!(proto::Device { token, device: d.id, space: d.space, library }))
        }
        Err(LoginError::Refused) => {
            log::warn!("refused a sign-in as `{}`", l.user.chars().take(64).collect::<String>());
            // slow down password guessing
            std::thread::sleep(std::time::Duration::from_millis(500));
            error(401, "wrong user name or password")
        }
        Err(LoginError::Failed(e)) => {
            log::error!("sign-in: {e}");
            error(500, e)
        }
    }
}

fn me(st: &State, who: &Session) -> Resp {
    let mut a = st.accounts.lock().unwrap_or_else(PoisonError::into_inner);
    let devices: Vec<Value> =
        a.devices_of(&who.user).iter().map(|d| json!({"id": d.id, "name": d.name, "space": d.space, "created": d.created})).collect();
    json(200, &json!({"user": who.user, "device": who.device, "library": a.library_of(&who.user).unwrap_or_default(), "devices": devices}))
}

/// What the user's library takes here: their photo files by kind, the photos in their library
/// folders (read where they are, not stored, but they take that room too; and how many of those
/// bytes are on the data's own disk), and how much room the disk has left.
fn usage(st: &State, l: &Mutex<UserLib>, who: &Session) -> Resp {
    use lightcraft_engine::usage::{disk_space, same_disk};
    let (dir, mut u, places) = {
        let l = l.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, u)) = &l.usage
            && at.elapsed() < USAGE_TTL
        {
            return json(200, &json!(u));
        }
        let by_folder = l.index.folder_files();
        let folders = by_folder.values().fold(proto::Files::default(), |all, f| all.plus(*f));
        // where each library folder is on the server, with the bytes it holds
        let places: Vec<(PathBuf, u64)> =
            by_folder.iter().filter_map(|(name, f)| Some((PathBuf::from(l.index.roots.get(*name)?), f.bytes))).collect();
        (l.dir.clone(), proto::Usage { folders, ..Default::default() }, places)
    };
    // (the folders are walked without the library locked: pushes and pulls go on meanwhile)
    let (tally, video) = library_stats(st, &who.user, l);
    (u.photos, u.videos, u.albums, u.video) = (tally.photos as u64, tally.videos as u64, tally.albums as u64, video);
    let blobs = dir.join("blobs");
    u.original = blob_usage(&blobs, "original");
    u.smart = blob_usage(&blobs, "smart");
    u.mini = blob_usage(&blobs, "mini");
    u.disk = disk_space(&st.data);
    // a library folder on the data's own disk takes its room like the files kept there; one on another
    // disk (a backup drive, a second NAS) doesn't
    if let Some(data) = u.disk {
        u.folders_on_disk = places
            .iter()
            .filter(|(root, _)| disk_space(root).is_some_and(|d| same_disk(d, data)))
            .fold(0, |bytes, (_, here)| u64::saturating_add(bytes, *here));
    }
    u.quota = accounts::quota_of(&st.data, &who.user);
    u.devices = st.accounts.lock().unwrap_or_else(PoisonError::into_inner).devices_of(&who.user).len() as u64;
    l.lock().unwrap_or_else(PoisonError::into_inner).usage = Some((Instant::now(), u.clone()));
    json(200, &json!(u))
}

/// The lighter copies of a user's videos on disk (each one's name, the content hash of the video it stands for, and size),
/// listed without the library locked (pushes and pulls go on meanwhile) and reused for [`USAGE_TTL`].
pub(crate) fn copy_names(st: &State, user: &str, l: &Mutex<UserLib>) -> Arc<Vec<(String, u64)>> {
    let cached = l.lock().unwrap_or_else(PoisonError::into_inner).copies.as_ref().filter(|(at, _)| at.elapsed() < USAGE_TTL).map(|(_, c)| c.clone());
    cached.unwrap_or_else(|| {
        let found = Arc::new(crate::stats::copies(&accounts::user_dir(&st.data, user).join("blobs")));
        l.lock().unwrap_or_else(PoisonError::into_inner).copies = Some((Instant::now(), found.clone()));
        found
    })
}

/// A user's library by kind, and what their videos take with the lighter copies the server keeps of them.
pub(crate) fn library_stats(st: &State, user: &str, l: &Mutex<UserLib>) -> (crate::stats::Tally, proto::VideoUsage) {
    let copies = copy_names(st, user, l);
    let l = l.lock().unwrap_or_else(PoisonError::into_inner);
    let tally = l.tally();
    (tally, crate::stats::video_usage(l.catalog(), &tally, &copies))
}

/// What the server is doing for this user right now: scanning their library folders, building previews
/// (of what was found there and of originals devices uploaded) and indexing their photos for search.
/// Cheap: it reads the progress the workers keep, so devices can ask every few seconds.
fn activity(st: &State, l: &Mutex<UserLib>, who: &Session) -> Resp {
    let s = st.folders.status(&who.user);
    let has_folders = accounts::read_users(&st.data).is_ok_and(|f| f.users.get(&who.user).is_some_and(|u| !u.folders.is_empty()));
    let scan = has_folders.then(|| proto::Scan {
        scanning: s.scanning,
        phase: s.phase.to_string(),
        done: s.done as u64,
        todo: s.todo as u64,
        files: s.files as u64,
        eta_secs: s.eta_secs,
        last_scan: s.last_scan,
        problems: (s.failed + s.errors.len() + st.ledger.unable(&who.user, crate::ledger::Kind::Previews)) as u64,
    });
    let (search, text, faces) = crate::vision::progress(st, l, &who.user);
    let video = st.video.progress(st, &who.user);
    // (what the user's other devices say they are working on: kept in memory by presence, gone when they go quiet)
    let devices = st.presence.peers(&who.user, who.device, Instant::now());
    // (which of these counts a device of theirs works off, not this server)
    let moved = st.vision.work.moved_names(&who.user);
    // (a device builds the previews: this server has no batch of its own to tell of, so what the library lacks is told, or
    // no other device would know that they wait: HB-1024)
    let theirs = st.vision.work.previews_moved(&who.user).then(|| crate::counts::tally(st, &who.user, crate::ledger::Kind::Previews)).flatten();
    let previews = match theirs {
        Some(t) => {
            // (a photo waiting to be built again is not done, though it has previews)
            let done = t.done.saturating_sub(st.vision.work.rebuilds_waiting(&who.user));
            proto::Progress { done: done as u64, total: (t.done + t.coming()) as u64, eta_secs: None }
        }
        None => proto::Progress { done: s.previews_done as u64, total: s.previews_total as u64, eta_secs: s.previews_eta_secs },
    };
    json(200, &json!(proto::Activity { scan, previews, search, text, faces, video, devices, moved }))
}

/// The files of one kind under `blobs/<kind>/<xx>/<hash>`.
fn blob_usage(blobs: &Path, kind: &str) -> proto::Files {
    let mut out = proto::Files::default();
    let Ok(prefixes) = std::fs::read_dir(blobs.join(kind)) else { return out };
    for prefix in prefixes.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) {
        let Ok(files) = std::fs::read_dir(prefix.path()) else { continue };
        for f in files.flatten() {
            if let Ok(m) = f.metadata()
                && m.is_file()
            {
                out.files += 1;
                out.bytes = out.bytes.saturating_add(m.len());
            }
        }
    }
    out
}

fn snapshot(st: &State, req: &Request, l: &Mutex<UserLib>, who: &Session, q: &str) -> Resp {
    let library = match st.accounts.lock().unwrap_or_else(PoisonError::into_inner).library_of(&who.user) {
        Ok(lib) => lib,
        Err(e) => return error(500, e),
    };
    // in pages (devices since paging); without `limit`, the whole library at once (older devices)
    if let Some(limit) = query(q, "limit").and_then(|v| v.parse::<usize>().ok()) {
        let page = l.lock().unwrap_or_else(PoisonError::into_inner).core.snapshot_page(query(q, "cursor"), limit.clamp(1, PULL_MAX));
        let page = page.map(|p| proto::Snapshot { library, ..p });
        let body = match page {
            Some(p) if query(q, "compact") == Some("1") => Some(lightcraft_catalog::sync::compact_page(p).and_then(|p| serde_json::to_vec(&p))),
            Some(p) => Some(serde_json::to_vec(&p)),
            None => None,
        };
        return match body {
            Some(Ok(body)) => big_json(req, body),
            Some(Err(e)) => error(500, e),
            None => error(410, "the library changed while it was read: read it again from the start"),
        };
    }
    let (seq, catalog) = l.lock().unwrap_or_else(PoisonError::into_inner).core.snapshot();
    let lib = Value::String(library).to_string();
    big_json(req, format!("{{\"library\":{lib},\"seq\":{seq},\"catalog\":{catalog}}}").into_bytes())
}

/// `GET /api/ops?since=N&limit=M&wait=S`: the ops after `N`. With `wait`, a pull that would bring nothing is held
/// until the user's library changes or `S` seconds pass ([`hold`]); every answer says the longest wait (`wait`), so a
/// device knows the server holds pulls (an older server answers at once and says nothing).
fn ops(st: &State, req: &Request, l: &Mutex<UserLib>, q: &str, held: &mut Duration) -> Resp {
    let since = query(q, "since").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let limit = query(q, "limit").and_then(|v| v.parse::<usize>().ok()).unwrap_or(1000).clamp(1, PULL_MAX);
    let wait = query(q, "wait").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).min(WAIT_MAX);
    if wait > 0 {
        let began = Instant::now();
        hold(st, l, since, Duration::from_secs(wait));
        *held = began.elapsed();
    }
    let shared = st.presets.lock().unwrap_or_else(PoisonError::into_inner).version();
    let mut l = l.lock().unwrap_or_else(PoisonError::into_inner);
    let presets = l.presets.version;
    let mut docs = l.docs.versions();
    if shared > 0 {
        docs.insert(crate::server_presets::NAME.to_string(), shared);
    }
    match l.core.since(since, limit) {
        Ok(Pull::Ops(ops)) => {
            let body = serde_json::to_vec(&proto::Ops {
                head: l.core.head(),
                ops,
                presets,
                docs,
                format: lightcraft_catalog::journal::SYNC_VERSION,
                wait: WAIT_MAX,
                hash: proto::HASH_XXH3,
            });
            drop(l);
            match body {
                Ok(body) => big_json(req, body),
                Err(e) => error(500, e),
            }
        }
        Ok(Pull::Gone) => error(410, "that is older than the server keeps: reload the library"),
        Err(e) => {
            log::error!("reading the log: {e}");
            error(500, e)
        }
    }
}

/// Hold a pull while there is nothing after `since`, until the library's bell rings ([`Bell`]) or `wait` passes. At
/// most half the requests the server answers at once are held (each holds a connection's thread and a place among
/// those requests); past that a pull is answered at once and the device asks again on its timer.
fn hold(st: &State, l: &Mutex<UserLib>, since: u64, wait: Duration) {
    let (bell, seen, _held) = {
        let l = l.lock().unwrap_or_else(PoisonError::into_inner);
        if l.core.head() > since {
            return;
        }
        let max = st.limits.requests.load(Ordering::Relaxed) / 2;
        if st.held.fetch_add(1, Ordering::SeqCst) >= max {
            st.held.fetch_sub(1, Ordering::SeqCst);
            return;
        }
        (l.bell.clone(), l.bell.rung(), Held(&st.held))
    };
    bell.wait(seen, Instant::now() + wait);
}

/// Why a push of an older build is not taken (the device shows it).
const OLD_APP: &str =
    "update the app on this device: its changes would remove edits a newer version made. They wait here and are sent after the update";

fn push(st: &State, req: &mut Request, l: &Mutex<UserLib>, who: &Session) -> Resp {
    let p: proto::Push = match read_json(req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    let mut l = l.lock().unwrap_or_else(PoisonError::into_inner);
    // (one that is behind pulls first: what it sends then is made on what the server has)
    if p.base == l.core.head() && l.core.loses_newer(p.format, &p.ops) {
        log::info!("{} device {}: an older app would undo what a newer one set", who.user, who.device);
        return error(426, OLD_APP);
    }
    match l.core.push(p.base, &p.ops) {
        Ok(head) => {
            l.bell.ring();
            log::debug!("{} device {}: {} op(s), head {head}", who.user, who.device, p.ops.len());
            // (a library folder the server may write in gets the changed photos' sidecars)
            st.writer.photos_changed(&who.user, &crate::writeback::sidecar_photos(&p.ops));
            json(200, &json!(proto::Head { head }))
        }
        Err(PushError::Behind { head }) => json(409, &json!(proto::Head { head })),
        Err(PushError::Rejected { index, error }) => {
            log::info!("{} device {}: refused op {index}: {error}", who.user, who.device);
            json(422, &json!(proto::Refused { index, error }))
        }
        Err(PushError::Storage(e)) => {
            log::error!("{}: writing the log: {e}", who.user);
            error(500, e)
        }
    }
}

fn put_presets(req: &mut Request, l: &Mutex<UserLib>) -> Resp {
    let p: proto::Presets = match read_json(req) {
        Ok(p) => p,
        Err(r) => return r,
    };
    if !p.presets.is_array() {
        return error(400, "`presets` must be an array");
    }
    let mut l = l.lock().unwrap_or_else(PoisonError::into_inner);
    if p.version != l.presets.version {
        // another device changed them first: get them, merge, put again
        return json(412, &serde_json::to_value(&l.presets).unwrap_or(Value::Null));
    }
    let next = proto::Presets { version: l.presets.version + 1, presets: p.presets };
    let body = serde_json::to_vec(&next).unwrap_or_default();
    if let Err(e) = lightcraft_catalog::safe_file::write_atomic(&l.dir.join("presets.json"), &body) {
        return error(500, format!("presets.json: {e}"));
    }
    l.presets = next;
    l.bell.ring();
    json(200, &json!({"version": l.presets.version}))
}

fn get_doc(l: &Mutex<UserLib>, name: &str) -> Resp {
    match l.lock().unwrap_or_else(PoisonError::into_inner).docs.get(name) {
        Some(doc) => json(200, &serde_json::to_value(&doc).unwrap_or(Value::Null)),
        None => error(404, format!("no document `{name}`")),
    }
}

fn put_doc(req: &mut Request, l: &Mutex<UserLib>, name: &str) -> Resp {
    if req.body_length().is_some_and(|n| n as u64 > crate::docs::MAX) {
        return error(413, format!("a document is at most {} bytes", crate::docs::MAX));
    }
    let doc: proto::Doc = match read_body(req, crate::docs::MAX)
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| error(400, format!("not the JSON this route takes: {e}"))))
    {
        Ok(d) => d,
        Err(r) => return r,
    };
    let mut l = l.lock().unwrap_or_else(PoisonError::into_inner);
    match l.docs.put(name, doc) {
        Ok(Ok(version)) => {
            l.bell.ring();
            json(200, &json!({"version": version}))
        }
        // another device wrote first: the answer is its document, to merge and put again
        Ok(Err(current)) => json(412, &serde_json::to_value(&current).unwrap_or(Value::Null)),
        Err(e) if e.starts_with("no document") => error(404, e),
        Err(e) if e.starts_with("storage:") => error(500, e),
        Err(e) => error(400, e),
    }
}

/// Where a photo file is kept: `blobs/<kind>/<first two digits>/<hash>`.
pub(crate) fn blob_path(dir: &Path, kind: &str, hash: &str) -> Option<PathBuf> {
    if !proto::BLOB_KINDS.contains(&kind) {
        return None;
    }
    let h = lightcraft_preview::Hash128::parse(hash)?.to_string();
    Some(dir.join(kind).join(h.get(..2)?).join(h))
}

/// `Range: bytes=a-b` / `bytes=a-` / `bytes=-n` → (start, end inclusive); `None`: not a range
/// this server serves (the whole file is sent).
pub(crate) fn range(v: &str, len: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = v.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let r = match (a.trim().parse::<u64>().ok(), b.trim().parse::<u64>().ok()) {
        (Some(a), Some(b)) if a <= b && a < len => Ok((a, b.min(len.saturating_sub(1)))),
        (Some(a), None) if b.trim().is_empty() && a < len => Ok((a, len - 1)),
        (None, Some(n)) if a.trim().is_empty() && n > 0 && len > 0 => Ok((len.saturating_sub(n), len - 1)),
        _ => Err(()),
    };
    Some(r)
}

/// An original kept in one of the user's library folders (still the file that was indexed).
fn folder_original(st: &State, l: &Mutex<UserLib>, user: &str, hash: &str) -> Option<std::fs::File> {
    folder_original_path(st, l, user, hash).and_then(|p| std::fs::File::open(p).ok())
}

/// Where a library folder keeps the original with this content, when it is there, unchanged and readable.
pub(crate) fn folder_original_path(st: &State, l: &Mutex<UserLib>, user: &str, hash: &str) -> Option<PathBuf> {
    let found: Vec<_> = {
        let l = l.lock().unwrap_or_else(PoisonError::into_inner);
        let ix = &l.index;
        ix.keys_of(hash)
            .iter()
            .filter_map(|k| Some((ix.root_of(k)?, ix.path_of(k)?, ix.files.get(k)?)))
            .map(|(r, p, e)| (r, p, e.size, e.mtime))
            .collect()
    };
    for (root, path, size, mtime) in &found {
        if crate::folders::unchanged(path, *size, *mtime) && crate::folders::within(root, path) && std::fs::File::open(path).is_ok() {
            return Some(path.clone());
        }
    }
    if !found.is_empty() {
        // changed or gone since the last scan: look again
        st.folders.request(user);
    }
    None
}

fn blob(st: &State, req: &mut Request, method: &Method, l: &Mutex<UserLib>, user: &str, kind: &str, hash: &str) -> Resp {
    // (the folder never changes: no waiting for the library's lock, which a push or a snapshot may hold a while)
    let dir = crate::accounts::user_dir(&st.data, user).join("blobs");
    let Some(path) = blob_path(&dir, kind, hash) else {
        return error(400, "not a photo file this server keeps (/api/blobs/original|smart|mini|video/<32 hex digits>)");
    };
    let hash = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    match method {
        Method::Head | Method::Get => {
            let mut f = match std::fs::File::open(&path) {
                Ok(f) => Some(f),
                Err(_) if kind == "original" => folder_original(st, l, user, &hash),
                Err(_) => None,
            };
            // a device shows a photo whose preview isn't built yet: build it before the rest, and say so
            if f.is_none() && matches!(kind, "smart" | "mini") && matches!(method, Method::Get) {
                match rush_preview(st, l, user, &dir, &hash) {
                    Some(PreviewState::Built) => f = std::fs::File::open(&path).ok(),
                    Some(state) => return preview_not_yet(state),
                    None => {}
                }
            }
            let Some(mut f) = f else {
                // an original may be part-way: say how far
                let part = match kind {
                    "original" => Some(part_path(&dir, &hash)),
                    "video" => Some(crate::video::part_of(&dir, &hash)),
                    _ => None,
                };
                let have = part.and_then(|p| std::fs::metadata(p).ok()).map_or(0, |m| m.len());
                return offset_error(404, "the server doesn't have this file yet", have);
            };
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            // by content: never changes
            let mut headers: Vec<Header> = [
                header("Content-Type", if kind == "video" { "video/mp4" } else { "application/octet-stream" }),
                header("Accept-Ranges", "bytes"),
                header("Cache-Control", "private, max-age=31536000, immutable"),
            ]
            .into_iter()
            .flatten()
            .collect();
            let (status, start, n) = match header_value(req, "Range").and_then(|v| range(v, len)) {
                Some(Ok((a, b))) => {
                    headers.extend(header("Content-Range", &format!("bytes {a}-{b}/{len}")));
                    (206, a, b - a + 1)
                }
                Some(Err(())) => {
                    headers.extend(header("Content-Range", &format!("bytes */{len}")));
                    return Response::new(StatusCode(416), headers, Box::new(std::io::empty()), Some(0), None);
                }
                None => (200, 0, len),
            };
            if start > 0 && f.seek(SeekFrom::Start(start)).is_err() {
                return error(500, "can't read the file");
            }
            let size = usize::try_from(n).ok();
            Response::new(StatusCode(status), headers, Box::new(f.take(n)), size, None)
        }
        Method::Put => {
            let _arriving = match make_room(st, user, req.body_length().map_or(0, |n| n as u64)) {
                Ok(a) => a,
                Err(r) => return r,
            };
            // what the file takes here, finished or not: an upload that breaks off leaves its bytes for the next try
            let part = if kind == "video" { crate::video::part_of(&dir, &hash) } else { part_path(&dir, &hash) };
            let taken = || [&path, &part].iter().filter_map(|p| std::fs::metadata(p).ok()).fold(0u64, |n, m| n.saturating_add(m.len()));
            let before = taken();
            let count = || st.sizes.add(user, taken().saturating_sub(before));
            if kind == "video" {
                let resp = crate::video::put(st, req, l, user, &dir, &hash, &path);
                count();
                return resp;
            }
            // `?previews=1` on an original: the device asks the server to build its previews
            let previews = kind == "original" && req.url().split_once('?').is_some_and(|(_, q)| query(q, "previews") == Some("1"));
            let missing = matches!(kind, "smart" | "mini") && crate::folders::previews_missing(&dir, &hash);
            let resp = put_blob(st, req, &dir, kind, &path, if kind == "original" { Check::Hash } else { Check::Magic }, None);
            count();
            if kind == "original" && resp.status_code().0 == 200 {
                // (an imports folder takes it)
                st.writer.file_uploads(user);
            }
            if matches!(kind, "smart" | "mini") && resp.status_code().0 == 200 {
                st.folders.arrived(st, user, &hash, kind == "mini", missing);
            }
            if previews && resp.status_code().0 == 200 {
                return json(200, &json!({"previews": st.folders.queue(st, user, hash, path).word()}));
            }
            resp
        }
        _ => error(405, "HEAD, GET or PUT"),
    }
}

/// Room for `incoming` more bytes of `user`'s, held until the returned value is dropped; `507` when they would go over
/// the user's storage limit ([`accounts::User::quota`]) or fill the server's disk.
pub(crate) fn make_room<'a>(st: &'a State, user: &str, incoming: u64) -> Result<crate::admin::Arriving<'a>, Resp> {
    let gb = |b: u64| format!("{:.1} GB", b as f64 / 1e9);
    st.sizes.reserve(&st.data, user, incoming, accounts::quota_of(&st.data, user), st.keep_free).map_err(|e| match e {
        NoRoom::Quota { used, quota } => {
            error(507, format!("over the storage limit: {} of {} used on the server; ask its admin for more room", gb(used), gb(quota)))
        }
        NoRoom::Disk => {
            log::warn!("{user}: refused {} to keep room on the disk", gb(incoming));
            error(507, "the server's disk is nearly full: ask its admin to make room")
        }
    })
}

/// A device asked for a preview that isn't there, for a photo whose original this server has (uploaded, or in a
/// library folder): have its previews built before the rest of the queue ([`crate::folders::Scanner::rush`]).
/// `None`: the server has no such original, so there is nothing to wait for.
pub(crate) fn rush_preview(st: &State, l: &Mutex<UserLib>, user: &str, dir: &Path, hash: &str) -> Option<PreviewState> {
    let original = blob_path(dir, "original", hash).filter(|p| p.is_file()).or_else(|| folder_original_path(st, l, user, hash))?;
    Some(st.folders.rush(st, user, hash.to_string(), original))
}

/// The answer to a preview that isn't there yet: `404` as for any file the server doesn't have, and in the body, which
/// devices from before it ignore, whether the server is making it (`queued`: ask again in a few seconds) or can't (`failed`).
pub(crate) fn preview_not_yet(state: PreviewState) -> Resp {
    let msg = match state {
        PreviewState::Failed => "the server can't make this preview",
        _ => "the server is making this preview",
    };
    let mut resp = json(404, &json!({"error": msg, "previews": state.word()}));
    if state == PreviewState::Queued {
        header("Retry-After", "3").into_iter().for_each(|h| resp.add_header(h));
    }
    resp
}

/// `POST /api/render` ([`proto::Render`]): the photo with this original, rendered with these edits and options.
fn render(st: &State, req: &mut Request, l: &Mutex<UserLib>, user: &str) -> Resp {
    let r: proto::Render = match read_json(req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (dir, data) = {
        let l = l.lock().unwrap_or_else(PoisonError::into_inner);
        (l.dir.join("blobs"), st.data.join("tmp"))
    };
    let Some(blob) = blob_path(&dir, "original", &r.hash) else {
        return error(400, "not a content hash (32 hex digits)");
    };
    let Some(original) = Some(blob).filter(|b| b.is_file()).or_else(|| folder_original_path(st, l, user, &r.hash)) else {
        return error(404, "the server doesn't have this photo's original");
    };
    let Some(_slot) = st.render.acquire(st.render.wait()) else {
        let mut resp = error(503, "the server is rendering other photos: try again in a minute");
        header("Retry-After", "60").into_iter().for_each(|h| resp.add_header(h));
        return resp;
    };
    match lightcraft_engine::guard::catch("rendering", || crate::render::render_file(&original, &data, &r)) {
        Ok(Ok(out)) => {
            let mut resp = bytes(200, out.content_type, out.bytes);
            header("X-LightCraft-Size", &format!("{}x{}", out.width, out.height)).into_iter().for_each(|h| resp.add_header(h));
            resp
        }
        Ok(Err(e)) | Err(e) => error(422, e),
    }
}

/// Where an original's unfinished upload is kept: the same file for every attempt, so a later one
/// can go on from it ([`put_blob`]). `gc` removes the ones nobody went back to.
pub(crate) fn part_path(dir: &Path, hash: &str) -> PathBuf {
    dir.join("tmp").join(format!("original-{hash}.part"))
}

/// `Content-Range: bytes first-last/total` of an upload: (first, last, total).
fn upload_range(v: &str) -> Option<(u64, u64, u64)> {
    let (r, total) = v.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = r.split_once('-')?;
    Some((first.trim().parse().ok()?, last.trim().parse().ok()?, total.trim().parse().ok()?))
}

/// An error that also tells the device where its unfinished upload of an original stands (in
/// the body, and as `Upload-Offset` for a `HEAD`, which has none).
fn offset_error(status: u16, msg: impl std::fmt::Display, offset: u64) -> Resp {
    let mut r = json(status, &json!({"error": msg.to_string(), "offset": offset}));
    if let Some(h) = header("Upload-Offset", &offset.to_string()) {
        r.add_header(h);
    }
    r
}

/// Marks an original's partial file as being written until dropped (one writer at a time).
struct Writing<'a> {
    set: &'a Mutex<std::collections::HashSet<PathBuf>>,
    path: PathBuf,
}

impl<'a> Writing<'a> {
    fn take(set: &'a Mutex<std::collections::HashSet<PathBuf>>, path: &Path) -> Option<Writing<'a>> {
        set.lock().unwrap_or_else(PoisonError::into_inner).insert(path.to_path_buf()).then(|| Writing { set, path: path.to_path_buf() })
    }
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.set.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.path);
    }
}

/// What the bytes of an upload have to be for the server to keep them.
pub(crate) enum Check<'a> {
    /// Hash to the file's name (an original).
    Hash,
    /// Hash to this digest (a lighter copy of a video: its bytes are not the original's).
    Digest(&'a str),
    /// Start like a LightCraft preview.
    Magic,
}

/// Looks at a received file before it is put in place (`Err`: refuse it, with this status); `Ok(Some(body))` drops the
/// file and answers `200` with the body, `Ok(None)` keeps it.
pub(crate) type Inspect<'a> = &'a mut dyn FnMut(&Path, u64) -> Result<Option<Value>, (u16, String)>;

/// `PUT /api/blobs/<kind>/<hash>`. A preview is taken whole or not at all. An original (or a video's lighter copy) is
/// streamed to `tmp/<kind>-<hash>.part` and hashed on the way; if the connection breaks, what
/// arrived stays, `HEAD` says how much (`Upload-Offset`), and a `PUT` with
/// `Content-Range: bytes <offset>-<last>/<total>` carries on from there. A plain `PUT` starts
/// over. Only the hash (the copy's digest, for a copy) decides whether the file is kept; `inspect` may still refuse it.
pub(crate) fn put_blob(st: &State, req: &mut Request, dir: &Path, kind: &str, path: &Path, check: Check, inspect: Option<Inspect>) -> Resp {
    let original = kind == "original" || kind == "video";
    let max = if original { BLOB_MAX } else { PREVIEW_MAX };
    let expected = req.body_length().map(|n| n as u64);
    if expected.is_some_and(|n| n > max) {
        return error(413, format!("larger than {max} bytes"));
    }
    // (the path's file name is the hash, normalized)
    let hash = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let tmp_dir = dir.join("tmp");
    let part = if kind == "video" {
        crate::video::part_of(dir, &hash)
    } else if original {
        part_path(dir, &hash)
    } else {
        match accounts::random_hex(8) {
            Ok(r) => tmp_dir.join(format!("{r}.part")),
            Err(e) => return error(500, e),
        }
    };
    let range = match header_value(req, "Content-Range").map(upload_range) {
        None => None,
        Some(Some(r)) if original => Some(r),
        Some(_) => return error(400, "Content-Range: bytes <first>-<last>/<total>, on an original or a lighter video"),
    };
    let _writing = if original {
        match Writing::take(&st.uploading, &part) {
            Some(w) => Some(w),
            None => {
                return offset_error(409, "this file is being uploaded by another request", std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0));
            }
        }
    } else {
        None
    };
    // the bytes of the unfinished upload that are here, if this request carries on from them
    let have = if original { std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) } else { 0 };
    let start = match range {
        None => 0,
        Some((first, last, total)) => {
            // (the whole rest of the file, in this one request)
            if total > max || last.checked_add(1) != Some(total) || first > last || expected != Some(last - first + 1) {
                return error(400, "Content-Range must name the rest of the file, as long as the body");
            }
            if first != have {
                return offset_error(409, format!("the server has {have} bytes of this file, not {first}"), have);
            }
            first
        }
    };
    let mut keep = false;
    let r = (|| -> Result<Option<Value>, (u16, String)> {
        let io = |e: std::io::Error| (500, e.to_string());
        std::fs::create_dir_all(&tmp_dir).map_err(io)?;
        // (both content hashes: a device names a file it hashed before HB-532 by the old one, and one after by the new)
        let mut hasher = lightcraft_preview::ContentHasher::both();
        let mut buf = vec![0u8; 1 << 20];
        let mut f = if start > 0 {
            // the first part is hashed again: the hash is of the whole file
            let mut old = std::fs::File::open(&part).map_err(io)?.take(start);
            loop {
                let n = old.read(&mut buf).map_err(io)?;
                if n == 0 {
                    break;
                }
                hasher.update(buf.get(..n).unwrap_or(&[]));
            }
            std::fs::OpenOptions::new().append(true).open(&part).map_err(io)?
        } else {
            std::fs::File::create(&part).map_err(io)?
        };
        let (mut total, mut got, mut head) = (start, 0u64, Vec::<u8>::new());
        let reader = req.as_reader();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    keep = original && f.sync_data().is_ok();
                    return Err((400, format!("reading the upload: {e}")));
                }
            };
            let chunk = buf.get(..n).unwrap_or(&[]);
            total += n as u64;
            got += n as u64;
            if total > max {
                return Err((413, format!("larger than {max} bytes")));
            }
            if head.len() < PREVIEW_MAGIC.len() {
                head.extend(chunk.iter().take(PREVIEW_MAGIC.len() - head.len()));
            }
            hasher.update(chunk);
            f.write_all(chunk).map_err(io)?;
        }
        // a body that ends before its Content-Length: the connection broke (the reader says
        // "end" then). An original keeps what arrived, for the device to resume from.
        if expected.is_some_and(|n| got != n) {
            keep = original && f.sync_data().is_ok();
            return Err((400, format!("the upload ended after {got} of {} bytes", expected.unwrap_or(0))));
        }
        match check {
            Check::Hash if !hasher.is(&hash) => return Err((422, "the file isn't the one its hash names".into())),
            Check::Digest(d) if !hasher.is(d) => return Err((422, "the file isn't the one its digest names".into())),
            Check::Magic if head != PREVIEW_MAGIC => return Err((422, "not a LightCraft preview".into())),
            _ => {}
        }
        f.sync_all().map_err(io)?;
        drop(f);
        if let Some(inspect) = inspect {
            // (a refused or dropped file is not kept for a resume: it was whole)
            if let Some(body) = inspect(&part, total)? {
                let _ = std::fs::remove_file(&part);
                return Ok(Some(body));
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        std::fs::rename(&part, path).map_err(io)?;
        if let Some(parent) = path.parent()
            && let Ok(d) = std::fs::File::open(parent)
        {
            let _ = d.sync_all();
        }
        Ok(None)
    })();
    match r {
        Ok(Some(body)) => json(200, &body),
        Ok(None) => {
            if kind == "mini" || kind == "smart" {
                // a photo that can be indexed for search now (its text is read from the smart preview)
                st.vision.wake();
            }
            json(200, &json!({}))
        }
        Err((status, msg)) => {
            if keep {
                // what is here is exactly what arrived: the next request goes on from it
                let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
                return offset_error(status, msg, have);
            }
            let _ = std::fs::remove_file(&part);
            error(status, msg)
        }
    }
}

fn mime(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

/// The web build (`cargo xtask web` → `target/web-site/`), cross-origin isolated like the dev server,
/// with its precompressed copies when the browser takes them.
fn web(st: &State, req: &Request, method: &Method, path: &str) -> Resp {
    if !matches!(method, Method::Get | Method::Head) {
        return error(405, "GET or HEAD");
    }
    let Some(root) = &st.web else { return error(404, "not found") };
    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };
    if rel.split('/').any(|c| c.is_empty() || c == "." || c == ".." || c.contains('\\') || c.contains(':')) {
        return error(404, "not found");
    }
    let accept = header_value(req, "Accept-Encoding").unwrap_or("");
    let accepts = |enc: &str| accept.split(',').any(|e| e.split(';').next().is_some_and(|n| n.trim().eq_ignore_ascii_case(enc)));
    let pick = [("br", ".br"), ("gzip", ".gz")].into_iter().find(|(enc, sfx)| accepts(enc) && root.join(format!("{rel}{sfx}")).is_file());
    let file = match pick {
        Some((_, sfx)) => root.join(format!("{rel}{sfx}")),
        None => root.join(rel),
    };
    let Ok(f) = std::fs::File::open(&file) else { return error(404, "not found") };
    let len = f.metadata().ok().and_then(|m| usize::try_from(m.len()).ok());
    let mut headers: Vec<Header> = [
        header("Content-Type", mime(rel)),
        header("Cache-Control", "no-cache"),
        header("Vary", "Accept-Encoding"),
        header("Cross-Origin-Opener-Policy", "same-origin"),
        header("Cross-Origin-Embedder-Policy", "require-corp"),
        header("Cross-Origin-Resource-Policy", "same-origin"),
        // never inside another site's page
        header("X-Frame-Options", "DENY"),
        header("Content-Security-Policy", "frame-ancestors 'none'"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Some((enc, _)) = pick {
        headers.extend(header("Content-Encoding", enc));
    }
    Response::new(StatusCode(200), headers, Box::new(f), len, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_and_paths() {
        assert_eq!(range("bytes=0-9", 100), Some(Ok((0, 9))));
        assert_eq!(range("bytes=90-", 100), Some(Ok((90, 99))));
        assert_eq!(range("bytes=-10", 100), Some(Ok((90, 99))));
        assert_eq!(range("bytes=50-500", 100), Some(Ok((50, 99))));
        assert_eq!(range("bytes=100-", 100), Some(Err(())));
        assert_eq!(range("bytes=9-0", 100), Some(Err(())));
        assert_eq!(range("bytes=-0", 0), Some(Err(())));
        assert_eq!(range("bytes=0-1,5-6", 100), None);
        assert_eq!(range("items=0-1", 100), None);
        let d = Path::new("/d");
        assert!(blob_path(d, "original", "../../etc/passwd").is_none());
        assert!(blob_path(d, "secret", "0123456789abcdef0123456789abcdef").is_none());
        assert_eq!(blob_path(d, "mini", "0123456789ABCDEF0123456789abcdef"), Some(PathBuf::from("/d/mini/01/0123456789abcdef0123456789abcdef")));
        assert_eq!(query("since=5&limit=9", "limit"), Some("9"));
    }

    /// A photo file is served while the library is busy. A push or a snapshot holds the library's
    /// lock for a while, and every blob request that queued behind it kept one of the server's
    /// places: they ran out, and the sync was answered `503` ("the server is busy"). (Before, each
    /// blob request took the lock only to find the folder, and the folder never changes.)
    #[test]
    fn a_photo_file_is_served_while_the_library_is_busy() {
        let root = std::env::temp_dir().join(format!("lc-blob-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data");
        crate::accounts::set_user(&data, "ann", "correct horse", false).unwrap();
        let mut cfg = crate::Config::new(data.clone(), "127.0.0.1:0");
        cfg.scan_interval = None;
        cfg.preview_threads = Some(1);
        let server = crate::Server::start(cfg).unwrap();
        let base = format!("http://{}", server.addr());
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
        let login = serde_json::json!({"user": "ann", "password": "correct horse", "device": "t"}).to_string();
        let mut reply = agent.post(&format!("{base}/api/login")).send(login.as_bytes()).unwrap();
        assert_eq!(reply.status().as_u16(), 200);
        let body = reply.body_mut().read_to_vec().unwrap();
        let token = serde_json::from_slice::<Value>(&body).unwrap()["token"].as_str().unwrap().to_string();
        // a preview the server keeps
        let hash = "0123456789abcdef0123456789abcdef";
        let file = blob_path(&crate::accounts::user_dir(&data, "ann").join("blobs"), "mini", hash).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"a preview").unwrap();
        // a push or a snapshot holds the library for a while
        let library = lib(&server.state, "ann").unwrap();
        let held = library.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let url = format!("{base}/api/blobs/mini/{hash}");
        let auth = format!("Bearer {token}");
        std::thread::spawn(move || {
            let status = agent.get(&url).header("Authorization", &auth).call().map(|r| r.status().as_u16());
            let _ = tx.send(status);
        });
        let answer = rx.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        assert_eq!(answer.ok().and_then(Result::ok), Some(200), "the preview waits for the library's lock");
        drop(server);
        let _ = std::fs::remove_dir_all(&root);
    }
}
