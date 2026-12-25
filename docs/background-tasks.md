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
  `download`, `ai`, `deblur`, `faces`, `signOut`, `cache`, `focus`, `index`, `icloud`, `cloudFolder`…). **`label`** is a short English name in sentence case ("Building previews"). The stack shows it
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

## Pause, stop and resume

✕ on an export ends that export. Work a device takes up by itself is different: it starts again whenever photos are
missing something, for hours on a big library, so ending one run of it stops nothing. A row with a `work` key belongs to
such work (`lightcraft_engine::work`), and the person can hold it back:

| Command | Does |
|---|---|
| `activity.pause {id}` or `{work}` | it ends after the photo in hand and waits until it is resumed |
| `activity.stop {id}` or `{work}` | the same, meant to last: nothing starts it but the person. On a row without a `work` key, `activity.cancel` |
| `activity.resume {work}` | it goes on, also when it was stopped. The photos that are still missing are done; nothing is done twice |
| `activity.list` | `held`: what is held, `[{work, kind, label, state, done, total}]` |

- **`work`** is `people` (the recognition scan, `faces.pump`), `index` (`vision.index`), `previews` (`previews.prep`), `focus`
  (`focus.pump`) or `helper:<part>` (what this device does for its server).
- **`state`** is `paused`, `stopped`, or `server`: nobody held it, the sync server is the one to do it and doesn't answer
  (`docs/faces.md` → *On this device or on the server*).
- **Held work has no row.** It isn't running, so nothing sweeps, nothing keeps a device awake and nothing counts it as busy;
  frontends draw `held` beside the rows. The host sends both in one event (`activity {tasks, held}`).
- **It is kept with the library** (`prefs.json` → `work_held`), so it holds after a restart, and what was found stays.
- **Asking for the work ends the hold:** switching it on in Settings (`faces.enable`, `faces.setPlace {place: device}`,
  previews in `previews.prep.set`) or running it (`vision.index`, `focus.pump` with photos).
- **For the server**, pausing keeps the part this device's (`vision.setHelperPaused`) and stopping gives it back to the server
  (`vision.setHelper` without it): stopped on this device, the server still has to do it.

A new kind of work: a key in `work.rs` (`OWN`), `set_work` on its row, `work_held(key)` where it would start **and** between its
photos, `work_end_run` to end the run in hand, and `work_asked_for(key)` where the person asks for it. A job that is over
once it ends (an import, an export, a download) needs none of it.

## Examples in the code

| Job | Where | Shows how to |
|---|---|---|
| Export, contact sheet | `crates/ui-egui/src/export_task.rs` | adopt the job's flag; update the row each frame |
| Build Previews | `crates/engine/src/cmd/previews.rs` | move the guard into the worker thread |
| Smart previews' look refresh (opening a library) | `crates/engine/src/cmd/previews.rs` (`refresh_stale_smart_previews`) | a job no command starts: the row is made on its thread from a clone of `session.activity`, only once it has found work; `Cancel::Flag`; it waits for the photo on screen, runs at the lowest priority on a rayon pool of its own, and stopped, leaves the rest for the next opening |
| Slideshow export | `crates/engine/src/cmd/slideshow.rs`, `crates/engine/src/slideshow_export.rs` | an engine command that owns its worker and row; progress from the worker through a `TaskHandle`; results read back by command |
| Model downloads | `crates/engine/src/face_download.rs` | report progress through a `TaskHandle` in shared state |
| Lightroom catalog import | `crates/ui-egui/src/lightroom_import.rs` | stop being cancellable for a phase that must finish |
| Finding people | `crates/engine/src/cmd/face_recognize.rs` | a continuous job kept in session state: `Cancel::No`, and `set_work`, so it is paused and stopped instead |
| AI Denoise | `crates/engine/src/denoise.rs` | a job that can't stop (`Cancel::No`, no `work`: no buttons) |
| Find Missing Photos | `crates/ui-egui/src/tasks.rs` | a generic background task with a row (`kind: Some(..)`) |
| Sign out (the wait, the clean-up) | `crates/engine/src/cloud_sync/leave.rs` | a row made by a state machine that has no job of its own (held in `SyncState`, created when the wait is first seen, also after a relaunch); ✕ until the point of no return, then `set_cancellable(false)` and the flag read again; a second row, `Cancel::No`, for the thread that removes the files |
| Cloud-folder sync pass | `crates/apphost/src/sync.rs` (`FolderPoll`) | the pass runs on a thread of its own (`lightcraft_engine::icloud::folder::run`); the row, `Cancel::No`, is made only once a pass has run for a second, so the 30 s polls that find nothing never flicker one; English label only so far |
| Work a native frontend does itself (a platform model download) | `crates/engine/src/cmd/activity.rs` (`activity.external`) | the frontend starts a `download` row (or `kind: ai` for its own models' work), reports `done` of 100 (or, with `unit: count`, of its `total`), watches `cancelling` for its id and ends the row |
| Reload from Disk | `crates/ui-egui/src/reload.rs`, `crates/engine/src/cmd/reload.rs` | a command split into plan / probe / apply so the app reads the files on a worker thread (`tasks::spawn_tracked`: progress and `Cancel::Flag`); the result is committed through `Session::execute_fn` (undo step, save, XMP auto-write), and dropped for a photo a later-started reload has already updated; `wait: true` runs it in place |
| Find Similar Photos | `crates/ui-egui/src/find_similar.rs`, `crates/engine/src/cmd/similar.rs` | a command split into plan / measure / apply, whose reads are kept when it is stopped; a control request is answered when it ends (`Outcome::Later`) |
| Reading focus points | `crates/engine/src/focus_scan.rs` | a worker paced by the UI's per-frame pump (`focus.pump {pace}`); `Cancel::Flag`; commits in batches without undo steps |

## Testing

Assert the row (`session.activity.list()`: kind, label, total, `cancellable`), that `activity.cancel(id)` stops the
job, and that the row is gone once the job ends. `crates/ui-egui/src/tests/activity.rs` has the helpers, and the
job-specific tests show the pattern (`tests_sync.rs`, `export_task.rs`, `tests_denoise.rs`…). A row only appears
on screen once its task is 0.5 s old, so tests that click its ✕ wait for `activity:cancel:<id>` first.
