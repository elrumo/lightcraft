//! Search by description through the sync server: a device that can't run the model (the web
//! build, iOS) sends the sentence and gets photo ids back, a desktop that can run it may send the
//! server the vectors it computed (so nothing is computed twice), and the app learns whether the
//! server can search at all. All of it rides the sync transport: requests are queued here, any
//! host runs them as it runs the library's own (`Session::sync_tasks`), and the answers come back
//! through `Session::sync_done`. Without a host loop (CLI, MCP, tests) `wait` drives them inline.

use std::collections::HashSet;
use std::path::PathBuf;
use web_time::{Duration, Instant};

use lightcraft_catalog::PhotoId;
use lightcraft_vision::Key;
use serde_json::{Value, json};

use super::{Cluster, FaceRef, FaceSpec, IndexSpec, TextSpec, with_faces, with_index, with_text};
use crate::Session;
use crate::cloud_sync::{Body, Done, SyncState};

/// Vectors in one upload (`records × (16 + 2 × dim)` bytes: ~6 MB for SigLIP 2).
pub const SHARE_CHUNK: usize = 4000;
/// Photos' faces in one upload (296 bytes a face).
pub const SHARE_CHUNK_FACES: usize = 1000;
/// How long the server's people are trusted before they are asked for again.
const PEOPLE_TTL: Duration = Duration::from_secs(60);
/// Texts in one upload (a few KB each at most; usually a few hundred bytes).
pub const SHARE_CHUNK_TEXT: usize = 2000;
/// How long the server's answer to the status question is trusted.
const STATUS_TTL: Duration = Duration::from_secs(60);
/// Automatic sharing waits at least this long between runs.
const SHARE_EVERY: Duration = Duration::from_secs(60);

/// A request to the server beside the library's own sync, and what its answer is for.
#[derive(Debug)]
pub(crate) enum Aux {
    /// `GET /api/search/status`: can this server search, and how far along is it?
    Status,
    /// `GET /api/search?q=…` for the search numbered `seq`.
    Search { seq: u64, query: String },
    /// `GET /api/index/embeddings/keys`: what the server has, so only the rest is sent.
    Keys,
    /// `POST /api/index/embeddings`: one piece of the local index (`path`: the file sent).
    Upload { path: PathBuf, keys: Vec<Key> },
    /// `GET /api/index/text/keys`: the photos whose text the server has.
    TextKeys,
    /// `POST /api/index/text`: one piece of the text this device read.
    TextUpload { path: PathBuf, keys: Vec<Key> },
    /// `GET /api/index/faces/keys`: the photos the server has looked at for faces.
    FaceKeys,
    /// `POST /api/index/faces`: faces this device found, whole photos at a time.
    FaceUpload { path: PathBuf, keys: Vec<Key> },
    /// `GET /api/people/clusters`: the people the server's faces make.
    People,
    /// `DELETE /api/index/faces`: forget the faces the server found.
    FacesDelete,
    /// `DELETE /api/index/{embeddings|text|sensitive}`: forget what the server found for this user (`vision.reprocess`).
    Forget,
    /// `GET /api/sensitive`: the photos the server flagged as possibly sensitive.
    Sensitive,
    /// `PUT /api/work/settings`: which work this device takes from the server (a browser takes none).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Work,
}

/// A search the server answered, on its way to the view.
pub(crate) struct ServerHits {
    pub seq: u64,
    pub query: String,
    /// The hits, and how many of the first have the colours the query names (`None`: the server didn't use colours).
    pub result: Result<(Vec<(PhotoId, f32)>, Option<usize>), String>,
}

/// Sending the local index to the server.
#[derive(Default)]
pub(crate) struct Share {
    pub running: bool,
    /// What is sent: the vectors, and the text that was read.
    spec: Option<IndexSpec>,
    text: Option<TextSpec>,
    faces: Option<FaceSpec>,
    have: HashSet<Key>,
    /// Vectors and texts sent so far in this run.
    pub sent: usize,
    pub error: Option<String>,
    /// The indexes' sizes when this run started (what automatic sharing compares with).
    started_len: usize,
    started_text: usize,
    started_faces: usize,
}

