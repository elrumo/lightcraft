//! What the server's work on photos could not do, and what it is doing right now.
//!
//! Every kind of work ([`Kind`]: the previews, each model's part, the colours, the lighter videos) files the photos it
//! couldn't do here, with the reason. A photo gets [`MAX_TRIES`] tries, further apart each time ([`WAITS`]); then it is
//! listed as one that couldn't be done until an admin has it tried again, and until then nothing waits for it. An admin can
//! also have photos skipped. The list is kept in each user's folder (`processing.json`), so a restart remembers it: photos
//! that couldn't be done get one more try after a restart (what was wrong may be mended), except those the server stopped
//! in the middle of.
//!
//! Those are known from the marks: while a photo is worked on, a small file in `<data>/processing/` names it. One that is
//! there when the server starts is a photo it died on (a decoder that ran out of memory, a power cut): it counts as a try,
//! so the photo waits its turn behind the others instead of being the first thing every start does.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lightcraft_vision::Key;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::accounts;
use crate::switch::Part;

/// The file in a user's folder.
const FILE: &str = "processing.json";
/// The folder in the data folder with a mark per photo being worked on.
const MARKS: &str = "processing";
/// Tries a photo gets before it is one that couldn't be done.
pub const MAX_TRIES: u32 = 3;
/// How long a photo waits after its first and its second failed try.
pub const WAITS: [Duration; 2] = [Duration::from_secs(10 * 60), Duration::from_secs(60 * 60)];
/// How often a changed list is written while the work goes on (what an admin does is written at once).
const SAVE_EVERY: Duration = Duration::from_secs(5);
/// The longest reason kept.
const REASON_MAX: usize = 400;
/// Why a photo the server died on failed.
const STOPPED: &str = "the server stopped while it was working on this one";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A kind of work the server does on photos.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Previews,
    /// Work a model does: descriptions for search, text, people, sensitive content.
    Model(Part),
    /// The colours of the photos (milliseconds each, no model: never shown as work).
    Colors,
    /// Lighter copies of videos.
    Video,
}

impl Kind {
    /// The kinds an admin sees, in the order they are shown.
    pub const SHOWN: [Kind; 6] =
        [Kind::Previews, Kind::Model(Part::Search), Kind::Model(Part::Text), Kind::Model(Part::Faces), Kind::Model(Part::Sensitive), Kind::Video];

    /// The name it goes by in the files and in the admin API.
    pub fn key(self) -> &'static str {
        match self {
            Kind::Previews => crate::work::PREVIEWS,
            Kind::Model(p) => p.key(),
            Kind::Colors => "colors",
            Kind::Video => "video",
        }
    }

    pub fn from_key(k: &str) -> Option<Kind> {
        Kind::SHOWN.into_iter().chain([Kind::Colors]).find(|x| x.key() == k)
    }
}

/// A photo a kind of work couldn't do, or was told to skip.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Entry {
    /// The photo's file name, to show.
    pub name: String,
    pub reason: String,
    pub tries: u32,
    /// When it was last tried (seconds since 1970).
    pub at: u64,
    /// When it is tried again (seconds since 1970; `None`: not by itself any more).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<u64>,
    /// An admin had it skipped.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
    /// The server stopped while it was working on it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// Its previews are there and were to be built again: it keeps the ones it has.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub again: bool,
    /// The server that tried it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
}

/// Where a photo in the ledger stands (one that isn't in it is simply to do).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// It failed before and is to be tried now, after the photos that never did.
    Due,
    /// It is tried again at this time (seconds since 1970).
    Later(u64),
    /// It had its tries.
    Failed,
    Skipped,
}

impl Standing {
    /// Nothing works on it now.
    pub fn blocks(self) -> bool {
        self != Standing::Due
    }
}

impl Entry {
    pub fn standing(&self, now: u64) -> Standing {
        match self.retry_at {
            _ if self.skipped => Standing::Skipped,
            Some(at) if at <= now => Standing::Due,
            Some(at) => Standing::Later(at),
            None => Standing::Failed,
        }
    }
}

