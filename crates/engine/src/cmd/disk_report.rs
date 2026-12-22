//! `library.diskReport`, `library.releasable`, `library.release` and `library.clearSpace`: what a library takes on
//! this computer, by what a person can do about it (a native frontend's Disk Space page).
//!
//! Nothing here deletes a photo's only copy: a photo's file is only named for removal when the server has the
//! original (see `cloud_sync/release.rs`), and the other things cleared are caches that are made again.

use std::path::Path;

use lightcraft_catalog::{Photo, PhotoId};
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd, str_param};
use crate::usage::{DEPTH, measure, walk};
use crate::{Result, Session};

/// The most photos one `library.releasable` answer lists (the call can ask for fewer).
const MOST: usize = 1000;
const DEFAULT: usize = 200;
/// The most photos one `library.release` call takes.
const MOST_RELEASED: usize = 5000;

/// One row of the report. `action` says what the frontend offers on it: `review` (a list of photos to pick from:
/// `library.releasable`), `send` (the server doesn't have them yet), `clear` (`library.clearSpace` with `id` as `what`),
/// `frontend` (the frontend's own files: it removes them), or `null` (nothing to do but look at it).
fn category(id: &str, files: u64, bytes: u64, path: Option<&Path>, action: Option<&str>) -> Value {
    json!({"id": id, "files": files, "bytes": bytes, "path": path.map(|p| p.to_string_lossy()), "action": action})
}

/// (files, bytes) of everything below `dir`.
fn folder(dir: &Path) -> (u64, u64) {
    let mut t = (0u64, 0u64);
    walk(dir, DEPTH, &mut |_, bytes| t = (t.0.saturating_add(1), t.1.saturating_add(bytes)));
    t
}

fn report(s: &mut Session, _: &Value) -> Result<Value> {
    const C: &str = "library.diskReport";
    let Some(dirs) = s.local_dirs() else { return Err(bad(C, "this library is not saved on a disk")) };
    let usage = measure(&dirs);
    let (mut unsent, mut on_server) = ((0u64, 0u64), (0u64, 0u64));
    for c in s.import_copies() {
        let t = if c.on_server { &mut on_server } else { &mut unsent };
        *t = (t.0.saturating_add(1), t.1.saturating_add(c.photo.file_size));
    }
    // (what the Originals folder holds beyond the photos' files: the files of photos since deleted, and anything put there)
    let other = (usage.imported.files.saturating_sub(unsent.0 + on_server.0), usage.imported.bytes.saturating_sub(unsent.1 + on_server.1));
    let lib = s.library.as_ref();
    let temp_dir = lib.map(|l| l.free_up_space_dir()).unwrap_or_default();
    let temp = folder(&temp_dir);
    let caches = lib.map_or((0, 0), |l| {
        [l.tiles_dir(), l.dir.join("search"), l.dir.join("decode-facts")]
            .iter()
            .map(|d| folder(d))
            .fold((0u64, 0u64), |a, b| (a.0.saturating_add(b.0), a.1.saturating_add(b.1)))
    });
    let st = s.sync_state();
    let categories = vec![
        category("originalsOnServer", on_server.0, on_server.1, Some(&dirs.imported), Some("review")),
        category("originalsUnsent", unsent.0, unsent.1, Some(&dirs.imported), Some("send")),
        category("originalsOther", other.0, other.1, Some(&dirs.imported), None),
        category("downloaded", usage.downloaded.files, usage.downloaded.bytes, Some(&dirs.downloaded), Some("clear")),
        category(
            "previews",
            usage.smart.files.saturating_add(usage.mini.files),
            usage.smart.bytes.saturating_add(usage.mini.bytes),
            Some(&dirs.previews),
            Some("clear"),
        ),
        category("thumbnails", usage.thumbnails.files, usage.thumbnails.bytes, Some(&dirs.thumbnails), Some("clear")),
        category("freeUpSpace", temp.0, temp.1, Some(&temp_dir), Some("frontend")),
        category("otherCaches", caches.0, caches.1, Some(&dirs.library), None),
        category("catalog", 0, usage.library, Some(&dirs.library), None),
    ];
    let total = usage.total().saturating_add(temp.1).saturating_add(caches.1);
    Ok(json!({
        "libraryPath": dirs.library,
        "total": total,
        "disk": usage.disk,
        "synced": st.is_some_and(|st| !st.config.library.is_empty() || st.signed_in()),
        "signedIn": st.is_some_and(|st| st.signed_in()),
        "categories": categories,
    }))
}

/// A photo as the list shows it.
fn row(p: &Photo) -> Value {
    let path = match &p.source {
        lightcraft_catalog::Source::File { path } => Some(path.as_str()),
        lightcraft_catalog::Source::Demo { .. } => None,
    };
    json!({
        "id": p.id.0, "fileName": p.file_name, "bytes": p.file_size, "kind": p.kind, "captured": p.captured, "path": path,
    })
}

fn releasable(s: &mut Session, p: &Value) -> Result<Value> {
    let count = |key: &str, default: usize| p.get(key).and_then(Value::as_u64).map_or(default, |n| usize::try_from(n).unwrap_or(usize::MAX));
    let (limit, offset) = (count("limit", DEFAULT).min(MOST), count("offset", 0));
    let mut ready: Vec<&Photo> = s.import_copies().into_iter().filter(|c| c.on_server).map(|c| c.photo).collect();
    let bytes = ready.iter().fold(0u64, |a, p| a.saturating_add(p.file_size));
    ready.sort_by(|a, b| b.file_size.cmp(&a.file_size).then(a.id.0.cmp(&b.id.0)));
    Ok(json!({
        "total": {"count": ready.len(), "bytes": bytes},
        "signedIn": s.sync_state().is_some_and(|st| st.signed_in()),
        "photos": ready.into_iter().skip(offset).take(limit).map(row).collect::<Vec<_>>(),
    }))
}

