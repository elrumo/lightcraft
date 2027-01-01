//! LightCraft sync server: each user's library — photos, edits, albums, presets — shared by
//! their devices (the desktop app, the web build it serves at `/`, later iOS). Self-hosted, one
//! binary; see `docs/sync.md`.
//!
//! The server decodes photos only to build previews of library folders' photos and to search by
//! description ([`vision`]). It keeps the single order of every device's changes
//! ([`lightcraft_catalog::sync::ServerCore`]: each push is validated by applying it to the
//! user's catalog, all or nothing), the photo files by content hash (originals and the smart and
//! mini previews devices build), the presets document, and who may sign in. Plain HTTP: put it
//! behind a TLS reverse proxy (Caddy) or a private network (Tailscale).
//!
//! ```text
//! <data>/users.json                       users: argon2 password hash, library id
//! <data>/search.json                      { enabled }: search by description on or off (admin page)
//! <data>/server-presets.json              presets shared with every user, built-ins hidden for all (admin page)
//! <data>/video.json                       lighter videos: on or off, codec, size, quality, who encodes (admin page)
//! <data>/users/<name>/library/            the op log (catalog.log)
//! <data>/users/<name>/blobs/<kind>/<xx>/<hash>   original | smart | mini | video (a clip's lighter copy)
//! <data>/users/<name>/video/<hash>.json   what became of a clip: its copy's record, "already efficient", or why it failed
//! <data>/users/<name>/presets.json        { version, presets }
//! <data>/users/<name>/devices.json        signed-in devices (token hashes, id spaces)
//! <data>/users/<name>/folders.json        the user's library folders as last scanned
//! <data>/users/<name>/shares.json         album links (tokens, passwords' hashes)
//! <data>/users/<name>/processing.json     photos the server couldn't work on: why, how often it tried, the skipped ones
//! <data>/processing/                      the photos being worked on right now (what a crash was on)
//! ```
//!
//! **Album links** ([`shares`]): a page of an album for anyone with its link, no account — by day, a page per
//! photo, a slideshow, Download All ([`zip`]), optionally a password, optionally a form through which visitors
//! add photos ([`guest`], [`multipart`]). **Storage limits** ([`accounts::User::quota`]) cap what the server keeps
//! for a user: uploads over one are refused with `507`.
//!
//! **Library folders** ([`folders`]): photo folders already on the server, given to a user by an
//! admin, are read in place — never copied, moved or written — and their photos join the user's
//! library like any other (the server builds their previews and serves their originals).
//!
//! Users, devices and library folders are managed from the command line (`lightcraft-server
//! user …`, `folder …`) or the admin page at `/admin` ([`admin`]).
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod accounts;
pub mod admin;
pub mod ai;
pub mod api;
pub mod brand;
pub mod colors;
pub mod companions;
pub mod cors;
mod counts;
pub mod discovery;
pub mod docs;
pub mod folders;
pub mod gc;
pub mod guest;
pub mod http;
pub mod integrity;
pub mod ledger;
pub mod limits;
pub mod multipart;
mod pass;
pub mod presence;
mod processing;
pub mod render;
pub mod sensitive;
pub mod server_presets;
pub mod shares;
mod stats;
pub mod switch;
pub mod telemetry;
pub mod throttle;
pub mod usage;
pub mod video;
pub mod vision;
pub mod work;
pub mod writeback;
pub mod zip;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize};
use std::sync::{Arc, Mutex};

/// The largest id space (ids stay below 2^53: exact in JavaScript). Devices get the ones below
/// it; it is the server's own ([`folders::SPACE`]).
pub const MAX_SPACE: u32 = (1 << 21) - 1;

