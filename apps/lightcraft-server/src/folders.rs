//! Library folders: a user's photo folders on the server, read in place.
//!
//! An admin gives a user folders that are already on the server — a NAS share, a backup disk,
//! years of `2019/Holidays/…` — and they stay exactly where they are (`lightcraft-server folder
//! add ann /photos/ann`, or the admin page). The server walks them, adds each photo it finds to
//! the user's library, so every device sees it in its folder ([`Photo::server_path`]) and can put
//! it in albums, builds its smart and mini previews, and serves its original straight from the
//! folder when a device asks for it. Nothing in the folders is ever written, moved or deleted:
//! mount them read-only.
//!
//! - **The library is the reference** for which file is which photo (`server_path`); the index
//!   (`users/<name>/folders.json`) only remembers each file's size, time and content hash, so a
//!   file that didn't change isn't read again, and which photo it became.
//! - **Scans** run at start, every [`Scanner::interval`], and on demand (the admin page,
//!   `lightcraft-server scan`). A new file becomes a photo, with what its XMP sidecar (or the
//!   raw's own XMP) says: rating, label, keywords, title, Lightroom edits. A file that moved keeps
//!   its photo (same content, its old place gone); one changed in place keeps its photo and edits
//!   and gets new previews; a file a device uploaded already becomes that photo's place. A sidecar
//!   that changed since the scan last read it (Lightroom edited the photo) is read again: what it
//!   states replaces the photo's rating, metadata and develop settings, as on a device's Read
//!   Metadata from File.
//! - **Nothing is taken away by a scan.** A file that disappears keeps its photo (its original
//!   can't be downloaded until it's back); a folder that is missing, or empty when it had photos
//!   (an unmounted disk), is skipped, never read as everything deleted. A photo removed from the
//!   library on a device isn't added back, unless its file changes.
//! - **Untrusted files**: decoding runs under a panic guard, files larger than [`SCAN_MAX`] are
//!   skipped (so are those over [`FILE_MAX`] unless they are TIFFs that can be read in part: a
//!   Photoshop file of several GB is mostly layers), symbolic links aren't followed, depth is bounded.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, UNIX_EPOCH};

use lightcraft_engine::catalog::sync::original_path;
use lightcraft_engine::catalog::sync::proto::Files;
use lightcraft_engine::catalog::{MediaKind, Op, Photo, PhotoId, Source};
use lightcraft_engine::sidecar::{self, SidecarData, SidecarNaming};
use serde::{Deserialize, Serialize};

use crate::State;
use crate::accounts::{self, LibraryFolder};
use crate::api::UserLib;

/// The index of a user's library folders, in their folder.
pub const INDEX: &str = "folders.json";
/// Left in a user's folder by `lightcraft-server scan` while the server runs: scan them soon.
pub const REQUEST: &str = "scan.request";
/// In a user's folder while their previews are being built again ([`Scanner::rebuild_all`]): when that was asked for (unix
/// seconds). A restart goes on with the previews older than that; it goes once none is waiting.
const REBUILD: &str = "previews-rebuild.json";
/// The id space of the photos the server adds (no device is given it).
pub const SPACE: u32 = crate::MAX_SPACE;
/// Larger files aren't read whole (nor accepted from guests); a scan reads a TIFF in part past this.
pub const FILE_MAX: u64 = 2 << 30;
/// Larger files aren't read as photos at all.
const SCAN_MAX: u64 = 64 << 30;
/// Files up to this size are read once for their hash and description; larger ones are hashed
/// as they stream and read again only when they're new.
const READ_WHOLE: u64 = 256 << 20;
/// Holds the memory of a big file being read: one at a time (the scan's and the previews' alike).
static BIG: Mutex<()> = Mutex::new(());
/// Folder depth followed at most, and photo files listed per user at most.
const DEPTH_MAX: usize = 64;
const FILES_MAX: usize = 5_000_000;
/// Files read before their changes go to the library.
const BATCH: usize = 100;
const BATCH_TIME: Duration = Duration::from_secs(10);
/// How often the index is saved during a long scan.
const SAVE_EVERY: Duration = Duration::from_secs(30);
/// Folders never descended into: NAS bookkeeping and recycle bins (and every hidden one).
const SKIP_DIRS: [&str; 6] = ["@eaDir", "#recycle", "#snapshot", "$RECYCLE.BIN", "lost+found", "System Volume Information"];

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the index knows about one photo file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub size: u64,
    /// Modification time, nanoseconds since 1970.
    pub mtime: u64,
    /// Content hash (empty when the file couldn't be read).
    pub hash: String,
    /// The photo this file is (or was, until it was removed from the library).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub photo: Option<u64>,
    /// Not found by the last scan (its folder was there).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub missing: bool,
    /// Why it isn't a photo or has no previews (tried again when the file changes, and once
    /// each time the server starts).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Its XMP sidecar's modification time when the scan last read it (`None`: no sidecar).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidecar: Option<u64>,
}

/// A user's library folders as last scanned.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Index {
    /// By path: the library folder's name, then the path inside it (`Photos/2024/a.jpg`).
    pub files: BTreeMap<String, Entry>,
    /// Where each library folder is, by name.
    pub roots: BTreeMap<String, String>,
    /// The entries' sidecar times are recorded. An index written before they were has none: its
    /// next scan only notes them, so an old sidecar never replaces an edit made on a device.
    pub sidecars: bool,
    /// The photos imported from Lightroom sidecars were looked at for what imports before 2026-10-10 left wrong (a white read on
    /// the wrong scale, a turned photo's crop on the other axis: [`sidecar::repair_op`]). An index without it has its next scan
    /// do it once.
    pub lightroom_repaired: bool,
    #[serde(skip)]
    by_hash: HashMap<String, Vec<String>>,
}

impl Index {
    /// The index in a user's folder (a damaged one reads as empty: it is only a cache, the next
    /// scan reads every file again and finds each one's photo by its place).
    pub fn load(user_dir: &Path) -> Index {
        let path = user_dir.join(INDEX);
        let mut ix: Index = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                log::error!("{} is damaged ({e}): the next scan reads every file again", path.display());
                Index::default()
            }),
            Err(_) => Index::default(),
        };
        ix.reindex();
        ix
    }

    pub fn save(&self, user_dir: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        let path = user_dir.join(INDEX);
        lightcraft_engine::catalog::safe_file::write_atomic(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub(crate) fn reindex(&mut self) {
        self.by_hash.clear();
        for (k, e) in &self.files {
            if !e.missing && !e.hash.is_empty() {
                self.by_hash.entry(e.hash.clone()).or_default().push(k.clone());
            }
        }
    }

    /// Where file `key` is on this server.
    pub fn path_of(&self, key: &str) -> Option<PathBuf> {
        let (root, rest) = key.split_once('/')?;
        let mut p = PathBuf::from(self.roots.get(root)?);
        for c in rest.split('/') {
            if c.is_empty() || c == "." || c == ".." {
                return None;
            }
            p.push(c);
        }
        Some(p)
    }

    /// The files holding content `hash`, with the size and time they were indexed with.
    pub fn originals(&self, hash: &str) -> Vec<(PathBuf, u64, u64)> {
        let keys = self.by_hash.get(hash).map(Vec::as_slice).unwrap_or(&[]);
        keys.iter().filter_map(|k| Some((self.path_of(k)?, self.files.get(k)?))).map(|(p, e)| (p, e.size, e.mtime)).collect()
    }

    /// The keys of the files holding content `hash`.
    pub fn keys_of(&self, hash: &str) -> &[String] {
        self.by_hash.get(hash).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Has a photo file with content `hash` (the server needs no upload of it).
    pub fn has(&self, hash: &str) -> bool {
        self.by_hash.contains_key(hash)
    }

    /// The photo files the last scan found, by library folder (its name): how many, and the bytes
    /// they take. A file that has gone missing isn't counted: its photo stays in the library, but
    /// nothing is left on the disk.
    pub fn folder_files(&self) -> BTreeMap<&str, Files> {
        let mut by_folder: BTreeMap<&str, Files> = BTreeMap::new();
        for (key, e) in self.files.iter().filter(|(_, e)| !e.missing) {
            let folder = key.split_once('/').map_or("", |(folder, _)| folder);
            let f = by_folder.entry(folder).or_default();
            *f = f.plus(Files { files: 1, bytes: e.size });
        }
        by_folder
    }

    /// Every photo file in the library folders ([`Index::folder_files`] added up): what they take
    /// on the server's disks, though the server only reads them.
    pub fn folder_total(&self) -> Files {
        self.folder_files().values().fold(Files::default(), |all, f| all.plus(*f))
    }
}

/// Nanoseconds since 1970 of a file's modification time (0 when unknown).
pub(crate) fn mtime_of(m: &std::fs::Metadata) -> u64 {
    m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Is `path` still the file the index saw (same size and time, a file, not a link)?
pub fn unchanged(path: &Path, size: u64, mtime: u64) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == size && mtime_of(&m) == mtime)
}

/// What a scan did, and is doing (the admin page shows it).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub scanning: bool,
    /// This scan reads every file again, changed or not ([`Scanner::request_full`]), not only the new and changed ones.
    pub full: bool,
    /// What the scan is doing: `listing` (finding photo files; `files` counts up), `reading`
    /// (hashing and importing the new ones: `done` of `todo`), `finishing`; empty when idle.
    pub phase: &'static str,
    /// Seconds since this scan started, and the time left reading (once the rate is known).
    pub elapsed_secs: u64,
    pub eta_secs: Option<u64>,
    /// Scans finished since the server started.
    pub scans: u64,
    /// Files read so far / to read in this scan.
    pub done: usize,
    pub todo: usize,
    /// Photo files in the folders.
    pub files: usize,
    /// Of the files read: new photos, moved ones, changed ones, files a device had uploaded,
    /// files that aren't photos LightCraft reads (or couldn't be read).
    pub added: usize,
    pub moved: usize,
    pub changed: usize,
    pub linked: usize,
    /// Photos whose XMP sidecar changed (another app edited them) and was read again.
    pub sidecars: usize,
    pub failed: usize,
    /// Indexed files not found any more.
    pub missing: usize,
    /// Previews waiting to be built; of this batch of previews, the ones built (or failed) and
    /// the total, and the time left (once the rate is known).
    pub previews: usize,
    pub previews_done: usize,
    pub previews_total: usize,
    pub previews_eta_secs: Option<u64>,
    /// Previews built per minute in this batch, the space they take so far (bytes) and the
    /// estimate for the whole batch (once the rate is known).
    pub previews_per_min: Option<u64>,
    pub previews_bytes: u64,
    pub previews_bytes_total: Option<u64>,
    /// Building previews is paused (for every user), and the photos of the library folders that have previews / are photos
    /// in the library (counted in the background, so `None` at first).
    pub previews_paused: bool,
    /// The batch being built replaces previews that are there ([`Scanner::rebuild_all`]), not only the missing ones.
    pub previews_rebuilding: bool,
    pub previews_have: Option<usize>,
    pub previews_photos: Option<usize>,
    /// The last batch of previews that finished since the server started: how many, and when (unix seconds).
    pub previews_last_done: Option<usize>,
    pub previews_last_at: Option<u64>,
    /// The photo files being built right now (their paths).
    pub previews_building: Vec<String>,
    /// The ones that couldn't be built.
    pub preview_errors: Vec<String>,
    /// When the last scan ended (unix seconds).
    pub last_scan: Option<u64>,
    /// Folders that couldn't be read, and the first few files that couldn't.
    pub errors: Vec<String>,
    #[serde(skip)]
    started: Option<Instant>,
    #[serde(skip)]
    read_started: Option<Instant>,
}

