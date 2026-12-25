//! Devices as processing units. A user can move the model work on their photos (search vectors, text,
//! faces, sensitive content) off this server onto a device with a better processor, a GPU and more
//! memory, without moving the photos: the device claims a few photos, fetches only their previews,
//! processes them in memory and sends the results back, then forgets them. The server keeps the results
//! exactly as it keeps its own ([`crate::vision`]); editing never moves, it stays on the device.
//!
//! ```text
//! POST /api/work/claim      {parts: {search|text|faces|sensitive: engine, previews: any}, max?} → {items: [{part, key, kind, photo}], refused: {part: why}, progress: {part: {done, total}}, ttl}
//! POST /api/work/release    {items: [{part, key, failed?, reason?}]}   photos the device is done with or gives back (failed: it can't do them, and why)
//! GET  /api/work/settings   {moved: [part], helperSeen: seconds | null}
//! PUT  /api/work/settings   {moved: [part]} | {add?: [part], remove?: [part]}   the parts this server leaves to the user's devices
//! ```
//!
//! `previews` is not a model: the device is given photos (`kind: original`) whose smart and mini previews are
//! missing, fetches each original (`GET /api/blobs/original/<hash>`), builds the previews itself and puts them
//! (`PUT /api/blobs/smart|mini/<hash>`); this server's own preview builders then leave a moved user's scanned
//! photos to it (a photo a device is showing is still built here, at once). A rebuild of previews that are there
//! (the admin's "Rebuild All") goes to the device too: those photos are offered like missing ones until a device
//! puts a new mini preview, and the claim's `progress` counts them as not done.
//!
//! The `progress` of each part asked for counts the photos that will be done (`total`) and those that are: when they are the
//! same, nothing is left for the device. A photo a device couldn't do is filed with its reason and offered again later, a
//! bounded number of times ([`crate::ledger`]).
//!
//! A claimed photo is the device's for [`TTL`] (so another device, or this server, doesn't repeat it);
//! the results go through the routes devices already use for them (`POST /api/index/embeddings`,
//! `/text`, `/faces`, `/sensitive`), which keep only photos in the user's library and refuse a damaged
//! or other-model upload whole. A part the user moved is skipped by this server's own worker for that
//! user: it waits for a device, and [`Work::helper_seen`] says when one last came. An admin can take it back
//! ([`Work::take_back`]): the photos the device has are this server's again at once.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lightcraft_vision::Key;
use serde_json::{Value, json};

use crate::State;
use crate::accounts;
use crate::api::{self, Resp, error};
use crate::http::Request;
use crate::ledger::Kind;
use crate::switch::Part;

/// How long a claimed photo is the device's.
pub const TTL: Duration = Duration::from_secs(10 * 60);
/// How long a user's devices may go without claiming photos before an admin's "Start now" takes their work back.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// Photos in one claim at most.
const MAX_CLAIM: usize = 64;
const DEFAULT_CLAIM: usize = 16;
/// The file in a user's folder.
const FILE: &str = "offload.json";
const PARTS: [Part; 4] = [Part::Search, Part::Text, Part::Faces, Part::Sensitive];
/// The work that isn't a model's: building previews.
pub const PREVIEWS: &str = "previews";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Photos with devices, when each user's devices last claimed, and where the users' settings are.
#[derive(Default)]
pub struct Work {
    data: Option<PathBuf>,
    /// Since when, and after how long without a word a user's devices count as away.
    began: Option<Instant>,
    patience: Option<Duration>,
    leases: Mutex<HashMap<(String, Kind, Key), Instant>>,
    /// Photos whose previews are there and are to be built again by a device ([`Work::want_rebuild`]).
    rebuilds: Mutex<HashSet<(String, Key)>>,
    /// Per user, how many of those a device has built since the rebuild began ([`Work::rebuilt`]).
    rebuilds_done: Mutex<HashMap<String, usize>>,
    /// When each user's devices last claimed photos, and last sent anything about them.
    seen: Mutex<HashMap<String, Instant>>,
    heard: Mutex<HashMap<String, Instant>>,
}