/// What finished since the server started, for a count made a while ago to be brought up to date.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Moves {
    pub done: u64,
    pub failed: u64,
    pub later: u64,
}

/// A photo being worked on now.
#[derive(Clone, Debug)]
pub struct Running {
    pub user: String,
    pub kind: Kind,
    pub name: String,
    /// Photos worked on together (a batch a model takes at once).
    pub photos: usize,
    pub since: Instant,
}

type Entries = HashMap<Key, Entry>;

/// One user's photos that couldn't be done.
#[derive(Default)]
struct Book {
    kinds: HashMap<Kind, Entries>,
    changed: bool,
    saved: Option<Instant>,
}

/// The photos that couldn't be done, by user and kind of work, and the ones being worked on.
pub struct Ledger {
    /// The data folder (`None`: nothing is kept).
    data: Option<PathBuf>,
    waits: [Duration; 2],
    users: Mutex<HashMap<String, Book>>,
    moves: Mutex<HashMap<(String, Kind), Moves>>,
    /// Per user, how often an admin (or a new index) changed what there is to do: a count made before is out of date.
    epochs: Mutex<HashMap<String, u64>>,
    running: Mutex<Vec<(u64, Running)>>,
    next: AtomicU64,
    /// Held while a photo the server once died on is worked on: one at a time, so that the ones beside it aren't blamed.
    suspect: Mutex<()>,
}

impl Default for Ledger {
    fn default() -> Self {
        Ledger {
            data: None,
            waits: WAITS,
            users: Mutex::default(),
            moves: Mutex::default(),
            epochs: Mutex::default(),
            running: Mutex::default(),
            next: AtomicU64::new(0),
            suspect: Mutex::new(()),
        }
    }
}

/// The name a photo is shown by: the end of its path.
fn short(reason: &str) -> String {
    reason.chars().take(REASON_MAX).collect()
}

impl Ledger {
    /// The ledger of the server that keeps its files in `data`; `waits`: how long a photo waits after a failed try. The
    /// photos the last run died on are filed as failed.
    pub fn new(data: &Path, waits: [Duration; 2]) -> Ledger {
        let ledger = Ledger { data: Some(data.to_path_buf()), waits, ..Ledger::default() };
        ledger.recover();
        ledger
    }

    fn file(&self, user: &str) -> Option<PathBuf> {
        self.data.as_deref().map(|d| accounts::user_dir(d, user).join(FILE))
    }

