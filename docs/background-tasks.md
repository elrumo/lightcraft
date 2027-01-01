# Long-running tasks and the activity stack

Everything that takes a while runs off the UI thread and shows up in **one** place: the activity stack in the
top-left corner under the top bar (issue #345). Each task has a row with its name, a progress bar (a sweep while
the amount of work isn't known), the count and what it's working on, ✕ if it can stop, and a pause button for the work
the device takes up by itself (*Pause, stop and resume* below). Quitting asks first while a task that can stop is
running. Agents see the same list through `activity.list` / `activity.cancel`, and `ui.inspect` reports it as `activity`
(and what is held as `heldWork`).

The registry is `lightcraft_engine::activity` (`crates/engine/src/activity.rs`, `Session::activity`). The stack is
`crates/ui-egui/src/panels/activity.rs`. Every job that can last more than a moment uses it; **don't add a progress
window, panel or progress toast of your own**. A dialog may still show progress inline (the Synchronize Folder
dialog counts files while it scans), and a toast at the end saying what happened is fine. A view saying its pixels
aren't final isn't progress either: the loupe's "Rendering…" pill (`loupe:rendering`) marks a stand-in or an
out-of-date render on the photo itself, and the render behind it holds no row (a slider drag replaces it many times a
second).

A device with a sync account also tells its *other* devices what is running, so their sync sheets can show it: each
row's `kind`, label, progress and age, never what it is on (a photo, a file; only a model download keeps its model's
name), at most six rows, and not the sync's own (`sync`, `signOut`, `cloudFolder`, `icloud`). Nothing to do when adding a
task: the row goes with the rest. How it travels: `docs/sync.md` → *Work on your other devices*.

## Adding a task

```rust
use lightcraft_engine::activity::{Cancel, Unit};

// when the job starts, with the cancel flag the worker already checks between files
let guard = app.session.activity.start("export", "Exporting", Cancel::Flag(cancel.clone()));
guard.progress(0, total as u64);

// every frame (or from the worker, through `guard.handle()`)
guard.progress(done as u64, total as u64);
guard.detail(&file_name);
```

- **Keep the guard for exactly as long as the job runs.** Put it in the struct the UI polls (`ExportTask`, `ScanTask`,
  `SyncRun`…), or move it into the worker thread. Dropping it removes the row, also when the worker panics, so a
  dead job never leaves a stuck bar. A worker that only reports progress takes a `TaskHandle` (`guard.handle()`,
  `Clone + Send`).
- **`kind`** is a stable camelCase id that agents filter by (`export`, `import`, `scan`, `sync`, `previews`,
  `download`, `ai`, `deblur`, `faces`, `signOut`, `cache`, `focus`, `saveMetadata`, `readMetadata`, `index`, `icloud`, `cloudFolder`…). **`label`** is a short English name in sentence case ("Building previews"). The stack shows it
  translated, so add it to every catalog in `crates/ui-egui/locales/`.
- **Progress:** `progress(done, total)`. A `total` of 0 means the amount of work isn't known yet, and the bar sweeps.
  `set_unit(Unit::Bytes)` makes the count read "12 of 340 MB"; `Unit::Percent` reads "40 %". The default `Unit::Count`
  reads "3 of 25".