/// Seconds left at the rate so far, once there's enough to tell (a few items and a few seconds).
fn eta(started: Instant, done: usize, total: usize) -> Option<u64> {
    let secs = started.elapsed().as_secs_f64();
    if done < 3 || secs < 3.0 {
        return None;
    }
    let left = secs / done as f64 * total.saturating_sub(done) as f64;
    left.is_finite().then(|| left.round() as u64)
}

/// A file found in a library folder.
#[derive(Clone, Debug)]
struct Found {
    key: String,
    path: PathBuf,
    size: u64,
    mtime: u64,
    /// Its XMP sidecar's modification time (`None`: no sidecar).
    sidecar: Option<u64>,
}

/// List the photo files under `root` (named `name`), without following links, leaving out what
/// `ignore` names (see [`lightcraft_engine::import::is_ignored`]) and everything inside it.
fn walk(name: &str, root: &Path, ignore: &[String], out: &mut Vec<Found>, errors: &mut Vec<String>, stop: &AtomicBool, tick: &mut dyn FnMut(usize)) {
    let mut stack = vec![(root.to_path_buf(), name.to_string(), 0usize)];
    while let Some((dir, key, depth)) = stack.pop() {
        if stop.load(Ordering::Relaxed) || out.len() >= FILES_MAX {
            return;
        }
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) => {
                errors.push(format!("{}: {e}", dir.display()));
                continue;
            }
        };
        for e in rd.flatten() {
            // (a name that isn't UTF-8 can't be shown or found again by its path: skipped)
            let Some(n) = e.file_name().to_str().map(str::to_string) else { continue };
            if n.starts_with('.') || SKIP_DIRS.contains(&n.as_str()) || lightcraft_engine::import::is_ignored(ignore, &n) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            let k = format!("{key}/{n}");
            if ft.is_dir() {
                if depth < DEPTH_MAX {
                    stack.push((e.path(), k, depth + 1));
                }
            } else if ft.is_file()
                && lightcraft_engine::import::is_supported(Path::new(&n))
                && let Ok(m) = e.metadata()
                && !is_xsym(&e.path(), m.len())
            {
                let sidecar = sidecar::find_sidecar(&e.path().to_string_lossy(), SidecarNaming::Stem).and_then(|p| sidecar::modified(&p));
                out.push(Found { key: k, path: e.path(), size: m.len(), mtime: mtime_of(&m), sidecar });
                if out.len().is_multiple_of(250) {
                    tick(out.len());
                }
            }
        }
        tick(out.len());
    }
}

/// A macOS symbolic link copied to a share that has none: an `XSym` text file of 1067 bytes
/// (Final Cut bundles' `Original Media` are full of them). A link, so skipped like real ones.
fn is_xsym(path: &Path, len: u64) -> bool {
    let mut head = [0u8; 5];
    len == 1067 && std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"XSym\n"
}

/// A file read: its hash, and its description when it is new to the library.
struct FileRead {
    file: Found,
    hash: Result<String, String>,
    probed: Option<Result<(Photo, Option<SidecarData>), String>>,
}

/// Stream a file through its content hash in the library `known` describes.
fn hash_file(path: &Path, known: &lightcraft_preview::KnownHashes, size: u64) -> Result<String, String> {
    let mut h = known.hasher(size);
    lightcraft_preview::read_file_into(path, &mut h).map_err(|e| e.to_string())?;
    Ok(known.finish(&h, size).to_string())
}

/// A photo for a new file (its id is given when it goes into the library).
fn describe(file: &Found, hash: &str, bytes: &[u8], now: &str) -> Result<(Photo, Option<SidecarData>), String> {
    let name = file.key.rsplit('/').next().unwrap_or(&file.key).to_string();
    let info = lightcraft_engine::guard::catch("reading a photo", || lightcraft_engine::files::probe_bytes(&name, bytes))??;
    describe_info(file, hash, info, now)
}

/// A photo for a new file whose header has been read (`info`).
fn describe_info(file: &Found, hash: &str, info: lightcraft_engine::media::ProbeInfo, now: &str) -> Result<(Photo, Option<SidecarData>), String> {
    let name = file.key.rsplit('/').next().unwrap_or(&file.key).to_string();
    // (Lightroom's crop and saved Upright are on the file's stored image: without it a turned photo's crop lands on the wrong axis)
    let frame = info.stored_frame();
    let mut p = Photo::new(PhotoId(0), Source::File { path: original_path(hash, &name) }, &name, &info.format, info.width, info.height, now);
    p.kind = info.kind;
    p.duration = info.duration;
    p.file_size = info.file_size;
    p.captured = info.captured;
    p.meta = info.meta;
    p.as_shot_wb = info.as_shot_wb;
    p.content_hash = Some(hash.to_string());
    p.embedded_lens = info.embedded_lens.map(Box::new);
    p.preview_only = info.preview_only;
    p.server_path = Some(file.key.clone());
    // the look a desktop import with the default settings gives (a raw's colour noise reduction), then the crop the file asks for by
    // itself (an Olympus body's aspect-ratio setting): both part of the import look, as on a desktop
    lightcraft_engine::import::apply_default_look(&mut p);
    lightcraft_engine::import::apply_default_crop(&mut p, info.default_crop);
    // the XMP sidecar (or a raw's own XMP): ratings, keywords, Lightroom edits
    let raw = p.kind == MediaKind::Raw;
    let packet = sidecar::find_sidecar(&file.path.to_string_lossy(), SidecarNaming::Stem)
        .and_then(|f| std::fs::read_to_string(f).ok())
        .or_else(|| info.xmp.filter(|_| raw));
    let target = lightcraft_engine::crs::Target::for_photo(&p);
    let sc = packet.and_then(|x| sidecar::parse_sidecar(&x, target).map_err(|e| log::warn!("{}: XMP: {e}", file.key)).ok()).map(|mut sc| {
        sc.set_frame(frame);
        // (no imported profiles here to match a look with: the settings' own profile id stays for the devices to find)
        sc.look = None;
        sc
    });
    Ok((p, sc))
}

/// What the library knows, to tell which files need describing (refreshed every batch).
#[derive(Default)]
struct Known {
    /// The places of the library's photos by content hash (`None`: not in a library folder).
    by_hash: HashMap<String, Vec<Option<String>>>,
    /// Each library-folder photo's content hash, by its place.
    places: HashMap<String, String>,
    /// The library's content hashes, which a file it has keeps (HB-532: one hashed before keeps the old one).
    hashes: lightcraft_preview::KnownHashes,
}

impl Known {
    fn of(l: &UserLib) -> Known {
        let photos = l.core.catalog().photos().filter_map(|p| Some((p.file_size, p.content_hash.as_deref()?)));
        let mut k = Known { hashes: lightcraft_preview::KnownHashes::new(photos, false), ..Known::default() };
        for p in l.core.catalog().photos().filter(|p| p.copy_of.is_none()) {
            if let Some(h) = &p.content_hash {
                k.by_hash.entry(h.clone()).or_default().push(p.server_path.clone());
                if let Some(sp) = &p.server_path {
                    k.places.insert(sp.clone(), h.clone());
                }
            }
        }
        k
    }

    /// Does a file with this content at this place need describing: new content for its photo,
    /// or a new photo (no photo with this content is free to take the place: every one is in a
    /// place that is still there, `found`)?
    fn needs_description(&self, key: &str, hash: &str, found: &HashSet<String>) -> bool {
        match self.places.get(key) {
            Some(h) => h != hash,
            None => !self.by_hash.get(hash).is_some_and(|places| places.iter().any(|p| p.as_ref().is_none_or(|p| !found.contains(p)))),
        }
    }
}

