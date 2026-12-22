//! Memory accounting: what each cache holds, and what the catalog's records take beside them
//! (`library.memory`, and `ui.inspect` → `memory` with the frontend's own caches added).
//!
//! The numbers are the caches' own bookkeeping (pixels held), not the process's resident size: the
//! allocator keeps freed pages for reuse and the GPU driver maps device buffers, so `ps`/`time -l`
//! report more. A binary built with a heap profiler installs [`set_heap_stats`] (e.g.
//! `lightcraft-cli` with `--features dhat-heap`) to add live/peak heap bytes.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

use serde::Serialize;

/// The memory budget: one number from which every cache's share is derived.
///
/// - half for the engine's caches (decoded sources and rendered previews), evicted least recently
///   used *across* them ([`crate::media::MediaCache`]);
/// - a quarter for the working memory of decodes in flight ([`work_gate`]);
/// - an eighth for the GPU renderer's pool of recycled buffers (trimmed when the app is idle).
///
/// The rest is headroom for what isn't cached (renders in progress, the UI's other memory). The
/// UI's own caches take shares of the budget on top of those, which may add up to more than the
/// budget: a quarter for the idle per-view stage caches and a quarter for the grid's thumbnail
/// textures (`ui.inspect` → `memory` reports both). The catalog is no cache: the budget doesn't
/// limit it, and [`MemoryReport::catalog`] reports it beside them. An export batch may, in
/// addition, hold up to twice the budget in photos rendering side by side ([`export_gate`]):
/// transient memory, given back when the batch ends. Default: a quarter of the machine's RAM
/// ([`total_ram`]: a container's or cgroup's memory limit when smaller), at most 1.5 GiB
/// (`LIGHTCRAFT_MEMORY_MB` overrides it); on iOS
/// see [`budget_for_limit`].
pub fn default_budget() -> usize {
    if let Some(mb) = std::env::var("LIGHTCRAFT_MEMORY_MB").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|m| *m >= 64) {
        return mb << 20;
    }
    if cfg!(target_os = "ios") {
        // the host passes the real limit to `set_budget(budget_for_limit(..))` at launch
        return budget_for_limit(None);
    }
    budget_for(total_ram())
}

/// The automatic budget for `total` bytes the process may use: a quarter of it, at most 1.5 GiB
/// (1.5 GiB when unknown). No floor: under a small cgroup limit (128 MiB) a floor above the quarter
/// would let the caches alone outgrow the limit, and the kernel kills the process.
fn budget_for(total: Option<usize>) -> usize {
    let cap = 3usize << 29; // 1.5 GiB
    match total {
        // at least a byte: 0 means "not computed yet" to [`budget`]
        Some(ram) => (ram / 4).clamp(1, cap),
        None => cap,
    }
}

/// The budget on iOS, where the system ends an app that goes over its memory limit (a fraction
/// of the device's RAM that depends on the model) instead of swapping: a third of what the app
/// may still allocate at launch (`available`, from `lightcraft_sysmem::available_memory`),
/// between 256 MiB and 1 GiB, leaving two thirds for decodes and renders in progress, textures
/// and the UI. Unknown (the simulator): 768 MiB.
pub fn budget_for_limit(available: Option<usize>) -> usize {
    const MIN: usize = 256 << 20;
    const MAX: usize = 1 << 30;
    available.filter(|a| *a > 0).map_or(768 << 20, |a| a / 3).clamp(MIN, MAX)
}

/// What an export needs at its peak on top of the app's own memory: about 56 bytes per source pixel (the decoded floats,
/// the stage copies made while it is developed and oriented, the GPU's copy) and 104 per output pixel (pipeline planes,
/// the output image, the encoder). Measured as the process's peak footprint in `lightcraft-cli render` of a 48 MP ProRAW
/// at 1024 to 6048×8064 px (a 4096 px export read whole peaked at 5.0 GB, full size at 8.0 GB), less the ~1 GB the
/// process holds at any size; deliberately a little high.
pub fn export_need(source_px: usize, output_px: usize) -> usize {
    source_px.saturating_mul(56).saturating_add(output_px.saturating_mul(104))
}

