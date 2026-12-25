//! What the server's work on photos is doing, in plain terms, and what an admin can do about it: the same for every kind of
//! work ([`Kind::SHOWN`]: previews, search, text, faces, sensitive, video).
//!
//! ```text
//! GET  /api/admin/work                          {previews, search, text, faces, sensitive, video: Work}   (also `work` in GET /api/admin/search)
//! GET  /api/admin/work/<kind>/<list>?offset=&limit=&user=   {total, offset, photos: [Photo]}   list: failed | waiting | skipped
//! POST /api/admin/work/<kind>/<action>          {user?, keys?, list?}   pause | resume | retry | skip | unskip | restart | here | first
//!
//! Work: {state, waitingFor, problem, retrySecs, on, paused, first, counting,
//!        total, done, left, waiting, failed, skipped,      (total is the sum of the others)
//!        doable, kept,                                     (what can be done here at all; previews that couldn't be built again)
//!        running, waits: {preview, original, device, retry}, devices,
//!        perMinute, etaSecs, lastSecs, now: [{user, name, photos, secs}], again: null | {done, total},
//!        actions: [action], users: [{name, the counts, devices, perMinute, lastSecs, moved, away, seenSecs, problem, again}]}
//! Photo: {user, key, name, path, why, reason, tries, at, retryAt}   why: failed | retry | preview | original | device | skipped
//! ```
//!
//! `failed` are the photos that aren't tried again by themselves, `waits.retry` the failures that are: the list `failed` has
//! both, and the previews that are there and couldn't be built again (`kept`, done all the same).
//!
//! `state` is one of:
//! - `off`: not installed, or an admin turned it off;
//! - `paused`;
//! - `working`: `running` photos now, here or with the users' devices;
//! - `waiting`, for `waitingFor`: `hours` (its daily window), `turn` (another kind of work goes first), `device` (a user's
//!   device took it over and hasn't come), `previews` (that are being built), `retry` (what failed is tried again later),
//!   `originals` (that no device has uploaded, or whose folder isn't there), `helper` or `nothing` (videos: no one can make
//!   the copies);
//! - `finished`, or `problems`: finished, with photos that couldn't be done;
//! - `stuck`: a photo takes far too long, the model doesn't work (`problem`), or nothing has moved for a long time.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use lightcraft_vision::Key;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::State;
use crate::accounts;
use crate::api::query;
use crate::counts::{self, Item, Place, Tally, Wait};
use crate::ledger::{Entry, Kind, Running, Standing};
use crate::switch::Part;

/// A photo worked on for longer than this looks stuck.
const HUNG: Duration = Duration::from_secs(10 * 60);
/// So does work that could go on and hasn't for this long.
const QUIET: Duration = Duration::from_secs(45 * 60);
/// Photos in one page of a list, unless asked otherwise, and at most.
const PAGE: usize = 50;
const PAGE_MAX: usize = 500;
/// Work that finished something this lately is going on, whatever it is doing at this very moment.
const LATELY: Duration = Duration::from_secs(90);

/// An error to answer with: a status and what is wrong.
pub(crate) type Refused = (u16, String);

/// What the state of a kind of work is told from.
#[derive(Clone, Debug, Default)]
struct Facts {
    on: bool,
    paused: bool,
    /// Its daily window is open (or it has none).
    in_hours: bool,
    /// Its model doesn't work.
    broken: bool,
    /// A photo has been worked on for too long.
    hung: bool,
    /// Nothing has moved for a long time, though something could.
    quiet: bool,
    /// Photos being worked on here, and photos devices have.
    running: usize,
    devices: usize,
    /// It finished a photo a moment ago.
    lately: bool,
    /// Previews being built again.
    again: usize,
    /// Previews that are there and couldn't be built again.
    kept: usize,
    /// Who could make lighter videos, when no one does: `helper` or `nothing`.
    no_one: Option<&'static str>,
    tally: Tally,
}