fn read(file: Found, known: &Known, found: &HashSet<String>, now: &str) -> FileRead {
    if file.size > SCAN_MAX {
        let why = format!("larger than {} GiB", SCAN_MAX >> 30);
        return FileRead { file, hash: Err(why), probed: None };
    }
    let whole = if file.size <= READ_WHOLE { Some(std::fs::read(&file.path)) } else { None };
    let (hash, bytes) = match whole {
        Some(Ok(b)) => (Ok(known.hashes.hash(&b).to_string()), Some(b)),
        Some(Err(e)) => (Err(e.to_string()), None),
        None => (hash_file(&file.path, &known.hashes, file.size), None),
    };
    let probed = match &hash {
        // a clip is described from its header in place, whatever its size: it is never read whole
        Ok(h) if known.needs_description(&file.key, h, found) && lightcraft_engine::files::is_video_file(&file.path) => Some(
            lightcraft_engine::guard::catch("reading a video", || lightcraft_engine::files::probe_video_at(&file.path, Some(h.clone())))
                .and_then(|r| r)
                .and_then(|info| describe_info(&file, h, info, now)),
        ),
        Ok(h) if known.needs_description(&file.key, h, found) => {
            // a big file is read (whole, or a TIFF in part) one at a time: they take the memory
            let _one = bytes.is_none().then(|| lock(&BIG));
            let bytes = match bytes {
                Some(b) => Ok(b),
                None => lightcraft_engine::files::read_file(&file.path),
            };
            Some(bytes.and_then(|b| describe(&file, h, &b, now)))
        }
        _ => None,
    };
    FileRead { file, hash, probed }
}

/// What a file read means for the library.
enum Plan {
    /// Its photo is in the library already (nothing to change).
    Same(PhotoId),
    /// Its photo, whose content changed.
    Changed(PhotoId),
    /// Removed from the library on a device: stays removed.
    Removed(u64),
    /// A photo already in the library (uploaded by a device, or moved here from `from`): its
    /// place.
    Place {
        id: PhotoId,
        from: Option<String>,
    },
    /// A new photo.
    New,
    /// Not described yet (the library changed meanwhile): the next scan.
    Later,
    Failed(String),
}

/// Apply a batch of files read to the library, under its lock: the ops in one push, then their
/// index entries. Returns the files whose previews may be missing.
fn commit(lib: &Mutex<UserLib>, batch: &mut Vec<FileRead>, found: &HashSet<String>, s: &mut Status, now: &str) -> Vec<(String, PathBuf)> {
    let mut l = lock(lib);
    let plans: Vec<Plan> = {
        let c = l.core.catalog();
        let mut by_place: HashMap<&str, &Photo> = HashMap::new();
        let mut by_hash: HashMap<&str, Vec<&Photo>> = HashMap::new();
        for p in c.photos().filter(|p| p.copy_of.is_none()) {
            if let Some(sp) = &p.server_path {
                by_place.insert(sp, p);
            }
            if let Some(h) = &p.content_hash {
                by_hash.entry(h).or_default().push(p);
            }
        }
        let mut claimed: HashSet<PhotoId> = HashSet::new();
        batch
            .iter()
            .map(|r| {
                let hash = match &r.hash {
                    Ok(h) => h.as_str(),
                    Err(e) => return Plan::Failed(e.clone()),
                };
                let key = r.file.key.as_str();
                let old = l.index.files.get(key);
                if let Some(p) = by_place.get(key) {
                    return if p.content_hash.as_deref() == Some(hash) { Plan::Same(p.id) } else { Plan::Changed(p.id) };
                }
                if let Some(id) = old.filter(|o| o.hash == hash).and_then(|o| o.photo).filter(|id| c.photo(PhotoId(*id)).is_none()) {
                    return Plan::Removed(id);
                }
                // a device's upload of this content, or this content's photo whose place is gone
                let free = by_hash
                    .get(hash)
                    .and_then(|ps| ps.iter().find(|p| !claimed.contains(&p.id) && p.server_path.as_deref().is_none_or(|sp| !found.contains(sp))));
                if let Some(p) = free {
                    claimed.insert(p.id);
                    return Plan::Place { id: p.id, from: p.server_path.clone() };
                }
                Plan::New
            })
            .collect()
    };
    let mut ops: Vec<(Op, usize)> = Vec::new();
    let mut entries: Vec<Option<Entry>> = Vec::with_capacity(batch.len());
    let mut kinds = Vec::new();
    let mut moved_from: HashMap<usize, String> = HashMap::new();
    let mut removed: HashSet<usize> = HashSet::new();
    for (i, (r, plan)) in batch.iter_mut().zip(plans).enumerate() {
        // the sidecar as last read (a new photo's, and a photo a device added, as found)
        let sidecar = l.index.files.get(&r.file.key).and_then(|o| o.sidecar);
        let mut e = Entry {
            size: r.file.size,
            mtime: r.file.mtime,
            hash: r.hash.clone().unwrap_or_default(),
            photo: None,
            missing: false,
            error: None,
            sidecar,
        };
        let probed = r.probed.take();
        let plan = match (plan, &probed) {
            (Plan::Changed(_) | Plan::New, None) => Plan::Later,
            (Plan::Changed(_) | Plan::New, Some(Err(why))) => Plan::Failed(why.clone()),
            (p, _) => p,
        };
        match plan {
            Plan::Same(id) => e.photo = Some(id.0),
            Plan::Removed(id) => {
                e.photo = Some(id);
                removed.insert(i);
            }
            Plan::Changed(id) => {
                if let Some(Ok((p, _))) = &probed {
                    let op = Op::SetContent {
                        id,
                        width: p.width,
                        height: p.height,
                        file_size: p.file_size,
                        content_hash: p.content_hash.clone(),
                        preview_only: p.preview_only.clone(),
                        preview_checked: lightcraft_catalog::preview_stamp(&p.preview_only),
                    };
                    ops.push((op, i));
                    kinds.push((i, "changed"));
                }
                e.photo = Some(id.0);
            }
            Plan::Place { id, from } => {
                e.sidecar = r.file.sidecar;
                ops.push((Op::SetServerPath { id, path: Some(r.file.key.clone()) }, i));
                kinds.push((i, if from.is_some() { "moved" } else { "linked" }));
                moved_from.extend(from.map(|f| (i, f)));
                e.photo = Some(id.0);
            }
            Plan::New => {
                if let Some(Ok((mut p, sc))) = probed {
                    p.id = l.core.alloc_photo_id(SPACE);
                    if let Some(sc) = sc {
                        let sc = sc.resolve_label(l.core.catalog());
                        sidecar::merge_into(&mut p, &sc, &[], now);
                    }
                    // "added" is the day the photo was taken (the scan time only for an undated one)
                    p.imported = p.date().to_string();
                    e.photo = Some(p.id.0);
                    e.sidecar = r.file.sidecar;
                    ops.push((Op::AddPhoto { photo: Box::new(p) }, i));
                    kinds.push((i, "added"));
                }
            }
            Plan::Later => {
                entries.push(None);
                continue;
            }
            Plan::Failed(why) => {
                s.failed += 1;
                if s.errors.len() < 20 {
                    s.errors.push(format!("{}: {why}", r.file.key));
                }
                e.error = Some(why);
            }
        }
        entries.push(Some(e));
    }
    // one push; an op the library refuses is left out (its file is read again next scan)
    let Some(refused) = push(&mut l, &ops, &|i| batch.get(i).map_or("?", |r| r.file.key.as_str()).to_string()) else { return Vec::new() };
    for (i, kind) in kinds {
        if refused.contains(&i) {
            continue;
        }
        match kind {
            "added" => s.added += 1,
            "moved" => s.moved += 1,
            "changed" => s.changed += 1,
            _ => s.linked += 1,
        }
    }
    let mut previews = Vec::new();
    for (i, (r, e)) in batch.drain(..).zip(entries).enumerate() {
        let Some(e) = e.filter(|_| !refused.contains(&i)) else { continue };
        if e.photo.is_some() && e.error.is_none() && !e.hash.is_empty() && !removed.contains(&i) {
            previews.push((e.hash.clone(), r.file.path.clone()));
        }
        // a moved file is no longer in its old place
        if let Some(from) = moved_from.get(&i) {
            l.index.files.remove(from);
        }
        l.index.files.insert(r.file.key, e);
    }
    l.index.reindex();
    previews
}

/// Push `ops` (each tagged with the file it is for) in one go, leaving out the files whose ops the
/// library refuses. Returns those files, or `None` when the library couldn't be saved.
pub(crate) fn push(l: &mut UserLib, ops: &[(Op, usize)], name: &dyn Fn(usize) -> String) -> Option<HashSet<usize>> {
    let mut refused: HashSet<usize> = HashSet::new();
    loop {
        let list: Vec<Op> = ops.iter().filter(|(_, i)| !refused.contains(i)).map(|(op, _)| op.clone()).collect();
        if list.is_empty() {
            return Some(refused);
        }
        let head = l.core.head();
        match l.core.push(head, &list) {
            Ok(_) => {
                l.bell.ring();
                return Some(refused);
            }
            Err(lightcraft_engine::catalog::sync::PushError::Rejected { index, error }) => {
                let (_, i) = ops.iter().filter(|(_, i)| !refused.contains(i)).nth(index)?;
                log::warn!("library folders: {}: {error}", name(*i));
                refused.insert(*i);
            }
            Err(e) => {
                log::error!("library folders: saving the library: {e:?}");
                return None;
            }
        }
    }
}