/// What this device knows about the server's search.
#[derive(Default)]
pub(crate) struct Remote {
    /// The server's answer to `/api/search/status` (`None`: not asked or unreachable).
    pub status: Option<Value>,
    status_at: Option<Instant>,
    probing: bool,
    pub arrived: Vec<ServerHits>,
    /// The newest search that was sent to the server and hasn't been answered.
    pub pending_seq: Option<u64>,
    pub share: Share,
    /// The index sizes that were last sent completely.
    shared_len: usize,
    shared_text: usize,
    shared_faces: usize,
    /// The people the server's faces make, as of when it was asked last.
    pub people: Option<(Instant, std::sync::Arc<Vec<Cluster>>)>,
    people_asked: Option<Instant>,
    /// Bumped when a new answer arrives (what a view caches by).
    pub people_rev: u64,
    share_at: Option<Instant>,
    /// The photos the server flagged as possibly sensitive.
    pub sensitive: super::sensitive::ServerFlags,
}

impl Remote {
    /// The server can search by description (whether or not its model is installed yet).
    pub fn supported(&self) -> bool {
        self.status.as_ref().and_then(|s| s["available"].as_bool()) == Some(true)
    }

    /// The server can search now.
    pub fn ready(&self) -> bool {
        // (a server that only has text, read by itself or sent by a desktop, still answers with
        // the photos that have the words)
        let on = |v: &Value| v.as_bool() == Some(true);
        self.supported()
            && self
                .status
                .as_ref()
                .is_some_and(|s| on(&s["installed"]) || on(&s["text"]["installed"]) || s["text"]["indexed"].as_u64().unwrap_or(0) > 0)
    }

    /// The server has worked out the colours of some of this user's photos (it needs no model for that), so it can answer a
    /// search for colours even when it can't search by description.
    pub fn colors_ready(&self) -> bool {
        self.supported() && self.status.as_ref().is_some_and(|s| s["colors"]["analysed"].as_u64().unwrap_or(0) > 0)
    }

    /// The server can say which photos are like one (an older server can't), and has described some of them.
    pub fn finds_similar(&self) -> bool {
        self.supported() && self.status.as_ref().is_some_and(|s| s["similar"].as_bool() == Some(true) && s["indexed"].as_u64().unwrap_or(0) > 0)
    }

    /// The server finds the faces in this user's photos (an admin turned it on).
    pub fn faces_enabled(&self) -> bool {
        self.supported() && self.status.as_ref().is_some_and(|s| s["faces"]["enabled"].as_bool() == Some(true))
    }

    /// Whether the server answered when it was last asked (`None`: not asked yet).
    pub fn answers(&self) -> Option<bool> {
        self.status_at.map(|_| self.status.is_some())
    }

    /// Takes `status` as the server's answer (tests of the UI).
    pub fn set_status(&mut self, status: Option<Value>) {
        self.status = status;
        self.status_at = Some(Instant::now());
    }

    pub fn share_json(&self) -> Value {
        json!({"running": self.share.running, "sent": self.share.sent, "error": self.share.error})
    }
}

/// `%xx`-escapes everything but unreserved characters (a query string value).
pub(crate) fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(super) fn why(d: &Done) -> String {
    let said = serde_json::from_str::<Value>(&d.body).ok().and_then(|v| v["error"].as_str().map(str::to_string));
    match (d.status, said) {
        (0, _) => format!("can't reach the server: {}", d.body),
        (404, _) => "this server is too old to search by description: update it".into(),
        (_, Some(e)) => e,
        (s, None) => format!("the server answered {s}"),
    }
}

impl Session {
    /// Whether this library is signed in to a server (the token is there).
    pub(crate) fn vision_signed_in(&self) -> bool {
        self.sync.as_ref().is_some_and(|st| !st.config.token.is_empty())
    }