/// The state of a kind of work, in a word, and what it waits for.
fn state(f: &Facts) -> (&'static str, Option<&'static str>) {
    let t = &f.tally;
    let to_do = t.left > 0 || f.again > 0;
    if !f.on {
        ("off", None)
    } else if f.paused {
        ("paused", None)
    } else if f.hung || (f.broken && to_do) {
        ("stuck", None)
    } else if f.running > 0 || f.devices > 0 {
        ("working", None)
    } else if to_do && !f.in_hours {
        ("waiting", Some("hours"))
    } else if to_do && f.lately {
        ("working", None)
    } else if to_do && f.quiet {
        ("stuck", None)
    } else if to_do {
        ("waiting", Some("turn"))
    } else if t.device > 0 {
        ("waiting", Some(f.no_one.unwrap_or("device")))
    } else if t.preview > 0 {
        ("waiting", Some("previews"))
    } else if t.retry > 0 {
        ("waiting", Some("retry"))
    } else if t.original > 0 {
        ("waiting", Some("originals"))
    } else if t.failed + f.kept > 0 {
        ("problems", None)
    } else {
        ("finished", None)
    }
}

/// The counts, as every place shows them.
fn counts_json(t: &Tally) -> Value {
    json!({
        "total": t.total(), "doable": t.doable(), "done": t.done, "left": t.left, "waiting": t.waiting(), "failed": t.failed, "skipped": t.skipped,
        "waits": {"preview": t.preview, "original": t.original, "device": t.device, "retry": t.retry},
    })
}

fn merged(mut a: Value, b: Value) -> Value {
    if let (Some(a), Value::Object(b)) = (a.as_object_mut(), b) {
        a.extend(b);
    }
    a
}

fn names(st: &State) -> Vec<String> {
    accounts::read_users(&st.data).map(|f| f.users.into_keys().collect()).unwrap_or_default()
}

/// Whether `kind` is on for `user`.
fn on(st: &State, user: &str, kind: Kind) -> bool {
    match kind {
        Kind::Model(part) => crate::vision::on(st, user, part),
        Kind::Video => st.video.settings().enabled,
        Kind::Previews | Kind::Colors => true,
    }
}

fn paused(st: &State, kind: Kind) -> bool {
    match kind {
        Kind::Model(part) => st.vision.switch.paused(part),
        Kind::Video => st.video.paused(),
        Kind::Previews => st.folders.is_paused(),
        Kind::Colors => false,
    }
}

/// Photos a minute, the seconds left at that pace, and the seconds since the last one, for `user` or everyone.
fn pace(st: &State, kind: Kind, user: Option<&str>, left: usize) -> (Option<f64>, Option<u64>, Option<u64>) {
    let p = match kind {
        Kind::Model(part) => st.vision.switch.pace(part),
        Kind::Previews => &st.folders.pace,
        Kind::Video if user.is_none() => return st.video.pace(left),
        Kind::Video | Kind::Colors => return (None, None, None),
    };
    let per_minute = p.per_minute(user);
    let eta = per_minute.filter(|_| left > 0).map(|pm| (left as f64 / pm.max(1e-6) * 60.0).round().clamp(1.0, 3e9) as u64);
    (per_minute, eta, p.last(user).map(|d| d.as_secs()))
}

/// `GET /api/admin/work`: every kind.
pub(crate) fn all(st: &State) -> Value {
    Value::Object(Kind::SHOWN.into_iter().map(|k| (k.key().to_string(), one(st, k))).collect())
}

/// One user's part in a kind of work.
struct Share {
    tally: Tally,
    again: Option<(usize, usize)>,
    kept: usize,
    moved: bool,
    counted: bool,
    json: Value,
}

