//! *Keep Photos in iCloud Drive*: for a library without a server, its photos travel through a folder of the person's
//! iCloud Drive (the host's, named by `icloud.folder`: a native frontend on Apple devices gives its iCloud Drive
//! container), which iCloud Drive carries to their other devices.
//!
//! - **New imports** that copy their originals put them there ([`Session::icloud_import_root`], the import's
//!   destination when none was chosen), in the folders an import makes (`YYYY/YYYY-MM-DD/`).
//! - **Photos already in the library** move there on request (`icloud.moveIn`, a few at a time): those whose original
//!   the library keeps itself (`Originals/`), keeping their place in it. Photos opened from the Photos library stay
//!   (iCloud Photos carries them), and so do files referenced where they are.
//! - **Each such photo's `edit` record** says where its file is in the folder (`file`, relative) beside its edits. A
//!   device that has no photo with that picture holds the record and lists the file as wanted (`icloud.wanted`); the
//!   host brings it down (iCloud Drive may not have it on the device yet) and hands it over (`icloud.adopt`): it is
//!   added to the library where it is, as an import in place, and takes the record's edits. Not an undo step: undoing
//!   it would remove the photo from every device.
//! - **A file iCloud Drive took back** to save space is wanted again too, and `icloud.adopt` tells the renderer it is
//!   there once it has come.
//! - **Recently Deleted and Hidden** travel with the record; a photo removed for good on one device is removed on the
//!   others (its file stays where it is: LightCraft never deletes originals).
//!
//! Each of the two long jobs (photos coming in, originals moving in) has an activity row while there is work left.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use lightcraft_catalog::{Op, Photo, PhotoId, Source};
use serde_json::{Value, json};

use super::collections::Pictures;
use super::{EDIT, ICloud};
use crate::{EngineError, Result, Session};

/// A relative path in the folder is this long at most.
const REL_MAX: usize = 1024;
/// Files handed over at once at most (an import in place reads each one whole).
pub(super) const ADOPT_MAX: usize = 16;
/// Originals moved at once at most.
pub(super) const MOVE_MAX: usize = 64;
/// Bytes of raws read in one pass at most to learn which they are ([`Session::icloud_note_raws`]); one at least.
const NOTE_BYTES: u64 = 256 << 20;

/// `p`'s original as a path relative to `folder` (with `/`), when it is in it: the file the person keeps, for a raw shown from a DNG
/// developed here ([`Photo::kept_path`]).
pub(super) fn file_in(p: &Photo, folder: &Path) -> Option<String> {
    relative(Path::new(p.kept_path()?).strip_prefix(folder).ok()?)
}

fn relative(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_str()?.to_string()),
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// A relative path another device sent, as a path in `folder`: nothing that could leave it.
pub(super) fn path_in(folder: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.len() > REL_MAX || rel.contains('\\') || rel.chars().any(char::is_control) {
        return None;
    }
    let mut out = folder.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." || (cfg!(windows) && part.contains(':')) {
            return None;
        }
        out.push(part);
    }
    Some(out)
}

/// The library's photos whose original is in `folder`.
pub(super) fn in_folder(s: &Session, folder: &Path) -> Vec<PhotoId> {
    s.catalog.photos().filter(|p| !p.local && p.copy_of.is_none() && file_in(p, folder).is_some()).map(|p| p.id).collect()
}

/// Those of them whose picture is `key`.
pub(super) fn in_folder_with(s: &Session, folder: &Path, key: &str) -> Vec<PhotoId> {
    s.catalog
        .photos()
        .filter(|p| !p.local && p.copy_of.is_none() && file_in(p, folder).is_some() && lightcraft_catalog::sync::is_picture(p, key))
        .map(|p| p.id)
        .collect()
}

/// The photos other devices keep in the iCloud Drive folder that this library doesn't have: what *Keep Photos in iCloud
/// Drive* would bring here (a frontend offers it on a device that has it off).
pub(super) fn elsewhere(s: &Session, ic: &ICloud) -> usize {
    let here = here(s);
    ic.held.values().filter(|h| h.kind == EDIT && !here.has(&h.key) && file_of(&h.data).is_some()).count()
}

/// The pictures this library has, virtual copies' included.
fn here(s: &Session) -> Pictures {
    Pictures::of(s, |p| !p.local)
}

/// The `file` an edit record's data names.
fn file_of(data: &str) -> Option<String> {
    serde_json::from_str::<Value>(data).ok()?.get("file")?.as_str().map(str::to_string)
}

