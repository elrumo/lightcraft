//! The library's import copies and whether the server has them.
//!
//! A library that copies photos in keeps each original in its own `Originals` folder. Once the server has the
//! original (`sync.uploaded`), the copy on this computer is only a second one: [`Session::release_import_copies`]
//! makes the photo the server's again (its file in the catalog becomes the server's copy, as when a downloaded original
//! is evicted, see `evict.rs`), and the caller removes the file. Previews stay; Download Original brings the original back.
//!
//! The order matters: photos are relinked first and the files go after, so a file that couldn't be removed is only
//! wasted room, while a photo that pointed at a file already gone would be lost. Only files below the library's
//! `Originals` folder are ever named, and only for photos whose content hash the server has confirmed.

use std::collections::HashSet;
use std::path::Path;

use lightcraft_catalog::{Op, Photo, PhotoId, Source};
use serde_json::{Value, json};

use super::{SyncState, blob_key, content_path};
use crate::{EngineError, Result, Session};

/// A photo whose original this library keeps in its own `Originals` folder.
pub(crate) struct ImportCopy<'a> {
    pub photo: &'a Photo,
    /// The server has the original (the engine's `sync.uploaded` record of it).
    pub on_server: bool,
}

/// Why a photo's file is not removed, in the words a person reads.
fn skip(id: PhotoId, reason: &str) -> Value {
    json!({"id": id.0, "reason": reason})
}

impl Session {
    /// The library's import copies (photos in Recently Deleted, virtual copies, photos kept where they are and Local
    /// records are not): each with whether the server has its original.
    pub(crate) fn import_copies(&self) -> Vec<ImportCopy<'_>> {
        let Some(lib) = self.library.as_ref().filter(|l| l.on_disk) else { return Vec::new() };
        let dir = lib.originals_dir();
        let st = self.sync.as_ref();
        self.catalog
            .photos()
            .filter(|p| !p.local && !p.deleted && p.copy_of.is_none() && p.origin.is_none() && p.stand_in_for.is_none())
            .filter(|p| matches!(&p.source, Source::File { path } if Path::new(path).starts_with(&dir)))
            .map(|photo| {
                let photo: &Photo = photo;
                ImportCopy { photo, on_server: st.is_some_and(|st| blob_key(photo).is_some_and(|k| st.uploaded.contains(&k))) }
            })
            .collect()
    }

    /// Make these photos the server's again, for the files the caller is about to remove: each photo whose file is in
    /// the library's `Originals` folder, is there with the size the catalog has, and whose original the server has.
    /// → `{released: [{id, path, bytes}], skipped: [{id, reason}]}`; `path` is the file to remove. Needs a server this
    /// device is signed in to (the photos are read from it afterwards).
    pub fn release_import_copies(&mut self, ids: &[PhotoId]) -> Result<Value> {
        let Some(mut st) = self.sync.take() else { return Err(EngineError::Other("this library isn't synced".into())) };
        let result = self.release_with(&mut st, ids);
        self.sync = Some(st);
        result
    }

    fn release_with(&mut self, st: &mut SyncState, ids: &[PhotoId]) -> Result<Value> {
        if !st.signed_in() {
            return Err(EngineError::Other("sign in to the sync server first: the photos are read from its copy afterwards".into()));
        }
        let Some(dir) = self.library.as_ref().filter(|l| l.on_disk).map(|l| l.originals_dir()) else {
            return Err(EngineError::Other("this library has no Originals folder".into()));
        };
        let (mut released, mut skipped) = (Vec::new(), Vec::new());
        let mut seen = HashSet::new();
        for &id in ids {
            if !seen.insert(id) {
                continue;
            }
            let Some(p) = self.catalog.photo(id) else {
                skipped.push(skip(id, "no such photo"));
                continue;
            };
            if p.local || p.deleted || p.copy_of.is_some() || p.origin.is_some() || p.stand_in_for.is_some() {
                skipped.push(skip(id, "the library does not keep this photo's file"));
                continue;
            }
            let Source::File { path } = &p.source else {
                skipped.push(skip(id, "the photo has no file"));
                continue;
            };
            if !Path::new(path).starts_with(&dir) {
                skipped.push(skip(id, "its file is not in the library's Originals folder"));
                continue;
            }
            if !blob_key(p).is_some_and(|k| st.uploaded.contains(&k)) {
                skipped.push(skip(id, "the server does not have its original yet"));
                continue;
            }
            let Some(bytes) = std::fs::metadata(path).ok().filter(|m| m.is_file()).map(|m| m.len()) else {
                skipped.push(skip(id, "its file is not here"));
                continue;
            };
            // (a file changed since the library read it is not the one the server has)
            if p.file_size > 0 && bytes != p.file_size {
                skipped.push(skip(id, "its file changed since it was added"));
                continue;
            }
            let Some(server_path) = content_path(p) else {
                skipped.push(skip(id, "the photo has no content hash"));
                continue;
            };
            let old = path.clone();
            let op = Op::Relink {
                id,
                file_name: p.file_name.clone(),
                source: Source::File { path: server_path },
                format: None,
                kind: None,
                converted_from: None,
            };
            if let Err(e) = self.catalog.apply(op.clone()) {
                skipped.push(skip(id, &e.to_string()));
                continue;
            }
            self.pending_log.push(op);
            self.media.availability.forget(&old);
            self.media.forget(id);
            released.push(json!({"id": id.0, "path": old, "bytes": bytes}));
        }
        if !released.is_empty() {
            st.plan_gen += 1;
            st.planned = None;
        }
        Ok(json!({"released": released, "skipped": skipped}))
    }
}
