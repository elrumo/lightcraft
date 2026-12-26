//! **Deblur**: slight blur taken out of an area by a restoration network the frontend runs ([`lightcraft_vision::host`]):
//! Restormer for missed focus, MLWNet for camera shake. Neither makes anything up: they sharpen what is there. The answer is
//! stored with the area ([`lightcraft_develop::DeblurFill`]), or for the whole photo as what it changed
//! ([`lightcraft_develop::DeblurDetail`]), so renders and exports never run them. The pixels are
//! [`lightcraft_pipeline::deblur`]'s; this is the work around them, as [`crate::erase`] is AI Remove's.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};

use lightcraft_catalog::PhotoId;
use lightcraft_develop::segmask::CroppedSelection;
use lightcraft_develop::{Deblur, DeblurDetail, DeblurFill, DeblurKind, DevelopSettings, SegMask};
use lightcraft_geom::Point;
use lightcraft_pipeline::deblur::whole::WholeInput;
use lightcraft_pipeline::deblur::{DeblurInput, TILE, area_side};
use lightcraft_pipeline::{MaskView, Overlay};
use lightcraft_vision::host::{Input, Request, Units, run_watched};

use crate::Session;
use crate::activity::{Cancel, TaskGuard, Unit};
use crate::erase::take_back::Stroke;

/// The undo step's name.
pub const STEP: &str = "Deblur";
/// Errors a frontend shows, and translates: keep the words.
pub const NO_ORIGINAL: &str = "Deblur needs the photo's original, and it can't be read here";
const FAILED: &str = "Deblur failed unexpectedly";

/// The areas being restored on worker threads.
#[derive(Default)]
pub(crate) struct DeblurTasks(Mutex<Vec<DeblurTask>>);

/// Runs a network on one tile; `None` when told to stop.
pub(crate) type Network = Arc<dyn Fn(Vec<f32>, &dyn Fn() -> bool) -> Result<Option<Vec<f32>>, String> + Send + Sync>;

/// What tells an area apart while it is worked on (areas have no ids).
#[derive(Clone, Debug, PartialEq)]
struct AreaKey {
    points: Vec<Point>,
    size: f64,
    shape: Option<SegMask>,
    whole: bool,
}

impl AreaKey {
    fn of(d: &Deblur) -> AreaKey {
        AreaKey { points: d.points.clone(), size: d.size, shape: d.shape.clone(), whole: d.whole }
    }

    fn is(&self, d: &Deblur) -> bool {
        d.points == self.points && d.size == self.size && d.shape == self.shape && d.whole == self.whole
    }
}

impl Stroke for AreaKey {
    type Item = Deblur;
    const STEP: &'static str = STEP;

    fn list(d: &DevelopSettings) -> &Vec<Deblur> {
        &d.deblur
    }

    fn list_mut(d: &mut DevelopSettings) -> &mut Vec<Deblur> {
        &mut d.deblur
    }

    fn active(s: &mut Session) -> &mut Option<usize> {
        &mut s.active_deblur
    }

    fn waits(&self, d: &Deblur) -> bool {
        !d.is_made() && self.is(d)
    }
}

/// What a network made of an area, or of the whole photo.
enum Made {
    Area(DeblurFill),
    Whole(DeblurDetail),
}

impl Made {
    /// Put it in `d`, restored for `kind`.
    fn store(self, d: &mut Deblur, kind: DeblurKind) {
        d.kind = kind;
        match self {
            Made::Area(fill) => d.fill = Some(fill),
            Made::Whole(detail) => d.detail = Some(detail),
        }
    }
}

/// The pixels a network is given for either.
enum Pixels {
    Area(Box<DeblurInput>),
    Whole(WholeInput),
}

/// An area on its worker thread.
struct DeblurTask {
    photo: PhotoId,
    key: AreaKey,
    kind: DeblurKind,
    /// The area was just added: cancelled or failed, it goes, as if it had not been.
    new: bool,
    /// The undo step that added it, while it is the last thing done: what the picture joins.
    step: Option<(u64, usize)>,
    rx: Receiver<Result<Option<Made>, String>>,
    cancel: Arc<AtomicBool>,
    row: TaskGuard,
}

/// Everything restoring one area needs, ready to run off the UI thread.
pub(crate) struct DeblurJob {
    photo: PhotoId,
    key: AreaKey,
    kind: DeblurKind,
    input: Pixels,
    network: Network,
    /// See [`DeblurTask`].
    new: bool,
}