impl Work {
    /// `patience`: how long a user's devices may be quiet before their work waits for them (`None`: [`IDLE`]).
    pub fn new(data: &Path, patience: Option<Duration>) -> Work {
        Work { data: Some(data.to_path_buf()), began: Some(Instant::now()), patience, ..Work::default() }
    }

    /// Whether a device has `user`'s photo `key` for this work now.
    pub fn held(&self, user: &str, kind: Kind, key: &Key) -> bool {
        let mut leases = lock(&self.leases);
        let k = (user.to_string(), kind, *key);
        match leases.get(&k) {
            Some(at) if at.elapsed() < TTL => true,
            Some(_) => {
                leases.remove(&k);
                false
            }
            None => false,
        }
    }

    /// How many of `user`'s photos devices have for this work now.
    pub fn with_devices(&self, user: &str, kind: Kind) -> usize {
        lock(&self.leases).iter().filter(|((u, k, _), at)| u == user && *k == kind && at.elapsed() < TTL).count()
    }

    fn lease(&self, user: &str, kind: Kind, key: Key) {
        lock(&self.leases).insert((user.to_string(), kind, key), Instant::now());
    }

    fn release(&self, user: &str, kind: Kind, key: Key) {
        lock(&self.leases).remove(&(user.to_string(), kind, key));
    }

    /// A device of `user`'s sent something about its work.
    pub(crate) fn hear(&self, user: &str) {
        lock(&self.heard).insert(user.to_string(), Instant::now());
    }

    /// Whether `user` left this work to their devices and none has come lately: it waits for one.
    pub fn away(&self, user: &str, name: &str) -> bool {
        let quiet = lock(&self.heard).get(user).copied().or(self.began).map(|t| t.elapsed());
        quiet.is_none_or(|d| d > self.patience.unwrap_or(IDLE)) && self.moved_names(user).iter().any(|n| n == name)
    }

    fn file(&self, user: &str) -> Option<PathBuf> {
        self.data.as_deref().map(|d| accounts::user_dir(d, user).join(FILE))
    }

    /// What `user`'s file says: the work they left to their devices, and the parts an admin took back from them
    /// (missing or damaged file: none), each by name and in the same order every time.
    fn read(&self, user: &str) -> (Vec<String>, Vec<String>) {
        let v: Option<Value> = self.file(user).and_then(|f| std::fs::read(f).ok()).and_then(|b| serde_json::from_slice(&b).ok());
        let names = |key: &str| -> Vec<String> {
            let have: Vec<&str> =
                v.as_ref().and_then(|v| v[key].as_array()).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            PARTS.iter().map(|p| p.key()).chain([PREVIEWS]).filter(|n| have.contains(n)).map(String::from).collect()
        };
        (names("moved"), names("takenBack"))
    }

    /// The work `user` left to their devices, by name.
    pub(crate) fn moved_names(&self, user: &str) -> Vec<String> {
        self.read(user).0
    }

    /// The parts an admin took back from `user`'s devices: their devices are told (the claim's answer) and drop them,
    /// and keep their hands off until the person chooses the part again.
    pub fn taken_back(&self, user: &str) -> Vec<String> {
        self.read(user).1
    }

    /// The model work `user` left to their devices.
    pub fn moved_parts(&self, user: &str) -> Vec<Part> {
        let names = self.moved_names(user);
        PARTS.into_iter().filter(|p| names.iter().any(|n| n == p.key())).collect()
    }

    /// Whether `user` left `part` to their devices: this server's worker doesn't do it for them.
    pub fn moved(&self, user: &str, part: Part) -> bool {
        self.moved_parts(user).contains(&part)
    }

    /// Whether `user` left building previews to their devices.
    pub fn previews_moved(&self, user: &str) -> bool {
        self.moved_names(user).iter().any(|n| n == PREVIEWS)
    }

    /// Whether a device has `user`'s photo `key` to build previews of now.
    pub fn previews_leased(&self, user: &str, key: &Key) -> bool {
        self.held(user, Kind::Previews, key)
    }

    /// Have a device build `user`'s photo `key`'s previews again, though they are there (this server left them to it).
    pub fn want_rebuild(&self, user: &str, key: Key) {
        lock(&self.rebuilds).insert((user.to_string(), key));
    }

