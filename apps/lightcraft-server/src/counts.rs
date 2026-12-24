//! Where every photo of a user stands with each kind of work: one definition, used by the workers to find what to do, by
//! the claims of the user's devices, and by every count the admin page and the devices show.
//!
//! The photos are the distinct contents in the library ([`crate::vision::hashed`]): a photo in two folders is one, a deleted
//! one is none. Each is in exactly one [`Place`] per kind, so `total = done + left + waiting + failed + skipped`:
//!
//! - **done**: the result is here;
//! - **left**: it can be done now (`running`, the ones being done, are among them);
//! - **waiting**, for something it names: its previews being built, its original (no device has uploaded it, or its library
//!   folder isn't there), the user's device that took this work over and hasn't come lately, or its next try after a failure;
//! - **failed**: it had its tries ([`crate::ledger`]), or it has no previews and never will;
//! - **skipped**: an admin said so.
//!
//! Counting goes over the whole library and looks for files, so a big one is counted by a thread of its own ([`run`]) now and
//! then, and what finished since is added ([`crate::ledger::Moves`]); a small one is counted when asked.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lightcraft_catalog::{MediaKind, Photo};
use lightcraft_vision::Key;

use crate::State;
use crate::accounts;
use crate::api::{self, UserLib};
use crate::ledger::{Entry, Kind, Moves, Standing};
use crate::switch::Part;

/// A library of this many photos is counted when asked, without waiting for the counting thread.
const SMALL: usize = 2_000;
/// A count that took no longer than this is made again when asked, too.
const QUICK: Duration = Duration::from_millis(60);
/// How long a count is good for at least, and how many times what it took to make.
const FRESH: Duration = Duration::from_millis(250);
const FRESH_TIMES: u32 = 20;
/// The oldest a count gets while someone looks.
const STALE: Duration = Duration::from_secs(5 * 60);
/// Photos listed per kind and list at most (the counts are of all of them).
const LIST_MAX: usize = 5_000;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a photo waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wait {
    /// Its previews, which are being built or will be.
    Preview,
    /// Its original: it isn't on this server.
    Original,
    /// A device of the user's that does this work for them and hasn't come lately.
    Device,
    /// Its next try, after a failure.
    Retry,
}

impl Wait {
    pub(crate) fn word(self) -> &'static str {
        match self {
            Wait::Preview => "preview",
            Wait::Original => "original",
            Wait::Device => "device",
            Wait::Retry => "retry",
        }
    }
}

/// Where a photo stands with a kind of work.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Place {
    Done,
    /// It can be done now, from this file (`due`: it failed before, so it goes after the photos that didn't).
    Left {
        file: PathBuf,
        due: bool,
    },
    Waiting(Wait),
    /// `previews`: it is the previews that couldn't be built.
    Failed {
        previews: bool,
    },
    Skipped,
}

/// How many photos are in each place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Tally {
    pub done: usize,
    pub left: usize,
    pub preview: usize,
    pub original: usize,
    pub device: usize,
    pub retry: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl Tally {
    pub(crate) fn waiting(&self) -> usize {
        self.preview + self.original + self.device + self.retry
    }

    pub(crate) fn total(&self) -> usize {
        self.done + self.left + self.waiting() + self.failed + self.skipped
    }

    /// The photos that will be done without anyone doing anything about them: what a progress bar should wait for.
    pub(crate) fn coming(&self) -> usize {
        self.left + self.preview + self.device
    }

    /// The photos this server can do something about: all but the ones that failed for good, the skipped ones and the ones whose
    /// original isn't here. A bar that measures against these is full when the work is finished.
    pub(crate) fn doable(&self) -> usize {
        self.done + self.coming() + self.retry
    }

    fn add(&mut self, place: &Place) {
        let n = match place {
            Place::Done => &mut self.done,
            Place::Left { .. } => &mut self.left,
            Place::Waiting(Wait::Preview) => &mut self.preview,
            Place::Waiting(Wait::Original) => &mut self.original,
            Place::Waiting(Wait::Device) => &mut self.device,
            Place::Waiting(Wait::Retry) => &mut self.retry,
            Place::Failed { .. } => &mut self.failed,
            Place::Skipped => &mut self.skipped,
        };
        *n += 1;
    }

    pub(crate) fn plus(self, o: Tally) -> Tally {
        Tally {
            done: self.done + o.done,
            left: self.left + o.left,
            preview: self.preview + o.preview,
            original: self.original + o.original,
            device: self.device + o.device,
            retry: self.retry + o.retry,
            failed: self.failed + o.failed,
            skipped: self.skipped + o.skipped,
        }
    }

    /// Take `n` photos from the ones that are not done yet, those left first. How many there were.
    fn take(&mut self, n: u64) -> usize {
        let mut wanted = usize::try_from(n).unwrap_or(usize::MAX);
        let mut taken = 0;
        for from in [&mut self.left, &mut self.retry, &mut self.device, &mut self.preview] {
            let some = wanted.min(*from);
            (*from, wanted, taken) = (*from - some, wanted - some, taken + some);
        }
        taken
    }

    /// The same count with what finished since it was made (`since`, up to `now`).
    fn moved(mut self, since: Moves, now: Moves) -> Tally {
        self.done += self.take(now.done.saturating_sub(since.done));
        self.failed += self.take(now.failed.saturating_sub(since.failed));
        self.retry += self.take(now.later.saturating_sub(since.later));
        self
    }
}

