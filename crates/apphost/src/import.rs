//! Importing photos in the background, shared by the egui app and the engine host: the scan the
//! review shows ([`Scan`]: files probed, duplicates found, on a worker thread), and the import
//! itself ([`Run`]: files readied on a worker thread in batches, each batch added to the catalog on
//! the frontend's thread with [`commit`], so a slow drive never stalls a frame or the engine
//! thread), with what it added counted up ([`Tally`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use lightcraft_engine::Session;
use lightcraft_engine::activity::{Cancel, TaskGuard};
use lightcraft_engine::import::{
    ImportCleanup, ImportJob, ImportOptions, ImportWarning, Prepared, ScanInput, ScanOutput, ScanProgress, browse_scan, scan_with,
};
use serde_json::{Value, json};

/// A scan of files and folders for the import review, on a worker thread (a network share can take
/// minutes to read), with its row in the activity stack (✕ stops it).
pub struct Scan {
    pub progress: Arc<ScanProgress>,
    rx: std::sync::mpsc::Receiver<Result<ScanOutput, String>>,
    /// Its row in the activity stack (its ✕ and `activity.cancel` set `progress.cancel`).
    pub guard: TaskGuard,
}

impl Scan {
    /// Start scanning `paths`; `label` is the activity row's ("Scanning folder", "Reading folder").
    pub fn start(session: &mut Session, paths: &[String], label: &str) -> Scan {
        let (input, paths) = ScanInput::new(session, paths);
        let progress = Arc::new(ScanProgress::default());
        let (tx, rx) = std::sync::mpsc::channel();
        let p = progress.clone();
        let job = move || {
            let _ = tx.send(Ok(scan_with(input, &paths, &p)));
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(job);
        #[cfg(target_arch = "wasm32")]
        job();
        let guard = session.activity.start("scan", label, Cancel::Flag(progress.cancel.clone()));
        Scan { progress, rx, guard }
    }

    /// Start listing the folder `root` (with the folders inside it when `subfolders`) for a browse (Local): what the
    /// library has no photo at comes first, in the order the view shows it, and nothing is read
    /// ([`browse_scan`]), so the import that follows shows the photos batch by batch as it reads them instead of
    /// after the whole folder was read. A folder that can't be listed is [`Scan::poll`]'s error.
    pub fn browse(session: &mut Session, root: &str, subfolders: bool, label: &str) -> Scan {
        let (mut input, _) = ScanInput::new(session, &[]);
        let progress = Arc::new(ScanProgress::default());
        let (tx, rx) = std::sync::mpsc::channel();
        let (p, root, sort) = (progress.clone(), root.to_string(), session.sort);
        let job = move || {
            let out = match browse_scan(&mut input, &root, subfolders, &sort, &p) {
                Ok(Some(out)) => Ok(out),
                // (another folder was chosen: nothing to add, and the probes of earlier scans go back)
                Ok(None) => Ok(ScanOutput {
                    candidates: Vec::new(),
                    probes: input.take_probes(),
                    truncated: false,
                    unreadable: 0,
                    inaccessible: 0,
                    unsupported: 0,
                    listed: Default::default(),
                }),
                // ponytail: a folder that can't be listed drops the probes of earlier scans (an import after it reads
                // those files again); send them back with the error if that ever costs
                Err(e) => Err(format!("{root}: {e}")),
            };
            let _ = tx.send(out);
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(job);
        // (the job takes the probes out of `input`, so it is an FnMut where it runs in place)
        #[cfg(target_arch = "wasm32")]
        {
            let mut job = job;
            job();
        }
        let guard = session.activity.start("scan", label, Cancel::Flag(progress.cancel.clone()));
        Scan { progress, rx, guard }
    }

    /// The scan's outcome once it has ended (`None` while it runs; `Some(Err)` when its worker
    /// died). Keeps the activity row current meanwhile: `looking` is its detail while folders are
    /// still being listed (the total isn't known yet), in the frontend's language.
    pub fn poll(&self, looking: &str) -> Option<Result<ScanOutput, String>> {
        match self.rx.try_recv() {
            Ok(o) => Some(o),
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                let (total, done) = (self.progress.total.load(Ordering::Relaxed), self.progress.done.load(Ordering::Relaxed));
                self.guard.progress(done as u64, total as u64);
                self.guard.detail(if total == 0 { looking } else { "" });
                None
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("Scan failed".into())),
        }
    }

    /// ✕ was pressed: the worker stops at its next file (don't wait for it).
    pub fn cancelled(&self) -> bool {
        self.guard.is_cancelled() || self.progress.cancel.load(Ordering::Relaxed)
    }
}

/// What an import is told as its worker goes (the egui app's grid holds a tile for each dropped
/// photo until it is in the catalog).
pub trait Watch: Send + Sync {
    /// The files to import are known (a folder has been listed).
    fn listed(&self, _files: &[String]) {}
    /// A batch of `n` files is being readied.
    fn readying(&self, _n: usize) {}
    /// A batch is ready for [`commit`] (wake the loop).
    fn ready(&self) {}
}

/// Files per batch in the browser build (each batch joins the catalog as it is ready, so the
/// progress updates); the native worker uses [`lightcraft_engine::import::batch_size`].
#[cfg(target_arch = "wasm32")]
const WEB_BATCH: usize = 8;

/// Where an import's batches are readied: a worker thread, or (browser build: no threads, and no
/// slow drives) inline, one batch per call.
enum Runner {
    #[cfg(not(target_arch = "wasm32"))]
    Thread(std::sync::mpsc::Receiver<Prepared>),
    #[cfg(target_arch = "wasm32")]
    Inline { job: Box<ImportJob>, queue: Vec<String>, files: Option<std::collections::VecDeque<String>> },
}

/// An import running: its worker readies batches of files, [`Run::next_batches`] hands them over
/// to be added to the catalog ([`commit`]).
pub struct Run {
    runner: Runner,
    pub cancel: Arc<AtomicBool>,
    pub total: Arc<AtomicUsize>,
    pub done: Arc<AtomicUsize>,
    pub opts: ImportOptions,
    pub now: String,
    /// The album the photos go into (a new one named `album_name` is made with the first batch).
    pub album: Option<u64>,
    pub album_name: Option<String>,
    /// Each photo into the album nearest it in time (`library.import`'s `smart`), matched against the library as the
    /// import began.
    pub smart: Option<lightcraft_engine::smart_import::SmartImport>,
    /// Positions from the recorded tracks for the photos without one (`library.import`'s `tracks`).
    pub tracks: Option<Value>,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run").field("cancel", &self.cancel.load(Ordering::Relaxed)).finish()
    }
}