/// A name for `to` that no file has yet and no other device's photo `claimed` (its record may come before its file):
/// `IMG_1.JPG`, else `IMG_1-1.JPG`, `IMG_1-2.JPG`…
fn free_name(to: &Path, claimed: &HashSet<PathBuf>) -> Option<PathBuf> {
    let free = |p: &Path| !p.exists() && !claimed.contains(p);
    if free(to) {
        return Some(to.to_path_buf());
    }
    let stem = to.file_stem()?.to_string_lossy().to_string();
    let ext = to.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1..10_000).map(|k| to.with_file_name(format!("{stem}-{k}{ext}"))).find(|p| free(p.as_path()))
}

impl ICloud {
    /// The activity row of photos coming from iCloud Drive: there while `left` are wanted.
    fn bringing_row(&mut self, activity: &crate::activity::Activity, left: usize) {
        if left == 0 {
            self.bringing = None;
            return;
        }
        let (guard, done) = self.bringing.get_or_insert_with(|| {
            let guard = activity.start("icloud", "Bringing photos from iCloud Drive", crate::activity::Cancel::No);
            (guard, 0)
        });
        guard.progress(*done, done.saturating_add(left as u64));
    }

    /// The activity row of originals moving into iCloud Drive: there while `left` are to move.
    fn moving_row(&mut self, activity: &crate::activity::Activity, left: usize) {
        if left == 0 {
            self.moving = None;
            return;
        }
        let (guard, done) = self.moving.get_or_insert_with(|| {
            let guard = activity.start("icloud", "Moving photos to iCloud Drive", crate::activity::Cancel::No);
            (guard, 0)
        });
        guard.progress(*done, done.saturating_add(left as u64));
    }
}

impl Session {
    /// Where an import copies originals when no destination was chosen: the iCloud Drive folder, with *Keep Photos in
    /// iCloud Drive* on (`None`: the library's `Originals/`).
    pub(crate) fn icloud_import_root(&self) -> Option<PathBuf> {
        let ic = self.icloud.as_ref()?;
        if !ic.saved.photos || self.server_linked() {
            return None;
        }
        ic.folder.clone()
    }

    /// The host's iCloud Drive folder for photos on this device (`None`: iCloud Drive isn't available now).
    pub fn icloud_set_folder(&mut self, folder: Option<PathBuf>) -> Result<()> {
        if let Some(f) = &folder
            && (!f.is_absolute() || !f.is_dir())
        {
            return Err(EngineError::Other(format!("{}: not a folder", f.display())));
        }
        let Some(ic) = self.icloud.as_mut() else { return Err(EngineError::Other("iCloud sync is off for this library".into())) };
        if ic.folder != folder {
            ic.folder = folder;
            // (which photos travel depends on it: all of them are looked at again)
            ic.scanned = false;
            ic.raws_noted = false;
            ic.rev = ic.rev.wrapping_add(1);
        }
        Ok(())
    }

    /// Turn *Keep Photos in iCloud Drive* on or off for this library. On needs the host's folder and no server (a server
    /// keeps the photos then).
    pub fn icloud_set_photos(&mut self, on: bool) -> Result<()> {
        let linked = self.server_linked();
        let Some(ic) = self.icloud.as_mut() else { return Err(EngineError::Other("iCloud sync is off for this library".into())) };
        if on && linked {
            return Err(EngineError::Other("this library syncs its photos with your server".into()));
        }
        if on && self.photo_library_home {
            return Err(EngineError::Other("this library's photos live in the photo library, which syncs them itself".into()));
        }
        if on && ic.folder.is_none() {
            return Err(EngineError::Other("iCloud Drive isn't available on this device: turn it on in the system's iCloud settings".into()));
        }
        if ic.saved.photos != on {
            ic.saved.photos = on;
            ic.saved_dirty = true;
            ic.rev = ic.rev.wrapping_add(1);
        }
        if !on {
            ic.bringing = None;
            ic.moving = None;
        }
        Ok(())
    }