    /// Queue a request beside the library's own sync. It goes out with the next
    /// [`Session::sync_tasks`]; its answer reaches [`Session::vision_server_done`].
    pub(super) fn vision_aux(&mut self, method: &'static str, path: &str, body: Body, aux: Aux) -> Result<(), String> {
        let st = self.sync.as_mut().filter(|st| !st.config.token.is_empty()).ok_or("this library isn't signed in to a server")?;
        queue(st, method, path, body, aux);
        Ok(())
    }

    /// Runs what is queued, here and now (native hosts without a frame loop: CLI, MCP, tests).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn vision_drive(&mut self) {
        // (each round runs what the last one queued: uploads follow one another)
        for _ in 0..10_000 {
            let tasks: Vec<_> = self.sync.as_mut().map(|st| st.aux_ready.drain(..).collect()).unwrap_or_default();
            if tasks.is_empty() {
                break;
            }
            for t in tasks {
                let done = crate::cloud_sync::run(&t);
                self.sync_done(done);
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn vision_drive(&mut self) {}

    /// Ask the server whether it can search (when this hasn't been asked lately).
    pub fn vision_probe_server(&mut self) {
        if !self.vision_signed_in() || self.vision.remote.probing {
            return;
        }
        if self.vision.remote.status_at.is_some_and(|t| t.elapsed() < STATUS_TTL) {
            return;
        }
        if self.vision_aux("GET", "/api/search/status", Body::Empty, Aux::Status).is_ok() {
            self.vision.remote.probing = true;
        }
    }

    /// Ask the server for the best matches of `query`: the view is set when the answer arrives
    /// ([`Session::vision_poll`]), or here with `wait`.
    pub(crate) fn vision_server_search(&mut self, query: &str, limit: usize, wait: bool) -> Result<serde_json::Value, String> {
        self.vision.search_seq += 1;
        let seq = self.vision.search_seq;
        let path = format!("/api/search?q={}&limit={limit}", percent_encode(query));
        self.vision_aux("GET", &path, Body::Empty, Aux::Search { seq, query: query.to_string() })?;
        self.vision.remote.pending_seq = Some(seq);
        if !wait && self.vision.background {
            return Ok(json!({"query": query, "status": "searching", "source": "server"}));
        }
        // no frame loop to run it (CLI, MCP, tests): here and now
        self.vision_drive();
        let hits = std::mem::take(&mut self.vision.remote.arrived);
        let Some(done) = hits.into_iter().find(|h| h.seq == seq) else {
            return Err("the server didn't answer".into());
        };
        let (found, colored) = done.result?;
        Ok(self.apply_ids(&done.query, &found, "server", colored))
    }

    /// Send the server the vectors it doesn't have (`vision.share`). Only what the server's
    /// library holds is kept, and only for the same model. With `wait` this returns when done.
    pub fn vision_share(&mut self, wait: bool) -> Result<Value, String> {
        if self.vision.remote.share.running {
            return Err("the search data is already being sent".into());
        }
        // what there is to send: vectors, and the text that was read
        let vectors = self.vision.spec_only().ok().map(|(model, dim)| IndexSpec { path: self.vision_index_path(&model), model, dim });
        let len = match &vectors {
            Some(spec) => with_index(&self.vision.shared, spec, |ix| ix.len())?,
            None => 0,
        };
        let text = self
            .vision
            .reader_provider()
            .ok()
            .filter(|_| self.vision.text)
            .map(|(_, engine)| TextSpec { path: self.vision_text_path(&engine), engine });
        let text_len = match &text {
            Some(spec) => with_text(&self.vision.shared, spec, |ix| ix.len())?,
            None => 0,
        };
        let faces = self
            .vision
            .finder_provider()
            .ok()
            .filter(|_| self.vision.faces && self.vision.remote.faces_enabled())
            .map(|(_, engine)| FaceSpec { path: self.vision_faces_path(&engine), engine });
        let faces_len = match &faces {
            Some(spec) => with_faces(&self.vision.shared, spec, |ix| ix.photos())?,
            None => 0,
        };
        if len == 0 && text_len == 0 && faces_len == 0 {
            return Err("nothing to send yet: index the photos first (`vision.index`)".into());
        }
        let share = &mut self.vision.remote.share;
        *share = Share {
            running: true,
            spec: vectors.filter(|_| len > 0),
            text: text.filter(|_| text_len > 0),
            faces: faces.filter(|_| faces_len > 0),
            started_len: len,
            started_text: text_len,
            started_faces: faces_len,
            ..Default::default()
        };
        let started = if len > 0 { self.vision_aux("GET", "/api/index/embeddings/keys", Body::Empty, Aux::Keys) } else { self.share_text_start() };
        if let Err(e) = started {
            self.vision.remote.share.running = false;
            return Err(e);
        }
        if wait {
            self.vision_drive();
        }
        Ok(self.vision.remote.share_json())
    }

    /// An answer to a request queued by [`Session::vision_aux`].
    pub(crate) fn vision_server_done(&mut self, st: &mut SyncState, aux: Aux, d: &Done) {
        match aux {
            Aux::Status => {
                let r = &mut self.vision.remote;
                r.probing = false;
                r.status_at = Some(Instant::now());
                r.status = if d.ok() {
                    serde_json::from_str(&d.body).ok()
                } else if d.status == 404 {
                    // a server from before search: it can't
                    Some(json!({"available": false}))
                } else {
                    None
                };
                // (remembered: a server that doesn't answer later is still the one that does it, or doesn't)
                if r.status.is_some() {
                    let finds = r.faces_enabled();
                    self.server_people_said(&st.config.server, &st.config.user, finds);
                }
            }
            Aux::Search { seq, query } => {
                if self.vision.remote.pending_seq == Some(seq) {
                    self.vision.remote.pending_seq = None;
                }
                let result = if d.ok() { self.server_hits(&d.body) } else { Err(why(d)) };
                self.vision.remote.arrived.push(ServerHits { seq, query, result });
            }
            Aux::Keys => self.share_keys(st, d),
            Aux::TextKeys => self.share_text_keys(st, d),
            Aux::FaceKeys => self.share_face_keys(st, d),
            Aux::People => self.people_arrived(d),
            Aux::Sensitive => self.sensitive_arrived(d),
            Aux::Work => {
                if !d.ok() {
                    log::warn!("telling the server which work this device takes: {}", why(d));
                }
            }
            Aux::Forget => {
                if !d.ok() {
                    log::warn!("asking the server to forget what it found: {}", why(d));
                }
                // (its counts are asked for again at once)
                self.vision.remote.status_at = None;
            }
            Aux::FacesDelete => {
                if !d.ok() {
                    log::warn!("asking the server to forget the faces: {}", why(d));
                }
                self.vision.remote.people = None;
                self.vision.remote.people_rev += 1;
            }
            Aux::Upload { path, keys } => {
                let _ = std::fs::remove_file(&path);
                if !d.ok() {
                    self.share_failed(why(d));
                    return;
                }
                let r = &mut self.vision.remote;
                r.share.sent += keys.len();
                // (what the server skipped counts as handled too: it would be skipped again)
                r.share.have.extend(keys);
                self.share_next(st);
            }
            Aux::TextUpload { path, keys } => {
                let _ = std::fs::remove_file(&path);
                if !d.ok() {
                    self.share_failed(why(d));
                    return;
                }
                let r = &mut self.vision.remote;
                r.share.sent += keys.len();
                r.share.have.extend(keys);
                self.share_next_text(st);
            }
            Aux::FaceUpload { path, keys } => {
                let _ = std::fs::remove_file(&path);
                if !d.ok() {
                    self.share_failed(why(d));
                    return;
                }
                let r = &mut self.vision.remote;
                r.share.sent += keys.len();
                r.share.have.extend(keys);
                self.share_next_faces(st);
            }
        }
    }

    /// The server's hits as photos this device has.
    fn server_hits(&self, body: &str) -> Result<(Vec<(PhotoId, f32)>, Option<usize>), String> {
        let v: Value = serde_json::from_str(body).map_err(|e| format!("the server's answer isn't what was expected: {e}"))?;
        let ids = v["ids"].as_array().ok_or("the server's answer has no photos")?;
        let scores = v["scores"].as_array().map(Vec::as_slice).unwrap_or_default();
        // (`colors`: the colour names the server put first, `colorHits` how many photos have them; an older server, or one
        // that hasn't looked at the photos yet, sends none)
        let colored = v["colors"].as_array().is_some_and(|c| !c.is_empty()).then(|| v["colorHits"].as_u64().unwrap_or(0) as usize);
        let hits = ids
            .iter()
            .enumerate()
            .filter_map(|(i, id)| {
                let id = PhotoId(id.as_u64()?);
                // (a photo another device added that this one hasn't pulled yet isn't shown)
                self.catalog.photo(id)?;
                Some((id, scores.get(i).and_then(Value::as_f64).unwrap_or(0.0) as f32))
            })
            .collect();
        Ok((hits, colored))
    }

    fn share_failed(&mut self, e: String) {
        log::warn!("sending the search data: {e}");
        let share = &mut self.vision.remote.share;
        share.running = false;
        share.error = Some(e);
    }

    /// The server's keys arrived: send what it lacks.
    fn share_keys(&mut self, st: &mut SyncState, d: &Done) {
        if !d.ok() {
            return self.share_failed(why(d));
        }
        let Ok(v) = serde_json::from_str::<Value>(&d.body) else { return self.share_failed("the server's answer isn't what was expected".into()) };
        let Some(spec) = self.vision.remote.share.spec.clone() else { return };
        let (model, dim) = (v["model"].as_str().unwrap_or_default(), v["dim"].as_u64().unwrap_or(0) as usize);
        if model != spec.model || dim != spec.dim {
            return self.share_failed(format!("the server searches with {model}, not {}: nothing was sent", spec.model));
        }
        self.vision.remote.share.have = v["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str().and_then(Key::from_hex)).collect();
        self.share_next(st);
    }

    /// Sends the next piece of the local index, or ends the run.
    fn share_next(&mut self, st: &mut SyncState) {
        let Some(spec) = self.vision.remote.share.spec.clone() else { return };
        let have = std::mem::take(&mut self.vision.remote.share.have);
        let exported = with_index(&self.vision.shared, &spec, |ix| {
            let bytes = ix.export(|k| have.contains(k), SHARE_CHUNK);
            // the keys in it, to count as handled once sent
            let rec = lightcraft_vision::store::KEY_LEN + 2 * ix.dim();
            let keys: Vec<Key> =
                bytes.get(lightcraft_vision::store::HEADER_LEN..).unwrap_or_default().chunks_exact(rec).filter_map(Key::read).collect();
            (bytes, keys)
        });
        self.vision.remote.share.have = have;
        let (bytes, keys) = match exported {
            Ok(x) => x,
            Err(e) => return self.share_failed(e),
        };
        if keys.is_empty() {
            let r = &mut self.vision.remote;
            r.shared_len = r.share.started_len;
            r.share.have.clear();
            // (then the text that was read, if there is any)
            if let Err(e) = self.share_text_start() {
                self.share_failed(e);
            }
            return;
        }
        let dir = self.library.as_ref().filter(|l| l.on_disk).map_or_else(std::env::temp_dir, |l| l.dir.join("search"));
        let path = dir.join(format!("sending-{}.part", crate::vision::next_id()));
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &bytes)) {
            return self.share_failed(format!("{}: {e}", path.display()));
        }
        queue(st, "POST", "/api/index/embeddings", Body::File(path.to_string_lossy().into_owned()), Aux::Upload { path, keys });
    }

    /// Starts sending the text that was read (when there is any): asks the server what it has. Ends
    /// the run when there is none.
    fn share_text_start(&mut self) -> Result<(), String> {
        if self.vision.remote.share.text.is_none() {
            return self.share_faces_start();
        }
        self.vision_aux("GET", "/api/index/text/keys", Body::Empty, Aux::TextKeys)
    }

    /// Starts sending the faces that were found (when there are any): asks the server what it has.
    /// Ends the run when there are none.
    fn share_faces_start(&mut self) -> Result<(), String> {
        if self.vision.remote.share.faces.is_none() {
            let r = &mut self.vision.remote;
            r.share.running = false;
            r.shared_text = r.share.started_text;
            r.shared_faces = r.share.started_faces;
            return Ok(());
        }
        self.vision_aux("GET", "/api/index/faces/keys", Body::Empty, Aux::FaceKeys)
    }

    /// The server's face keys arrived: send what it lacks.
    fn share_face_keys(&mut self, st: &mut SyncState, d: &Done) {
        if !d.ok() {
            return self.share_failed(why(d));
        }
        let Ok(v) = serde_json::from_str::<Value>(&d.body) else { return self.share_failed("the server's answer isn't what was expected".into()) };
        let Some(spec) = self.vision.remote.share.faces.clone() else { return };
        let engine = v["engine"].as_str().unwrap_or_default();
        if engine != spec.engine {
            return self.share_failed(format!("the server finds faces with {engine}, not {}: nothing was sent", spec.engine));
        }
        self.vision.remote.share.have = v["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str().and_then(Key::from_hex)).collect();
        self.share_next_faces(st);
    }

    /// Sends the next piece of the faces that were found, or ends the run.
    fn share_next_faces(&mut self, st: &mut SyncState) {
        let Some(spec) = self.vision.remote.share.faces.clone() else { return };
        let have = std::mem::take(&mut self.vision.remote.share.have);
        let exported = with_faces(&self.vision.shared, &spec, |ix| {
            let bytes = ix.export(|k| have.contains(k), SHARE_CHUNK_FACES);
            let keys = lightcraft_vision::faces::index::FaceIndex::exported_keys(&bytes);
            (bytes, keys)
        });
        self.vision.remote.share.have = have;
        let (bytes, keys) = match exported {
            Ok(x) => x,
            Err(e) => return self.share_failed(e),
        };
        if keys.is_empty() {
            let r = &mut self.vision.remote;
            r.share.running = false;
            r.shared_text = r.share.started_text;
            r.shared_faces = r.share.started_faces;
            return;
        }
        let dir = self.library.as_ref().filter(|l| l.on_disk).map_or_else(std::env::temp_dir, |l| l.dir.join("search"));
        let path = dir.join(format!("sending-{}.part", crate::vision::next_id()));
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &bytes)) {
            return self.share_failed(format!("{}: {e}", path.display()));
        }
        queue(st, "POST", "/api/index/faces", Body::File(path.to_string_lossy().into_owned()), Aux::FaceUpload { path, keys });
    }