impl DeblurJob {
    /// The area's picture, `None` when `cancelled` said to stop; `progress` hears the fraction done.
    fn run(&self, cancelled: &dyn Fn() -> bool, progress: &dyn Fn(f32)) -> Result<Option<Made>, String> {
        let mut tiles = |tile, k: usize, count: usize| {
            if cancelled() {
                return Ok(None);
            }
            let answer = (self.network)(tile, cancelled)?;
            progress((k + 1) as f32 / count.max(1) as f32);
            Ok(answer)
        };
        let made = match &self.input {
            Pixels::Area(input) => input.restore(&mut tiles).map(|m| m.map(Made::Area)),
            Pixels::Whole(input) => input.restore(&mut tiles).map(|m| m.map(Made::Whole)),
        };
        made.map_err(|e| {
            log::warn!("deblur: {e}");
            FAILED.to_string()
        })
    }
}

/// The model that restores one kind of blur.
pub struct DeblurModel {
    pub id: &'static str,
    /// Its name in the models list.
    pub label: &'static str,
    pub licence: &'static str,
    /// Its download's size.
    pub bytes: u64,
}

pub fn model_of(kind: DeblurKind) -> DeblurModel {
    #[cfg(feature = "enhance")]
    {
        let m = match kind {
            DeblurKind::Focus => &lightcraft_enhance::models::RESTORMER_DEFOCUS_COREML,
            DeblurKind::Shake => &lightcraft_enhance::models::MLWNET_REALBLURJ_COREML,
        };
        DeblurModel { id: m.id, label: m.label, licence: m.licence, bytes: m.bytes() }
    }
    #[cfg(not(feature = "enhance"))]
    {
        let (id, licence) = match kind {
            DeblurKind::Focus => ("restormer-defocus-coreml", "MIT License"),
            DeblurKind::Shake => ("mlwnet-realblurj-coreml", "MIT License (parts Apache License 2.0)"),
        };
        DeblurModel { id, label: STEP, licence, bytes: 0 }
    }
}

impl Session {
    /// Whether this device can run `kind`'s model: a frontend that runs models says it runs this one.
    pub fn deblur_available(&self, kind: DeblurKind) -> bool {
        lightcraft_vision::host::available() && self.enhancer.host_models.contains_key(model_of(kind).id)
    }

    /// Whether `kind` can work now: available, downloaded and on.
    pub fn deblur_ready(&self, kind: DeblurKind) -> bool {
        self.deblur_available(kind) && self.enhancer.host_dir(model_of(kind).id).is_some()
    }

    fn deblur_network(&self, kind: DeblurKind) -> Result<Network, String> {
        let DeblurModel { id, label, .. } = model_of(kind);
        if !self.deblur_available(kind) {
            return Err("Deblur doesn't run on this device".into());
        }
        // (a frontend translates these too)
        if self.enhancer.disabled.contains(id) {
            return Err(format!("{label} is turned off: turn it on in Settings → AI Models"));
        }
        let dir = self.enhancer.host_dir(id).ok_or_else(|| format!("{label} is not downloaded: download it in Settings → AI Models"))?;
        Ok(Arc::new(move |tile: Vec<f32>, cancelled: &dyn Fn() -> bool| {
            let inputs = [Input { name: "image", shape: vec![1, 3, TILE, TILE], data: &tile }];
            // (never the neural accelerator: both networks answer wrong at its precision)
            let units = Units::CpuAndGpu;
            run_watched(
                &Request { model: id, dir: &dir, function: None, units, inputs: &inputs, output: "restored", output_len: 3 * TILE * TILE },
                cancelled,
            )
        }))
    }

    /// Read area `index` of `d` (photo `id`'s settings) from the original, for `kind`'s model.
    pub(crate) fn deblur_job(&mut self, id: PhotoId, d: &DevelopSettings, index: usize, kind: DeblurKind) -> Result<DeblurJob, String> {
        let network = self.deblur_network(kind)?;
        self.deblur_job_with(id, d, index, kind, network)
    }