    /// Learn which raw each photo shown from a DNG was developed from, for the photos that travel and those in albums and stacks:
    /// a photo developed before the catalog noted it (card #1105) has only the beginning of the raw's hash, and a record goes by
    /// all of it. The asset opened, or a record the cloud had of it, says it; else the raw is read ([`NOTE_BYTES`] of them in a
    /// pass, the rest in the next ones). One in the iCloud Drive that isn't on this device is wanted first.
    pub(super) fn icloud_note_raws(&mut self, ic: &mut ICloud) {
        if ic.raws_noted || self.interaction.is_some() {
            return;
        }
        let assets = self.photo_library.photos();
        let grouped: HashSet<PhotoId> =
            self.catalog.albums().flat_map(|a| a.photos.iter()).chain(self.catalog.stacks().flat_map(|s| s.photos.iter())).copied().collect();
        let travels =
            |p: &Photo| assets.contains(&p.id) || grouped.contains(&p.id) || ic.folder.as_deref().is_some_and(|folder| file_in(p, folder).is_some());
        let unknown: Vec<(PhotoId, String, String)> = self
            .catalog
            .photos()
            .filter(|p| !p.local && travels(p))
            .filter_map(|p| Some((p.id, p.original_hash_start()?.to_ascii_lowercase(), p.kept_path()?.to_string())))
            .collect();
        let mut left = NOTE_BYTES;
        let mut more = false;
        for (id, start, raw) in unknown {
            let opened = self.photo_library.entry_of(id).and_then(|(hash, _)| hash).filter(|h| h.starts_with(&start)).map(str::to_string);
            let recorded = || {
                let known = ic.saved.known.values().map(|k| (&k.kind, &k.key)).chain(ic.held.values().map(|h| (&h.kind, &h.key)));
                known.filter(|(kind, _)| *kind == EDIT).find_map(|(_, key)| key.starts_with(&start).then(|| key.clone()))
            };
            let hash = opened.or_else(recorded);
            // (iCloud Drive may have taken the raw back: a record that says which it is does without it)
            let size = std::fs::metadata(&raw).map(|m| m.len()).ok().filter(|_| hash.is_some() || !self.media.availability.is_offline(&raw));
            let hash = match (hash, size) {
                (Some(hash), _) => Some(hash),
                (None, None) => None,
                (None, Some(_)) if left == 0 => {
                    more = true;
                    None
                }
                (None, Some(size)) => {
                    left = left.saturating_sub(size);
                    crate::cmd::stand_in::hash_raw(&raw, &start)
                }
            };
            let Some(hash) = hash else { continue };
            match crate::cmd::stand_in::note_raw(self, id, &raw, hash, size.unwrap_or(0)) {
                Ok(()) => {
                    ic.dirty.insert(id);
                    ic.seen.collections = None;
                }
                Err(e) => log::warn!("iCloud: photo {}: {e}", id.0),
            }
        }
        ic.raws_noted = !more;
        if more {
            // (the host's next pass goes on)
            ic.rev = ic.rev.wrapping_add(1);
        }
    }

    /// The files of the iCloud Drive folder this device needs (`limit` at most): the photos other devices keep there
    /// that this library doesn't have, and this library's own that iCloud Drive took back to save space. `{files:
    /// [{file, key?, id?}], total}`; the host brings each down, then hands it over with `icloud.adopt`. The activity row
    /// shows while the host is `waiting` for them (it stops waiting for files that never come: deleted in iCloud Drive).
    pub fn icloud_wanted(&mut self, limit: usize, waiting: bool) -> Value {
        self.with_icloud(|s, ic| {
            let folder = ic.folder.clone().filter(|_| ic.saved.photos && !s.server_linked());
            let Some(folder) = folder else {
                ic.bringing = None;
                return json!({"files": [], "total": 0});
            };
            let wanted = s.icloud_wanted_files(ic, &folder);
            ic.bringing_row(&s.activity, if waiting { wanted.len() } else { 0 });
            let total = wanted.len();
            json!({"files": wanted.into_iter().take(limit).collect::<Vec<_>>(), "total": total})
        })
        .unwrap_or_else(|| json!({"files": [], "total": 0}))
    }

    fn icloud_wanted_files(&self, ic: &ICloud, folder: &Path) -> Vec<Value> {
        let here = here(self);
        // (a record whose place holds a photo of this library's own, an import or a move having taken the name first, is never
        // wanted: `icloud_adopt` takes that file for this library's, so the host would hand it over again and again)
        let ours: HashSet<String> = self.catalog.photos().filter(|p| !p.local).filter_map(|p| file_in(p, folder)).collect();
        let mut out: Vec<Value> = ic
            .held
            .values()
            .filter(|h| h.kind == EDIT && !here.has(&h.key))
            .filter_map(|h| {
                let file = file_of(&h.data)?;
                path_in(folder, &file)?;
                (!ours.contains(&file)).then(|| json!({"file": file, "key": h.key}))
            })
            .collect();
        for p in self.catalog.photos().filter(|p| !p.local && p.copy_of.is_none()) {
            // (asked without blocking: the app's cache answers, and checks on a worker; a raw whose DNG is shown isn't needed,
            // unless it was never read to know which it is)
            let needed = match &p.source {
                Source::File { path } if p.original_hash_start().is_none() => Some(path.as_str()),
                _ => p.kept_path(),
            };
            if let (Some(file), Some(path)) = (file_in(p, folder), needed)
                && self.media.availability.is_offline(path)
            {
                out.push(json!({"file": file, "id": p.id.0}));
            }
        }
        out
    }

