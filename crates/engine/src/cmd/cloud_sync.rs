//! Self-hosted sync (`sync.*`, see [`crate::cloud_sync`] and `docs/sync.md`): sign in to a LightCraft
//! server, sync now, pause, status; Make Available Offline for albums and photos; keep originals
//! on this device.

use lightcraft_catalog::{AlbumId, PhotoId};
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, bool_or, cmd, str_param};
use crate::cloud_sync::{OfflineScope, QueueKind, Resolution};
use crate::{EngineError, LibrarySource, Result, Session};

/// The library was signed in to a server once (signed in now or not).
fn synced(s: &Session) -> std::result::Result<(), String> {
    match s.sync_state() {
        Some(st) if !st.config.library.is_empty() || st.signed_in() => Ok(()),
        _ => Err("this library isn't synced (Settings → Sync)".into()),
    }
}

/// Signed in to a server whose library this one can't just be: the choice is waiting.
fn conflict_pending(s: &Session) -> std::result::Result<(), String> {
    if s.sync_conflict().is_some() {
        Ok(())
    } else {
        Err("no sync choice is waiting (it comes after signing in to a server that has a library already)".into())
    }
}

fn signed_in(s: &Session) -> std::result::Result<(), String> {
    synced(s)?;
    if s.sync_state().is_some_and(|st| st.signed_in()) { Ok(()) } else { Err("not signed in to the sync server".into()) }
}

/// Signing out waits for what is left to be sent: it can be cancelled.
fn leaving(s: &Session) -> std::result::Result<(), String> {
    if s.sync_leaving() { Ok(()) } else { Err("this library isn't signing out".into()) }
}

/// Synced, and not on its way out (a pause would stop the sending that signing out waits for).
fn pausable(s: &Session) -> std::result::Result<(), String> {
    synced(s)?;
    if s.sync_leaving() { Err("this library is signing out: cancel that first".into()) } else { Ok(()) }
}

fn synced_selection(s: &Session) -> std::result::Result<(), String> {
    synced(s)?;
    super::has_selection(s)
}

fn status(s: &mut Session, _: &Value) -> Result<Value> {
    Ok(s.sync_state().map(|st| st.status()).unwrap_or_else(|| json!({"state": "off", "signedIn": false})))
}

/// What this library takes on the server and on this computer. The server's numbers are the last
/// ones it gave (`refresh`: ask it now and wait, natively); this computer's are measured here.
fn usage(s: &mut Session, p: &Value) -> Result<Value> {
    if bool_or(p, "refresh", false) {
        #[cfg(not(target_arch = "wasm32"))]
        s.sync_fetch_usage();
        // (the browser can't wait here: its requests finish on later frames)
        #[cfg(target_arch = "wasm32")]
        s.sync_refresh_usage();
    } else {
        s.sync_want_usage();
    }
    let (photos, remote) = s.photo_counts();
    let left = s.sync_previews_left();
    let st = s.sync_state();
    let u = st.and_then(|st| st.usage());
    let local = s.local_dirs().map(|d| crate::usage::measure(&d));
    Ok(json!({
        "server": u,
        // all of it: what the server keeps and the photos it reads in place from library folders
        "serverTotal": u.map(|u| u.total()),
        // what counts against the admin's limit, what the library takes of the server's disk, and
        // whether it is within a tenth of the limit
        "serverStored": u.map(|u| u.stored()),
        "serverOnDisk": u.map(|u| u.on_disk()),
        "nearLimit": u.is_some_and(|u| u.quota.is_some_and(|q| u.stored() >= q.saturating_mul(9) / 10)),
        "localTotal": local.as_ref().map(crate::usage::LocalUsage::total),
        "serverError": st.and_then(|st| st.usage_error()),
        "serverAgeSecs": st.and_then(|st| st.usage_age()).map(|a| a.as_secs()),
        "local": local,
        "photos": {"total": photos, "onlyPreviewsHere": remote},
        "previewsLeft": left.map(|(n, bytes)| json!({"photos": n, "bytes": bytes})),
    }))
}