/// A photo that isn't done, for the lists an admin reads.
#[derive(Clone, Debug)]
pub(crate) struct Item {
    pub key: Key,
    pub name: String,
    pub place: Place,
}

/// One user's photos counted for one kind of work.
#[derive(Clone, Debug, Default)]
pub(crate) struct Count {
    pub tally: Tally,
    /// The photos waiting, failed or skipped ([`LIST_MAX`] of each at most).
    pub items: Vec<Item>,
    since: Moves,
}

/// One user's photos counted for every kind of work that is on for them.
#[derive(Debug)]
pub(crate) struct Survey {
    at: Instant,
    took: Duration,
    epoch: u64,
    photos: usize,
    kinds: HashMap<Kind, Count>,
}

impl Survey {
    fn age_limit(&self) -> Duration {
        (self.took * FRESH_TIMES).clamp(FRESH, STALE)
    }

    /// `kind`'s counts as they are now (`None`: it isn't on for this user).
    pub(crate) fn tally(&self, st: &State, user: &str, kind: Kind) -> Option<Tally> {
        self.kinds.get(&kind).map(|c| c.tally.moved(c.since, st.ledger.moves(user, kind)))
    }
}

/// The counts made so far, and the users whose counts are asked for.
#[derive(Default)]
pub(crate) struct Surveys {
    made: Mutex<HashMap<String, Arc<Survey>>>,
    wanted: Mutex<BTreeSet<String>>,
    bell: Condvar,
}

impl Surveys {
    pub(crate) fn shut_down(&self) {
        self.bell.notify_all();
    }

    /// The last count of `user`'s photos, however old.
    fn last(&self, user: &str) -> Option<Arc<Survey>> {
        lock(&self.made).get(user).cloned()
    }

    fn ask(&self, user: &str) {
        lock(&self.wanted).insert(user.to_string());
        self.bell.notify_all();
    }
}

/// `user`'s photos counted: now when that is quick, else as last counted while the counting thread does it again (`None`
/// until its first count is made). `true`: a newer count is on its way.
pub(crate) fn survey(st: &State, user: &str) -> (Option<Arc<Survey>>, bool) {
    let last = st.surveys.last(user);
    let current = last.as_ref().is_some_and(|s| s.epoch == st.ledger.epoch(user));
    if current && last.as_ref().is_some_and(|s| s.at.elapsed() < s.age_limit()) {
        return (last, false);
    }
    let quick = match &last {
        Some(s) => s.took <= QUICK || s.photos <= SMALL,
        None => api::lib(st, user).is_ok_and(|l| lock(&l).catalog().len() <= SMALL),
    };
    if quick {
        return (take(st, user), false);
    }
    st.surveys.ask(user);
    (last, !current)
}

/// `kind`'s counts for `user` (`None`: not on for them, or not counted yet).
pub(crate) fn tally(st: &State, user: &str, kind: Kind) -> Option<Tally> {
    if kind == Kind::Video {
        return Some(st.video.tally(st, user));
    }
    survey(st, user).0?.tally(st, user, kind)
}