    /// [`Session::deblur_job`] with a given network.
    pub(crate) fn deblur_job_with(
        &mut self,
        id: PhotoId,
        d: &DevelopSettings,
        index: usize,
        kind: DeblurKind,
        network: Network,
    ) -> Result<DeblurJob, String> {
        let area = d.deblur.get(index).ok_or("no such area")?;
        // (on a phone, one too large for its memory is not read: a smaller copy would lose what this restores)
        let original = if self.original_fits(id) { self.plain_original_now(id, d) } else { None };
        let (src, info) = original.ok_or(NO_ORIGINAL)?;
        let input = if area.whole { Pixels::Whole(WholeInput::new(&src)?) } else { Pixels::Area(Box::new(DeblurInput::new(&src, &info, d, area)?)) };
        Ok(DeblurJob { photo: id, key: AreaKey::of(area), kind, input, network, new: false })
    }

    /// Restore area `index` of `d` here and now (scripts, agents).
    pub(crate) fn deblur_now(&mut self, job: &DeblurJob, d: &mut DevelopSettings, index: usize) -> Result<(), String> {
        let turn = self.eraser.turn.clone();
        let _turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        let made = job.run(&|| false, &|_| {})?.ok_or(FAILED)?;
        made.store(d.deblur.get_mut(index).ok_or("no such area")?, job.kind);
        Ok(())
    }