/// What this device and the server are doing for the library now: the files being sent and
/// received, and the server's own work (scanning folders, building previews, indexing).
fn activity(s: &mut Session, p: &Value) -> Result<Value> {
    if bool_or(p, "refresh", false) {
        #[cfg(not(target_arch = "wasm32"))]
        s.sync_fetch_activity();
        // (the browser can't wait here: its requests finish on later frames)
        #[cfg(target_arch = "wasm32")]
        s.sync_want_activity();
    } else {
        s.sync_want_activity();
    }
    let st = s.sync_state();
    Ok(json!({
        "state": st.map_or("off", |st| st.state()),
        "transfers": s.sync_transfers(),
        "server": st.and_then(|st| st.activity()),
        "serverError": st.and_then(|st| st.activity_error()),
        "serverAgeSecs": st.and_then(|st| st.activity_age()).map(|a| a.as_secs()),
        "devices": st.map(|st| st.activity_devices()).unwrap_or_default(),
    }))
}

/// One page of what the sync sheet counts, photo by photo.
fn queue(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "sync.queue";
    let kind = str_param(p, "kind").and_then(QueueKind::parse).ok_or_else(|| bad(C, "missing `kind` (changes, uploads or downloads)"))?;
    let count = |key: &str, default: usize| p.get(key).and_then(Value::as_u64).map_or(default, |n| usize::try_from(n).unwrap_or(usize::MAX));
    let page = s.sync_queue(kind, count("offset", 0), count("limit", 100).clamp(1, 500));
    serde_json::to_value(page).map_err(|e| EngineError::Other(e.to_string()))
}

/// Settle the choice after signing in to a server that already has a library.
fn resolve_conflict(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "sync.resolveConflict";
    let choice = str_param(p, "choice").ok_or_else(|| bad(C, "missing `choice` (upload, useServer or cancel)"))?;
    let how = Resolution::parse(choice).ok_or_else(|| bad(C, format!("unknown choice `{choice}` (upload, useServer or cancel)")))?;
    let resolved = s.sync_resolve(how)?;
    let mut out = status(s, p)?;
    out["resolved"] = resolved;
    Ok(out)
}

fn sign_in(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "sync.signIn";
    let server = str_param(p, "server").ok_or_else(|| bad(C, "missing `server` (https://…)"))?;
    let user = str_param(p, "user").ok_or_else(|| bad(C, "missing `user`"))?;
    let password = str_param(p, "password").ok_or_else(|| bad(C, "missing `password`"))?;
    let device = str_param(p, "device").filter(|d| !d.trim().is_empty()).map(str::to_string).unwrap_or_else(default_device_name);
    s.sync_sign_in(server, user, password, &device)?;
    s.sync_merge_on_join(bool_or(p, "merge", false));
    status(s, p)
}

/// A name for this device on the server: `$LIGHTCRAFT_DEVICE` (the iOS host sets the device's
/// name), else the computer's name.
fn default_device_name() -> String {
    let named = ["LIGHTCRAFT_DEVICE", "HOSTNAME", "COMPUTERNAME"].iter().find_map(|v| std::env::var(v).ok().filter(|h| !h.trim().is_empty()));
    named.or_else(computer_name).unwrap_or_else(|| format!("{} ({})", crate::about::app_name(), std::env::consts::OS))
}

/// The computer's name as its system shows it (macOS: "Ann's MacBook Pro"; elsewhere the host
/// name), when it can be asked.
fn computer_name() -> Option<String> {
    #[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
    {
        let ask = |cmd: &str, args: &[&str]| {
            let out = std::process::Command::new(cmd).args(args).output().ok().filter(|o| o.status.success())?;
            let name: String = String::from_utf8_lossy(&out.stdout).trim().chars().filter(|c| !c.is_control()).take(100).collect();
            (!name.is_empty()).then_some(name)
        };
        if cfg!(target_os = "macos")
            && let Some(n) = ask("scutil", &["--get", "ComputerName"])
        {
            return Some(n);
        }
        ask("hostname", &[])
    }
    #[cfg(any(target_arch = "wasm32", target_os = "ios"))]
    None
}