fn release(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "library.release";
    let ids: Vec<PhotoId> = p
        .get("ids")
        .and_then(Value::as_array)
        .ok_or_else(|| bad(C, "missing `ids` (a list of photo ids)"))?
        .iter()
        .filter_map(|v| v.as_u64().map(PhotoId))
        .take(MOST_RELEASED)
        .collect();
    s.release_import_copies(&ids)
}

/// Remove the files below `dir` that `which` picks → `{removed, bytes, failed}` (the folders stay).
fn remove_files(dir: &Path, which: impl Fn(&Path) -> bool) -> Value {
    let mut found = Vec::new();
    walk(dir, DEPTH, &mut |path, bytes| {
        if which(path) {
            found.push((path.to_path_buf(), bytes));
        }
    });
    let (mut removed, mut bytes, mut failed) = (0u64, 0u64, 0u64);
    for (path, size) in found {
        match std::fs::remove_file(&path) {
            Ok(()) => (removed, bytes) = (removed + 1, bytes.saturating_add(size)),
            Err(_) => failed += 1,
        }
    }
    json!({"removed": removed, "bytes": bytes, "failed": failed})
}

fn clear_space(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "library.clearSpace";
    let what = str_param(p, "what").ok_or_else(|| bad(C, "missing `what` (thumbnails, previews or downloaded)"))?;
    match what {
        "thumbnails" => {
            let dir = s.thumb_cache_dir().ok_or_else(|| bad(C, "this library is not saved on a disk"))?;
            Ok(remove_files(&dir, |_| true))
        }
        "previews" => {
            let dirs = s.local_dirs().ok_or_else(|| bad(C, "this library is not saved on a disk"))?;
            // (a folder somebody chose may be shared with other libraries)
            if dirs.previews != crate::smart::dir(&dirs.library) {
                return Err(bad(C, "the previews are in a folder that was chosen in Settings: clear them there"));
            }
            Ok(remove_files(&dirs.previews, |path| {
                path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lcsp") || e.eq_ignore_ascii_case("lcsm"))
            }))
        }
        "downloaded" => {
            let (originals, bytes) = s.clear_downloaded_originals()?;
            Ok(json!({"removed": originals, "bytes": bytes, "failed": 0}))
        }
        other => Err(bad(C, format!("unknown `what` `{other}` (thumbnails, previews or downloaded)"))),
    }
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(query "library.diskReport", "Library Disk Report", [], None,
        "{} → {libraryPath, total, disk: {total, free}, synced, signedIn, categories: [{id, files, bytes, path, action}]} — what the library takes on this computer by what can be done about it (ids: originalsOnServer, originalsUnsent, originalsOther, downloaded, previews, thumbnails, freeUpSpace, otherCaches, catalog; `action`: review | send | clear | frontend | null)",
        always, report),
        cmd!(query "library.releasable", "Originals the Server Has", [], None,
        "{limit?: 200 (at most 1000), offset?: 0} → {total: {count, bytes}, signedIn, photos: [{id, fileName, bytes, kind, captured, path}]} — photos whose original this library keeps in its Originals folder and the server has too, biggest first",
        always, releasable),
        cmd!(query "library.release", "Remove Originals the Server Has", [], None,
        "{ids: [photoId]} → {released: [{id, path, bytes}], skipped: [{id, reason}]} — makes each photo the server's again and names its file, which the caller removes (to the Trash where there is one); a photo whose original the server doesn't have, or whose file changed, is skipped",
        always, release),
        cmd!(query "library.clearSpace", "Clear Library Space", [], None,
        "{what: thumbnails | previews | downloaded} → {removed, bytes, failed} — thumbnails and previews are made again when wanted; downloaded originals the server has go (not those kept offline, open or selected)",
        always, clear_space),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EngineError;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lc-diskreport-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn files_are_removed_by_the_picker_and_folders_stay() {
        let dir = temp_dir("remove");
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a").join("x.lcsp"), [0u8; 10]).unwrap();
        std::fs::write(dir.join("a").join("y.lcsm"), [0u8; 5]).unwrap();
        std::fs::write(dir.join("notes.txt"), [0u8; 99]).unwrap();
        let r = remove_files(&dir, |p| p.extension().is_some_and(|e| e == "lcsp" || e == "lcsm"));
        assert_eq!(r, json!({"removed": 2, "bytes": 15, "failed": 0}));
        assert!(dir.join("notes.txt").is_file() && dir.join("a").is_dir(), "other files and the folders stay");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_folder_removes_nothing() {
        let r = remove_files(&std::env::temp_dir().join("lc-diskreport-nothing-here"), |_| true);
        assert_eq!(r, json!({"removed": 0, "bytes": 0, "failed": 0}));
    }

    #[test]
    fn a_library_with_no_disk_has_no_report_and_bad_calls_say_what_is_missing() {
        let mut s = Session::new();
        assert!(matches!(s.execute("library.diskReport", &json!({})), Err(EngineError::BadParams { .. })));
        assert!(s.execute("library.release", &json!({})).is_err(), "ids are required");
        assert!(s.execute("library.clearSpace", &json!({"what": "everything"})).is_err());
        assert!(s.execute("library.release", &json!({"ids": [1]})).is_err(), "a library with no sync releases nothing");
        assert_eq!(s.execute("library.releasable", &json!({})).unwrap()["total"], json!({"count": 0, "bytes": 0}));
    }
}