    /// A user's list as kept (none, or damaged: empty). What failed for good is due once more, unless the server died on
    /// it: then only a new version of the server gives it another try.
    fn load(&self, user: &str) -> Book {
        let kept: BTreeMap<String, BTreeMap<String, Entry>> =
            self.file(user).and_then(|f| std::fs::read(f).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let mut book = Book::default();
        for (kind, list) in kept {
            let Some(kind) = Kind::from_key(&kind) else { continue };
            let entries = list.into_iter().filter_map(|(k, mut e)| {
                if !e.skipped && (!e.stopped || e.version != env!("CARGO_PKG_VERSION")) {
                    e.retry_at = Some(0);
                }
                Some((Key::from_hex(&k)?, e))
            });
            book.kinds.insert(kind, entries.collect());
        }
        book
    }

    fn with<R>(&self, user: &str, f: impl FnOnce(&mut Book) -> R) -> R {
        let mut users = lock(&self.users);
        if !users.contains_key(user) {
            let book = self.load(user);
            users.insert(user.to_string(), book);
        }
        f(users.entry(user.to_string()).or_default())
    }

    /// Write what changed: every [`SAVE_EVERY`] at most, or now.
    pub fn save(&self, now: bool) {
        let mut users = lock(&self.users);
        for (user, book) in users.iter_mut() {
            if !book.changed || !(now || book.saved.is_none_or(|t| t.elapsed() >= SAVE_EVERY)) {
                continue;
            }
            let Some(file) = self.file(user) else { continue };
            // (a user who was removed gets no folder again)
            if !file.parent().is_some_and(Path::is_dir) {
                continue;
            }
            let kept: BTreeMap<&str, BTreeMap<String, &Entry>> = book
                .kinds
                .iter()
                .filter(|(_, list)| !list.is_empty())
                .map(|(kind, list)| (kind.key(), list.iter().map(|(k, e)| (k.to_hex(), e)).collect()))
                .collect();
            book.saved = Some(Instant::now());
            match accounts::write_private_json(&file, &kept) {
                Ok(()) => book.changed = false,
                Err(e) => log::warn!("what couldn't be done of {user}'s photos isn't kept: {e}"),
            }
        }
    }

    // ---- what a kind of work couldn't do ---------------------------------------------------------------------------

    /// `kind` couldn't do this photo. Whether it is tried again by itself.
    pub fn failed(&self, user: &str, kind: Kind, key: Key, name: &str, reason: &str) -> bool {
        self.file_failure(user, kind, key, Entry { name: name.to_string(), reason: short(reason), ..Entry::default() })
    }

    /// [`Ledger::failed`] for previews that are there and were to be built again.
    pub fn failed_again(&self, user: &str, key: Key, name: &str, reason: &str) -> bool {
        self.file_failure(user, Kind::Previews, key, Entry { name: name.to_string(), reason: short(reason), again: true, ..Entry::default() })
    }

    fn file_failure(&self, user: &str, kind: Kind, key: Key, mut e: Entry) -> bool {
        e.at = accounts::now();
        e.version = env!("CARGO_PKG_VERSION").to_string();
        let later = self.with(user, |book| {
            let list = book.kinds.entry(kind).or_default();
            let before = list.get(&key);
            e.tries = before.map_or(0, |b| b.tries).saturating_add(1);
            e.skipped = before.is_some_and(|b| b.skipped);
            let wait = usize::try_from(e.tries).ok().and_then(|n| self.waits.get(n.saturating_sub(1)));
            e.retry_at = wait.map(|w| e.at.saturating_add(w.as_secs()));
            let later = e.retry_at.is_some();
            list.insert(key, e);
            book.changed = true;
            later
        });
        let mut moves = lock(&self.moves);
        let m = moves.entry((user.to_string(), kind)).or_default();
        if later {
            m.later += 1;
        } else {
            m.failed += 1;
        }
        drop(moves);
        self.save(false);
        later
    }

    /// This photo that failed isn't tried again by itself: trying it again can't change anything.
    pub fn give_up(&self, user: &str, kind: Kind, key: &Key) {
        self.with(user, |book| {
            if let Some(e) = book.kinds.get_mut(&kind).and_then(|l| l.get_mut(key)) {
                e.retry_at = None;
                book.changed = true;
            }
        });
    }

    /// `kind` did this photo.
    pub fn done(&self, user: &str, kind: Kind, key: &Key) {
        self.forget(user, kind, key);
        self.count_done(user, kind, 1);
    }

    /// `kind` did `n` more photos (a device's results).
    pub fn count_done(&self, user: &str, kind: Kind, n: usize) {
        lock(&self.moves).entry((user.to_string(), kind)).or_default().done += n as u64;
    }

    /// Nothing is known against this photo any more.
    pub fn forget(&self, user: &str, kind: Kind, key: &Key) {
        self.with(user, |book| {
            if book.kinds.get_mut(&kind).is_some_and(|l| l.remove(key).is_some()) {
                book.changed = true;
            }
        });
    }

    /// This photo's previews are new: what the models couldn't read of the old ones is tried again (its tries stay counted,
    /// so a photo that is never right ends).
    pub fn previews_new(&self, user: &str, key: &Key) {
        self.with(user, |book| {
            for (kind, list) in &mut book.kinds {
                if matches!(kind, Kind::Model(_) | Kind::Colors)
                    && let Some(e) = list.get_mut(key)
                {
                    e.retry_at = Some(0);
                    book.changed = true;
                }
            }
        });
    }

    /// How long a photo, or a model that doesn't work, waits the first time.
    pub fn first_wait(&self) -> Duration {
        self.waits[0].max(Duration::from_millis(100))
    }

    pub fn moves(&self, user: &str, kind: Kind) -> Moves {
        lock(&self.moves).get(&(user.to_string(), kind)).copied().unwrap_or_default()
    }

    /// Where `kind`'s photos in the ledger stand now.
    pub fn standings(&self, user: &str, kind: Kind) -> HashMap<Key, Standing> {
        let now = accounts::now();
        self.with(user, |book| book.kinds.get(&kind).map(|l| l.iter().map(|(k, e)| (*k, e.standing(now))).collect()).unwrap_or_default())
    }

    /// Where one photo stands (`None`: nothing against it).
    pub fn standing(&self, user: &str, kind: Kind, key: &Key) -> Option<Standing> {
        let now = accounts::now();
        self.with(user, |book| book.kinds.get(&kind)?.get(key).map(|e| e.standing(now)))
    }

    pub fn entry(&self, user: &str, kind: Kind, key: &Key) -> Option<Entry> {
        self.with(user, |book| book.kinds.get(&kind)?.get(key).cloned())
    }

    /// How many photos `kind` couldn't do so far (tried again later or not; those an admin had skipped aside).
    pub fn unable(&self, user: &str, kind: Kind) -> usize {
        self.with(user, |book| book.kinds.get(&kind).map_or(0, |l| l.values().filter(|e| !e.skipped).count()))
    }

    /// Every photo in `kind`'s list.
    pub fn entries(&self, user: &str, kind: Kind) -> Vec<(Key, Entry)> {
        self.with(user, |book| book.kinds.get(&kind).map(|l| l.iter().map(|(k, e)| (*k, e.clone())).collect()).unwrap_or_default())
    }

    /// Keep only the photos `keep` names in `kind`'s list (the others were deleted, or are done).
    pub fn prune(&self, user: &str, kind: Kind, keep: impl Fn(&Key) -> bool) {
        self.with(user, |book| {
            if let Some(list) = book.kinds.get_mut(&kind) {
                let before = list.len();
                list.retain(|k, _| keep(k));
                book.changed |= list.len() != before;
            }
        });
    }

    // ---- what an admin does ----------------------------------------------------------------------------------------

    /// Change the entries of `kind` that `only` names (`None`: all), and note that the counts changed.
    fn change(&self, user: &str, kind: Kind, only: Option<&[Key]>, mut f: impl FnMut(&mut Entry) -> bool) -> usize {
        let n = self.with(user, |book| {
            let Some(list) = book.kinds.get_mut(&kind) else { return 0 };
            let mut n = 0;
            for (_, e) in list.iter_mut().filter(|(k, _)| only.is_none_or(|o| o.contains(k))) {
                n += usize::from(f(e));
            }
            book.changed |= n > 0;
            n
        });
        self.touch(user);
        self.save(true);
        n
    }

    /// Try the photos `kind` couldn't do again now (`only` these, or all of them). How many.
    pub fn retry(&self, user: &str, kind: Kind, only: Option<&[Key]>) -> usize {
        self.change(user, kind, only, |e| {
            let again = !e.skipped;
            if again {
                e.retry_at = Some(0);
            }
            again
        })
    }

    /// Leave these photos out of `kind`, by key and name.
    pub fn skip(&self, user: &str, kind: Kind, photos: &[(Key, String)]) -> usize {
        self.with(user, |book| {
            let list = book.kinds.entry(kind).or_default();
            for (key, name) in photos {
                let e = list.entry(*key).or_default();
                if e.name.is_empty() {
                    e.name.clone_from(name);
                }
                e.skipped = true;
                e.at = accounts::now();
            }
            book.changed |= !photos.is_empty();
        });
        self.touch(user);
        self.save(true);
        photos.len()
    }

    /// Take these photos (`None`: all) back from the skipped ones: they are tried again.
    pub fn unskip(&self, user: &str, kind: Kind, only: Option<&[Key]>) -> usize {
        self.change(user, kind, only, |e| {
            let was = e.skipped;
            if was {
                (e.skipped, e.retry_at) = (false, Some(0));
            }
            was
        })
    }

    /// `kind` starts over for `user`: nothing it couldn't do is held against a photo (what an admin skipped stays skipped).
    pub fn start_over(&self, user: &str, kind: Kind) {
        self.with(user, |book| {
            if let Some(list) = book.kinds.get_mut(&kind) {
                list.retain(|_, e| e.skipped);
                book.changed = true;
            }
        });
        self.touch(user);
        self.save(true);
    }

    /// What there is to do for `user` changed other than by doing it: counts made before are out of date.
    pub fn touch(&self, user: &str) {
        *lock(&self.epochs).entry(user.to_string()).or_default() += 1;
    }

    pub fn epoch(&self, user: &str) -> u64 {
        lock(&self.epochs).get(user).copied().unwrap_or(0)
    }

    // ---- what is being worked on -------------------------------------------------------------------------------------

    /// `kind` starts on these photos of `user`'s, until the returned value goes: they are the ones being worked on, and
    /// if the server dies before then, the next start knows.
    pub fn begin(&self, user: &str, kind: Kind, photos: &[(Key, &str)]) -> Turn<'_> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let name = photos.first().map(|p| p.1.to_string()).unwrap_or_default();
        lock(&self.running).push((id, Running { user: user.to_string(), kind, name, photos: photos.len(), since: Instant::now() }));
        let mark = self.data.as_deref().map(|d| d.join(MARKS).join(format!("{}-{id}.json", kind.key())));
        if let Some(path) = &mark {
            let list: Vec<Value> = photos.iter().map(|(k, n)| json!([k.to_hex(), n])).collect();
            let bytes = json!({"user": user, "kind": kind.key(), "photos": list}).to_string();
            // (not flushed to the disk: a program that dies leaves it there all the same)
            if std::fs::write(path, &bytes).is_err() && path.parent().is_some_and(|d| std::fs::create_dir_all(d).is_ok()) {
                let _ = std::fs::write(path, &bytes);
            }
        }
        Turn { ledger: self, id, mark }
    }