fn set_server(s: &mut Session, p: &Value) -> Result<Value> {
    let (server, fallback) = (str_param(p, "server"), str_param(p, "fallback"));
    if server.is_none() && fallback.is_none() {
        return Err(bad("sync.setServer", "give `server` (https://…) and/or `fallback` (a second address of the same server; empty removes it)"));
    }
    s.sync_set_server(server, fallback)?;
    status(s, p)
}

fn sign_out(s: &mut Session, p: &Value) -> Result<Value> {
    s.sync_sign_out(bool_or(p, "confirm", false), bool_or(p, "force", false))?;
    // (the browser can't wait here: its requests finish on later frames)
    #[cfg(not(target_arch = "wasm32"))]
    if bool_or(p, "wait", false) {
        s.sync_sign_out_wait(p.get("limit").and_then(Value::as_u64).unwrap_or(100_000) as usize);
    }
    status(s, p)
}

fn cancel_sign_out(s: &mut Session, p: &Value) -> Result<Value> {
    s.sync_cancel_sign_out()?;
    status(s, p)
}

fn now(s: &mut Session, p: &Value) -> Result<Value> {
    let wait = bool_or(p, "wait", false);
    #[cfg(not(target_arch = "wasm32"))]
    if wait {
        let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(100_000) as usize;
        return Ok(s.sync_now(limit));
    }
    // (the browser can't wait here: its requests finish on later frames)
    #[cfg(target_arch = "wasm32")]
    let _ = wait;
    s.sync_soon();
    status(s, p)
}

fn pause(s: &mut Session, p: &Value) -> Result<Value> {
    let on = match p.get("on").and_then(Value::as_bool) {
        Some(on) => on,
        None => !s.sync_state().is_some_and(|st| st.config.paused),
    };
    s.sync_pause(on)?;
    status(s, p)
}

fn store_originals(s: &mut Session, p: &Value) -> Result<Value> {
    let on = p.get("on").and_then(Value::as_bool).ok_or_else(|| bad("sync.storeOriginalsLocally", "missing `on` (true or false)"))?;
    s.sync_store_originals(on)?;
    status(s, p)
}

/// The `mb` of a size limit: megabytes, or `None` for no limit.
fn budget_mb(c: &str, p: &Value) -> Result<Option<u64>> {
    match p.get("mb") {
        Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(v.as_u64().filter(|n| *n > 0).ok_or_else(|| bad(c, "`mb` is a number of megabytes (1 or more), or null for no limit"))?)),
        None => Err(bad(c, "missing `mb` (megabytes, or null for no limit)")),
    }
}

fn originals_budget(s: &mut Session, p: &Value) -> Result<Value> {
    s.sync_originals_budget(budget_mb("sync.originalsBudget", p)?)?;
    status(s, p)
}

fn smart_budget(s: &mut Session, p: &Value) -> Result<Value> {
    s.sync_smart_budget(budget_mb("sync.smartBudget", p)?)?;
    status(s, p)
}

fn all_previews(s: &mut Session, p: &Value) -> Result<Value> {
    let on = p.get("on").and_then(Value::as_bool).ok_or_else(|| bad("sync.allPreviews", "missing `on` (true or false)"))?;
    s.sync_all_previews(on)?;
    status(s, p)
}

fn server_previews(s: &mut Session, p: &Value) -> Result<Value> {
    let on = p.get("on").and_then(Value::as_bool).ok_or_else(|| bad("sync.serverPreviews", "missing `on` (true or false)"))?;
    s.sync_server_previews(on)?;
    status(s, p)
}

fn album_share(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "album.share";
    let id = match p.get("id").and_then(Value::as_u64) {
        Some(id) => AlbumId(id),
        None => match s.source {
            LibrarySource::Album(a) => a,
            _ => return Err(bad(C, "missing `id` (or show an album first)")),
        },
    };
    let days = p.get("expiresDays").and_then(Value::as_u64).map(|d| d.min(3650) as u32).filter(|d| *d > 0);
    let options = crate::cloud_sync::ShareOptions {
        expires_days: days,
        originals: bool_or(p, "originals", false),
        password: str_param(p, "password").map(str::to_string),
        upload: bool_or(p, "upload", false),
    };
    s.sync_share_album(id, options)?;
    Ok(json!({"started": true, "album": id.0}))
}