    /// Asks the server for the people its faces make, unless it was asked lately; the answer is
    /// [`Session::vision_server_done`]'s. `wait` runs the request here (no frame loop to do it).
    pub(crate) fn vision_fetch_people(&mut self, wait: bool) {
        let r = &self.vision.remote;
        let stale = r.people.as_ref().is_none_or(|(at, _)| at.elapsed() >= PEOPLE_TTL);
        let asking = r.people_asked.is_some_and(|at| at.elapsed() < PEOPLE_TTL);
        if !r.faces_enabled() || !self.vision_signed_in() || (!stale && !wait) || (asking && !wait) {
            return;
        }
        if self.vision_aux("GET", "/api/people/clusters", Body::Empty, Aux::People).is_ok() {
            self.vision.remote.people_asked = Some(Instant::now());
            if wait {
                self.vision_drive();
            }
        }
    }

    /// The server's people arrived: as clusters of faces of photos this device has.
    pub(super) fn people_arrived(&mut self, d: &Done) {
        self.vision.remote.people_asked = None;
        if !d.ok() {
            log::warn!("asking the server for the people: {}", why(d));
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(&d.body) else { return };
        let clusters: Vec<Cluster> = v["clusters"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let members: Vec<FaceRef> = c["members"]
                    .as_array()?
                    .iter()
                    .filter_map(|m| {
                        let m = m.as_array()?;
                        let photo = self.catalog.photo(PhotoId(m.first()?.as_u64()?))?;
                        let f = |i: usize| m.get(i).and_then(Value::as_f64).map(|x| x as f32);
                        Some(FaceRef {
                            key: Key::of(&crate::media::content_key(photo)),
                            index: u8::try_from(m.get(1)?.as_u64()?).ok()?,
                            rect: [f(2)?, f(3)?, f(4)?, f(5)?],
                            score: f(6)?,
                        })
                    })
                    .collect();
                // (the server names a person by its best face, which can be on a photo this device has not got yet, and no
                // face of theirs here has that id: a person is named by the best face of those that are here, which the
                // id a list showed finds again by any face they have, whichever way the server groups them next)
                let id = members.first()?.id();
                Some(Cluster { id, members, centroid: Vec::new() })
            })
            .collect();
        let r = &mut self.vision.remote;
        r.people = Some((Instant::now(), std::sync::Arc::new(clusters)));
        r.people_rev += 1;
    }