fn share(st: &State, kind: Kind, user: &str) -> Share {
    let known = counts::tally(st, user, kind);
    let t = known.unwrap_or_default();
    let again = (kind == Kind::Previews).then(|| st.folders.again(st, user)).flatten();
    let kept = if kind == Kind::Previews { st.ledger.entries(user, kind).iter().filter(|(_, e)| e.again && !e.skipped).count() } else { 0 };
    let work = &st.vision.work;
    let moved = kind != Kind::Video && work.moved_names(user).iter().any(|n| n == kind.key());
    let left = again.map_or(t.left, |(done, total)| total.saturating_sub(done));
    let (per_minute, eta, last) = pace(st, kind, Some(user), left);
    let problem = match kind {
        Kind::Model(part) => crate::vision::problem(st, part, user),
        _ => None,
    };
    let json = merged(
        counts_json(&t),
        json!({
            "name": user, "kept": kept,
            "counting": known.is_none(),
            "running": st.ledger.running(kind).iter().filter(|r| r.user == user).map(|r| r.photos).sum::<usize>(),
            "devices": work.with_devices(user, kind),
            "perMinute": per_minute, "etaSecs": eta, "lastSecs": last,
            // (the user's own devices do it for them: whether they are quiet, and when one last came)
            "moved": moved,
            "away": work.away(user, kind.key()),
            "seenSecs": moved.then(|| work.helper_seen(user).map(|d| d.as_secs())).flatten(),
            "problem": problem,
            "again": again.map(|(done, total)| json!({"done": done, "total": total})),
        }),
    );
    Share { tally: t, again, kept, moved, counted: known.is_some(), json }
}

/// One kind of work.
pub(crate) fn one(st: &State, kind: Kind) -> Value {
    let shares: Vec<Share> = names(st).iter().filter(|u| on(st, u, kind)).map(|u| share(st, kind, u)).collect();
    let tally = shares.iter().fold(Tally::default(), |t, s| t.plus(s.tally));
    let again = shares.iter().filter_map(|s| s.again).fold(None, |all: Option<(usize, usize)>, (d, n)| {
        let (done, total) = all.unwrap_or((0, 0));
        Some((done.saturating_add(d), total.saturating_add(n)))
    });
    let running = st.ledger.running(kind);
    let left = again.map_or(tally.left, |(done, total)| total.saturating_sub(done));
    let (per_minute, eta, last) = pace(st, kind, None, left);
    let part = match kind {
        Kind::Model(part) => Some(part),
        _ => None,
    };
    let broken = part.and_then(|p| st.vision.broken(p));
    let quiet_for = last.map_or(st.began.elapsed(), Duration::from_secs).min(st.began.elapsed());
    let facts = Facts {
        on: !shares.is_empty(),
        paused: paused(st, kind),
        in_hours: part.is_none_or(|p| st.vision.switch.may_run(p)),
        broken: broken.is_some(),
        // (one video takes as long as it takes: its own progress shows whether it moves)
        hung: kind != Kind::Video && running.first().is_some_and(|r| r.since.elapsed() > HUNG),
        quiet: quiet_for > QUIET && !others_busy(st, kind),
        running: running.iter().map(|r| r.photos).sum(),
        devices: shares.iter().filter_map(|s| s.json["devices"].as_u64()).fold(0, |n, d| n.saturating_add(usize::try_from(d).unwrap_or(0))),
        lately: last.is_some_and(|s| s < LATELY.as_secs()),
        again: again.map_or(0, |(done, total)| total.saturating_sub(done)),
        kept: shares.iter().map(|s| s.kept).sum(),
        no_one: (kind == Kind::Video).then(|| if st.video.settings().helper { "helper" } else { "nothing" }),
        tally,
    };
    let (state, waiting_for) = state(&facts);
    let problem = broken.as_ref().map(|b| b.0.clone()).or_else(|| hung_line(&running, facts.hung)).or_else(|| {
        // (a user's own problem: their results can't be written)
        shares.iter().find_map(|s| s.json["problem"].as_str().map(str::to_string)).filter(|_| facts.on && tally.left > 0)
    });
    merged(
        counts_json(&tally),
        json!({
            "state": state, "waitingFor": waiting_for,
            "problem": problem, "retrySecs": broken.map(|b| b.1),
            "on": facts.on, "paused": facts.paused, "kept": facts.kept,
            "first": part.is_some_and(|p| st.vision.switch.first() == Some(p)),
            "counting": shares.iter().any(|s| !s.counted),
            "running": facts.running, "devices": facts.devices,
            "perMinute": per_minute, "etaSecs": eta.filter(|_| state == "working"), "lastSecs": last,
            "now": now_json(st, kind, &running),
            "again": again.map(|(done, total)| json!({"done": done, "total": total})),
            "actions": actions(st, kind, &facts, shares.iter().any(|s| s.moved)),
            "users": shares.into_iter().map(|s| s.json).collect::<Vec<_>>(),
        }),
    )
}

