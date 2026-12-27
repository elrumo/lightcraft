use super::ExportOptions;
use super::place::{Disk, Placer};
use super::prepare::{Destination, Exported, HOST_WAIT, PreparedExport};

/// Run prepared exports in order: pick each one's path, and hand the bytes (and sidecars) to
/// `write`. `disk` tells whether a path is taken, and whether two paths are one file. The conflict
/// policy applies to a file and its sidecars as one: with Unique both get the same free name, with
/// Skip the photo is skipped when either is taken. Two photos of the batch with the same name both
/// get written, the later one numbered, whatever the policy: Overwrite and Skip are for files that
/// were already there. So are two names that differ only in letter case or Unicode form where
/// `disk` says they are one file (`Sunset.jpg` and `sunset.jpg` on a disk that doesn't tell case
/// apart, a composed and a decomposed `Café.jpg` on APFS). A
/// path that is a catalogued original (or its sidecar) is refused whatever the policy.
/// `progress(done, next file)` is called before each photo; returning false cancels the rest.
/// Returns one JSON object per photo: `{path, width, height, bytes, sidecars}`,
/// `{skipped: path}` or (unless `stop_on_error`) `{photo, file, error}`.
///
/// Several photos render side by side ([`export_parallelism`], within the memory of
/// [`crate::memory::export_gate`]), so one photo's decode, encode or GPU wait overlaps another's
/// render (issue #496). Paths, writes, results and `progress` still follow the batch order, and the
/// files are the same as one at a time.
pub fn run_batch(
    items: Vec<PreparedExport>,
    o: &ExportOptions,
    to: &Destination,
    write: &mut dyn FnMut(&str, &[u8]) -> Result<(), String>,
    disk: Disk<'_>,
    stop_on_error: bool,
    progress: &mut dyn FnMut(usize, &str) -> bool,
) -> Result<Vec<serde_json::Value>, String> {
    run_batch_seen(items, o, to, write, disk, stop_on_error, &mut |done, name, _| progress(done, name))
}

/// [`run_batch`] whose `progress(done, next file, placed)` is also handed the results so far (those of the photos
/// before `done`, in [`run_batch`]'s shape), so a photo that failed can be shown as it fails, not only at the end.
pub fn run_batch_seen(
    items: Vec<PreparedExport>,
    o: &ExportOptions,
    to: &Destination,
    write: &mut dyn FnMut(&str, &[u8]) -> Result<(), String>,
    disk: Disk<'_>,
    stop_on_error: bool,
    progress: &mut dyn FnMut(usize, &str, &[serde_json::Value]) -> bool,
) -> Result<Vec<serde_json::Value>, String> {
    let lanes = export_parallelism(items.len());
    run_batch_with(items, &mut Placer::new(o, to, write, disk, stop_on_error), progress, lanes)
}

/// How many photos of a batch of `n` render side by side. Each render already spreads its rows
/// over every core; the others fill the cores while it decodes, encodes or waits for the GPU.
/// One on wasm32 (no threads).
pub fn export_parallelism(n: usize) -> usize {
    if cfg!(target_arch = "wasm32") {
        return 1;
    }
    let cores = std::thread::available_parallelism().map_or(1, |c| c.get());
    (cores / 4).clamp(1, 4).min(n.max(1))
}

