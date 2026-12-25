//! What a library takes on this computer's disk, and what is left there: the numbers behind
//! Settings ▸ Sync's storage section and the `sync.usage` command. (What the *server* takes is
//! [`lightcraft_catalog::sync::proto::Usage`], asked of it by [`crate::sync`].)
//!
//! Walking a library's folders reads every file's size, so a host with a UI runs [`measure`] on a
//! worker thread ([`Session::local_dirs`] gives it the folders to look at).

use std::path::{Path, PathBuf};

use lightcraft_catalog::sync::proto::{Disk, Files};
use serde::Serialize;

use crate::Session;
use crate::cloud_sync::is_remote;

/// Deepest folder level counted (copied originals may sit in dated sub-folders). A folder tree
/// is never followed through links, so this only bounds an unusually deep one.
pub(crate) const DEPTH: u32 = 12;

/// Where a library's files are on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalDirs {
    /// The library folder: its top-level files are the catalog, edits, presets and settings.
    pub library: PathBuf,
    /// Rendered thumbnails (safe to delete).
    pub thumbnails: PathBuf,
    /// Smart previews (`.lcsp`) and small previews (`.lcsm`), downloaded or built here.
    pub previews: PathBuf,
    /// Originals downloaded from the sync server.
    pub downloaded: PathBuf,
    /// Photos imported with "copy into library".
    pub imported: PathBuf,
}

/// What a library takes on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LocalUsage {
    /// Catalog, edits, presets and settings.
    pub library: u64,
    pub thumbnails: Files,
    pub smart: Files,
    pub mini: Files,
    pub downloaded: Files,
    pub imported: Files,
    /// The disk the library is on (`None`: this platform can't say).
    pub disk: Option<Disk>,
}

impl LocalUsage {
    /// Bytes the library takes in all.
    pub fn total(&self) -> u64 {
        [self.thumbnails, self.smart, self.mini, self.downloaded, self.imported].iter().fold(self.library, |t, f| t.saturating_add(f.bytes))
    }
}

/// Each file under `dir`, with its size (links are not followed; unreadable folders count as
/// empty).
pub(crate) fn walk(dir: &Path, depth: u32, found: &mut dyn FnMut(&Path, u64)) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let Ok(kind) = e.file_type() else { continue };
        if kind.is_dir() {
            if depth > 0 {
                walk(&e.path(), depth - 1, found);
            }
        } else if kind.is_file() {
            found(&e.path(), e.metadata().map_or(0, |m| m.len()));
        }
    }
}

fn has_extension(path: &Path, ext: &str) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// Measure a library's folders.
pub fn measure(dirs: &LocalDirs) -> LocalUsage {
    let sized = |dir: &Path, depth: u32| {
        let mut f = Files::default();
        walk(dir, depth, &mut |_, bytes| f = f.plus(Files { files: 1, bytes }));
        f
    };
    // smart and small previews share a folder: one walk sorts them by extension
    let (mut smart, mut mini) = (Files::default(), Files::default());
    walk(&dirs.previews, DEPTH, &mut |path, bytes| {
        if has_extension(path, "lcsp") {
            smart = smart.plus(Files { files: 1, bytes });
        } else if has_extension(path, "lcsm") {
            mini = mini.plus(Files { files: 1, bytes });
        }
    });
    LocalUsage {
        // the top level only: the folders below it are counted on their own
        library: sized(&dirs.library, 0).bytes,
        thumbnails: sized(&dirs.thumbnails, DEPTH),
        smart,
        mini,
        downloaded: sized(&dirs.downloaded, DEPTH),
        imported: sized(&dirs.imported, DEPTH),
        disk: disk_space(&dirs.library),
    }
}

/// Bytes on the file system holding `dir` (`None` when it can't say: no such folder, the web
/// build). Read with `statvfs`, not a `df` process: Settings ▸ Sync and the server's usage ask
/// for it at every look.
pub fn disk_space(dir: &Path) -> Option<Disk> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        // (Windows answers for the drive of a folder that isn't there)
        if !dir.exists() {
            return None;
        }
        let s = fs4::statvfs(dir).ok()?;
        Some(Disk { total: s.total_space(), free: s.available_space().min(s.total_space()) })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = dir;
        None
    }
}

/// Whether two answers of [`disk_space`] are about the same file system: the same size, and the
/// same room left to within a thousandth of it (the answers come moments apart, so a little that
/// was written in between shows). Two folders on one disk (bind mounts of a NAS volume, btrfs
/// subvolumes of one pool) answer alike; two disks almost never do. A file system with no size
/// (`/proc` and the like) is nothing's disk.
pub fn same_disk(a: Disk, b: Disk) -> bool {
    a.total > 0 && a.total == b.total && a.free.abs_diff(b.free) <= a.total / 1000
}

