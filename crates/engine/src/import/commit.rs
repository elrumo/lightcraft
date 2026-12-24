use super::defaults::{apply_default_crop, apply_import_defaults, keeps_whole_sensor};
use super::files::copy_into;
use super::job::{Made, Prepared, PreparedItem, ReadyFile};
use super::types::{Duplicate, ImportMode, ImportOptions, ImportReport, Kept, Moved, OnDeleted};
use lightcraft_catalog::ConvertedFrom;

use super::{HashMap, Op, Path, PathBuf, Photo, PhotoId, ProbeInfo, Session, Source};

/// A batch's items in file order while its transfers are pending ([`ImportJob::run_plan`]).
#[derive(Default)]
pub(super) struct Plan {
    pub(super) slots: Vec<Slot>,
    pub(super) transfers: Vec<Transfer>,
    /// The content hashes and name families of [`Plan::transfers`], so each new file is checked against them in
    /// constant time rather than by scanning the pending transfers.
    pub(super) pending_hashes: std::collections::HashSet<String>,
    pub(super) pending_families: std::collections::HashSet<(String, String)>,
}

pub(super) enum Slot {
    Item(PreparedItem),
    /// The outcome of the next of [`Plan::transfers`].
    Transfer,
}

/// A file to copy or move into `dir`, planned in order and run on any thread ([`run_transfer`]).
pub(super) struct Transfer {
    pub(super) path: String,
    pub(super) info: ProbeInfo,
    pub(super) sidecar: Option<crate::sidecar::SidecarData>,
    pub(super) dir: PathBuf,
    pub(super) how: How,
    /// Convert it on the way.
    pub(super) convert: Option<Conversion>,
}

/// What a transfer that converts needs besides ([`super::convert`]).
pub(super) struct Conversion {
    pub(super) convert: super::Convert,
    /// The file itself says when it was taken (not a sidecar).
    pub(super) dated: bool,
    /// A Live Photo's still, its clip imported with it.
    pub(super) live: bool,
    /// A raw's XMP packet: what its white balance means depends on the format it is developed from.
    pub(super) packet: Option<String>,
}

/// What every transfer of a batch works with.
#[derive(Clone, Copy)]
pub(super) struct Tools<'a> {
    pub(super) file_bytes: Option<&'a crate::merge::ByteReader>,
    pub(super) known: &'a lightcraft_preview::KnownHashes,
    pub(super) cancel: &'a std::sync::atomic::AtomicBool,
}

pub(super) enum How {
    /// A verified copy, under `name` (default: the file's own).
    Copy { name: Option<String> },
    /// Move: placed (linked or copied) without touching the source.
    Place { name: String },
}

/// The names a file called `name` could end up with, as one key: the transfers number a taken name
/// `IMG-1.JPG`, `IMG-2.JPG`…, and so does a conversion (`IMG.dng`, `IMG-1.dng`…), so `IMG.JPG`, `IMG-1.jpg` and `img.dng` are all
/// `img` (case-insensitive: so are some file systems).
pub(super) fn name_family(name: &str) -> String {
    let mut stem = match name.rsplit_once('.') {
        Some((s, _)) if !s.is_empty() => s,
        _ => name,
    };
    while let Some((head, tail)) = stem.rsplit_once('-')
        && !head.is_empty()
        && !tail.is_empty()
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        stem = head;
    }
    stem.to_lowercase()
}

/// Threads for `jobs` file reads (probes, copies) at once.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn workers(jobs: usize) -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8).min(jobs.max(1))
}

/// Files per batch for a caller that prepares an import in batches ([`ImportJob::prepare_files`]):
/// enough to keep every probe and copy thread busy (a batch waits for its slowest file), few
/// enough that each batch soon joins the catalog.
pub fn batch_size() -> usize {
    #[cfg(not(target_arch = "wasm32"))]
    {
        workers(usize::MAX).saturating_mul(2).clamp(8, 16)
    }
    #[cfg(target_arch = "wasm32")]
    {
        8
    }
}