/// The stored image of `f`'s file, read (header and all, as a new file is) only when its sidecar `packet` has a crop or a saved Upright
/// that needs it; `None` otherwise or when the file can't be read.
fn stored_frame(f: &Found, packet: &str) -> Option<sidecar::StoredFrame> {
    let sc = sidecar::parse_sidecar(packet, lightcraft_engine::crs::Target::Any).ok()?;
    if !sc.needs_frame() {
        return None;
    }
    probe_frame(f)
}

/// The stored image of `f`'s file (`None`: it can't be read).
fn probe_frame(f: &Found) -> Option<sidecar::StoredFrame> {
    if f.size > FILE_MAX {
        return None;
    }
    let name = f.key.rsplit('/').next().unwrap_or(&f.key).to_string();
    let _one = (f.size > READ_WHOLE).then(|| lock(&BIG));
    let bytes = lightcraft_engine::files::read_file(&f.path).ok()?;
    lightcraft_engine::guard::catch("reading a photo", || lightcraft_engine::files::probe_bytes(&name, &bytes)).ok()?.ok()?.stored_frame()
}

/// [`sidecar::repair_op`] for the photos of `files` (each with a sidecar), as one push; the file's frame is read only for a photo
/// whose crop is still the one an old import took from its sidecar. Returns how many photos changed.
fn repair_lightroom(lib: &Mutex<UserLib>, files: &[Found]) -> usize {
    let packets: Vec<(&Found, String)> = files
        .iter()
        .filter_map(|f| Some((f, std::fs::read_to_string(sidecar::find_sidecar(&f.path.to_string_lossy(), SidecarNaming::Stem)?).ok()?)))
        .collect();
    let photo = |l: &UserLib, f: &Found| l.index.files.get(&f.key).and_then(|e| e.photo).and_then(|id| l.core.catalog().photo(PhotoId(id))).cloned();
    let framed: Vec<bool> = {
        let l = lock(lib);
        packets.iter().map(|(f, x)| photo(&l, f).is_some_and(|p| sidecar::repair_needs_frame(&p, x))).collect()
    };
    // ponytail: a cropped photo shown as stored also matches (its framed and unframed crop are the same), so its file is read once for
    // nothing; a header-only probe would make the pass cheap if a big library's first scan after the update drags
    let frames: Vec<Option<sidecar::StoredFrame>> =
        packets.iter().zip(framed).map(|((f, _), framed)| framed.then(|| probe_frame(f)).flatten()).collect();
    let mut l = lock(lib);
    let ops: Vec<(Op, usize)> = packets
        .iter()
        .zip(frames)
        .enumerate()
        .filter_map(|(i, ((f, x), frame))| sidecar::repair_op(&*photo(&l, f)?, x, frame).map(|op| (op, i)))
        .collect();
    let Some(refused) = push(&mut l, &ops, &|i| packets.get(i).map_or("?", |(f, _)| f.key.as_str()).to_string()) else { return 0 };
    ops.iter().filter(|(_, i)| !refused.contains(i)).count()
}

/// Read again the sidecars in `read` (each file with its sidecar's contents and, when its crop needs it, the file's stored frame, read
/// before the lock): what they state replaces their photos' values; then note their times. With `note_only` (an index from before
/// sidecar times were kept), only note them.
fn reread_sidecars(lib: &Mutex<UserLib>, read: &[(Found, Option<String>, Option<sidecar::StoredFrame>)], note_only: bool, s: &mut Status, now: &str) {
    let mut l = lock(lib);
    let mut ops: Vec<(Op, usize)> = Vec::new();
    for (i, (f, packet, frame)) in read.iter().enumerate() {
        let id = l.index.files.get(&f.key).and_then(|e| e.photo).map(PhotoId);
        // (a photo removed on a device stays removed; a sidecar that's gone states nothing)
        let (Some(p), Some(x), false) = (id.and_then(|id| l.core.catalog().photo(id)), packet, note_only) else { continue };
        match sidecar::parse_sidecar(x, lightcraft_engine::crs::Target::for_photo(p)) {
            Ok(mut sc) => {
                // Lightroom's crop is on the stored image: in its frame, or left as it is when the file can't say which that is
                if sc.needs_frame() {
                    sc.set_frame(*frame);
                    sc.hold_unframed_crop();
                }
                sc.look = None; // (as in `describe_info`)
                let sc = sc.resolve_label(l.core.catalog());
                ops.extend(sidecar::sidecar_ops(p, &sc, &[], now, sidecar::READ_LABEL).into_iter().map(|op| (op, i)));
            }
            Err(e) => log::warn!("{}: XMP: {e}", f.key),
        }
    }
    let Some(refused) = push(&mut l, &ops, &|i| read.get(i).map_or("?", |(f, _, _)| f.key.as_str()).to_string()) else { return };
    let changed: HashSet<usize> = ops.iter().map(|(_, i)| *i).filter(|i| !refused.contains(i)).collect();
    s.sidecars += changed.len();
    for (i, (f, _, _)) in read.iter().enumerate() {
        if let Some(e) = l.index.files.get_mut(&f.key).filter(|_| !refused.contains(&i)) {
            e.sidecar = f.sidecar;
        }
    }
}

/// Which files a scan reads again (listing the folders and noting what is missing is the same for all).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reread {
    /// The new ones, and the ones whose size or time changed since they were read.
    Changed,
    /// Those, and the ones that failed before though they haven't changed (a newer server may read them).
    Failed,
    /// Every file, changed or not. A file with the content it had leaves its photo as it is: the index is the
    /// cache a scan trusts, and this one doesn't.
    Everything,
}

/// Scan a user's library folders: add, move and update their photos in the user's library.
/// `progress` sees the status as it goes, `preview` each photo file whose previews may be
/// missing (the caller builds them, see [`build_previews`]). `reread`: which files are read again.
pub fn scan(
    data: &Path,
    user: &str,
    lib: &Mutex<UserLib>,
    stop: &AtomicBool,
    reread: Reread,
    progress: &mut dyn FnMut(&Status),
    preview: &mut dyn FnMut(String, PathBuf),
) -> Result<Status, String> {
    let (retry_failed, everything) = (reread != Reread::Changed, reread == Reread::Everything);
    let (folders, ignore): (Vec<LibraryFolder>, Vec<String>) =
        accounts::read_users(data)?.users.get(user).map(|u| (u.folders.clone(), u.ignore.clone())).ok_or_else(|| format!("no user `{user}`"))?;
    let now = lightcraft_engine::import::system_clock();
    let mut s = Status { scanning: true, full: everything, phase: "listing", started: Some(Instant::now()), ..Default::default() };
    progress(&s);
    let had: HashSet<String> = {
        let l = lock(lib);
        l.index.files.iter().filter(|(_, e)| !e.missing).filter_map(|(k, _)| k.split_once('/').map(|(r, _)| r.to_string())).collect()
    };
    // list every folder (no lock held)
    let mut found: Vec<Found> = Vec::new();
    let mut available: BTreeSet<String> = BTreeSet::new();
    for f in &folders {
        let dir = Path::new(&f.path);
        if !dir.is_dir() {
            s.errors.push(format!("{} ({}) isn't there (not mounted?): skipped", f.name, f.path));
            continue;
        }
        let before = found.len();
        let mut errs = Vec::new();
        walk(&f.name, dir, &ignore, &mut found, &mut errs, stop, &mut |n| {
            s.files = n;
            progress(&s);
        });
        if found.len() == before && had.contains(&f.name) {
            s.errors.push(format!("{} ({}) is empty but had photos (not mounted?): skipped", f.name, f.path));
            continue;
        }
        s.errors.extend(errs.into_iter().take(10));
        available.insert(f.name.clone());
    }
    if found.len() >= FILES_MAX {
        s.errors.push(format!("more than {FILES_MAX} photo files: the rest are left out"));
    }
    let keys: HashSet<String> = found.iter().map(|f| f.key.clone()).collect();
    let (todo, mut known) = {
        let mut l = lock(lib);
        l.index.roots = folders.iter().map(|f| (f.name.clone(), f.path.clone())).collect();
        let todo: Vec<Found> = found
            .iter()
            .filter(|f| {
                everything
                    || l.index.files.get(&f.key).is_none_or(|e| {
                        e.size != f.size || e.mtime != f.mtime || (e.photo.is_none() && e.error.is_none()) || (retry_failed && e.error.is_some())
                    })
            })
            .cloned()
            .collect();
        // found again where they were
        for f in &found {
            if let Some(e) = l.index.files.get_mut(&f.key) {
                e.missing = false;
            }
        }
        l.index.reindex();
        (todo, Known::of(&l))
    };
    s.files = found.len();
    s.todo = todo.len();
    s.phase = "reading";
    s.read_started = Some(Instant::now());
    progress(&s);
    let user_dir = lock(lib).dir.clone();
    let mut batch = Vec::new();
    let (mut batch_at, mut saved_at) = (Instant::now(), Instant::now());
    for f in todo {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        batch.push(read(f, &known, &keys, &now));
        s.done += 1;
        if batch.len() >= BATCH || batch_at.elapsed() >= BATCH_TIME {
            for (hash, path) in commit(lib, &mut batch, &keys, &mut s, &now) {
                preview(hash, path);
            }
            let l = lock(lib);
            known = Known::of(&l);
            if saved_at.elapsed() >= SAVE_EVERY {
                if let Err(e) = l.index.save(&user_dir) {
                    log::error!("{e}");
                }
                saved_at = Instant::now();
            }
            drop(l);
            batch_at = Instant::now();
            progress(&s);
        }
    }
    for (hash, path) in commit(lib, &mut batch, &keys, &mut s, &now) {
        preview(hash, path);
    }
    // sidecars changed since they were last read (Lightroom edited the photo): read them again
    let note_only = !lock(lib).index.sidecars;
    let stale: Vec<Found> = {
        let l = lock(lib);
        found.iter().filter(|f| l.index.files.get(&f.key).is_some_and(|e| e.photo.is_some() && e.sidecar != f.sidecar)).cloned().collect()
    };
    for chunk in stale.chunks(BATCH) {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let read: Vec<(Found, Option<String>, Option<sidecar::StoredFrame>)> = chunk
            .iter()
            .map(|f| {
                let packet = f.sidecar.and_then(|_| sidecar::find_sidecar(&f.path.to_string_lossy(), SidecarNaming::Stem));
                let packet = packet.and_then(|p| std::fs::read_to_string(p).ok());
                let frame = packet.as_deref().and_then(|x| stored_frame(f, x));
                (f.clone(), packet, frame)
            })
            .collect();
        reread_sidecars(lib, &read, note_only, &mut s, &now);
    }
    if !stop.load(Ordering::Relaxed) {
        lock(lib).index.sidecars = true;
    }
    // what imports of Lightroom sidecars before 2026-10-10 left wrong, put right once
    if !stop.load(Ordering::Relaxed) && !lock(lib).index.lightroom_repaired {
        let with_sidecars: Vec<Found> = {
            let l = lock(lib);
            found.iter().filter(|f| f.sidecar.is_some() && l.index.files.get(&f.key).is_some_and(|e| e.photo.is_some())).cloned().collect()
        };
        let mut repaired = 0;
        for chunk in with_sidecars.chunks(BATCH) {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            repaired += repair_lightroom(lib, chunk);
        }
        if !stop.load(Ordering::Relaxed) {
            lock(lib).index.lightroom_repaired = true;
            log::info!("{user}: {repaired} photos imported from Lightroom sidecars repaired (white balance scale, crop frame)");
        }
    }
    // gone from folders that are there; every photo file whose previews may be missing
    s.phase = "finishing";
    progress(&s);
    let mut l = lock(lib);
    let roots: HashSet<&str> = folders.iter().map(|f| f.name.as_str()).collect();
    l.index.files.retain(|k, _| roots.contains(k.split_once('/').map_or("", |(r, _)| r)));
    for (k, e) in l.index.files.iter_mut() {
        let root = k.split_once('/').map_or("", |(r, _)| r);
        if available.contains(root) && !keys.contains(k) {
            e.missing = true;
        }
        if e.missing {
            s.missing += 1;
        }
    }
    l.index.reindex();
    let all = preview_jobs(&l);
    let saved = l.index.save(&user_dir);
    drop(l);
    if let Err(e) = saved {
        s.errors.push(e);
    }
    for (hash, path) in all {
        preview(hash, path);
    }
    s.scanning = false;
    s.phase = "";
    s.last_scan = Some(accounts::now());
    Ok(s)
}