fn album_unshare(s: &mut Session, p: &Value) -> Result<Value> {
    let id = str_param(p, "id").ok_or_else(|| bad("album.unshare", "missing `id` (a link's id, see shares.list)"))?.to_string();
    s.sync_unshare(&id)?;
    Ok(json!({"started": true, "link": id}))
}

fn shares_list(s: &mut Session, p: &Value) -> Result<Value> {
    s.sync_refresh_shares(bool_or(p, "refresh", false));
    let (links, error) = s.sync_shares();
    let links: Vec<Value> = links
        .into_iter()
        .map(|(l, url)| {
            json!({"id": l.id, "album": l.album, "name": l.name, "url": url, "created": l.created, "expires": l.expires, "originals": l.originals,
                   "password": l.password, "upload": l.upload})
        })
        .collect();
    Ok(json!({"shares": links, "error": error}))
}

fn download_originals(s: &mut Session, p: &Value) -> Result<Value> {
    // (a call that names its photos skipped `synced_selection`: the library must still be synced)
    synced(s).map_err(|why| EngineError::Disabled("sync.downloadOriginals".into(), why))?;
    let ids = s.targets(p)?;
    let n = s.sync_want_originals(&ids);
    Ok(json!({"queued": n}))
}

/// Build the previews of photos (or of an album's or folder's) again on this device and put them on the server.
#[cfg(not(target_arch = "wasm32"))]
fn rebuild_previews(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "sync.rebuildPreviews";
    let ids = match p.get("album").and_then(Value::as_u64) {
        Some(a) if s.catalog.album(AlbumId(a)).is_none() => return Err(bad(C, format!("no album {a}"))),
        Some(a) => s.album_photos_deep(AlbumId(a)),
        None => s.targets(p)?,
    };
    if ids.is_empty() {
        return Err(bad(C, "no photos"));
    }
    let queued = s.sync_rebuild_previews(&ids)?;
    Ok(json!({"queued": queued}))
}

#[cfg(target_arch = "wasm32")]
fn rebuild_previews(_: &mut Session, _: &Value) -> Result<Value> {
    Err(bad("sync.rebuildPreviews", "previews are built again by the apps, not in a browser"))
}

fn album_offline(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "album.makeAvailableOffline";
    let id = match p.get("id").and_then(Value::as_u64) {
        Some(id) => AlbumId(id),
        None => match s.source {
            LibrarySource::Album(a) => a,
            _ => return Err(bad(C, "missing `id` (or show an album first)")),
        },
    };
    if s.catalog.album(id).is_none() {
        return Err(bad(C, format!("no album {}", id.0)));
    }
    let on = match p.get("on").and_then(Value::as_bool) {
        Some(on) => on,
        None => !s.sync_state().is_some_and(|st| st.config.offline_albums.contains(&id)),
    };
    s.sync_offline(&[id], &[], on)?;
    // (with `originals`: the originals of what the album holds, now and later, are kept here too, not only the smart previews;
    // the choice is the album's, saved with the sync settings, and asking without it goes back to smart previews only)
    let originals = on && bool_or(p, "originals", false);
    s.sync_offline_originals(id, originals)?;
    Ok(json!({"album": id.0, "offline": on, "originals": originals}))
}

fn photo_offline(s: &mut Session, p: &Value) -> Result<Value> {
    let ids: Vec<PhotoId> = s.targets(p)?.into_iter().filter(|id| s.catalog.photo(*id).is_some()).collect();
    if ids.is_empty() {
        return Err(bad("photo.makeAvailableOffline", "no photos"));
    }
    let on = match p.get("on").and_then(Value::as_bool) {
        Some(on) => on,
        None => !ids.iter().all(|id| s.sync_is_offline(*id)),
    };
    s.sync_offline(&[], &ids, on)?;
    // (as an album's choice: asking without it goes back to smart previews only)
    let originals = on && bool_or(p, "originals", false);
    if on {
        s.sync_offline_photo_originals(&ids, originals)?;
    }
    // (taken out, but an offline album still holds them)
    let kept = if on { 0 } else { ids.iter().filter(|id| s.sync_is_offline(**id)).count() };
    let own = s.sync_own_files(&ids);
    Ok(json!({"photos": ids.len(), "offline": on, "originals": originals, "kept": kept, "own": own}))
}