/// Whether the thread that does `kind` is on another kind now (then `kind` waits for its turn).
fn others_busy(st: &State, kind: Kind) -> bool {
    let models = [Part::Search, Part::Text, Part::Faces, Part::Sensitive].map(Kind::Model);
    matches!(kind, Kind::Model(_)) && models.into_iter().filter(|k| *k != kind).any(|k| !st.ledger.running(k).is_empty())
}

fn hung_line(running: &[Running], hung: bool) -> Option<String> {
    let r = running.first().filter(|_| hung)?;
    Some(format!("{} has taken {} minutes so far", r.name, r.since.elapsed().as_secs() / 60))
}

/// The photos being worked on now, a few of them.
fn now_json(st: &State, kind: Kind, running: &[Running]) -> Vec<Value> {
    let film = (kind == Kind::Video).then(|| st.video.encoding()).flatten();
    let line = |r: &Running| {
        let (done, total) = (film.map(|f| f.0), film.map(|f| f.1));
        json!({"user": r.user, "name": r.name, "photos": r.photos, "secs": r.since.elapsed().as_secs(), "done": done, "total": total})
    };
    running.iter().take(8).map(line).collect()
}

/// What an admin can do about `kind` now.
fn actions(st: &State, kind: Kind, f: &Facts, moved: bool) -> Vec<&'static str> {
    let t = &f.tally;
    let mut out = Vec::new();
    if !f.on {
        return out;
    }
    out.push(if f.paused { "resume" } else { "pause" });
    if let Kind::Model(part) = kind
        && !f.paused
        && t.left + t.device > 0
        && st.vision.switch.first() != Some(part)
    {
        out.push("first");
    }
    if t.failed + t.retry + f.kept > 0 {
        out.push("retry");
    }
    if t.failed + t.retry + t.original + f.kept > 0 {
        out.push("skip");
    }
    if t.skipped > 0 {
        out.push("unskip");
    }
    if t.done + t.failed > 0 {
        out.push("restart");
    }
    let helper = kind == Kind::Video && st.video.settings().helper && !st.video.encodes_here();
    if moved || helper {
        out.push("here");
    }
    out
}

// ---- the lists -----------------------------------------------------------------------------------------------------

/// The lists of photos an admin can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum List {
    /// The photos that couldn't be done, those that are tried again too.
    Failed,
    /// The photos that wait for something.
    Waiting,
    Skipped,
}

impl List {
    fn from_key(k: &str) -> Option<List> {
        match k {
            "failed" => Some(List::Failed),
            "waiting" => Some(List::Waiting),
            "skipped" => Some(List::Skipped),
            _ => None,
        }
    }

    fn has(self, place: &Place) -> bool {
        match place {
            Place::Failed { .. } | Place::Waiting(Wait::Retry) => self == List::Failed,
            Place::Waiting(_) => self == List::Waiting,
            Place::Skipped => self == List::Skipped,
            Place::Done | Place::Left { .. } => false,
        }
    }
}