/// [`run_batch`] with `lanes` photos in flight (the calling thread is one of them).
pub(super) fn run_batch_with(
    items: Vec<PreparedExport>,
    placer: &mut Placer<'_>,
    progress: &mut dyn FnMut(usize, &str, &[serde_json::Value]) -> bool,
    lanes: usize,
) -> Result<Vec<serde_json::Value>, String> {
    placer.single = items.len() == 1;
    // (one lane is enough for the queue when a frontend draws some of the pictures: it hands them over in any order, and may draw no
    // more until the one it handed over is taken. A browser has no threads, so nothing comes while it waits)
    let any_order = !cfg!(target_arch = "wasm32") && items.iter().any(PreparedExport::host_promised);
    if items.len() <= 1 || (lanes <= 1 && !any_order) {
        for (i, item) in items.into_iter().enumerate() {
            if !progress(i, &item.file_name, &placer.out) {
                break;
            }
            let (photo, name, guard, source_dir, subfolder) =
                (item.photo, item.file_name.clone(), item.guard.clone(), item.source_dir.clone(), item.subfolder.clone());
            placer.place(photo, name, source_dir.as_deref(), Some(&subfolder), &guard, run_gated(item))?;
        }
        return Ok(std::mem::take(&mut placer.out));
    }
    let heads: Vec<_> = items.iter().map(|i| (i.photo, i.file_name.clone(), i.guard.clone(), i.source_dir.clone(), i.subfolder.clone())).collect();
    let queue = Queue {
        lane: std::sync::Mutex::new(Lane {
            items: items.into_iter().map(Some).collect(),
            next: 0,
            placed: 0,
            stop: false,
            done: Default::default(),
            waiting: 0,
        }),
        cv: std::sync::Condvar::new(),
        ahead: lanes,
        room: crate::memory::budget(),
    };
    std::thread::scope(|sc| {
        // stops the lanes however this thread leaves the scope: a panic in `progress` or the placer
        // would otherwise leave them waiting and the scope's join would never return
        let _stop = StopOnDrop(&queue);
        for k in 1..lanes {
            let q = &queue;
            // a lane that can't start leaves its photos to the others (and to this thread)
            if std::thread::Builder::new().name(format!("export-{k}")).spawn_scoped(sc, move || q.work()).is_err() {
                break;
            }
        }
        let placed = || {
            for (i, (photo, name, guard, source_dir, subfolder)) in heads.into_iter().enumerate() {
                if !progress(i, &name, &placer.out) {
                    break;
                }
                let e = queue.result(i);
                placer.place(photo, name, source_dir.as_deref(), Some(&subfolder), &guard, e)?;
            }
            Ok::<_, String>(())
        };
        placed()
    })?;
    Ok(std::mem::take(&mut placer.out))
}

/// Stops a [`Queue`] when dropped, also while unwinding from a panic.
struct StopOnDrop<'a>(&'a Queue);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Run one photo's export holding its working memory from [`crate::memory::export_gate`]; a panic
/// becomes that photo's error, not the batch's end.
fn run_gated(item: PreparedExport) -> Result<Exported, String> {
    let _held = crate::memory::export_gate().acquire(item.gate_weight());
    let what = format!("exporting {}", item.file_name);
    crate::guard::catch(&what, || item.run()).and_then(|r| r)
}

/// The photos of a batch shared by its lanes: each lane takes the next one, at most
/// [`Queue::ahead`] past the last placed. That bounds the finished files waiting in memory for
/// their turn too (their working memory is given back to the gate as soon as they are encoded).
///
/// A lane also starts a later photo whose frontend's picture has come ([`PreparedExport::host_ready`]):
/// encoding it frees the picture (a JPEG is a tenth of its pixels), and a photo the frontend handed
/// back is rendered beside the pictures still drawn, not when its turn comes, which held back every
/// file after it (card #514). The files it makes wait for their turn in [`Lane::waiting`], at most
/// [`Queue::room`] bytes of them.
///
/// No lane waits for one picture while another is there to take: a frontend with little memory draws
/// the next picture only once the last one was taken, so a lane that held out for the first photo's
/// picture while the second's lay there kept both sides waiting for each other (HB-1083).
struct Queue {
    lane: std::sync::Mutex<Lane>,
    cv: std::sync::Condvar,
    ahead: usize,
    room: usize,
}

/// How often a lane with nothing to do looks again for a frontend's picture that has come (one that
/// comes does not wake the queue).
const READY_POLL: std::time::Duration = std::time::Duration::from_millis(20);

struct Lane {
    items: Vec<Option<PreparedExport>>,
    /// The next photo to start in turn (photos past it may have been started out of turn).
    next: usize,
    /// Photos handed to the placer so far.
    placed: usize,
    stop: bool,
    done: std::collections::HashMap<usize, Result<Exported, String>>,
    /// Bytes of the files in `done`.
    waiting: usize,
}