/// What an export rendered in bands ([`crate::media::RenderJob::run_banded`]) needs at its peak: the decoded source (12
/// bytes a pixel: held in half floats, 6, and as much again while it is decoded, a picture file's samples or a raw's
/// floats before they are narrowed), the whole output's 8-bit pixels while the bands are stitched and then encoded (12
/// bytes a pixel: the image and the encoder), and one band's pipeline planes (104 bytes a pixel, as in [`export_need`],
/// but of `band_px` pixels, not the whole output). Measured on a 267 MP JPEG exported whole: 3.76 GB peak footprint
/// (5.36 GB with the source in floats), against 6.8 GB counted.
pub fn export_need_banded(source_px: usize, output_px: usize, band_px: usize) -> usize {
    source_px.saturating_mul(12).saturating_add(output_px.saturating_mul(12)).saturating_add(band_px.saturating_mul(104))
}

/// What an export may take on this device, where going over ends the app: on iOS the system ends an app that
/// exceeds its limit, so two budgets (the budget is a third of what the app may allocate at launch); elsewhere memory
/// swaps instead, so there is no limit unless `LIGHTCRAFT_EXPORT_MEMORY_MB` sets one. A render over it is not tried
/// here: it goes to the sync server, or fails with a message ([`crate::export`]).
pub fn export_limit() -> Option<usize> {
    if let Some(mb) = std::env::var("LIGHTCRAFT_EXPORT_MEMORY_MB").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|m| *m > 0) {
        return Some(mb << 20);
    }
    cfg!(target_os = "ios").then(|| budget().saturating_mul(2))
}

impl crate::Session {
    /// What an export from this session may take: what its host set ([`crate::Session::set_export_limit`]), else the
    /// platform's ([`export_limit`]).
    pub fn export_limit(&self) -> Option<usize> {
        self.export_limit.unwrap_or_else(export_limit)
    }

    /// Say what an export from this session may take (`None`: no limit). A host that knows the app's real limit (the
    /// iOS app) says so here; the render a sync server makes for a device has none of its own.
    pub fn set_export_limit(&mut self, bytes: Option<usize>) {
        self.export_limit = Some(bytes);
    }
}

/// Memory the process may use (bytes), when the platform tells us without native calls: physical
/// RAM, held on Linux to the memory limit of the process's cgroup (a container, a Flatpak, a
/// systemd scope with `MemoryMax`, a CI runner) when that is smaller.
pub fn total_ram() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        lightcraft_sysmem::effective_total().map(|b| usize::try_from(b).unwrap_or(usize::MAX))
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "hw.memsize"]).output().ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }
    #[cfg(target_os = "freebsd")]
    {
        let out = std::process::Command::new("/sbin/sysctl").args(["-n", "hw.physmem"]).output().ok()?;
        String::from_utf8_lossy(&out.stdout).trim().parse().ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd")))]
    {
        None
    }
}

/// Memory the system can give now without swapping (bytes), when the platform tells us without native calls: free and
/// reclaimable memory on Linux, held to the room left under the process's cgroup limit when that is smaller; the
/// installed memory elsewhere ([`total_ram`]; macOS compresses and purges memory, so "free" says little there). `None`
/// when it is not known: the caller then applies its own fallback bound.
pub(crate) fn available_ram() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        lightcraft_sysmem::available()
    }
    #[cfg(not(target_os = "linux"))]
    {
        total_ram().map(|b| b as u64)
    }
}

static BUDGET: AtomicUsize = AtomicUsize::new(0);

/// The current budget (bytes).
pub fn budget() -> usize {
    match BUDGET.load(Ordering::Relaxed) {
        0 => {
            let b = default_budget();
            BUDGET.store(b, Ordering::Relaxed);
            apply(b);
            b
        }
        b => b,
    }
}

/// Back to the automatic budget ([`default_budget`], which may be under the 64 MiB an explicit
/// budget needs: a quarter of a small cgroup limit). Returns it.
pub fn reset_budget() -> usize {
    BUDGET.store(0, Ordering::Relaxed);
    budget()
}

/// Change the budget (bytes, at least 64 MiB) for the process: the decode gate and the GPU pool
/// follow at once; sessions apply their cache share with [`crate::Session::set_memory_budget`].
pub fn set_budget(bytes: usize) -> usize {
    let b = bytes.max(64 << 20);
    BUDGET.store(b, Ordering::Relaxed);
    apply(b);
    b
}