/// Every photo file of the library folders that is a photo in the library: its content hash and where it is
/// (what has previews, or should).
/// The previews of all of `lib`'s photos that can be built here: its library folders' files ([`preview_jobs`]), then the
/// originals devices uploaded that no folder holds (kept in the user's photo files). Not clips: a device's upload has its
/// poster.
fn all_jobs(lib: &Mutex<UserLib>) -> Vec<(String, PathBuf)> {
    let (mut jobs, uploads) = {
        let l = lock(lib);
        let jobs = preview_jobs(&l);
        let mut seen: HashSet<String> = jobs.iter().map(|j| j.0.clone()).collect();
        let blobs = l.dir.join("blobs");
        let uploads: Vec<(String, PathBuf)> = l
            .core
            .catalog()
            .photos()
            .filter(|p| p.in_library() && p.kind != MediaKind::Video)
            .filter_map(|p| p.content_hash.clone())
            .filter(|h| seen.insert(h.clone()))
            .filter_map(|h| Some((crate::api::blob_path(&blobs, "original", &h)?, h)))
            .map(|(path, h)| (h, path))
            .collect();
        (jobs, uploads)
    };
    // (looked for with the library let go: one file each)
    jobs.extend(uploads.into_iter().filter(|(_, path)| path.is_file()));
    jobs
}

fn preview_jobs(l: &UserLib) -> Vec<(String, PathBuf)> {
    let in_library: HashSet<u64> = l.core.catalog().photos().map(|p| p.id.0).collect();
    l.index
        .files
        .iter()
        .filter(|(_, e)| !e.missing && e.error.is_none() && !e.hash.is_empty())
        .filter(|(_, e)| e.photo.is_some_and(|id| in_library.contains(&id)))
        .filter_map(|(k, e)| Some((e.hash.clone(), l.index.path_of(k)?)))
        .collect()
}

/// Build a photo file's smart and mini previews into the user's photo files (`blobs`), unless
/// they're there.
pub fn build_previews(blobs: &Path, hash: &str, file: &Path) -> Result<bool, String> {
    build_previews_as(blobs, hash, file, false)
}

/// [`build_previews`]; with `replace`, though they're there. The old ones stay until the new ones are written
/// (each file is replaced whole), so a file that can't be read now costs a photo nothing.
pub fn build_previews_as(blobs: &Path, hash: &str, file: &Path, replace: bool) -> Result<bool, String> {
    let (Some(smart), Some(mini)) = (crate::api::blob_path(blobs, "smart", hash), crate::api::blob_path(blobs, "mini", hash)) else {
        return Err(format!("not a content hash: {hash}"));
    };
    if smart.is_file() && mini.is_file() && !replace {
        return Ok(false);
    }
    for dir in [&smart, &mini].into_iter().filter_map(|p| p.parent()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let (f, s, m) = (file.to_string_lossy().to_string(), smart.to_string_lossy().to_string(), mini.to_string_lossy().to_string());
    // a huge file (a scan, a PSB) is read whole and decoded: one at a time
    let _one = (std::fs::metadata(file).map_or(0, |m| m.len()) > READ_WHOLE).then(|| lock(&BIG));
    lightcraft_engine::guard::catch("building previews", || lightcraft_engine::cloud_sync::build_proxies(&f, &s, &m, None))??;
    Ok(true)
}

/// What a photo's smart and mini previews take on disk (0 for the ones not there).
fn preview_bytes(blobs: &Path, hash: &str) -> u64 {
    ["smart", "mini"]
        .iter()
        .filter_map(|kind| crate::api::blob_path(blobs, kind, hash))
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .fold(0, u64::saturating_add)
}

/// Previews whose photo files exist (cheap: skips the ones built).
pub(crate) fn previews_missing(blobs: &Path, hash: &str) -> bool {
    match (crate::api::blob_path(blobs, "smart", hash), crate::api::blob_path(blobs, "mini", hash)) {
        (Some(s), Some(m)) => !(s.is_file() && m.is_file()),
        _ => false,
    }
}

/// Where a photo's previews stand after asking for them ([`Scanner::queue`]); the word a device is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewState {
    /// They are there.
    Built,
    /// They will be.
    Queued,
    /// They couldn't be built (and aren't tried again until the server restarts).
    Failed,
}

impl PreviewState {
    pub(crate) fn word(self) -> &'static str {
        match self {
            PreviewState::Built => "built",
            PreviewState::Queued => "queued",
            PreviewState::Failed => "failed",
        }
    }
}

/// A preview to build: the user, the content hash, the file.
type Job = (String, String, PathBuf);

/// How many previews that devices asked for wait to be built before the rest (see [`Jobs::rush`]); the
/// oldest asks beyond it go back to their place in the queue, so photos scrolled past don't hold up the ones on screen.
const URGENT_MAX: usize = 256;

/// Where a preview waiting to be built, or being built, stands ([`Jobs`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// In `queue`, where a scan put it.
    Waiting,
    /// In `urgent` (`in_queue`: and still, further back, in `queue`).
    Urgent { in_queue: bool },
    /// A builder thread has it.
    Building,
}

/// The previews to build: every one waiting or being built, the order scans found them in, and the ones
/// a device asked for, which go first. A preview is in `live` once, whichever queue holds its job (a job
/// that went first leaves its old place behind in `queue`, skipped when it comes up).
#[derive(Default)]
struct Jobs {
    queue: VecDeque<Job>,
    urgent: VecDeque<Job>,
    live: HashMap<(String, String), Stage>,
    /// The files builder threads have right now (the admin page shows them).
    building: HashMap<(String, String), PathBuf>,
    /// The previews, waiting or being built, that are built though they are there ([`Scanner::rebuild_all`]).
    forced: HashSet<(String, String)>,
    /// Whether the job [`Jobs::next`] gave last was one a device asked for.
    last_urgent: bool,
}

impl Jobs {
    fn key(job: &Job) -> (String, String) {
        (job.0.clone(), job.1.clone())
    }

    /// Wait for a scan's turn, unless that preview is waiting or being built already. Whether it is new.
    fn push(&mut self, job: Job) -> bool {
        let key = Self::key(&job);
        if self.live.contains_key(&key) {
            return false;
        }
        self.live.insert(key, Stage::Waiting);
        self.queue.push_back(job);
        true
    }

    /// Like [`Jobs::push`], for a preview that is built again though it is there; a job waiting already becomes one
    /// of these. Whether it is new.
    fn push_forced(&mut self, job: Job) -> bool {
        let key = Self::key(&job);
        match self.live.get(&key) {
            // (being built now: that one is as new as a rebuild would be)
            Some(Stage::Building) => false,
            Some(_) => {
                self.forced.insert(key);
                false
            }
            None => {
                self.forced.insert(key);
                self.push(job)
            }
        }
    }