/// `user`'s photos on a list, the latest failures first.
fn listed(st: &State, kind: Kind, list: List, user: &str) -> Vec<(Key, String, Value)> {
    let filed: HashMap<Key, Entry> = st.ledger.entries(user, kind).into_iter().collect();
    let mut out: Vec<(u64, Key, String, Value)> = Vec::new();
    let mut add = |key: Key, name: String, why: &str, e: Option<&Entry>, reason: Option<String>| {
        let v = json!({
            "user": user, "key": key.to_hex(), "name": name, "why": why, "reason": reason,
            "tries": e.map_or(0, |e| e.tries), "at": e.map(|e| e.at).filter(|at| *at > 0), "retryAt": e.and_then(|e| e.retry_at),
        });
        out.push((e.map_or(0, |e| e.at), key, name, v));
    };
    for Item { key, name, place } in counts::items(st, user, kind).into_iter().filter(|i| list.has(&i.place)) {
        let own = filed.get(&key);
        let reason_of = |e: Option<&Entry>| e.map(|e| e.reason.clone()).filter(|r| !r.is_empty());
        match place {
            Place::Failed { previews: true } if kind != Kind::Previews => {
                let e = st.ledger.entry(user, Kind::Previews, &key);
                let why = reason_of(e.as_ref()).unwrap_or_else(|| "it couldn't be built".into());
                add(key, name, "failed", e.as_ref(), Some(format!("it has no preview: {why}")));
            }
            Place::Failed { .. } => add(key, name, "failed", own, reason_of(own)),
            Place::Skipped => add(key, name, "skipped", own, reason_of(own)),
            Place::Waiting(w) => add(key, name, w.word(), own, reason_of(own)),
            Place::Done | Place::Left { .. } => {}
        }
    }
    // (previews that are there and couldn't be built again)
    if kind == Kind::Previews && list == List::Failed {
        let now = accounts::now();
        for (key, e) in filed.iter().filter(|(_, e)| e.again && !e.skipped) {
            let why = if e.standing(now) == Standing::Failed { "failed" } else { "retry" };
            add(*key, e.name.clone(), why, Some(e), Some(format!("{} (it keeps the previews it has)", e.reason)));
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)).then_with(|| a.1.cmp(&b.1)));
    out.into_iter().map(|(_, key, name, v)| (key, name, v)).collect()
}

/// `GET /api/admin/work/<kind>/<list>?offset=&limit=&user=`
pub(crate) fn list(st: &State, kind: &str, name: &str, q: &str) -> Result<Value, Refused> {
    let kind = kind_of(kind)?;
    let list = List::from_key(name).ok_or((404, "the lists are failed, waiting and skipped".to_string()))?;
    let number = |key: &str| query(q, key).and_then(|n| n.parse::<usize>().ok());
    let (offset, limit) = (number("offset").unwrap_or(0), number("limit").unwrap_or(PAGE).clamp(1, PAGE_MAX));
    let only = query(q, "user").map(crate::vision::percent_decode);
    let mut photos = Vec::new();
    for user in names(st).iter().filter(|u| only.as_ref().is_none_or(|o| o == *u) && on(st, u, kind)) {
        photos.extend(listed(st, kind, list, user).into_iter().map(|(key, _, v)| (user.clone(), key, v)));
    }
    let total = photos.len();
    let mut page: Vec<(String, Key, Value)> = photos.into_iter().skip(offset).take(limit).collect();
    add_paths(st, &mut page);
    Ok(json!({"total": total, "offset": offset, "photos": page.into_iter().map(|p| p.2).collect::<Vec<_>>()}))
}