    /// Asks the server to forget the faces it found (when it is finding any for this user).
    pub(crate) fn vision_forget_remote_faces(&mut self, wait: bool) -> bool {
        if !self.vision.remote.faces_enabled() || self.vision_aux("DELETE", "/api/index/faces", Body::Empty, Aux::FacesDelete).is_err() {
            return false;
        }
        if wait {
            self.vision_drive();
        }
        true
    }

    /// The server's text keys arrived: send what it lacks.
    fn share_text_keys(&mut self, st: &mut SyncState, d: &Done) {
        if !d.ok() {
            return self.share_failed(why(d));
        }
        let Ok(v) = serde_json::from_str::<Value>(&d.body) else { return self.share_failed("the server's answer isn't what was expected".into()) };
        let Some(spec) = self.vision.remote.share.text.clone() else { return };
        let engine = v["engine"].as_str().unwrap_or_default();
        if engine != spec.engine {
            return self.share_failed(format!("the server reads text with {engine}, not {}: nothing was sent", spec.engine));
        }
        self.vision.remote.share.have = v["keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str().and_then(Key::from_hex)).collect();
        self.share_next_text(st);
    }

    /// Sends the next piece of the text that was read, or ends the run.
    fn share_next_text(&mut self, st: &mut SyncState) {
        let Some(spec) = self.vision.remote.share.text.clone() else { return };
        let have = std::mem::take(&mut self.vision.remote.share.have);
        let exported = with_text(&self.vision.shared, &spec, |ix| {
            let bytes = ix.export(|k| have.contains(k), SHARE_CHUNK_TEXT);
            let keys: Vec<Key> = ix.keys().filter(|k| !have.contains(k)).take(SHARE_CHUNK_TEXT).copied().collect();
            (bytes, keys)
        });
        self.vision.remote.share.have = have;
        let (bytes, keys) = match exported {
            Ok(x) => x,
            Err(e) => return self.share_failed(e),
        };
        if keys.is_empty() {
            self.vision.remote.shared_text = self.vision.remote.share.started_text;
            if let Err(e) = self.share_faces_start() {
                self.share_failed(e);
            }
            return;
        }
        let dir = self.library.as_ref().filter(|l| l.on_disk).map_or_else(std::env::temp_dir, |l| l.dir.join("search"));
        let path = dir.join(format!("sending-{}.part", crate::vision::next_id()));
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &bytes)) {
            return self.share_failed(format!("{}: {e}", path.display()));
        }
        queue(st, "POST", "/api/index/text", Body::File(path.to_string_lossy().into_owned()), Aux::TextUpload { path, keys });
    }

    /// Frame-loop upkeep for the server side: learn whether the server can search, apply the
    /// answers that arrived, and send the local vectors when the user asked for that.
    pub(crate) fn vision_server_poll(&mut self, out: &mut super::VisionPolled) {
        if self.vision_signed_in() {
            self.vision_probe_server();
            self.vision_fetch_sensitive(false);
        }
        self.vision_helper_upkeep();
        for done in std::mem::take(&mut self.vision.remote.arrived) {
            // only the newest search counts: an older one is already out of date
            if done.seq != self.vision.search_seq {
                continue;
            }
            match done.result {
                Ok((hits, colored)) => {
                    self.apply_ids(&done.query, &hits, "server", colored);
                    out.changed = true;
                }
                Err(e) => out.messages.push(e),
            }
        }
        let r = &self.vision.remote;
        let due = self.vision.share_with_server
            && self.vision_signed_in()
            && r.supported()
            && !r.share.running
            && (self.vision.indexed() > r.shared_len
                || self.vision.text_indexed() > r.shared_text
                || (self.vision.faces && r.faces_enabled() && self.vision.faces_scanned() > r.shared_faces))
            && r.share_at.is_none_or(|t| t.elapsed() >= SHARE_EVERY);
        if due {
            self.vision.remote.share_at = Some(Instant::now());
            if let Err(e) = self.vision_share(false) {
                log::debug!("sending the search data: {e}");
            }
        }
    }
}

