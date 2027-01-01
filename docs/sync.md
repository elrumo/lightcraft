# Self-hosted sync

**Setting it up step by step:** [self-hosting.md](self-hosting.md) (deploy the server, connect the desktop, web and
iOS apps). This page is the reference.

LightCraft is local-first: a library is a folder on your computer and needs no account. **Sync is optional**: run
your own LightCraft server and every device you sign in shares one library — photos, edits, albums, ratings,
keywords, versions — the way Lightroom (cloud) does, but on a machine you own. Nothing is sent anywhere until you sign
in, and only to the server you name.

- **Server:** `apps/lightcraft-server`, one pure-Rust binary (or a Docker image). It keeps each user's library and
  photo files, orders every device's changes, and serves the web build at `/`. Photo folders that are already on the
  server (a NAS share, years of `2019/Holidays/…`) can be a user's **library folders**: read where they are, never
  copied or moved, and written to (XMP sidecars; uploads filed into one) only where an admin allows it
  ([below](#library-folders-photos-already-on-the-server)).
- **Clients:** the desktop app (Settings ▸ Sync), the web build the server serves (open the server's address in a
  browser, Settings ▸ Sync), the iOS app (a spike: [ios.md](ios.md)) and `lightcraft-cli`/MCP. The protocol is plain
  HTTP + JSON and the device side is sans-IO Rust (`crates/engine/src/sync.rs`, `crates/catalog/src/sync.rs`).
- **It is one person's devices.** Other people see an album through a [link](#share-an-album) (no account): a
  timeline of its photos, a slideshow, Download All, optionally a password, and optionally a form to **add their own
  photos** to it, as a shared album of a cloud photo service collects everyone's pictures of a trip. There are no
  shared libraries, and no accounts for other people.
  A second library can **join** the server's ([when both have photos](#when-this-library-and-the-servers-both-have-photos)).

## Run a server

### Docker Compose, with HTTPS on your own domain

The easiest setup on a machine reachable from the internet (a home server, a small VPS): the server plus
[Caddy](https://caddyserver.com), which gets and renews the HTTPS certificate by itself.

```sh
# a DNS name pointing at this machine, ports 80 and 443 open
cd apps/lightcraft-server
LIGHTCRAFT_DOMAIN=photos.example.com LIGHTCRAFT_PHOTOS=/srv/photos docker compose up -d --build
docker compose logs lightcraft     # "… enter the setup code ABCD-EFGH"
```

`LIGHTCRAFT_PHOTOS` (optional) is a folder of photos already on this machine; it is mounted read-only at `/photos`
in the container, for [library folders](#library-folders-photos-already-on-the-server).

Open `https://photos.example.com/admin`, enter the setup code, create your admin account and add users there
([the admin page](#the-admin-page)); or from the command line:
`docker compose exec -it lightcraft lightcraft-server user add ann` (type the password; it isn't shown).

`apps/lightcraft-server/docker-compose.yml` and its `Caddyfile` are all there is to it; everything the server keeps is
in the `lightcraft-data` volume. Then [connect your devices](#connect-your-devices) to `https://photos.example.com`.

### Docker

```sh
docker build -f apps/lightcraft-server/Dockerfile -t lightcraft-server .
docker run -d --name lightcraft --restart unless-stopped -p 8080:8080 \
  -v lightcraft-data:/data -v /srv/photos:/photos:ro lightcraft-server
docker exec -i lightcraft lightcraft-server user add ann        # type the password, then Enter
docker exec lightcraft lightcraft-server folder add ann /photos/ann --name Photos   # optional
```

The image holds the server and the web build; everything it keeps is in the `/data` volume (the photo folders
mounted at `/photos` stay where they are). If everyone uses the apps and nobody the web client, add `--target lite`
to the build (`make push-server-lite` pushes it as `…/lightcraft-lite`): the server and its admin page only, built
without the web client, so it builds faster. It runs as uid 10001, which must be able to read the photo folders, and
reports its health to Docker (`lightcraft-server health`).

### Without Docker

```sh
cargo build --release -p lightcraft-server
printf '%s\n' 'a long password' | target/release/lightcraft-server user add ann --data /srv/lightcraft
target/release/lightcraft-server serve --data /srv/lightcraft --listen 127.0.0.1:8080 [--web target/web-site]
```

| Command | What it does |
|---|---|
| `serve [--listen HOST:PORT] [--web DIR] [--scan-interval MIN] [--max-requests N] [--threads N] [--cors-origin SITE]…` | Serve (default `127.0.0.1:8080`, only this computer; `$LIGHTCRAFT_LISTEN`). `--web` (`$LIGHTCRAFT_WEB`): the `cargo xtask web` bundle, served at `/` with the same cross-origin isolation headers as the dev server. `--scan-interval` (`$LIGHTCRAFT_SCAN_INTERVAL`, default 15): minutes between scans of the library folders, 0 = at start and on demand only. `--max-requests` (`$LIGHTCRAFT_MAX_REQUESTS`, default 64): requests answered at once, more are told to try again (the health check never waits). `--threads` (`$LIGHTCRAFT_THREADS`): the CPU threads decodes, develops and the search models share (default three quarters of the cores). `--cors-origin` (once per site; `$LIGHTCRAFT_CORS`, comma-separated; `*` = any site): web builds hosted on another site may call the API ([below](#a-web-build-on-another-site)). `$LIGHTCRAFT_PREVIEW_THREADS`: previews built at once (default half the CPU threads, 1–4, fewer when memory is short: one per 1.5 GiB). `$LIGHTCRAFT_RENDER_THREADS`: photos rendered at once for devices that [export on the server](#exporting-on-the-server) (default 1, or 2 with 8 GiB of memory or more; a render takes about as much memory as the same export on a desktop). These four limits are worked out from the machine (a container's CPU and memory limits count); an admin changes them on the admin page (Overview → Limits, kept in `<data>/limits.json`) unless the deployment set them here. Previews, renders and requests follow a change at once, the CPU threads at the next start. Work over a limit waits: previews in their queue, renders and requests are told to try again and devices do |
| `user add NAME [--admin]` / `user passwd NAME` | Add a user / change a password (first line of stdin, or `$LIGHTCRAFT_PASSWORD`; 8 characters at least). Works while the server runs |
| `user admin NAME on\|off` | Let a user sign in to [the admin page](#the-admin-page), or stop them (the last admin stays) |
| `user quota NAME SIZE\|off` | The most the server keeps for `NAME` ([storage limits](#storage-limits)): `500M`, `50G`, `1.5T` (powers of 1000, as the admin page shows sizes; `50GiB`: of 1024); `off` = no limit |
| `user remove NAME` / `user list` | Remove a user (signs out every device; their files stay in `users/NAME/`) |
| `device list NAME` / `device revoke NAME ID` | A user's signed-in devices; sign one out (it must sign in again) |
| `folder add NAME PATH [--name FOLDER]` | Make `PATH` (a folder on the server) one of `NAME`'s [library folders](#library-folders-photos-already-on-the-server), shown on devices as `FOLDER` (default: its own name) |
| `folder remove NAME FOLDER` / `folder list [NAME]` | Stop reading a library folder (its photos stay in the library) / list them |
| `folder ignore NAME [PATTERN…]` | Names the scan of `NAME`'s library folders leaves out, like `'*.fcpbundle'` (see [below](#library-folders-photos-already-on-the-server)); the list given replaces the old one, none shows it, `''` clears it |
| `scan [NAME]` | Scan the library folders now (a running server is asked to; otherwise here, with their previews) |
| `gc [--dry-run]` | Delete photo files no library refers to any more (photos deleted for good) and unfinished uploads, if older than a day |
| `health` | Exit status 0 when the server on `--listen` answers (the Docker health check) |

Every command takes `--data DIR` (default `$LIGHTCRAFT_DATA`, else `./lightcraft-data`). `$LIGHTCRAFT_LOG` = `error`,
`warn`, `info` (default) or `debug`.

### TLS: a reverse proxy, or a private network

The server speaks plain HTTP. Passwords and tokens must not cross a network in the clear, so either:

- **Caddy** (automatic HTTPS certificates):

  ```
  photos.example.com {
      reverse_proxy 127.0.0.1:8080
  }
  ```

  Allow large uploads if your proxy limits bodies (raw files and videos; the server takes up to 16 GiB per file).

- **Tailscale** (or another WireGuard network): listen on the tailnet address (`--listen 100.x.y.z:8080`) and use
  `http://machine-name:8080` — the tunnel is already encrypted. `tailscale serve` can add HTTPS on top.

Clients trust the Mozilla root certificates (pure-Rust TLS: rustls with the RustCrypto provider, no C), so a
certificate from Let's Encrypt or Tailscale works as is; a self-signed one doesn't.

### What the server keeps

```text
<data>/users.json                              users: argon2id password hash, library id, admin, storage limit
<data>/server-presets.json                     presets shared with every user (some disabled), built-in ones hidden for all { version, items }
<data>/video.json                              lighter videos: on or off, format, size, quality, who makes them (admin page)
<data>/users/<name>/library/catalog.log        every change from every device, in order
<data>/users/<name>/blobs/<kind>/<xx>/<hash>   photo files by content: original | smart | mini | video (a clip's lighter copy)
<data>/users/<name>/video/<hash>.json          what became of a clip: its copy's record, "already efficient", or why it failed
<data>/users/<name>/presets.json               user presets { version, presets }
<data>/users/<name>/docs/<name>.json           the other shared settings { version, items }, one file each
<data>/users/<name>/shares.json                album links (with their tokens and passwords' argon2id hashes: server's eyes only)
<data>/users/<name>/shares/cache/              pictures rendered for album links (made again on request)
<data>/users/<name>/devices.json               signed-in devices: name, id space, SHA-256 of the token
<data>/users/<name>/folders.json               library folders as last scanned: each file's size, time, hash, photo
```

`users.json` and `devices.json` are readable by the server's user only.

Back up `<data>` like any folder (stop the server, or copy `catalog.log` first and the blobs after).

### The welcome page

Opening the server's address (`http://<address>:8080/`) in a browser shows a welcome page when the server has no web
build (the `lite` image, or `serve` without `--web`): a header with a link to the admin page, the next steps (create
the administrator, add users and library folders, connect devices, HTTPS) with the address to type on each device,
and links to the guides (`LIGHTCRAFT_SERVER_GUIDE_URL` at build time, [self-hosting.md](self-hosting.md#building-under-another-name)). It is always at `/welcome` too, and tells whether the first
administrator still has to be created. A server with a web build serves the web app at `/` instead.

### The admin page

`https://<your server>/admin` manages the server from a browser. It has five sections (a side bar on wide
screens, tabs on a phone), follows the system's light or dark mode, and confirms anything destructive in a dialog:

- **Overview:** users, photos, videos, signed-in devices and free disk space at a glance; **Server load** (the server's CPU
  and memory, and the whole machine's, as a number and a chart of the last hours; read from `/proc` and the container's
  cgroup files, so on Linux and in Docker only: elsewhere the page says so and shows the requests alone) and
  **Activity** (what each user's devices asked of the server since it started: requests, data received and sent, the
  time spent answering, when it last called; a signed-out device leaves the list); **Connect a device** (the address
  to type into Settings ▸ Sync on each device, the one you opened the page with, with a Copy button); and the
  server's details: version and the commit it was built from, data folder, the address it listens on, whether it
  serves the web build and that build's version and commit (its `version.json`, written by `cargo xtask web`).
- **Users:** every user with their photo, video, album and device counts and storage used (the files the server keeps for
  them *and* the photos in their library folders, which it only reads: a user page says how much of it is each);
  **Add user**. Open a user for their page: reset the password, make or remove an admin, remove the user (their
  files stay in `users/NAME/` until you delete them), and two tabs:
  - **Storage limit:** the most the server keeps for them ([below](#storage-limits)), and how much of it they use.
  - **Devices:** their signed-in devices (name, id, when signed in, last seen); sign one out (it must sign in again).
  - **Shared links:** the [album links](#share-an-album) they made; revoke one.
  - **Library folders:** their [library folders](#library-folders-photos-already-on-the-server): add one (a path on
    the server, and the name devices show), remove one, whether the server can see it, the names to leave out of the
    scan (**Skipped names**), **Scan for changes** (reads only the files that are new or changed) and, from the arrow
    beside it, **Rescan everything** (reads every file again, [below](#library-folders-photos-already-on-the-server)),
    **Build missing previews** and, from its arrow, **Rebuild all previews**, and what the
    last scan found (new, moved, changed, missing, files that couldn't be read) with progress while it scans and
    while previews are built. Each choice in those menus says what it does, and the two that take hours on a big
    library ask first.
- **Presets:** develop presets every user gets, beside their own. **Import presets** takes LightCraft (`.lcpreset`),
  XMP and Lightroom (`.lrtemplate`) presets and zips of them (the same reader as a device's Import Presets; a preset
  already there is skipped). Then, per preset: rename it, move it to another group, or delete it; per group: rename or
  delete it. To move a preset, **drag its row onto another group** (the group's rows light up; a row at the end,
  *Drop here to move it to a new group*, appears while dragging and asks for the new group's name), or use **Move**
  (touch screens and the keyboard). Each preset and each group also has an **Enabled** switch: switched off, the preset
  goes from every user's devices at their next sync but stays on this page (dimmed, *Disabled*) with its settings, and
  comes back when switched on. A group is disabled when all its presets are, and a preset moved or imported into a
  disabled group starts disabled, so the group stays off. Below, a switch per built-in group and preset hides it from
  every user. Devices get the changes the next time they sync and show these presets like the built-in ones: users can
  favourite and hide them, not change them (a device forgets a favourite on a preset while it is disabled). Two admins
  changing them at once: the second is told and shown the first one's change.
- **Search:** what the server does with each user's photos so their devices don't have to. A switch turns search by
  description on for every device that signs in (the web app, iPhone, other computers find photos by describing them
  without downloading the model); another does the same for finding photos by the words printed in them; **People**
  finds the faces in photos, one person at a time because faces are personal data. Each needs a model: if it isn't on
  the server yet the page shows its size and licence, downloads it onto the server (resumable, you can leave the page)
  and turns it on. Turning a switch off keeps the files. It also shows how far each user's photos have got. The page
  opens with a strip of the six jobs (previews, videos, descriptions, words, sensitive content, people) with their
  percent, state and time left; below, one card per job holds its switch, schedule, per-user progress and its model
  (size, licence, in memory or not, Process again, Remove). It uses the width of a big screen.
- **Processing, what a card says:** every kind of work says one thing it is doing: working (on which photo, how fast, the
  time left), paused, up to date, finished with photos that couldn't be done, may be stuck (and why), or waiting, and for
  what: its hours, its turn, a user's device that took it over, previews still being built, the next try of what failed,
  originals this server doesn't have. The bar measures what can be done here, so it is full when nothing is left to do.
  Below it are the photos that aren't done, in three lists that open: **couldn't be done** (each with the reason, how
  often it was tried and when it is tried next), **waiting for something**, and **skipped**. A photo that fails is tried
  three times, further apart each time (ten minutes, then an hour), after the photos that haven't failed, and never holds
  them up; a model that doesn't work at all blames no photo and is tried again a little later. **Try again** and **Skip**
  work on one photo or all of them, **Skip the ones without an original** settles photos whose original isn't coming,
  and **Take up again** undoes a skip. A user whose device took a kind of work over and went away has **Continue here**,
  which gives it back to the server. Pauses, skips and failures are kept over a restart.
- **Processing ▸ Videos:** lighter copies of the library's videos ([docs/video.md](video.md#lighter-copies)). A switch
  turns them on for everyone (off by default) and a form sets the format (H.264, or HEVC for a Mac helper), the
  biggest size (as the video is, 1080p, 720p, 480p), the quality (smaller, balanced, better: a bitrate worked out
  from the picture's size and rate, about 5 Mbit/s at 1080p30 and 2.5 at 720p30 for Balanced), whether to keep only
  copies at least 15% smaller than the video, whether a Mac helper may make them and whether the server may when none
  does. The panel shows how many videos are done of how many, how many are left with the time that takes at the
  pace so far, what is being made now, the originals' size against the copies' and what they saved, the helper
  ("none has asked yet" or when it last did), the videos that couldn't be made with the reason each, and **Pause** /
  **Resume**, **Encode existing videos now** (makes the copies again that were made with other settings) and **Make them
  all again**. With nothing to make them (no helper has asked, the server's own encoding off) it says it is waiting for a
  helper, with a button that lets this server make them.
- **Storage:** the disk holding the data folder (used and free), how many photos and videos the users have (and, once the server
  keeps lighter copies of videos, the originals' size, the copies' and what they saved), storage used by each user (as above; hover a name for
  the split), and photo-file clean-up
  (**Check for unused files** = `gc --dry-run`, then **Remove files** = `gc`).

**First run:** while no user is an admin, the server prints a one-time **setup code** to its log
(`docker compose logs lightcraft`, or the terminal running `serve`). The admin page asks for it before it creates the
first admin, so a server that is already on the internet can't be claimed by whoever finds it first; ten wrong codes
replace it with a new one (logged again). Already have users? `lightcraft-server user admin ann on` (or
`user add NAME --admin`) instead.

Admins sign in to the page with their user name and password. That opens an admin session of its own (not a device:
it can't sync, and a device token can't manage the server). The page keeps it in a cookie (`lc_admin`: `HttpOnly`, so
no script can read it, `SameSite=Strict`, and `Secure` behind an HTTPS proxy), so closing the tab or the browser doesn't
sign you out. **Keep me signed in** (on by default; turn it off on a computer you share) keeps the session for 30 days
after you last used it, up to 180 days after you signed in, and across restarts of the server (`<data>/admin-sessions.json`
holds a hash of each kept session's token, never the token, and is readable by the server's user only). Without it, the
session ends with the browser, after two hours without use, or when the server restarts. Sign Out ends a session at
once; a new password for the admin (from the page or `user passwd`), or no longer being an admin, ends all of theirs
(the browser that changed its own password stays signed in), and an admin keeps at most 20 kept sessions (signing
in on a 21st browser ends the one used longest ago). A request that changes something must carry the header
`X-LightCraft-Admin` when it signs in by cookie, which a form on another site can't send. Scripts and native
(non-Rust) frontends send the token `POST /api/admin/login` answers with as a bearer instead, and need no header.
An admin is also an ordinary user with a library of their own.

The data folder, the listen address and the domain are deployment settings, so the page shows them but doesn't change
them: `--data` / `LIGHTCRAFT_DATA`, `--listen` / `LIGHTCRAFT_LISTEN`, and the domain in the reverse proxy
(`LIGHTCRAFT_DOMAIN` with the compose file). Its JSON API is under `/api/admin/` (`apps/lightcraft-server/src/admin.rs`).

A native (non-Rust) frontend can offer the same console as screens. It calls the same API through the engine host
(`host.admin.*`, [engine-host.md](engine-host.md)) and asks for the admin password itself, since the Sync sign-in is a
device's.

### Storage limits

An admin can limit what the server keeps for a user, as a family plan's share of a cloud service: admin page ›
Users › the user › **Storage limit**, or `lightcraft-server user quota ann 200G` (`off` lifts it). What counts is
what the server stores for them: the originals their devices upload, smart and small previews, and photos visitors
add through their [album links](#share-an-album). **Library folders don't count** (they are the admin's folders,
read in place).

- An upload that would go over the limit is refused (`507`, with how much is used of how much): a device keeps the
  photo and tries again later, as after any failed upload (the sync popover says why); a visitor's form says the
  album's owner has no room left. Nothing already on the server is deleted.
- Devices are told the limit (`GET /api/usage` → `quota`): **Settings ▸ Sync ▸ Storage** shows "x of y used", and
  warns at 90 %.
- The smallest limit is 16 MB. Without one (the default) a user may fill the disk.

## Search by description

The server can also search each user's photos by what is in them, so the web build, iOS and other
computers need no model: `GET /api/search?q=…` (and `GET /api/search/similar?id=…` for the photos like one), an index of vectors per user that devices may add to, and the admin
page's **Processing** search switch (or `lightcraft-server model download --accept-licences`) to install the model (about 1.5 GB,
loaded on first use, ~1.9 GB of memory while loaded). `lightcraft-server model disable|enable [--text]` are the switches from a shell. It can also read the text in photos (`model download --text`) and, for a user an admin allows
(`lightcraft-server user faces NAME on`, after `model download --faces`), find the people in their photos for devices to
name. Routes, privacy and limits: [`search-people.md`](search-people.md).

## Library folders: photos already on the server

A self-hosted server usually sits next to the photos: a NAS share, a backup disk, folders of past years. An admin
can make such folders a user's **library folders** (admin page › Users › the user › Library folders, or
`lightcraft-server folder add ann /photos/ann --name Photos`). The server reads them in place:

- **Nothing in them is copied, moved or changed.** Mount them read-only (`-v /srv/photos:/photos:ro`). The server
  keeps only the previews it builds and an index (`folders.json`); a photo's original is sent to a device straight
  from its folder, when the device asks for it (Download Originals, or keeping originals on the device). A folder
  can be made **writable** (below); the photos themselves are still never opened for writing.
- **Every photo there joins the user's library** like any other: on every device, in All Photos, in searches and
  smart albums, in any album (albums stay virtual: a photo can be in many, its file stays where it is), editable
  (edits are kept in the library, never written to the folder).
- **Devices show the folders** in the sidebar under **Server Folders**, with how many photos each holds: a click
  shows a folder's photos (and those of the folders in it); right-click it to create an album from it, make it
  available offline or download its originals. Info shows each photo's place on the server.
- **XMP sidecars are read** when a file is found: ratings, flags, colour labels, title, caption, keywords and
  Lightroom (Camera Raw) edits from `IMG_0001.xmp` (or a raw's own XMP), as an import reads them. A sidecar that
  changes later (the photo was edited again in Lightroom) is read again by the next scan, without reading the photo
  file again: what it states replaces the photo's values on every device (fields it doesn't state are kept), as
  Read Metadata from File does. Edits made on a device stay until the sidecar changes. The index keeps each
  sidecar's time; an index written by an older server only notes them on its first scan. Lightroom's crop is on the
  file's stored image, so the scan reads the file's orientation with it (on a re-read only when the crop needs it): a
  photo the camera turned keeps its crop on the edge Lightroom cut. Photos imported from Lightroom sidecars before
  2026-10-10 are repaired once by the first scan of a newer server (`lightroom_repaired` in the index,
  `sidecar::repair_op`): a custom white stored without its scale (read since as 6500 K = as shot, a strong blue or
  orange cast) and a crop taken in the shown frame are replaced by what reading the sidecar gives today, each only
  while it is still exactly what that import wrote, so changes made since stay.
- **Writable folders (opt-in, per folder).** An admin can let the server write in a library folder (admin page ›
  the user › Library folders › **Writing**, or `lightcraft-server folder writable ann Photos on`; add
  `--writable` / `--imports` to `folder add`). The folder must be mounted read-write, writable by the server's user
  (uid 10001 in the image; `:rw` in the compose file); the server tries a file before it says yes, and the admin
  page shows when a folder that should be writable isn't. Three things then happen, and nothing else:
  - **XMP sidecars:** when a device changes a photo in such a folder — rating, flag, colour label, develop settings,
    title, caption, keywords — the server writes its `.xmp` a few seconds later, beside the photo, merged into one
    that's there (the same file, naming and merge as the desktop app's *Automatically Write Changes into XMP*; a
    raw+JPEG pair shares `IMG_1.xmp` for the raw and `IMG_1.JPG.xmp` for the JPEG). Lightroom and other programs
    see the edits. If another program changed that sidecar since the server last read it, the server doesn't
    overwrite it: it reads it first (a scan is started), and what that program wrote wins; the next change goes out.
  - **Companion files:** a device can send a file that goes beside a photo, an XMP sidecar or an edit file such as
    `IMG_1-Edit.tif` (`PUT /api/companions/<content hash>?name=<file name>`; the Lightroom import does). The server
    keeps it under `blobs/companion/<hash>/` and puts it beside the photo, never over a file that is there; a photo
    in no writable folder keeps the file until it is filed into the imports folder.
  - **Uploads are filed here, if it is the user's imports folder** (`--imports`; one per user; implies writable).
    A photo a device uploads would otherwise live in the server's own store (`blobs/original`, not a place you
    browse). In an imports folder it becomes `<folder>/<year>/<yyyy-mm-dd>/<name>` (by capture date, else import
    date; a name already taken gets `-1`, `-2`…, never replaced), is the photo's place on the server like any
    library-folder photo, and the server's own copy is deleted once that's recorded. The file is copied under a
    temporary name and linked into place; if the server stops in between, the next scan recognises the file by its
    content. Previews stay in the server's store.
- **Scans** run when the server starts, every 15 minutes (`--scan-interval`), when a folder is added and on demand
  (the admin page's **Scan for changes**, `lightcraft-server scan`). Files whose size and time didn't change aren't read
  again, and neither are the ones that couldn't be read, until the server restarts. The admin page's **Rescan
  everything** (`POST /api/admin/users/{name}/rescan`) reads every file again, changed or not, and tries again the ones
  that couldn't be read: it finds a file whose content changed but whose size and time didn't, and it takes as long
  as reading the whole library. A file with the content it had leaves its photo, edits and sidecar as they are.
  - a new file becomes a new photo, with smart and mini previews built on the server (`LIGHTCRAFT_PREVIEW_THREADS`),
    in the order the scan found the files — except a photo a device is showing and doesn't have a preview of yet:
    asked for, its previews are built before the rest (see [Photos on a device](#photos-on-a-device)), so what a phone
    shows doesn't wait for the rest of a big library's previews;
  - a file that moved or was renamed keeps its photo, edits and albums (same content, its old place gone);
  - a file changed in place keeps its photo and edits and gets new previews;
  - a copy of a file is a photo of its own;
  - a file a device had uploaded already becomes that photo's place on the server, not a second photo, and a device
    never uploads a file the server has in a folder.
- **Files cut short.** A copy or download that stopped part-way keeps the start of a photo and loses its end. It
  still opens (a raw shows its camera JPEG, a DNG or CR2 develops what is left), so it looks wrong rather than broken.
  The admin page's **Check files** (the user › Library folders, `POST /api/admin/users/{name}/check`, or
  `lightcraft-server check [NAME]`) checks every original of the user, in their library folders and in the server's
  store, from each file's structure, reading only its headers: every box of a CR3 / HEIC / MP4 / MOV and every strip
  and tile of a DNG / CR2 / NEF / ARW / TIFF must end inside the file, a JPEG / PNG / GIF must end with its end
  marker, a WebP or PSD must be as long as it says. It lists each damaged file with what is missing and its photos,
  as a CSV too, and changes nothing; copy those files again from a whole copy, then scan. The last report stays in
  the user's folder (`integrity.json`). A JPEG that ends in zeros passes (some phones write them so, and they decode
  whole), even if a download stopped in a run of zeros. Measured on one library: 1,424 of 148,393 files cut short.
- **A scan never takes anything away.** A file that disappears keeps its photo (its original can't be downloaded
  until it's back); a library folder that is missing, or empty when it had photos (an unmounted disk), is skipped
  and shown as such on the admin page. A photo removed from the library on a device isn't added back by the next
  scan (unless its file changes). Removing a library folder keeps its photos in the library.
- **Names you choose are skipped too** (admin page › the user › Library folders › **Skipped names**, or
  `lightcraft-server folder ignore ann '*.fcpbundle' 'Proxy Media'`). A pattern is one file or folder name, not a
  path: `*` stands for any run of characters, `?` for one, capitals don't matter, and anything inside a skipped
  folder goes with it, so `*.fcpbundle` leaves out every Final Cut Pro bundle (and its `Original Media`) wherever it
  is. The list belongs to the user and covers all their library folders; the next scan (started when it is saved)
  uses it. Photos already read from a name that is skipped now stay in the library with their edits, their files
  showing as missing, as with any file that disappears; take the name off the list and they are found again.
- Hidden folders and NAS bookkeeping (`@eaDir`, `#recycle`, `#snapshot`, `$RECYCLE.BIN`…) are skipped, symbolic
  links aren't followed, files larger than 2 GiB aren't read (a TIFF is, in part: its tables, small values and first image, so a Photoshop file whose size is mostly layers imports; the limit is 64 GiB), and every file is decoded under a guard: a damaged
  one is reported, never fatal.

## Connect your devices

Every client needs the same three things: the **server address** (`https://photos.example.com`, or
`http://machine-name:8080` on a tailnet), a **user name** and its **password**, as added on
[the admin page](#the-admin-page) or with `lightcraft-server user add`. The password goes to the server once; the
device gets its own token (kept in the library's `sync.json`), which revoking the device (admin page or
`lightcraft-server device revoke`) or [Sign Out](#signing-out) ends. A bare `photos.example.com` means `https://photos.example.com`;
a bare address at home or on a tailnet (`localhost`, a private or Tailscale IP address, a one-word name such as `nas`,
`*.local`, `*.lan`) means `http://` (type `https://` to say otherwise).
The device is listed on the server under the computer's name (`$LIGHTCRAFT_DEVICE` to choose another).

| Client | How |
|---|---|
| Desktop app | **Settings ▸ Sync** (or click the cloud icon in the top bar): server, user, password, **Sign In** |
| Browser | open the server's address: the server serves the web build, and Settings ▸ Sync has the address filled in; a web build hosted on another site works too ([below](#a-web-build-on-another-site)) |
| Command line / agents | `lightcraft-cli run --library DIR sync.signIn server=… user=… password=… sync.now wait=true` |
| iOS (spike, [ios.md](ios.md)) | **Settings ▸ Sync**, as on the desktop; the library is kept in the app's Documents folder |

Users and devices are managed on the server: on [the admin page](#the-admin-page) or from its command line
(`user add / passwd / admin / remove / list`, `device list / revoke`, `gc`; see the table above).

### The address for another device is not `localhost`

`localhost` and `127.0.0.1` name the device you type them on, so they reach a server only when it runs on that same device.
An iPhone, an iPad or a second computer given the address a Mac shows for its own server (`http://127.0.0.1:8080`) looks for
a server on itself and fails with `Can't sync: can't reach the server: Connection refused (os error 61)`. Such a device needs:

- **The server computer's address on the network**: its IP address (`http://192.168.1.23:8080`) or its name
  (`http://studio.local:8080`, the local hostname of a Mac), with the port the server listens on.
- **A server that listens on the network.** `serve` listens on `127.0.0.1` unless told otherwise
  (`--listen 0.0.0.0:8080`; `install` and the Mac app's *Allow other devices on the network* in Settings ▸ This Mac's
  Server, then *Apply and Restart*, do this; a Docker container publishes it with `-p 8080:8080`). macOS and Windows may
  ask once to allow incoming connections: allow it, or allow the port in the computer's firewall.
- **The same network** (the same Wi-Fi, or the same tailnet). A guest Wi-Fi that keeps devices apart, a VPN that sends
  all traffic elsewhere, and mobile data cannot reach a home address. Away from home, use a tailnet address or an
  `https://` address ([TLS](#tls-a-reverse-proxy-or-a-private-network)).

[self-hosting.md](self-hosting.md#the-address-for-another-device-is-not-localhost) has the steps in order.

### Finding a server on the network

A server that listens on a network address announces itself over mDNS (Bonjour) as `_lightbites._tcp.local.`, so a
client on the same network can list it without a typed address
([self-hosting.md](self-hosting.md#devices-find-the-server-on-their-own) says how to turn it off and where it can't work).
The instance name is the name to show (this computer's, or `--name` / `$LIGHTCRAFT_NAME`). The TXT records:

| Key | Value |
|---|---|
| `v` | `1`: the version of these keys. A client reads only a version it knows; new keys are added without bumping it. |
| `host` | The server's own host name, `<product>-<six hex digits>.local` (the digits are kept in `<data>/server-id`). |
| `port` | The port it listens on. |
| `ver` | The server's version. |

A client builds `http://<host>:<port>` from `host` and `port`, takes only a `<label>.local` host name (letters, digits and
hyphens) and a port from 1 to 65535, and shows the address next to the name before the person signs in: anything on the
network can announce anything. Records live two minutes, so a server that is gone without a goodbye leaves the list soon.
Nothing is announced for a server that listens on `127.0.0.1` only or runs in a container (set
`LIGHTCRAFT_DISCOVERY=on` for host networking, `off` to never announce). The apps that browse for it are the native
(non-Rust) frontends; the desktop (egui) app has no list yet.

### When the server's address changes, or it has two

`sync.setServer {server?, fallback?}` changes the address a signed-in library syncs with, without signing out: the user,
this device's token, the library and what waits to be sent stay. If the address is a different server in fact, it doesn't
know the token and signs the device out, and signing in again as the same user goes on. `fallback` is a second address of
the same server (a local one at home, an external one away; empty removes it). When a request to the first gets no answer
(no connection, not an HTTP error), the next ones go to the second; the first is tried again after five minutes, or at
once by setting it again. Signing in again may use either address. `sync.status` has `fallbackServer` and `onFallback`.

### A web build on another site

The server serves the web build itself, at its own address, and that needs nothing more. A web build hosted somewhere
else (a static host or CDN) can sign in to the server too, if the server is told that site may call it from a browser:
`lightcraft-server serve --cors-origin https://photos-app.example.com` (once per site, or `$LIGHTCRAFT_CORS`). Then
type the server's address in Settings ▸ Sync on that site. Two things stay the browser's own rules: a page served over
`https://` can only call an `https://` server (no `http://` on a home network), and the library and sign-in live in
that site's browser storage, so each site is a separate device. The admin page is never callable from another site.

## What happens at sign-in

- **The first library** signed in to an empty server **uploads itself**: every photo's original, a smart preview
  (≤ 2560 px, ~1 MB) and a mini preview (≤ 512 px) built on this device, then the whole catalog. A library holding
  only the demo photos uploads nothing: the empty server library replaces them.
- **Other devices sign in from a new, empty library** (Settings ▸ General ▸ Open Library… → a new folder, or a fresh
  install: the iOS and web apps start that way) and get the server's library. A new library holding only the demo
  photos counts as empty (the server's library replaces them). It fills in page by page (2,000 photos at a time,
  compact and gzipped: measured at ~63 bytes a photo for a mostly unedited library, against ~3.4 KB written whole): photos show and their previews download as they
  come, Sync status says how far it got, and quitting carries on where it was the next time (the read starts over
  only if the server has dropped the copy it was serving, e.g. after a restart; changes made meanwhile are kept).
- **A library that already has photos signed in to a server that has some too** is two libraries that never met: their ids mean different photos, so nothing
  syncs until you choose ([below](#when-this-library-and-the-servers-both-have-photos)), or tick *Combine with the photos already on the server* in Settings ▸ Sync (or
  `sync.signIn … merge=true`) to merge at once. A merge never removes anything on either side:
  - photos are matched by what they are (the content hash of the file), not by number — each library numbered its own;
  - a photo on both sides stays the server's and gets what this library added to it (rating, flag, label, edits,
    metadata, versions); where both changed the same value, the server's stays;
  - photos only here are added (with their virtual copies), with their albums, smart albums and stacks; an album with
    the same name in the same place on both sides becomes one album with the photos of both;
  - the changes are made on top of the server's library like any edit, so they reach every device, and the photos'
    files upload as usual. What belongs to this device alone — where its files are, History, Local folders — is kept.
  Merging again changes nothing.
- **Signing out** sends what is left, signs the device out on the server and removes the account's library from this
  device ([below](#signing-out)); signing in again as the same user brings the library back from the server, and another
  user starts from an empty library of their own.
- **File ▸ Pause Syncing** stops talking to the server until resumed; **File ▸ Sync Now** pulls at once. With the app
  in front and a server that [holds pulls](#held-pulls), another device's change arrives the moment it lands, and the
  device asks about every 26 to 30 seconds whatever happens. Otherwise (an older server, the app in the background, a held pull that failed)
  it pulls every 5 seconds while changes come or go, less and less often once nothing has moved for half a minute, down
  to every 30 seconds after three quiet minutes; and in both cases at once whenever the window comes back to the front,
  a change is sent, or a photo shown on two devices is edited on the other (a request every few seconds kept a phone's
  radio awake for as long as the app was open).

### When this library and the server's both have photos

Signing in asks (on a phone a page, on a computer a window: **Sync This Library**; *Decide Later* puts it off) what to
do. It shows both libraries' sizes and how many photos both have (the same file). Nothing is pulled, pushed or
uploaded while it waits — the cloud button is amber with a `!`, and its popover, Settings ▸ Sync and
`dialog.syncChoice` offer the choice again. Closing the app doesn't lose it: the next launch asks again. The choices
(`sync.resolveConflict {choice}`; the answer says what happened):

| Choice | What it does |
|---|---|
| **Add this library to the server's** (`upload`) | This library's photos, edits, ratings, keywords, versions, albums, folders, stacks and colour-label names are **added** to the server's library under new ids of this device, and the server's photos come here. Photos both libraries have (same content hash) are kept **once**, as the server has them: where this library knew something the server's copy lacks (a rating, a flag, a colour label, edits, a title, keywords, versions) it is filled in, where both have a value the server's stays. Albums and folders with the same name in the same place are one album (this library's photos are added to it); smart albums keep their rules, pointing at the joined library's albums. Stacks carry over when all their photos did and none is stacked on the server. The originals then upload in the background, as after any import. |
| **Use the server's library instead** (`useServer`) | This library becomes the server's. This library's photos leave the library (their files on this computer are never touched, deleted or moved — copies that import made inside the library's `Originals/` folder stay there too, where the safety copy below points at them) and its edits are gone from the library — see the copy below. |
| **Don't sync** (`cancel`) | Signs out; this library stays as it is. To keep two libraries apart on a computer, open a new, empty library (Settings ▸ General ▸ Open Library…) and sign in from there. |

Before either of the first two changes anything, **a copy of this library's catalog is kept in its folder**
(`catalog-before-sync-<time>.snap`, never overwriting an earlier one). It is a `catalog.snap`: put it in an empty folder
under that name and open the folder as a library to get this library back, photos, edits and albums as they were.
If the copy can't be written (full disk) nothing changes and the choice stays open.

Joining adds photos, it never removes any: nothing of either library is deleted by it, and the server's wins only
where both have a value for the same photo. It is one-way (a library joined to the server's can't be separated from it
again, except by [signing out](#signing-out), which removes it from this device); other devices see the new photos like
any others.

### Signing out

As in Lightroom, the library on a device belongs to the account it is signed in to: signing out waits until everything
has reached the server, then removes the library from the device, and the next account signs in to an empty one. Two
accounts' libraries never meet on a device. **Settings ▸ Sync ▸ Sign Out** (`sync.signOut {confirm: true}`) asks first
("this removes the library from this device; it stays on the server"), then:

1. **It waits for what is left.** The cloud button, its popover and Settings say *Signing out* with the changes and the
   photos still to send (`sync.status` → `state: "signingOut"`, `leaving`, `unsent`, `refused`), and the activity stack
   has a row, *Finishing sync before signing out*, with ✕. Edits made meanwhile are sent too; no photo files are downloaded. It
   ends when the queue of changes is empty, every original the server lacks has been uploaded (one the server says is
   not the file its hash names is reported, not waited for), the shared presets and settings and album links have
   settled, and no import, scan or other work that adds photos is running. A server that is away or full, a storage
   limit, or a photo whose file is missing keeps it waiting: the status says why, LightCraft keeps trying, and Sign Out
   Anyway ends it.
   **Cancel Sign Out** (`sync.cancelSignOut`, the popover's button, or the row's ✕) stays signed in and removes nothing.
2. **The device signs out on the server** (`POST /api/logout`): its token stops working and it leaves the admin page's
   device list. (It is best effort: with the server out of reach at that moment the library is emptied all the same, and
   the device stays listed there until an admin signs it out.)
3. **The library is emptied for the next account:** the catalog and its journal, the queue of unsent changes, the sync
   state, user presets and the other synced documents (export, metadata, filter and curve presets, label and keyword
   sets, LUT profiles that synced (a `.cube` over 7.5 MiB never does, and stays), the import defaults that don't name a
   place), the files sync made (`sync/originals`, the default
   `Smart Previews` folder, the face-scan files) and everything the screens were showing. Never touched: the copies
   import made inside the library (`Originals/`), a previews folder you chose, the files you imported from, the folders
   you browsed in place (Local folders: they were never on the server), `catalog-before-*` copies, and the account's
   library on the server. Settings ▸ Sync's *On This Device* options go back
   to their defaults.

Signing in as the same user brings the library back from the server like on any new device; another user gets their own.

**Sign Out Anyway** (while it waits, or `sync.signOut {force: true}`) doesn't wait: the library is emptied at once, so
what hasn't been sent is lost, and asks first for that reason. When the library is a folder (not a browser's), a copy is
kept first, whether or not anything was unsent (a server that was set up again, or signed this device out, can't say):
`catalog-before-signout-<time>.snap` (a `catalog.snap`: open its folder as a library, as for the choice above) with
`presets-before-signout-<time>.json` and `prefs-before-signout-<time>.json`; if the copy can't be written, nothing is
removed. A command can't wait for the server's answer, so this way doesn't tell it: the device stays listed there until
an admin signs it out.

A server that signs the device out meanwhile (the device revoked on the admin page, the account removed: any request
answered `401`) never turns the wait into a removal: the library stays as it is, signed out. Settings ▸ Sync then offers
**Remove Library from This Device…** next to the sign-in form: sign in again as the same user to go on, or remove the
library (the same as Sign Out Anyway) to sign in as someone else. A library that never joined the server's (a choice
still waiting, a sign-in that failed) has nothing of it there to lose: it signs out at once and keeps its photos.

If LightCraft quits while it waits, the wait goes on at the next launch; if it quits while the library is being
emptied, the next launch finishes the job (`sync.json` carries a marker) before the library opens, and a sign-in
before then finishes it first, so one account's photos are never sent to another.

- **Desktop, the iOS app (egui) and the browser:** the question is inline in Settings ▸ Sync (on a phone, on its page);
  the browser also deletes the account's preview files from its storage (the originals it holds stay, as imports do).
- **Command line, MCP, control channel:** `sync.signOut confirm=true` returns at once with `state: "signingOut"`;
  in the command line `wait=true` keeps the process running until it is done, or until nothing more can be sent (the
  server away or refusing: the reply says `signingOut` and the status says why; run it again to go on)
  (`lightcraft-cli run --library DIR sync.signOut confirm=true wait=true`). Without `confirm` (or `force`) a library
  that joined an account's refuses, and says why.

## The sync status popover

The **cloud button** — in the top bar on a computer, next to Select and "…" on the phone's grid — shows how syncing
stands (blue and turning while it works, amber with a red `!` on a problem, a choice waiting, signed out or saving
trouble) and opens, as Lightroom's cloud does, a panel (`view.syncStatus`, File ▸ Sync Status):

- **Where it stands**, at the top: up to date, syncing, paused, signed out, signing out (what is left to send), can't
  sync (with the last error, kept in full and wrapped), or the choice above, with the server's address under it. A
  library that never synced says how to start (**Set Up Sync…**); signed out offers **Sign In…**, a choice waiting
  **Choose What to Do…**, signing out **Cancel Sign Out**.
- **This device:** loading the server's library, changes waiting to go, **photos being uploaded** and **files being
  downloaded** with a bar and "12 of 56" (counted since the queue was last empty), and the names of the ones moving
  now; files that couldn't be sent or received.
- **Server:** what the server is doing for this library — scanning its library folders (listing, reading new
  photos: how many of how many, time left), building previews (of library-folder photos and of originals devices
  uploaded), making lighter copies of videos, indexing photos for search, reading the text in them, finding people, or that it has nothing to do
  (and when the folders were last scanned); files or folders in the library folders it couldn't read (listed on the
  admin page). Asked of `GET /api/activity` every 2 seconds, only while the panel is open.
- **Other devices:** what the account's other devices are working on, a section for each device that has work
  running (see *Work on your other devices* below).
- **Storage:** what the library takes on the server in all (what the server keeps of it, plus the photos read in
  place from library folders), as a share of its disk with what is left free, and how much of the total is those
  photos.
- **Pause / Resume**, **Sync Now** and the gear (Settings ▸ Sync), always at the bottom: when the server has a lot
  to do on a small screen, the sections between the status and the buttons scroll.

Each section is a rounded card with a row per piece of work; a server whose disk is almost full, and changes that
can't be saved, are warnings above them.

The numbers say how many, not which. `sync.queue kind=changes|uploads|downloads [offset] [limit]` lists the photos
behind each of them, a page at a time (100, at most 500): `total` of them in all (the number `sync.status` gives as
`uploads` or `downloads`; for `changes`, the records with changes waiting, where `changes` counts the changes
themselves, `pending` in `sync.status`) and `items` of `{kind, id, name, what, running}`. A change is listed by the record
it is about, with every value of it that is waiting (a photo's `rating` and `develop`, an album's `add`), in the order
they will be sent; a transfer by the photo and the file moving (`original`, `smart preview`, `preview`, `building
previews`), the ones moving now first.

The same numbers are the `sync.activity` command (`lightcraft-cli run --library DIR sync.activity refresh=true`, MCP,
control channel) and part of `sync.status`; `ui.inspect` and `ui.widgets` list the popover and its parts (`icon:cloud`,
`actions:syncStatus`, `section:syncDevice`, `section:syncServer`, `section:syncStorage`, `banner:serverDisk`,
`button:syncPause`, `button:syncNow`, `button:syncSettings`, `button:syncStatusPrimary`).

## Photos on a device

Each device keeps the **whole catalog** (it's small) and **downloads pixels as needed**, by content hash:

**A raw one device shows from a DNG its own decoder developed** (`photo.attachDecoded`): the server and the other devices get the DNG;
the raw stays on the device that has it. The photo's `dng_origin` says which raw it was, so the same raw imported on another device
joins that photo instead of being a second one ([apple-raw9.md](apple-raw9.md), card #1126).

**Two content hashes (HB-532).** A file hashed from HB-532 on gets XXH3-128 (`lightcraft_preview::content_hash`, the
reference function: `xxh128sum` prints the same 32 hex digits); every photo hashed before keeps its SipHash-1-3 hash
forever, so nothing is hashed again, renamed or rebuilt. Both are 32 hex digits, and every check of a file against a
stored hash takes either: the server's check of an upload, a device's check of a download, the copy check after an
import, Find Missing Photos, a web backup. A file the library already has keeps the hash it has there
(`lightcraft_preview::KnownHashes`): when a file has the size of a photo in the library, it is hashed the old way too
and takes whichever hash a photo has, so a file is always found and only a size match costs the second hash. While
signed in to a server that doesn't say it checks the new hash (the `hash` field of the answer to `GET /api/ops`: 2 from
HB-532 on; also before its first answer), new files get the old hash, as that server checks uploads only against
it. An older app can't download an original an updated device added (its check knows only the old hash; previews
show). When a library joins a server's, a photo here and one there of the same size under different hashes have
their file here hashed both ways: the same file is one photo, the server's, with what this library knew about it. The
web app keeps giving new files the old hash (its browser storage is keyed by it).

| What | When | Used for |
|---|---|---|
| mini preview (≤ 512 px) | a photo whose original isn't here, when the grid or filmstrip shows it (the cells on screen first, then a screen either side; a cell that stays drawn keeps its place in the line however long the ones before it take, one scrolled past before its turn isn't downloaded) — or every such photo with *Download all small previews* | grid and filmstrip thumbnails, rendered here with the current edits (never stale) |
| smart preview (≤ 2560 px) | the photo you open, and everything **made available offline** | the loupe and editing until the original is here (offline: always), exporting at preview size |
| original | the photo you open (once its smart preview is here: the smart preview is an 8-bit proxy that bands when edited), **Photo ▸ Download Originals**, or every photo with *Store the originals of all photos on this device*; not in a browser | editing, full-size export, 1:1 |

- **A preview the server hasn't built yet** (a library folder it is still scanning, an original a device uploaded without
  previews): the server builds it before the rest of its queue and answers `404` with `{"previews": "queued"}`, and the
  device asks again after a few seconds (not a failed transfer: nothing is reported, and it isn't the minute a file the
  server doesn't have waits). `{"previews": "failed"}` is a file the server couldn't read; a plain `404` is a photo it
  has no original of. A `HEAD` only looks.
- **A face on a People card** of a photo none of whose previews is here comes from the server as a few KB of JPEG
  (`GET /api/faces/tile`, [search-people.md](search-people.md) → People), not from a whole smart preview downloaded for
  it. Only for an unedited, uncropped, upright photo of a user the server finds the faces of; the others, and a server
  that can't, leave the tile to the device and its previews, downloaded as for any photo shown.
- **Download all small previews** (Settings ▸ Sync, or `sync.allPreviews {on}`): the whole library browses offline.
  The setting says how many photos lack one and about how much they take (at what the server's small previews weigh
  on average; `sync.usage` → `previewsLeft`). Off, the default: a library of 200,000 photos costs only what you look at.
- **A size limit for downloaded originals** (Settings ▸ Sync ▸ Originals limit, or `sync.originalsBudget {mb}`): beyond
  it the originals used longest ago are deleted, and their photos are the server's again (previews stay; Download
  Originals brings one back). Never an original the server doesn't have, one that is open or selected, or one kept
  available offline, and nothing at all while *Store the originals of all photos on this device* is on. The folder is
  checked about once a minute and when a download lands. No limit is the default. Every photo you open adds its original, so set one on a device with little room. A clip
  is the exception: paging onto one brings only its previews, and its original comes once the frontend asks for it
  (`sync.downloadOriginals`, when the clip stays on screen or plays), so paging past clips downloads none of them.
- **A size limit for smart previews** (Settings ▸ Sync ▸ Smart previews limit, or `sync.smartBudget {mb}`; `sync.status` →
  `smartBudgetMb`): the smart previews of photos **not** made available offline take at most 5 GB (about 5,000 photos)
  until it is changed; `null` is no limit. Beyond it the ones used longest ago are deleted down to nine tenths of the
  limit. A photo that loses its smart preview keeps (or gets) its small one for the grid, and its smart preview
  downloads again when it is opened. What is available offline neither goes nor counts, and what is open, beside the open
  photo or selected stays. A preview goes only when it comes back by itself: that of a photo of the server's, or of one
  whose original is in the library's folder and on the server. Previews of files kept elsewhere (a drive that may be
  unplugged, the photo library) and those Build Smart Previews made are left alone. The folder is measured in the
  background, after opening the library, when the limit or what is kept offline changes, and once as much has come as
  there was room for.
- **Make Available Offline:** right-click an album (✓ marks it in the sidebar), or **Photo ▸ Make Available Offline**
  for selected photos: their smart previews stay on the device, so they open and edit without a network.
  `photo.makeAvailableOffline {ids, on: false}` on a photo that an offline album holds leaves just that photo out of the
  album's copy (the album switched off and on brings it back); a photo kept by itself and by an album stays until both
  are off. An album can keep its photos' originals here too, those it
  gains later as well (`album.makeAvailableOffline {originals: true}`, *Everything, Including Originals* in the album's
  menu; without it, *Smart Previews Only*), and so can photos kept by themselves (`photo.makeAvailableOffline {originals:
  true}`); the choice is the album's, and `sync.status` → `offlineOriginals` lists the
  albums that keep their originals, so a menu can tick the one each album has. All of it is this device's own choice, in
  the library's sync settings (`sync.json`): not an edit, so not undone, and not sent to other devices.
- **How the offline downloads stand:** `sync.offline` says it per offline album, and for the photos kept by themselves
  as one row (`photos`): the photos it holds (`total`), how many have all that is kept of them here (`done`: the
  original too where originals are kept), and where the others are. A photo is here, on its way (`downloading`,
  `queued`, `building`: the server is making its preview) or has a reason: `notUploaded` (the device that has the file
  hasn't sent it), `cantPreview` (the server can't read the file; its original is fetched instead when the server has
  it), `noSpace` on this device, `damaged` (what came isn't the photo's file) or `failed`, with the last `error`. None is
  ever just left out. `connection` says whether the server answers at all, `speed` how fast files arrive, and `ready` /
  `waiting` / `originals` list the photos themselves, for a native frontend's album rows and photo marks. It walks every
  photo kept offline: ask when the sync state moves, not every frame; `sizes: true` adds what each row takes here.
  `sync.offlineItems` lists the photos that aren't here, with why, a page at a time.
  - `sync.offlinePause {album | photos | all, on}` has a row's downloads wait, across restarts too; a photo another row
    keeps, or the one that is open, still comes. `sync.offlineRetry` asks again now for what failed.
  - `sync.offlineRemove {album | photos | ids | all}` takes them out of offline use and deletes their files here:
    smart previews and downloaded originals the server has, never this device's own originals, the photo on screen, or
    what another offline album (or the photo kept by itself) still keeps. `preview: true` says how many files and bytes that
    is and changes nothing, for the question before it.
- **The photo on screen comes first:** what the open photo needs is fetched at once, ahead of everything queued: its smart
  preview (and small preview, whichever lands first is shown), then its original. It doesn't wait for a place: beside the transfers that run at once
  there are places only it may take, and with those taken a running download of another photo is stopped for it (an original goes on
  later from where it stopped). The photos beside it come next, then the rest. A frontend says what is on screen with
  `sync.opened {id, near: [ids]}`, and `{id: null}` when it closes; without it, the active photo is the open one,
  with none beside it. While one is open the view also holds its photos, in a library that isn't synced too: a photo flagged,
  rated or edited out of the filter, Picks or the smart album shown keeps its place until the screen closes, so the next
  photo doesn't take its page while the edits still go to it.
  While there is nothing to show of it, the sync summary's `preview` (`Session::sync_preview_status`) says whether it
  is `coming` or `building`, or why nothing comes: `notUploaded`, `cantPreview`, `offline`, `error`, `paused`,
  `signedOut`, `noSpace`, `failed`.
- **A transfer that goes quiet** (30 seconds without a byte either way) is given up and tried again: a connection that
  died without saying so would hold its place forever, and four of them stopped every download. A file that keeps
  failing is asked for less and less often, from one minute to ten; when the server can't be reached, from ten
  seconds to one minute.
- A downloaded original (`<library>/sync/originals/<hash>/<name>`) becomes the photo's file on this device only. It is
  checked against the photo's content hash before it is used, and a download that breaks off is continued, not started
  again (`<name>.part`); an upload that breaks off is continued from what the server kept.
- A native frontend can say where the open photo's original stands: *Loading original* with how much has arrived, *Original loaded* once it is here, or *Smart preview* while it can't come (paused, offline, a failed download). A clip's original comes only once the frontend asks for it (`sync.downloadOriginals`): until then the state is `onRequest`, and there is nothing to show. The state is the host's `sync.original` (`Session::original_status`).
- Photos whose original is on the server are not *Missing Photos*; Info says “Original on the sync server”.
- Photos you import on any desktop device are uploaded with their previews in the background.

### Originals kept where they are

With **Keep Originals Where They Are** on (`library.preferences {keepInPlace: true}`, saved with the library), photos
added from then on keep their original where the person already keeps it, and the library never holds or uploads a
copy of its own:

- **From the system photo library** (Apple Photos, opened by a native frontend with `photoLibrary.open`): the engine's
  copy goes to `<library>/Photos Cache/` instead of `Originals/`. Copies of photos that are left go once the cache is
  over 2 GB, least recently fetched first, and only once the photo's smart preview (built when an edited photo is
  left) can stand in for it. Opening such a photo again answers `needsFile`, and the file the frontend fetches again is
  checked against the photo's content hash and relinked (no undo step). These photos are never *Missing Photos*.
- **From a folder, added in place** (an import with Copy off, *Add to My Photos* from a browsed folder, Auto Import
  without copying): the photo stays where it is, and its changes are always written to its XMP sidecar beside it, as a
  browsed folder's are.
- **Sync:** such a photo carries an `origin` (`photos` with the asset's iCloud Photos cloud identifier, or `folder`,
  and the id of the device that added it; catalog format 14). Its record, edits and smart and mini previews go to the
  server; its original is never asked about nor sent, and signing out waits for its previews only. Other devices show
  and edit it from its previews, never try to download its original, and say where it is (`sync.original` →
  `{state: "preview", kept: {kind, cloud?, device?}}`). A device whose own photo library has the same picture (the same
  iCloud Photos) fetches it from there: `photoLibrary.wanted {id}` says which asset (`asset` this device opened it as,
  or `cloud`), and `photoLibrary.attach {id, asset, path}` hands the original over without changing what is shown.
- **An older server** (catalog format below 14) would drop the origin: while signed in to one, photos are added as
  before (copied, uploaded).
- Photos added before it was turned on, and photos copied into the library, are the library's as before.

### A library whose photos live in the photo library

`library.preferences {photoLibrary: true}` (saved with the library, for a native frontend that can read and write the
system photo library) makes the person's Apple Photos the home of every photo: its originals, albums, favourites,
ratings, captions and keywords. The library keeps the edits, and with them only the records of photos that have one or
say something Photos has no place for. Nothing is stored twice. It needs a saved library that is neither signed in to a sync
server nor keeps its photos in iCloud Drive (each of those is another home for the photos); asking for both is refused
with the reason.

The engine never touches the photo library. It decides what has to move and keeps what both sides last agreed on; the
frontend reads and writes (PhotoKit) and says what came of it. The commands:

| Command | What it does |
|---|---|
| `photoLibrary.state {limit?}` | What there is to do: photos to add, details to write there, edits to save there, assets never read, each with its `total`; and the frontend's own `token` (its place in Photos' history of changes, kept with the library) |
| `photoLibrary.outbox {limit?, after?}` | Photos added here (an import, a merge, a tethered shot) that have no asset yet, with what the frontend needs to make one: file, name, motion clip, favourite, rating, caption, keywords, albums |
| `photoLibrary.filed {id, asset, …}` | The asset was made: the photo is that asset from now on, and the library's own copy goes |
| `photoLibrary.pull {photos?, gone?, token?}` | What Photos says of these assets, and which its history says were deleted. Answers which photos changed, how many went, and what changed here instead (`push`) |
| `photoLibrary.pushed {photos}` | Those details were written there |
| `photoLibrary.wrote {id, look?}` | The edit with this `look` was saved in Photos (none: its edit there was taken off) |
| `photoLibrary.adopt {id, settings}` | An edit found in the asset's own adjustment data, newer than what this library has |

- **Favourite, rating, caption and keywords** go both ways. A favourite is a photo flagged as a pick. What changed on
  one side since the last agreement goes to the other, with no undo step; changed on both, Photos' wins, and keywords are
  merged. Keywords inside keywords go by their own name, as Photos has no hierarchy. A field the frontend can't read (an
  older system has no rating, caption or keywords) is left out, and stays this library's own.
- **Edits** are saved in the asset, rendered, with the develop settings in its adjustment data, so Photos shows the
  edited picture, *Revert* takes it back and another device (or an extension) opens the same edit. `look` names the
  settings that were written: one changed again since is listed again. An edit another app made in Photos is the
  frontend's to ask about, never replaced by itself.
- **Deleted in Photos:** an asset its history says is gone takes its record here with it. An edited photo's goes to
  Recently Deleted and is kept 30 days, as long as Photos keeps the asset in its own, and comes back with the asset, edit
  and all. Assets that are only out of sight (the person chose a few photos for the app) are never taken for deleted.
- **Added here:** the photo is the library's own, in `Originals/`, until Photos has it. One that Photos refuses stays
  there and is listed again, so nothing is lost in between.
- **iCloud** ([below](#icloud-apple-devices-without-a-server)) carries the edits and what Photos has no place for (a reject
  flag, a colour label, a title); everything else reaches the other devices with iCloud Photos. Turned off, the edits are
  this device's, but for those saved in Photos.

Tests: `crates/engine/src/tests_photo_library_home.rs`.

### How much space it takes

**Settings ▸ Sync ▸ Storage** shows what this library takes, refreshed while the page is open (**Refresh** asks
at once):

- **On the server:** the originals it keeps, smart previews and small previews (each with its file count), the
  **library folders** (photos read where they are on the server and never copied: LightCraft keeps only their
  previews, but they take that room too), the **total** of all those rows, and how much room the server's disk has
  left (the bar: this library, everything else, free). A library folder is drawn in the bar only when it is on the same
  disk as the server's data (a folder on another disk takes room there, not here); the total counts it either way.
- **On this computer:** the originals downloaded from the server, smart and small previews, the thumbnail cache,
  copies imported into the library, the catalog and edits, their total and the disk's free space. Photos you
  imported from folders on this computer stay where they are and aren't counted. The header says how many photos
  have only previews here.

The same numbers, in bytes, are the `sync.usage` command (`lightcraft-cli run --library DIR sync.usage refresh=true`,
MCP, control channel); `serverTotal` is the server's total. Disk space comes from `statvfs`, so it's missing only in the browser.

### Disk space: what can go from this computer

A native (non-Rust) frontend's Disk Space page breaks the same room down by what a person can do about it, with four commands (all of them
work on a library saved on a disk):

- `library.diskReport` → the library's folder, the total it takes, the disk, and `categories` (`id`, `files`, `bytes`, `path`, `action`):
  `originalsOnServer` (action `review`: copies imported into the library whose original the server has), `originalsUnsent` (`send`: the
  server does not have them yet, so they are the only copies), `originalsOther` (files in Originals that no photo uses), `downloaded`,
  `previews` and `thumbnails` (`clear`), `freeUpSpace` (`frontend`: the frontend's own temporary copies, in the library's `free-up-space`
  folder, which only it writes and removes), `otherCaches` and `catalog`.
- `library.releasable {limit?, offset?}` → the copies the server has, biggest first (`photos`: `id`, `fileName`, `bytes`, `kind`,
  `captured`, `path`), and their `total`. A photo is listed only when it was imported with Copy (it is not kept in place, a virtual copy or a
  stand-in), its file is in the Originals folder, and the server has confirmed its original (`sync.uploaded`).
- `library.release {ids}` (at most 5,000) points each photo at the server's original (`Op::Relink`, so it syncs like any edit of the
  library) and answers `released` (`id`, `path`, `bytes`: the files the library no longer reads, which the frontend removes, to the Trash
  where there is one) and `skipped` (`id`, `reason`). A photo is skipped when the server does not have its original, its file is not there, or
  its size is not the one the catalog recorded (it changed since it was added). The relink comes first, so a file left behind is only wasted room,
  never a photo without a file. Signed out, nothing is released.
- `library.clearSpace {what: thumbnails|previews|downloaded}` removes those files and answers `removed`, `bytes` and `failed`. Thumbnails and
  smart previews are made again; `downloaded` keeps what is offline, selected or in use and never a file the server does not have (the budget's
  eviction, `sync.originalsBudget`). Smart previews in a folder chosen in Settings (which another library may share) are not cleared.

## Share an album

Right-click an album in the sidebar ▸ **Share Link…**: choose when the link ends (never, a day, a week, a month, a
year), whether people can **download the originals**, whether they can **add photos**, and an optional **password**,
then **Create Link**. The server makes the link, `https://photos.example.com/s/<a long random token>`, and the app
puts it on the clipboard (`album.share id=… [expiresDays=…] [originals=true] [password=…] [upload=true]`, or the
dialog: `dialog.shareLink id=…`). Whoever has it opens the album in any browser — no account, nothing to install:

- **A timeline:** the album's photos by the day they were taken (oldest first), with the days it spans. Each photo
  opens on a page of its own, large, with the ones before and after it (**← →** step through them, **Esc** goes
  back: the page's one small script, allowed by its hash and nothing else). **Slideshow** goes through the album by
  itself, five seconds a photo, round and round (no script: the page moves on by itself).
- **The pictures are the photos as you have edited them now** (rendered on the server by the same pipeline an export
  uses, 400 px in the grid and 1600 px when opened), without their metadata (no location, no camera serial number):
  the pages show the day a photo was taken, nothing more. Edit a photo and the link shows the new version. The first
  visit builds the pictures (a few seconds each for large raws; the server renders one at a time by default,
  `LIGHTCRAFT_RENDER_THREADS`); they are kept after that.
- **Download originals** (if the link allows it): one by one, or the whole album with **Download All**, one ZIP of
  the original files as they are (streamed: no waiting for it to be made, its size known from the start).
- **A password** (if the link has one, 4 to 256 characters): the page asks for it before it shows anything, not even
  the album's name. The right one opens this link in that browser for 30 days (a cookie for this link only); wrong
  ones are throttled like sign-ins. The server keeps only the password's argon2id hash.
- **Add photos** (if the link takes them): a form under the photos, with an optional name. What a visitor sends
  becomes **your** photos, in this album, on all your devices — like a photo imported on one of them: its original
  kept by the server (or filed in your imports folder, if you have one), its previews built there, then indexed for
  search like any other. A file your library has already is that photo, put in the album; a file that isn't a photo
  or video the server can read is left out; the page says how many were added, left out, or in the album already. A visitor's name becomes the photo's
  Creator when the file names none. Up to 2 GB a file, 8 GB and 500 files at a time, and within your
  [storage limit](#storage-limits) — set one for a link you post somewhere public.
- **Link previews:** a chat app shows the album's name, its photo count and its first picture for the link (Open
  Graph). A link with a password shows none of that.
- The link can **end** after some days; the default is never, until revoked.
- Settings ▸ Sync ▸ **Shared Links** lists them, with what each allows, **Copy Link** and **Revoke** (`shares.list`,
  `album.unshare id=…`); an admin can revoke any user's on the admin page. A revoked, ended or unknown link is the same
  plain "not found", and guessing is throttled by address.
- Only plain albums can be shared (not folders or smart albums), and only the album's own photos are reachable through
  its link. A photo whose file the server doesn't have yet is left out of the page until it is uploaded.
- The pages ask search engines to stay away and carry their own styles; the link is the secret, so send it to the
  people you mean it for. Visitors can add photos only on a link that lets them; they can never change, remove or
  edit any.

## Exporting on the server

A phone can't always hold a full-size render in memory: a 48 MP photo takes about 2.9 GB to develop and encode, and
iOS ends an app that goes over its limit. A device that is signed in to a server with the photo's original can have
the **server render it**: it sends the photo's content hash, its develop settings and the export options
(`POST /api/render`, [`proto::Render`](../crates/catalog/src/sync.rs)); the server decodes the original, runs the same
pipeline and encoder as the apps, and sends the image back, which the device saves like any export.

- **When:** an export with `onServer: true` (the `app.export` parameter), or **automatically** when the export would need
  more memory than the device may use (`lightcraft_engine::memory::export_limit`: on iOS two memory budgets;
  elsewhere none unless `LIGHTCRAFT_EXPORT_MEMORY_MB` is set). Without a server that has the photo, such an export
  fails with a message saying how big it is and what to do (export smaller, or sign in), instead of the app being
  ended halfway.
- **Smaller exports never need it:** a DNG exported at half its size or less is read at about the size the export
  needs (an Apple ProRAW is binned while it is decoded), so a 4096 px export of a 48 MP photo takes about as much as one
  of a 12 MP photo.
- **What the server renders:** the edits and options the device sends. The metadata comes from the original's own
  EXIF and XMP; titles, keywords and location edits kept only in the device's library are not on the exported file.
  AI masks (subject, sky, people) travel with the settings, which store their segmentation, so they render the same.
- The server renders one photo at a time by default and tells a device that waits more than 45 seconds to try again.
- **A busy server is waited for.** The `503` (or a connection the server dropped) makes the export pause for the
  `Retry-After` seconds (at most 30 at a time, 5 without one) and ask again, for up to 15 minutes. The wait shows as a
  "Waiting for the server" row in the activity stack, and the export's ✕ ends it (`cancelled`). After the limit the
  export fails with "the sync server stayed busy for N minutes". `RenderWait`, `crates/engine/src/cloud_sync.rs`.

## What syncs, what stays on the device

| Syncs | Stays on each device |
|---|---|
| photos (added, removed, Recently Deleted, Hidden), ratings, flags, colour labels, label names | where the original is on this disk (renames and relinks of files), Local folders browsed |
| the Hidden password's hash and Blur Sensitive Photos (the `privacy` document, [`hidden.md`](hidden.md)) | whether Hidden is unlocked (it starts locked everywhere) |
| develop settings, versions (incl. automatic ones), capture time edits | edit **History** (each device keeps its own steps) |
| user presets (created or imported on any device, the web and iOS included; rename, move, delete, favourite) | favourites among the built-in presets, recent profiles |
| export, metadata and filter presets, curve presets, colour-label and keyword sets, LUT profiles (with their `.cube` files), the order of the develop preset groups, the import defaults that don't name a place | the watched folder for auto import, the folders and the external editor, the cache size, the search-sharing choices |
| metadata and keywords, analysis results | undo / redo |
| recorded tracks and the privacy trim for them (the `tracks` document, [below](#recorded-tracks)), saved trips and the notes of a trip (the `trips` and `trip-notes` documents, [below](#trips)), film rolls (the `rolls` document, [film-rolls.md](film-rolls.md)), a native frontend's own shader effects (the `shader-effects` document, [below](#shader-effects-of-a-native-frontend)) | a recording in progress (the frontend keeps it until it hands the track over) |
| albums, folders, smart albums, stacks | the view (`view.json`, `ui.json`) |
| | Local records (photos seen while browsing a folder, or opened from the Photos library, until added to the library; which Photos library picture is which photo, `photo-library.json`) |

Without a server, a frontend on Apple devices can share the presets, the settings above, the edits and analysis results
of photos opened from the Photos library, and if asked the photos themselves (through iCloud Drive) through iCloud
instead ([below](#icloud-apple-devices-without-a-server)).

A server from before the Hidden album (catalog format 10 or older) would keep a hidden photo shown on the other
devices: a device signed in to one refuses Hide and holds back any hidden change ("Update LightCraft Server first"). The
server says its format with every pull (`format` in the answer to `GET /api/ops`; missing: older).

**A server from before format 28** can't keep what that format added (a Channel Mixer or converted negative, the denoiser
of an edit, a film camera and lens, a measured or hand-chosen lens profile, an album's Custom Order and a few more), nor
what came shortly before without a format of its own (the Realistic grain, a border, Deblur, a look's Fade, the Roundness
of a radial mask, a mask part that follows the photo's depth, the original a photo was converted from): it drops a field
it doesn't know, or refuses the push. A device signed in to one holds back each change with something of that kind and sends the
others. A new photo or album that waits holds back what is about it too (its edits, the albums and stack it goes in), and
nothing else. The sync status says that some changes wait for the server's update (`state: "error"` with `waiting: true`,
and the sentence in `error`). Everything goes once it is updated. What builds from before this (HB-1084) sent and such a
server dropped is still on the device: it is looked for once (`droppedSent` in `sync.json`) and sent again. While the server
is still the older one, it is put together with what other devices changed in the same photo since; once it is updated,
nobody can tell what it dropped from what another device took out, so a photo changed there since stays as it is there.
So open the updated app once on every device before updating the server.

**A server from before format 29** can't keep a gradient map ([`film-effects.md`](film-effects.md#gradient-map)): a device
signed in to one holds back the edits that have one in the same way, and sends them once the server is updated.

**A change the server refuses for another reason** doesn't stop the rest either. A server that can't read a push answers
`400` for all of it, without saying which change it was (`413`: too large; `426`: below). The device sends half as many
until the refused one is alone, leaves that one in its queue and goes on with the others. It is tried again when it
changes, when the app comes to the front or opens again, and when the server says another format. It is never dropped.
Such a search costs about ten requests a change, so a new setting, field, value or op still has to be named in `needs_v28`'s way
([`journal.rs`](../crates/catalog/src/journal.rs)): a field that a server drops is refused by nobody.

**A library with a value this build doesn't know** (from a device with a newer one) can't be pulled: the sync status says
to update the app, and nothing is sent or taken until then. Leaving the value out would let this device's next edit of
that photo undo it for everyone.

**Update the devices first, then the server**, when a version raises the sync format: updated devices lose nothing on the
older server. A device left behind on a newer server can't take anything out either. It drops the new fields it pulls, so the
server refuses its edits of what has them (`426`; they wait on the device, in builds from before HB-1084 with everything queued with them), and at the
first new kind of change it stops syncing until it is updated. After its update it reads the library from the server once
more, for what the older build dropped (`readAs` in `sync.json`). Sync through iCloud has no server to refuse anything:
there, update every device before using the new edits.

### Recorded tracks

Recorded tracks ([map.md](map.md#recorded-tracks)) are the shared document `tracks`, kept in the library's
`tracks.json` rather than `prefs.json` because it can be megabytes. One item is one chunk of a recording (at most
20 000 points and 24 hours, its points packed as base64), and once stored only its name changes, so:

- **Through a server** the document goes whole (`GET`/`PUT /api/docs/tracks`) and is merged item by item like the other
  documents: tracks added on two devices are all kept, a deleted track stays deleted (unless the other device renamed
  it meanwhile), and a rename reaches the other devices.
- **Through iCloud or a cloud folder** each chunk is one record ([below](#icloud-apple-devices-without-a-server)): a
  chunk is well under 1 MiB, an item at most 4 MiB, a record's data at most 8 MiB.
- **Limits.** A device refuses a new track (an error that starts `limit:`) when the document would pass 16 MiB (its
  items as JSON, the base64 points included) or 1500 items. A server takes a request body of at most 24 MiB and a
  device keeps at most 2000 items of a document, so the margin is for what two devices add while apart: a device takes
  from elsewhere up to those 24 MiB and 2000 items, and tracks added on two devices are not lost.
- **What arrives is checked.** From a server, iCloud, a cloud folder or `tracks.json` itself, an item whose id isn't
  `<session>-<index>`, whose fields have the wrong types or sizes, or whose packed points don't unpack to the count and
  the first and last moment it claims, is left out with a log line; the others are kept. An item of a newer format
  (`fmt` above 1) is kept and sent on as it is, and listed as `unreadable`; fields this build doesn't know are kept.
- **An older server** answers `404` for `tracks`: the tracks stay on each device, unsynced, and the rest of the sync
  goes on (it isn't asked again that session). Update the server to share them.
- **Signing out** removes the tracks from the library with the other shared documents.
- **The privacy trim** (`tracking.settings`) is one more item of the same document, `{id: "settings", trim,
  trimRadiusM}`, there only once it was set (a device that never chose doesn't undo another's choice). It counts toward
  the limits like a chunk and is checked like one: settings from elsewhere that aren't real leave this device's own as
  they are. It is not in `prefs` on purpose: every build from before it drops a `prefs` item it doesn't know when it
  next sends that document, which would quietly turn a privacy setting off, while no build that doesn't know `tracks`
  ever sends it. (Items of `prefs` a newer build wrote are kept and sent on from now on.)

### Trips

A **trip** is a saved, named grouping of photos and paths with notes (`trip.*`, `crates/engine/src/trips.rs`, the
commands in `crates/engine/src/cmd/trip.rs`). Its photos are the members of the albums it links, the photos added to it
one by one (`photos`, by content hash) and, when it says so (`photosInRange`), the photos with a position captured
inside its range; an album is linked, not copied, so a change to it reaches the trip. `people` are names given to it. Its path is `map.path {trip}` ([map.md](map.md)). A native (non-Rust)
frontend draws the trips; the core keeps them and syncs them.

Two shared documents carry them, each in a file of its own in the library (like `tracks.json`: a damaged file or item
never costs the other document, and a damaged one is set aside as `<name>.corrupt-<time>` with the rest kept):

| Document | One item (by `id`) | File |
|---|---|---|
| `trips` | `{id: "t…", name, createdMs, cover?: {key: content hash}, albums: [album reference], range?: {fromMs, toMs}, photosInRange, tracks: "range" \| [session], overrides: [{atMs, mode}], photos?: [content hash], people?: [name]}` | `trips.json` |
| `trip-notes` | `{id: "n…", trip, tMs, lat?, lon?, text, photo?: content hash, createdMs}` | `trip-notes.json` |
| `rolls` | a film roll with its logged frames, `{id: "r…", name, createdMs, stock, iso, …}` ([film-rolls.md](film-rolls.md)) | `rolls.json` |

Times are milliseconds since 1970 (UTC). A cover and a note's photo are named by content, so they mean the same photo
on every device that has it.

- **Album references.** Album ids are a library's own, so a trip names an album by a reference (`album.ref`):
  `a:<album id>` in a library that syncs with a server (which shares album ids) or with nothing, `u:<uid>` in one that
  syncs through iCloud or a cloud folder, where the uid is the one the album's `album` record travels under (the
  first device to send the album makes it, `icloud.json` keeps it; `album.ref` makes it at once when the album has
  none yet). `album.resolve` answers the album a reference names on this device, or `{id: null}`: deleted, or not
  here yet; the trip keeps the reference either way, and it resolves once the album comes. Folders, smart albums and
  the Quick Collection are not linked. `album.trips` lists the trips that link an album.
- **When the library changes how it syncs** (iCloud or a cloud folder turned on or off, a server signed in to or out
  of), the references this device can resolve are rewritten for the new way (`a:` to `u:` and back) before the trips
  are sent; one it can't resolve is kept as it is.
- **Merging.** With a server, item by item and field by field (two devices that change different fields of one trip
  both keep their change; the same field on both: one of them, the same everywhere). A list field (`albums`, `tracks`,
  `overrides`) is one value: two devices that change the same list at once keep one side whole. Through iCloud or a
  cloud folder, one record per trip and per note, the newer change wins. Notes are one item each, so notes added on two
  devices all survive.
- **Deleting a trip** removes its notes, on this device and, through the sync, everywhere; a device that learns a
  trip was removed elsewhere removes its own notes of it too, those it added meanwhile included. A trip deleted on one
  device while another changed it comes back with the change (an edit beats a removal for a whole item), without the
  notes the removal took. A note whose trip has not arrived yet is kept.
- **Limits.** A new trip is refused (`limit: …`) past 500 trips and a new note past 1500, or when its document would
  pass 16 MiB; names are at most 200 characters and a note's text 10 000. What comes from a server, iCloud or a cloud
  folder is hostile until checked: an item whose id, types or sizes are wrong is left out (logged) and the others kept,
  up to the 2000 items a device keeps of a document and the 24 MiB a server takes; fields this build doesn't know are kept, and an item with a newer `fmt`
  is kept as it is and listed as `unreadable` (shown, deletable, not changed here).
- **An older server** answers `404` for these names: they are left alone for the session and stay on the device.
  **Signing out** removes them with the account's other shared documents.

### Shader effects of a native frontend

A native (non-Rust) frontend can let a person write their own shader effects; a photo's edit names one by its id only.
So that a photo that uses one looks the same on every device, the effects are the shared document `shader-effects`, in
the library's own `shader-effects.json` (`crates/engine/src/shader_effects.rs`; commands `shaderEffects.list`,
`shaderEffects.add {effects: [{id, fx}]}`, `shaderEffects.remove {ids}`; the host state's `shaderEffectsGeneration`
moves when they change). One item is one effect, `{id, fx}`: the effect's id and its source text.

- **The engine never reads the text.** The frontend gives each effect the id of its content (the same effect made on two
  devices is one item), and checks one that came from another device (it parses, compiles and tries it) before it keeps
  or draws it. The Rust renderers draw no such effects and leave that layer out, as before.
- **Through a server** the document is merged item by item like the others; **through iCloud or a cloud folder** each
  effect is one record. Effects added on two devices are all kept, and a removal goes everywhere.
- **Limits.** An id is 1 to 64 ASCII letters, digits, `_` or `-`, and a text at most 64 KiB. A device keeps at most 200
  (`shaderEffects.add` refuses past them with `limit: …`): twice the 100 a frontend lets a person make, so two devices
  that made effects apart lose none when they meet. What comes from elsewhere or from the file is hostile until checked:
  an item whose id or text isn't one, or that repeats an id, is left out (logged) and the others are kept; a damaged
  file is set aside as `shader-effects.json.corrupt-<time>`.
- **An older server** answers `404` for the name: the effects stay on each device, and the rest of the sync goes on.
  **Signing out** removes them with the account's other shared documents.

## The same photo open on two devices

When one account has two or more devices and both show the same photo, each shows **Also open on <device>** (a pill in
the corner of the photo; the cloud icon's tooltip in the egui app), and an edit made on one reaches the other within
about a second or two of letting go of the slider, not at the next five-second poll. Several edits of different settings
still merge field by field, as above.

How it works: a device tells the server which photo it shows (`POST /api/presence`), the server answers with the user's
*other* devices that show the same one, and the log's head. While a photo is shared, devices say it every ~2 s and pull
at once when the head has moved past their own; otherwise they say it every ~8 s. Nothing is stored on disk, and an
entry expires after 20 s without a message.

Kept cheap, so a crowd of devices can't overwhelm the server (all of it is also tested, `apps/lightcraft-server/tests/presence.rs`
and `crates/engine/src/tests_cloud_sync/presence.rs`):

- A device sends nothing while the account has only one device (it asks `GET /api/me` every 5 minutes), while the app is
  in the background (one last "none" when it leaves), while no photo is shown, or during a slider drag.
- The server answers a device at most once a second per device (`429` + `Retry-After`), keeps at most 16 devices per
  user and 4096 overall (more are sent away with `503` for a minute), serves at most about an eighth of its request slots
  with presence (`503` + `Retry-After` beyond that, so ordinary sync keeps its places), and never waits for the library:
  `head` is `null` when a push or pull holds it.
- A device that is refused or fails backs off, doubling from 2 s to 60 s, and after three failures in a row stays quiet
  for 5 minutes. A server that doesn't have the route (older), or has presence switched off, is left alone for 5 minutes.
  Sync itself never depends on it.
- After a minute with no news from the other device the fast rhythm returns to the slow one, until that device edits again.
- An admin can switch presence off (`PUT /api/admin/presence {enabled}`; it is kept in `presence.json`); devices then show
  no badge and fall back to the ordinary poll. `GET /api/admin/presence` shows the switch and how many entries it holds.

Over iCloud there is no server to ask: see *iCloud* below for what is (and isn't) there.

### Work on your other devices

The sync sheet also shows what the account's *other* devices are working on: freeing space, model downloads, AI
processing (Remove, Colorize, Expand, Lens Blur, finding people…), exporting, importing, building previews, indexing,
video conversion, whatever the activity stack (`docs/background-tasks.md`) lists there. It rides the presence message
and the activity answer, so it adds no route and no polling of its own:

- **Said** (`POST /api/presence`, new optional fields): `work`, the device's activity rows cut down to
  `{kind, label, detail, done, total, unit, queued, ageMs}` (at most 6, running ones first), and `platform` (`macos`,
  `ios`, `windows`, `linux`, `android`, `web`). Never what a row is on: `detail` is kept for model downloads only (a
  model's name), a photo's or file's name never leaves the device, and the server cuts text, drops a row whose `kind`
  isn't letters and digits, and keeps six at most, whatever it is sent. The device's own sync rows (`sync`, `signOut`,
  `cloudFolder`, `icloud`) are left out: the other sheet shows what the server and the sync are doing.
- **When:** at once when a row starts or ends (never faster than 1.2 s), then on the server's rhythm (`next`, about 8 s)
  while any runs, which also keeps the server's entry alive (it expires after 20 s), and once more with an empty list
  when the last one ends, then nothing. From the background too: a Mac behind other windows is where long jobs run.
  A device alone on its account (`GET /api/me`, asked every 5 minutes) or with nothing running sends nothing, and the
  back-off, the quiet period and the admin's switch above apply as they do to a photo.
- **Read** (`GET /api/activity` → `devices`): `[{device, name, platform, ageSecs, work: [..]}]` for the *same user's* other
  devices (never the asker's own, never another user's) that spoke in the last 20 s and have work. Kept in memory with the
  presence entry, never on disk, never logged. The sheet asks every 2 s while it is open (`sync.activity` → `devices`);
  the engine shows them while the last answer is under 10 s old, so a server that stops answering clears the rows.
- **Older servers and apps:** an older server ignores `work` and `platform` (no `devices` in its answer, so none are
  shown); an older app sends no `work` (its entry says nothing of work and keeps its photo presence as before) and
  ignores `devices`. A device that has stopped (quit, asleep, offline) disappears within 20 s.
- A device with work but no photo open is listed too, but a device with *nothing* running isn't: it sends nothing, so it
  can't be told from one that is away.

## When two devices change the same thing

The server keeps **one order** of every change. A device sends its changes on top of the newest one it has seen; if
another device got there first it pulls, merges, and sends again. What the merge does:

- **Different settings of the same photo both survive**: Exposure changed on the Mac and Contrast on the laptop end up
  together (a field-by-field three-way merge of the develop settings, metadata, album and stack records).
- **Albums, stacks and keywords merge member by member**: photos added to one album on two devices are all in it.
- **The same value changed on both**: the change that reaches the server last wins (curves and masks count as one
  value each).
- **A removal beats an edit**: a photo or album deleted on one device is gone, and edits waiting for it elsewhere are
  dropped.
- **Undo after someone else's change:** a change from another device clears Redo (and Undo too when something was
  removed), so undo never silently reverts another device's edit.
- **During a slider drag** nothing from the server is applied; it waits until you let go.
- **Presets** are one document on the server, merged by preset id against the copy both sides last agreed on: a preset
  deleted on one device stays deleted unless the other changed it meanwhile, presets added on both are all kept, and
  one edited on both merges field by field. A preset created on a synced device gets an id that includes its id space;
  an imported one gets an id named by its content (its name, group and settings), so a preset pack imported on two
  devices is one set of presets, and two different presets that share a name both stay. Whole collections sync: a
  device holds up to 100 000 user presets (a Lightroom collection imported whole is about 11 000), and what it leaves
  out of the server's document (past that, or not readable as a preset by this version) goes back with what it sends
  as it came, so it is never deleted for the other devices. (Before, a device kept the first 10 000 and sent that back,
  which deleted the rest everywhere, the newest imports first.)

Ids never collide: the server gives each device an id space at sign-in, and ids a device hands out are
`space · 2³² + n` (still exact in JavaScript). The library uploaded first keeps the ids it had.

**Never lose a change:** every change is queued in the library's `sync.changes` *before* it is written to the catalog
log, and the position in the server's order (`sync.json`) only *after*; a crash in between re-sends or re-pulls, and
both end up the same. A library that opens with changes still waiting makes them again on the catalog it read (one
the log lost in a crash is back) and pulls what the other devices changed since, merged with them as while it is open;
it doesn't read the server's whole library for that (it did before HB-630). `sync.json` also keeps the log's length
(`logged`) as it was written: natively the log is written by a thread of its own, so a crash can leave the position
ahead of what the log got, and a log found shorter than `logged` reads the server's library again. A change the server
refuses (it no longer applies there) is dropped and the device reloads the
server's state, replaying its other pending changes on top.

**The queue is written a line at a time.** It lives in `sync.changes` (since HB-629): its first line is the queue
whole, then each save appends a line of what it changed (the places in the queue it changed, each with what is there
now), so a change costs its own few hundred bytes however many wait. The queue is written whole again once those lines
outweigh it (and 1 MiB), once the gaps that changes taken out leave are squeezed out, and once nothing waits. A line
that a crash or a full disk cut short is left out when the library opens (its change never reached the catalog log
either, since the queue is written first), and the next save writes the queue whole, so no line ever follows it.
Before HB-629 every save wrote the whole queue again, in `sync.queue` (from 2026-11-08; before that in `sync.outbox`):
a big batch of changes in a big queue rewrote all of it for each one.

**A queue that can't be read is rebuilt, not dropped.** Builds from before HB-270 can't read the queue's form (a photo
waiting to go is `[id, rev]`) and would reload the server's library, dropping the photos still waiting to go, so they
never see it, and builds from before HB-629 don't read `sync.changes`. A newer build reads `sync.queue` and
`sync.outbox` once (their changes go after `sync.changes`'s, for a device coming back from an older build) and leaves
them empty, which an older build reads as nothing waiting; the changes stay in its library and go once a newer build
runs again. A `sync.changes` that is damaged or from a later version is rebuilt: the device pulls up to the server's head (so photos removed on other devices are gone
here too), reads the server's library and queues again every photo it has that the server lacks (`requeue` in
`sync.json` keeps that across a restart). Edits, ratings and album changes that were waiting are not rebuilt; the
server's values stay.

## iCloud: Apple devices without a server

Without a server, a native frontend on Apple devices can share the smaller things through the person's own iCloud
(CloudKit's private database: it counts against their iCloud storage, and nobody else, the app's maker included, can
read it). The engine decides what to send and merges what comes back (`crates/engine/src/icloud.rs`, `icloud.*`
commands); the frontend only moves records between it and CloudKit, and turns it on per library (`icloud.enable`).

| Travels through iCloud | Not |
|---|---|
| user develop presets, and the settings a server shares too: export, metadata, filter and curve presets, colour-label and keyword sets, LUT profiles, the import defaults that don't name a place, the order of the preset groups, the hidden presets and groups, recorded tracks (one record per chunk) and their privacy trim, saved trips and the notes of a trip, the Hidden password's hash and Blur Sensitive Photos (one item must stay under 8 MiB, the iCloud record limit) | photos imported into the library, unless *Keep Photos in iCloud Drive* is on ([below](#photos-through-icloud-drive)): then they travel through iCloud Drive, not CloudKit |
| the sync server a library is signed in to (its address and user name, which the person's other devices offer when they sign in) | the password and the device's token: every device signs in itself |
| **albums, folders, smart albums and stacks**, and the **versions** of the photos that travel ([below](#albums-stacks-and-versions)) | the Quick Collection, History |
| **edits of photos opened from the Photos library** (develop settings, rating, flag, colour label, title, caption, keywords and the other metadata an XMP sidecar carries), by the content hash of the picture's original; the same for photos kept in iCloud Drive, with Recently Deleted and Hidden | edits of photos whose original stays on the device, History, versions |
| **what the analysis found** in those photos: faces (where, and their face vectors), the text read in them, their search vectors and sensitive scores ([below](#analysis-results)) | names given to people, which faces are whose (each device groups them itself) |

The Photos library already syncs the pictures through iCloud Photos; only the edit travels. Another device applies it
to the same picture as soon as it has it in its library; otherwise it holds the edit until that picture is opened
there (its original is the same bytes, so it hashes the same), and then the photo comes into the library edited (a
History step "Synced from iCloud", no undo step). `icloud.heldAssets` lists those pictures by their cloud identifier
(`photoLibrary.open {cloud}` records it) so the frontend can mark them in the Photos grid.

**A library signed in to a server** syncs its presets, settings and photos through the server, so then only the
server record travels through iCloud. What the device knew of the rest is forgotten when it signs in, and fetched again
when it signs out (sign-out removes the account's presets from the device: they come back from iCloud rather than being
deleted there).

**When two devices change the same thing** (one record per preset, per settings item, per photo): a change made on
one side only wins; changed on both, the newer change wins (each device notes when it first saw its own change); a
removal goes everywhere unless another device changed the item meanwhile. CloudKit refuses a save over a version the
device hasn't seen and hands back its own, which the engine merges like a fetched record, so the devices end up the
same. A record taken from the cloud that this version stores a little differently is not sent back.

**Turning it off** forgets what the cloud has (the cloud keeps it for the other devices, and this device keeps its
presets, settings and edits); turning it on again merges as a new device does: nothing is deleted. The uids its albums
and stacks were sent under stay with the library, so they meet the cloud's copies again rather than doubling. Signing
out of iCloud or switching accounts does the same. Off, `icloud.status` says `chosen` once it was ever turned on for
the library (its `icloud.json` stays): a native frontend turns sync on by default for a saved library nobody chose for,
and leaves one turned off alone.

### The same photo on two devices (not there yet)

iCloud has no "also open on" badge and no fast pickup yet. A change travels by CloudKit's own push, so it reaches the
other device in seconds when the push is delivered (not measured on real devices yet: a native frontend has fetched
from a live container, but no save has been seen reaching another device), and an edit record is the photo's whole
edit, so two devices changing different settings of one photo within moments of each other keep the later edit, not
both. The plan: a small per-device presence record
(written when a photo opens or closes and about every minute, never faster, backing off on CloudKit's own limits), and a
field-by-field merge of same-photo edit records like the server's.

**A raw shown from a DNG that a device's own decoder developed** (`photo.attachDecoded`, [apple-raw9.md](apple-raw9.md)) goes by the
raw everywhere here, as the other devices have that file and not the DNG (`sync::picture_key`, card #1124): its `edit` and
`analysis` records, its place in `album` and `stack` records and a trip's `photos` and cover. A photo developed before the catalog noted
its raw has only the beginning of that raw's hash. The rest comes from the Photos library asset it was opened as or from a record that
begins the same, else the raw is read once (`Session::icloud_note_raws`, up to 256 MB in a pass). Until then nothing is sent for it.

### Photos through iCloud Drive

A library without a server can keep its photos in a folder of the person's iCloud Drive, which carries them to their
other devices (*Keep Photos in iCloud Drive*, off until turned on: `icloud.photos {on}`; the frontend names the folder
on each device with `icloud.folder {path}`, its own iCloud Drive container on Apple devices,
`crates/engine/src/icloud/photos.rs`).

- **Imports** that copy their originals put them in that folder instead of the library's `Originals/` (in the folders
  an import makes, `YYYY/YYYY-MM-DD/`), unless the import names another place.
- **Photos already in the library** move there when asked (`icloud.moveIn {limit?}`, up to 64 files a call, each with
  its sidecars; the frontend repeats it while `left` is above zero and a call moved something). Only originals the
  library keeps itself move: photos opened from the Photos library stay (iCloud Photos carries them), and so do files
  referenced where they are. Of a raw shown from a DNG developed here it is the raw that moves; the DNG stays in `Derived/`. `icloud.status` says how many could (`movable {photos, bytes}`).
- **A photo whose original is in the folder** has an `edit` record like a Photos library picture, which also says where
  its file is (`file`, relative to the folder) and whether it is in Recently Deleted or hidden. Another device that has
  no photo with that picture holds the record and lists the file as wanted (`icloud.wanted {limit?}` → `{files: [{file,
  key?, id?}], total}`). iCloud Drive may not have brought the file to the device yet, so the frontend asks it to and
  hands each file over once it is there (`icloud.adopt {files}`, up to 16 a call → `{added, back, missing, refused,
  left}`). The engine adds it to the library where it is, as an import in place, with the other device's edits. That is
  not an undo step: undoing it would remove the photo from every device.
- **It is each device's choice.** A device that syncs with it off holds the other devices' records and brings none of
  their files; `icloud.status` then counts the photos the others keep there (`elsewhere`), so a frontend can offer to
  turn it on.
- **A file iCloud Drive took back** to save space (its photo stays in the library, without its original) is wanted
  again, and `icloud.adopt` shows the photo from it once it has come back.
- **A photo removed for good** on one device is removed from the others' libraries. Its file stays in iCloud Drive:
  LightCraft never deletes originals.
- Paths another device sends are relative and checked: nothing outside the folder is read. Each of the two long jobs
  has an activity row while there is work left ("Bringing photos from iCloud Drive", "Moving photos to iCloud Drive");
  a frontend that stops waiting for files that don't come (deleted in iCloud Drive) says so with `icloud.wanted
  {waiting: false}`, which takes the row away until it asks again.

A library signed in to a server keeps its photos there: *Keep Photos in iCloud Drive* can't be turned on, and an import
puts its originals in `Originals/` again while signed in.

### Through a cloud folder (iCloud Drive, Dropbox, Google Drive)

The same records can travel through any folder a cloud provider carries to the person's other devices, with no
CloudKit host, no account of ours and no server (`crates/engine/src/icloud/folder.rs`).

- **Turning it on:** Settings ▸ Sync, under the server form ("Without a Server"), offers the iCloud Drive, Dropbox and
  Google Drive folders found on the computer (`icloud.cloudFolders`); *Use iCloud Drive* (and so on) is
  `icloud.useFolder {path}`, which turns the iCloud sync on for the library and keeps the folder in the library's
  `icloud.json`. The folder is per device (each computer names its own). Another folder is another cloud: the
  library's records all go there, and nothing is removed from the first. The page shows the folder, how long ago
  the last pass ran (or what went wrong), *Sync Now* and *Stop Syncing* (`icloud.useFolder {path: null}`, which turns
  the sync off again). A library signed in to a server doesn't show it: the server carries everything.
- **The passes run by themselves** (`crates/apphost/src/sync.rs`, shared by the desktop app and the engine host): at
  least every 30 s, sooner (but not closer than 5 s) after something changed here or the app came to the front, and
  at once while a pass left records to write (at most 2000 a pass). The file work runs on a thread of its own; the
  engine's half is applied on the next frame, held back during a slider drag. A pass that takes more than a second has
  a row in the activity stack ("Syncing through the cloud folder").
- **One pass** is `icloud.syncFolder {path?}` (the CLI, tests; the chosen folder by default): it writes what changed
  here, then reads what the other devices wrote and merges it as for CloudKit. `{changed, sent, removed, skipped,
  waiting, more}`.
- **One writer per file.** A provider can't order writes, and two devices writing one file make it keep "conflicted
  copies". So a device writes only `<folder>/LightCraft Sync/<device>/<record>.json`, and the cloud's version of a record
  is the newest file of that name in all the device directories (`modified`, then the device name, so every device picks
  the same one). A removal is a tombstone in place of the record, so an older file of another device can't bring it back.
- **Safe to read.** Files are checked like records from CloudKit: a name that isn't the record's, a file that isn't JSON or is
  too large, a link, or a directory name that isn't a plain device name is left out (`skipped`). A file the provider has
  not brought yet (`.icloud` placeholder) counts as `waiting`; a later pass has it.
- **Use one transport per library**: the folder or a CloudKit host, not both (they share the engine's record of what the
  cloud has).
- **Sync Now** is `icloud.folderNow`: the host's next poll runs a pass at once.
- **Limits.** Every pass reads all the record files (a few thousand small files for a big library; a change list kept
  between passes would avoid it). Tombstones are never deleted. Ratings and the like of photos that are not opened from
  the Photos library or kept in the folder do not travel (only albums, stacks and the other records below do). The
  egui page offers the providers' usual folders and *Choose Folder…* (`icloud.chooseFolder`, the system's folder
  dialog) for any other. Nothing has been run against a real iCloud Drive, Dropbox or Google Drive folder, only
  against a plain one.

### Albums, stacks and versions

Albums, folders, smart albums and stacks travel too, one `album` or `stack` record each
(`crates/engine/src/icloud/collections.rs`), through CloudKit or a cloud folder alike; **versions** travel in the `edit`
record of the photos that have one.

- **By content, not by id.** A record names its album or stack by a uid this device made when it first sent it (in
  `icloud.json`), and its photos by their content key, so another device puts them on the photos it has whatever way
  they got there (opened from the Photos library, kept in iCloud Drive, or imported from the same file on two
  computers). Members this device has no photo for yet are kept and go back with the record, so they are never lost
  here, and join the album when the photo comes.
- **What an album carries:** name, folder or not, the folder it is in, its place among its siblings, a smart album's
  rules, the cover and the members. Not the Quick Collection, and not smart albums whose rules name photos or an album
  (ids mean nothing elsewhere). A stack carries its members top first and whether it is collapsed; it takes the members
  this device has (two at least; one with fewer is held until the photos come).
- **Merging:** a record changed on both sides takes the newer change, except an album's **members**, which are merged
  against what the two last agreed (`icloud.bases` in the library: 16 hex digits of each member's content key): photos
  added on either side are all in, a photo removed on either side is out, and the merge is sent so both end the same.
  (An album with no agreed state yet, the first time two devices meet over it, falls back to the newer change.) A stack
  is one value: the newer change wins. A removal removes the album or stack on the other devices unless it was changed
  there; the photos stay. Applying is not an undo step.
- **A library signed in to a server** has them through the server: no `album` or `stack` records travel then.

### Analysis results

A Mac finds faces, reads text, and computes the search vectors and sensitive scores of every photo; a phone may lack
some of those models, or not have run them yet. So what was found in each photo whose edit travels (Photos library
pictures and photos kept in iCloud Drive) travels too, in one `analysis` record per picture
(`crates/engine/src/vision/portable.rs`):

- **Four parts**, each saying which engine made it: `faces` (each face's place, score and face vector), `text` (the
  words read), `vector` (the search vector and its model) and `sensitive` (the score). A device sends a record when it
  has a part the cloud's lacks, and takes only the parts it lacks itself; nothing it found is ever replaced. A picture's
  record is removed only once its edit record is.
- **A device takes a part it can use**: faces from the face model it would run, a search vector only from the same
  search model (another model's vectors don't compare), text and sensitive scores always. A device without the models
  (not downloaded, or too little memory for the search model on a phone) then finds people in its photos, searches the
  text in them (`library.search` words), and blurs sensitive photos with the scores another device worked out, and one
  that has them needn't work out again what another already did.
- Each device groups the faces it has into people itself, and names stay where they were given.

**Files in the library:** `icloud.json` (on, the versions last agreed with the cloud, the change times and the
frontend's own CloudKit state, kept together so that they never disagree after a crash) and `icloud.held` (records
held for pictures or servers this device doesn't have).

**The frontend's side:** it asks `icloud.changes` when the state's `icloud.rev` changes and tells CloudKit about the
records to save and delete; when CloudKit wants a batch it reads them with `icloud.records`; it hands every fetched
record and deletion, and the server's version of every refused save, to `icloud.fetched`, every save CloudKit took to
`icloud.sent`, and its own state to `icloud.transport`. A new `icloud.epoch` means the engine forgot what the cloud has:
the frontend drops its state and fetches everything again (`icloud.reset` asks the engine to forget, after an iCloud
account change).

## Protocol

JSON over HTTP; every route but `login` wants `Authorization: Bearer <token>`. Types: `lightcraft_catalog::sync::proto`.
Big JSON answers (the library, pulled changes, the presets; 16 KiB and up) come gzipped to a device that sends
`Accept-Encoding: gzip`, about a tenth of the bytes.

| Route | Body → answer |
|---|---|
| `POST /api/login` | `{user, password, device}` → `{token, device, space, library}` · `401` |
| `POST /api/logout` | signs this device out |
| `GET /api/me` | `{user, device, library, devices}` |
| `POST /api/presence` | `{photo: "p<id>" \| null, work?: [{kind, label, detail, done, total, unit, queued, ageMs}], platform?}` → `{others: [{device, name}], head, next, off?}`: which of the user's other devices show the same photo, the log's head and the seconds to wait before saying again; `work` is what this device is working on, passed on in `GET /api/activity` (at most 6 rows, cleaned, no photo names) · `429` (too soon) / `503` (full or busy), both with `Retry-After` · `404` on an older server |
| `POST /api/ai/jobs` | `{host, envelope}` → `202 {id}`: an encrypted AI job for the user's own paired desktop `host` (a native (non-Rust) frontend's; the server never opens it, `src/ai.rs`) · `404` that desktop hasn't asked for work in 45 s · `413` over 44 MB · `429` 4 open jobs · `503` 256 MB held for everyone |
| `GET /api/ai/hosts/<host>/jobs` | the desktop asks for its next job (and counts as connected): `{id, envelope}`, or `204` |
| `POST /api/ai/hosts/<host>` | `{name, key}` → `{account}`: the desktop lists itself for the user's own devices (and counts as connected): its name (80 characters at most) and its Curve25519 public key (base64, 32 bytes), so a device on the same account derives the pair's key without a QR code. The server vouches for the key; it never sees the derived one · `400` a bad id, key or name |
| `GET /api/ai/hosts` | `{account, hosts: [{id, name, key}]}`: the user's own desktops connected now that listed a key (another account's are never listed) |
| `GET /api/ai/jobs/<id>` | `{state: queued \| running \| completed \| cancelled \| failed, envelope?, progress?: {done, total, detail}, error?: {code, message}}`; a running job its desktop says nothing of for 90 s fails |
| `POST /api/ai/jobs/<id>/progress` · `/result` · `/cancel` | the desktop's `{done, detail}` (`409` once stopped, so it stops too) · its `{envelope}` answer · the phone's Stop |
| `GET /api/snapshot?limit=N[&compact=1][&cursor=C]` | `{defaults, library, seq, catalog, next, total}`: the library after change `seq`, in pages of at most `N` photos (and about 8 MiB), like a cloud photo service's asset listing. With `compact=1` each photo's develop settings (edit, import look, versions) are a JSON merge patch (RFC 7396) against the page's `defaults` (the server's default settings, written first), so an unedited photo takes a few hundred bytes, not ~4 KB, and a default changed in a later version changes no photo. The first page (no `cursor`) also has the albums, stacks and the rest; each page's `next` is the next page's `cursor`, absent on the last; `total` is the library's photo count. Every page comes from the copy taken at the first page, however the library changes meanwhile; the device adopts it after the last page, then pulls the changes since `seq`. `410`: that copy is gone (the server keeps four, and a restart keeps none unless nothing changed): start again. Without `limit` (devices from before paging): the whole library in one answer |
| `GET /api/usage` | what this user takes on the server ([`proto::Usage`](../crates/catalog/src/sync.rs)): `{photos, videos, albums, devices, original, smart, mini, folders: {files, bytes}, foldersOnDisk, disk: {total, free}, quota, video: {originals, encoded, saved}}`; a few seconds old at most. `photos` and `videos` count the library's photos and its videos apart, leaving out Recently Deleted and virtual copies (worked out once per library revision, not per request; a server from before videos counted every record as a photo and says no `videos`, which reads as 0). `video` is what the videos take: `originals` their own files by the sizes the library knows (wherever they are kept), `encoded` the lighter copies the server keeps of them (`blobs/video/<xx>/<content hash>`, none until the server makes them), `saved` the bytes those copies are smaller than the originals they stand for. `original`, `smart` and `mini` are the files the server keeps; `folders` the photos it reads in place from the user's library folders, and `foldersOnDisk` how many of their bytes are on the same disk as its data. What the library takes in all is `original + smart + mini + folders`; `foldersOnDisk` is for the disk's bar (a server that doesn't say it has none on its disk). `quota` is their [storage limit](#storage-limits) in bytes (`null`: none); it counts `original + smart + mini` and the lighter video copies (`video.encoded`) only. A server older than the route answers `404` |
| `GET /api/activity` | what the server is doing for this user now ([`proto::Activity`](../crates/catalog/src/sync.rs)): `{scan: {scanning, phase, done, todo, files, etaSecs, lastScan, problems} \| null, previews: {done, total, etaSecs}, search, text, faces, video: {done, total, etaSecs} \| null, devices: [{device, name, platform, ageSecs, work: [{kind, label, detail, done, total, unit, queued, ageMs}]}], moved: ["search" \| "text" \| "faces" \| "sensitive" \| "previews"]}`; `devices` is what the user's other devices are working on (*Work on your other devices*), empty from a server from before; `moved` names the parts the user left to their own devices (`POST /api/work/settings`), so a frontend can say where each count is worked off, also while none of those devices is awake (empty from a server from before, which reads as the server doing it all); a photo a part could not do is left out of that part's `total`; `scan` is null for a user without library folders, the others null when not installed / not turned on. `video` is making lighter copies of the user's videos: `done` counts the videos that have a copy or need none, `total` those plus the ones still to do (a failed video is left out), `null` when an admin has it off or there are no videos; a server from before it sends none, which reads as `null`. A server older than the route answers `404` |
| `GET /api/ops?since=N&limit=M[&wait=S]` | `{head, ops: [[seq, op]…], presets, docs, format, wait}` (presets = the presets document's version, `docs` the other shared documents' versions, `format` the catalog format it keeps, `wait` the longest it [holds a pull](#held-pulls), 25 s; a server older than a field leaves it out) · with `wait`, a pull that would bring nothing is held until something the devices pull changes or `S` seconds pass · `410`: reload the snapshot |
| `POST /api/ops` | `{base, ops, format}` → `200 {head}` · `409 {head}` (behind: pull first) · `422 {index, error}` (op `index` doesn't apply; nothing was) · `426 {error}` (a build of sync format `format`, 0 when left out, would take out what a newer one set; nothing was applied) |
| `HEAD`/`GET`/`PUT /api/blobs/{original\|smart\|mini\|video}/{hash}` | photo files by 128-bit content hash (`video`: a clip's lighter copy, an MP4 named by the *original's* hash, served as `video/mp4`; see below); `GET` takes `Range`; `GET` of a preview the server hasn't built yet (and has the original of) puts its build first in line and answers `404` `{"error": …, "previews": "queued" \| "failed"}` with `Retry-After: 3`; an original is only kept if its bytes hash to its name, previews must be LightCraft previews and arrive whole; a `PUT` over the user's [storage limit](#storage-limits) is `507`. **Resuming an upload:** an original that breaks off is kept (`tmp/original-<hash>.part`); `HEAD` of a file the server doesn't have yet answers `404` with `Upload-Offset: N` (the bytes kept, `0` if none), and `PUT` with `Content-Range: bytes N-<last>/<total>` carries on from there (`409` with `{"offset": N}` if the server has another number of bytes or another request is writing the file; a plain `PUT` starts over). Downloads of originals resume with `Range`. **`video`:** a `PUT` needs the digest of the copy's own bytes (128-bit, the same hash as a content hash) in `X-LightCraft-Digest` (`400` without), because a copy does not hash to the original's name; the server hashes what it receives and refuses a mismatch (`422`), a file that is not an MP4 or MOV it can read (`422`), one whose length differs from the video's by more than 1% (and half a second; `422`), a hash that names no video in the user's library (`404`), and any copy while lighter videos are off (`409`). It resumes like an original (`tmp/video-<hash>.part`, `HEAD` `Upload-Offset`, `Content-Range`) and may carry `X-LightCraft-Video: {"hardware": true}` (at most 1 KiB) to say a hardware encoder made it. With *Keep only copies at least 15% smaller* on, a copy that is not is dropped, the clip is marked "already efficient" and the answer is `200 {"kept": false, "efficient": true, "srcBytes", "dstBytes"}` (a kept copy answers `200 {}`). A `GET` of a copy that is not there is a plain `404` (no preview is built for it). The copy counts in `Usage.video.encoded` and in the storage limit |
| `GET`/`PUT /api/presets` | `{version, presets}` (`GET` gzipped, see above: a whole collection is tens of MB); `PUT` with a stale `version` → `412` with the current document |
| `GET`/`POST /api/shares`, `DELETE /api/shares/{id}` | the user's album links ([`proto::Share`](../crates/catalog/src/sync.rs): `password` and `upload` say what each asks and allows): `{shares: [...]}`; `POST {album, expiresDays?, originals?, password?, upload?}` → the new link (`400` for a folder or smart album or a password under 4 characters, `404` no such album, `409` over 200 links); `DELETE` takes one back |
| `GET /s/{token}`, `GET /s/{token}/{photo}[?play=1]`, `GET /s/{token}/{photo}/{thumb\|view\|original}`, `GET /s/{token}/download` | **no sign-in**: the album's page, a photo's page (`play`: the slideshow), the pictures, and Download All (a ZIP of the originals) ([above](#share-an-album)); `404` for anything else (unknown, ended or revoked token, a photo not in the album, `original` or `download` on a link that doesn't offer them), `401` until a link's password was typed, `429` when an address keeps guessing, `503` + `Retry-After` while the server is busy rendering |
| `POST /s/{token}/unlock`, `POST /s/{token}/upload` | **no sign-in**: a link's password (`password=…`, a form; the answer sets the cookie that opens the link), and photos a visitor adds (`multipart/form-data`, field `photos`, optional `name`; `303` back to the album with `?added=N&skipped=M`; `403` on a link that doesn't take photos, `507` over the owner's [storage limit](#storage-limits)) |
| `GET`/`PUT /api/docs/{name}` | the other shared settings, `name` one of `export-presets`, `metadata-presets`, `filter-presets`, `curve-presets`, `label-sets`, `keyword-sets`, `lut-profiles`, `prefs`, `preset-groups` (the order of the develop preset groups), `hidden-presets` (the presets and groups the user hid, one item each: `{id: "preset:<id>"}`, `{id: "group:<name>"}`), `privacy` (the Hidden password's hash and the blur choice; this name was missing from the list), `tracks` (the tracks a device recorded, in chunks, one item each, [above](#recorded-tracks)), `trips` (the saved trips, one item each), `trip-notes` (the notes of a trip, one item each; both [above](#trips)), `rolls` (the film rolls, one item each, [film-rolls.md](film-rolls.md)) and `shader-effects` (a native frontend's own shader effects, one item each, [above](#shader-effects-of-a-native-frontend)); every item has an `id`: `{version, items}` (a list; the whole request body is at most 24 MiB, above it the server answers 413; the server does not count items, but a device takes at most 2000 items of a document and loses the rest, so a document must stay under that), merged by the devices item by item like presets; `PUT` with a stale `version` → `412` with the current document; another name → `404`. A server from before tracks, trips, trip-notes, rolls and shader-effects answers 404 for them; the device then leaves that document alone and the rest of the sync goes on. Their versions come with every pull (`docs`) |
| `GET /api/docs/server-presets` | the presets an admin shares with every user ([admin page](#the-admin-page) → Presets): `{version, items}`, each preset `{id: "srv.…", name, group, settings}` and one item `{id: "hidden", presets, groups}` (built-in presets and groups hidden for everyone). The presets the admin disabled (`disabled: true` on the admin's copy) are left out, so older devices need nothing to respect it. Read-only (`PUT` → `403`); its version comes with every pull (`docs`) once an admin has written it. Devices take it as it is, never merge or send it |
| `POST /api/admin/login`, `POST /api/admin/logout` | the admin session ([above](#the-admin-page)): `login {user, password, remember?, cookie?}` → `{token, user}`, or with `cookie: true` (the page) `{user}` and a `Set-Cookie: lc_admin=…`; `remember` keeps it for weeks and across restarts; `logout` ends it (and clears the cookie). Anything else under `/api/admin/` takes the token as a bearer or the cookie (with `X-LightCraft-Admin` on what changes something) |
| `GET /api/admin/usage` | (admin session) the Overview's numbers ([`usage.rs`](../apps/lightcraft-server/src/usage.rs)): `{since, supported, cores, memory, history: [{at, cpu, machineCpu, rss, memUsed, requests, out}], users: [{name, devices: [{id, name, requests, in, out, busyMs, lastSeen}]}]}`. `history` is a sample of the machine every 30 s for the last 24 h, averaged to at most 240 points (`cpu`: the server's CPU in cores, `machineCpu`: the whole machine's, 0 to 1, `rss` and `memUsed`: the server's memory and what the machine or container uses, `requests` and `out`: the devices' requests and the bytes sent to them since the point before); `null` where the platform doesn't say (`supported` is false off Linux). The counts are in memory and start again with the server |
| `GET /api/admin/users` | (admin session) every user for the Users and Storage pages (and a native frontend's admin screens, through the same route): `{name, admin, photos, videos, albums, devices, bytes, folderBytes, quota, shares, folders, scan}` plus the videos' numbers `videoBytes` / `videoFiles` (their own files by the sizes the library knows), `videoCopies` / `videoCopyBytes` (the lighter copies the server keeps) and `videoSaved`. `photos` and `videos` leave out Recently Deleted and virtual copies. `bytes` is `null` while the server is still counting the files it keeps |
| `GET`/`POST /api/admin/users/{name}/check` | (admin session) the check of the user's originals for files cut short: `POST` starts one (`409` while one runs), `GET` answers `{running, done, total, report}`, `report` the last finished check (`{finished, files, unchecked, cut: [{path, size, missing?, why, photos}], unreadable}`; `path` is a library-folder place, or `uploads/<hash>` for the server's own copy) |
| `POST /api/admin/users/{name}/scan`, `…/rescan`, `…/previews/{generate\|rebuild\|pause\|resume}` | (admin session) the user's library folders: `scan` reads the files that are new or changed; `rescan` reads every file again; `previews/generate` builds the previews that are missing (and tries again the ones that failed); `previews/rebuild` builds every preview again (the library folders' photos and the originals devices uploaded; a device's to build when the user's previews are left to a device), replacing the ones there only as each new one is written (so a photo that can't be read keeps its preview), and is kept in the user's folder (`previews-rebuild.json`) until none is left, so a restart goes on with the previews older than the request; `pause`/`resume` stop and go on, for every user. The answer is the user's folders with their scan status (`full`: this scan reads every file; `previewsRebuilding`) |
| `GET`/`PUT /api/admin/video`, `POST /api/admin/video/{apply\|pause\|resume\|retry-failed}` | (admin session) lighter videos ([`video.rs`](../apps/lightcraft-server/src/video.rs), [docs/video.md](video.md#lighter-copies)). `GET` answers `{settings: {enabled, codec: "h264"\|"hevc", maxHeight: "original"\|1080\|720\|480, quality: "smaller"\|"balanced"\|"better", skipIfSmaller, serverFallback, helper}, state: "off"\|"idle"\|"paused"\|"encoding"\|"waiting", waitingFor: "helper"\|"nothing"\|null, paused, total, have, efficient, failed, noOriginal, left, queuedAgain, etaSecs, perMinute, bytes: {originals, encoded, saved}, serverCanEncode, helper: {seen, there}, encoding: [{user, name, done, total}], users: [{name, total, have, efficient, failed, noOriginal, left}], failures: [{user, hash, name, kind: "unsupported"\|"unreadable"\|"encoder", reason, at}]}`. `PUT` takes the fields to change (a field that is not one, or a value that is not one of its choices, is `400` and names it) and answers the same; the settings are kept in `<data>/video.json`, and a damaged file means the defaults. `apply` makes the copies again that were made with other settings (and the clips judged already efficient under other ones, or with *Keep only copies at least 15% smaller* since turned off) and looks again for originals the server did not have (`409` while lighter videos are off); `pause` and `resume` stop and go on (a pause stops the video being made, which starts again); `retry-failed` puts the failed videos back in the queue. Each answers the same as `GET` |
| `GET /api/admin/work`, `GET /api/admin/work/{kind}/{failed\|waiting\|skipped}`, `POST /api/admin/work/{kind}/{action}` | (admin session) every kind of work on photos in one shape ([`processing.rs`](../apps/lightcraft-server/src/processing.rs)); `kind` is `previews`, `search`, `text`, `faces`, `sensitive` or `video`. `GET work` (also `work` in `GET /api/admin/search`, and one of them in `GET /api/admin/video`) answers `{kind: {state: "off"\|"paused"\|"working"\|"waiting"\|"finished"\|"problems"\|"stuck", waitingFor: "hours"\|"turn"\|"device"\|"previews"\|"retry"\|"originals"\|"helper"\|"nothing"\|null, problem, retrySecs, on, paused, first, counting, total, done, left, waiting, failed, skipped, waits: {preview, original, device, retry}, doable, kept, running, devices, perMinute, etaSecs, lastSecs, now: [{user, name, photos, secs, done, total}], again: {done, total}\|null, actions: [action], users: [{name, the same counts, moved, away, seenSecs, problem, again}]}}`: each photo of the library that isn't deleted is in exactly one of `done`, `left`, `waiting`, `failed` and `skipped`, which add up to `total`; `doable` is what can be done here at all, `kept` previews that are there and couldn't be built again, `again` a rebuild of every preview. A list (`?offset=&limit=&user=`, 50 at a time, 500 at most) answers `{total, offset, photos: [{user, key, name, path, why: "failed"\|"retry"\|"preview"\|"original"\|"device"\|"skipped", reason, tries, at, retryAt}]}`; `failed` has the photos that are tried again too (`retry`). The actions are `pause`, `resume`, `first` (before the other models' work), `retry`, `skip`, `unskip`, `restart` (do every photo again) and `here` (take it back from the users' devices), with an optional body `{user?, keys?, list?}`: one user's photos, some of them by `key` (`retry`, `skip`, `unskip`), and for `skip` the list to skip (`failed`, or `waiting` for the photos without an original). They answer like `GET work`. What is kept: `<data>/users/<name>/processing.json` (failures and skips) and `<data>/processing/` (pauses, what was being done when the server stopped). A server from before answers `404` and sends no `work` |
| `GET`/`PUT /api/admin/presets`, `POST /api/admin/presets/import` | (admin session) the shared presets plus the built-in list (`builtin: [{id, name, group}]`); `PUT {version, items}` replaces them (a preset may carry `disabled: true`: kept here, not served to devices; `412` with the current document when stale; `400` naming a bad item); `import {files: [{name, data: base64}], group?}` → `{version, added, skipped, failed}` |
| `POST /api/render` | `{hash, name, settings, export}` → the encoded image (`X-LightCraft-Size: WxH`): the photo with this original, rendered with these edits and [export options](#exporting-on-the-server) · `404` no such original (or a server older than the route) · `422` can't be rendered · `503` busy, `Retry-After` |
| `GET /api/health` | `{ok, version}` (no sign-in) |
| `GET /…` | the web build (`--web`) |

Ops are the catalog's own (`lightcraft_catalog::Op`); the server applies each push to its copy of the library, all
or nothing, so it never stores a change that doesn't apply. Device-local ops (file paths, Local folders, History) are
refused. The server adds ops of its own for library folders (`AddPhoto`, `SetServerPath`, `SetContent`), in an id
space no device is given. An original kept in a library folder is served from there (`HEAD`/`GET`).

### Held pulls

A device with the app in front leaves one pull waiting at the server (`GET /api/ops?since=<its position>&limit=1&wait=25`)
instead of asking every few seconds. The server answers it at once when it has ops past that position, and otherwise
holds it until the user's library changes for their devices (a push, the presets, a shared document, a library folder
scan or a write from a shared album) or 25 seconds pass. The answer only says that the server moved: the device then
pulls the change with its ordinary pull, the one request that orders the library, so nothing about the order in which
changes are applied is different. Two devices showing different photos see each other's edits within a second.

Held pulls keep the timer's rhythm: the next one goes when the timed pull would have, so a device asks about every 26
seconds right after a change (instead of every 5) and every 30 seconds once it has been quiet for three minutes (as
before). In that last case a held pull covers 25 of every 30 seconds, and a change that lands in the other 5 waits at
most those 5 seconds (the next held pull is answered at once).

- **Never in the way.** The held pull is a side request: a push, a sign-in, reading the library or presence never waits
  for it, and the host doesn't count it as work (it comes back on its usual timer, not every half second). Nothing is
  held from the background, and `sync.now` (which waits for each answer) never holds one.
- **Older servers.** A server says it holds pulls with `wait` in every answer to a pull. One from before leaves it out,
  and its devices keep pulling on the timer, so old and new servers and apps all still sync.
- **Bounded.** A held pull keeps a connection's thread and one of the server's request places, so at most half of
  `--max-requests` are held at once (32 by default); past that a pull is answered at once and the device pulls on its
  timer. 25 seconds stays under the read timeouts of the usual reverse proxies (60 s and more) and of the devices (120 s).
  The time a pull is held doesn't count as the device's busy time on the admin page.
- **Failures.** A held pull that fails waits 30 s before the next (the timer pulls meanwhile); one answered early with
  nothing new (this device's own push, or a server that doesn't really hold) doubles the gap up to 30 s; one that
  brought news is followed after 1 s. An answer that can't be read counts as a failure.
- Not a new op or synced field: the catalog format (`format`, `SYNC_VERSION`) is unchanged.

Code: `crates/engine/src/cloud_sync/watch.rs` (device), `hold` and `Bell` in `apps/lightcraft-server/src/api.rs`
(server), `Driver::poll` in `crates/apphost/src/sync.rs` (host). Tests: `tests_cloud_sync.rs` (`a_pull_held_at_the_server_…`,
`nothing_is_held_at_an_older_server_…`, `a_hostile_answer_to_a_held_pull_…`) and `apps/lightcraft-server/tests/e2e.rs`
(`a_held_pull_is_answered_when_a_change_lands_…`, `a_device_holding_a_pull_…`).

## Security

- Passwords are argon2id hashes; device and admin tokens are 256-bit random, stored as SHA-256 hashes. The account
  files are readable by the server's user only.
- **Password guessing is throttled** by client address and by user name: five wrong passwords in a row are free
  (typos), then each further try must wait, doubling from a second up to 15 minutes (`429` with `Retry-After`).
  Behind a reverse proxy on the same machine or a private network, the client's address is taken from
  `X-Forwarded-For`.
- Requests that need no sign-in (signing in, first-run setup) are capped at 64 KiB; JSON at 64 MiB, photo files at
  16 GiB. Every answer says `X-Content-Type-Options: nosniff` and `Referrer-Policy: no-referrer`, the API's
  `Cache-Control: no-store`; the web build can't be framed by another site, the admin page has a strict Content
  Security Policy. The Caddy configuration adds HSTS.
- **A client that stalls is cut off.** The server's own HTTP layer closes a connection whose request head doesn't
  arrive within 10 s, whose body pauses for 60 s, or that is idle for 30 s; it caps a request's head at 32 KiB and
  64 headers, takes at most 512 connections (128 per address) and answers 64 requests at once (`--max-requests`;
  `/api/health` never waits for a place; at most half of them may be [held pulls](#held-pulls)). Request bodies must say their length: `Transfer-Encoding: chunked` gets `411`.
- **Other sites** can call the API from a browser only if listed with `--cors-origin`; nothing is added otherwise. Devices
  authenticate with a bearer token in a header, never a cookie, so a listed site can call the API only as a user who
  signed in to it. `/api/admin/…` never answers cross-origin calls.
- Library folders are set by admins only, must exist, and can't be (or hold) the server's data folder.

## Limits

v1, honestly:

- **The iOS app is a spike** ([ios.md](ios.md)): sync runs on the simulator (sign-in, upload with resume, server-built
  previews, pulling and downloading originals); it has not been run on a device, so TLS from a phone, the local-network
  prompt and syncing while the app is in the background are untested.
- **In the browser** synced previews and downloaded originals are kept in the browser's storage. Auto settings, white
  balance picks and exports up to 2560 px read the photo's preview when its original isn't there; larger exports
  need the original: **Photo ▸ Download Originals** first (the export says so). The browser can't have the server
  render a photo (export runs on the page's main thread), as the desktop and iOS apps can.
- **Settings that describe one computer stay on it**, by design: the folders (library, smart previews, the watched folder for auto import), the cache size, the external editor, what is shared for search, the window layout.
- **Sharing is links to a page**: visitors can see, download (if allowed) and add photos (if allowed), but there are
  no accounts for other people, no comments or likes on the page, and an album shared with several people is still
  one person's album (theirs to edit).
- **The server compacts its log** into a snapshot at 64 MiB and keeps the newest 16 MiB of it (tens of thousands of
  changes): a device behind by more than that reloads the library. (A device that is only a little behind keeps
  pulling; a pull reads just the part of the log it asks for.)
- **Library folders are read-only unless an admin makes one writable** ([above](#library-folders-photos-already-on-the-server)):
  then the server writes XMP sidecars and can file uploads there, never touching the photos themselves. Edits in
  read-only folders stay in the library.
- **Plain HTTP, sized for a household**: TLS is the proxy's or the tailnet's job ([above](#tls-a-reverse-proxy-or-a-private-network));
  the server itself is hardened against stalled clients ([Security](#security)), but it serves a thread per
  connection: right for a home server or a small group, not the open internet at scale.
- **Joining two existing libraries adds only**: [this library's photos are added to the server's](#when-this-library-and-the-servers-both-have-photos) (or replaced by it); photos without a content hash (very old libraries) can't be recognised as the same and are added again.