    /// Restore an area on a worker thread, with a row in the activity stack; [`Session::poll_deblur`] stores it. Answers the
    /// row's id.
    pub(crate) fn spawn_deblur(&mut self, job: DeblurJob) -> Result<u64, String> {
        let cancel = Arc::new(AtomicBool::new(false));
        let row = self.activity.start("deblur", STEP, Cancel::Flag(cancel.clone()));
        row.set_photo(job.photo.0);
        row.set_unit(Unit::Percent);
        let (tx, rx) = channel();
        let (photo, key, kind, new) = (job.photo, job.key.clone(), job.kind, job.new);
        // (one network at a time, AI Remove's included)
        let turn = self.eraser.turn.clone();
        let (h, flag) = (row.handle(), cancel.clone());
        let work = move || {
            let _turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
            let run = || job.run(&|| flag.load(Ordering::Relaxed), &|f| h.progress((f * 100.0).round() as u64, 100));
            // a panicking network reports an error instead of leaving the row up forever
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_else(|_| Err(FAILED.into()));
            let _ = tx.send(r);
            drop(job);
            crate::memory::release();
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::Builder::new().name("deblur".into()).spawn(work).map_err(|e| e.to_string())?;
        #[cfg(target_arch = "wasm32")]
        work();
        let id = row.id();
        self.deblur.0.lock().unwrap_or_else(PoisonError::into_inner).push(DeblurTask { photo, key, kind, new, step: None, rx, cancel, row });
        Ok(id)
    }

    /// Add `d`'s last area, which `job` restores on a worker: selected at once, drawn once its picture is here.
    pub(crate) fn add_deblur(&mut self, id: PhotoId, d: DevelopSettings, job: DeblurJob) -> Result<u64, String> {
        let last = d.deblur.len().checked_sub(1);
        // (started first, so a thread that can't be made adds nothing)
        let row = self.spawn_deblur(DeblurJob { new: true, ..job })?;
        self.set_develop(id, d, STEP).map_err(|e| e.to_string())?;
        self.active_deblur = last;
        let step = Some((self.commits, self.undo_depth()));
        if let Some(t) = self.deblur.0.lock().unwrap_or_else(PoisonError::into_inner).last_mut() {
            t.step = step;
        }
        Ok(row)
    }

    /// How many areas are being restored or wait their turn.
    pub fn deblur_running(&self) -> usize {
        self.deblur.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Store the areas that are done (call every tick). An error for each that failed. A new area that was cancelled or failed
    /// is taken back with its undo step; one that was there before stays as it was. One deleted meanwhile is dropped.
    pub fn poll_deblur(&mut self) -> Vec<String> {
        let (mut gone, mut done) = (Vec::new(), Vec::new());
        {
            let mut tasks = self.deblur.0.lock().unwrap_or_else(PoisonError::into_inner);
            for t in std::mem::take(&mut *tasks) {
                let r = t.rx.try_recv();
                if !matches!(r, Err(TryRecvError::Empty)) {
                    // (a cancel accepted until here is seen below; a later one is refused, the picture being stored)
                    t.row.set_cancellable(false);
                }
                match r {
                    _ if t.cancel.load(Ordering::Relaxed) => gone.push((t, None)),
                    Err(TryRecvError::Empty) => tasks.push(t),
                    Ok(Ok(Some(made))) => done.push((t, made)),
                    Ok(Ok(None)) => gone.push((t, None)),
                    Ok(Err(e)) => gone.push((t, Some(e))),
                    Err(TryRecvError::Disconnected) => gone.push((t, Some(FAILED.into()))),
                }
            }
        }
        let mut errors = Vec::new();
        // (the newest first: each is then the last thing done, and goes as an undo takes it)
        for (t, why) in gone.into_iter().rev() {
            errors.extend(why);
            if t.new
                && let Err(e) = self.take_back_stroke(t.photo, &t.key)
            {
                errors.push(e.to_string());
            }
        }
        for (t, made) in done {
            if let Err(e) = self.finish_deblur(&t, made) {
                errors.push(e.to_string());
            }
        }
        errors
    }

    /// Put `made` in the area `t` was for, if it is still there.
    fn finish_deblur(&mut self, t: &DeblurTask, made: Made) -> crate::Result<()> {
        let Some(mut d) = self.develop_of(t.photo).map(|d| (*d).clone()) else { return Ok(()) };
        let at = d.deblur.iter().position(|a| if t.new { t.key.waits(a) } else { t.key.is(a) });
        let Some(area) = at.and_then(|i| d.deblur.get_mut(i)) else { return Ok(()) };
        made.store(area, t.kind);
        let joins = t.step == Some((self.commits, self.undo_depth()));
        let steps = self.undo_depth();
        self.set_develop(t.photo, d, STEP)?;
        // (nothing else was done since it was painted: one Undo takes back the area, not its picture first)
        if joins && self.undo_depth() == steps + 1 {
            self.merge_undo(2, STEP);
        }
        Ok(())
    }

    /// Mask `mask` of photo `id` as it shows now, as an area; `None` when it selects nothing.
    pub(crate) fn mask_selection(&mut self, id: PhotoId, mask: u32) -> Result<Option<CroppedSelection>, String> {
        let mut d = self.develop_of(id).map(|d| (*d).clone()).unwrap_or_default();
        let mut m = d.masks.iter().find(|m| m.id == mask).cloned().ok_or_else(|| format!("no mask {mask}"))?;
        if m.components.is_empty() {
            return Ok(None);
        }
        (m.id, m.visible) = (1, true);
        d.masks = vec![m];
        // (over the whole photo, as areas are placed)
        d.crop = Default::default();
        d.expand_fill = None;
        d.deblur.clear();
        d.disabled_sections.retain(|s| s != "masks");
        let edge = crate::segment::INPUT_EDGE;
        let show = Overlay::Mask { id: 1, view: MaskView::WhiteOnBlack, color: [255; 3], opacity: 100 };
        let job = self.preview_job(id, edge, edge, false, &d).ok_or("no such photo")?.with_overlay(show);
        let img = job.run().rendered?.image;
        let cov: Vec<u8> = img.data.iter().map(|p| p[0]).collect();
        Ok(SegMask::from_coverage_cropped(lightcraft_develop::segmask::MAX_SIDE, img.width, img.height, &cov))
    }

    /// The longer side of each of photo `id`'s masks as an area, in pixels of the original (0: it selects nothing).
    pub(crate) fn mask_area_sides(&mut self, id: PhotoId) -> Vec<(u32, f64)> {
        let Some(d) = self.develop_of(id) else { return Vec::new() };
        let Some((w, h)) = self.mask_frame(id, &d).map(|f| (f.ow, f.oh)) else { return Vec::new() };
        let side = |s: &mut Self, m: u32| s.mask_selection(id, m).ok().flatten().map_or(0.0, |sel| area_side(&area_of(sel), w, h));
        d.masks.iter().map(|m| (m.id, side(self, m.id).round())).collect()
    }
}

/// A selection as an area: its points are its centre and the corners of its box, as a tapped object's in Remove.
pub(crate) fn area_of(sel: CroppedSelection) -> Deblur {
    let points = vec![Point::new(sel.center.0, sel.center.1), Point::new(sel.bbox[0], sel.bbox[1]), Point::new(sel.bbox[2], sel.bbox[3])];
    Deblur { points, shape: Some(sel.mask), ..Default::default() }
}