/// Says where each photo of a page is in its library folder, when it is in one.
fn add_paths(st: &State, page: &mut [(String, Key, Value)]) {
    let users: BTreeSet<String> = page.iter().map(|p| p.0.clone()).collect();
    for user in users {
        let Ok(lib) = crate::api::lib(st, &user) else { continue };
        let wanted: HashSet<Key> = page.iter().filter(|p| p.0 == user).map(|p| p.1).collect();
        let photos = crate::vision::hashed(&lib.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        let paths: HashMap<Key, String> =
            photos.into_iter().filter(|(k, _)| wanted.contains(k)).filter_map(|(k, p)| Some((k, p.server_path.clone()?))).collect();
        for (_, key, v) in page.iter_mut().filter(|p| p.0 == user) {
            v["path"] = json!(paths.get(key));
        }
    }
}

fn kind_of(k: &str) -> Result<Kind, Refused> {
    Kind::SHOWN
        .into_iter()
        .find(|x| x.key() == k)
        .ok_or_else(|| (404, "the kinds of work are previews, search, text, faces, sensitive and video".to_string()))
}

// ---- the controls --------------------------------------------------------------------------------------------------

/// What an action is about: one user's photos, or (`keys`) some of them; `list`: the photos on this list (`skip` only).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Ask {
    user: Option<String>,
    keys: Option<Vec<String>>,
    list: Option<String>,
}

/// `POST /api/admin/work/<kind>/<action>`. What was done, in words for the log.
pub(crate) fn act(st: &State, kind: &str, action: &str, ask: &Ask) -> Result<String, Refused> {
    let kind = kind_of(kind)?;
    let everyone = names(st);
    if let Some(u) = ask.user.as_ref().filter(|u| !everyone.contains(u)) {
        return Err((404, format!("no user `{u}`")));
    }
    let keys: Option<Vec<Key>> = match &ask.keys {
        None => None,
        Some(all) => Some(all.iter().map(|k| Key::from_hex(k)).collect::<Option<_>>().ok_or((400, "`keys` are content hashes".to_string()))?),
    };
    if keys.is_some() && !matches!(action, "retry" | "skip" | "unskip") {
        return Err((400, format!("{action} is for all of the photos: leave `keys` out")));
    }
    let users: Vec<String> = match &ask.user {
        Some(u) => vec![u.clone()],
        None => everyone.into_iter().filter(|u| on(st, u, kind)).collect(),
    };
    let only = keys.as_deref();
    let failed = |e: String| (500, e);
    let n = match action {
        "pause" | "resume" => {
            pause(st, kind, action == "pause").map_err(failed)?;
            0
        }
        "first" => first(st, kind, &users)?,
        "retry" => users.iter().map(|u| retry(st, kind, u, only)).sum(),
        "skip" => {
            let list = ask.list.as_deref().unwrap_or("failed");
            let list = List::from_key(list).filter(|l| *l != List::Skipped).ok_or((400, "`list` is failed or waiting".to_string()))?;
            users.iter().map(|u| skip(st, kind, u, only, list)).sum()
        }
        "unskip" => users.iter().map(|u| st.ledger.unskip(u, kind, only)).sum(),
        "restart" => {
            users.iter().try_for_each(|u| restart(st, kind, u)).map_err(failed)?;
            users.len()
        }
        "here" => here(st, kind, &users)?,
        _ => return Err((404, "the actions are pause, resume, first, retry, skip, unskip, restart and here".to_string())),
    };
    wake(st, kind);
    Ok(format!("{action} {}{}: {n}", kind.key(), ask.user.as_ref().map(|u| format!(" ({u})")).unwrap_or_default()))
}

/// Have the threads that do `kind` look for what there is to do now.
fn wake(st: &State, kind: Kind) {
    match kind {
        Kind::Video => {
            names(st).iter().for_each(|u| st.video.look_again(u));
        }
        Kind::Previews => {
            st.folders.wake_scanner();
            st.vision.wake();
        }
        Kind::Model(_) | Kind::Colors => st.vision.wake(),
    }
}

/// Pause `kind`, or let it go on; kept across a restart.
pub(crate) fn pause(st: &State, kind: Kind, paused: bool) -> Result<(), String> {
    st.vision.switch.pause_work(kind.key(), paused)?;
    match kind {
        Kind::Previews => st.folders.pause(paused),
        Kind::Video => st.video.pause(paused),
        Kind::Model(part) if !paused => st.vision.mended(part),
        Kind::Model(_) | Kind::Colors => {}
    }
    Ok(())
}