    /// The photos being worked on, the longest first.
    pub fn running(&self, kind: Kind) -> Vec<Running> {
        let mut out: Vec<Running> = lock(&self.running).iter().filter(|(_, r)| r.kind == kind).map(|(_, r)| r.clone()).collect();
        out.sort_by_key(|r| r.since);
        out
    }

    /// Wait to be the only one working on a photo the server once died on (`None`: it never did).
    pub fn alone(&self, user: &str, kind: Kind, key: &Key) -> Option<MutexGuard<'_, ()>> {
        self.entry(user, kind, key).filter(|e| e.stopped).map(|_| lock(&self.suspect))
    }

    /// File the photos the last run died on.
    fn recover(&self) {
        let Some(dir) = self.data.as_deref().map(|d| d.join(MARKS)) else { return };
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        for path in rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")) {
            let mark: Value = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            let _ = std::fs::remove_file(&path);
            let (Some(user), Some(kind)) =
                (mark["user"].as_str().filter(|u| accounts::valid_name(u)), mark["kind"].as_str().and_then(Kind::from_key))
            else {
                continue;
            };
            for p in mark["photos"].as_array().into_iter().flatten() {
                let (Some(key), name) = (p[0].as_str().and_then(Key::from_hex), p[1].as_str().unwrap_or_default()) else { continue };
                log::warn!("{user}: the server stopped in the middle of {} ({name}): it is tried again later", kind.key());
                let again = kind == Kind::Previews && self.data.as_deref().is_some_and(|d| has_previews(d, user, &key));
                self.file_failure(
                    user,
                    kind,
                    key,
                    Entry { name: name.to_string(), reason: STOPPED.to_string(), stopped: true, again, ..Entry::default() },
                );
            }
        }
        self.save(true);
    }
}