/// Queues `aux`'s request to go out with the next [`Session::sync_tasks`].
fn queue(st: &mut SyncState, method: &'static str, path: &str, body: Body, aux: Aux) {
    let task = st.http(method, path, body, None);
    st.aux.insert(task.id(), aux);
    st.aux_ready.push_back(task);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_escaped_for_a_url() {
        assert_eq!(percent_encode("a dog on a beach"), "a%20dog%20on%20a%20beach");
        assert_eq!(percent_encode("猫 & dog?=#"), "%E7%8C%AB%20%26%20dog%3F%3D%23");
        assert_eq!(percent_encode("plain-text_1.~"), "plain-text_1.~");
        assert_eq!(percent_encode(""), "");
    }

    #[test]
    fn an_answer_is_explained_in_words() {
        let d = |status: u16, body: &str| Done { id: 1, status, body: body.into() };
        assert!(why(&d(0, "connection refused")).contains("can't reach the server"));
        assert!(why(&d(404, "{}")).contains("too old"));
        assert_eq!(
            why(&d(503, r#"{"error":"the search model is not installed on this server"}"#)),
            "the search model is not installed on this server"
        );
        assert_eq!(why(&d(500, "oops")), "the server answered 500");
    }

    #[test]
    fn a_server_that_cannot_search_is_not_ready() {
        let mut r = Remote::default();
        assert!(!r.supported() && !r.ready());
        r.status = Some(json!({"available": true, "installed": false}));
        assert!(r.supported() && !r.ready());
        r.status = Some(json!({"available": true, "installed": true}));
        assert!(r.supported() && r.ready());
        r.status = Some(json!({"available": false}));
        assert!(!r.supported() && !r.ready());
    }
}

#[cfg(target_arch = "wasm32")]
impl Session {
    /// A browser processes no parts for its server.
    pub fn vision_helper_parts(&self) -> &[String] {
        &[]
    }

    /// A browser can't be a processing unit.
    pub fn vision_helper_set(&mut self, _parts: &[String]) -> Result<Value, String> {
        Err("a browser can't process photos for the server".into())
    }

    pub fn vision_helper_once(&mut self, _part: &str) -> Result<Value, String> {
        Err("a browser can't process photos for the server".into())
    }

    pub fn vision_helper_set_paused(&mut self, _paused: &[String]) -> Result<Value, String> {
        Err("a browser can't process photos for the server".into())
    }

    pub fn vision_helper_set_usage(&mut self, _usage: &str) -> Result<Value, String> {
        Err("a browser can't process photos for the server".into())
    }

    pub fn vision_helper_set_conditions(&mut self, _conditions: super::HelperConditions) -> Value {
        self.vision_helper_status()
    }

    pub fn vision_helper_status(&self) -> Value {
        json!({"parts": [], "running": false, "supported": false})
    }

    pub(super) fn vision_helper_upkeep(&mut self) {}
}