/// `kind`'s counts for `user`, as well as they are known: until the first count is made, what has a result is done and the
/// rest of the `photos` is left.
pub(crate) fn tally_or_guess(st: &State, user: &str, kind: Kind, photos: usize) -> Tally {
    tally(st, user, kind).unwrap_or_else(|| {
        let done = match kind {
            Kind::Model(part) => st.vision.have(&st.data, user, part).map_or(0, |h| h.len().min(photos)),
            _ => 0,
        };
        Tally { done, left: photos.saturating_sub(done), ..Tally::default() }
    })
}

/// The counting thread: the libraries too big to count while someone waits.
pub(crate) fn run(st: &Arc<State>) {
    while !st.vision.stopping() {
        let next = lock(&st.surveys.wanted).pop_first();
        if let Some(user) = next {
            if let Err(e) = lightcraft_engine::guard::catch("counting photos", || drop(take(st, &user))) {
                log::warn!("counting {user}'s photos: {e}");
            }
            continue;
        }
        let wanted = lock(&st.surveys.wanted);
        if wanted.is_empty() {
            let _ = st.surveys.bell.wait_timeout(wanted, Duration::from_secs(5));
        }
    }
}

/// Count `user`'s photos now, for every kind of work that is on for them.
fn take(st: &State, user: &str) -> Option<Arc<Survey>> {
    let at = Instant::now();
    let epoch = st.ledger.epoch(user);
    let lib = api::lib(st, user).ok()?;
    let photos = crate::vision::hashed(&lock(&lib));
    let mut kinds = HashMap::new();
    let models = [Part::Search, Part::Text, Part::Faces, Part::Sensitive].into_iter().filter(|p| crate::vision::on(st, user, *p)).map(Kind::Model);
    for kind in std::iter::once(Kind::Previews).chain(models) {
        match count(st, user, kind, &lib, &photos) {
            Ok(c) => {
                kinds.insert(kind, c);
            }
            Err(e) => log::warn!("counting {user}'s photos for {}: {e}", kind.key()),
        }
    }
    let made = Arc::new(Survey { at, took: at.elapsed(), epoch, photos: photos.len(), kinds });
    lock(&st.surveys.made).insert(user.to_string(), made.clone());
    Some(made)
}

fn count(st: &State, user: &str, kind: Kind, lib: &Arc<Mutex<UserLib>>, photos: &[(Key, Arc<Photo>)]) -> Result<Count, String> {
    let since = st.ledger.moves(user, kind);
    let lens = Lens::new(st, user, kind, lib)?;
    let mut c = Count { since, ..Count::default() };
    let mut undone = HashSet::new();
    // (what is listed: photos waiting, failed and skipped, so many of each)
    let mut listed = [0usize; 3];
    for (key, photo) in photos {
        let place = lens.place(key, photo);
        c.tally.add(&place);
        let list = match place {
            Place::Done if kind == Kind::Previews && lens.blocked.contains_key(key) => {
                // (its previews are there: what failed was building them again)
                undone.insert(*key);
                continue;
            }
            Place::Done => continue,
            Place::Waiting(_) => 0,
            Place::Failed { .. } => 1,
            Place::Skipped => 2,
            Place::Left { .. } => {
                undone.insert(*key);
                continue;
            }
        };
        undone.insert(*key);
        if let Some(n) = listed.get_mut(list).filter(|n| **n < LIST_MAX) {
            *n += 1;
            c.items.push(Item { key: *key, name: photo.file_name.clone(), place });
        }
    }
    st.ledger.prune(user, kind, |k| undone.contains(k));
    Ok(c)
}

/// What is needed to tell where a user's photos stand with one kind of work.
pub(crate) struct Lens<'a> {
    st: &'a State,
    user: &'a str,
    kind: Kind,
    lib: &'a Arc<Mutex<UserLib>>,
    blobs: PathBuf,
    /// The photos with a result (not for the previews: those are looked for on the disk).
    have: HashSet<Key>,
    /// The photos in the ledger for this work, and for the previews.
    blocked: HashMap<Key, Standing>,
    previews: HashMap<Key, Standing>,
    /// The user's devices do this work, and none has come lately.
    away: bool,
    /// Looking for photos to do, not counting: what the others wait for doesn't matter.
    working: bool,
}