impl Drop for Run {
    /// A dropped import (replaced, or the app closing) stops its worker at the next file.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Run {
    /// Start importing `queue` (files or folders) with `library.import`'s params `p` (without `paths`).
    pub fn begin(session: &mut Session, queue: Vec<String>, p: &Value, watch: Option<Arc<dyn Watch>>) -> Result<Run, String> {
        let mut p = p.clone();
        p["paths"] = json!(queue);
        let req = lightcraft_engine::cmd::library::import_params(session, &p).map_err(|e| e.to_string())?;
        let job = ImportJob::new(session, req.opts).map_err(|e| e.to_string())?;
        let mut run = Self::start(job, queue, req.album, req.album_name, watch)?;
        run.smart = req.smart;
        run.tracks = req.tracks;
        Ok(run)
    }

    /// Start `job` on `queue`.
    pub fn start(
        job: ImportJob,
        queue: Vec<String>,
        album: Option<u64>,
        album_name: Option<String>,
        watch: Option<Arc<dyn Watch>>,
    ) -> Result<Run, String> {
        let cancel = Arc::new(AtomicBool::new(false));
        let (total, done) = (job.total.clone(), job.done.clone());
        let (opts, now) = (job.opts.clone(), job.now().to_string());
        let runner = Self::spawn(job, queue, cancel.clone(), watch)?;
        Ok(Run { runner, cancel, total, done, opts, now, album, album_name, smart: None, tracks: None })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn spawn(mut job: ImportJob, queue: Vec<String>, cancel: Arc<AtomicBool>, watch: Option<Arc<dyn Watch>>) -> Result<Runner, String> {
        // (bounded: the worker waits while the owner thread has batches to commit, so the reads and copies it holds stay
        // a few batches)
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        let work = move || {
            let files = job.expand(&queue);
            if let Some(w) = &watch {
                w.listed(&files);
            }
            for chunk in files.chunks(lightcraft_engine::import::batch_size()) {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(w) = &watch {
                    w.readying(chunk.len());
                }
                let prepared = match lightcraft_engine::guard::catch("import", || job.prepare_files(chunk.to_vec(), &cancel)) {
                    Ok(p) => p,
                    Err(_) => break, // logged; the files readied so far are added
                };
                if let Err(unsent) = tx.send(prepared) {
                    // the import was dropped: nothing will add these, so take back what a Move placed
                    unsent.0.rollback();
                    break;
                }
                if let Some(w) = &watch {
                    w.ready();
                }
            }
            if let Some(w) = &watch {
                w.ready();
            }
        };
        std::thread::Builder::new().name("lc-import".into()).spawn(work).map(|_| Runner::Thread(rx)).map_err(|e| format!("could not start: {e}"))
    }

    #[cfg(target_arch = "wasm32")]
    fn spawn(job: ImportJob, queue: Vec<String>, _cancel: Arc<AtomicBool>, _watch: Option<Arc<dyn Watch>>) -> Result<Runner, String> {
        Ok(Runner::Inline { job: Box::new(job), queue, files: None })
    }

    /// Readied batches (at most a few a call). `None` once the worker is done.
    pub fn next_batches(&mut self) -> Option<Vec<Prepared>> {
        match &mut self.runner {
            #[cfg(not(target_arch = "wasm32"))]
            Runner::Thread(rx) => {
                let mut out = Vec::new();
                while out.len() < 4 {
                    match rx.try_recv() {
                        Ok(p) => out.push(p),
                        Err(std::sync::mpsc::TryRecvError::Empty) => return Some(out),
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => return if out.is_empty() { None } else { Some(out) },
                    }
                }
                Some(out)
            }
            #[cfg(target_arch = "wasm32")]
            Runner::Inline { job, queue, files } => {
                if self.cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if files.is_none() {
                    *files = Some(job.expand(queue).into());
                    return Some(Vec::new());
                }
                let files = files.as_mut()?;
                if files.is_empty() {
                    return None;
                }
                let n = files.len().min(WEB_BATCH);
                let batch: Vec<String> = files.drain(..n).collect();
                Some(vec![job.prepare_files(batch, &self.cancel)])
            }
        }
    }
}

/// Add one readied batch to the catalog (an undo step, merged into the import's at the end with
/// [`Tally::label`]). A new album (named in the params) is made with the first photos; later
/// batches join it. The answer is `library.import`'s for the batch.
pub fn commit(session: &mut Session, run: &mut Run, prepared: Prepared) -> Result<Value, String> {
    commit_with(session, run, |s, opts, now| lightcraft_engine::import::commit_prepared(s, opts, now, prepared))
}

/// [`commit`] that leaves the check and removal of copies nothing uses in `redundant`: the frontend runs its
/// [`ImportCleanup::job`] on a worker after the last batch, since it reads files that may be on a slow drive.
pub fn commit_deferred(session: &mut Session, run: &mut Run, prepared: Prepared, redundant: &mut ImportCleanup) -> Result<Value, String> {
    commit_with(session, run, |s, opts, now| lightcraft_engine::import::commit_batch(s, opts, now, prepared, redundant))
}

fn commit_with(
    session: &mut Session,
    run: &mut Run,
    add: impl FnOnce(&mut Session, &ImportOptions, &str) -> lightcraft_engine::Result<lightcraft_engine::import::ImportReport>,
) -> Result<Value, String> {
    let (opts, now, album, album_name) = (&run.opts, run.now.as_str(), run.album, run.album_name.clone());
    let (smart, tracks) = (run.smart.as_ref(), run.tracks.as_ref());
    let v = session
        .execute_fn("library.import", |s| {
            let report = add(s, opts, now)?;
            lightcraft_engine::cmd::library::import_batch_done(s, report, album, album_name.as_deref(), smart, tracks)
        })
        .map_err(|e| e.to_string())?;
    if let Some(a) = v["album"].as_u64() {
        run.album = Some(a);
    }
    Ok(v)
}

/// What an import added, counted over its batches.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tally {
    pub imported: usize,
    /// Brought back from Recently Deleted (`onDeleted: restore`).
    pub restored: usize,
    pub duplicates: usize,
    /// The library photos the skipped duplicates match (shown when nothing new was added).
    pub existing: Vec<u64>,
    pub failed: usize,
    /// Move: originals moved, and sources left in place (with a reason, logged).
    pub moved: usize,
    pub kept: usize,
    /// Structured diagnostics from foreign XMP develop settings.
    pub warnings: Vec<ImportWarning>,
    /// Photos that kept their own profile: the import's preset names one made for another camera (`keptOwnProfile`).
    pub kept_own_profile: usize,
    /// Why each imported photo that converts a negative has no measurement of its scan (`notMeasured`).
    pub not_measured: Vec<String>,
    /// The first photo added (selected when the import ends).
    pub first: Option<u64>,
    /// Smart import: photos filed in the album nearest them in time, and those albums.
    pub filed: usize,
    pub filed_albums: std::collections::BTreeSet<u64>,
    /// Photos given a position from the recorded tracks, and given only the names of the place a track was near.
    pub tagged: usize,
    pub named: usize,
    /// Files converted on the way in (`convert`): how many, the bytes of their originals and of the files made, and whether the
    /// originals are in the library too.
    pub converted: usize,
    pub converted_from: u64,
    pub converted_to: u64,
    pub with_originals: bool,
    /// Files that were to be converted and came in as they are: how many for each reason, and the first [`UNCONVERTED_LISTED`] of
    /// them (`{path, reason, detail}`).
    pub unconverted: std::collections::BTreeMap<String, usize>,
    pub unconverted_files: Vec<Value>,
}