/// Run `transfers` (several at once where threads exist); their outcomes in order, `None` for one
/// not started, or stopped while it was converted, because `cancel` was set. `done` counts each one finished.
pub(super) fn run_transfers(transfers: Vec<Transfer>, with: Tools, done: &std::sync::atomic::AtomicUsize) -> Vec<Option<PreparedItem>> {
    use std::sync::atomic::Ordering::Relaxed;
    let one = |t: Transfer| {
        if with.cancel.load(Relaxed) {
            return None;
        }
        let path = t.path.clone();
        // last-resort guard: a panic is this file's failure, not the import's
        let item = crate::guard::catch("import", || run_transfer(t, with)).unwrap_or_else(|e| Some(PreparedItem::Failed(path, e)));
        done.fetch_add(usize::from(item.is_some()), Relaxed);
        item
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        let n = workers(transfers.len());
        if n > 1 {
            let mut results: Vec<Option<PreparedItem>> = std::iter::repeat_with(|| None).take(transfers.len()).collect();
            let queue = std::sync::Mutex::new(transfers.into_iter().enumerate());
            let out = std::sync::Mutex::new(&mut results);
            // (the tests' injected faults hold for the workers too)
            #[cfg(test)]
            let fault = crate::import_move::injected_fault();
            let work = &|| {
                #[cfg(test)]
                crate::import_move::inject(fault);
                loop {
                    let next = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner).next();
                    let Some((i, t)) = next else { break };
                    let r = one(t);
                    if let Some(slot) = out.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_mut(i) {
                        *slot = r;
                    }
                }
            };
            std::thread::scope(|sc| {
                let handles: Vec<_> =
                    (0..n).filter_map(|i| std::thread::Builder::new().name(format!("lc-import-copy-{i}")).spawn_scoped(sc, work).ok()).collect();
                if handles.is_empty() {
                    // no thread to be had: copy here, one after another
                    work();
                }
                for h in handles {
                    if h.join().is_err() {
                        log::error!("import: a copy worker stopped unexpectedly");
                    }
                }
            });
            return results;
        }
    }
    transfers.into_iter().map(one).collect()
}

/// Copy, move or convert one planned file; its item (`None`: stopped by `cancel` while it was converted).
fn run_transfer(t: Transfer, with: Tools) -> Option<PreparedItem> {
    let Transfer { path, mut info, mut sidecar, dir, how, convert } = t;
    let mut made = Made::AsItWas;
    if let Some(c) = convert {
        let name = match &how {
            How::Place { name } => Some(name.as_str()),
            How::Copy { name } => name.as_deref(),
        };
        let job = super::convert::Job {
            path: &path,
            info: &info,
            convert: c.convert,
            dated: c.dated,
            live: c.live,
            dir: &dir,
            name,
            file_bytes: with.file_bytes,
            known: with.known,
            cancel: with.cancel,
        };
        match job.run() {
            Ok(new) => {
                let original = if c.convert.keep_original { Some(transfer(&path, &info, &dir, how)) } else { None };
                let (original, placed) = match original {
                    None => (None, None),
                    Some(Ok((stored, placed))) => (Some(stored), placed),
                    Some(Err(e)) => {
                        // (the converted file is this import's own, and no photo's yet)
                        let _ = std::fs::remove_file(&new.path);
                        return Some(PreparedItem::Failed(path, e));
                    }
                };
                let from = lightcraft_catalog::ConvertedFrom {
                    hash: info.content_hash.take().unwrap_or_default(),
                    size: info.file_size,
                    name: Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                    format: std::mem::take(&mut info.format),
                };
                if let Some(x) = &c.packet {
                    sidecar = super::job::settings_of(x, &path, &new.info);
                }
                let made = Made::From(Box::new(from), original);
                let ready = ReadyFile { path, stored: new.path, info: new.info, sidecar, sidecar_file: None, placed, made };
                return Some(PreparedItem::Ready(Box::new(ready)));
            }
            Err(super::convert::No::Cancelled) => return None,
            Err(super::convert::No::Kept(why, detail)) => {
                log::info!("import {path}: not converted: {detail}");
                made = Made::Kept(why, detail);
            }
        }
    }
    Some(match transfer(&path, &info, &dir, how) {
        Ok((stored, placed)) => PreparedItem::Ready(Box::new(ReadyFile { path, stored, info, sidecar, sidecar_file: None, placed, made })),
        Err(e) => PreparedItem::Failed(path, e),
    })
}