/// Whether `user`'s photo `key` has its previews on this server.
fn has_previews(data: &Path, user: &str, key: &Key) -> bool {
    !crate::folders::previews_missing(&accounts::user_dir(data, user).join("blobs"), &key.to_hex())
}

/// The time some photos are being worked on ([`Ledger::begin`]).
pub struct Turn<'a> {
    ledger: &'a Ledger,
    id: u64,
    mark: Option<PathBuf>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        lock(&self.ledger.running).retain(|(id, _)| *id != self.id);
        if let Some(path) = &self.mark {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: Kind = Kind::Model(Part::Text);

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lc-server-ledger-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(accounts::user_dir(&d, "ann")).unwrap();
        d
    }

    #[test]
    fn a_photo_gets_three_tries_further_apart_then_is_listed_as_failed() {
        let l = Ledger::default();
        let key = Key([1; 16]);
        assert_eq!(l.standing("ann", TEXT, &key), None);
        assert!(l.failed("ann", TEXT, key, "a.jpg", "no"), "tried again");
        let first = l.entry("ann", TEXT, &key).unwrap();
        assert_eq!((first.tries, first.retry_at), (1, Some(first.at + 600)));
        assert!(matches!(l.standing("ann", TEXT, &key), Some(Standing::Later(_))));
        assert!(l.failed("ann", TEXT, key, "a.jpg", "no"));
        let second = l.entry("ann", TEXT, &key).unwrap();
        assert_eq!((second.tries, second.retry_at), (2, Some(second.at + 3600)));
        assert!(!l.failed("ann", TEXT, key, "a.jpg", "still no"), "that was the last by itself");
        assert_eq!(l.standing("ann", TEXT, &key), Some(Standing::Failed));
        assert_eq!(l.moves("ann", TEXT), Moves { done: 0, failed: 1, later: 2 });
        assert_eq!(l.standing("ann", Kind::Previews, &key), None, "each kind of work has its own list");
        assert_eq!(l.standing("bob", TEXT, &key), None, "and each user");

        // an admin has it tried again: one more try, and a failure is final at once
        assert_eq!(l.retry("ann", TEXT, None), 1);
        assert_eq!(l.standing("ann", TEXT, &key), Some(Standing::Due));
        assert!(!l.failed("ann", TEXT, key, "a.jpg", "no"));
        assert_eq!(l.entry("ann", TEXT, &key).unwrap().tries, 4);
        // and a photo that is done is off the list
        l.done("ann", TEXT, &key);
        assert_eq!((l.standing("ann", TEXT, &key), l.moves("ann", TEXT).done), (None, 1));
    }

    #[test]
    fn skipped_photos_stay_skipped_until_an_admin_says_so() {
        let dir = temp("skip");
        let (a, b) = (Key([1; 16]), Key([2; 16]));
        let l = Ledger::new(&dir, WAITS);
        l.failed("ann", TEXT, a, "a.jpg", "no");
        let before = l.epoch("ann");
        assert_eq!(l.skip("ann", TEXT, &[(a, "a.jpg".into()), (b, "b.jpg".into())]), 2);
        assert!(l.epoch("ann") > before, "counts made before are out of date");
        assert_eq!((l.standing("ann", TEXT, &a), l.standing("ann", TEXT, &b)), (Some(Standing::Skipped), Some(Standing::Skipped)));
        assert_eq!(l.retry("ann", TEXT, None), 0, "retrying what failed leaves the skipped ones");
        l.start_over("ann", TEXT);
        // a restart remembers
        let l = Ledger::new(&dir, WAITS);
        assert_eq!(l.standing("ann", TEXT, &a), Some(Standing::Skipped));
        assert_eq!(l.unskip("ann", TEXT, Some(&[a])), 1);
        assert_eq!((l.standing("ann", TEXT, &a), l.standing("ann", TEXT, &b)), (Some(Standing::Due), Some(Standing::Skipped)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_gives_what_failed_another_try_but_not_what_the_server_died_on() {
        let dir = temp("restart");
        let (bad, killer) = (Key([1; 16]), Key([2; 16]));
        let l = Ledger::new(&dir, WAITS);
        for _ in 0..3 {
            l.failed("ann", TEXT, bad, "bad.jpg", "no");
        }
        assert_eq!(l.standing("ann", TEXT, &bad), Some(Standing::Failed));
        l.save(true);
        // the server dies in the middle of a photo, three times
        for tries in 1..=3 {
            std::mem::forget(l.begin("ann", TEXT, &[(killer, "killer.cr3")]));
            let next = Ledger::new(&dir, WAITS);
            let e = next.entry("ann", TEXT, &killer).unwrap();
            assert_eq!((e.tries, e.stopped, e.name.as_str()), (tries, true, "killer.cr3"));
            assert_eq!(std::fs::read_dir(dir.join(MARKS)).unwrap().count(), 0, "counted once");
            assert!(next.standing("ann", TEXT, &killer).unwrap().blocks(), "not the first thing the server does");
            assert_eq!(next.standing("ann", TEXT, &bad), Some(Standing::Due), "what only failed is tried once more");
            assert!(next.alone("ann", TEXT, &killer).is_some() && next.alone("ann", TEXT, &bad).is_none());
        }
        let last = Ledger::new(&dir, WAITS);
        assert_eq!(last.standing("ann", TEXT, &killer), Some(Standing::Failed), "had its tries: a restart doesn't give it more");
        // an ordinary end of the work leaves no mark
        drop(last.begin("ann", TEXT, &[(bad, "bad.jpg")]));
        assert_eq!(std::fs::read_dir(dir.join(MARKS)).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_files_are_an_empty_list() {
        let dir = temp("damaged");
        std::fs::write(accounts::user_dir(&dir, "ann").join(FILE), b"{not json").unwrap();
        std::fs::create_dir_all(dir.join(MARKS)).unwrap();
        for (n, junk) in
            [&b"{"[..], b"[]", br#"{"user":"../x","kind":"text","photos":[["00",1]]}"#, br#"{"user":"ann","kind":"text","photos":[3,["zz","a"]]}"#]
                .iter()
                .enumerate()
        {
            std::fs::write(dir.join(MARKS).join(format!("{n}.json")), junk).unwrap();
        }
        let l = Ledger::new(&dir, WAITS);
        assert!(l.entries("ann", TEXT).is_empty());
        l.failed("ann", TEXT, Key([3; 16]), "c.jpg", &"x".repeat(5000));
        l.save(true);
        let e = Ledger::new(&dir, WAITS).entry("ann", TEXT, &Key([3; 16])).unwrap();
        assert_eq!((e.tries, e.reason.len()), (1, REASON_MAX), "and it can be written over");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_previews_give_the_models_another_look() {
        let l = Ledger::default();
        let key = Key([1; 16]);
        l.failed("ann", TEXT, key, "a.jpg", "its preview can't be read");
        l.failed("ann", Kind::Previews, key, "a.jpg", "no");
        l.previews_new("ann", &key);
        assert_eq!((l.standing("ann", TEXT, &key), l.entry("ann", TEXT, &key).unwrap().tries), (Some(Standing::Due), 1));
        assert!(l.standing("ann", Kind::Previews, &key).is_some(), "the previews' own list is settled by building them");
        let running = l.begin("ann", TEXT, &[(key, "a.jpg"), (Key([2; 16]), "b.jpg")]);
        assert_eq!(l.running(TEXT).first().map(|r| (r.name.clone(), r.photos)), Some(("a.jpg".into(), 2)));
        assert!(l.running(Kind::Previews).is_empty());
        drop(running);
        assert!(l.running(TEXT).is_empty());
    }
}