pub struct Config {
    /// Where everything is kept.
    pub data: PathBuf,
    /// `host:port` to listen on.
    pub listen: String,
    /// The web build to serve at `/` (`cargo xtask web` → `target/web-site/`).
    pub web: Option<PathBuf>,
    /// Requests answered at once (more get `503`; the health check always answers; `None`: what the
    /// admin page set, else automatic, see [`limits`]). How long connections may stall and how many
    /// there can be: [`http::Limits`].
    pub max_requests: Option<usize>,
    /// Scan every user's library folders this often (`None`: at start and on demand only).
    pub scan_interval: Option<std::time::Duration>,
    /// Threads building previews of photos found in library folders (`None`: as for `max_requests`).
    pub preview_threads: Option<usize>,
    /// Threads the decodes, develops and models share (`None`: as for `max_requests`).
    pub threads: Option<usize>,
    /// Where the search model's files are (default `<data>/models/siglip2`).
    pub vision_dir: Option<PathBuf>,
    /// A model to search with instead of SigLIP 2 from `vision_dir` (tests).
    pub embedder: Option<Arc<dyn lightcraft_vision::Embedder>>,
    /// A reader of the text in photos instead of PP-OCRv6 from `<vision_dir>/ocr` (tests).
    pub text_reader: Option<Arc<dyn lightcraft_vision::TextReader>>,
    /// A face finder instead of YuNet and SFace from `<vision_dir>/faces` (tests).
    pub face_finder: Option<Arc<dyn lightcraft_vision::FaceEngine>>,
    /// A sensitive-content classifier instead of the model in the model folder (tests).
    pub classifier: Option<Arc<dyn lightcraft_vision::Classifier>>,
    /// Renders at once for devices that export on the server ([`render`]; `None`: as for `max_requests`).
    pub render_threads: Option<usize>,
    /// How long a render waits for a free place before the device is told to try again (`None`: 45 s).
    pub render_wait: Option<std::time::Duration>,
    /// Sites whose pages may call the API from a browser (`https://photos.example.com`; `*`: any),
    /// for a web build served from somewhere else than this server ([`cors`]). Empty: none.
    pub cors_origins: Vec<String>,
    /// Makes the lighter copies of videos when the server does it itself ([`video`]; `None`: the pure-Rust software
    /// encoder). Tests give a fake.
    pub video_encoder: Option<Arc<dyn video::VideoEncoder>>,
    /// The server's own video encoding runs at the lowest priority (default). A thread at the lowest priority gets almost
    /// no time on a machine other work has saturated, so tests that need an encode to finish there turn it off.
    pub video_low_priority: bool,
    /// How long a photo that couldn't be worked on waits for its second and its third try ([`ledger`]).
    pub retry_after: [std::time::Duration; 2],
    /// A user's devices that do work for the server and haven't asked for any for this long count as away (`None`: ten
    /// minutes, see [`work`]).
    pub device_away: Option<std::time::Duration>,
    /// Where the anonymous heartbeat goes, and how long the first one waits (`None`: [`telemetry::endpoint`], which is
    /// nowhere in a build that isn't official or when the owner set `LIGHTCRAFT_TELEMETRY=0`, and a minute). Tests.
    pub telemetry_url: Option<String>,
    pub telemetry_first: Option<std::time::Duration>,
    /// Bytes to keep free on the disk that holds `data`: an upload that would leave less is refused (`507`), so uploads
    /// never fill the disk the libraries are written to.
    pub keep_free: u64,
}

/// [`Config::keep_free`] unless said otherwise.
pub const KEEP_FREE: u64 = 512 << 20;

impl Config {
    /// Serve `data` on `listen`: no web build, the limits the admin page set or automatic ones,
    /// library folders scanned every 15 minutes.
    pub fn new(data: impl Into<PathBuf>, listen: impl Into<String>) -> Config {
        Config {
            data: data.into(),
            listen: listen.into(),
            web: None,
            max_requests: None,
            scan_interval: Some(std::time::Duration::from_secs(15 * 60)),
            preview_threads: None,
            threads: None,
            vision_dir: None,
            embedder: None,
            text_reader: None,
            face_finder: None,
            classifier: None,
            render_threads: None,
            render_wait: None,
            cors_origins: Vec::new(),
            video_encoder: None,
            video_low_priority: true,
            retry_after: ledger::WAITS,
            device_away: None,
            telemetry_url: None,
            telemetry_first: None,
            keep_free: KEEP_FREE,
        }
    }
}