    /// Go before the scans' jobs (a device is showing this photo), after the ones asked for earlier (so the cells
    /// a grid draws first are built first). Asking again changes nothing; once more than [`URGENT_MAX`] wait, the
    /// oldest asks go back to the queue. Whether the preview is new (not waiting or being built already).
    fn rush(&mut self, job: Job) -> bool {
        let key = Self::key(&job);
        let (new, in_queue) = match self.live.get(&key) {
            None => (true, false),
            Some(Stage::Waiting) => (false, true),
            Some(Stage::Urgent { .. } | Stage::Building) => return false,
        };
        self.live.insert(key, Stage::Urgent { in_queue });
        self.urgent.push_back(job);
        while self.urgent.len() > URGENT_MAX {
            let Some(old) = self.urgent.pop_front() else { break };
            let key = Self::key(&old);
            if let Some(Stage::Urgent { in_queue }) = self.live.get(&key).copied() {
                self.live.insert(key, Stage::Waiting);
                if !in_queue {
                    self.queue.push_back(old);
                }
            }
        }
        new
    }

    /// The next preview to build: the first asked for, else the first a scan found.
    fn next(&mut self) -> Option<Job> {
        while let Some(job) = self.urgent.pop_front() {
            let key = Self::key(&job);
            if matches!(self.live.get(&key), Some(Stage::Urgent { .. })) {
                self.last_urgent = true;
                self.live.insert(key.clone(), Stage::Building);
                self.building.insert(key, job.2.clone());
                return Some(job);
            }
        }
        while let Some(job) = self.queue.pop_front() {
            let key = Self::key(&job);
            match self.live.get_mut(&key) {
                Some(stage @ Stage::Waiting) => {
                    self.last_urgent = false;
                    *stage = Stage::Building;
                    self.building.insert(key, job.2.clone());
                    return Some(job);
                }
                // (asked for since, and built or being built there: this is the place it left)
                Some(Stage::Urgent { in_queue }) => *in_queue = false,
                _ => {}
            }
        }
        None
    }

    fn done(&mut self, user: &str, hash: &str) {
        let key = (user.to_string(), hash.to_string());
        self.live.remove(&key);
        self.building.remove(&key);
        self.forced.remove(&key);
    }
}

/// Scans and preview building in the background, for every user with library folders.
pub struct Scanner {
    /// Scan every user's folders this often (`None`: only at start and on demand).
    pub interval: Option<Duration>,
    wanted: Mutex<BTreeSet<String>>,
    wake: Condvar,
    status: Mutex<BTreeMap<String, Status>>,
    jobs: Mutex<Jobs>,
    jobs_wake: Condvar,
    /// Per user, the batch of previews being built: when it began, how many are done, how many in all.
    runs: Mutex<HashMap<String, (Instant, usize, usize, u64)>>,
    /// Building previews waits (`pause`): the ones being built finish.
    paused: AtomicBool,
    /// Users whose previews are all to be queued again ([`Scanner::generate_all`]).
    all_wanted: Mutex<BTreeSet<String>>,
    /// Users whose previews are all to be built again, those there too ([`Scanner::rebuild_all`]).
    rebuild_wanted: Mutex<BTreeSet<String>>,
    /// Users whose next scan reads every file ([`Scanner::request_full`]).
    full: Mutex<BTreeSet<String>>,
    /// Per user, how many photos have previews and how many there are, as last counted (and the batch's `done` then); the users being counted.
    coverage: Arc<Mutex<HashMap<String, (Instant, usize, usize, usize)>>>,
    counting: Arc<Mutex<HashSet<String>>>,
    /// Per user, the last batch that finished: how many previews, and when (unix seconds).
    last_batch: Mutex<HashMap<String, (usize, u64)>>,
    /// Previews that couldn't be built (user, hash): not tried again until the server restarts.
    failed: Mutex<HashMap<(String, String), String>>,
    pub(crate) stop: AtomicBool,
}

impl Scanner {
    pub fn new(interval: Option<Duration>) -> Scanner {
        Scanner {
            interval,
            wanted: Mutex::new(BTreeSet::new()),
            wake: Condvar::new(),
            status: Mutex::new(BTreeMap::new()),
            jobs: Mutex::new(Jobs::default()),
            jobs_wake: Condvar::new(),
            runs: Mutex::new(HashMap::new()),
            last_batch: Mutex::new(HashMap::new()),
            paused: AtomicBool::new(false),
            all_wanted: Mutex::new(BTreeSet::new()),
            rebuild_wanted: Mutex::new(BTreeSet::new()),
            full: Mutex::new(BTreeSet::new()),
            coverage: Arc::new(Mutex::new(HashMap::new())),
            counting: Arc::new(Mutex::new(HashSet::new())),
            failed: Mutex::new(HashMap::new()),
            stop: AtomicBool::new(false),
        }
    }

    /// Scan this user's folders soon: list them, and read the files that are new or changed.
    pub fn request(&self, user: &str) {
        lock(&self.wanted).insert(user.to_string());
        self.wake.notify_all();
    }

    /// Scan this user's folders soon, and read every file again, changed or not ([`Reread::Everything`]).
    pub fn request_full(&self, user: &str) {
        lock(&self.full).insert(user.to_string());
        self.request(user);
    }

    /// Builders waiting for a place look again (the limit changed).
    pub(crate) fn wake_builders(&self) {
        self.jobs_wake.notify_all();
    }

    /// Stop (or go on) taking previews to build; the ones being built finish. Until the server restarts.
    pub fn pause(&self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        self.jobs_wake.notify_all();
    }

    /// Queue every preview of this user's photos that is missing, soon, and try the ones that failed again.
    pub fn generate_all(&self, user: &str) {
        lock(&self.failed).retain(|(u, _), _| u != user);
        lock(&self.all_wanted).insert(user.to_string());
        self.wake.notify_all();
    }

    /// Queue every preview of this user's photos, the ones there too, soon. A preview is replaced when its new one
    /// is built (never before), so a photo whose file can't be read any more keeps the preview it has. Kept in their
    /// folder (`data`) until it is done, so a restart goes on with it.
    pub fn rebuild_all(&self, data: &Path, user: &str) {
        let since = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        if let Err(e) = accounts::write_private_json(&accounts::user_dir(data, user).join(REBUILD), &serde_json::json!({"since": since})) {
            log::warn!("{user}'s previews: a restart won't go on with building them again ({e})");
        }
        lock(&self.failed).retain(|(u, _), _| u != user);
        lock(&self.rebuild_wanted).insert(user.to_string());
        self.wake.notify_all();
    }

    /// Queue `user`'s previews to be built again ([`Scanner::rebuild_all`]); with `older_than` (a restart going on with one),
    /// only those that are older or missing.
    fn queue_rebuilds(&self, st: &State, user: &str, older_than: Option<std::time::SystemTime>) {
        let Ok(lib) = crate::api::lib(st, user) else { return };
        let blobs = accounts::user_dir(&st.data, user).join("blobs");
        let built = |hash: &str| crate::api::blob_path(&blobs, "mini", hash).and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
        for (hash, file) in all_jobs(&lib) {
            if older_than.is_none_or(|t| built(&hash).is_none_or(|at| at < t)) {
                self.queue_rebuild(user, hash, file);
            }
        }
    }

    /// The users whose previews are being built again ([`REBUILD`]), and since when.
    fn rebuilds_kept(data: &Path) -> Vec<(String, std::time::SystemTime)> {
        let names: Vec<String> = accounts::read_users(data).map(|f| f.users.into_keys().collect()).unwrap_or_default();
        names
            .into_iter()
            .filter_map(|u| {
                let v: serde_json::Value = serde_json::from_slice(&std::fs::read(accounts::user_dir(data, &u).join(REBUILD)).ok()?).ok()?;
                Some((u, UNIX_EPOCH + Duration::from_secs(v["since"].as_u64()?)))
            })
            .collect()
    }

    /// Forget a finished rebuild ([`REBUILD`]): nothing of `user`'s waits to be queued, built here or by a device.
    fn end_rebuild(&self, st: &State, user: &str) {
        let waiting = lock(&self.rebuild_wanted).contains(user)
            || lock(&self.jobs).forced.iter().any(|(u, _)| u == user)
            || st.vision.work.rebuilds_waiting(user) > 0;
        if !waiting {
            let _ = std::fs::remove_file(accounts::user_dir(&st.data, user).join(REBUILD));
            st.vision.work.rebuilds_over(user);
        }
    }

    /// How many of this user's photos have their previews, and how many photos there are, as counted a few seconds ago
    /// (a count runs in the background: `None` until the first is done).
    pub(crate) fn coverage(&self, st: &State, user: &str) -> Option<(usize, usize)> {
        // (what the batch built since the count is added: the count itself takes a while)
        let built_now = lock(&self.runs).get(user).map_or(0, |r| r.1);
        let cached =
            lock(&self.coverage).get(user).map(|&(at, have, total, base)| (at.elapsed(), (have + built_now.saturating_sub(base)).min(total), total));
        if cached.is_none_or(|(age, ..)| age >= Duration::from_secs(5)) && lock(&self.counting).insert(user.to_string()) {
            let hashes: Option<Vec<String>> = crate::api::lib(st, user).ok().map(|l| preview_jobs(&lock(&l)).into_iter().map(|j| j.0).collect());
            let base = built_now;
            let (cov, counting, name) = (self.coverage.clone(), self.counting.clone(), user.to_string());
            let blobs = accounts::user_dir(&st.data, user).join("blobs");
            let count = move || {
                let hashes = hashes.unwrap_or_default();
                let have = hashes.iter().filter(|h| !previews_missing(&blobs, h)).count();
                lock(&cov).insert(name.clone(), (Instant::now(), have, hashes.len(), base));
                lock(&counting).remove(&name);
            };
            let counting = self.counting.clone();
            let name = user.to_string();
            if std::thread::Builder::new().name("lc-preview-count".into()).spawn(count).is_err() {
                lock(&counting).remove(&name);
            }
        }
        cached.map(|(_, have, total)| (have, total))
    }