/// Copy or place the file at `path`: where it is now, and what a Move has yet to finish.
fn transfer(path: &str, info: &ProbeInfo, dir: &Path, how: How) -> Result<(String, Option<crate::import_move::Placed>), String> {
    match how {
        How::Place { name } => {
            let placed = crate::import_move::place(Path::new(path), dir, &name)?;
            Ok((placed.dst.to_string_lossy().to_string(), Some(placed)))
        }
        How::Copy { name } => copy_into(dir, path, name.as_deref(), info.content_hash.as_deref()).map(|stored| (stored, None)),
    }
}

/// A trashed photo's file is not where the library had it (never on the web, where paths are
/// storage keys, not files).
fn trashed_file_is_gone(cat: &lightcraft_catalog::Catalog, id: PhotoId) -> bool {
    !cfg!(target_arch = "wasm32")
        && match cat.photo(id).map(|p| &p.source) {
            Some(Source::File { path }) => !Path::new(path).exists(),
            _ => false,
        }
}

/// The catalog half of an import: add the photos [`ImportJob::prepare`] readied (one undoable op;
/// a Move's sources are removed once it is saved). On a failed commit a Move's placed files are
/// taken back.
#[allow(clippy::cognitive_complexity)] // fork code that predates the lint; split it when it is next reworked
pub fn commit_prepared(s: &mut Session, opts: &ImportOptions, now: &str, prepared: Prepared) -> crate::Result<ImportReport> {
    let now = now.to_string();
    let mut report = ImportReport { scanned: prepared.scanned, ..Default::default() };
    let mut ops = Vec::new();
    // Move: placed at the destination, sources untouched until the records are committed
    let mut placed: Vec<crate::import_move::Placed> = Vec::new();
    // photos added by this batch, by content (a duplicate of a file earlier in the import names it)
    let mut new_hash: HashMap<String, PhotoId> = HashMap::new();
    // Fresh: trashed photos a new import replaces (by content or by file), each removed once
    let (mut trash_hash, mut trash_path): (HashMap<String, PhotoId>, HashMap<String, PhotoId>) = Default::default();
    if opts.on_deleted == OnDeleted::Fresh {
        for p in s.catalog.photos().filter(|p| p.deleted) {
            trash_hash.extend(p.content_hashes().map(|(_, h)| (h.to_string(), p.id)));
            if let Source::File { path } = &p.source {
                trash_path.insert(path.clone(), p.id);
            }
        }
    }
    let mut purge: Vec<PhotoId> = Vec::new();
    let mut purged: std::collections::HashSet<PhotoId> = Default::default();
    // Keep Originals Where They Are: a file added where it is, outside the library, stays there
    let folder_origin = s.new_origin(lightcraft_catalog::OriginKind::Folder, None);
    let library_dir = s.library.as_ref().filter(|l| l.on_disk).map(|l| l.dir.clone());
    // Live Photos: each still's photo and its clip, kept once the photos are in
    let mut motions: Vec<(PhotoId, String)> = Vec::new();
    for it in prepared.items {
        match it {
            PreparedItem::Promote(id) => {
                if s.catalog.photo(id).is_some_and(|p| p.local) {
                    ops.push(Op::SetLocal { id, local: false });
                }
                report.imported.push(id.0);
            }
            PreparedItem::Duplicate { path, existing, reason, hash, file } => {
                let existing = existing.or_else(|| {
                    let h = hash?;
                    new_hash.get(&h).copied().or_else(|| s.catalog.photos().find(|p| p.content_hashes().any(|(_, own)| own == h)).map(|p| p.id))
                });
                // a Live Photo whose still the library has as a still: it gains its motion
                if let (Some(id), Some(clip)) = (existing, opts.motions.get(&path))
                    && s.catalog.photo(id).is_some_and(|p| !s.live_photos.is_live(p))
                {
                    motions.push((id, clip.clone()));
                }
                let trashed = existing.filter(|id| s.catalog.photo(*id).is_some_and(|p| p.deleted));
                match trashed {
                    // (browsing a folder in Local only looks: it never restores)
                    Some(id) if opts.on_deleted == OnDeleted::Restore && !opts.local => {
                        if !report.restored.contains(&id.0) {
                            ops.push(Op::SetDeleted { id, deleted: false });
                            // matched by content from another path, and the file the record
                            // points at is gone (moved, renamed): the photo follows the file
                            // (a converted photo's original can't take its file's place; it is a new photo then, `look_up_library`)
                            let same_file = s.catalog.photo(id).is_some_and(|p| p.converted_from.is_none());
                            if reason == "content" && same_file && trashed_file_is_gone(&s.catalog, id) {
                                ops.push(crate::cmd::missing::relink_op(id, &path));
                            }
                            report.restored.push(id.0);
                        }
                    }
                    // the photo is open from the photo library and only looked at: picked for real,
                    // it joins the library where it already is
                    None if !opts.local && existing.is_some_and(|id| s.opened_from_photo_library(id)) => {
                        if let Some(id) = existing.filter(|id| !report.imported.contains(&id.0)) {
                            ops.push(Op::SetLocal { id, local: false });
                            report.imported.push(id.0);
                        }
                    }
                    _ => {
                        report.duplicates.push(Duplicate { path, existing: existing.map(|i| i.0), reason, existing_deleted: trashed.is_some(), file })
                    }
                }
            }
            PreparedItem::Failed(path, e) => report.failed.push((path, e)),
            PreparedItem::Kept(k) => report.kept.push(k),
            PreparedItem::Ready(r) => {
                let hashes: Vec<String> = r.hashes().cloned().collect();
                let ReadyFile { path, stored, info, sidecar, sidecar_file, placed: pl, made } = *r;
                let motion = opts.motions.get(&path).cloned();
                // added in place: a later change to its sidecar is read when its folder is browsed
                if let Some((f, t)) = sidecar_file.filter(|_| stored == path) {
                    s.sidecar_times.set(&f, t);
                }
                placed.extend(pl);
                let id = s.catalog.alloc_photo_id();
                new_hash.extend(hashes.iter().map(|h| (h.clone(), id)));
                for old in hashes.iter().filter_map(|h| trash_hash.get(h)).chain(trash_path.get(&stored)) {
                    if purged.insert(*old) {
                        purge.push(*old);
                    }
                }
                let sidecar = sidecar.map(|sc| sc.resolve_label(&s.catalog)).filter(|sc| *sc != crate::sidecar::SidecarData::default());
                // the photo is upright as the file's own orientation turns it, when the file states one
                let sidecar = sidecar.map(|sc| crate::sidecar::SidecarData { orientation: info.orientation.or(sc.orientation), ..sc });
                // a copy is catalogued under its new name
                let name = Path::new(&stored).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.clone());
                let origin = opts.origin.clone().or_else(|| {
                    let outside = |d: &PathBuf| !crate::import_move::inside(Path::new(&stored), d);
                    folder_origin.clone().filter(|_| stored == path && library_dir.as_ref().is_none_or(outside))
                });
                let mut p = Photo::new(id, Source::File { path: stored }, &name, &info.format, info.width, info.height, &now);
                p.origin = origin;
                p.converted_from = report_made(&mut report, opts.mode, made, &p, &path, info.file_size).or(info.converted_from.map(Box::new));
                p.kind = info.kind;
                p.duration = info.duration;
                p.file_size = info.file_size;
                p.locked = info.locked;
                // no date in the file or its sidecar: the file's own date, as Lightroom does
                let dated = info.captured.is_some();
                p.captured = info.captured.or(info.file_modified);
                p.meta = info.meta;
                p.as_shot_wb = info.as_shot_wb;
                p.content_hash = info.content_hash;
                p.embedded_lens = info.embedded_lens.map(Box::new);
                p.set_preview_only(info.preview_only.clone());
                // a raw its camera crops (a Panasonic's in-camera aspect ratio) keeps its whole sensor: the photo is catalogued
                // with the whole area's size, and the camera's frame is its import crop
                let camera_crop = info.camera_crop.as_ref().filter(|_| keeps_whole_sensor(&sidecar));
                if let Some(c) = camera_crop {
                    ((p.width, p.height), p.embedded_lens) = (c.whole, c.lens.map(Box::new));
                }
                apply_import_defaults(s, &mut p);
                apply_default_crop(&mut p, info.default_crop);
                if let Some(c) = camera_crop {
                    apply_default_crop(&mut p, Some(c.frame));
                }
                if let Some(sc) = &sidecar {
                    crate::sidecar::merge_into(&mut p, sc, &now);
                    report.sidecars += 1;
                    report.warnings.extend(sc.warnings.iter().cloned().map(|mut warning| {
                        warning.path = path.clone();
                        warning
                    }));
                }
                // "added" is the day the photo was taken (the import time for one its metadata doesn't date)
                if dated {
                    p.imported = p.date().to_string();
                }
                if let Some(mp) = opts.metadata_preset.as_ref().and_then(|n| s.metadata_presets.iter().find(|m| m.name.eq_ignore_ascii_case(n))) {
                    crate::cmd::metadata::apply_to(&mut p.meta, &mp.fields);
                }
                for k in &opts.keywords {
                    let k = lightcraft_catalog::keywords::clean(k);
                    if !k.is_empty() && !p.meta.keywords.iter().any(|x| x.eq_ignore_ascii_case(&k)) {
                        p.meta.keywords.push(k);
                    }
                }
                if let Some(preset) = &opts.preset {
                    // after the sidecar: the photo keeps the Upright correction it was given
                    let d = std::sync::Arc::new(crate::upright_transfer::apply_preset(&p, &p.develop, preset, 1.0));
                    let label = format!("Preset: {}", preset.name);
                    p.develop = d.clone();
                    p.edited = Some(now.clone());
                    p.history.push(lightcraft_catalog::HistoryStep { label, settings: d, at: Some(now.clone()) });
                }
                // the batch-edit recipe goes on top of everything above (sidecar, camera default,
                // preset): only the controls it names change, through the same specs the sliders use
                if !opts.recipe.is_empty() {
                    let mut d = (*p.develop).clone();
                    for (id, v) in &opts.recipe {
                        // (`ImportJob::new` refused any id `set` would not write, and `set` clamps to the range)
                        lightcraft_develop::controls::set(&mut d, id, *v);
                    }
                    let d = std::sync::Arc::new(d);
                    p.develop = d.clone();
                    p.edited = Some(now.clone());
                    p.history.push(lightcraft_catalog::HistoryStep { label: "Import adjustments".into(), settings: d, at: Some(now.clone()) });
                }
                report.imported.push(id.0);
                if let Some(clip) = motion {
                    motions.push((id, clip));
                }
                p.local = opts.local;
                if opts.local {
                    // the state as browsed: a later change keeps the record from being forgotten
                    p.set_local_baseline();
                }
                ops.push(Op::AddPhoto { photo: Box::new(p) });
            }
        }
    }
    // (built against the catalog as it is: one op list for all of them, ahead of the additions)
    if !purge.is_empty() {
        ops.insert(0, s.catalog.delete_photos_permanently_ops(&purge));
    }
    let log0 = s.pending_log.len();
    let (verb, n) = if report.imported.is_empty() && !report.restored.is_empty() {
        ("Restore", report.restored.len())
    } else {
        ("Add", report.imported.len().max(1))
    };
    if !ops.is_empty()
        && let Err(e) = s.commit(&format!("{verb} {n} Photo{}", if n == 1 { "" } else { "s" }), Op::Batch { ops })
    {
        // nothing was catalogued: take the moves back (their sources were never touched)
        placed.iter().for_each(crate::import_move::rollback);
        return Err(e);
    }
    if !placed.is_empty() {
        finish_moves(s, placed, log0, &mut report);
    }
    if !motions.is_empty() {
        let keep = if opts.mode == ImportMode::Move { crate::live_photo::Keep::Move } else { crate::live_photo::Keep::Copy };
        report.live = s.attach_imported_motions(&motions, keep);
    }
    s.save_sidecar_times();
    Ok(report)
}