/// What every request thread shares.
pub struct State {
    pub(crate) data: PathBuf,
    pub(crate) web: Option<PathBuf>,
    /// The address served (shown on the admin page).
    pub(crate) listen: String,
    /// The one-time code that creates the first admin from `/admin` (while there is none).
    pub(crate) setup: Mutex<Option<String>>,
    pub(crate) setup_tries: AtomicU32,
    pub(crate) accounts: Mutex<accounts::Accounts>,
    /// What the admin page shows of each user's photo files ([`admin::Sizes`]).
    pub(crate) sizes: admin::Sizes,
    pub(crate) libs: Mutex<HashMap<String, Arc<Mutex<api::UserLib>>>>,
    /// Pulls being held open for a change (`GET /api/ops?wait=`), bounded by half of [`limits::Limits::requests`].
    pub(crate) held: AtomicUsize,
    /// Visitors of album links being answered with something slow (a picture to render, photos they add): at most
    /// [`shares::visitors_max`], so people without an account never take every place devices need.
    pub(crate) visitors: AtomicUsize,
    /// Bytes uploads leave free on the disk ([`Config::keep_free`]).
    pub(crate) keep_free: u64,
    /// Library folder scans and preview building.
    pub(crate) folders: folders::Scanner,
    /// Search by description: the model and each user's index.
    pub(crate) vision: vision::Search,
    /// Renders for devices ([`render`]).
    pub(crate) render: render::Slots,
    /// How much of the machine the work above may take.
    pub(crate) limits: limits::Limits,
    /// Failed sign-ins (password guessing).
    pub(crate) throttle: Mutex<throttle::Throttle>,
    /// Which sites' pages may call the API.
    pub(crate) cors: cors::Cors,
    /// Every user's album links, by token ([`shares`]).
    pub(crate) shares: Mutex<shares::Index>,
    /// Sidecars to write and uploads to file in writable library folders ([`writeback`]).
    pub(crate) writer: writeback::Writer,
    /// The unfinished uploads being written right now (one writer per file).
    pub(crate) uploading: Mutex<std::collections::HashSet<PathBuf>>,
    /// The presets shared with every user ([`server_presets`]).
    pub(crate) presets: Mutex<server_presets::ServerPresets>,
    /// What the server takes of the machine and what each device asks of it ([`usage`]).
    pub(crate) usage: usage::Usage,
    /// Checks of users' originals for files cut short ([`integrity`]).
    pub(crate) checker: integrity::Checker,
    /// The lighter copies of videos: settings, queue, the server's own encoding ([`video`]).
    pub(crate) video: video::Videos,
    /// The photos that couldn't be worked on, and the ones being worked on now ([`ledger`]).
    pub(crate) ledger: ledger::Ledger,
    /// How far each kind of work is with each user's photos, as last counted ([`counts`]).
    pub(crate) surveys: counts::Surveys,
    /// When the server started.
    pub(crate) began: std::time::Instant,
    /// Which of a user's devices shows which photo ([`presence`]).
    pub(crate) presence: presence::Presence,
    /// Short-lived encrypted AI jobs waiting for a paired Mac.
    pub(crate) ai: ai::Jobs,
}

/// A running server.
pub struct Server {
    http: Option<http::Server>,
    addr: SocketAddr,
    /// The library folder scanner and preview builders.
    workers: Vec<std::thread::JoinHandle<()>>,
    state: Arc<State>,
}