impl Session {
    /// Where this library's files are (`None`: not on a disk: the browser's storage, a library
    /// that isn't saved).
    pub fn local_dirs(&self) -> Option<LocalDirs> {
        let lib = self.library.as_ref().filter(|l| l.on_disk)?;
        Some(LocalDirs {
            library: lib.dir.clone(),
            thumbnails: lib.thumbs_dir(),
            previews: self.media.smart_dir.clone().unwrap_or_else(|| crate::smart::dir(&lib.dir)),
            downloaded: self.originals_dir()?,
            imported: lib.originals_dir(),
        })
    }

    /// (photos in the library, those whose file isn't on this device: only their previews are).
    /// Virtual copies and photos that stay on this device (`Local`) aren't counted.
    pub fn photo_counts(&self) -> (usize, usize) {
        let mut counts = (0, 0);
        for p in self.catalog.photos().filter(|p| !p.local && p.copy_of.is_none()) {
            counts.0 += 1;
            counts.1 += usize::from(is_remote(p));
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder of this process's own.
    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lc-usage-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0u8; bytes]).unwrap();
    }

    #[test]
    fn measures_each_folder_and_not_twice() {
        let tmp = temp_dir("measure");
        let lib = tmp.join("Library");
        let dirs = LocalDirs {
            library: lib.clone(),
            thumbnails: lib.join("thumbs"),
            previews: lib.join("Smart Previews"),
            downloaded: lib.join("sync").join("originals"),
            imported: lib.join("Originals"),
        };
        write(&lib.join("catalog.log"), 100);
        write(&lib.join("prefs.json"), 20);
        write(&dirs.thumbnails.join("a.jpg"), 7);
        write(&dirs.previews.join("a.lcsp"), 1000);
        write(&dirs.previews.join("b.lcsp"), 2000);
        write(&dirs.previews.join("a.lcsm"), 30);
        write(&dirs.previews.join("notes.txt"), 99_999);
        write(&dirs.downloaded.join("k1").join("IMG_1.CR3"), 5000);
        write(&dirs.imported.join("2024").join("05").join("x.dng"), 400);
        let u = measure(&dirs);
        assert_eq!(u.library, 120, "top-level files only");
        assert_eq!(u.thumbnails, Files { files: 1, bytes: 7 });
        assert_eq!(u.smart, Files { files: 2, bytes: 3000 });
        assert_eq!(u.mini, Files { files: 1, bytes: 30 });
        assert_eq!(u.downloaded, Files { files: 1, bytes: 5000 });
        assert_eq!(u.imported, Files { files: 1, bytes: 400 });
        assert_eq!(u.total(), 120 + 7 + 3000 + 30 + 5000 + 400);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_folders_are_empty() {
        let tmp = temp_dir("missing");
        let gone = tmp.join("nothing");
        let dirs = LocalDirs {
            library: gone.clone(),
            thumbnails: gone.join("t"),
            previews: gone.join("p"),
            downloaded: gone.join("d"),
            imported: gone.join("i"),
        };
        let u = measure(&dirs);
        assert_eq!(u.total(), 0);
        assert_eq!(u.disk, None, "no such disk");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn disks_are_told_apart_by_their_size_and_what_is_left() {
        let tb = 1_000_000_000_000u64;
        let a = Disk { total: 28 * tb, free: 10 * tb };
        assert!(same_disk(a, a));
        // the disk asked twice, a moment apart: some megabytes were written in between
        assert!(same_disk(a, Disk { free: a.free - 50_000_000, ..a }));
        assert!(same_disk(Disk { free: a.free - 50_000_000, ..a }, a));
        // another disk: a different size, or the same size with other contents
        assert!(!same_disk(a, Disk { total: 14 * tb, free: 10 * tb }));
        assert!(!same_disk(a, Disk { free: 9 * tb, ..a }));
        // a file system with no size isn't anything's disk
        assert!(!same_disk(Disk::default(), Disk::default()));
        assert!(!same_disk(Disk { total: 0, free: 0 }, a));
    }

    /// (Every native platform: `statvfs` needs no `df`, which Windows lacks and iOS can't start.)
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_disk_of_a_real_folder_is_known() {
        let tmp = temp_dir("disk");
        let d = disk_space(&tmp).expect("statvfs answers for the temp folder");
        assert!(d.total > 0 && d.free <= d.total);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
