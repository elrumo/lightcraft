//! Users and their devices.
//!
//! - `<data>/users.json`: each user's argon2 password hash and library id. Written by
//!   `lightcraft-server user …`, read at every sign-in (so a new user works without a restart).
//! - `<data>/users/<name>/devices.json`: the user's signed-in devices: name, id space, and the
//!   SHA-256 of the device's token (the token itself is never stored). Reloaded when it changes
//!   on disk (`device revoke` while the server runs).
//!
//! Admins (`admin` in `users.json`) also manage the server from its web page (`/admin`, see
//! [`crate::admin`]) with sessions of their own: an admin session is not a device and never
//! syncs; a device token never opens the admin page.
//!
//! A device gets an id space at sign-in ([`crate::MAX_SPACE`] at most): ids it allocates are
//! `space << 32 | n`, so no two devices hand out the same id. Space 0 is never given out: a
//! library that never synced has its ids there, and the first one uploaded keeps them.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::MAX_SPACE;

pub const USERS: &str = "users.json";
pub const DEVICES: &str = "devices.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct User {
    /// argon2id PHC string.
    pub password: String,
    /// Identifies this user's library (a device only resumes the library it is a copy of).
    pub library: String,
    /// May manage the server (users, devices, storage) from `/admin`.
    pub admin: bool,
    /// Photo folders on the server that are this user's library folders, read in place (see
    /// [`crate::folders`]). Only an admin sets them.
    pub folders: Vec<LibraryFolder>,
    /// The server finds the faces in this user's photos and groups them into people (see
    /// [`crate::vision`]). Off until an admin turns it on for them: faces are personal data.
    pub faces: bool,
    /// File and folder names the scan of those folders skips, wherever they are (see
    /// `lightcraft_engine::import::is_ignored`): `*.fcpbundle`, `Proxy Media`.
    pub ignore: Vec<String>,
    /// The most bytes the server keeps for this user in its own store (uploaded originals and
    /// previews; library folders don't count). `None`: no limit. Only an admin sets it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota: Option<u64>,
}