impl Server {
    /// Listen and serve on a background thread.
    pub fn start(cfg: Config) -> Result<Server, String> {
        accounts::make_data_dir(&cfg.data)?;
        accounts::check_data_dir(&cfg.data)?;
        let fixed = limits::Values { threads: cfg.threads, previews: cfg.preview_threads, renders: cfg.render_threads, requests: cfg.max_requests };
        let lim = limits::Limits::new(Some(&cfg.data), limits::Machine::this(), fixed);
        let now = lim.effective();
        log::info!(
            "limits: {} CPU threads, {} previews, {} renders and {} requests at once",
            lim.threads_now(),
            now.previews,
            now.renders,
            now.requests
        );
        let http_limits = http::Limits { active: lim.requests.clone(), ..http::Limits::default() };
        let bound = http::Server::bind(&cfg.listen, http_limits).map_err(|e| format!("can't listen on {}: {e}", cfg.listen))?;
        let addr = bound.addr();
        let setup = if accounts::has_admin(&cfg.data) { None } else { admin::new_setup_code() };
        if let Some(code) = &setup {
            let at = if addr.ip().is_unspecified() { format!("http://<this server>:{}", addr.port()) } else { format!("http://{addr}") };
            log::warn!("no admin yet: open {at}/admin (or your domain's /admin) and enter the setup code {code}");
        }
        let vision_dir = cfg.vision_dir.clone().unwrap_or_else(|| cfg.data.join("models").join("siglip2"));
        let links = shares::Index::load(&cfg.data);
        let shared_presets = server_presets::ServerPresets::load(&cfg.data);
        let data_dir = cfg.data.clone();
        let state = Arc::new(State {
            vision: vision::Search::new(vision_dir, cfg.embedder)
                .with_data(&cfg.data, cfg.device_away)
                .with_reader(cfg.text_reader)
                .with_finder(cfg.face_finder)
                .with_classifier(cfg.classifier),
            accounts: Mutex::new(accounts::Accounts::new(&cfg.data)),
            sizes: admin::Sizes::default(),
            listen: addr.to_string(),
            setup: Mutex::new(setup),
            setup_tries: AtomicU32::new(0),
            data: cfg.data,
            web: cfg.web,
            libs: Mutex::new(HashMap::new()),
            held: AtomicUsize::new(0),
            visitors: AtomicUsize::new(0),
            keep_free: cfg.keep_free,
            folders: folders::Scanner::new(cfg.scan_interval),
            render: render::Slots::new(now.renders, cfg.render_wait.unwrap_or(std::time::Duration::from_secs(45))),
            limits: lim,
            throttle: Mutex::new(throttle::Throttle::default()),
            uploading: Mutex::new(std::collections::HashSet::new()),
            cors: cors::Cors::new(&cfg.cors_origins),
            shares: Mutex::new(links),
            writer: writeback::Writer::new(),
            presets: Mutex::new(shared_presets),
            usage: usage::Usage::new(),
            checker: integrity::Checker::default(),
            video: video::Videos::new(&data_dir, cfg.video_encoder, cfg.video_low_priority),
            presence: presence::Presence::new(&data_dir),
            ledger: ledger::Ledger::new(&data_dir, cfg.retry_after),
            surveys: counts::Surveys::default(),
            began: std::time::Instant::now(),
            ai: ai::Jobs::default(),
        });
        // (paused before the restart: still paused)
        state.folders.pause(state.vision.switch.work_paused(ledger::Kind::Previews.key()));
        state.video.pause(state.vision.switch.work_paused(ledger::Kind::Video.key()));
        // (counted now, so the admin page has the numbers by the time anyone opens it)
        state.sizes.refresh(&state.data);
        let st = state.clone();
        let http = bound.serve(Arc::new(move |req: &mut http::Request| api::handle(&st, req)))?;
        let mut workers = Vec::new();
        let s = state.clone();
        workers.push(std::thread::Builder::new().name("lc-scan".into()).spawn(move || folders::run_scanner(&s)).map_err(|e| e.to_string())?);
        let s = state.clone();
        workers.push(std::thread::Builder::new().name("lc-vision".into()).spawn(move || vision::run(&s)).map_err(|e| e.to_string())?);
        let s = state.clone();
        workers.push(std::thread::Builder::new().name("lc-writeback".into()).spawn(move || writeback::run(&s)).map_err(|e| e.to_string())?);
        let s = state.clone();
        workers.push(std::thread::Builder::new().name("lc-video".into()).spawn(move || video::run(&s)).map_err(|e| e.to_string())?);
        let s = state.clone();
        workers.push(std::thread::Builder::new().name("lc-count".into()).spawn(move || counts::run(&s)).map_err(|e| e.to_string())?);
        state.usage.sample();
        let s = state.clone();
        workers.push(std::thread::Builder::new().name("lc-usage".into()).spawn(move || s.usage.run()).map_err(|e| e.to_string())?);
        if let Some(url) = cfg.telemetry_url.or_else(telemetry::endpoint) {
            log::info!("anonymous telemetry is on ({}_TELEMETRY=0 turns it off): see docs/self-hosting.md", brand::PRODUCT.to_uppercase());
            let (s, first) = (state.clone(), cfg.telemetry_first);
            workers.push(
                std::thread::Builder::new().name("lc-telemetry".into()).spawn(move || telemetry::run(&s, &url, first)).map_err(|e| e.to_string())?,
            );
        }
        // (as many as the limit may ever be: the ones over it wait, see `folders::run_previews`)
        for i in 0..state.limits.machine.max().previews.max(now.previews) {
            let s = state.clone();
            let t = std::thread::Builder::new().name(format!("lc-previews-{i}")).spawn(move || folders::run_previews(&s));
            workers.push(t.map_err(|e| e.to_string())?);
        }
        Ok(Server { http: Some(http), addr, workers, state })
    }