/// The files an import's answer names among those it could not convert; the counts have them all.
const UNCONVERTED_LISTED: usize = 200;

impl Tally {
    /// Count a batch's answer ([`commit`]'s).
    pub fn add(&mut self, v: &Value) {
        let len = |k: &str| v[k].as_array().map_or(0, Vec::len);
        self.imported += len("imported");
        self.restored += len("restored");
        self.duplicates += len("duplicates");
        self.existing.extend(v["duplicates"].as_array().into_iter().flatten().filter_map(|d| d["existing"].as_u64()));
        self.failed += len("failed");
        self.moved += len("moved");
        self.kept += len("kept");
        self.warnings.extend(v["warnings"].as_array().into_iter().flatten().filter_map(|w| serde_json::from_value(w.clone()).ok()));
        self.kept_own_profile = self.kept_own_profile.saturating_add(v["keptOwnProfile"].as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0));
        for n in v["notMeasured"].as_array().into_iter().flatten() {
            let reason = n["reason"].as_str().unwrap_or_default();
            log::warn!("import: the scan of photo {} was not measured: {reason}", n["id"]);
            self.not_measured.push(reason.to_string());
        }
        for k in v["kept"].as_array().into_iter().flatten() {
            log::warn!("import: kept {}: {}", k["path"].as_str().unwrap_or(""), k["reason"].as_str().unwrap_or(""));
        }
        let placed = |k: &str| v["tracks"][k].as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
        self.tagged = self.tagged.saturating_add(placed("tagged"));
        self.named = self.named.saturating_add(placed("named"));
        self.filed += v["smart"]["filed"].as_u64().map_or(0, |n| n as usize);
        self.filed_albums.extend(v["smart"]["albums"].as_array().into_iter().flatten().filter_map(Value::as_u64));
        for c in v["converted"].as_array().into_iter().flatten() {
            self.converted += 1;
            self.converted_from = self.converted_from.saturating_add(c["originalSize"].as_u64().unwrap_or(0));
            self.converted_to = self.converted_to.saturating_add(c["size"].as_u64().unwrap_or(0));
            self.with_originals |= c["original"].is_string();
        }
        for u in v["unconverted"].as_array().into_iter().flatten() {
            *self.unconverted.entry(u["reason"].as_str().unwrap_or("failed").to_string()).or_default() += 1;
            if self.unconverted_files.len() < UNCONVERTED_LISTED {
                self.unconverted_files.push(u.clone());
            }
        }
        if self.first.is_none() {
            self.first = ["imported", "restored"].iter().find_map(|k| v[*k].as_array().and_then(|a| a.first()).and_then(Value::as_u64));
        }
    }

    /// The import's undo step (English: a frontend may say it in its own language).
    pub fn label(&self) -> String {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        if self.imported == 0 && self.restored > 0 {
            format!("Restore {} Photo{}", self.restored, plural(self.restored))
        } else if self.restored > 0 {
            format!("Add {} Photo{}, restore {}", self.imported, plural(self.imported), self.restored)
        } else {
            format!("Add {} Photo{}", self.imported, plural(self.imported))
        }
    }

    /// As a frontend reads it: `{imported, restored, duplicates, existing, failed, moved, kept, warnings, keptOwnProfile,
    /// notMeasured: [reason], first, filed, filedAlbums, tagged, named, converted?, unconverted?}` (`filed`: photos smart import put in an album, `filedAlbums`: how many albums;
    /// `tagged`: photos given a position from the recorded tracks, `named`: photos given only a place's names from them;
    /// `converted`: `{count, originalBytes, bytes, withOriginals}`; `unconverted`: `{counts: {reason: how many}, files: [{path,
    /// reason, detail}]}`, both only when there are any).
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "imported": self.imported, "restored": self.restored, "duplicates": self.duplicates, "existing": self.existing,
            "failed": self.failed, "moved": self.moved, "kept": self.kept, "warnings": self.warnings, "first": self.first,
            "keptOwnProfile": self.kept_own_profile, "notMeasured": self.not_measured,
            "filed": self.filed, "filedAlbums": self.filed_albums.len(), "tagged": self.tagged, "named": self.named,
        });
        if self.converted > 0 {
            v["converted"] = json!({
                "count": self.converted, "originalBytes": self.converted_from, "bytes": self.converted_to, "withOriginals": self.with_originals,
            });
        }
        if !self.unconverted.is_empty() {
            v["unconverted"] = json!({"counts": self.unconverted, "files": self.unconverted_files});
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lc-apphost-import-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    // A scan lists what a folder holds; the import adds it in batches off the thread, one undo step
    #[test]
    fn a_folder_is_scanned_then_imported_in_the_background() {
        let lib = temp("lib");
        let src = temp("src");
        // three photos to import: the demo's, exported small
        let mut demo = Session::with_demo();
        let ids: Vec<u64> = demo.visible_cloned().iter().take(3).map(|id| id.0).collect();
        let p = json!({"dir": src.to_string_lossy(), "ids": ids, "longEdge": 48, "format": "png"});
        crate::export::export_now(&mut demo, &p, &mut |_, _, _| true).unwrap();
        let mut s = Session::new();
        s.open_library(&lib, false).unwrap();
        let paths = vec![src.to_string_lossy().to_string()];
        let scan = Scan::start(&mut s, &paths, "Scanning folder");
        let out = loop {
            if let Some(o) = scan.poll("Looking for photos…") {
                break o.unwrap();
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(out.candidates.len(), 3);
        let files: Vec<String> = out.candidates.iter().map(|c| c.path.clone()).collect();
        let undo0 = s.undo.len();
        let mut run = Run::begin(&mut s, files, &json!({"mode": "add"}), None).unwrap();
        let mut tally = Tally::default();
        loop {
            let batches = run.next_batches();
            let done = batches.is_none();
            for p in batches.into_iter().flatten() {
                tally.add(&commit(&mut s, &mut run, p).unwrap());
            }
            if done {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(tally.imported, 3, "{tally:?}");
        assert!(tally.first.is_some());
        assert_eq!(tally.label(), "Add 3 Photos");
        s.merge_undo(s.undo.len() - undo0, &tally.label());
        assert_eq!(s.undo.len(), undo0 + 1);
        let _ = (std::fs::remove_dir_all(&lib), std::fs::remove_dir_all(&src));
    }

    /// Run `files` to the end, committing every batch.
    fn run_to_end(s: &mut Session, files: Vec<String>, p: &Value) -> Tally {
        let mut run = Run::begin(s, files, p, None).unwrap();
        let mut tally = Tally::default();
        loop {
            let batches = run.next_batches();
            let done = batches.is_none();
            for b in batches.into_iter().flatten() {
                tally.add(&commit(s, &mut run, b).unwrap());
            }
            if done {
                return tally;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// What was converted, what wasn't and why, over every batch.
    #[test]
    fn conversions_are_counted_with_their_reasons() {
        let mut t = Tally::default();
        assert!(t.to_json().get("converted").is_none() && t.to_json().get("unconverted").is_none());
        t.add(&json!({"imported": [1, 2], "converted": [{"originalSize": 100, "size": 60}, {"originalSize": 50, "size": 20}]}));
        t.add(&json!({"imported": [3], "converted": [{"originalSize": 10, "size": 5, "original": "/lib/a.cr3"}]}));
        let kept = |path: &str, reason: &str| json!({"path": path, "reason": reason, "detail": "why"});
        t.add(&json!({"imported": [4, 5, 6], "unconverted": [kept("/a", "hdr"), kept("/b", "bigger"), kept("/c", "hdr")]}));
        let v = t.to_json();
        assert_eq!(v["converted"], json!({"count": 3, "originalBytes": 160, "bytes": 85, "withOriginals": true}));
        assert_eq!(v["unconverted"]["counts"], json!({"bigger": 1, "hdr": 2}));
        assert_eq!(v["unconverted"]["files"].as_array().map(Vec::len), Some(3));
        t.add(&json!({"unconverted": (0..300).map(|i| kept(&i.to_string(), "depth")).collect::<Vec<_>>()}));
        let v = t.to_json();
        assert_eq!((v["unconverted"]["counts"]["depth"].as_u64(), v["unconverted"]["files"].as_array().map(Vec::len)), (Some(300), Some(200)));
    }

    /// Smart import through the app's run: each batch files its photos by time against the library as the import
    /// began, the tally counts them, and the import's one undo step takes back the photos and the album additions.
    #[test]
    fn a_smart_import_run_files_photos_by_time_in_one_undo_step() {
        let src = temp("smart-src");
        let png = |name: &str, seed: u8, taken: &str| {
            let (w, h) = (16usize, 12usize);
            let data: Vec<[u8; 4]> = (0..w * h).map(|i| [(i % w * 9) as u8, seed, (i / w * 11) as u8, 255]).collect();
            let img = lightcraft_raster::Rgba8 { width: w, height: h, data };
            let bytes =
                lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&img), &lightcraft_codecs::EncodeMeta::default()).unwrap();
            std::fs::write(src.join(format!("{name}.png")), bytes).unwrap();
            let xmp = format!(
                r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:exif="http://ns.adobe.com/exif/1.0/" exif:DateTimeOriginal="{taken}"/></rdf:RDF></x:xmpmeta>"#
            );
            std::fs::write(src.join(format!("{name}.xmp")), xmp).unwrap();
            src.join(format!("{name}.png")).to_string_lossy().to_string()
        };
        // more photos than a batch, every one within the hour of the album's
        let n = lightcraft_engine::import::batch_size() + 3;
        let files: Vec<String> = (0..n).map(|i| png(&format!("p{i:03}"), i as u8, &format!("2026-08-12T10:{:02}:00", i % 60))).collect();
        let mut s = Session::new().with_fs();
        let mut p = lightcraft_catalog::Photo::new(
            lightcraft_catalog::PhotoId(9_000),
            lightcraft_catalog::Source::File { path: "/lib/a.jpg".into() },
            "a.jpg",
            "JPG",
            60,
            40,
            "2026-01-01",
        );
        p.captured = Some("2026-08-12T10:30:00".into());
        s.catalog.apply(lightcraft_catalog::Op::AddPhoto { photo: Box::new(p) }).unwrap();
        let hike = s.execute("album.create", &json!({"name": "Hike"})).unwrap()["id"].as_u64().unwrap();
        s.catalog
            .apply(lightcraft_catalog::Op::SetAlbumPhotos { id: lightcraft_catalog::AlbumId(hike), photos: vec![lightcraft_catalog::PhotoId(9_000)] })
            .unwrap();
        let undo0 = s.undo.len();
        // (a track over the first minutes of them, in the camera's zone: the option goes with every batch too)
        let t0 = lightcraft_catalog::dates::iso_seconds("2026-08-12T10:00:00").unwrap() * 1000;
        s.execute("track.create", &json!({"points": [[t0, 40.4168, -3.7038], [t0 + 120_000, 40.4168, -3.7038]]})).unwrap();
        let tally = run_to_end(&mut s, files, &json!({"mode": "add", "smart": {"window": 3600}, "tracks": {"maxGap": 120, "near": 86_400}}));
        assert!(tally.tagged >= 5 && tally.tagged + tally.named == n, "{tally:?}");
        assert_eq!((tally.imported, tally.filed, tally.filed_albums.len()), (n, n, 1), "{tally:?}");
        assert_eq!(tally.to_json()["filedAlbums"], 1);
        let members = |s: &Session| s.catalog.album(lightcraft_catalog::AlbumId(hike)).map_or(0, |a| a.photos.len());
        assert_eq!(members(&s), n + 1);
        s.merge_undo(s.undo.len() - undo0, &tally.label());
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!((s.catalog.len(), members(&s)), (1, 1), "one undo takes back the photos and the album additions");
        let _ = std::fs::remove_dir_all(&src);
    }

    /// What the recorded tracks gave the photos of each batch is counted over the import.
    #[test]
    fn photos_placed_from_the_recorded_tracks_are_counted() {
        let mut t = Tally::default();
        assert_eq!((t.to_json()["tagged"].as_u64(), t.to_json()["named"].as_u64()), (Some(0), Some(0)));
        t.add(&json!({"imported": [1, 2, 3], "tracks": {"tagged": 2, "named": 1}}));
        t.add(&json!({"imported": [4], "tracks": {"tagged": 1, "named": 0}}));
        t.add(&json!({"imported": [5]}));
        assert_eq!((t.to_json()["tagged"].as_u64(), t.to_json()["named"].as_u64()), (Some(3), Some(1)));
    }

    /// The app killed in the middle of a Move import (card #497): only the first batch was committed, the rest was readied
    /// or not. Running the import again on what is left in the staging folder (a frontend's resume at the next launch) adds
    /// every photo exactly once: the committed ones' sources are gone, and one whose source was still there (killed between the
    /// catalog save and the removal) is a duplicate, skipped.
    #[test]
    fn a_move_import_killed_half_way_resumes_without_duplicates_or_losses() {
        let lib = temp("kill-lib");
        let src = temp("kill-src");
        let mut demo = Session::with_demo();
        let ids: Vec<u64> = demo.visible_cloned().iter().take(20).map(|id| id.0).collect();
        let n = ids.len();
        assert!(n > lightcraft_engine::import::batch_size(), "more photos than one batch: {n}");
        let p = json!({"dir": src.to_string_lossy(), "ids": ids, "longEdge": 48, "format": "png"});
        crate::export::export_now(&mut demo, &p, &mut |_, _, _| true).unwrap();
        let staged = |dir: &std::path::Path| -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).map(|e| e.path().to_string_lossy().to_string()).collect();
            v.sort();
            v
        };
        let files = staged(&src);
        assert_eq!(files.len(), n);
        // (the apps' file hooks: the probe hashes each file, which finds a duplicate)
        let mut s = Session::new().with_fs();
        s.open_library(&lib, false).unwrap();
        let mv = json!({"mode": "move"});
        // the first batch is committed, then the app is "killed": the run goes with whatever its worker readied
        let mut run = Run::begin(&mut s, files, &mv, None).unwrap();
        let first = loop {
            if let Some(b) = run.next_batches().and_then(|mut v| (!v.is_empty()).then(|| v.remove(0))) {
                break b;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let mut committed = Tally::default();
        committed.add(&commit(&mut s, &mut run, first).unwrap());
        let k = committed.imported;
        assert!(k > 0 && k < n, "{committed:?}");
        drop(run);
        assert_eq!(s.catalog.len(), k);
        let left = staged(&src);
        assert_eq!(left.len(), n - k, "the committed photos' sources were removed, the others kept");
        // one committed photo whose source the kill left behind
        let path_of = |ph: &lightcraft_catalog::Photo| match &ph.source {
            lightcraft_catalog::Source::File { path } => std::path::PathBuf::from(path),
            other => panic!("not a file: {other:?}"),
        };
        let back = path_of(s.catalog.photos().next().unwrap());
        std::fs::copy(&back, src.join(back.file_name().unwrap())).unwrap();
        let again = run_to_end(&mut s, staged(&src), &mv);
        assert_eq!(again.imported, n - k, "{again:?}");
        assert_eq!(again.duplicates, 1, "{again:?}");
        assert_eq!(s.catalog.len(), n, "every photo once");
        let pictures: std::collections::HashSet<Vec<u8>> = s.catalog.photos().map(|ph| std::fs::read(path_of(ph)).unwrap()).collect();
        assert_eq!(pictures.len(), n, "no photo twice");
        let _ = (std::fs::remove_dir_all(&lib), std::fs::remove_dir_all(&src));
    }
}