    /// Whether `user`'s photo `key` waits for a device to build its previews again.
    pub fn rebuild_wanted(&self, user: &str, key: &Key) -> bool {
        lock(&self.rebuilds).contains(&(user.to_string(), *key))
    }

    /// A device put a new preview of `user`'s photo `key`: it is rebuilt (and counted, when it was waiting for that).
    pub fn rebuilt(&self, user: &str, key: &Key) {
        if self.forget_rebuild(user, key) {
            *lock(&self.rebuilds_done).entry(user.to_string()).or_default() += 1;
        }
    }

    /// `user`'s photo `key` waits no more (a device couldn't build it: it keeps the previews it has). Whether it did.
    pub fn forget_rebuild(&self, user: &str, key: &Key) -> bool {
        lock(&self.rebuilds).remove(&(user.to_string(), *key))
    }

    /// The photos of `user`'s that wait for a device to build their previews again wait no more: which they were.
    pub fn take_rebuilds(&self, user: &str) -> Vec<Key> {
        let mut all = lock(&self.rebuilds);
        let mine: Vec<Key> = all.iter().filter(|(u, _)| u == user).map(|(_, k)| *k).collect();
        all.retain(|(u, _)| u != user);
        mine
    }

    /// How many of `user`'s photos a device has built again since the rebuild began.
    pub fn rebuilds_done(&self, user: &str) -> usize {
        lock(&self.rebuilds_done).get(user).copied().unwrap_or(0)
    }

    /// `user`'s rebuild is over: the next one counts from 0.
    pub fn rebuilds_over(&self, user: &str) {
        lock(&self.rebuilds_done).remove(user);
    }

    /// How many of `user`'s photos wait for a device to build their previews again.
    pub fn rebuilds_waiting(&self, user: &str) -> usize {
        lock(&self.rebuilds).iter().filter(|(u, _)| u == user).count()
    }

    #[cfg(test)]
    fn set_moved(&self, user: &str, names: &[String]) -> Result<(), String> {
        let taken = self.taken_back(user);
        self.write(user, names, &taken)
    }

    fn write(&self, user: &str, moved: &[String], taken: &[String]) -> Result<(), String> {
        let file = self.file(user).ok_or("this server has no data folder to keep the setting in")?;
        accounts::write_private_json(&file, &json!({"moved": moved, "takenBack": taken}))
    }

    /// Takes this work back from `user`'s devices: this server does it for them again, the photos a device has included, and
    /// their devices are told to stop claiming it (they leave it off until the person chooses it again).
    pub fn take_back(&self, user: &str, kind: Kind) -> Result<(), String> {
        let (mut moved, mut taken) = self.read(user);
        moved.retain(|n| n != kind.key());
        if !taken.iter().any(|n| n == kind.key()) {
            taken.push(kind.key().to_string());
        }
        self.write(user, &moved, &taken)?;
        lock(&self.leases).retain(|(u, k, _), _| u != user || *k != kind);
        Ok(())
    }

    /// `take_back` for each user whose devices have not claimed photos for [`IDLE`] (or since this server started) and
    /// who left `part` to them: who they are.
    pub fn take_back_idle(&self, users: &[String], part: Part) -> Vec<String> {
        let mut back = Vec::new();
        for user in users {
            let idle = self.helper_seen(user).is_none_or(|d| d > IDLE);
            if idle && self.moved(user, part) && self.take_back(user, Kind::Model(part)).is_ok() {
                back.push(user.clone());
            }
        }
        back
    }

    /// How long ago one of `user`'s devices last claimed photos.
    pub fn helper_seen(&self, user: &str) -> Option<Duration> {
        lock(&self.seen).get(user).map(Instant::elapsed)
    }
}

/// Why `user`'s devices may not process `part` for them, or `None` when they may.
fn refusal(st: &State, user: &str, part: Part, engine: &str) -> Option<String> {
    let v = &st.vision;
    let allowed = match part {
        Part::Search => v.switch.enabled(),
        Part::Text => v.switch.text_enabled(),
        Part::Sensitive => v.switch.sensitive_enabled(),
        Part::Faces => accounts::read_users(&st.data).is_ok_and(|f| f.users.get(user).is_some_and(|u| u.faces)),
    };
    if !allowed {
        return Some(format!("{} is off for this user on this server", part.key()));
    }
    // (an admin who paused a part, or limited it to hours, paused it for the devices that do it too)
    if !v.switch.may_run(part) {
        return Some(format!("{} is paused on this server", part.key()));
    }
    let ours = v.engine_of(part);
    (ours != engine).then(|| format!("this server keeps results of {ours}, not {engine}"))
}