/// Which photos kept offline a command is about: `album`, `photos` (those kept by themselves), `ids` or `all`.
fn offline_scope(s: &Session, c: &'static str, p: &Value) -> Result<OfflineScope> {
    let mut scopes = Vec::new();
    match p.get("album") {
        None | Some(Value::Null) => {}
        Some(v) => scopes.push(OfflineScope::Album(AlbumId(v.as_u64().ok_or_else(|| bad(c, "`album` is an album's id"))?))),
    }
    if bool_or(p, "photos", false) {
        scopes.push(OfflineScope::Photos);
    }
    if bool_or(p, "all", false) {
        scopes.push(OfflineScope::All);
    }
    if p.get("ids").is_some_and(|v| !v.is_null()) {
        scopes.push(OfflineScope::Ids(s.targets(p)?));
    }
    match (scopes.pop(), scopes.is_empty()) {
        (Some(scope), true) => Ok(scope),
        _ => Err(bad(c, "say which: `album` (an id), `photos: true` (those kept offline by themselves), `ids` or `all: true`")),
    }
}

fn as_value<T: serde::Serialize>(v: &T) -> Result<Value> {
    serde_json::to_value(v).map_err(|e| EngineError::Other(e.to_string()))
}

/// What the device keeps offline and how much of it has arrived.
fn offline_status(s: &mut Session, p: &Value) -> Result<Value> {
    as_value(&s.sync_offline_status(bool_or(p, "sizes", false)))
}

fn offline_items(s: &mut Session, p: &Value) -> Result<Value> {
    let scope = offline_scope(s, "sync.offlineItems", p)?;
    let count = |key: &str, default: usize| p.get(key).and_then(Value::as_u64).map_or(default, |n| usize::try_from(n).unwrap_or(usize::MAX));
    as_value(&s.sync_offline_items(&scope, count("offset", 0), count("limit", 100).clamp(1, 500)))
}

fn offline_pause(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "sync.offlinePause";
    let scope = offline_scope(s, C, p)?;
    let on = p.get("on").and_then(Value::as_bool).ok_or_else(|| bad(C, "missing `on` (true: wait, false: go on)"))?;
    s.sync_offline_pause(&scope, on)?;
    Ok(json!({"paused": on}))
}

fn offline_retry(s: &mut Session, p: &Value) -> Result<Value> {
    let scope = offline_scope(s, "sync.offlineRetry", p)?;
    Ok(json!({"left": s.sync_offline_retry(&scope)?}))
}

fn offline_remove(s: &mut Session, p: &Value) -> Result<Value> {
    let scope = offline_scope(s, "sync.offlineRemove", p)?;
    as_value(&s.sync_offline_remove(&scope, bool_or(p, "preview", false))?)
}