    /// The first-run setup code, while the server has no admin (tests; it is also logged).
    pub fn setup_code(&self) -> Option<String> {
        self.state.setup.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Take a render's place until the returned value is dropped (tests: a busy server).
    pub fn hold_render_slot(&self) -> Option<impl Drop + '_> {
        self.state.render.acquire(std::time::Duration::ZERO)
    }

    /// What the last (or current) scan of a user's library folders did (tests, the admin page).
    pub fn folder_status(&self, user: &str) -> folders::Status {
        folders::status_of(&self.state, user)
    }

    /// Scan a user's library folders soon.
    pub fn scan(&self, user: &str) {
        self.state.folders.request(user);
    }

    /// The next lighter-video job of `user`'s for `who` (what a Mac helper's claim route will call; tests).
    pub fn next_video_job(&self, user: &str, who: video::Worker) -> Option<video::Job> {
        self.state.video.next_job(&self.state, user, who)
    }

    /// A worker could not do `job`: the clip is listed as failed until an admin retries.
    pub fn fail_video_job(&self, job: &video::Job, why: video::Failure) {
        self.state.video.fail(&self.state, job, why);
    }

    /// A worker says it is done with a clip and names the digest of the copy it uploaded: what the server holds of it.
    pub fn finish_video_job(&self, user: &str, hash: &str, digest: &str) -> Result<video::Mark, String> {
        self.state.video.finish(user, hash, digest)
    }

    /// Look for photos to index for search now (tests; it happens by itself as previews arrive).
    pub fn index_for_search(&self) {
        self.state.vision.wake();
    }

    /// Serve until the process ends.
    pub fn wait(mut self) {
        if let Some(h) = self.http.take() {
            h.wait();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // (stops answering first: a request in flight may still need the workers)
        drop(self.http.take());
        self.state.folders.shut_down();
        self.state.vision.shut_down();
        self.state.writer.shut_down();
        self.state.usage.shut_down();
        self.state.checker.shut_down();
        self.state.video.shut_down();
        self.state.surveys.shut_down();
        for t in self.workers.drain(..) {
            let _ = t.join();
        }
        self.state.ledger.save(true);
    }
}