/// The work a setting names: a model's part or `previews`, each once.
fn parts_of(v: &Value) -> Result<Vec<String>, String> {
    let list = v.as_array().ok_or("`moved` is a list of parts")?;
    let mut out: Vec<String> = Vec::new();
    for name in list {
        let n = name.as_str().filter(|n| *n == PREVIEWS || Part::from_key(n).is_some());
        let n = n.ok_or_else(|| format!("{name} is not work a device can take (search, text, faces, sensitive, previews)"))?;
        if !out.iter().any(|o| o == n) {
            out.push(n.to_string());
        }
    }
    Ok(out)
}

fn body_json(req: &mut Request) -> Result<Value, Resp> {
    let b = api::read_body(req, 64 << 10)?;
    serde_json::from_slice(&b).map_err(|e| error(400, format!("not JSON: {e}")))
}

/// `POST /api/work/claim`
pub(crate) fn claim(st: &State, req: &mut Request, user: &str) -> Resp {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(asked) = body["parts"].as_object() else { return error(400, "`parts` maps each part to the engine that will process it") };
    let max = body["max"].as_u64().map_or(DEFAULT_CLAIM, |n| usize::try_from(n).unwrap_or(MAX_CLAIM)).clamp(1, MAX_CLAIM);
    let wanted: Vec<(Part, &str)> = asked.iter().filter_map(|(k, e)| Some((Part::from_key(k)?, e.as_str()?))).collect();
    let previews = asked.contains_key(PREVIEWS);
    let per = max.div_ceil((wanted.len() + usize::from(previews)).max(1));
    let (mut items, mut refused, mut progress) = (Vec::new(), serde_json::Map::new(), serde_json::Map::new());
    let work = &st.vision.work;
    let taken = work.taken_back(user);
    if previews && taken.iter().any(|n| n == PREVIEWS) {
        refused.insert(PREVIEWS.into(), json!("this server took it back"));
    } else if previews && st.folders.is_paused() {
        refused.insert(PREVIEWS.into(), json!("previews is paused on this server"));
    } else if previews {
        match crate::vision::pending_previews(st, user, per) {
            Ok((list, covered)) => {
                if let Some((done, total)) = covered {
                    // (a photo waiting to be built again is not done, though it has previews)
                    let done = done.saturating_sub(work.rebuilds_waiting(user));
                    progress.insert(PREVIEWS.into(), json!({"done": done, "total": total}));
                }
                for p in list {
                    let Ok(photo) = serde_json::to_value(&*p.photo) else { continue };
                    work.lease(user, Kind::Previews, p.key);
                    items.push(json!({"part": PREVIEWS, "key": p.key.to_hex(), "kind": p.kind, "photo": photo}));
                }
            }
            Err(e) => {
                refused.insert(PREVIEWS.into(), json!(e));
            }
        }
    }
    for (part, engine) in wanted {
        if taken.iter().any(|n| n == part.key()) {
            refused.insert(part.key().into(), json!("this server took it back"));
            continue;
        }
        if let Some(why) = refusal(st, user, part, engine) {
            refused.insert(part.key().into(), json!(why));
            continue;
        }
        match crate::vision::pending(st, user, part, per) {
            Ok(list) => {
                if let Some(t) = crate::counts::tally(st, user, Kind::Model(part)) {
                    progress.insert(part.key().into(), json!({"done": t.done, "total": t.done + t.coming()}));
                }
                for p in list {
                    let Ok(photo) = serde_json::to_value(&*p.photo) else { continue };
                    work.lease(user, Kind::Model(part), p.key);
                    items.push(json!({"part": part.key(), "key": p.key.to_hex(), "kind": p.kind, "photo": photo}));
                }
            }
            Err(e) => {
                refused.insert(part.key().into(), json!(e));
            }
        }
    }
    lock(&work.seen).insert(user.to_string(), Instant::now());
    if work.moved_names(user).iter().any(|n| work.away(user, n)) {
        // (they are back: what waited for them is counted anew)
        st.ledger.touch(user);
    }
    work.hear(user);
    let taken: Vec<&String> = taken.iter().filter(|n| asked.contains_key(n.as_str())).collect();
    api::json(200, &json!({"items": items, "refused": refused, "progress": progress, "ttl": TTL.as_secs(), "takenBack": taken}))
}

