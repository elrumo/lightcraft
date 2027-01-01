# The engine host (native frontends)

`lightcraft_apphost::host` (`crates/apphost/src/host`) runs the whole core behind a JSON message protocol, for a
frontend that is not Rust. The egui apps call `apphost` directly; a native app reaches the same code through this host.

- **One engine thread.** `Session` is `Send` but not `Sync`, so one thread (`lc-engine`) owns it and runs every command,
  render request and background pump, as the egui app's UI thread does. The frontend never waits on a lock held by
  background work.
- **The host drives the background work.** Between requests the engine thread does what the egui app's frame loop does:
  renders, saving, the activity stack, the self-hosted sync (`apphost::sync`), the face scan's pace (`apphost::faces`),
  exports (`apphost::export::Batch`) and imports (`apphost::import`), all shared with egui. A photo-understanding model
  that is ready (search by description, text, faces, sensitive content; downloaded in AI Models and turned on) looks at
  the photos it hasn't yet by itself (`Session::vision_catch_up`, the rule egui follows for sensitive content), with an
  `index` row in the activity stack; on a phone only while the app is in front. It runs on half the processors, on
  threads of its own below the default priority (`apphost::startup::index_threads`, `Vision::index_threads`), so the
  interface, the edit in hand and the system's own background work keep theirs; a desktop's at the lowest priority
  (`index_lowest`), on Apple silicon its efficiency cores, for a quarter of the energy. It waits between photos while
  the device is in Low Power Mode or hot (thermal state serious or worse), as the frontend reports with
  `vision.setHelperConditions`, and so do the background preview builds; the host's thread looks at a held run no more
  often than at an idle one. Left alone, that thread looks around every 250 ms, then every second, then (after about
  20 s with nothing asked, said or running) every 4 s; a request wakes it at once. A frontend may read the text in
  photos with the system's own models (`vision::set_host_text_reader`): that index is then the device's alone. It may
  also decode the video clips the core's decoders can't read (`files::set_host_clip_decoder`,
  [video.md](video.md#a-frontends-decoder)). A
  phone's host keeps those models in `Library/Caches/LightCraft/models/siglip2` (`apphost::startup::vision_models_dir`),
  for a build with their code.
- **Messages, not calls.** The frontend sends JSON requests and reads JSON events from a queue it polls on a thread of
  its own. Commands go through `Session::execute`, the entry point every frontend uses, so a frontend gets every engine
  command without binding code per command.
- **Pixels are leases.** A render's RGBA8 buffer stays in Rust until the frontend takes it by its token, and is released
  when the last copy of the picture goes. The engine keeps only the render's facts (key, size, histogram); a picture
  nobody took is dropped when a newer one for its slot arrives, and untaken pictures are capped at 256 MB.
- **The frontend holds presentation only.** No document logic, no edit geometry, no image math. Logic it needs that
  still lives in `ui-egui` moves down first (*Extraction rule*).

## Extraction rule

When a native frontend first needs logic that sits in `crates/ui-egui`, the same commit moves it down and switches egui to
it; it is never written twice.

| What | Where it goes |
|---|---|
| Geometry and edit math (crop handles, mask handles, spot pins, curve points, the canvas ↔ image mapping) | `geom`, `develop`, `color` |
| Behaviour of the session (a rule that changes the document) | an engine command |
| Threads, render scheduling, background pumps (import, export, sync, faces…), post-command policy | `apphost` |

A native frontend keeps view state and view-transform math only (fit, pan clamping, zoom anchor). Moved so far: the render
scheduler (`apphost::render::Scheduler`, egui's `Renderer` is it plus egui textures), the thumbnail request rules
(`Scheduler::request_thumb`), headless Export Now (`apphost::export`, shared with the MCP server) and the mobile start-up
(`apphost::startup`, shared with the egui iOS app), and switching libraries (`apphost::libraries`, shared with egui's File
menu).

## Protocol

`OpenConfig.chosen`: the library is one the user chose (as on a network share): it is never made anew where its folder
isn't, and one that won't open is an error, also with a phone's rules, never the demo library in its place. What the
start opened comes back with the `warnings` the user should see, the library's own included.

Requests are `{"id", "method", "params"}`; each gets a `reply` event with the same `id` (`result`, or `error: {code,
message}` where `code` is the engine's error kind — `unknownCommand`, `disabled`, `badParams`, `notSaved`… — or the
host's: `badRequest`, `unknownMethod`, `panic`, `closed`, `timeout`).

| Method | Params | Does |
|---|---|---|
| `engine.execute` | `{command, params}` | any engine command, and `app.export` (Export Now: on a worker with an activity row, ✕ stops it; answered when it ends, `cancelled` when stopped; `remember: false` keeps it from being what Export with Previous repeats: a photo dragged into another app); `library.inspectLightroom` / `library.importLightroom {path, updateExisting?}` likewise (`apphost::lightroom`, `path` the `.lrcat` or a folder holding it; `{status: true, cancel?}` answers at once); `enhance.superRes` runs the same way (Enlarging; answered with the new photo, or error `cancelled`); `library.browse {path, subfolders?}` too (`apphost::browse`: the grid shows the folder at once, its new files are read on a worker in the view's order and join it as Local records batch by batch as they are read, then changed sidecars are read again; answered with `library.browse`'s result when done, `cancelled` when another folder is chosen or ✕ stops it) |
| `import.scan` | `{paths}` | the files and folders for the import review, scanned on a worker (answered when done: `{candidates}`, each with `inTrash`) |
| `import.start` | `{paths \| indexes, …library.import params, albumName?}` | imports in the background in batches (one undo step; answered when done with what it added; with `tracks`, `tagged` and `named` count the photos placed from the recorded tracks, [`map.md`](map.md#auto-tag-from-the-recorded-tracks); with `convert`, also `converted: {count, originalBytes, bytes, withOriginals}` and `unconverted: {counts, files: [{path, reason, detail}]}`, [`import-convert.md`](import-convert.md)) |
| `engine.commands` | | every command with whether it can run now and why not |
| `host.state` | | the state below |
| `host.memory` | | what memory the engine holds: `engine` (its caches, `library.memory`) and `views` (the views' stage caches, CPU and GPU, and the pictures they show); `left`, the bytes iOS still lets the app use before it ends it (`null` elsewhere) |
| `host.uiCommands` | | egui's UI-only commands (`apphost::ui_commands`): `[{id, label, shortcut, menu}]`, for a menu bar and shortcut keys |
| `host.local` | `{roots, hidden, browseRoot?, command?: addRoot \| hide \| restoreHidden, path?}` | a Mac's Local places (`apphost::local`, shared with egui's sidebar): the built-in ones (Pictures, Desktop, Downloads, Home, the disks in `/Volumes`), the kept folders (`roots`, the app keeps them: Favorites) and the folder browsed; after the edit: `{roots, hidden, places: [{label, path}], owner, browseRoot, current}` |
| `host.local.subfolders` | `{path}` | a folder's subfolders (not hidden ones), listed on a thread of its own (a network share can take long): `[{name, path}]` |
| `host.libraries` | `{recent, forget?, clear?}` | the libraries to offer (`apphost::libraries`, shared with egui's File ▸ Open Library…, New Library… and Open Recent Library): `{recent, location, demo, libraries: [{path, name, exists, library, open, recent, modified, sync, icloud}]}`, the open one first, then the recent ones, then the other libraries in `location` (where the app keeps its libraries: next to its default one); each described without being opened, `sync` the server it syncs with (`{server, user, signedIn, joined}`, never the token) or `null`, and `icloud` is true for a library that keeps its photos in iCloud Drive. The recent list is the frontend's to keep: it is passed in and comes back as it should be kept (the open library first; one that was in `location` and is gone leaves it; `forget` takes one out, `clear` all). Paths inside the app's home folder are written `~/…`, here and in `OpenConfig.library` (an iOS app's container moves with each update) |
| `host.library.open` / `host.library.new` | `{path, existing?, recent?}` / `{name, location?, recent?}` | another library without restarting the engine: the one at `path` (an existing folder: the library it is, or the one folder in it that holds one, as Open Library… on a drive's or a network share's top folder; several there are refused; one with none becomes a library, unless `existing` is set or `path` is in `recent`: a library opened before is never made anew, as on an empty mount point a share left), or a new empty one called `name` in `location` (default: where the app keeps its libraries; a `location` that isn't there, such as a share that isn't connected, is refused). Checked before the open library is closed, which stays open when the other is refused (gone: never an empty one in its place; `libraryInUse`; `lightroomCatalog`; a name taken or no folder name) and comes back if opening still fails; refused while work runs that would land in it (an import, an export, a merge…: model downloads, the face scan and signing out don't hold it). The host lets go of what it held of the old library (renders, thumbnails asked for, candidates, a merge preview, sync requests in flight, Edit In's files) and the `state` event that follows has a new `libraryGeneration`. → `{path, name, photos, recent, library, warnings, relocated}` (`warnings`: what the person should know of the library, such as a lock its disk can't hold, as on some network shares; `relocated`: opened from another place than last time, `{from, photos}`: its photos, and those beside it on a share mounted elsewhere, followed) |
| `host.library.delete` | `{path, check?, recent?}` | deletes a library that isn't open, in the folder where the app keeps its libraries, with everything in it (a phone's; on a Mac's `desktop` profile it is refused: the Finder's Trash); `check: true` deletes nothing and answers what would go: `{name, bytes, capped, sync, unsent}` (`unsent`: changes its server hasn't had). → `{recent}` |
| `host.sidebar` | `{layout?, command?, params?}` | the albums sidebar's sections after one of egui's `view.sidebarSection` / `view.sidebarMoveSection` / `view.sidebarReset` (`apphost::sidebar`) on `layout` (the app keeps it): `{layout: [{id, hidden, collapsed}], shown}` |
| `host.lifecycle` | `{event}` | `resignActive`, `background` (save, pause the GPU, free memory and the idle models; on a phone the models' run stops, to start again when it is back), `active`, `memoryWarning`, `photoClosed` (the loupe is gone, back to the grid: its pictures, the decoded photos and the GPU's spare buffers are freed as a memory warning frees them, without the system asking), `terminate`. A memory warning and `photoClosed` keep what the decodes of recently asked photos found (what `photo.cameraTone`, `photo.localTone`, `photo.cameraMatch`, `photo.mattes` and `photo.lensProfile` answer; 32 MB at most): asked again, they answer without decoding the raw again |
| `host.merge.preview` | `{command: merge.hdr \| merge.panorama \| merge.hdrPanorama, ids?, options?}` | Photo Merge's preview on a worker (`apphost::merge`, shared with egui's dialog): the picture in slot `merge`, then the answer `{info, slot}`; a newer preview answers the older `cancelled` |
| `host.merge.start` / `host.merge.last` | `{command, ids?, options?, developed?}` | the full merge in the background (activity row, ✕ stops it); answered `{started}` at once, a message when it ends (a panorama made smaller than its photos' resolution says so, and why); `last` uses the options last merged with. `developed: [{id, path}]`: a panorama's photos as the frontend's own raw decoder developed them, all or none (`docs/merge.md`, *Photos a frontend developed*); the files may be deleted once it has answered |
| `host.merge.lastOptions` | `{command}` | the options of the last merge of that kind (kept in the library preferences; the defaults the first time): what the merge dialog opens with |
| `host.merge.cancel` | | drops the preview being drawn (the dialog closed) |
| `host.editIn` / `host.editIn.check` / `.originals` / `.claim` | `{ids?, mode?, format?, colorSpace?, bitDepth?}` / / `{ids?}` / `{paths}` | Photo ▸ Edit In (`apphost::external_edit`, the host half egui keeps in `ui.json`): `host.editIn` runs `photo.editExternal` and keeps the files it hands over in `external-edits.json` in the library folder, answering `{mode, copies: [{path, id, original}]}` for the app to open in the editor (image files with no `mode` answer `{ask: true}`: the Edit Photo choice); `.check` brings back what the editor saved (`photo.checkExternalEdits`; the host also runs it when the app becomes active, with a message saying what came back); `.originals` lists the original files themselves for Open Original in Other Editor; `.claim` takes files shared into the app that are named as a watched copy (a phone cannot hear an editor save) back to it |
| `host.exportPrevious` | | Export with Previous: the last export's options for the photos chosen now, on a worker like `app.export` |
| `host.admin.signIn` / `.call` / `.search` / `.signOut` / `.session` | `{server, user, password}` / `{method, path: [segment…], query?: {name: value}, body?, server?}` / / / | the sync server's admin API (`/api/admin/*`, what its web console does) for Settings ▸ Server Administration (`apphost::host::admin`): the admin session (not the Sync device's: the server keeps them apart) lives in the host, in memory; requests run on a worker thread and are answered when the server has; path segments and `query` values (text, numbers; null is left out) are percent-encoded there; without a session only `state` and `setup` work (against `server`); a `401` on a signed-in call ends the session (error `unauthorized`); a `412` (the shared presets changed by someone else first) is error `conflict`; `.search` is `GET search` with `progress` added, what its numbers mean for the Processing screen (whether the worker is at each index and on whose photos, the time left, each user's time left, waiting and failed counts and last problem), worked out as the web console does (`apphost::host::admin::search`) |
| `render.thumb` | `{photo, edge, priority?}` | a grid thumbnail (embedded raw previews first; cheap to repeat). Ask once, when the cell appears: while `render.retain` lists the photo and it has no picture, the host asks again every tick (a synced photo's small preview downloads only while asked for, and its thumbnail renders once it has landed) |
| `render.redrawThumb` | `{photos}` | the frontend draws these photos' thumbnails differently now with their settings unchanged (a native frontend's steadied clip, once it has measured the camera's motion): each thumbnail drawn before is drawn again at the size and priority it was asked at, and comes to the cell unasked (`Session::redraw_thumbnails`: its cached thumbnails are dropped, memory and disk, and its renders get a new key; so are those of every photo of its file, its virtual copies); the old picture stays until then. At most 1000 photos a call |
| `render.view` | `{photo?, width, height, draft?, before?, preset?, replacing?, amount?, applyCrop?, overlay?: {kind: mask, id, view?, color?, opacity?} \| {kind: allMasks, view?, color?, opacity?} \| {kind: spots, threshold?} \| {kind: pointColor, index} \| {kind: hdr} \| {kind: depth}, proof?: {space, destWarning?, displayWarning?}, zoom?: {drawn, visible: [x0, y0, x1, y1]}}` | the loupe's picture (`main`; a stand-in in `preview` until it is there; the reply's `key`, a string, is the render the picture will be, its image event's `key`: Lens Blur's "Rendering" badge waits for it), with a diagnostic overlay (the selected mask, Visualize Spots…); zoomed in (`drawn`: the photo's long edge as drawn, px; `visible`: the part on screen, as fractions) also the window on screen at the zoom scale (`region`, its image event's `window: {full: [w, h], x, y, w, h}` says where it goes; planned by `apphost::region`; draw it over `main` only while the two events' `edit` is the same: a drag redraws `main` alone); with `preset`, the photo with that preset, nothing committed (`hover`, the reply's `key` names its picture; `replacing`: over the photo as the last step's Undo leaves it): the Mac's preview while the pointer rests on a preset |
| `render.hdrDisplay` | `{on}` | the screen can (or can no longer) show the range above SDR white (the frontend tells at start and when it becomes active; `LIGHTCRAFT_HDR_DISPLAY=1\|0` forces it): an HDR edit's `main` and `region` pictures then render in HDR (CPU) and their `image` event carries `hdr: {token, width, height, peak}`, a lease of RGBA16F pixels (Display P3 encoded with the sRGB curve past 1, [hdr-display](hdr-display.md)); the 8-bit picture is then Display P3 too. Without it, or off, the SDR rendition as before |
| `render.displaySpace` | `{space: displayP3 \| srgb}` | the screen is Display P3 (an Apple device's): from now on the views render into its primaries, so colours between sRGB's gamut and P3's show, and every other picture (thumbnails, stand-ins) is converted to it (the core's display-profile path, `engine::display`, with a built-in Display P3 profile); each `image` event then says `space: "displayP3"`. The histogram (with its clipping warnings) and the clipping views count the picture as shown, in Display P3 (an sRGB version would clip every colour outside sRGB); the cached previews stay sRGB, exports are unchanged. `srgb`: back to sRGB pictures |
| `render.prefetch` | `{photos, width, height}` | prepares the neighbours |
| `render.variant` | `{photo?, preset \| profile \| version \| edited: true, amount?, edge?}` | a preview of the photo with a preset, profile or version, or as it is (Compare, Survey, the filmstrip) (slot `variant:<key>`); a preset's is of the original photo (its import settings, framed as it is), so the Presets panel's pictures don't follow the edit |
| `render.face` | `{photo?, rect, edge?}` | a face, as People shows it (`rect` as `people.list` and `faces.person` give it; slot `variant:<key>`) |
| `render.candidate` | `{index, edge?}` | an import candidate's thumbnail (slot `import:<index>`) |
| `render.cancel` | `{slots}` | stops rendering for slots |
| `render.retain` | `{thumbs, max?}` | the thumbnails on screen (queued renders of others are dropped) |
| `ui.reply` | `{id, result \| error}` | the app's answer to a `uiRequest` |

**For the system's own features** (a native frontend's search index, shortcuts, Handoff, Live Photos), engine commands
answer what they need: `catalog.describe {ids? | offset | after, limit}` is what a system index is told of each photo
(words to find it by, where and when it was taken; never a hidden, deleted or Local photo, and a `revision` to skip a
pass when nothing changed). A pass over the library pages by cursor: `after: 0`, then `after: next` until `next` is
null; each page starts where the last one ended, so the pass walks the catalog once, where an `offset` page walks it
from the start (and counts `total`) every time. `sync.status`'s `library` names the synced library a photo id belongs to on every device, and
`live.*` keeps a Live Photo's motion clip ([video.md](video.md#live-photos)).

**Live control channel.** With `LIGHTCRAFT_CONTROL_PORT=<port>` in the environment the host also listens on `127.0.0.1:<port>`
(`apphost::host::control`; off otherwise, loopback only, a first line that is not a request closes the connection). It speaks
the control protocol of [control-protocol.md](control-protocol.md): one `{"id","method","params"}` line in, one
`{"id","ok","result" | "error","code"?}` line out, so `lightcraft-cli mcp --connect 127.0.0.1:<port>` drives a native frontend
as it drives the egui app. `engine.*`, `render.*` and `host.*` are answered by the engine; `ui.*` go to the frontend as
`uiRequest`s, which it answers with `ui.reply` (the same path a script uses).

For a reader of the catalog files, `journalSeq` is the sequence it must have replayed before its catalog can reflect the
current state. It is `null` during an interaction or while changes have not been queued, and may lead the file while the
background writer is still working. Recheck the host state and file identity before returning a shadow read.

Events: `reply`; `image {slot, photo, key, token, width, height, final, draft, quick?, ms, histogram?, space?}` (slots
`thumb:<id>`, `thumbQuick:<id>`, `main`, `preview`, `before`…; `main`'s `histogram` comes with every sharp picture and
with a draft at most every 33 ms, a drag's ~120 pictures a second each carrying 1,024 numbers: keep the last one); `renderFailed {slot, photo, key, error}`; `state {state:
{catalogRevision, journalSeq, visibleGen, visibleCount, libraryGeneration, presetsGeneration, shaderEffectsGeneration, sensitiveRev, peopleRev, active, selectionCount, undo, redo,
interaction, activeMask, activeSpot, activeDeblur, unsaved, sync?, faces?, icloud?, photoLibrary}}` when any of it changes (`presetsGeneration`: changes
with the preset list, including presets the sync brings from another device: the Presets panel reads `presets.list`
again) (`shaderEffectsGeneration`: changes with the library's shader effects of a native frontend, those the sync brings
included: the frontend reads `shaderEffects.list` again, [sync.md](sync.md#shader-effects-of-a-native-frontend)) (`sensitiveRev`: changes when the photos flagged as possibly sensitive may have, a mark by the person
(`photo.markSensitive`), the server's list or this device's scores arriving; none of them is a catalog change, so
`catalogRevision` stays and the grid reads its photos again, for their `sensitive` flag, when this moves) (`peopleRev`: changes when the people found in the photos may have, the sync
server's list or faces found on this device; no catalog change either, so a view of people reads `people.list` again when
this or `catalogRevision` moves) (`faces`: the face scan's `{pendingPhotos, indexedFaces}` while recognition is on) (`icloud`: `{rev, epoch}` while
iCloud sync is on for the library: a new `rev` means there may be records to send, `icloud.changes`; a new `epoch` that the
engine forgot what the cloud has, so the frontend drops its own sync state and fetches everything again; see
[sync.md](sync.md#icloud-apple-devices-without-a-server)) (`photoLibrary`: the library's photos live in the system photo
library, see [sync.md](sync.md#a-library-whose-photos-live-in-the-photo-library)) (`activeMask` / `activeSpot` / `activeDeblur`: the Masking tool's
selected mask, the Remove tool's selected spot and the selected [Deblur](deblur.md) area, wherever they were chosen) (`sync`: the server sync for the cloud icon, `{state, server, pending, uploads,
downloads, reading, error}` with `state` one of `signedOut`, `signingOut`, `conflict`, `paused`, `error`, `syncing`, `idle`; absent for a local library, and
after a sign-out has emptied it, together with a new `libraryGeneration`: a frontend then drops whatever names the old
library's photos, as it does for any other library; see [sync.md](sync.md#signing-out)); `activity {tasks, held}` (the activity stack, and the work
that is paused, stopped or left to the server: [background-tasks.md](background-tasks.md#pause-stop-and-resume)); `message {text,
level}`; `copy {text}` (put it on the clipboard: a share link just made); `ask {dialog, params}` (show a dialog the
engine needs an answer from: `syncChoice`); `uiRequest {id, method, params}`; `closed`.

A slider drag: `develop.beginInteraction {label}`, then `develop.set {control, value}` with at most one in flight (the
newest value wins) and `render.view {draft: true}` right behind each (requests run in order: the draft renders as soon
as the engine has the value, without waiting for its answer to come back), then the last value, `render.view` for the
sharp picture and `develop.endInteraction` (one undo step: the picture renders while it is saved). Send each request
when it is due, not from a task that may start later: a value that arrives after `develop.endInteraction` is an edit
of its own, saved to disk on the engine thread while the sharp picture waits. The draft's size is learned per slider
(its `label`, `apphost::render::DraftBudget`). `LIGHTCRAFT_HOST_TRACE=1` prints every request the engine thread
handles (with its time) and every picture it sends, to stderr.