impl<'a> Lens<'a> {
    pub(crate) fn new(st: &'a State, user: &'a str, kind: Kind, lib: &'a Arc<Mutex<UserLib>>) -> Result<Lens<'a>, String> {
        let have = match kind {
            Kind::Model(part) => st.vision.have(&st.data, user, part)?,
            Kind::Colors => st.vision.colors.have(&st.data, user)?,
            Kind::Previews | Kind::Video => HashSet::new(),
        };
        let previews = if kind == Kind::Previews { HashMap::new() } else { st.ledger.standings(user, Kind::Previews) };
        Ok(Lens {
            st,
            user,
            kind,
            lib,
            blobs: lock(lib).dir.join("blobs"),
            have,
            blocked: st.ledger.standings(user, kind),
            previews,
            away: st.vision.work.away(user, kind.key()),
            working: false,
        })
    }

    /// The photos as whoever does this work sees them: none waits for the user's device.
    pub(crate) fn for_worker(mut self) -> Lens<'a> {
        (self.away, self.working) = (false, true);
        self
    }

    pub(crate) fn place(&self, key: &Key, photo: &Photo) -> Place {
        let Some(hash) = photo.content_hash.as_deref() else { return Place::Waiting(Wait::Original) };
        if self.kind == Kind::Previews { self.previews_place(key, photo, hash) } else { self.model_place(key, hash) }
    }

    fn model_place(&self, key: &Key, hash: &str) -> Place {
        if self.have.contains(key) {
            return Place::Done;
        }
        let standing = self.blocked.get(key).copied();
        match standing {
            Some(Standing::Skipped) => return Place::Skipped,
            Some(Standing::Failed) => return Place::Failed { previews: false },
            _ => {}
        }
        let from = match self.kind {
            Kind::Model(Part::Text | Part::Faces | Part::Sensitive) => "smart",
            _ => "mini",
        };
        let Some(file) = api::blob_path(&self.blobs, from, hash).filter(|p| p.is_file()) else {
            return match self.previews.get(key) {
                _ if self.working => Place::Waiting(Wait::Preview),
                Some(Standing::Failed) => Place::Failed { previews: true },
                Some(Standing::Skipped) => Place::Skipped,
                Some(Standing::Later(_)) => Place::Waiting(Wait::Preview),
                _ if self.original(hash).is_some() => Place::Waiting(Wait::Preview),
                _ => Place::Waiting(Wait::Original),
            };
        };
        self.can_be_done(standing, file, self.away)
    }

    fn previews_place(&self, key: &Key, photo: &Photo, hash: &str) -> Place {
        if !crate::folders::previews_missing(&self.blobs, hash) {
            return Place::Done;
        }
        let standing = self.blocked.get(key).copied();
        match standing {
            Some(Standing::Skipped) => return Place::Skipped,
            Some(Standing::Failed) => return Place::Failed { previews: true },
            _ => {}
        }
        // (a clip's poster is always made here: a device is never sent gigabytes for it)
        let away = self.away && photo.kind != MediaKind::Video;
        match self.original(hash) {
            Some(file) => self.can_be_done(standing, file, away),
            None => Place::Waiting(Wait::Original),
        }
    }

    fn can_be_done(&self, standing: Option<Standing>, file: PathBuf, away: bool) -> Place {
        match standing {
            Some(Standing::Later(_)) => Place::Waiting(Wait::Retry),
            _ if away => Place::Waiting(Wait::Device),
            due => Place::Left { file, due: due.is_some() },
        }
    }

    /// Where this photo's original is: kept here, or in a library folder that is there.
    fn original(&self, hash: &str) -> Option<PathBuf> {
        original(self.lib, &self.blobs, hash)
    }

    /// Whether a device has this photo now.
    pub(crate) fn leased(&self, key: &Key) -> bool {
        self.st.vision.work.held(self.user, self.kind, key)
    }
}

/// Where a photo's original is: kept in the user's files (`blobs`), or in a library folder, unchanged since it was indexed.
/// (Unlike [`api::folder_original_path`] this asks for no scan: counting must not start work.)
pub(crate) fn original(lib: &Mutex<UserLib>, blobs: &Path, hash: &str) -> Option<PathBuf> {
    if let Some(kept) = api::blob_path(blobs, "original", hash).filter(|p| p.is_file()) {
        return Some(kept);
    }
    let found = lock(lib).index.originals(hash);
    found.into_iter().find(|(path, size, mtime)| crate::folders::unchanged(path, *size, *mtime)).map(|(path, _, _)| path)
}