    /// Files of the iCloud Drive folder the host brought down (relative paths, [`ADOPT_MAX`] at most are taken): a
    /// photo of this library whose file came back is shown from it again; another device's is added to the library
    /// where it is, with that device's edits. `{added, back, missing, refused, left}`.
    pub fn icloud_adopt(&mut self, files: &[String]) -> Result<Value> {
        self.with_icloud(|s, ic| s.icloud_adopt_with(ic, files))
            .unwrap_or_else(|| Err(EngineError::Other("iCloud sync is off for this library".into())))
    }

    fn icloud_adopt_with(&mut self, ic: &mut ICloud, files: &[String]) -> Result<Value> {
        let Some(folder) = ic.folder.clone().filter(|_| ic.saved.photos && !self.server_linked()) else {
            return Err(EngineError::Other("Keep Photos in iCloud Drive is off for this library".into()));
        };
        let (mut back, mut missing, mut refused) = (0usize, 0usize, 0usize);
        let mut fresh: Vec<String> = Vec::new();
        for rel in files.iter().take(ADOPT_MAX) {
            let Some(path) = path_in(&folder, rel) else {
                refused += 1;
                continue;
            };
            let path_s = path.to_string_lossy().to_string();
            // a photo of this library whose file iCloud Drive took back, and that has come again
            let own: Vec<PhotoId> = self.catalog.photos().filter(|p| p.kept_path() == Some(path_s.as_str())).map(|p| p.id).collect();
            if !path.is_file() {
                missing += 1;
                continue;
            }
            if !own.is_empty() {
                self.media.availability.forget(&path_s);
                ic.raws_noted = false;
                for id in own {
                    self.media.forget(id);
                    self.media.note_arrived(id);
                }
                back += 1;
                continue;
            }
            if !fresh.contains(&path_s) {
                fresh.push(path_s);
            }
        }
        let mut added = 0;
        if !fresh.is_empty() {
            // added where it is, as an import in place; not an undo step (Undo would remove it from every device), and redo
            // stays as it was
            let (undo0, redo) = (self.undo_depth(), std::mem::take(&mut self.redo));
            let opts = crate::import::ImportOptions { mode: crate::import::ImportMode::Add, ..Default::default() };
            let report = crate::import::import_with(self, &fresh, &opts);
            self.forget_undo_past(undo0);
            self.redo = redo;
            let report = report?;
            for id in report.imported.iter().map(|id| PhotoId(*id)) {
                // (it takes the record held for its picture: the other device's edits)
                ic.dirty.insert(id);
                self.icloud_refresh_photo(ic, id);
                added += 1;
            }
            // (the albums and stacks that were waiting for them: nothing else says that they came)
            ic.seen.collections = None;
        }
        let left = self.icloud_wanted_files(ic, &folder).len();
        if let Some((guard, done)) = ic.bringing.as_mut() {
            *done = done.saturating_add((added + back) as u64);
            guard.progress(*done, done.saturating_add(left as u64));
        }
        ic.bringing_row(&self.activity, left);
        ic.rev = ic.rev.wrapping_add(1);
        Ok(json!({"added": added, "back": back, "missing": missing, "refused": refused, "left": left}))
    }

    /// The photos whose original the library keeps itself (in `Originals/`) and that could move into the iCloud Drive
    /// folder: not opened from the Photos library (iCloud Photos has those), not virtual copies. Their ids and sizes.
    fn icloud_movable(&self) -> Vec<(PhotoId, String, u64)> {
        let Some(originals) = self.library.as_ref().filter(|l| l.on_disk).map(|l| l.originals_dir()) else { return Vec::new() };
        self.catalog
            .photos()
            .filter(|p| !p.local && p.copy_of.is_none() && !self.photo_library.has(p.id))
            .filter_map(|p| {
                let path = p.kept_path().filter(|path| Path::new(path).starts_with(&originals))?;
                // (the catalog has the DNG's size for a raw developed here)
                let raw = p.converted_from.as_deref().filter(|c| p.stand_in_for.is_some() && c.size > 0);
                Some((p.id, path.to_string(), raw.map_or(p.file_size, |c| c.size)))
            })
            .collect()
    }

