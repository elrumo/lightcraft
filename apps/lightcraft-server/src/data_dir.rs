//! Can the server write in its data folder? A folder that belongs to someone else (a Docker volume made with the wrong
//! owner), a disk mounted read-only or a full one leaves a server that answers and keeps nothing: it says so in its
//! log, at the start and whenever that changes, and its health check fails for as long as it lasts.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::accounts;

/// A folder that could be written is taken for writable this long: anyone may ask for `/api/health`, and each look
/// writes a file. (One that couldn't is looked at every time, so a repair shows at once.)
const TRUSTED: Duration = Duration::from_secs(2);

/// What is wrong with the data folder, as its owner needs to read it (`None`: files can be written there).
pub fn problem(data: &Path) -> Option<String> {
    let e = accounts::probe_write(data).err()?;
    let who = if e.kind() == std::io::ErrorKind::PermissionDenied { owners(data) } else { None };
    Some(format!(
        "can't write in the data folder {}: {e}. Nothing can be saved, not even a new user.{} See docs/self-hosting.md, section 6",
        data.display(),
        who.unwrap_or_default()
    ))
}

/// Whose folder it is and who the server runs as, where the system tells.
#[cfg(unix)]
fn owners(data: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let owner = std::fs::metadata(data).ok()?.uid();
    // (Linux only: a process's own entry belongs to the user it runs as)
    match std::fs::metadata("/proc/self").ok().map(|m| m.uid()) {
        Some(me) if me != owner => Some(format!(" The folder belongs to uid {owner} and the server runs as uid {me}: make uid {me} its owner.")),
        Some(_) => None,
        None => Some(format!(" The folder belongs to uid {owner}: the server's user must be able to write there.")),
    }
}

#[cfg(not(unix))]
fn owners(_: &Path) -> Option<String> {
    None
}

/// The data folder of a running server, as last looked at.
pub(crate) struct Watch {
    data: PathBuf,
    seen: Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    /// When files could last be written.
    good: Option<Instant>,
    /// Said in the log that they can't be.
    told: bool,
}

impl Watch {
    pub(crate) fn new(data: &Path) -> Watch {
        Watch { data: data.to_path_buf(), seen: Mutex::new(Seen::default()) }
    }

    /// Can files be written there now? A change goes to the log.
    pub(crate) fn writable(&self) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.good.is_some_and(|t| t.elapsed() < TRUSTED) {
            return true;
        }
        match problem(&self.data) {
            Some(why) => {
                if !seen.told {
                    log::error!("{why}");
                }
                *seen = Seen { good: None, told: true };
                false
            }
            None => {
                if seen.told {
                    log::info!("the data folder {} can be written again", self.data.display());
                }
                *seen = Seen { good: Some(Instant::now()), told: false };
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_what_is_wrong_with_the_folder_and_leaves_nothing_in_a_good_one() {
        let dir = std::env::temp_dir().join(format!("lc-data-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = Watch::new(&dir);
        assert!(!w.writable(), "a folder that isn't there");
        assert!(problem(&dir).is_some_and(|p| p.contains(&dir.display().to_string()) && p.contains("Nothing can be saved")));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(w.writable(), "a repair shows at once");
        assert_eq!(problem(&dir), None);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the test file is gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn names_the_owner_of_a_folder_it_may_not_write_in() {
        // (root's own; whoever runs the tests as root may write there, and there is nothing to say)
        let Some(why) = problem(Path::new("/")) else { return };
        if why.contains("Permission denied") {
            assert!(why.contains("belongs to uid 0"), "{why}");
        }
    }
}