fn first(st: &State, kind: Kind, users: &[String]) -> Result<usize, Refused> {
    let Kind::Model(part) = kind else { return Err((400, "only the work a model does takes turns".into())) };
    // (users whose devices do this part but haven't come for a while: the server does theirs now, and their devices are told
    // at their next claim)
    let back = st.vision.work.take_back_idle(users, part);
    back.iter().for_each(|u| st.ledger.touch(u));
    st.vision.mended(part);
    st.vision.switch.set_first(Some(part));
    st.vision.wake();
    Ok(back.len())
}

/// The photos of `user`'s on `list`, or those of them `only` names.
fn chosen(st: &State, kind: Kind, user: &str, only: Option<&[Key]>, list: impl Fn(&Place) -> bool) -> Vec<Item> {
    let only: Option<HashSet<&Key>> = only.map(|o| o.iter().collect());
    let all = counts::find(st, user, kind, &list);
    all.into_iter().filter(|i| only.as_ref().is_none_or(|o| o.contains(&i.key))).collect()
}

fn retry(st: &State, kind: Kind, user: &str, only: Option<&[Key]>) -> usize {
    if let Kind::Model(part) = kind {
        st.vision.mended(part);
        // (a photo without a preview is tried by building that again)
        let bare: Vec<Key> = chosen(st, kind, user, only, |p| *p == Place::Failed { previews: true }).into_iter().map(|i| i.key).collect();
        let n = if bare.is_empty() { 0 } else { st.ledger.retry(user, Kind::Previews, Some(&bare)) };
        if n > 0 {
            st.folders.wake_scanner();
        }
        return n + st.ledger.retry(user, kind, only);
    }
    if kind == Kind::Video { st.video.retry(st, user, only) } else { st.ledger.retry(user, kind, only) }
}

fn skip(st: &State, kind: Kind, user: &str, only: Option<&[Key]>, list: List) -> usize {
    // (photos named are skipped wherever they are, unless they are done; of the waiting ones only those no work here can
    // help: the others are about to be done)
    let wanted = |p: &Place| match p {
        Place::Done | Place::Skipped => false,
        _ if only.is_some() => true,
        Place::Waiting(Wait::Original) => list == List::Waiting,
        Place::Waiting(Wait::Retry) | Place::Failed { .. } => list == List::Failed,
        Place::Waiting(_) | Place::Left { .. } => false,
    };
    let mut photos: Vec<(Key, String)> = chosen(st, kind, user, only, wanted).into_iter().map(|i| (i.key, i.name)).collect();
    if kind == Kind::Previews && list == List::Failed {
        // (previews that couldn't be built again: they are there)
        let again = st.ledger.entries(user, kind).into_iter().filter(|(k, e)| e.again && !e.skipped && only.is_none_or(|o| o.contains(k)));
        photos.extend(again.map(|(k, e)| (k, e.name)));
    }
    st.ledger.skip(user, kind, &photos)
}

/// Do all of `user`'s photos again.
fn restart(st: &State, kind: Kind, user: &str) -> Result<(), String> {
    match kind {
        Kind::Model(part) => st.vision.reset_results(&st.data, &st.ledger, user, part).map(drop),
        Kind::Colors => st.vision.colors.reset(&st.data, &st.ledger, user).map(drop),
        Kind::Previews => {
            st.folders.rebuild_all(st, user);
            Ok(())
        }
        Kind::Video => {
            st.video.start_over(st, user);
            Ok(())
        }
    }
}