/// `user`'s photos that wait for something, failed or are skipped, as last counted ([`LIST_MAX`] of each at most).
pub(crate) fn items(st: &State, user: &str, kind: Kind) -> Vec<Item> {
    if kind == Kind::Video {
        return st.video.items(st, user);
    }
    let Some(made) = survey(st, user).0 else { return Vec::new() };
    let items = made.kinds.get(&kind).map(|c| c.items.clone()).unwrap_or_default();
    let since = accounts::now().saturating_sub(made.at.elapsed().as_secs() + 1);
    brought_up_to_date(items, &st.ledger.entries(user, kind), kind, accounts::now(), since)
}

/// `items` as counted a while ago, with what the ledger (`filed`) says `now`: photos that failed or were skipped since the
/// count was made (`since`) are on, and those being tried again are off.
fn brought_up_to_date(mut items: Vec<Item>, filed: &[(Key, Entry)], kind: Kind, now: u64, since: u64) -> Vec<Item> {
    let place = |e: &Entry| match e.standing(now) {
        Standing::Skipped => Some(Place::Skipped),
        Standing::Failed => Some(Place::Failed { previews: kind == Kind::Previews }),
        Standing::Later(_) => Some(Place::Waiting(Wait::Retry)),
        Standing::Due => None,
    };
    // (previews that are there and couldn't be built again are no undone photos)
    let filed: HashMap<Key, &Entry> = filed.iter().filter(|(_, e)| !e.again).map(|(k, e)| (*k, e)).collect();
    items.retain(|i| match i.place {
        Place::Failed { previews } if previews != (kind == Kind::Previews) => true,
        Place::Failed { .. } | Place::Waiting(Wait::Retry) => filed.get(&i.key).and_then(|e| place(e)).as_ref() == Some(&i.place),
        Place::Skipped => filed.get(&i.key).is_none_or(|e| e.skipped) && (kind != Kind::Previews || filed.contains_key(&i.key)),
        _ => true,
    });
    let listed: HashSet<Key> = items.iter().map(|i| i.key).collect();
    let new = filed.into_iter().filter(|(k, e)| e.at >= since && !listed.contains(k));
    items.extend(new.filter_map(|(key, e)| Some(Item { key, name: e.name.clone(), place: place(e)? })));
    items
}

/// All of `user`'s photos in the places `wanted` picks, looked for now.
pub(crate) fn find(st: &State, user: &str, kind: Kind, wanted: &dyn Fn(&Place) -> bool) -> Vec<Item> {
    if kind == Kind::Video {
        return st.video.items(st, user).into_iter().filter(|i| wanted(&i.place)).collect();
    }
    let Ok(lib) = api::lib(st, user) else { return Vec::new() };
    let photos = crate::vision::hashed(&lock(&lib));
    let Ok(lens) = Lens::new(st, user, kind, &lib) else { return Vec::new() };
    let item = |(key, photo): (Key, Arc<Photo>)| Item { key, name: photo.file_name.clone(), place: lens.place(&key, &photo) };
    photos.into_iter().map(item).filter(|i| wanted(&i.place)).collect()
}

/// A photo to do now.
pub(crate) struct Ready {
    pub key: Key,
    pub photo: Arc<Photo>,
    pub file: PathBuf,
}