/// The kind of work a device's item names.
fn work_of(name: &str) -> Option<Kind> {
    if name == PREVIEWS { Some(Kind::Previews) } else { Part::from_key(name).map(Kind::Model) }
}

/// The file names of some of `user`'s photos.
pub(crate) fn names_of(st: &State, user: &str, keys: &HashSet<Key>) -> HashMap<Key, String> {
    let Ok(lib) = api::lib(st, user) else { return HashMap::new() };
    let photos = crate::vision::hashed(&lib.lock().unwrap_or_else(PoisonError::into_inner));
    photos.into_iter().filter(|(k, _)| keys.contains(k)).map(|(k, p)| (k, p.file_name.clone())).collect()
}

/// `POST /api/work/release`
pub(crate) fn release(st: &State, req: &mut Request, user: &str) -> Resp {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(items) = body["items"].as_array() else { return error(400, "`items` is a list of {part, key}") };
    let work = &st.vision.work;
    work.hear(user);
    let mut released = 0;
    let failed: Vec<(Kind, Key, &str)> = {
        let mut failed = Vec::new();
        for it in items {
            let (Some(kind), Some(key)) = (it["part"].as_str().and_then(work_of), it["key"].as_str().and_then(Key::from_hex)) else { continue };
            work.release(user, kind, key);
            released += 1;
            if it["failed"].as_bool() == Some(true) {
                failed.push((kind, key, it["reason"].as_str().unwrap_or("a device couldn't do it")));
            }
        }
        failed
    };
    if !failed.is_empty() {
        let names = names_of(st, user, &failed.iter().map(|f| f.1).collect());
        for (kind, key, why) in failed {
            let name = names.get(&key).map_or("", String::as_str);
            // (it keeps the previews it has)
            if kind == Kind::Previews && work.forget_rebuild(user, &key) {
                st.ledger.failed_again(user, key, name, why);
            } else {
                st.ledger.failed(user, kind, key, name, why);
            }
        }
    }
    api::json(200, &json!({"released": released}))
}

/// `GET /api/work/settings`
pub(crate) fn settings(st: &State, user: &str) -> Resp {
    let w = &st.vision.work;
    let moved = w.moved_names(user);
    api::json(200, &json!({"moved": moved, "takenBack": w.taken_back(user), "helperSeen": w.helper_seen(user).map(|d| d.as_secs())}))
}