/// Note in the report what became of the file at `path` the import was to convert, for its photo `p` of `size` bytes; what the photo was
/// made from.
fn report_made(report: &mut ImportReport, mode: ImportMode, made: Made, p: &Photo, path: &str, size: u64) -> Option<Box<ConvertedFrom>> {
    match made {
        Made::AsItWas => None,
        Made::Kept(reason, detail) => {
            report.unconverted.push(super::Unconverted { path: path.to_string(), reason, detail });
            None
        }
        Made::From(from, original) => {
            if mode == ImportMode::Move && original.is_none() {
                let reason = "converted: the photo has a file of its own, and the original stays where it is";
                report.kept.push(Kept { path: path.to_string(), reason: reason.into() });
            }
            let to = if let Source::File { path } = &p.source { path.clone() } else { String::new() };
            report.converted.push(super::Converted {
                id: p.id.0,
                from: path.to_string(),
                to,
                from_format: from.format.clone(),
                format: p.format.clone(),
                original_size: from.size,
                size,
                original,
            });
            Some(from)
        }
    }
}

/// Move, after the commit: save the library, then remove each source whose destination is
/// still intact. Nothing is removed when the library can't be saved: saved is on disk, not just
/// handed to the catalog log's thread, which looks at the folder only when it writes (issue #3240),
/// so the log is flushed first.
fn finish_moves(s: &mut Session, placed: Vec<crate::import_move::Placed>, log0: usize, report: &mut ImportReport) {
    // (saving here clears the pending ops, so the sidecars `execute` would auto-write are written here)
    let auto: Vec<Op> = if s.xmp.auto_write { s.pending_log.get(log0..).map(<[Op]>::to_vec).unwrap_or_default() } else { Vec::new() };
    let before = s.pending_log.len();
    if let Err(e) = s.persist().and_then(|()| s.flush_log()) {
        for p in placed {
            let reason = format!("the library could not be saved ({e}): the original stays; the photo uses the copy at {}", p.dst.display());
            report.kept.push(Kept { path: p.src.to_string_lossy().to_string(), reason });
        }
        return;
    }
    for p in placed {
        let from = p.src.to_string_lossy().to_string();
        match crate::import_move::finish(&p) {
            Ok(kept) => {
                let sidecars = p.sidecars.iter().map(|sc| sc.dst.to_string_lossy().to_string()).collect();
                report.moved.push(Moved { from, to: p.dst.to_string_lossy().to_string(), sidecars });
                report.kept.extend(kept.into_iter().map(|(path, reason)| Kept { path, reason }));
            }
            Err(reason) => {
                log::warn!("import: move {from}: {reason}");
                report.kept.push(Kept { path: from, reason });
            }
        }
    }
    if s.pending_log.len() < before && s.interaction.is_none() && !auto.is_empty() {
        s.auto_write_sidecars(&auto);
    }
}

/// The current local time as ISO 8601 (`YYYY-MM-DDTHH:MM:SS`, UTC on targets without a clock
/// offset); for [`Session::clock`] on native hosts.
pub fn system_clock() -> String {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        civil(secs)
    }
    #[cfg(target_arch = "wasm32")]
    {
        "2026-01-01T00:00:00".to_string()
    }
}

/// Unix seconds → `YYYY-MM-DDTHH:MM:SS` (UTC), proleptic Gregorian.
pub fn civil(secs: i64) -> String {
    lightcraft_catalog::dates::civil(secs)
}