/// Up to `max` of `user`'s photos that `kind` can do now and no device has, those that failed before after the others; and
/// whether there are more. Found without counting the rest.
pub(crate) fn ready(st: &State, user: &str, kind: Kind, max: usize) -> Result<(Vec<Ready>, bool), String> {
    let lib = api::lib(st, user)?;
    let photos = crate::vision::hashed(&lock(&lib));
    if photos.is_empty() {
        return Ok((Vec::new(), false));
    }
    let lens = Lens::new(st, user, kind, &lib)?.for_worker();
    let (mut fresh, mut due) = (Vec::new(), Vec::new());
    for (key, photo) in photos {
        if fresh.len() > max {
            break;
        }
        if let Place::Left { file, due: again } = lens.place(&key, &photo)
            && !lens.leased(&key)
        {
            let to = if again { &mut due } else { &mut fresh };
            to.push(Ready { key, photo, file });
        }
    }
    fresh.extend(due);
    let more = fresh.len() > max;
    fresh.truncate(max);
    Ok((fresh, more))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_count_adds_up_whatever_finished_since() {
        let t = Tally { done: 10, left: 5, preview: 2, original: 3, device: 0, retry: 1, failed: 4, skipped: 1 };
        assert_eq!((t.total(), t.waiting(), t.coming(), t.doable()), (26, 6, 7, 18));
        let from = Moves { done: 100, failed: 7, later: 3 };
        assert_eq!(t.moved(from, from), t);
        let n = t.moved(from, Moves { done: 103, failed: 8, later: 4 });
        assert_eq!((n.done, n.left, n.failed, n.retry, n.total()), (13, 0, 5, 2, 26));
        // more than was left (photos that came since): never more than there are, and the ones without an original stay
        let n = t.moved(from, Moves { done: 1000, failed: 1000, later: 1000 });
        assert_eq!((n.done, n.left, n.original, n.total()), (18, 0, 3, 26));
        // (a counter that went back is no movement)
        assert_eq!(t.moved(from, Moves::default()), t);
    }

    #[test]
    fn every_place_is_counted_once() {
        let mut t = Tally::default();
        let places = [
            Place::Done,
            Place::Left { file: PathBuf::new(), due: true },
            Place::Waiting(Wait::Preview),
            Place::Waiting(Wait::Original),
            Place::Waiting(Wait::Device),
            Place::Waiting(Wait::Retry),
            Place::Failed { previews: true },
            Place::Skipped,
        ];
        for p in &places {
            t.add(p);
        }
        assert_eq!((t.total(), t.waiting()), (places.len(), 4));
        assert_eq!(t.plus(t).total(), 2 * places.len());
        let words: Vec<&str> = [Wait::Preview, Wait::Original, Wait::Device, Wait::Retry].into_iter().map(Wait::word).collect();
        assert_eq!(words, ["preview", "original", "device", "retry"]);
    }

    #[test]
    fn a_list_made_a_while_ago_follows_what_happened_since() {
        let key = |n: u8| Key([n; 16]);
        let item = |n: u8, place: Place| Item { key: key(n), name: format!("{n}.jpg"), place };
        let entry = |at: u64, retry_at: Option<u64>, skipped: bool| Entry { name: "x.jpg".into(), at, retry_at, skipped, ..Entry::default() };
        let failed = || Place::Failed { previews: false };
        let items = vec![
            item(1, failed()),                         // still so
            item(2, failed()),                         // tried again now
            item(3, failed()),                         // done since: no longer filed
            item(4, Place::Waiting(Wait::Retry)),      // had its last try since
            item(5, Place::Skipped),                   // taken up again
            item(6, Place::Waiting(Wait::Original)),   // nothing to do with the ledger
            item(7, Place::Failed { previews: true }), // the previews' failure, not this work's
            item(8, Place::Skipped),                   // skipped with its previews
        ];
        let filed = [
            (key(1), entry(50, None, false)),
            (key(2), entry(50, Some(0), false)),
            (key(4), entry(110, None, false)),
            (key(5), entry(50, Some(0), false)),
            (key(9), entry(110, Some(500), false)), // failed since
            (key(10), entry(110, None, true)),      // skipped since
            (key(11), entry(50, None, false)),      // filed before the count, which left it out (deleted)
            (key(12), Entry { again: true, ..entry(110, None, false) }),
        ];
        let mut now: Vec<(u8, Place)> =
            brought_up_to_date(items, &filed, Kind::Model(Part::Search), 120, 100).into_iter().map(|i| (i.key.0[0], i.place)).collect();
        now.sort_by_key(|(n, _)| *n);
        let wanted = [
            (1, failed()),
            (4, failed()),
            (6, Place::Waiting(Wait::Original)),
            (7, Place::Failed { previews: true }),
            (8, Place::Skipped),
            (9, Place::Waiting(Wait::Retry)),
            (10, Place::Skipped),
        ];
        assert_eq!(now, wanted);
    }
}