fn apply(b: usize) {
    if let Some(g) = GATE.get() {
        g.set_limit(b / 4);
    }
    if let Some(g) = EXPORT_GATE.get() {
        g.set_limit(export_share(b));
    }
    lightcraft_gpu::set_pool_limit((b / 8) as u64);
    // an eighth of the budget for the JPEG XL tiles (ProRAW, Adobe's JPEG XL DNGs) decoded at once, ~32 MB each
    lightcraft_raw::set_max_parallel_tiles((b / 8 / (32 << 20)).max(2));
}

/// Share of the budget for the engine's caches.
pub fn cache_share(budget: usize) -> usize {
    budget / 2
}

/// A weighted semaphore over bytes of working memory: [`WorkGate::acquire`] waits while other
/// holders already use the limit (one holder may always proceed, whatever its size). It keeps the most
/// held at once ([`WorkGate::peak`]), which `host.memory` reports: a memory test sees the decodes that
/// overlapped between two of its samples.
pub struct WorkGate {
    state: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Default)]
struct GateState {
    /// Bytes held, by everything. A `u128`: callers weigh work with saturating maths, so a permit may hold `usize::MAX`,
    /// and the exact total of several such permits still fits, so releasing one in any order leaves the others counted
    /// (issue #2576).
    held: u128,
    limit: usize,
    /// Bytes held by interactive work (a `u128` as `held` is).
    urgent: u128,
    holders: usize,
    urgent_holders: usize,
    /// The most held at once and the most holders at once, in all and by interactive work ([`WorkGate::peak`]).
    peak: usize,
    peak_holders: usize,
    peak_urgent: usize,
    peak_urgent_holders: usize,
}

impl GateState {
    fn take(&mut self, bytes: usize, urgent: bool) {
        self.held = self.held.saturating_add(bytes as u128);
        if urgent {
            self.urgent = self.urgent.saturating_add(bytes as u128);
            self.urgent_holders += 1;
        }
        self.holders += 1;
        self.peak = self.peak.max(usize::try_from(self.held).unwrap_or(usize::MAX));
        self.peak_holders = self.peak_holders.max(self.holders);
        self.peak_urgent = self.peak_urgent.max(usize::try_from(self.urgent).unwrap_or(usize::MAX));
        self.peak_urgent_holders = self.peak_urgent_holders.max(self.urgent_holders);
    }
}

/// Bytes held from a [`WorkGate`] until dropped.
pub struct Permit<'a> {
    gate: &'a WorkGate,
    bytes: usize,
    urgent: bool,
}