/// One of a user's library folders: a folder on the server, shown to devices by `name`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryFolder {
    /// What devices see as the top folder (`Photos`).
    pub name: String,
    /// The folder on the server (absolute).
    pub path: String,
    /// The server may write XMP sidecars here (an admin's choice; off: the folder is only read, and may be a
    /// read-only mount). It never writes to the photos themselves.
    pub writable: bool,
    /// Photos devices upload are filed here, as `<year>/<date>/<name>`, instead of kept in the server's own
    /// store (at most one per user; implies `writable`).
    pub imports: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UsersFile {
    pub users: BTreeMap<String, User>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Device {
    pub id: u64,
    pub name: String,
    pub space: u32,
    /// SHA-256 of the token, hex.
    pub token: String,
    /// Unix seconds.
    pub created: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DevicesFile {
    pub next_space: u32,
    pub next_id: u64,
    pub devices: Vec<Device>,
}

/// A user name that is safe as a folder name.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.starts_with('.') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn user_dir(data: &Path, name: &str) -> PathBuf {
    data.join("users").join(name)
}

/// An admin session that wasn't asked to be kept ends after this long without a request (and with the server).
pub const ADMIN_IDLE: Duration = Duration::from_secs(2 * 3600);

/// A session the admin asked to keep ("keep me signed in") ends after this long without a request...
pub const ADMIN_REMEMBER_IDLE: Duration = Duration::from_secs(30 * 24 * 3600);

/// ...and this long after the sign-in, however often it was used: a stolen cookie doesn't last for ever.
pub const ADMIN_REMEMBER_MAX: Duration = Duration::from_secs(180 * 24 * 3600);

/// The most kept sessions one admin has (signing in on more browsers ends the least recently used).
const ADMIN_SESSIONS_MAX: usize = 20;

/// A kept session's last use is written to disk at most this often (seconds): a request doesn't write a file.
const ADMIN_SEEN_SAVE: u64 = 600;

/// `<data>/admin-sessions.json`: the kept admin sessions (the SHA-256 of each token, never the token), so a
/// server restart doesn't sign the admins out.
pub const ADMIN_SESSIONS: &str = "admin-sessions.json";

/// What the admin page's sign-in left: who, when, and whether it is kept on disk.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct AdminSession {
    user: String,
    /// Unix seconds: when it began, and when it was last used.
    created: u64,
    seen: u64,
    /// Kept for weeks and across restarts ("keep me signed in"); else for hours, in memory.
    remember: bool,
    /// A stamp of the user's password when they signed in: a new password (from the page or the command
    /// line) ends the session.
    pw: String,
    /// `seen` as last written to disk.
    #[serde(skip)]
    saved: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct AdminSessionsFile {
    sessions: BTreeMap<String, AdminSession>,
}

/// A stamp that changes with the password and says nothing of it.
fn password_stamp(password_hash: &str) -> String {
    token_hash(&format!("lightcraft admin session\n{password_hash}")).chars().take(32).collect()
}

fn admin_expired(s: &AdminSession, now: u64) -> bool {
    let idle = now.saturating_sub(s.seen);
    if s.remember {
        idle >= ADMIN_REMEMBER_IDLE.as_secs() || now.saturating_sub(s.created) >= ADMIN_REMEMBER_MAX.as_secs()
    } else {
        idle >= ADMIN_IDLE.as_secs()
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `n` random bytes as hex.
pub fn random_hex(n: usize) -> Result<String, String> {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

pub fn token_hash(token: &str) -> String {
    sha2::Sha256::digest(token.as_bytes()).iter().map(|x| format!("{x:02x}")).collect()
}

/// Are two secrets the same? By their digests, so how long it takes says nothing about where they differ.
pub(crate) fn same_secret(a: &str, b: &str) -> bool {
    token_hash(a) == token_hash(b)
}

fn read_json<T: Default + serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{} is damaged: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(v).map_err(|e| e.to_string())?;
    // password and token hashes: for the server's eyes only, from the first byte written
    lightcraft_catalog::safe_file::write_atomic_private(path, &bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Write a JSON file only the server's user may read (it holds secrets).
pub(crate) fn write_private_json<T: Serialize>(path: &Path, v: &T) -> Result<(), String> {
    write_json(path, v)
}

/// Make the data folder if it isn't there yet, for the server's user only: it holds everyone's photos and libraries, and
/// other accounts of the machine have no business in it. A folder that exists keeps the permissions it was given.
pub(crate) fn make_data_dir(data: &Path) -> Result<(), String> {
    if data.is_dir() {
        return Ok(());
    }
    let failed = |e: std::io::Error| format!("{}: {e}", data.display());
    if let Some(parent) = data.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    let mut dir = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    match dir.create(data) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && data.is_dir() => Ok(()),
        r => r.map_err(failed),
    }
}

/// Refuse a data folder the server's user may not write in: it would start and answer, and lose everything it is told
/// (a Docker volume or a folder made by somebody else). Any other failure (a full disk) is only logged: the admin page
/// is where room is made.
pub(crate) fn check_data_dir(data: &Path) -> Result<(), String> {
    use std::io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem};
    let probe = data.join(format!(".write-test-{}", random_hex(4)?));
    let r = std::fs::write(&probe, b"x");
    let _ = std::fs::remove_file(&probe);
    match r {
        Err(e) if matches!(e.kind(), PermissionDenied | ReadOnlyFilesystem) => Err(format!(
            "the server can't write in its data folder {}: {e}{}. See \"When something goes wrong\" in docs/self-hosting.md",
            data.display(),
            owners(data)
        )),
        Err(e) => {
            log::warn!("writing in the data folder {}: {e}", data.display());
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

/// Whose folder it is and who we are, for a message about permissions (empty where that isn't known).
#[cfg(unix)]
fn owners(dir: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let uid = |p: &Path| std::fs::metadata(p).map(|m| m.uid()).ok();
    match (uid(dir), uid(Path::new("/proc/self"))) {
        (Some(theirs), Some(ours)) => format!(" (it belongs to user {theirs}, the server runs as user {ours})"),
        (Some(theirs), None) => format!(" (it belongs to user {theirs})"),
        _ => String::new(),
    }
}

#[cfg(not(unix))]
fn owners(_: &Path) -> String {
    String::new()
}

pub fn read_users(data: &Path) -> Result<UsersFile, String> {
    read_json(&data.join(USERS))
}

/// Held while `users.json` is read, changed and written back: two changes at once would lose one of them (and two
/// admins demoting each other would leave no admin).
fn changing_users() -> MutexGuard<'static, ()> {
    static CHANGING: Mutex<()> = Mutex::new(());
    CHANGING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Passwords hashed or checked at once. Each takes a core and 19 MB for its whole run, and anyone who reaches the
/// server can ask for one: the others wait their turn, and the rest of the server keeps its cores.
const HASHES_AT_ONCE: usize = 2;

/// A place among the passwords being hashed, given back on drop.
struct Hashing;

static HASHES: Mutex<usize> = Mutex::new(0);
static HASH_DONE: Condvar = Condvar::new();

impl Hashing {
    fn wait() -> Hashing {
        let mut n = HASHES.lock().unwrap_or_else(PoisonError::into_inner);
        while *n >= HASHES_AT_ONCE {
            n = HASH_DONE.wait(n).unwrap_or_else(PoisonError::into_inner);
        }
        *n += 1;
        Hashing
    }
}

impl Drop for Hashing {
    fn drop(&mut self) {
        let mut n = HASHES.lock().unwrap_or_else(PoisonError::into_inner);
        *n = n.saturating_sub(1);
        HASH_DONE.notify_one();
    }
}

pub(crate) fn hash_password(password: &str) -> Result<String, String> {
    let _place = Hashing::wait();
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| format!("no random numbers: {e}"))?;
    let salt = SaltString::encode_b64(&salt).map_err(|e| e.to_string())?;
    argon2::Argon2::default().hash_password(password.as_bytes(), &salt).map(|h| h.to_string()).map_err(|e| e.to_string())
}

pub(crate) fn password_ok(stored: &str, password: &str) -> bool {
    let _place = Hashing::wait();
    PasswordHash::new(stored).is_ok_and(|h| argon2::Argon2::default().verify_password(password.as_bytes(), &h).is_ok())
}

/// Can a new user have this name? Their folder is named by it, and on macOS and Windows `Ann` and `ann` are one folder,
/// `ann.` is `ann`, and `nul` isn't a folder at all: such a user would get another one's library, or none.
fn new_name_ok(f: &UsersFile, name: &str) -> Result<(), String> {
    if let Some(taken) = f.users.keys().find(|n| n.eq_ignore_ascii_case(name)) {
        return Err(format!("user `{taken}` exists: a name that differs only in capitals would share their folder"));
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    let device = matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || ["com", "lpt"].iter().any(|p| stem.strip_prefix(p).is_some_and(|n| n.len() == 1 && n.bytes().all(|b| b.is_ascii_digit())));
    if name.ends_with('.') || device {
        return Err(format!("`{name}` isn't a usable user name: it can't be a folder on every system"));
    }
    Ok(())
}

/// Add a user (or, with `replace`, set an existing user's password).
pub fn set_user(data: &Path, name: &str, password: &str, replace: bool) -> Result<(), String> {
    if !valid_name(name) {
        return Err(format!("`{name}` isn't a usable user name (letters, digits, `.`, `_`, `-`; at most 64)"));
    }
    if password.chars().count() < 8 {
        return Err("the password needs at least 8 characters".into());
    }
    // (hashing takes a moment: not while others wait to change the file)
    let password = hash_password(password)?;
    let _changing = changing_users();
    let mut f = read_users(data)?;
    let library = match f.users.get(name) {
        Some(_) if !replace => return Err(format!("user `{name}` exists (use `user passwd` to change the password)")),
        Some(u) => u.library.clone(),
        None if replace => return Err(format!("no user `{name}`")),
        None => {
            new_name_ok(&f, name)?;
            // (links a user of this name left before removing one took them back)
            crate::shares::end_all(data, name)?;
            random_hex(16)?
        }
    };
    let prev = f.users.get(name).cloned().unwrap_or_default();
    f.users.insert(name.to_string(), User { password, library, ..prev });
    make_data_dir(data)?;
    let dir = user_dir(data, name);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}{}", dir.display(), owners(data)))?;
    write_json(&data.join(USERS), &f)
}

/// Let a user manage the server (or not). The last admin can't be taken away while the server
/// has users (there would be no one left to manage it from the web page).
pub fn set_admin(data: &Path, name: &str, on: bool) -> Result<(), String> {
    let _changing = changing_users();
    let mut f = read_users(data)?;
    let others = f.users.iter().any(|(n, u)| n != name && u.admin);
    let u = f.users.get_mut(name).ok_or_else(|| format!("no user `{name}`"))?;
    if !on && u.admin && !others {
        return Err(format!("`{name}` is the only admin: make someone else admin first"));
    }
    u.admin = on;
    write_json(&data.join(USERS), &f)
}

/// Let the server find the faces in a user's photos (or stop: what it found stays until the user
/// deletes it, `DELETE /api/index/faces`).
pub fn set_faces(data: &Path, name: &str, on: bool) -> Result<(), String> {
    let _changing = changing_users();
    let mut f = read_users(data)?;
    f.users.get_mut(name).ok_or_else(|| format!("no user `{name}`"))?.faces = on;
    write_json(&data.join(USERS), &f)
}

/// A library folder's name: one folder name devices show (letters, digits, spaces, `.`, `_`,
/// `-`, `(`, `)`; not starting with `.`; at most 64).
pub fn valid_folder_name(name: &str) -> bool {
    let n = name.trim();
    n == name && !n.is_empty() && n.chars().count() <= 64 && !n.starts_with('.') && n.chars().all(|c| c.is_alphanumeric() || " ._-()".contains(c))
}

/// Give `user` a library folder: `path`, a folder on this server, shown as `name` (default: the
/// folder's own name). The folder must exist and can't hold the server's data, or be inside it.
pub fn add_folder(data: &Path, user: &str, path: &str, name: Option<&str>) -> Result<LibraryFolder, String> {
    let dir = std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}"))?;
    if !dir.is_dir() {
        return Err(format!("{path} isn't a folder"));
    }
    let data_dir = std::fs::canonicalize(data).unwrap_or_else(|_| data.to_path_buf());
    if dir.starts_with(&data_dir) || data_dir.starts_with(&dir) {
        return Err(format!("{} holds the server's own data ({}): pick a photo folder outside it", dir.display(), data_dir.display()));
    }
    let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => n.to_string(),
        None => dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Photos".into()),
    };
    if !valid_folder_name(&name) {
        return Err(format!("`{name}` isn't a usable folder name (letters, digits, spaces, `.`, `_`, `-`, `(`, `)`; at most 64)"));
    }
    let _changing = changing_users();
    let mut f = read_users(data)?;
    let u = f.users.get_mut(user).ok_or_else(|| format!("no user `{user}`"))?;
    if u.folders.iter().any(|x| x.name.eq_ignore_ascii_case(&name)) {
        return Err(format!("{user} has a library folder named `{name}` already (give this one another name)"));
    }
    let path = dir.to_string_lossy().to_string();
    if u.folders.iter().any(|x| Path::new(&x.path).starts_with(&dir) || dir.starts_with(&x.path)) {
        return Err(format!("{path} is inside one of {user}'s library folders, or holds one"));
    }
    let folder = LibraryFolder { name, path, writable: false, imports: false };
    u.folders.push(folder.clone());
    write_json(&data.join(USERS), &f)?;
    Ok(folder)
}

/// Can the server create files in `dir`? (A file made and removed: `readonly` mounts and permissions say no.)
pub fn check_writable(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!(".lightcraft-write-test-{}", random_hex(4)?));
    std::fs::write(&probe, b"x")
        .map_err(|e| format!("the server can't write in {}: {e} (mount it read-write and let the server's user write there)", dir.display()))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Change what the server may do in `user`'s library folder `name`: `writable` (XMP sidecars), `imports` (where
/// devices' uploads are filed). A writable folder is probed; `imports` needs `writable` and is the user's only one.
pub fn set_folder_mode(data: &Path, user: &str, name: &str, writable: Option<bool>, imports: Option<bool>) -> Result<LibraryFolder, String> {
    // (looked at before the change is made: a network disk may take its time, and others wait to change the file)
    if (writable == Some(true) || imports == Some(true))
        && let Some(x) = read_users(data)?.users.get(user).and_then(|u| u.folders.iter().find(|x| x.name.eq_ignore_ascii_case(name)))
    {
        check_writable(Path::new(&x.path))?;
    }
    let _changing = changing_users();
    let mut f = read_users(data)?;
    let u = f.users.get_mut(user).ok_or_else(|| format!("no user `{user}`"))?;
    let Some(i) = u.folders.iter().position(|x| x.name.eq_ignore_ascii_case(name)) else {
        return Err(format!("{user} has no library folder `{name}`"));
    };
    let mut folder = u.folders[i].clone();
    if let Some(w) = writable {
        folder.writable = w;
        if !w {
            folder.imports = false;
        }
    }
    if let Some(im) = imports {
        folder.imports = im;
        if im {
            folder.writable = true;
        }
    }
    if folder.imports {
        u.folders.iter_mut().for_each(|x| x.imports = false);
    }
    u.folders[i] = folder.clone();
    write_json(&data.join(USERS), &f)?;
    Ok(folder)
}

/// Stop reading one of `user`'s library folders (its photos stay in the library; their originals
/// can't be downloaded any more).
pub fn remove_folder(data: &Path, user: &str, name: &str) -> Result<(), String> {
    let _changing = changing_users();
    let mut f = read_users(data)?;
    let u = f.users.get_mut(user).ok_or_else(|| format!("no user `{user}`"))?;
    let before = u.folders.len();
    u.folders.retain(|x| !x.name.eq_ignore_ascii_case(name));
    if u.folders.len() == before {
        return Err(format!("{user} has no library folder `{name}`"));
    }
    write_json(&data.join(USERS), &f)
}

/// Set the names `user`'s library folders are scanned without (see [`User::ignore`]); returns the
/// list as kept. Photos already read from a name now ignored stay in the library (their files
/// show as missing).
pub fn set_ignore(data: &Path, user: &str, list: &[String]) -> Result<Vec<String>, String> {
    let list = lightcraft_engine::import::clean_ignore(list)?;
    let _changing = changing_users();
    let mut f = read_users(data)?;
    f.users.get_mut(user).ok_or_else(|| format!("no user `{user}`"))?.ignore = list.clone();
    write_json(&data.join(USERS), &f)?;
    Ok(list)
}

/// The smallest storage limit (anything less couldn't hold one photo's previews).
pub const QUOTA_MIN: u64 = 16 << 20;

/// Limit what the server keeps for `user` to `quota` bytes (`None`: no limit). Files already over it
/// stay; new uploads are refused until there is room.
pub fn set_quota(data: &Path, user: &str, quota: Option<u64>) -> Result<(), String> {
    if quota.is_some_and(|q| q < QUOTA_MIN) {
        return Err(format!("a storage limit is at least {} MB", QUOTA_MIN >> 20));
    }
    let _changing = changing_users();
    let mut f = read_users(data)?;
    f.users.get_mut(user).ok_or_else(|| format!("no user `{user}`"))?.quota = quota;
    write_json(&data.join(USERS), &f)
}

/// `user`'s storage limit, if they have one.
pub fn quota_of(data: &Path, user: &str) -> Option<u64> {
    read_users(data).ok()?.users.get(user)?.quota
}

/// A size as typed: bytes, or a number with a unit, as disks are sold (`500M`, `50G`, `1.5T`, `20GB`: powers
/// of 1000, as the admin page shows sizes; `50GiB`: powers of 1024). `off`, `none` or `unlimited`: no limit
/// (`Ok(None)`).
pub fn parse_size(s: &str) -> Result<Option<u64>, String> {
    let t = s.trim().to_ascii_lowercase();
    if matches!(t.as_str(), "off" | "none" | "unlimited" | "0") {
        return Ok(None);
    }
    let (t, base) = match t.strip_suffix("ib") {
        Some(t) => (t, 1024f64),
        None => (t.strip_suffix('b').unwrap_or(&t), 1000f64),
    };
    let t = t.trim();
    let (num, power) = match t.char_indices().last() {
        Some((i, 'k')) => (t.get(..i).unwrap_or(""), 1),
        Some((i, 'm')) => (t.get(..i).unwrap_or(""), 2),
        Some((i, 'g')) => (t.get(..i).unwrap_or(""), 3),
        Some((i, 't')) => (t.get(..i).unwrap_or(""), 4),
        _ => (t, 0),
    };
    let n: f64 = num.trim().parse().map_err(|_| format!("`{s}` isn't a size (like 500M, 50G or 1T; `off` for no limit)"))?;
    let bytes = n * base.powi(power);
    if !bytes.is_finite() || bytes < 1.0 || bytes >= u64::MAX as f64 {
        return Err(format!("`{s}` isn't a size (like 500M, 50G or 1T; `off` for no limit)"));
    }
    Ok(Some(bytes as u64))
}

/// Is there an admin yet? (Until there is, `/admin` asks for the setup code.)
pub fn has_admin(data: &Path) -> bool {
    read_users(data).is_ok_and(|f| f.users.values().any(|u| u.admin))
}

/// Remove a user's account (their files stay in `users/<name>/` until deleted by hand). Their album links end for
/// good, and so do their devices' sign-ins: neither comes back if the name is used again.
pub fn remove_user(data: &Path, name: &str) -> Result<(), String> {
    let _changing = changing_users();
    let mut f = read_users(data)?;
    let others = f.users.iter().any(|(n, u)| n != name && u.admin);
    match f.users.get(name) {
        None => return Err(format!("no user `{name}`")),
        Some(u) if u.admin && !others => return Err(format!("`{name}` is the only admin: make someone else admin first")),
        Some(_) => {}
    }
    f.users.remove(name);
    write_json(&data.join(USERS), &f)?;
    // signed-in devices stop working at once (the counters go on: the library that stays has ids from these spaces)
    let old = devices(data, name).unwrap_or_default();
    write_json(&user_dir(data, name).join(DEVICES), &DevicesFile { devices: Vec::new(), ..old })?;
    crate::shares::end_all(data, name).map_err(|e| format!("`{name}` is removed, but the file of their album links isn't ({e}): delete it"))
}

pub fn devices(data: &Path, name: &str) -> Result<DevicesFile, String> {
    read_json(&user_dir(data, name).join(DEVICES))
}

/// Sign a device out (its token stops working).
pub fn revoke(data: &Path, name: &str, device: u64) -> Result<(), String> {
    let mut f = devices(data, name)?;
    let before = f.devices.len();
    f.devices.retain(|d| d.id != device);
    if f.devices.len() == before {
        return Err(format!("`{name}` has no device {device}"));
    }
    write_json(&user_dir(data, name).join(DEVICES), &f)
}

/// What a signed-in device is.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub user: String,
    pub device: u64,
}

/// The signed-in devices, by token hash (kept in step with the devices files).
#[derive(Default)]
pub struct Accounts {
    data: PathBuf,
    /// Per user: their devices file's time and size when it was read, and its devices.
    loaded: HashMap<String, (Option<(SystemTime, u64)>, Vec<Device>)>,
    tokens: HashMap<String, Session>,
    /// When each device was last heard from (since the server started), unix seconds.
    seen: HashMap<(String, u64), u64>,
    /// Admin sessions by token hash.
    admins: HashMap<String, AdminSession>,
}

#[derive(Debug)]
pub enum LoginError {
    Refused,
    Failed(String),
}

/// A user whose password was just checked ([`check_password`]), for [`Accounts::login`] or [`Accounts::admin_login`].
pub struct Checked {
    user: String,
    /// The stored hash the password matched.
    hash: String,
}

/// Check a user's password (`admin`: of an admin only). Slow on purpose, so it is done without holding [`Accounts`]:
/// every signed-in device's request goes through that. The work is the same whether the user exists, is an admin, or
/// neither, so timing tells nothing about which names there are.
pub fn check_password(data: &Path, user: &str, password: &str, admin: bool) -> Result<Checked, LoginError> {
    static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let dummy = DUMMY.get_or_init(|| hash_password("not a password").unwrap_or_default());
    let users = read_users(data).map_err(LoginError::Failed)?;
    let known = users.users.get(user).filter(|u| valid_name(user) && (u.admin || !admin));
    let ok = password_ok(known.map_or(dummy.as_str(), |u| &u.password), password);
    match known.filter(|_| ok) {
        Some(u) => Ok(Checked { user: user.to_string(), hash: u.password.clone() }),
        None => Err(LoginError::Refused),
    }
}

impl Accounts {
    pub fn new(data: &Path) -> Accounts {
        let mut a = Accounts { data: data.to_path_buf(), ..Default::default() };
        if let Ok(f) = read_users(data) {
            for name in f.users.keys() {
                a.reload(name);
            }
        }
        // the admins kept signed in (a damaged file only signs them out)
        let kept = read_json::<AdminSessionsFile>(&data.join(ADMIN_SESSIONS)).unwrap_or_else(|e| {
            log::error!("{e}: the admins sign in again");
            AdminSessionsFile::default()
        });
        let at = now();
        a.admins = kept
            .sessions
            .into_iter()
            .filter(|(key, s)| s.remember && key.len() == 64 && !admin_expired(s, at))
            .map(|(key, s)| (key, AdminSession { saved: s.seen, ..s }))
            .collect();
        a
    }

    /// Write the kept admin sessions down. A disk that can't take it costs the admins a sign-in after a
    /// restart, no more: the sessions go on working.
    fn save_admins(&self) {
        let sessions: BTreeMap<String, AdminSession> = self.admins.iter().filter(|(_, s)| s.remember).map(|(k, s)| (k.clone(), s.clone())).collect();
        let path = self.data.join(ADMIN_SESSIONS);
        if sessions.is_empty() && !path.exists() {
            return;
        }
        if let Err(e) = write_json(&path, &AdminSessionsFile { sessions }) {
            log::warn!("the kept admin sessions weren't saved: {e}");
        }
    }

    fn devices_path(&self, user: &str) -> PathBuf {
        user_dir(&self.data, user).join(DEVICES)
    }

    /// Re-read a user's devices file when it changed on disk.
    fn reload(&mut self, user: &str) {
        let path = self.devices_path(user);
        let mtime = std::fs::metadata(&path).and_then(|m| Ok((m.modified()?, m.len()))).ok();
        if self.loaded.get(user).is_some_and(|(t, _)| *t == mtime && mtime.is_some()) {
            return;
        }
        let devices = match read_json::<DevicesFile>(&path) {
            Ok(f) => f.devices,
            Err(e) => {
                log::error!("{e}");
                Vec::new()
            }
        };
        self.tokens.retain(|_, s| s.user != user);
        for d in &devices {
            self.tokens.insert(d.token.clone(), Session { user: user.to_string(), device: d.id });
        }
        self.loaded.insert(user.to_string(), (mtime, devices));
    }

    /// The device a bearer token belongs to.
    pub fn check(&mut self, token: &str) -> Option<Session> {
        if token.is_empty() || token.len() > 256 {
            return None;
        }
        let s = self.tokens.get(&token_hash(token))?.clone();
        // revoked on disk meanwhile?
        self.reload(&s.user);
        let s = self.tokens.get(&token_hash(token)).cloned()?;
        self.seen.insert((s.user.clone(), s.device), now());
        Some(s)
    }

    /// When a device was last heard from since the server started.
    pub fn last_seen(&self, user: &str, device: u64) -> Option<u64> {
        self.seen.get(&(user.to_string(), device)).copied()
    }

    /// The user as they are now, if they still have the password that was checked.
    fn still(&self, who: &Checked) -> Result<Option<User>, String> {
        Ok(read_users(&self.data)?.users.remove(&who.user).filter(|u| u.password == who.hash))
    }

    /// Open an admin session (the user must be an admin). With `remember` it is kept for weeks, and across
    /// restarts of the server ([`ADMIN_REMEMBER_IDLE`]); without, for [`ADMIN_IDLE`], in memory.
    pub fn admin_login(&mut self, who: &Checked, remember: bool) -> Result<String, LoginError> {
        let user = who.user.as_str();
        let u = self.still(who).map_err(LoginError::Failed)?.filter(|u| u.admin).ok_or(LoginError::Refused)?;
        let token = random_hex(32).map_err(LoginError::Failed)?;
        let at = now();
        self.admins.retain(|_, s| !admin_expired(s, at));
        // (one admin's browsers are few: the least recently used one makes room for this)
        let mut mine: Vec<(String, u64)> = self.admins.iter().filter(|(_, s)| s.user == user).map(|(k, s)| (k.clone(), s.seen)).collect();
        mine.sort_by_key(|(_, seen)| *seen);
        for (key, _) in mine.iter().take((mine.len() + 1).saturating_sub(ADMIN_SESSIONS_MAX)) {
            self.admins.remove(key);
        }
        let s = AdminSession { user: user.to_string(), created: at, seen: at, remember, pw: password_stamp(&u.password), saved: at };
        self.admins.insert(token_hash(&token), s);
        self.save_admins();
        Ok(token)
    }

    /// The admin an admin session belongs to: still an admin with the password they signed in with, and the
    /// session not idle for too long. A kept session's use is written down now and then.
    pub fn check_admin(&mut self, token: &str) -> Option<String> {
        if token.is_empty() || token.len() > 256 {
            return None;
        }
        let key = token_hash(token);
        let at = now();
        let s = self.admins.get(&key)?;
        let admin_still =
            read_users(&self.data).ok().is_some_and(|f| f.users.get(s.user.as_str()).is_some_and(|u| u.admin && password_stamp(&u.password) == s.pw));
        if admin_expired(s, at) || !admin_still {
            let kept = s.remember;
            self.admins.remove(&key);
            if kept {
                self.save_admins();
            }
            return None;
        }
        let s = self.admins.get_mut(&key)?;
        s.seen = s.seen.max(at);
        let (user, save) = (s.user.clone(), s.remember && s.seen.saturating_sub(s.saved) >= ADMIN_SEEN_SAVE);
        if save {
            s.saved = s.seen;
            self.save_admins();
        }
        Some(user)
    }

    pub fn admin_logout(&mut self, token: &str) {
        if self.admins.remove(&token_hash(token)).is_some_and(|s| s.remember) {
            self.save_admins();
        }
    }

    /// An admin changed their own password: this session goes on, the others (their other browsers) end.
    pub fn admin_keep(&mut self, token: &str) {
        let key = token_hash(token);
        let Some(user) = self.admins.get(&key).map(|s| s.user.clone()) else { return };
        let Some(stamp) = read_users(&self.data).ok().and_then(|f| f.users.get(&user).map(|u| password_stamp(&u.password))) else { return };
        if let Some(s) = self.admins.get_mut(&key) {
            s.pw = stamp;
        }
        self.save_admins();
    }

    /// Forget a removed user's devices.
    pub fn forget(&mut self, user: &str) {
        self.loaded.remove(user);
        self.tokens.retain(|_, s| s.user != user);
        let before = self.admins.len();
        self.admins.retain(|_, s| s.user != user);
        if self.admins.len() != before {
            self.save_admins();
        }
    }

    /// Sign a device in: a new token and id space.
    pub fn login(&mut self, who: &Checked, device_name: &str) -> Result<(String, Device, String), LoginError> {
        let user = who.user.as_str();
        let u = self.still(who).map_err(LoginError::Failed)?.ok_or(LoginError::Refused)?;
        let path = self.devices_path(user);
        let mut f: DevicesFile = read_json(&path).map_err(LoginError::Failed)?;
        let space = f.next_space.max(1);
        // (the last one is the server's own: photos from library folders)
        if space >= MAX_SPACE {
            return Err(LoginError::Failed("this user has signed in too many devices".into()));
        }
        let token = random_hex(32).map_err(LoginError::Failed)?;
        let id = f.next_id.max(1);
        let name: String = device_name.chars().filter(|c| !c.is_control()).take(100).collect();
        let d = Device { id, name, space, token: token_hash(&token), created: now() };
        f.next_space = space + 1;
        f.next_id = id + 1;
        f.devices.push(d.clone());
        write_json(&path, &f).map_err(LoginError::Failed)?;
        self.loaded.remove(user);
        self.reload(user);
        self.seen.insert((user.to_string(), id), d.created);
        Ok((token, d, u.library))
    }

    /// Sign a device out by id (the admin page).
    pub fn revoke(&mut self, user: &str, device: u64) -> Result<(), String> {
        revoke(&self.data, user, device)?;
        self.loaded.remove(user);
        self.reload(user);
        Ok(())
    }

    /// Sign the device with this token out.
    pub fn logout(&mut self, s: &Session) -> Result<(), String> {
        revoke(&self.data, &s.user, s.device)?;
        self.loaded.remove(&s.user);
        self.reload(&s.user);
        Ok(())
    }

    pub fn library_of(&self, user: &str) -> Result<String, String> {
        read_users(&self.data)?.users.get(user).map(|u| u.library.clone()).ok_or_else(|| format!("no user `{user}`"))
    }

    pub fn devices_of(&mut self, user: &str) -> Vec<Device> {
        self.reload(user);
        self.loaded.get(user).map(|(_, d)| d.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lc-server-acc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn users_devices_and_tokens() {
        let data = temp("users");
        assert!(set_user(&data, "../x", "longenough", false).is_err());
        assert!(set_user(&data, "ann", "short", false).is_err());
        set_user(&data, "ann", "correct horse", false).unwrap();
        assert!(set_user(&data, "ann", "correct horse", false).is_err(), "no silent overwrite");
        let mut a = Accounts::new(&data);
        assert!(matches!(check_password(&data, "ann", "wrong", false), Err(LoginError::Refused)));
        assert!(matches!(check_password(&data, "bob", "correct horse", false), Err(LoginError::Refused)));
        assert!(matches!(check_password(&data, "ann", "correct horse", true), Err(LoginError::Refused)), "not an admin");
        let ann = check_password(&data, "ann", "correct horse", false).unwrap();
        let (t1, d1, lib) = a.login(&ann, "Mac").unwrap();
        let (t2, d2, _) = a.login(&ann, "iPad").unwrap();
        assert_eq!((d1.space, d2.space), (1, 2), "space 0 is never handed out");
        assert_eq!(lib.len(), 32);
        assert_eq!(a.check(&t1), Some(Session { user: "ann".into(), device: d1.id }));
        assert!(!std::fs::read_to_string(user_dir(&data, "ann").join(DEVICES)).unwrap().contains(&t1), "tokens are stored hashed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(data.join(USERS)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // revoked from the command line while the server runs
        std::thread::sleep(std::time::Duration::from_millis(20));
        revoke(&data, "ann", d1.id).unwrap();
        assert_eq!(a.check(&t1), None);
        assert!(a.check(&t2).is_some());
        // a new password keeps the library; removing the user signs every device out
        set_user(&data, "ann", "battery staple", true).unwrap();
        assert_eq!(a.library_of("ann").unwrap(), lib);
        assert!(matches!(a.login(&ann, "Phone"), Err(LoginError::Refused)), "the password changed between the check and the sign-in");
        std::thread::sleep(std::time::Duration::from_millis(20));
        remove_user(&data, "ann").unwrap();
        assert_eq!(a.check(&t2), None);
        assert_eq!(a.check(""), None);
        // the name used again: the library that stayed has ids from spaces 1 and 2, so this device gets the next
        set_user(&data, "ann", "correct horse", false).unwrap();
        let ann = check_password(&data, "ann", "correct horse", false).unwrap();
        assert_eq!(a.login(&ann, "Mac").unwrap().1.space, 3);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_data_folder_is_for_the_server_alone_and_one_that_is_there_is_left_as_it_is() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("lc-server-acc-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let new = d.join("a/data");
        set_user(&new, "ann", "correct horse", false).unwrap();
        assert_eq!((mode(&new), mode(&new.join(USERS))), (0o700, 0o600));
        let theirs = d.join("b");
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::set_permissions(&theirs, std::fs::Permissions::from_mode(0o750)).unwrap();
        set_user(&theirs, "ann", "correct horse", false).unwrap();
        assert_eq!(mode(&theirs), 0o750);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Two users' folders are never the same one, on a file system that ignores case too.
    #[test]
    fn a_new_user_never_shares_a_folder_with_another() {
        let data = temp("names");
        set_user(&data, "ann", "correct horse", false).unwrap();
        for name in ["Ann", "ANN", "bob.", "nul", "CON", "com1", "lpt9.old"] {
            assert!(set_user(&data, name, "correct horse", false).is_err(), "{name}");
        }
        for name in ["anna", "a.nn", "console", "com", "com10"] {
            set_user(&data, name, "correct horse", false).unwrap();
        }
        // one made before this rule can still change their password
        let mut f = read_users(&data).unwrap();
        let u = f.users.get("ann").cloned().unwrap();
        f.users.insert("Ann".into(), u);
        write_json(&data.join(USERS), &f).unwrap();
        set_user(&data, "Ann", "battery staple", true).unwrap();
        let _ = std::fs::remove_dir_all(&data);
    }

    /// Changes made at the same moment are all kept, and two admins can't demote each other at once.
    #[test]
    fn changes_to_the_users_at_the_same_moment_are_all_kept() {
        let data = temp("race");
        let names: Vec<String> = (0..8).map(|i| format!("user{i}")).collect();
        for n in &names {
            set_user(&data, n, "correct horse", false).unwrap();
            set_admin(&data, n, true).unwrap();
        }
        std::thread::scope(|s| {
            for n in &names {
                s.spawn(|| set_quota(&data, n, Some(1 << 30)).unwrap());
                s.spawn(|| set_faces(&data, n, true).unwrap());
            }
        });
        assert!(read_users(&data).unwrap().users.values().all(|u| u.quota == Some(1 << 30) && u.faces));
        std::thread::scope(|s| {
            for n in &names {
                s.spawn(|| set_admin(&data, n, false));
            }
        });
        assert_eq!(read_users(&data).unwrap().users.values().filter(|u| u.admin).count(), 1);
        let _ = std::fs::remove_dir_all(&data);
    }

    fn admin(tag: &str) -> (PathBuf, Accounts) {
        let data = temp(tag);
        set_user(&data, "ann", "correct horse", false).unwrap();
        set_admin(&data, "ann", true).unwrap();
        let a = Accounts::new(&data);
        (data, a)
    }

    fn sign_in(a: &mut Accounts, remember: bool) -> String {
        sign_in_as(a, "correct horse", remember)
    }

    #[test]
    fn a_kept_admin_session_survives_a_restart_and_one_not_kept_does_not() {
        let (data, mut a) = admin("admin-kept");
        assert!(matches!(check_password(&data, "ann", "wrong", true), Err(LoginError::Refused)));
        let (kept, short) = (sign_in(&mut a, true), sign_in(&mut a, false));
        assert_eq!(a.check_admin(&kept).as_deref(), Some("ann"));
        assert_eq!(a.check_admin(&short).as_deref(), Some("ann"));
        let file = std::fs::read_to_string(data.join(ADMIN_SESSIONS)).unwrap();
        assert!(!file.contains(&kept) && !file.contains(&short), "tokens are stored hashed");
        assert!(file.contains(&token_hash(&kept)) && !file.contains(&token_hash(&short)), "only the kept one is written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(data.join(ADMIN_SESSIONS)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // the server restarts
        let mut b = Accounts::new(&data);
        assert_eq!(b.check_admin(&kept).as_deref(), Some("ann"));
        assert_eq!(b.check_admin(&short), None, "an unkept session ends with the server");
        assert_eq!(b.check_admin("nonsense"), None);
        // signing out ends it for good
        b.admin_logout(&kept);
        assert_eq!(Accounts::new(&data).check_admin(&kept), None);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn admin_sessions_end_when_idle_too_long_or_too_old() {
        let (data, mut a) = admin("admin-idle");
        let (kept, short) = (sign_in(&mut a, true), sign_in(&mut a, false));
        let day = 24 * 3600;
        // two hours idle ends an unkept session, not a kept one
        for s in a.admins.values_mut() {
            s.seen = now() - ADMIN_IDLE.as_secs() - 1;
        }
        assert_eq!(a.check_admin(&short), None);
        assert_eq!(a.check_admin(&kept).as_deref(), Some("ann"), "a kept session was not idle for weeks");
        // every request moves the idle time on: 29 days idle is fine, and so is the next 29 after that
        for s in a.admins.values_mut() {
            s.seen = now() - 29 * day;
        }
        assert!(a.check_admin(&kept).is_some());
        // 31 days idle ends it, and the file forgets it
        for s in a.admins.values_mut() {
            s.seen = now() - 31 * day;
        }
        assert_eq!(a.check_admin(&kept), None);
        assert_eq!(Accounts::new(&data).check_admin(&kept), None);
        // used all the time, but signed in 181 days ago
        let old = sign_in(&mut a, true);
        for s in a.admins.values_mut() {
            s.created = now() - 181 * day;
        }
        assert_eq!(a.check_admin(&old), None, "a kept session ends after its longest life");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_new_password_or_a_demotion_ends_the_admin_sessions() {
        let (data, mut a) = admin("admin-password");
        let (here, other) = (sign_in(&mut a, true), sign_in(&mut a, true));
        set_user(&data, "ann", "battery staple", true).unwrap();
        // (also changed from the command line: the server isn't told)
        assert_eq!(a.check_admin(&here), None);
        assert_eq!(a.check_admin(&other), None);
        // the admin who changes their own password on the page keeps that browser, and loses the others
        let (here, other) = (sign_in_with(&mut a, "battery staple"), sign_in_with(&mut a, "battery staple"));
        set_user(&data, "ann", "another passphrase", true).unwrap();
        a.admin_keep(&here);
        assert_eq!(a.check_admin(&here).as_deref(), Some("ann"));
        assert_eq!(a.check_admin(&other), None);
        assert_eq!(Accounts::new(&data).check_admin(&here).as_deref(), Some("ann"), "and it is kept on disk");
        // no longer an admin
        set_user(&data, "bob", "correct horse", false).unwrap();
        set_admin(&data, "bob", true).unwrap();
        set_admin(&data, "ann", false).unwrap();
        assert_eq!(a.check_admin(&here), None);
        let _ = std::fs::remove_dir_all(&data);
    }

    fn sign_in_with(a: &mut Accounts, password: &str) -> String {
        sign_in_as(a, password, true)
    }

    fn sign_in_as(a: &mut Accounts, password: &str, remember: bool) -> String {
        let ann = check_password(&a.data, "ann", password, true).unwrap();
        a.admin_login(&ann, remember).unwrap()
    }

    #[test]
    fn one_admin_keeps_a_few_sessions_and_a_damaged_file_only_signs_them_out() {
        let (data, mut a) = admin("admin-many");
        let first = sign_in(&mut a, true);
        a.admins.values_mut().for_each(|s| s.seen -= 100);
        let rest: Vec<String> = (0..ADMIN_SESSIONS_MAX).map(|_| sign_in(&mut a, true)).collect();
        assert_eq!(a.admins.len(), ADMIN_SESSIONS_MAX);
        assert_eq!(a.check_admin(&first), None, "the least recently used one made room");
        assert!(rest.iter().all(|t| a.check_admin(t).is_some()));
        std::fs::write(data.join(ADMIN_SESSIONS), b"{ not json").unwrap();
        let mut b = Accounts::new(&data);
        assert_eq!(b.check_admin(&rest[0]), None);
        assert!(!sign_in(&mut b, true).is_empty(), "and they can sign in again");
        let _ = std::fs::remove_dir_all(&data);
    }
}