    pub fn status(&self, user: &str) -> Status {
        let mut s = lock(&self.status).get(user).cloned().unwrap_or_default();
        s.previews_paused = self.paused.load(Ordering::SeqCst);
        // (waiting or being built)
        {
            let j = lock(&self.jobs);
            s.previews = j.live.keys().filter(|(u, _)| u == user).count();
            let mut now: Vec<String> = j.building.iter().filter(|((u, _), _)| u == user).map(|(_, p)| p.to_string_lossy().into_owned()).collect();
            now.sort();
            s.previews_building = now;
            s.previews_rebuilding = j.forced.iter().any(|(u, _)| u == user);
        }
        if let Some(&(began, done, total, bytes)) = lock(&self.runs).get(user) {
            (s.previews_done, s.previews_total, s.previews_eta_secs) = (done, total, eta(began, done, total));
            s.previews_bytes = bytes;
            if s.previews_eta_secs.is_some() {
                let mins = began.elapsed().as_secs_f64() / 60.0;
                s.previews_per_min = (mins > 0.0).then(|| (done as f64 / mins).round() as u64);
                s.previews_bytes_total = Some((bytes as f64 / done as f64 * total as f64).round() as u64);
            }
        }
        if s.scanning {
            s.elapsed_secs = s.started.map_or(0, |t| t.elapsed().as_secs());
            s.eta_secs = s.read_started.filter(|_| s.phase == "reading").and_then(|t| eta(t, s.done, s.todo));
        }
        if let Some(&(done, at)) = lock(&self.last_batch).get(user) {
            (s.previews_last_done, s.previews_last_at) = (Some(done), Some(at));
        }
        s.preview_errors = lock(&self.failed).iter().filter(|((u, _), _)| u == user).map(|(_, e)| e.clone()).take(20).collect();
        s
    }

    /// Have a photo file's previews built again soon, though they are there ([`Scanner::rebuild_all`]).
    pub(crate) fn queue_rebuild(&self, user: &str, hash: String, file: PathBuf) {
        let mut j = lock(&self.jobs);
        if j.push_forced((user.to_string(), hash, file)) {
            lock(&self.runs).entry(user.to_string()).or_insert_with(|| (Instant::now(), 0, 0, 0)).2 += 1;
            self.jobs_wake.notify_one();
        }
    }

    /// Have a photo file's previews built soon (unless they are there, or failed before): what is now the case.
    pub(crate) fn queue(&self, blobs: &Path, user: &str, hash: String, file: PathBuf) -> PreviewState {
        if !previews_missing(blobs, &hash) {
            return PreviewState::Built;
        }
        if lock(&self.failed).contains_key(&(user.to_string(), hash.clone())) {
            return PreviewState::Failed;
        }
        let mut j = lock(&self.jobs);
        if j.push((user.to_string(), hash, file)) {
            lock(&self.runs).entry(user.to_string()).or_insert_with(|| (Instant::now(), 0, 0, 0)).2 += 1;
            self.jobs_wake.notify_one();
        }
        PreviewState::Queued
    }

    /// Have a photo file's previews built before the others waiting (unless they are there, or failed
    /// before): a device asked for one and is showing the photo. What is now the case.
    pub(crate) fn rush(&self, blobs: &Path, user: &str, hash: String, file: PathBuf) -> PreviewState {
        if !previews_missing(blobs, &hash) {
            return PreviewState::Built;
        }
        if lock(&self.failed).contains_key(&(user.to_string(), hash.clone())) {
            return PreviewState::Failed;
        }
        let mut j = lock(&self.jobs);
        if j.rush((user.to_string(), hash, file)) {
            lock(&self.runs).entry(user.to_string()).or_insert_with(|| (Instant::now(), 0, 0, 0)).2 += 1;
        }
        self.jobs_wake.notify_one();
        PreviewState::Queued
    }

    /// Whether a photo's previews couldn't be built (here or by a device): they aren't offered again until a restart.
    pub(crate) fn is_failed(&self, user: &str, hash: &str) -> bool {
        lock(&self.failed).contains_key(&(user.to_string(), hash.to_string()))
    }

    /// Remember that a photo's previews can't be built.
    pub(crate) fn mark_failed(&self, user: &str, hash: &str, why: &str) {
        lock(&self.failed).insert((user.to_string(), hash.to_string()), why.to_string());
    }

    pub(crate) fn shut_down(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.notify_all();
        self.jobs_wake.notify_all();
    }
}

/// Users with library folders.
fn users_with_folders(data: &Path) -> Vec<String> {
    accounts::read_users(data).map(|f| f.users.into_iter().filter(|(_, u)| !u.folders.is_empty()).map(|(n, _)| n).collect()).unwrap_or_default()
}

/// The scanner thread: every user with folders at start, then on request and every interval.
pub(crate) fn run_scanner(st: &Arc<State>) {
    let sc = &st.folders;
    let mut periodic_at = Instant::now();
    for u in users_with_folders(&st.data) {
        sc.request(&u);
    }
    // (a rebuild the server stopped in: the previews not built again yet)
    for (u, since) in Scanner::rebuilds_kept(&st.data) {
        sc.queue_rebuilds(st, &u, Some(since));
    }
    while !sc.stop.load(Ordering::SeqCst) {
        for (u, _) in Scanner::rebuilds_kept(&st.data) {
            sc.end_rebuild(st, &u);
        }
        // asked from the command line (`lightcraft-server scan` while the server runs)
        for u in users_with_folders(&st.data) {
            let req = accounts::user_dir(&st.data, &u).join(REQUEST);
            if req.exists() {
                let _ = std::fs::remove_file(&req);
                sc.request(&u);
            }
        }
        if sc.interval.is_some_and(|i| periodic_at.elapsed() >= i) {
            periodic_at = Instant::now();
            for u in users_with_folders(&st.data) {
                sc.request(&u);
            }
        }
        let all = lock(&sc.all_wanted).pop_first();
        if let Some(user) = all {
            if let Ok(lib) = crate::api::lib(st, &user) {
                let blobs = accounts::user_dir(&st.data, &user).join("blobs");
                for (hash, file) in all_jobs(&lib) {
                    sc.queue(&blobs, &user, hash, file);
                }
            }
            continue;
        }
        // (taken off the list once queued: `end_rebuild` waits for both)
        let rebuild = lock(&sc.rebuild_wanted).first().cloned();
        if let Some(user) = rebuild {
            sc.queue_rebuilds(st, &user, None);
            lock(&sc.rebuild_wanted).remove(&user);
            continue;
        }
        let next = lock(&sc.wanted).pop_first();
        let Some(user) = next else {
            let w = lock(&sc.wanted);
            let _ = sc.wake.wait_timeout(w, Duration::from_secs(5));
            continue;
        };
        let lib = match crate::api::lib(st, &user) {
            Ok(l) => l,
            Err(e) => {
                log::error!("library folders of {user}: {e}");
                continue;
            }
        };
        let blobs = accounts::user_dir(&st.data, &user).join("blobs");
        let t = Instant::now();
        let scans = lock(&sc.status).get(&user).map_or(0, |s| s.scans);
        let reread = if lock(&sc.full).remove(&user) {
            Reread::Everything
        } else if scans == 0 {
            // the first scan since the server started: an upgrade may read what failed
            Reread::Failed
        } else {
            Reread::Changed
        };
        let r = lightcraft_engine::guard::catch("a library folder scan", || {
            scan(
                &st.data,
                &user,
                &lib,
                &sc.stop,
                reread,
                &mut |s| {
                    lock(&sc.status).insert(user.clone(), Status { scans, ..s.clone() });
                },
                &mut |hash, file| {
                    sc.queue(&blobs, &user, hash, file);
                },
            )
        });
        match r.and_then(|r| r) {
            Ok(mut s) => {
                s.scans = scans + 1;
                // (uploads waiting for the scan to end can be filed now)
                st.writer.file_uploads(&user);
                if s.added + s.moved + s.changed + s.linked + s.failed > 0 || !s.errors.is_empty() {
                    log::info!(
                        "{user}'s library folders: {} file(s) in {:.1} s; {} new, {} moved, {} changed, {} uploaded before, {} not read, {} missing{}",
                        s.files,
                        t.elapsed().as_secs_f64(),
                        s.added,
                        s.moved,
                        s.changed,
                        s.linked,
                        s.failed,
                        s.missing,
                        s.errors.first().map(|e| format!("; {e}")).unwrap_or_default()
                    );
                }
                lock(&sc.status).insert(user, s);
            }
            Err(e) => {
                log::error!("library folders of {user}: {e}");
                let mut all = lock(&sc.status);
                let s = all.entry(user).or_default();
                s.scanning = false;
                s.scans = scans + 1;
                s.errors = vec![e];
            }
        }
    }
}