/// `PUT /api/work/settings`
pub(crate) fn set_settings(st: &State, req: &mut Request, user: &str) -> Resp {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let w = &st.vision.work;
    // (what the person chose on a device, not what a device does on its own when it starts: only a choice undoes an
    // admin's taking a part back)
    let chosen = body["chosen"].as_bool() == Some(true);
    let (moved, taken) = (w.moved_names(user), w.taken_back(user));
    // (a device adds and removes its own parts: another device's stay)
    let parts = if body.get("moved").is_some() {
        parts_of(&body["moved"]).map(|all| (all, true))
    } else {
        let (add, remove) = (parts_of(body.get("add").unwrap_or(&json!([]))), parts_of(body.get("remove").unwrap_or(&json!([]))));
        add.and_then(|add| remove.map(|remove| (add, remove))).map(|(add, remove)| {
            let mut now = moved.clone();
            now.retain(|p| !remove.contains(p));
            let add: Vec<String> = add.into_iter().filter(|p| (chosen || !taken.contains(p)) && !now.contains(p)).collect();
            now.extend(add);
            (now, chosen)
        })
    };
    let (parts, chosen) = match parts {
        Ok(p) => p,
        Err(e) => return error(400, e),
    };
    let taken: Vec<String> = taken.into_iter().filter(|t| !(chosen && parts.contains(t))).collect();
    if let Err(e) = w.write(user, &parts, &taken) {
        return error(500, e);
    }
    if parts != moved {
        // (work that changes hands is counted anew, and what came back to this server starts here at once)
        st.ledger.touch(user);
        if moved.iter().any(|m| m == PREVIEWS) && !parts.iter().any(|p| p == PREVIEWS) {
            st.folders.take_over(st, user);
        }
        st.vision.wake();
    }
    settings(st, user)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_lasts_until_released_and_moved_parts_are_remembered() {
        let dir = std::env::temp_dir().join(format!("lc-server-work-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let w = Work::new(&dir, Some(Duration::ZERO));
        let key = Key([7; 16]);
        let (text, search) = (Kind::Model(Part::Text), Kind::Model(Part::Search));
        assert!(!w.held("ann", text, &key));
        w.lease("ann", text, key);
        assert!(w.held("ann", text, &key) && !w.held("bob", text, &key) && !w.held("ann", Kind::Previews, &key));
        assert_eq!((w.with_devices("ann", text), w.with_devices("ann", search)), (1, 0));
        w.release("ann", text, key);
        assert!(!w.held("ann", text, &key));

        assert!(w.moved_parts("ann").is_empty(), "nothing moved until the user says so");
        w.set_moved("ann", &["sensitive".to_string(), "search".to_string()]).unwrap();
        assert_eq!(w.moved_parts("ann"), [Part::Search, Part::Sensitive]);
        assert!(w.moved("ann", Part::Search) && !w.moved("ann", Part::Text) && !w.moved("bob", Part::Search));
        assert!(!w.previews_moved("ann"));
        std::thread::sleep(Duration::from_millis(2));
        assert!(w.away("ann", "search") && !w.away("ann", "text"), "no device came: that work waits for one");
        assert!(!Work::new(&dir, None).away("ann", "search"), "right after a start they have time to come");
        w.lease("ann", search, key);
        w.take_back("ann", search).unwrap();
        assert_eq!(w.moved_parts("ann"), [Part::Sensitive], "only that part comes back");
        assert!(!w.held("ann", search, &key), "with the photos the device had");
        w.set_moved("ann", &["previews".to_string()]).unwrap();
        assert!(w.previews_moved("ann") && !w.previews_moved("bob") && w.moved_parts("ann").is_empty());
        w.take_back("ann", Kind::Previews).unwrap();
        assert!(!w.previews_moved("ann") && w.taken_back("ann").contains(&"previews".to_string()));
        w.set_moved("ann", &["sensitive".to_string(), "search".to_string()]).unwrap();
        std::fs::write(accounts::user_dir(&dir, "ann").join(FILE), b"{damaged").unwrap();
        assert!(w.moved_parts("ann").is_empty(), "a damaged file means nothing moved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_devices_rebuilt_previews_are_counted_until_the_rebuild_is_over() {
        let w = Work::default();
        let (a, b) = (Key([1; 16]), Key([2; 16]));
        w.want_rebuild("ann", a);
        w.want_rebuild("ann", b);
        w.rebuilt("ann", &a);
        w.rebuilt("ann", &a);
        assert!(w.forget_rebuild("ann", &b), "a device couldn't build it");
        assert_eq!((w.rebuilds_waiting("ann"), w.rebuilds_done("ann"), w.rebuilds_done("bob")), (0, 1, 0), "built once, the failure not");
        w.rebuilds_over("ann");
        assert_eq!(w.rebuilds_done("ann"), 0, "the next rebuild counts from 0");
        w.want_rebuild("ann", a);
        w.want_rebuild("bob", b);
        assert_eq!((w.take_rebuilds("ann"), w.rebuilds_waiting("ann"), w.rebuilds_waiting("bob")), (vec![a], 0, 1), "taken back");
    }

    #[test]
    fn the_parts_of_a_setting_are_checked() {
        assert_eq!(parts_of(&json!(["faces", "faces", "text", "previews"])).unwrap(), ["faces", "text", "previews"]);
        assert!(parts_of(&json!(["video"])).is_err() && parts_of(&json!("faces")).is_err());
    }
}
