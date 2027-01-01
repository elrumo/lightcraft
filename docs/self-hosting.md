# Self-hosting LightCraft: deploy the server, connect your devices

This guide takes you from nothing to a LightCraft server of your own, with your desktop, browser and iPhone sharing one
library — like Lightroom's cloud, on a machine you own. The reference for everything here (protocol, merge rules,
limits) is [sync.md](sync.md).

What you'll have at the end:

- **One library per person**, shared by all their devices: photos, edits, albums, ratings, keywords, presets.
- **Your existing photo folders** (a NAS share, a backup disk) in that library, read where they are: never copied
  or moved, and written to (XMP sidecars, and a folder for your devices' uploads) only if you switch that on per
  folder ([library folders](sync.md#library-folders-photos-already-on-the-server)).
- **Links to albums** that anyone you send them to can open in a browser, with no account
  ([sharing](sync.md#share-an-album)): the photos by day, a slideshow, Download All, an optional password, and
  optionally a form for them to add their own photos to the album. You can revoke them any time.
- **The web app** at the server's address, and an **admin page** at `/admin` for users, devices, folders and
  each user's [storage limit](sync.md#storage-limits).

Sync is optional: LightCraft works without an account or a server, and nothing leaves a device until it signs in.

## 1. Pick how your devices will reach the server

| Setup | Address on your devices | HTTPS | Best for |
|---|---|---|---|
| **A. Your own domain** (Docker Compose + Caddy) | `https://photos.example.com` | automatic (Let's Encrypt) | reaching it from anywhere; every client, browser included |
| **B. Tailscale** | `https://nas.your-tailnet.ts.net` (with `tailscale serve`), or `http://nas:8080` | from Tailscale, or the tunnel itself | private access from anywhere, no open ports |
| **C. Home network only** | `http://192.168.1.20:8080` | none (traffic stays at home) | trying it out; devices that never leave home |

The server itself speaks plain HTTP. **Never open its port (8080) to the internet**: passwords and photos would
travel in the clear. Put it behind Caddy (A), keep it on a tailnet (B), or keep it on your home network (C). Whichever you pick,
`localhost` is never the address for another device: it names the device itself
([section 4](#the-address-for-another-device-is-not-localhost)).

### Anonymous telemetry

Official builds send two kinds of anonymous reports. Set `LIGHTBITES_TELEMETRY=0` (or `false`, `off`) in the server's
environment to turn both off; a build from source sends neither.

- **A heartbeat to lightbites.app** a minute after the server starts and every six hours, so the maker can see how many
  servers are installed, which versions and systems they run on and how they are used: a random install id the server
  makes and keeps in `/data/.lightbites-telemetry-id` (delete the file for a new one), the version, OS and processor type,
  whether it runs in Docker, the number of cores and a range for its memory, how long it has been up, whether search and
  people-finding are on, how many users, devices and library folders it has, *ranges* for the number of photos and videos
  and the storage they use (such as `1k-10k`), and how many requests it answered, how many devices were active and how
  many server errors it had lately. The server's log says when this is on. The site keeps no address with it.
- **Error events to Bugsink**: an install event (once per data directory, `.lightbites-telemetry-installed`), the user and
  device counts when the server starts, and the status class of each HTTP 5xx answer. Bugsink sees the server's network
  address as part of the connection.

Neither includes user or device names, photos, file names or paths, passwords, tokens or request bodies. The full list is
on [lightbites.app/privacy](https://lightbites.app/privacy).

## 2. Deploy the server

You need a machine that stays on — a home server, a NAS that runs Docker, a small VPS — with:

- **Docker** (with Compose) for the image, or nothing but the downloaded program for a Mac, Linux or Windows
  computer ([below](#the-program-macos-linux-windows)); a Rust toolchain only to [build it yourself](#from-source).
- **Disk** for what the server keeps: photos uploaded from devices (their originals), plus previews of every photo
  (~1 MB each) and the library itself. Library folders cost only their previews.
- **Memory**: 2 GB at least; 4 GB or more for big raw files (the server decodes each photo once to build its
  previews). The server sizes its work to the machine (CPU threads, previews and renders at once, from the cores and
  memory it sees, container limits included); change the numbers on the admin page under Overview → Limits.

Two ways to get it, both prebuilt for 64-bit Intel/AMD and ARM (Apple silicon, Raspberry Pi 4 and newer, most NASes):

- **The Docker image** on Docker Hub, [`elrumo/lightbites-server`](https://hub.docker.com/r/elrumo/lightbites-server)
  (the server and admin page; `:latest`, or a version such as `:0.14.0`, or `:0.14`). The browser editor is not
  bundled in this lightweight image; use the LightBites apps to browse and edit the library.
- **The program**, a zip per system from the
  [LightBites Server Releases](https://github.com/elrumo/lightbites-server/releases): `lightbites-server-<version>-<system>.zip`
  for `macos-arm64`, `macos-x86_64`, `linux-x86_64`, `linux-aarch64`, `windows-x86_64` and `windows-arm64`. It holds
  `lightbites-server` (`.exe` on Windows) and a `web` folder next to it, which the server serves by itself.

### A. Docker Compose with HTTPS on your own domain

1. Point a DNS name (`photos.example.com`) at the machine, and make ports **80 and 443** reachable from the internet
   (Caddy needs both to get its certificate).
2. Download the compose file and start the server and Caddy. `LIGHTCRAFT_PHOTOS` is optional: a folder of photos
   already on this machine, mounted read-only at `/photos` inside the container for
   [library folders](#add-library-folders-optional).

   ```sh
   curl -LO https://raw.githubusercontent.com/elrumo/lightcraft/main/apps/lightcraft-server/docker-compose.hub.yml
   LIGHTCRAFT_BIND=127.0.0.1 LIGHTCRAFT_DOMAIN=photos.example.com LIGHTCRAFT_PHOTOS=/srv/photos \
     docker compose -f docker-compose.hub.yml --profile https up -d
   ```

   To keep these settings, put them in a `.env` file next to the compose file (`LIGHTCRAFT_DOMAIN=…` on one line,
   `LIGHTCRAFT_PHOTOS=…` on the next, `LIGHTCRAFT_BIND=127.0.0.1` and `COMPOSE_PROFILES=https`) and run
   `docker compose -f docker-compose.hub.yml up -d` from then on.
3. Check that it runs: `docker compose -f docker-compose.hub.yml ps` shows the server as `healthy`, and
   `https://photos.example.com/admin` opens the server's admin page. Open the [LightBites server guides](https://lightbites.app/server)
   to connect the apps or use the browser client.
4. Get the one-time setup code: `docker compose -f docker-compose.hub.yml logs lightcraft` →
   `… enter the setup code ABCD-1234`.

Then go on with [first-run setup](#3-first-run-setup). (Every `docker compose …` below needs the same
`-f docker-compose.hub.yml`, or rename the file to `compose.yaml`.)

### B. Docker with Tailscale (or on your home network)

**On a tailnet**, with HTTPS from Tailscale (turn on MagicDNS and HTTPS certificates in the tailnet's admin console):

```sh
docker run -d --name lightcraft --restart unless-stopped -p 127.0.0.1:8080:8080 \
  -v lightcraft-data:/data -v /srv/photos:/photos:ro elrumo/lightbites-server
tailscale serve --bg 8080          # → https://<this machine>.<your tailnet>.ts.net
```

Devices on your tailnet then use `https://<machine>.<tailnet>.ts.net`. (Without `tailscale serve`, publish the port on
the tailnet address instead — `-p 100.x.y.z:8080:8080` — and use `http://<machine>:8080`: the tunnel encrypts it.)

**On the home network only (C)**, publish the port to the network:

```sh
docker run -d --name lightcraft --restart unless-stopped -p 8080:8080 \
  -v lightcraft-data:/data -v /srv/photos:/photos:ro elrumo/lightbites-server
```

and use `http://<the machine's address>:8080` (allow port 8080 in its firewall).

In both cases: leave out `-v /srv/photos:/photos:ro` if you have no photo folders to add; `docker ps` shows the
container as `healthy`; `docker logs lightcraft` shows the setup code. On a Synology or QNAP NAS, create a project
(Container Manager) or a container from the same image; the volume that holds `/data` must be writable by uid 10001.

### The program (macOS, Linux, Windows)

#### On a Mac: one command

```sh
curl -fsSL https://raw.githubusercontent.com/elrumo/lightcraft/main/apps/lightcraft-server/install.sh | sh
```

It downloads the newest server release for your Mac (Apple silicon or Intel), checks its checksum and installs it:
the program and the web app go to `~/Library/Application Support/LightCraft Server`, and a launchd agent starts the
server at every login and restarts it if it stops. It prints the admin page's address
(`http://localhost:8080/admin`, reachable from your other devices at `http://<this Mac's name>.local:8080`) and the
one-time setup code. Data is kept in `~/Library/Application Support/LightCraft Server/data`, the log in
`~/Library/Logs/LightCraft Server/server.log`. macOS may ask once to let it accept network connections: allow it.

Already downloaded the zip? Unzip it, clear the download flag once and run the same installer from inside it
(`--data DIR`, `--listen HOST:PORT` and `--web DIR` change where it keeps data, what it listens on and which web app
it serves; the default is `0.0.0.0:8080`, for a home network):

```sh
xattr -dr com.apple.quarantine lightbites-server-*-macos-*
./lightbites-server-*-macos-*/lightbites-server install
```

Stop, start and check it with `lightbites-server stop`, `start` and `status` (run from
`~/Library/Application\ Support/LightCraft\ Server/program/`): a stopped server stays stopped, also after the next
login, until you `start` it.

`status` exits with 1 when the server is stopped, and `status --porcelain` prints one word (`running`, `stopped` or
`not-installed`) for scripts. For a menu-bar icon with the status and Start / Stop items, run `lightbites-menubar`
(`lightbites-server install` puts it beside the server, starts it and has it start at every login with a launchd agent, `~/Library/LaunchAgents/ai.lightcraft.server.menubar.plist`; it calls these same commands; `--port N` sets the port its *Open Admin Page* item uses, and `install` passes the port of `--listen`). The icon is the LightBites icon with a status dot: green when the
server is running, grey when it is stopped and orange when it is not installed. *Quit* in its menu closes it until the next login; `uninstall` removes the agent.

Remove it with `~/Library/Application\ Support/LightCraft\ Server/program/lightbites-server uninstall`: it stops the
server and removes the agent and the program, and keeps your data. The Mac must be awake and logged in for the server
to answer (System Settings ▸ Energy: prevent automatic sleeping on a Mac used as a server).

#### On a Linux desktop: one command

`lightbites-server install` also works on Linux: it copies the program and the web app to
`~/.local/share/lightbites-server`, writes a systemd user service (`~/.config/systemd/user/lightbites-server.service`)
and starts it. The log is `~/.local/state/lightbites-server/server.log`. `stop`, `start`, `status` and `uninstall` work as on
a Mac (`stop` disables the service, so it stays stopped after a login). A user service runs while you are logged in; to
have it run from boot without a login, run `loginctl enable-linger $USER` once. There is no tray icon on Linux (it
would need GTK, which the product doesn't use). Run `stop`, `start`, `status` and `uninstall` from
`~/.local/share/lightbites-server/program/`, where `install` keeps the program: it is not on your `PATH`.

#### By hand

Unzip a download from the Releases page and run it from a terminal (Windows: PowerShell). On a Mac, if Gatekeeper
refuses the program ("cannot be verified"), clear the download flag once: `xattr -dr com.apple.quarantine lightbites-server-*`.

```sh
cd lightbites-server-0.14.0-macos-arm64
./lightbites-server --version
./lightbites-server serve --data ~/lightcraft-data       # http://127.0.0.1:8080 : this computer only
```

```powershell
cd lightbites-server-0.14.0-windows-x86_64
.\lightbites-server.exe serve --data C:\lightcraft-data
```

It serves the `web` folder beside it at `/` (or the one `--web DIR` / `LIGHTCRAFT_WEB` names), keeps everything in the
data folder, and prints the setup code in the terminal. To let your other devices reach it, listen on the network
(`--listen 0.0.0.0:8080`) **only on a home network or tailnet**; for the internet put Caddy or `tailscale serve` in
front of it (see the checklist at the end). A library folder's path is then the folder's real path (`/Volumes/Photos/ann`, `D:\Photos\ann`).

To keep it running, start it as a service:

- **Linux (systemd):** the unit [below](#run-it-as-a-service-linux-systemd).
- **macOS:** `./lightbites-server install` (below) does it: no service file to write.
- **Windows (Task Scheduler):** runs at start-up, without a window, and restarts after a failure. In an
  administrator PowerShell:

  ```powershell
  $a = New-ScheduledTaskAction -Execute "C:\lightbites-server\lightbites-server.exe" -Argument "serve --data C:\lightcraft-data" -WorkingDirectory "C:\lightbites-server"
  $t = New-ScheduledTaskTrigger -AtStartup
  $s = New-ScheduledTaskSettingsSet -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) -ExecutionTimeLimit 0
  Register-ScheduledTask -TaskName "LightCraft Server" -Action $a -Trigger $t -Settings $s -User "SYSTEM" -RunLevel Highest
  Start-ScheduledTask -TaskName "LightCraft Server"
  ```

  The setup code is then in the terminal only when you run the server by hand once first, or from the command line
  instead of the admin page: `lightbites-server.exe user add ann --admin --data C:\lightcraft-data`.

Updating the program: stop it, replace `lightbites-server` and the `web` folder with the new release's, start it.
The data folder stays.

### From source

```sh
git clone https://github.com/elrumo/lightcraft
cd lightcraft
```

Docker: `docker build -f apps/lightcraft-server/Dockerfile --build-arg SERVER_BRAND=packaging/lightbites-server/brand.env -t lightbites-server .` (`--target lite` leaves out the web
app; the first build takes 10–20 minutes), or `cd apps/lightcraft-server && LIGHTCRAFT_DOMAIN=photos.example.com
docker compose up -d --build` for the Caddy setup from source. Without Docker:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --locked --version "$(sed -n '/^name = "wasm-bindgen"$/{n;s/version = "\(.*\)"/\1/p;}' Cargo.lock)"
cargo xtask web                                   # the web app → target/web-site
packaging/lightbites-server/build.sh             # → target/release/lightbites-server (see below)
sudo install -m 755 target/release/lightbites-server /usr/local/bin/
sudo mkdir -p /opt/lightcraft && sudo cp -r target/web-site /opt/lightcraft/web
```

`cargo build --release -p lightcraft-server` alone builds the plain LightCraft server, `target/release/lightcraft-server`.

#### Building under another name

The server's name, program name, links, admin page icon and telemetry addresses are set when it is built, from the
environment (`apps/lightcraft-server/src/brand.rs` lists them; unset, the server is LightCraft's and sends no telemetry):

| Variable | LightCraft's value | What it sets |
|---|---|---|
| `LIGHTCRAFT_SERVER_PRODUCT` | `LightCraft` | the name pages and messages show ("LightCraft Server"); also `<NAME>_*` environment variables as aliases of `LIGHTCRAFT_*` |
| `LIGHTCRAFT_SERVER_COMMAND` | `lightcraft-server` | the program name in help, messages, install paths and the systemd unit |
| `LIGHTCRAFT_SERVER_MENUBAR` | `lightcraft-menubar` | the menu-bar program a Mac zip carries beside the server |
| `LIGHTCRAFT_SERVER_GUIDE_URL` | this repository's docs/self-hosting.md | the welcome page's guide links |
| `LIGHTCRAFT_SERVER_DOWNLOADS_URL` | this repository's releases | the welcome page's Downloads link |
| `LIGHTCRAFT_SERVER_ICON` | `assets/app-icon/…/128x128/…lightcraft.png` | the admin page's icon (a PNG, relative to the workspace) |
| `LIGHTCRAFT_SERVER_TELEMETRY_URL`, `LIGHTCRAFT_SERVER_BUGSINK_DSN` | none | where heartbeats and error events go |

LightBites' values are in `packaging/lightbites-server/brand.env`: `packaging/lightbites-server/build.sh` builds with
them and saves the program as `lightbites-server`, the Dockerfile reads them with `--build-arg
SERVER_BRAND=packaging/lightbites-server/brand.env`, and the release workflow and `tools/release-server.sh` do both.

### Run it as a service (Linux, systemd)

On this machine only, behind Caddy or `tailscale serve`. With a downloaded zip, put the program and its `web` folder in
`/opt/lightcraft` and point `ExecStart` there.

```ini
# /etc/systemd/system/lightcraft.service
[Unit]
Description=LightCraft sync server
After=network-online.target

[Service]
User=lightcraft
Environment=LIGHTCRAFT_DATA=/srv/lightcraft LIGHTCRAFT_LISTEN=127.0.0.1:8080 LIGHTCRAFT_WEB=/opt/lightcraft/web
ExecStart=/usr/local/bin/lightbites-server serve
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

```sh
sudo useradd --system --home /srv/lightcraft --create-home lightcraft
sudo systemctl enable --now lightcraft
journalctl -u lightcraft          # the setup code
```

Caddy in front of it is two lines (`photos.example.com { reverse_proxy 127.0.0.1:8080 }`); another proxy must allow
large request bodies (raw files: nginx's `client_max_body_size` defaults to 1 MB).

## 3. First-run setup

Open the admin page: `https://photos.example.com/admin` (or `http://<address>:8080/admin`).

1. **Create the admin.** Enter the setup code from the log, a user name and a password. (The code makes sure nobody
   else can claim a server that is already reachable; ten wrong tries replace it with a new one, logged again.)
2. **Add users** (Users ▸ Add user): one per person; each gets their own library. An admin is also an ordinary user.
3. **Overview ▸ Connect a device** shows the address to type on each device, with a Copy button.

The same from the command line, if you prefer (`docker compose exec` with Compose, `docker exec -it lightcraft`
with plain Docker, or `lightbites-server` directly):

```sh
docker compose exec -it lightcraft lightbites-server user add ann --admin     # asks for the password
docker compose exec -it lightcraft lightbites-server user add ben
```

### Add library folders (optional)

Folders of photos already on the server become part of a user's library, in place. On the admin page: **Users ▸
the user ▸ Library folders ▸ Add folder**, then the folder's path **as the server sees it** — inside Docker, under `/photos` — and
the name devices show (say `/photos/ann` named `Photos`). Or:

```sh
docker compose exec lightcraft lightbites-server folder add ann /photos/ann --name Photos
```

The server reads the folder right away (the tab shows the progress: files read, new photos, previews still to
build) and again every 15 minutes. Ratings, labels, keywords and Lightroom edits in XMP sidecars come along. Nothing
in the folder is ever written; the container only needs to read it (it runs as uid 10001: the files must be readable
by others, which is the usual `644`/`755`). Two people can be given the same folder; each gets their own photos of it.

## 4. Connect your devices

Each device needs the **server address**, a **user name** and its **password**. The password is sent once; the
device keeps a token of its own, which the admin page can sign out (Users ▸ the user ▸ Devices).

**Which library signs in matters:**

- The **first** device with photos to sign in to an empty server **uploads its library** (originals and previews).
  If a library folder already filled the server, it isn't empty.
- **Every other device signs in from a new, empty library**, and fills from the server.
- A library that has photos of its own, signing in to a server that has some, **asks what to do**: add its photos to
  the server's library (photos both have are kept once), or use the server's library instead (a copy of the old one is
  kept in its folder), or don't sync. Nothing syncs until you choose;
  [sync.md](sync.md#when-this-library-and-the-servers-both-have-photos) has the details.
  Or tick *Combine with the photos already on the server* in Settings ▸ Sync before signing in to merge at once
  (photos are matched by what they are, nothing is removed on either side).

Address typing: `photos.example.com` means `https://`; a bare address on your home network or tailnet
(`192.168.1.20:8080`, `nas:8080`, `100.101.102.103:8080`, `*.local`) means `http://`. Type the scheme to choose.

### The address for another device is not `localhost`

`localhost` and `127.0.0.1` reach only the computer you type them on. The admin page of a server on your Mac opens at
`http://localhost:8080/admin` there, but an iPhone, an iPad or a second Mac given that address looks for a server on
itself, finds none, and sync says `Can't sync: can't reach the server: Connection refused (os error 61)`. Every other
device needs the server computer's address on your network:

1. **Let the server listen on the network.** In the LightBites Mac app: Settings ▸ This Mac's Server, turn on
   **Allow other devices on the network**, then **Apply and Restart**. Without it, only that Mac reaches the server. A
   program started by hand needs `--listen 0.0.0.0:8080` (the one-command install and `install` do this by default),
   and Docker needs the port published to the network (`-p 8080:8080`, not `-p 127.0.0.1:8080:8080`). macOS may
   ask once to allow incoming connections, and Windows to allow the program through its firewall (private networks
   only): allow it.
2. **Find the computer's address.** On a Mac: System Settings ▸ Network ▸ your Wi-Fi or Ethernet connection shows its
   IP address (like `192.168.1.23`), and System Settings ▸ General ▸ Sharing shows its local hostname (like
   `studio.local`, which keeps working when the IP address changes). On another computer or a NAS: its IP address from
   the router or its network settings. If the Mac app's This Mac's Server screen lists an address for other devices,
   use that one.
3. **Type it on the other device**, with the port the server listens on (`8080` unless you changed it):
   `http://192.168.1.23:8080` or `http://studio.local:8080`, in Settings ▸ Sync, with the user name and password made
   on the admin page. Opening the same address in a browser on that device should show the server's page. (The
   LightBites apps can also [find the server themselves](#devices-find-the-server-on-their-own) on the same network.)
4. **Keep both devices on the same network** (the same Wi-Fi, or the same Tailscale tailnet). A guest Wi-Fi that
   keeps devices apart, a VPN that sends all traffic elsewhere, and mobile data cannot reach a home address.
5. **Away from home**, use a tailnet address or a public `https://` address with your own domain
   ([section 1](#1-pick-how-your-devices-will-reach-the-server)); never forward port 8080 on your router.

### Devices find the server on their own

While the server listens on a network address (not `127.0.0.1`), it announces itself on that network over Bonjour
(mDNS, a `_lightbites._tcp` service). In the LightBites apps, **Settings ▸ Sync** lists the servers it finds under
**On This Network** while you are signed out: tap one to fill in its address, then type your user name and password.
Typing an address and the list from your other devices (iCloud) work as before; this only saves the typing when the
server is on the same network.

The announcement says the server's name (this computer's name, or `--name` / `$LIGHTCRAFT_NAME`), a host name of its
own such as `lightbites-3f2a9c.local`, the port and the version. Nothing about users or photos. The six digits are
kept in a `server-id` file in the data folder, so an address a device saved keeps working after a restart. It does
not make the server reachable from anywhere it was not: the network rules above still decide that, and signing in
still needs a user name and password.

- **Turn it off** with `--discovery off` or `LIGHTCRAFT_DISCOVERY=off`.
- **Docker:** a container on Docker's default network cannot send multicast to your network, so the server stays
  quiet there and says so in its log. On Linux, `network_mode: host` (`--network host`) with
  `LIGHTCRAFT_DISCOVERY=on` makes it announce. Docker Desktop on a Mac or Windows cannot: use the address, or run the
  program.
- **iPhone and iPad** ask once to let LightBites find devices on the local network. If the answer was No, turn it on
  in Settings ▸ Privacy & Security ▸ Local Network.
- **It does not cross** a guest Wi-Fi or "client isolation" that keeps devices apart, a VLAN, a VPN, or a firewall
  that blocks UDP port 5353. A server that stops without saying goodbye (a crash, a power cut) leaves the list within
  two minutes.

### Desktop (macOS, Windows, Linux)

Sync isn't in a released build yet: build the app from the same source as the server
(`cargo build --release -p lightcraft`, then run `target/release/lightcraft`; on a Mac,
`packaging/macos/package.sh --arch aarch64` makes a `LightCraft.app` on a DMG). Keep the apps and the server on the
same version.

1. **First device** with your photos: open your library as usual. **Other devices**: **File ▸ Open Library…** (also in
   Settings ▸ General) and pick a new, empty folder.
2. **Settings ▸ Sync** (or click the cloud icon in the top bar): server address, user name, password, **Sign In**.
3. The cloud icon shows what's happening (synced, syncing with what's queued, paused, error). The library fills from
   the server: thumbnails first, the smart preview of each photo you open, originals when you ask for them.

Then:

- **Server Folders** in the sidebar lists the library folders on the server; a click shows a folder's photos,
  right-click to create an album from it, make it available offline or download its originals.
- **Make Available Offline** (right-click an album, or Photo ▸ Make Available Offline) keeps photos editable without
  a network; **Photo ▸ Download Originals** fetches full-size files (Settings ▸ Sync can keep every original).
- **File ▸ Pause Syncing / Sync Now**; Settings ▸ Sync ▸ **Sign Out** sends what is left, signs the device out on the
  server and removes the library from this device: it stays on the server, and the next user to sign in starts from an
  empty library of their own ([sync.md](sync.md#signing-out)).

### Web (any modern browser)

1. Open the server's address (`https://photos.example.com`). The server serves the web app.
2. **Settings ▸ Sync**: the address is filled in; type the user name and password, **Sign In**. A new browser
   library starts with demo photos; they don't count, and the server's library replaces them.

Good to know:

- The library lives in that browser's storage (back it up with File ▸ Back Up Library…; your photos are safe on the
  server either way). Use **one tab** at a time.
- **HTTPS is best.** Over plain HTTP from another machine (`http://192.168.1.20:8080`), the app still works but uses
  IndexedDB, and can't protect against two tabs writing at once.
- Editing works on previews; exporting at full size and a few other commands need the original in the browser:
  **Photo ▸ Download Originals** first.
- To start over in a browser (another user, or a server set up again): open the address with `?reset` (it deletes
  what that browser stores, after asking).

### iPhone and iPad

The iOS app is in an early stage: it builds from the source and installs with [xtool or Xcode](ios.md#build-and-run-with-xtool)
(there is no App Store version yet), and **its sync has not been run on a device yet** — expect rough edges. It
syncs exactly like the desktop app:

1. The app's library starts with demo photos: it signs in as a new library and fills from the server. (A phone that
   already has photos of its own asks whether to add them to the server's library or to use the server's.) The cloud
   button on the grid shows what syncing is doing, here and on the server: uploads, downloads, scans, previews.
2. **Settings ▸ Sync** (in the phone layout, from the menu): address, user name, password, **Sign In**. The device
   appears on the admin page under its name (iPhone, iPad).
3. For a server on your home network, allow LightCraft when iOS asks for **Local Network** access (Settings ▸ Privacy
   & Security ▸ Local Network if you declined).

The app checks certificates against the usual public roots: Let's Encrypt (Caddy) and Tailscale certificates work,
a self-signed one doesn't. Plain `http://` works on the home network and over Tailscale.

### Command line and agents

```sh
lightcraft-cli run --library ~/LightCraft-synced sync.signIn server=photos.example.com user=ann password=… sync.now wait=true
```

## 5. Running it

- **Updating:** `docker compose -f docker-compose.hub.yml pull && docker compose -f docker-compose.hub.yml up -d`
  (plain Docker: `docker pull elrumo/lightbites-server`, remove the container and run it again; the program: replace
  it with the new release's; from source: `git pull` and rebuild). The data stays in its volume; the library is upgraded on open. **Update the apps too:** a
  newer server's library can be one an older app can't read.
- **Backups:** everything the server keeps is in its data folder (the `lightcraft-data` volume, `/srv/lightcraft`
  without Docker); your library folders stay where they are, so back them up as you already do. A consistent copy:

  ```sh
  docker compose stop lightcraft
  docker run --rm --volumes-from "$(docker compose ps -aq lightcraft)" -v "$PWD:/backup" \
    debian:bookworm-slim tar czf /backup/lightcraft-data.tgz -C /data .
  docker compose start lightcraft
  ```

- **Storage clean-up** (admin page, or `lightbites-server gc`): removes files of photos deleted for good.
- **Storage limits** (admin page ▸ Users ▸ the user ▸ Storage limit, or `lightbites-server user quota ann 200G`): the
  most the server keeps for one person; uploads over it wait, nothing is deleted. Library folders don't count.
- **Logs:** `docker compose logs -f lightcraft`; `LIGHTCRAFT_LOG=debug` for more.
- **Settings:** every `LIGHTCRAFT_*` variable of the server (`LIGHTCRAFT_DATA`, `_LISTEN`, `_LOG`, `_SCAN_INTERVAL`, `_PREVIEW_THREADS`, …) also works as `LIGHTBITES_*`; when both are set, `LIGHTBITES_*` wins.
- **Scans of library folders:** every 15 minutes (`LIGHTCRAFT_SCAN_INTERVAL`, minutes; `0` = only at start and from
  the admin page's **Scan for changes**; its arrow also offers **Rescan everything**, which reads every file again). A
  disk that isn't mounted is skipped, never read as everything deleted.

## 6. When something goes wrong

| What you see | What to do |
|---|---|
| `Can't sync: can't reach the server: Connection refused (os error 61)` on an iPhone, iPad or second Mac | The address is `localhost` or `127.0.0.1`, which is the device itself. Use the server computer's network address and let the server listen on the network: [section 4](#the-address-for-another-device-is-not-localhost). |
| `can't reach the server: …` | Check the address, the port (`8080` unless you changed it) and the scheme (`https://` behind Caddy or `tailscale serve`, `http://` with the port on a home network or tailnet), that the container is `healthy`, that the server listens on the network and the firewall allows the port, and that both devices are on the same network (no guest Wi-Fi that keeps devices apart, no VPN, not mobile data). Open the address in a browser on the device: the server's page should load. |
| The server isn't listed under **On This Network** in Settings ▸ Sync | Typing its address always works. To be listed it must listen on the network (not `127.0.0.1`), run outside Docker's default network (or with host networking and `LIGHTCRAFT_DISCOVERY=on`), and be on the same network as the device, with no guest Wi-Fi or client isolation between them and UDP port 5353 open. On an iPhone or iPad, Settings ▸ Privacy & Security ▸ Local Network must allow LightBites. [Details](#devices-find-the-server-on-their-own). |
| `Permission denied (os error 13)` or `can't write in the data folder /data` when you add a user or create the admin; the container is `unhealthy` | The `/data` volume doesn't belong to the server's user: [repair it](#the-server-cant-write-in-its-data-folder). |
| `wrong user name or password` | Check them on the admin page (Reset password). |
| `too many wrong passwords: try again in N s` | Wait: after five wrong passwords each try waits longer (up to 15 minutes), per address and per user name. |
| The app asks **Sync This Library** after you sign in | This library and the server's both have photos. **Add this library to the server's** uploads this one into it (photos both have are kept once), **Use the server's library instead** replaces this one (a copy is kept in its folder), **Sign Out** leaves things as they are. Details: [sync.md](sync.md#when-this-library-and-the-servers-both-have-photos). |
| `this library is a copy of another library on that server` | The server was set up again (or the user's library replaced): remove the library from this device (Settings ▸ Sync ▸ **Remove Library from This Device…**; what hasn't reached the server is lost) and sign in again, or sign in from a new library; in a browser, `?reset` on the address also clears everything. |
| `the server signed this device out` | The device was signed out on the admin page, or its user removed: sign in again as the same user, or (Settings ▸ Sync ▸ **Remove Library from This Device…**) remove the library to sign in as someone else. A sign-out that was waiting for the server never removes anything on its own. |
| The admin page asks for a setup code | No admin exists yet: the code is in the server's log. |
| A library folder `isn't there (not mounted?)` / `is empty but had photos` | The path is the one inside the container (`/photos/…`); check the volume mount, and that uid 10001 can read it. |
| Photos without thumbnails for a while | Their previews are still being built (admin page ▸ Users ▸ the user ▸ Library folders shows how many are built and left, and which photos are being built now). |
| Uploads of big raws fail behind your own proxy | Allow large request bodies (nginx: `client_max_body_size 0;`). |
| `over the storage limit` | The user's [storage limit](sync.md#storage-limits) is reached: raise it on the admin page, or free room (delete photos for good, then clean up storage). |

### The server can't write in its data folder

The server in the image runs as uid 10001 and must own its `/data` volume. A new volume takes its owner from the image, and
the images `0.21.1` to `0.23.0` had the wrong one: with a volume made by them the server starts but saves nothing, and
adding a user answers `Permission denied (os error 13)`. (Volumes made by an older image are fine.) Newer versions say so
in the log, `can't write in the data folder /data`, and the container is `unhealthy` until it is repaired.

1. Find the volume's name with `docker volume ls`. Compose puts the project's name in front:
   `lightcraft_lightcraft-data`, for example.
2. Give it to the server's user:

   ```sh
   docker run --rm -u 0 -v <volume>:/data --entrypoint sh elrumo/lightbites-server:latest \
     -c 'touch /data/.keep && chown -R 10001 /data'
   ```

   (The `.keep` file matters: Docker gives a volume that is still empty the image's owner again, each time it is used.)
3. Add the user again. The server doesn't need a restart, and the container is `healthy` within a minute.

If `/data` is a folder of the machine instead (`-v /srv/lightcraft:/data`), run `sudo chown -R 10001 /srv/lightcraft`.
Without Docker, the folder must belong to the user the server runs as.

## Security checklist

- Only Caddy (443), `tailscale serve`, or your home network reaches the server — never port 8080 from the internet.
- Strong passwords (8 characters at least are required). Sign out devices you no longer use (admin page ▸ Users ▸ the user ▸ Devices); an app's own **Sign Out** also removes its token from the server.
- Library folders mounted read-only (`:ro`), unless you want the server to write XMP sidecars or file uploads there
  (then mount that one `:rw`, make it writable for uid 10001, and switch it on in the admin page).
- Album links are secret addresses: send them to people you'd send the photos to, give them an end date (and a
  password, for one that may travel further), and revoke the ones you no longer need (Settings ▸ Sync ▸ Shared Links,
  or the admin page). A link that lets people add photos fills its owner's storage: give that user a storage limit.
- The web app on another site needs that site named with `--cors-origin` (`LIGHTCRAFT_CORS`); leave it off otherwise.
- Keep the server and the apps updated together.

What the server does on its side — throttling password guessing, hashed passwords and tokens, size limits, headers —
is listed in [sync.md → Security](sync.md#security).