/// The bytes a finished photo holds until it is placed.
fn held_bytes(r: &Result<Exported, String>) -> usize {
    r.as_ref().map_or(0, |e| e.sidecars.iter().fold(e.bytes.len(), |n, (_, b)| n.saturating_add(b.len())))
}

impl Lane {
    /// `next` past the photos already started out of turn.
    fn skip_started(&mut self) {
        while self.items.get(self.next).is_some_and(Option::is_none) {
            self.next += 1;
        }
    }

    /// The first photo not started that need not wait for a frontend's picture: one within `ahead` of the last placed, or
    /// any later one whose picture has come, while the files waiting for their turn hold less than `room` bytes.
    fn take(&mut self, ahead: usize, room: usize) -> Option<(usize, PreparedExport)> {
        self.skip_started();
        let (turn, early) = (self.placed.saturating_add(ahead), self.waiting < room);
        let i = (self.next..self.items.len())
            .find(|i| self.items.get(*i).and_then(Option::as_ref).is_some_and(|p| !p.host_pending() && (*i < turn || (early && p.host_ready()))))?;
        Some((i, self.items.get_mut(i)?.take()?))
    }

    /// Whether a photo not started yet waits for a frontend's picture that has not come.
    fn awaits_host(&self) -> bool {
        self.items.iter().skip(self.next).flatten().any(PreparedExport::host_pending)
    }
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, Lane> {
        self.lane.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait<'a>(&self, g: std::sync::MutexGuard<'a, Lane>) -> std::sync::MutexGuard<'a, Lane> {
        self.cv.wait(g).unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// [`Self::wait`] for [`READY_POLL`] at most.
    fn wait_a_moment<'a>(&self, g: std::sync::MutexGuard<'a, Lane>) -> std::sync::MutexGuard<'a, Lane> {
        self.cv.wait_timeout(g, READY_POLL).unwrap_or_else(std::sync::PoisonError::into_inner).0
    }

    fn finish(&self, i: usize, r: Result<Exported, String>) {
        let mut l = self.lock();
        l.waiting = l.waiting.saturating_add(held_bytes(&r));
        l.done.insert(i, r);
        drop(l);
        self.cv.notify_all();
    }

    /// A lane thread: run photos until none is left or the batch stops ([`Lane::take`] says which).
    fn work(&self) {
        loop {
            let mut l = self.lock();
            let (i, item) = loop {
                l.skip_started();
                if l.stop || l.next >= l.items.len() {
                    return;
                }
                if let Some(t) = l.take(self.ahead, self.room) {
                    break t;
                }
                l = if l.awaits_host() { self.wait_a_moment(l) } else { self.wait(l) };
            };
            drop(l);
            self.finish(i, run_gated(item));
        }
    }

    /// Photo `i`'s result, waiting for it. Run here when no lane has started it yet; while its frontend's picture has not
    /// come, the later photos whose pictures have are run here too. A picture that does not come within [`HOST_WAIT`] of the
    /// last thing done here is given up: the export renders the photo itself.
    fn result(&self, i: usize) -> Result<Exported, String> {
        let mut since = web_time::Instant::now();
        let mut l = self.lock();
        loop {
            if let Some(r) = l.done.remove(&i) {
                l.waiting = l.waiting.saturating_sub(held_bytes(&r));
                l.placed = i + 1;
                drop(l);
                self.cv.notify_all();
                return r;
            }
            // (a photo a lane has started is that lane's to finish)
            let Some(mine) = l.items.get(i).ok_or("export: photo missing from the batch")? else {
                l = self.wait(l);
                continue;
            };
            if since.elapsed() >= HOST_WAIT {
                mine.give_up_host();
            }
            l = match l.take(self.ahead, self.room) {
                Some((k, item)) => {
                    drop(l);
                    self.finish(k, run_gated(item));
                    since = web_time::Instant::now();
                    self.lock()
                }
                None => self.wait_a_moment(l),
            };
        }
    }

    fn stop(&self) {
        self.lock().stop = true;
        self.cv.notify_all();
    }
}