    /// How many photos could move into iCloud Drive, and their bytes.
    pub(super) fn icloud_movable_count(&self) -> (usize, u64) {
        let m = self.icloud_movable();
        (m.len(), m.iter().map(|(_, _, b)| *b).sum())
    }

    /// Move up to `limit` ([`MOVE_MAX`] at most) of the originals the library keeps itself into the iCloud Drive folder,
    /// keeping their place (`YYYY/YYYY-MM-DD/name`): each file with its sidecars, then its photo (and virtual copies)
    /// pointed there. A raw shown from its DNG moves and is still shown from it. Not an undo step. `{moved, failed: [{file, error}], left, bytesLeft}`.
    pub fn icloud_move_in(&mut self, limit: usize) -> Result<Value> {
        let folder = self.icloud_import_root().ok_or_else(|| EngineError::Other("Keep Photos in iCloud Drive is off for this library".into()))?;
        let originals = self.library.as_ref().map(|l| l.originals_dir()).ok_or_else(|| EngineError::Other("no library is open".into()))?;
        // (a file that isn't there can't move: Find Missing Photos is the way to it)
        let mut seen = HashSet::new();
        let paths: Vec<String> = self
            .icloud_movable()
            .into_iter()
            .map(|(_, path, _)| path)
            .filter(|path| seen.insert(path.clone()))
            .filter(|path| Path::new(path).is_file())
            .take(limit.clamp(1, MOVE_MAX))
            .collect();
        // every photo of each file, virtual copies included
        let mut of_path: std::collections::HashMap<&str, Vec<PhotoId>> = paths.iter().map(|p| (p.as_str(), Vec::new())).collect();
        for p in self.catalog.photos() {
            if let Some(ids) = p.kept_path().and_then(|path| of_path.get_mut(path)) {
                ids.push(p.id);
            }
        }
        // the places other devices' photos have in the folder, whose files may not have come yet: taken too
        let claimed: HashSet<PathBuf> = self
            .icloud
            .as_ref()
            .map(|ic| ic.held.values().filter(|h| h.kind == EDIT).filter_map(|h| path_in(&folder, &file_of(&h.data)?)).collect())
            .unwrap_or_default();
        let mut ops = Vec::new();
        let (mut moved, mut failed, mut files) = (Vec::new(), Vec::new(), 0usize);
        for from in &paths {
            let Some(rel) = Path::new(from).strip_prefix(&originals).ok().map(Path::to_path_buf) else { continue };
            let Some(to) = free_name(&folder.join(&rel), &claimed) else {
                failed.push(json!({"file": from, "error": "no free name in iCloud Drive"}));
                continue;
            };
            if let Some(parent) = to.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                failed.push(json!({"file": from, "error": e.to_string()}));
                continue;
            }
            let to_s = to.to_string_lossy().to_string();
            let went = match crate::rename::move_file(from, &to_s) {
                Ok(()) => true,
                // (the file moved but a sidecar couldn't follow, nor the file go back: the photo is where its file is)
                Err(e) => {
                    failed.push(json!({"file": from, "error": e.message}));
                    e.moved
                }
            };
            if went {
                files += 1;
                for p in of_path.get(from.as_str()).into_iter().flatten().filter_map(|id| self.catalog.photo(*id)) {
                    if p.stand_in_for.is_some() {
                        ops.extend(crate::cmd::stand_in::raw_is_at(p, &to_s));
                    } else {
                        ops.push(crate::cmd::missing::relink_op(p.id, &to_s));
                    }
                    moved.push(p.id);
                }
            }
        }
        if !ops.is_empty() {
            self.apply_system(Op::Batch { ops })?;
            for id in &moved {
                self.media.forget(*id);
            }
        }
        // (counted without looking at the disk; a host stops when a call moves nothing)
        let (left, bytes_left) = self.icloud_movable_count();
        let activity = self.activity.clone();
        if let Some(ic) = self.icloud.as_mut() {
            if let Some((guard, done)) = ic.moving.as_mut() {
                *done = done.saturating_add(files as u64);
                guard.progress(*done, done.saturating_add(left as u64));
            }
            ic.moving_row(&activity, left);
            // (in the folder, they travel now)
            ic.dirty.extend(moved.iter().copied());
            ic.rev = ic.rev.wrapping_add(1);
        }
        Ok(json!({"moved": files, "failed": failed, "left": left, "bytesLeft": bytes_left}))
    }
}