impl WorkGate {
    pub fn new(limit: usize) -> WorkGate {
        WorkGate { state: Mutex::new(GateState { limit, ..GateState::default() }), cv: Condvar::new() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_limit(&self, limit: usize) {
        self.lock().limit = limit;
        self.cv.notify_all();
    }

    /// Bytes held now (at most `usize::MAX`) and the limit.
    pub fn usage(&self) -> (usize, usize) {
        let g = self.lock();
        (usize::try_from(g.held).unwrap_or(usize::MAX), g.limit)
    }

    /// The most bytes held at once and the most holders at once, since the gate was made.
    pub fn peak(&self) -> (usize, usize) {
        let g = self.lock();
        (g.peak, g.peak_holders)
    }

    /// [`Self::peak`] of interactive work alone.
    pub fn peak_urgent(&self) -> (usize, usize) {
        let g = self.lock();
        (g.peak_urgent, g.peak_urgent_holders)
    }

    /// Hold `bytes`, waiting until they fit (or nothing else is held). Even `usize::MAX` bytes on
    /// a gate whose limit is `usize::MAX` make the next holder wait.
    pub fn acquire(&self, bytes: usize) -> Permit<'_> {
        let mut g = self.lock();
        while g.held > 0 && g.held.saturating_add(bytes as u128) > g.limit as u128 {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        g.take(bytes, false);
        Permit { gate: self, bytes, urgent: false }
    }

    /// [`WorkGate::acquire`] that gives up, returning `None`, once `cancel` is set while waiting.
    pub fn acquire_unless(&self, bytes: usize, cancel: &std::sync::atomic::AtomicBool) -> Option<Permit<'_>> {
        use std::sync::atomic::Ordering;
        let mut g = self.lock();
        while g.held > 0 && g.held.saturating_add(bytes as u128) > g.limit as u128 {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            g = self.cv.wait_timeout(g, std::time::Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        g.take(bytes, false);
        Some(Permit { gate: self, bytes, urgent: false })
    }

    /// Hold `bytes` without waiting (interactive work): counted, so background work waits for it. (Not
    /// for other interactive work either: paging in the loupe holds the main decode and the stand-in's
    /// beside it, and a stand-in that waited for the decode would come after the picture it stands in
    /// for. Measured with `page_bench`: the two are the gate's whole peak.)
    pub fn acquire_urgent(&self, bytes: usize) -> Permit<'_> {
        let mut g = self.lock();
        g.take(bytes, true);
        Permit { gate: self, bytes, urgent: true }
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut g = self.gate.lock();
        g.held = g.held.saturating_sub(self.bytes as u128);
        if self.urgent {
            g.urgent = g.urgent.saturating_sub(self.bytes as u128);
            g.urgent_holders = g.urgent_holders.saturating_sub(1);
        }
        g.holders = g.holders.saturating_sub(1);
        drop(g);
        self.gate.cv.notify_all();
    }
}

thread_local! {
    static BACKGROUND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` as background work (grid thumbnails, neighbour prefetch): its decodes wait at the
/// [`work_gate`] while interactive work holds the memory.
pub fn in_background<R>(f: impl FnOnce() -> R) -> R {
    let was = BACKGROUND.with(|b| b.replace(true));
    let r = f();
    BACKGROUND.with(|b| b.set(was));
    r
}

/// Is this thread running background work ([`in_background`])?
pub fn is_background() -> bool {
    BACKGROUND.with(|b| b.get())
}

/// The process-wide gate for decodes and import probes (limit: a quarter of the budget).
pub fn work_gate() -> &'static WorkGate {
    GATE.get_or_init(|| WorkGate::new(budget() / 4))
}

static GATE: OnceLock<WorkGate> = OnceLock::new();

/// The process-wide gate for the photos of an export batch rendering side by side
/// ([`crate::export::run_batch`]; limit: twice the budget). Separate from [`work_gate`], which the
/// decodes inside each export take: one gate held across the other's acquire could deadlock.
pub fn export_gate() -> &'static WorkGate {
    EXPORT_GATE.get_or_init(|| WorkGate::new(export_share(budget())))
}

fn export_share(budget: usize) -> usize {
    budget.saturating_mul(2)
}

static EXPORT_GATE: OnceLock<WorkGate> = OnceLock::new();

/// Entries and bytes held by one cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub count: usize,
    pub bytes: usize,
}

impl Usage {
    pub fn new(count: usize, bytes: usize) -> Usage {
        Usage { count, bytes }
    }
}

/// Heap bytes as counted by an instrumented allocator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HeapUsage {
    /// Live heap bytes now.
    pub current: u64,
    /// Highest live heap bytes so far.
    pub peak: u64,
}

/// Device buffers of the GPU renderer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuUsage {
    /// Every device buffer that exists.
    pub allocated: u64,
    /// Of which recycled buffers waiting in the free pool.
    pub pooled: u64,
    /// Of which buffers released since their thread's last submit.
    pub retired: u64,
}

/// What the engine's caches hold, and what the catalog's records take beside them.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryReport {
    /// Decoded thumbnail-level sources (≤ 512 px, linear float).
    pub thumb_sources: Usage,
    /// Decoded preview-level sources (≤ 2560 px, linear float) of the current and prefetched photos.
    pub preview_sources: Usage,
    /// The last full-resolution original (exports, 1:1).
    pub full_source: Usage,
    /// Rendered thumbnails and view renders (8-bit) in memory.
    pub rendered: Usage,
    /// Sum of the above.
    pub engine_bytes: usize,
    pub gpu: GpuUsage,
    /// The memory budget (see [`budget`]) and the engine caches' share of it.
    pub budget: usize,
    pub cache_budget: usize,
    /// Working memory of decodes / probes in flight and its limit ([`work_gate`]), and the most it
    /// held at once and by how many decodes at once since launch.
    pub work_bytes: usize,
    pub work_limit: usize,
    pub work_peak: usize,
    pub work_peak_holders: usize,
    pub work_peak_urgent: usize,
    pub work_peak_urgent_holders: usize,
    /// The photos the catalog holds, and the least their records take, beside the caches: not in
    /// `engine_bytes`, and no share of the budget limits it. The strings and lists a record owns
    /// come on top of the fixed part counted here ([`catalog_usage`]).
    pub catalog: Usage,
    /// Live/peak heap when the binary counts allocations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heap: Option<HeapUsage>,
}

static HEAP: OnceLock<fn() -> HeapUsage> = OnceLock::new();
static RELEASE: OnceLock<fn()> = OnceLock::new();

/// Install a hook that hands memory the allocator keeps after frees back to the system (first
/// call wins). The macOS allocator keeps freed large blocks resident (reusable, but counted in
/// the resident size) until the system runs short; the apps install
/// `malloc_zone_pressure_relief` so the resident size follows what is actually held.
pub fn set_release_hook(f: fn()) {
    let _ = RELEASE.set(f);
}

/// Return freed memory to the system now (after large temporaries were dropped: a decode, an
/// import). No-op without a hook.
pub fn release() {
    if let Some(f) = RELEASE.get() {
        f();
    }
}

/// Install the heap counter of an instrumented binary (first call wins).
pub fn set_heap_stats(f: fn() -> HeapUsage) {
    let _ = HEAP.set(f);
}

/// Live/peak heap bytes, when the binary installed a counter.
pub fn heap_stats() -> Option<HeapUsage> {
    HEAP.get().map(|f| f())
}

/// The GPU renderer's device buffers.
pub fn gpu_usage() -> GpuUsage {
    let g = lightcraft_gpu::memory();
    GpuUsage { allocated: g.allocated, pooled: g.pooled, retired: g.retired }
}

/// What the catalog's `photos` records take at least: each one's fixed part, the [`lightcraft_catalog::Photo`]
/// and the counts of the `Arc` it lives in. Counting the strings and lists they own would walk the
/// whole catalog, which takes seconds in a library of a million photos.
pub fn catalog_usage(photos: usize) -> Usage {
    const RECORD: usize = std::mem::size_of::<lightcraft_catalog::Photo>() + 2 * std::mem::size_of::<usize>();
    Usage::new(photos, photos.saturating_mul(RECORD))
}

impl crate::Session {
    /// What the engine's caches hold now.
    pub fn memory_report(&self) -> MemoryReport {
        let (thumb_sources, preview_sources, full_source) = self.media.usage();
        let (n, b) = self.media.rendered.mem_usage();
        let rendered = Usage::new(n, b);
        MemoryReport {
            thumb_sources,
            preview_sources,
            full_source,
            rendered,
            engine_bytes: thumb_sources.bytes + preview_sources.bytes + full_source.bytes + rendered.bytes,
            gpu: gpu_usage(),
            budget: budget(),
            cache_budget: self.media.budget(),
            work_bytes: work_gate().usage().0,
            work_limit: work_gate().usage().1,
            work_peak: work_gate().peak().0,
            work_peak_holders: work_gate().peak().1,
            work_peak_urgent: work_gate().peak_urgent().0,
            work_peak_urgent_holders: work_gate().peak_urgent().1,
            catalog: catalog_usage(self.catalog.len()),
            heap: heap_stats(),
        }
    }

    /// Set the memory budget (bytes; process-wide) and apply this session's cache share.
    pub fn set_memory_budget(&mut self, bytes: usize) -> usize {
        let b = set_budget(bytes);
        self.media.set_budget(cache_share(b));
        b
    }

    /// The system is short of memory (an iOS memory warning; the app is ended if it doesn't give
    /// some back): forget the decoded sources (decoded again when next shown), the raws' kept colour
    /// fits, the GPU's pooled buffers and the photo-understanding models nothing is using (search, text, faces,
    /// sensitive content: loaded again when next needed), and hand freed pages back to the system. Returns the bytes
    /// freed from the caches. Rendered previews stay: they are small and redrawing the grid without them is slow. So do
    /// the facts the decodes of recently asked photos found (camera tone, scene level, lens, mattes: a few MB at most): a
    /// frontend that asks for them again gets them without decoding the raw again.
    pub fn release_memory(&mut self) -> usize {
        let held = self.memory_report().engine_bytes;
        if self.vision_unload_idle(web_time::Duration::ZERO) {
            log::info!("memory: the idle photo-understanding models were unloaded");
        }
        // (the AI Remove networks: loaded again from their files at the next stroke)
        self.unload_erasers();
        self.media.release_sources();
        crate::camera_preview::forget_fits();
        lightcraft_gpu::trim_pool(0);
        release();
        held.saturating_sub(self.memory_report().engine_bytes)
    }

    /// [`reset_budget`] for the process, and this session's cache share with it.
    pub fn reset_memory_budget(&mut self) -> usize {
        let b = reset_budget();
        self.media.set_budget(cache_share(b));
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_needs_follow_the_pixels() {
        let (mp12, mp48) = (12_192_768usize, 48_771_072usize);
        let gib = 1usize << 30;
        // two iOS budgets of 1 GiB: a 12 MP export fits; a 48 MP one at full size does not, and neither does a 4096 px
        // one of a 48 MP photo read whole (the crash on an iPhone 17 Pro), while the same read at 12 MP (4032 px) fits
        let mp4096 = 4096 * 3072;
        assert!(export_need(mp12, mp12) < 2 * gib, "{}", export_need(mp12, mp12));
        assert!(export_need(mp48, mp48) > 2 * gib, "{}", export_need(mp48, mp48));
        assert!(export_need(mp48, mp4096) > 2 * gib, "{}", export_need(mp48, mp4096));
        assert!(export_need(mp12, mp4096) < 2 * gib, "{}", export_need(mp12, mp4096));
        // never overflows
        assert_eq!(export_need(usize::MAX, usize::MAX), usize::MAX);
    }

    #[test]
    fn the_ios_budget_follows_the_app_memory_limit() {
        // a 4 GB limit (a recent iPhone Pro): 1 GiB at most
        assert_eq!(budget_for_limit(Some(4_000_000_000)), 1 << 30);
        // a 1.5 GB limit: a third
        assert_eq!(budget_for_limit(Some(1_500_000_000)), 500_000_000);
        // nearly nothing left: still enough for a preview
        assert_eq!(budget_for_limit(Some(100 << 20)), 256 << 20);
        // unknown (simulator) or none
        assert_eq!(budget_for_limit(None), 768 << 20);
        assert_eq!(budget_for_limit(Some(0)), 768 << 20);
    }

    /// A memory warning drops the decoded sources; photos still render afterwards.
    #[test]
    fn releasing_memory_drops_decoded_sources_and_keeps_working() {
        let mut s = crate::Session::with_demo();
        let ids: Vec<_> = s.catalog.photos().take(3).map(|p| p.id).collect();
        for id in &ids {
            s.render_now(*id, 256, 256).unwrap();
        }
        let before = s.memory_report();
        let sources = before.thumb_sources.bytes + before.preview_sources.bytes + before.full_source.bytes;
        assert!(sources > 0, "{before:?}");
        let freed = s.release_memory();
        assert!(freed >= sources, "freed {freed} of {sources}");
        let after = s.memory_report();
        assert_eq!(after.thumb_sources.bytes + after.preview_sources.bytes + after.full_source.bytes, 0, "{after:?}");
        assert!(s.render_now(ids[0], 256, 256).is_ok());
    }

    /// What a decode found of a photo (camera tone, scene level and colour, lens, local tone, camera look, mattes) outlives a
    /// memory warning and a return to the grid (both drop the decoded sources): a frontend that asks for it again on the next
    /// open decodes nothing (card 417: each such decode of a CR3 took 1.1 to 1.4 s and 130 to 190 MB). A changed file, or
    /// another library, is decoded again.
    #[test]
    fn releasing_memory_keeps_what_the_decodes_found() {
        use lightcraft_catalog::{Op, Photo, PhotoId, Source};
        use lightcraft_pipeline::{SourceInfo, tone::CameraTone};
        use serde_json::json;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut s = crate::Session::new();
        let id = PhotoId(1);
        let photo = Photo::new(id, Source::File { path: "/photos/a.CR3".into() }, "a.CR3", "CR3", 6000, 4000, "");
        s.catalog.apply(Op::AddPhoto { photo: Box::new(photo) }).unwrap();
        let tone = CameraTone::new(std::array::from_fn(|i| {
            let x = 0.004 * 1.17f32.powi(i as i32);
            [x, x / (1.0 + x)]
        }))
        .unwrap();
        let info = SourceInfo { raw: true, as_shot_temp: 4800.0, camera_tone: Some(tone), ..Default::default() };
        let mut picture = lightcraft_raster::Rgb32f::new(96, 64);
        for (i, p) in picture.data.iter_mut().enumerate() {
            let v = (i % 97) as f32 / 97.0;
            *p = [v, v * 0.8, v * 0.6];
        }
        let decodes = Arc::new(AtomicUsize::new(0));
        let n = decodes.clone();
        s.media.file_loader = Some(Arc::new(move |_, _, _| {
            n.fetch_add(1, Ordering::SeqCst);
            Ok((picture.clone(), info.clone()))
        }));
        // what the Apple renderer asks on every open
        let open = |s: &mut crate::Session| -> Vec<serde_json::Value> {
            let p = json!({"id": id.0});
            let mut out: Vec<_> =
                ["photo.cameraTone", "photo.localTone", "photo.cameraMatch", "photo.mattes"].iter().map(|c| s.execute(c, &p).unwrap()).collect();
            out.push(s.execute("photo.lensProfile", &json!({"id": id.0, "decode": true})).unwrap());
            out
        };
        let first = open(&mut s);
        assert_eq!(decodes.load(Ordering::SeqCst), 1, "one decode answers them all");
        assert!(first[0]["tone"].is_object() && first[0]["level"].is_array() && first[0]["colour"].is_object(), "{}", first[0]);

        s.release_memory();
        let after = s.memory_report();
        assert_eq!(after.thumb_sources.bytes + after.preview_sources.bytes + after.full_source.bytes, 0, "{after:?}");
        assert_eq!(open(&mut s), first, "the same answers");
        assert_eq!(s.source_info(id).as_shot_temp, 4800.0, "and the same facts for the develop commands");
        assert_eq!(decodes.load(Ordering::SeqCst), 1, "nothing decoded again");

        // the file changed: read again
        s.media.forget(id);
        open(&mut s);
        assert_eq!(decodes.load(Ordering::SeqCst), 2);
        // another library: its photo 1 is another photo
        s.media.clear_sources();
        open(&mut s);
        assert_eq!(decodes.load(Ordering::SeqCst), 3);
    }

    /// Inside a container or a systemd scope with `MemoryMax`, the budget is sized from the limit,
    /// not the machine's RAM (#3072).
    #[test]
    #[cfg(target_os = "linux")]
    fn total_ram_honours_the_cgroup_limit() {
        let ram = total_ram().unwrap();
        let info = std::fs::read_to_string("/proc/meminfo").unwrap();
        let physical = lightcraft_sysmem::limits::meminfo_bytes(&info, "MemTotal").unwrap();
        assert!(ram as u64 <= physical);
        let Some(limit) = lightcraft_sysmem::limits::cgroup_memory().limit else {
            lightcraft_testkit::skip!(System, "no cgroup memory limit on this process (run it under `systemd-run --user --scope -p MemoryMax=2G`)");
            return;
        };
        assert!(ram as u64 <= limit, "total_ram {ram} above the cgroup limit {limit}");
    }

    /// The budget stays a quarter of a small limit, not raised to a floor above it (#3072).
    #[test]
    fn the_budget_is_a_quarter_of_the_total_at_most_1_5_gib() {
        const MIB: usize = 1 << 20;
        assert_eq!(budget_for(Some(128 * MIB)), 32 * MIB, "a 128 MiB cgroup limit");
        assert_eq!(budget_for(Some(512 * MIB)), 128 * MIB);
        // 4 GiB and up don't fit a 32-bit usize (wasm32)
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(budget_for(Some(4096 * MIB)), 1024 * MIB);
            assert_eq!(budget_for(Some(64 * 1024 * MIB)), 1536 * MIB, "capped");
        }
        assert_eq!(budget_for(None), 1536 * MIB, "unknown");
        assert_eq!(budget_for(Some(0)), 1, "never the 0 that means not computed");
    }

    /// Automatic (`app.memoryBudget {mb: 0}`) goes back to the default budget, which under a cgroup
    /// limit below 256 MiB is less than the 64 MB an explicit budget needs (#3072).
    #[test]
    fn mb_0_goes_back_to_the_automatic_budget() {
        let mut s = crate::Session::new();
        let r = s.execute("app.memoryBudget", &serde_json::json!({"mb": 0}));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(budget(), default_budget());
        assert!(s.execute("app.memoryBudget", &serde_json::json!({"mb": 32})).is_err(), "an explicit budget is still at least 64 MB");
    }
}