/// Take `kind` back from the devices that do it for `users`. How many users it was.
pub(crate) fn here(st: &State, kind: Kind, users: &[String]) -> Result<usize, Refused> {
    if kind == Kind::Video {
        return st.video.take_back(st).map(|()| 1).map_err(|e| (409, e));
    }
    let work = &st.vision.work;
    let moved: Vec<&String> = users.iter().filter(|u| work.moved_names(u).iter().any(|n| n == kind.key())).collect();
    for user in &moved {
        work.take_back(user, kind).map_err(|e| (500, e))?;
        if kind == Kind::Previews {
            st.folders.take_over(st, user);
        }
        st.ledger.touch(user);
    }
    Ok(moved.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(t: Tally) -> Facts {
        Facts { on: true, in_hours: true, tally: t, ..Facts::default() }
    }

    #[test]
    fn the_state_is_told_from_the_counts_and_what_goes_on() {
        let some = Tally { done: 10, left: 5, ..Tally::default() };
        assert_eq!(state(&Facts { on: false, ..facts(some) }).0, "off");
        assert_eq!(state(&Facts { paused: true, running: 1, ..facts(some) }).0, "paused");
        assert_eq!(state(&Facts { running: 1, ..facts(some) }).0, "working");
        assert_eq!(state(&Facts { devices: 3, ..facts(some) }).0, "working", "a device has them");
        assert_eq!(state(&Facts { lately: true, ..facts(some) }).0, "working", "between two photos");
        assert_eq!(state(&Facts { in_hours: false, ..facts(some) }), ("waiting", Some("hours")));
        assert_eq!(state(&facts(some)), ("waiting", Some("turn")));
        assert_eq!(state(&Facts { quiet: true, ..facts(some) }).0, "stuck", "it could go on and doesn't");
        assert_eq!(state(&Facts { hung: true, running: 1, ..facts(some) }).0, "stuck", "one photo takes for ever");
        assert_eq!(state(&Facts { broken: true, ..facts(some) }).0, "stuck", "the model doesn't work");

        // nothing left that can be done now: never "working", never "stuck"
        let done = Tally { done: 10, ..Tally::default() };
        let quiet = |t: Tally| state(&Facts { quiet: true, lately: true, broken: true, ..facts(t) });
        assert_eq!(quiet(done), ("finished", None));
        assert_eq!(quiet(Tally { failed: 2, ..done }), ("problems", None));
        assert_eq!(state(&Facts { kept: 1, ..facts(done) }), ("problems", None), "previews that couldn't be built again");
        assert_eq!(quiet(Tally { failed: 2, original: 3, ..done }), ("waiting", Some("originals")));
        assert_eq!(quiet(Tally { retry: 2, original: 3, ..done }), ("waiting", Some("retry")));
        assert_eq!(quiet(Tally { preview: 1, retry: 2, original: 3, ..done }), ("waiting", Some("previews")));
        assert_eq!(quiet(Tally { device: 1, preview: 1, ..done }), ("waiting", Some("device")));
        assert_eq!(state(&Facts { no_one: Some("helper"), ..facts(Tally { device: 1, ..done }) }), ("waiting", Some("helper")));
        assert_eq!(quiet(Tally { skipped: 4, ..done }), ("finished", None), "what was skipped is no problem");
        // previews that are all there and are being built again
        assert_eq!(state(&Facts { again: 7, ..facts(done) }), ("waiting", Some("turn")));
    }

    #[test]
    fn a_photo_is_on_one_list_at_most() {
        let places = [
            Place::Done,
            Place::Waiting(Wait::Preview),
            Place::Waiting(Wait::Original),
            Place::Waiting(Wait::Device),
            Place::Waiting(Wait::Retry),
            Place::Failed { previews: false },
            Place::Skipped,
        ];
        let lists = [List::Failed, List::Waiting, List::Skipped];
        let on: Vec<usize> = places.iter().map(|p| lists.iter().filter(|l| l.has(p)).count()).collect();
        assert_eq!(on, [0, 1, 1, 1, 1, 1, 1]);
        assert!(List::Failed.has(&Place::Waiting(Wait::Retry)), "what is tried again is listed with what failed");
        assert!(List::from_key("done").is_none());
    }
}