/// A preview builder thread.
pub(crate) fn run_previews(st: &Arc<State>) {
    let sc = &st.folders;
    loop {
        let job = {
            let mut j = lock(&sc.jobs);
            loop {
                if sc.stop.load(Ordering::SeqCst) {
                    return;
                }
                // (builders over the limit wait: it can change while the server runs)
                if !sc.paused.load(Ordering::SeqCst)
                    && j.building.len() < st.limits.effective().previews
                    && let Some(job) = j.next()
                {
                    break (job, j.last_urgent);
                }
                j = sc.jobs_wake.wait_timeout(j, Duration::from_secs(5)).unwrap_or_else(PoisonError::into_inner).0;
            }
        };
        let ((user, hash, file), urgent) = job;
        let blobs = accounts::user_dir(&st.data, &user).join("blobs");
        let replace = lock(&sc.jobs).forced.contains(&(user.clone(), hash.clone()));
        // a device took building previews over (or has this one now): the scans' photos wait for it; a photo a device
        // is showing is built here at once
        let device = !urgent
            && (st.vision.work.previews_moved(&user)
                || lightcraft_vision::Key::from_hex(&hash).is_some_and(|k| st.vision.work.previews_leased(&user, &k)));
        // (a rebuild the device does: its photo is offered to it though its previews are there)
        if device
            && replace
            && let Some(key) = lightcraft_vision::Key::from_hex(&hash)
        {
            st.vision.work.want_rebuild(&user, key);
        }
        let r = if device { Ok(false) } else { build_previews_as(&blobs, &hash, &file, replace) };
        lock(&sc.jobs).done(&user, &hash);
        // (a builder waiting for a place may take one now)
        sc.jobs_wake.notify_one();
        if r.is_ok() {
            st.vision.wake();
        }
        {
            // one more done; the batch is over when all of it is
            let mut runs = lock(&sc.runs);
            if let Some(run) = runs.get_mut(&user) {
                if device {
                    // (not this server's to build: it leaves the batch, so the batch's pace and time left stay its own)
                    run.2 = run.2.saturating_sub(1);
                } else {
                    run.1 += 1;
                    run.3 = run.3.saturating_add(preview_bytes(&blobs, &hash));
                }
                if run.1 >= run.2 {
                    let at = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                    if run.1 > 0 {
                        lock(&sc.last_batch).insert(user.clone(), (run.1, at));
                    }
                    // (the count of photos with previews is stale now)
                    lock(&sc.coverage).remove(&user);
                    runs.remove(&user);
                }
            }
        }
        if let Err(e) = r {
            log::warn!("{user}: previews of {}: {e}", file.display());
            lock(&sc.failed).insert((user, hash), format!("{}: {e}", file.display()));
        }
        lightcraft_engine::memory::release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(user: &str, n: u32) -> Job {
        (user.to_string(), format!("{n:032x}"), PathBuf::from(format!("/photos/{n}.jpg")))
    }

    fn built(j: &mut Jobs, n: usize) -> Vec<String> {
        (0..n)
            .filter_map(|_| {
                let job = j.next()?;
                j.done(&job.0, &job.1);
                Some(job.1.trim_start_matches('0').to_string())
            })
            .collect()
    }

    #[test]
    fn previews_a_device_asked_for_are_built_before_the_rest() {
        let mut j = Jobs::default();
        for n in 1..=6 {
            assert!(j.push(job("ann", n)));
        }
        assert!(!j.push(job("ann", 3)), "waiting already");
        assert!(!j.rush(job("ann", 5)), "not a new preview, but it goes first");
        assert!(!j.rush(job("ann", 4)));
        assert!(j.rush(job("ann", 9)), "a preview no scan queued");
        assert!(!j.rush(job("ann", 5)), "asked for before: it keeps its place");
        assert_eq!(j.live.len(), 7);
        // the asks in the order made, then the scans' in theirs; what went first isn't built twice
        assert_eq!(built(&mut j, 10), ["5", "4", "9", "1", "2", "3", "6"]);
        assert!(j.live.is_empty() && j.queue.is_empty() && j.urgent.is_empty());
        // (and another user's photo with the same hash is another preview)
        assert!(j.push(job("ann", 1)) && j.push(job("bob", 1)));
    }

    #[test]
    fn a_preview_being_built_is_not_started_again_by_an_ask() {
        let mut j = Jobs::default();
        j.push(job("ann", 1));
        j.push(job("ann", 2));
        let first = j.next().expect("a job");
        assert_eq!(first.1, job("ann", 1).1);
        assert!(!j.rush(job("ann", 1)), "being built");
        assert!(j.urgent.is_empty());
        assert_eq!(j.building.values().collect::<Vec<_>>(), [&first.2], "the one a builder has");
        j.done(&first.0, &first.1);
        assert!(j.building.is_empty());
        assert_eq!(built(&mut j, 5), ["2"]);
    }

    #[test]
    fn a_preview_to_build_again_is_marked_until_it_is_built() {
        let key = |n: u32| ("ann".to_string(), job("ann", n).1);
        let mut j = Jobs::default();
        assert!(j.push(job("ann", 1)), "waiting for a preview that is missing");
        assert!(!j.push_forced(job("ann", 1)), "waiting already: not a new job");
        assert!(j.forced.contains(&key(1)), "but it is built again now, whether or not it is there");
        assert!(j.push_forced(job("ann", 2)), "a new job");
        assert!(j.forced.contains(&key(2)));
        assert!(!j.forced.contains(&key(3)));
        // one being built is as new as a rebuild would make it
        let first = j.next().expect("a job");
        assert!(!j.push_forced(job("ann", 1)) && j.live.len() == 2);
        j.done(&first.0, &first.1);
        assert!(!j.forced.contains(&key(1)), "built: the mark goes");
        assert!(j.forced.contains(&key(2)), "the other waits with its mark");
        let second = j.next().expect("the next job");
        j.done(&second.0, &second.1);
        assert!(j.forced.is_empty() && j.live.is_empty());
    }

    #[test]
    fn asks_beyond_the_limit_give_way_to_newer_ones_and_are_still_built() {
        let mut j = Jobs::default();
        let total = URGENT_MAX as u32 + 10;
        for n in 1..=total {
            j.push(job("ann", n));
        }
        // the grid scrolls: every photo is asked for in turn, the first ones long gone by the end
        for n in 1..=total {
            j.rush(job("ann", n));
        }
        assert_eq!(j.urgent.len(), URGENT_MAX);
        let order = built(&mut j, total as usize + 5);
        assert_eq!(order.len(), total as usize, "none lost, none twice");
        // the asks that kept their place went first, in the order made; those that gave way follow, in the queue's order
        let hex = |n: u32| format!("{n:x}");
        assert_eq!(order.first(), Some(&hex(11)));
        assert_eq!(order.get(URGENT_MAX), Some(&hex(1)));
        let mut sorted = order.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), total as usize);
        assert!(j.live.is_empty());
    }

    #[test]
    fn an_ask_that_gave_way_without_a_place_in_the_queue_gets_one() {
        let mut j = Jobs::default();
        // photos nobody scanned (an original a device uploaded), asked for past the limit
        for n in 1..=URGENT_MAX as u32 + 3 {
            assert!(j.rush(job("ann", n)));
        }
        assert_eq!(j.queue.len(), 3, "the three oldest are waiting their turn now");
        let order = built(&mut j, 2 * URGENT_MAX);
        assert_eq!(order.len(), URGENT_MAX + 3);
        assert!(j.live.is_empty());
    }

    #[test]
    fn eta_waits_for_a_rate_then_extrapolates() {
        let long_ago = Instant::now().checked_sub(Duration::from_secs(100)).unwrap_or_else(Instant::now);
        assert_eq!(eta(Instant::now(), 50, 100), None, "too early to tell");
        assert_eq!(eta(long_ago, 2, 100), None, "too few done");
        assert_eq!(eta(long_ago, 50, 100), Some(100));
        assert_eq!(eta(long_ago, 100, 100), Some(0));
        assert_eq!(eta(long_ago, 120, 100), Some(0), "done past the total never underflows");
    }

    #[test]
    fn walk_reports_the_files_found_so_far() {
        let dir = std::env::temp_dir().join(format!("lc-walk-tick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["a", "b/c"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        for f in ["a/1.jpg", "a/2.jpg", "b/c/3.jpg", "b/notes.txt"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        // a macOS link stored as a file is not a photo
        let mut xsym = b"XSym\n0040\n".to_vec();
        xsym.resize(1067, b' ');
        std::fs::write(dir.join("a/linked.jpg"), xsym).unwrap();
        let (mut found, mut errs, mut ticks) = (Vec::new(), Vec::new(), Vec::new());
        walk("P", &dir, &[], &mut found, &mut errs, &AtomicBool::new(false), &mut |n| ticks.push(n));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(found.len(), 3, "{errs:?}");
        assert_eq!(ticks.last(), Some(&3), "the last tick is the total: {ticks:?}");
        assert!(ticks.windows(2).all(|w| w[0] <= w[1]), "counts only go up: {ticks:?}");
    }

    #[test]
    fn walk_leaves_out_ignored_names_and_everything_inside() {
        let dir = std::env::temp_dir().join(format!("lc-walk-ignore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bundle = "Gigs/2015/Joe Bonamassa/Joe Bonamassa.fcpbundle/2-11-2015/Original Media";
        for d in [bundle, "Gigs/2015/Joe Bonamassa/Stills", "Proxy Media"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let files =
            [format!("{bundle}/Joe Bonamassa-9.jpg"), "Gigs/2015/Joe Bonamassa/Stills/a.jpg".into(), "Proxy Media/p.jpg".into(), "b.JPG".into()];
        for f in files {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let keys = |ignore: &[&str]| {
            let ignore: Vec<String> = ignore.iter().map(|s| s.to_string()).collect();
            let (mut found, mut errs) = (Vec::new(), Vec::new());
            walk("P", &dir, &ignore, &mut found, &mut errs, &AtomicBool::new(false), &mut |_| {});
            let mut k: Vec<String> = found.into_iter().map(|f| f.key).collect();
            k.sort();
            k
        };
        assert_eq!(keys(&[]).len(), 4);
        let k = keys(&["*.FCPBUNDLE", "proxy media"]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(k, ["P/Gigs/2015/Joe Bonamassa/Stills/a.jpg", "P/b.JPG"]);
    }
}