/// A frontend's photo screen says which photo it shows (or that it closed).
fn opened(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "sync.opened";
    let id = match p.get("id") {
        None | Some(Value::Null) => None,
        Some(v) => Some(PhotoId(v.as_u64().ok_or_else(|| bad(C, "`id` is a photo's id, or null when no photo is open"))?)),
    };
    let near = p.get("near").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_u64).map(PhotoId).collect()).unwrap_or_default();
    s.sync_show(id, near);
    Ok(json!({"open": id.map(|id| id.0)}))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        // not journaled: the parameters carry a password
        cmd!(query "sync.signIn", "Sign In to Sync", [], None,
            "{server: \"https://…\", user, password, device?, merge?: bool}: share this library with a LightCraft server (docs/sync.md). An empty server library gets this one; a library with no photos gets the server's; when both have photos the sign-in waits for `sync.resolveConflict` (state `conflict` in `sync.status`), unless `merge` is set: then the two are merged at once (photos matched by content, nothing removed on either side)",
            always, sign_in),
        // not journaled: it replaces the whole catalog
        cmd!(query "sync.resolveConflict", "Resolve Sync Conflict", [], None,
            "{choice: \"upload\" | \"useServer\" | \"cancel\"}: this library and the server's both have photos. upload: add this library's photos, edits and albums to the server's (photos both have are kept once) and get the server's; useServer: replace this library with the server's (a copy of this one is kept in the library folder); cancel: sign out and keep this library as it is",
            conflict_pending, resolve_conflict),
        cmd!(query "sync.queue", "Sync Queue", [], None,
            "{kind: \"changes\" | \"uploads\" | \"downloads\", offset?, limit?}: one page (`limit` 100, at most 500) of what `sync.status` counts as `pending`, `uploads` and `downloads`, photo by photo: `total` of them in all, `changes` (the pending ones: a record's several changes are one item), and `items` of {kind (photo, album, stack, label, keyword, other), id, name, what (the values changing: rating, develop, add…; or the file moving: original, smart preview, preview, building previews), running}, the transfers moving now first",
            synced, queue),
        cmd!(query "sync.offline", "Offline Status", [], None,
            "{sizes?: bool} → {albums: [{id, total, done, originals, paused, downloading, queued, building, notUploaded, cantPreview, noSpace, damaged, failed, error?, leftBytes, bytes?}], photos: the same for the photos kept offline by themselves, as one row (null: none), ready: [photo ids], waiting: [photo ids], originals: [photo ids], connection: \"ok\" | \"signedOut\" | \"paused\" | \"offline\" | \"error\", speed: bytes a second arriving}: what this device keeps offline (`album.makeAvailableOffline`, `photo.makeAvailableOffline`) and how much of it is here: per offline album the photos it holds (`total`), those with all that is kept of them on this device (`done`: the original too where originals are kept) and where the others stand: on their way (`downloading`, `queued`), `building` (the server is making the preview), or not here for a reason (`notUploaded`: the device that has the photo hasn't sent it; `cantPreview`: the server can't make its preview; `noSpace` on this device; `damaged`: the server's file isn't the photo's; `failed`, with `error`). `sizes`: what each takes on this device too (`bytes`). `ready` and `waiting` list every photo kept offline by whether it is here yet, `originals` those whose originals are kept too. Walks them all: ask when something changed, not every frame",
            synced, offline_status),
        cmd!(query "sync.offlineItems", "Offline Photos Not Here Yet", [], None,
            "{album?: id, photos?: bool, ids?, all?: bool, offset?, limit?} → {total, items: [{id, name, stage, original, error}]}: one page (`limit` 100, at most 500) of the photos of an offline album (or of those kept offline by themselves, `photos: true`) that aren't here, the ones that need someone first: `stage` as `sync.offline` counts them, `original` when the smart preview is here and the original isn't, `error` what the last try said",
            synced, offline_items),
        cmd!(query "sync.offlinePause", "Pause Offline Downloads", [], None,
            "{album?: id, photos?: bool, all?: bool, on: bool}: have the downloads of an offline album, of the photos kept offline by themselves, or of all of them wait, or go on; saved with the library's sync settings, so they wait after a restart too",
            synced, offline_pause),
        cmd!(query "sync.offlineRetry", "Retry Offline Downloads", [], None,
            "{album?: id, photos?: bool, ids?, all?: bool} → {left}: ask the server again now for what isn't here, instead of when its wait is over",
            synced, offline_retry),
        cmd!(query "sync.offlineRemove", "Remove Offline Copies", [], None,
            "{album?: id, photos?: bool, ids?, all?: bool, preview?: bool} → {photos, files, bytes, kept}: take them out of offline use and delete their smart previews and downloaded originals from this device. Only files the server has, never this device's own originals nor the photo on screen, and not what another offline album (or the photo kept by itself) still keeps (`kept`: those photos). `preview: true` says what would go and changes nothing",
            synced, offline_remove),
        cmd!(query "sync.opened", "Photo Opened", [], None,
            "{id: photo id | null, near?: [photo ids]}: a frontend's photo screen shows this photo (null: it closed) with these beside it, the next page first: its files are downloaded before everything else, then the smart previews of those beside it. A frontend that never says has the active photo's files come first. While one is open the view holds its photos, as `library.holdView` does and whatever that is set to, synced or not: a photo flagged, rated or edited out of the filter, Picks or the smart album shown keeps its place among the pages until the screen closes (a flag, rating or label given without `ids` still goes on to the next photo)",
            always, opened),
        cmd!(query "sync.activity", "Sync Activity", [], None,
            "{refresh?: bool}: what this device is sending and receiving (changes waiting, photos and files queued and done, the ones moving now) and what the server is doing for this library (scanning library folders, building previews, indexing for search), as the server last said (asked for again every 2 s while someone looks) unless `refresh` asks it now; and `devices`, the account's other devices that have work running (`[{device, name, platform, ageSecs, work: [{kind, label, detail, done, total, unit, queued, ageMs}]}]`: what they tell the server through presence, no photo names), empty when the server is too old or hasn't answered lately",
            synced, activity),
        // not journaled: it empties the library
        cmd!(query "sync.signOut", "Sign Out of Sync", [], None,
            "{confirm?: bool, force?: bool, wait?: bool}: sign out of the sync server. A library that has joined the server's removes itself from this device (it stays on the server, and signing in again brings it back), so this needs `confirm: true` once the user has agreed: it waits until everything this device has made (changes, photos with their previews, presets and shared settings) has reached the server, then signs the device out there and empties the library; sync.status says `signingOut` meanwhile (`wait`: run until it ends, CLI / MCP) and `sync.cancelSignOut` stays signed in. `force: true` doesn't wait: what was not sent is lost (a copy of the catalog is kept in the library folder first), and it is the only way after the server signed this device out. A library that never joined the server's (the sign-in choice is waiting) just signs out and stays as it is",
            synced, sign_out),
        cmd!(
            "sync.cancelSignOut",
            "Cancel Sign Out",
            [],
            None,
            "{}: stay signed in after all (what was not sent yet goes on being sent)",
            leaving,
            cancel_sign_out
        ),
        cmd!(
            "sync.now",
            "Sync Now",
            ["File"],
            None,
            "{wait?: bool, limit?}: pull and push now (wait: run until done here; CLI / MCP)",
            signed_in,
            now
        ),
        cmd!(
            "sync.setServer",
            "Change Sync Server",
            [],
            None,
            "{server?, fallback?}: change the server address without signing out (it moved or its URL changed), and/or the `fallback` one: a second address of the same server (a local one and an external one) used while the first gets no answer, the first again after a few minutes (empty `fallback` removes it); the user, the library and what waits to be sent stay",
            pausable,
            set_server
        ),
        cmd!("sync.pause", "Pause Syncing", ["File"], None, "{on?: bool}: stop talking to the server for now (toggle without `on`)", pausable, pause),
        cmd!(query "sync.status", "Sync Status", [], None, "{}: state (off / signedOut / idle / syncing / error), pending changes, transfers, error", always, status),
        cmd!(query "sync.usage", "Sync Storage", [], None,
            "{refresh?: bool}: what this library takes on the sync server (originals, smart and small previews, library folders, `serverTotal`: all of those, the server's free disk) and on this computer (catalog, thumbnails, previews, downloaded originals, free disk), in bytes (serverStored: what counts against the server's limit, serverOnDisk: what it takes of the server's disk, nearLimit: within a tenth of the limit, localTotal); photos with only previews here; the small previews not downloaded yet (previewsLeft: photos, about how many bytes). The server's numbers are the last it gave (asked for again every 20 s while someone looks) unless `refresh` asks it now",
            synced, usage),
        cmd!(
            "sync.storeOriginalsLocally",
            "Store Originals Locally",
            [],
            None,
            "{on: bool}: keep every photo's original on this device too",
            synced,
            store_originals
        ),
        cmd!(
            "sync.originalsBudget",
            "Limit Downloaded Originals",
            [],
            None,
            "{mb: number | null}: keep the originals downloaded from the server under this many megabytes by deleting the ones used longest ago (never one the server doesn't have, one that is open, selected or available offline; not with Store Originals Locally); null: no limit",
            synced,
            originals_budget
        ),
        cmd!(
            "sync.smartBudget",
            "Limit Smart Previews",
            [],
            None,
            "{mb: number | null}: keep the smart previews of photos not available offline under this many megabytes (5000 until it is set) by deleting the ones used longest ago; a photo's smart preview downloads again when it is opened (never one that is open, selected or available offline, nor that of a file kept outside the library); null: no limit",
            synced,
            smart_budget
        ),
        cmd!(
            "sync.allPreviews",
            "Download All Previews",
            [],
            None,
            "{on: bool}: download the small previews of every photo whose original stays on the server, to browse them offline (sync.usage → previewsLeft says how many and about how many bytes); off: only the ones the grid shows, as it shows them",
            synced,
            all_previews
        ),
        cmd!(
            "sync.serverPreviews",
            "Server Builds Previews",
            [],
            None,
            "{on: bool}: have the sync server build the previews of the originals this device uploads (default on iOS and in the browser: the phone spares its battery and memory, the page its main thread); a server that can't builds none and this device does",
            synced,
            server_previews
        ),
        cmd!(
            "album.share",
            "Share Link",
            [],
            None,
            "{id?, expiresDays?: n, originals?: bool, password?: text, upload?: bool}: make a link to an album (default: the album shown) that anyone can open in a browser, no account needed: its photos by day as they are edited now, a page per photo and a slideshow; the originals if `originals` (one by one, or Download All as a ZIP); a `password` (4 to 256 characters) visitors type first; with `upload`, visitors may add photos, which become this library's photos in the album; ends after `expiresDays` or when revoked. The address arrives with the next sync (sync.now wait=true), then shares.list shows it",
            signed_in,
            album_share
        ),
        cmd!(
            "album.unshare",
            "Revoke Link",
            [],
            None,
            "{id: link id from shares.list}: take an album link back; it stops working at once",
            signed_in,
            album_unshare
        ),
        cmd!(query "shares.list", "Shared Links", [], None,
            "{refresh?: bool} → {shares: [{id, album, name, url, created, expires, originals}], error}: this user's album links (asked of the server once, then kept up to date; `refresh` asks again)",
            signed_in, shares_list),
        // (`explicit_targets`: an export waits for the originals of the photos it names, whatever is selected, and was refused for an empty
        // selection; `download_originals` checks the library is synced itself)
        CommandSpec {
            explicit_targets: true,
            ..cmd!(
                "sync.downloadOriginals",
                "Download Originals",
                ["Photo"],
                None,
                "{ids?}: download these photos' originals to this device (default: the selection)",
                synced_selection,
                download_originals
            )
        },
        cmd!(
            "sync.rebuildPreviews",
            "Rebuild Previews",
            ["Photo"],
            None,
            "{ids?, album?} → {queued}: build the smart and mini previews of these photos (default: the selection), or of every photo in `album` (a folder: in every album inside it), again on this device from their originals, and put them on the server in place of the ones it has. The original is this device's copy when it has one, else it is fetched and deleted after. Runs in the background (an activity row); `sync.status` → `rebuilding` lists the photos queued or being built. activity.pause holds it, and asked for while it is held it goes on with the photos it had left too (`queued` counts them)",
            signed_in,
            rebuild_previews
        ),
        cmd!(
            "album.makeAvailableOffline",
            "Make Album Available Offline",
            ["File"],
            None,
            "{id?, on?, originals?}: keep the album's smart previews on this device (toggle without `on`; default: the album shown); `originals: true` keeps the originals of its photos here too, those it gains later as well (without it: smart previews only)",
            synced,
            album_offline
        ),
        CommandSpec {
            explicit_targets: true,
            ..cmd!(
                "photo.makeAvailableOffline",
                "Make Available Offline",
                ["Photo"],
                None,
                "{ids?, on?, originals?} → {photos, offline, originals, kept, own}: keep these photos' smart previews on this device (toggle without `on`; default: the selection); `originals: true` keeps their originals too. A photo kept by itself that an offline album holds too stays until both are off: `on: false` takes it out by itself (`kept`: those an album still keeps), and on a photo only an album keeps it leaves it out of the album's copy (the album switched off and on brings it back). `own`: the photos this device has files of its own of, which it keeps anyway",
                synced_selection,
                photo_offline
            )
        },
    ]
}