- **Detail:** what the job is on (a file name, a model's name). Detail set by engine code is a name, never a sentence.
  UI code may set translated text.
- **Cancel:**
  - `Cancel::Flag(Arc<AtomicBool>)` adopts the flag the job already checks. The row's ✕, `activity.cancel` and the
    job's own Cancel then all set the same atomic.
  - `Cancel::Yes`: the job polls `guard.is_cancelled()` itself.
  - `Cancel::No`: the job can't stop; it gets no ✕ and doesn't make Quit ask.
  - `set_cancellable(false)` for a phase that has to finish once started (a Lightroom import adding its photos).
- **Work the device takes up by itself** (finding people, indexing, preparing previews, reading focus points, the work for
  the server) also says what it is: `guard.set_work(work::PEOPLE)`. That is what makes it something to pause and stop; see
  *Pause, stop and resume* below.
- **Speed and time left:** every row reports `rate` (units a second, from half-second steps of its progress; the first
  jump after it starts is not counted, so a download that resumes from what is on disk doesn't look fast) and `etaMs`
  (the time left at that rate). Both are empty while not known, and the rate is dropped after 3 s without progress.
- **Failures as they happen:** a task over many photos lists the ones it could not do so far with
  `handle.set_failed(ids)` (`failed` on the row, at most 1000), so a frontend can mark them failed rather than done
  before the task ends. The export does (from its batch's results so far, `run_batch_seen`); Stop is not a failure.
- **Taking turns:** work limited to a few at once takes a turn: `activity.try_turn(pool, limit)`, else
  `set_queued(true)` on its row and `activity.wait_turn(pool, limit, &cancel)` on its own thread, in the order asked
  (`None` when cancelled while waiting). Model downloads (`crates/engine/src/download.rs`) run two at once this way;
  the others show as `queued` rows that start by themselves, and ✕ takes one out of the line.
- **Quiet periodic work** shows no row: the auto-import folder listing runs every few seconds through
  `tasks::spawn(.., None, ..)`.

## Waiting in line

Jobs that must not run side by side share a lane (`activity::Lane`; for now only the preview builds: Build Previews and
the background Build / Discard Smart Previews). A call that sets `queue: true` while its lane is busy does not fail:
`Activity::enqueue` keeps what it was asked (`Request`: the command and its parameters, with the photos written out)
and `Session::start_waiting` runs it, under the id it had in line, once the lane is free. The engine calls it after
every command and the app every frame. `activity.list` shows a waiting task after the running ones (`waiting`,
`place`, `lane`); the activity stack in the app draws only running tasks. `activity.cancel` takes a waiting task out
of the line, `activity.cancel {all: true}` empties it, and opening another library drops it: the photos it names
belong to the old one. At most `MAX_WAITING` (100) tasks wait. Without `queue` a call is refused while its lane is
busy, as before. A waiting task whose start fails (there is no smart previews folder any more, say) is logged and the next in line goes on.

Image exports wait their turn their own way (`crates/ui-egui/src/export_task.rs`, issue #2965), not in a lane. An
export prepares its photos when it is asked for and keeps them while it waits, so it exports them as they were then,
and it keeps waiting when another library is opened (it still protects the originals of the library it was asked in).
A lane keeps only the request and plans the work when it starts, and drops it on a library switch. A waiting export is
an ordinary row (`kind: "export"`, label "Waiting to export", `waiting: false`) that the activity stack draws with its
✕; `export.queued` in `ui.inspect` counts them. At most `MAX_WAITING` exports wait; one more is refused. Print to PDF
and contact sheets are refused while an export runs or waits.
## Pause, stop and resume

✕ on an export ends that export. Work a device takes up by itself is different: it starts again whenever photos are
missing something, for hours on a big library, so ending one run of it stops nothing. A row with a `work` key belongs to
such work (`lightcraft_engine::work`), and the person can hold it back. So can they Rebuild Previews, a job they asked for
that takes hours for many photos:

| Command | Does |
|---|---|
| `activity.pause {id}` or `{work}` | it ends after the photo in hand and waits until it is resumed |
| `activity.stop {id}` or `{work}` | the same, meant to last: nothing starts it but the person. On a row without a `work` key, `activity.cancel` |
| `activity.resume {work}` | it goes on, also when it was stopped. The photos that are still missing are done; nothing is done twice |
| `activity.list` | `held`: what is held, `[{work, kind, label, state, done, total}]` |

- **`work`** is `people` (the recognition scan, `faces.pump`), `index` (`vision.index`), `previews` (`previews.prep`), `focus`
  (`focus.pump`), `smartPreviews` (the smart previews' look refresh), `rebuildPreviews` (`sync.rebuildPreviews`) or
  `helper:<part>` (what this device does for its server).
- **`state`** is `paused`, `stopped`, or `server`: nobody held it, the sync server is the one to do it and doesn't answer
  (`docs/faces.md` → *On this device or on the server*).
- **Held work has no row.** It isn't running, so nothing sweeps, nothing keeps a device awake and nothing counts it as busy;
  frontends draw `held` beside the rows. The host sends both in one event (`activity {tasks, held}`).
- **It is kept with the library** (`prefs.json` → `workHeld`), so it holds after a restart, and what was found stays.
- **Asking for the work ends the hold:** switching it on in Settings (`faces.enable`, `faces.setPlace {place: device}`,
  previews in `previews.prep.set`) or running it (`vision.index`, `focus.pump` with photos).
- **Rebuild Previews** is a job, not work that starts by itself. Nothing but the job knows its photos, so pausing puts those
  not begun in the hold (`photos`), and they are kept with the library as every hold is. Resuming asks for them again, and so
  does asking for other photos' previews meanwhile: it goes on with both. Stopped, it is over. (Closed while it *runs*, it is
  forgotten.)
- **For the server**, pausing keeps the part this device's (`vision.setHelperPaused`) and stopping gives it back to the server
  (`vision.setHelper` without it): stopped on this device, the server still has to do it.

A new kind of work: a key in `work.rs` (`OWN`), `set_work` on its row, `work_held(key)` where it would start **and** between its
photos, `work_end_run` to end the run in hand, and `work_asked_for(key)` where the person asks for it. A job that is over
once it ends (an import, an export, a download) needs none of it.

## Going on after the app closed

What was under way when the app closed goes on at its next launch (`crates/engine/src/unfinished.rs`, `unfinished.json` in
the library's folder):

- **A job that can be asked again** says how: `guard.set_request(Request { command, params })`, with the photos written out.
  While it runs, and while it waits in line, its request is in the file; the next launch puts it back in line under its
  lane. Its command must skip what is done already (Build Previews does), or the person sees it start over. Only jobs with
  a lane can (for now the preview builds). A job that is cancelled or ends is taken out.
- **Work the device takes up by itself** (`set_work`) needs nothing: it starts again and keeps what it found. The file only
  keeps how many photos it had in all, so the bar goes on from where it was (`Entry::shown`); a worker whose count
  differs from what the bar should say calls `activity.work_done(key)` when nothing is left.
- **A frontend's own jobs** (an import's review, an export) are the frontend's to keep. An export's `placedLog` parameter
  names a file each photo's result is added to as soon as its file is written: what is not in it is still to export.

The file is written when what is under way changes, so a crash loses nothing either. A job that brings the app down is
given up after `MAX_CRASHES` launches in a row that ended without the app being left or quit (`settle_unfinished`). An app
opts in with `Session::resume_unfinished` once its library is open; the command line and MCP don't, and leave the file alone.

## Examples in the code

| Job | Where | Shows how to |
|---|---|---|
| Export, contact sheet | `crates/ui-egui/src/export_task.rs` | adopt the job's flag; update the row each frame |
| Build Previews | `crates/engine/src/cmd/previews.rs` | move the guard into the worker thread |
| Smart previews' look refresh (opening a library) | `crates/engine/src/cmd/previews.rs` (`refresh_stale_smart_previews`) | a job no command starts: the row is made on its thread from a clone of `session.activity`, only once it has found work; `Cancel::Flag`; it waits for the photo on screen, builds a few photos at once (`smart_lanes`), each lane at the lowest priority on a rayon pool of its own, and ended early, leaves the rest for when it is resumed or the next opening (`set_work`) |
| Slideshow export | `crates/engine/src/cmd/slideshow.rs`, `crates/engine/src/slideshow_export.rs` | an engine command that owns its worker and row; progress from the worker through a `TaskHandle`; results read back by command |
| Folder metadata save / read | `crates/engine/src/cmd/folder_metadata.rs` | a job that needs the session, so a per-frame pump (`folder.metadataPump`) does a few photos at a time and the row's flag stops it |
| Model downloads | `crates/engine/src/face_download.rs` | report progress through a `TaskHandle` in shared state |
| Lightroom catalog import | `crates/ui-egui/src/lightroom_import.rs` | stop being cancellable for a phase that must finish |
| Finding people | `crates/engine/src/cmd/face_recognize.rs` | a continuous job kept in session state: `Cancel::No`, and `set_work`, so it is paused and stopped instead |
| AI Denoise | `crates/engine/src/denoise.rs` | a job that can't stop (`Cancel::No`, no `work`: no buttons) |
| Find Missing Photos (also on Other Drives) | `crates/ui-egui/src/tasks.rs` | a generic background task with a row (`kind: Some(..)`) |
| Show in File Manager, Open Log Folder, a sidebar folder's Show in File Manager (Linux) | `crates/ui-egui/src/menus/files.rs` | a generic background task (`tasks::spawn`, kind `revealFiles`, `Cancel::No`) around a blocking D-Bus call and opener; the row ends when the reveal helper returns (D-Bus answered, or the opener exited or outlived a short grace); only failures the helper reports in that time are toasted, and so is a fallback that opened one folder while other photos are elsewhere |
| Sign out (the wait, the clean-up) | `crates/engine/src/cloud_sync/leave.rs` | a row made by a state machine that has no job of its own (held in `SyncState`, created when the wait is first seen, also after a relaunch); ✕ until the point of no return, then `set_cancellable(false)` and the flag read again; a second row, `Cancel::No`, for the thread that removes the files |
| Cloud-folder sync pass | `crates/apphost/src/sync.rs` (`FolderPoll`) | the pass runs on a thread of its own (`lightcraft_engine::icloud::folder::run`); the row, `Cancel::No`, is made only once a pass has run for a second, so the 30 s polls that find nothing never flicker one; English label only so far |
| Work a native frontend does itself (a platform model download) | `crates/engine/src/cmd/activity.rs` (`activity.external`) | the frontend starts a `download` row (or `kind: ai` for its own models' work), reports `done` of 100 (or, with `unit: count`, of its `total`), watches `cancelling` for its id and ends the row |
| Reload from Disk | `crates/ui-egui/src/reload.rs`, `crates/engine/src/cmd/reload.rs` | a command split into plan / probe / apply so the app reads the files on a worker thread (`tasks::spawn_tracked`: progress and `Cancel::Flag`); the result is committed through `Session::execute_fn` (undo step, save, XMP auto-write), and dropped for a family and file a later-started reload has already updated (a superseded read still fills missing metadata on selected photos whose recorded content hash matches the bytes it read); `wait: true` runs it in place |
| Find Similar Photos | `crates/apphost/src/similar.rs` (shared by the frontends), `crates/ui-egui/src/find_similar.rs`, `crates/engine/src/cmd/similar.rs` | a command split into plan / measure / apply, whose reads are kept when it is stopped; the engine host runs it off its own thread too, so the app goes on meanwhile; a control request is answered when it ends (`Outcome::Later`) |
| Looking up lens profiles | `crates/ui-egui/src/lens_db.rs`, `crates/engine/src/cmd/lens_refresh.rs` | One `lensLookup` row counts files across batches. Cancellation stops new reads. Each completed batch enters the catalog journal without an undo step. |
| Reading focus points | `crates/engine/src/focus_scan.rs` | a worker paced by the UI's per-frame pump (`focus.pump {pace}`); `Cancel::Flag`; commits in batches without undo steps |
| Pasted AI masks | `crates/engine/src/segment/paste.rs` | one session-held guard per click (`kind: "segment"`), FIFO waiting rows, selection-count progress and independent cancellation; commit each paste atomically only after every result succeeds and destination settings remain unchanged |
| Auto Settings | `crates/ui-egui/src/auto_settings.rs`, `crates/engine/src/cmd/develop.rs` | a command split into prepare / run / apply: the app reads each target's thumbnail source and runs `auto_look::measured` ([auto.md](auto.md)) on a worker (`tasks::spawn_tracked`: progress per photo, `Cancel::Flag`; a cancel applies nothing); the result is refused when the library, the commit count or a target's settings changed meanwhile (an undo or a live edit changes settings without a commit), else committed as one "Auto" `Op::Batch` through `Session::execute_fn` (undo step, save, XMP auto-write); a photo that can't be read is left out and counted in the toast; CLI, MCP and scripts run the engine's inline command |
| Convert Negative of several photos, Measure Selection as a Roll | `crates/ui-egui/src/negative_task.rs`, `crates/engine/src/cmd/negative.rs` | a command split into plan / run / apply (`ConvertPlan`, `RollPlan`): the app snapshots each frame's read and settings, reads and measures the scans on a worker (`tasks::spawn_tracked`: kinds `convertNegatives` and `measureRoll`, progress per frame, `Cancel::Flag` checked between frames; a stop writes nothing); `apply` refuses when the library, the commit count or a frame's settings changed meanwhile, else commits one undo step through `Session::execute_fn`; `wait: true` and the CLI and scripts without a window run the command in place (an MCP call to an open window gets the pending answer: it adds no `wait`) |

## Testing

Assert the row (`session.activity.list()`: kind, label, total, `cancellable`), that `activity.cancel(id)` stops the
job, and that the row is gone once the job ends. `crates/ui-egui/src/tests/activity.rs` has the helpers, and the
job-specific tests show the pattern (`tests_sync.rs`, `export_task.rs`, `tests_denoise.rs`…). A row only appears
on screen once its task is 0.5 s old, so tests that click its ✕ wait for `activity:cancel:<id>` first.
