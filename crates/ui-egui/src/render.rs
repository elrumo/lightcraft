//! The egui side of background rendering. [`Scheduler`] (in `lightcraft-apphost`, shared with native
//! frontends) decides what renders when and what each slot shows; this module turns its
//! pictures into egui textures ([`TexView`]), picks how they are sampled, and asks for repaints
//! while renders are in flight. It also measures the scopes' frame ([`ScopeMeasurement`]).
//!
//! [`Renderer`] derefs to the scheduler, so the panels use one object for both.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;
use std::sync::Arc;

pub use lightcraft_apphost::render::{
    AHEAD_SLOTS, Admit, DraftBudget, FAILURE_WARN_BURST, FAILURE_WARN_INTERVAL_MS, MAX_FAILED_THUMBS, MAX_VARIANT_TEXTURES, PhotoSampling,
    RenderOffload, Requested, ScopeFrame, Shown, Slot, THUMB_BUDGET_SHARE, VARIANT_TEXTURES, WarnLimit, abandoned_line, geometry_look,
    import_kept_bytes, render_failure_message, render_subject,
};
use lightcraft_apphost::render::{FrameShown, HdrPicture, Present, Scheduler};
use lightcraft_catalog::PhotoId;
use lightcraft_engine::Session;
use lightcraft_engine::media::ScreenFrame;

use crate::hdr::{HdrSink, HdrTex};
use crate::state::Zoom;

/// Native-resolution photo textures: shrinking blends, magnifying past 100 % shows each pixel as a block, so zooming in
/// shows what the file holds instead of a bilinear blur (#2643).
const PHOTO_TEXTURE: egui::TextureOptions = egui::TextureOptions { magnification: egui::TextureFilter::Nearest, ..egui::TextureOptions::LINEAR };

/// How soon a finished render asks for a frame. Not zero: egui draws two frames for an immediate
/// request and one for a delayed one, and renders that finish together share a frame.
#[cfg(not(target_arch = "wasm32"))]
const RESULT_WAKE: std::time::Duration = std::time::Duration::from_millis(4);

/// Only native photo-view renders expose original pixels. Thumbnails and stand-ins stay
/// linear even when a small original fits their cache entry without losing any pixels.
/// Fit and Fill also stay smooth: only explicit zoom past 100% exposes the pixel grid.
fn texture_options(slot: Slot, full_res: bool, zoom: Zoom) -> egui::TextureOptions {
    if full_res
        && matches!(zoom, Zoom::Percent(p) if p > 100.0)
        && matches!(
            slot,
            Slot::Main | Slot::Before | Slot::Region | Slot::RegionBefore | Slot::Hover | Slot::Compare(_) | Slot::CompareRegion(_) | Slot::Second
        )
    {
        PHOTO_TEXTURE
    } else {
        egui::TextureOptions::LINEAR
    }
}

/// A slot's picture as egui shows it.
pub struct TexView {
    pub tex: egui::TextureHandle,
    /// CPU copy of the pixels (only with [`Renderer::keep_pixels`]; for headless screenshots).
    pub pixels: Option<Arc<egui::ColorImage>>,
    /// The same render in HDR, drawn instead of `tex` ([`Self::paint_id`]) when the display can show
    /// it (an HDR edit's loupe, with an [`HdrSink`]).
    pub hdr: Option<HdrTex>,
    /// Showing a render that stayed on the GPU ([`ScreenTextures`]): drawn by this texture instead of
    /// `tex` ([`Self::id`]), which then holds a 1 × 1 placeholder.
    pub native: Option<NativeTex>,
    /// One unchanged texel of `tex` lets a sampler change avoid uploading the whole image (none while
    /// `native` is drawn).
    pub first_pixel: Option<egui::Color32>,
}

impl TexView {
    /// The picture `color` in a new texture.
    fn of(ctx: &egui::Context, slot: Slot, color: egui::ColorImage, options: egui::TextureOptions, keep_pixels: bool) -> TexView {
        let color = Arc::new(color);
        let (pixels, first_pixel) = (keep_pixels.then(|| color.clone()), color.pixels.first().copied());
        TexView { tex: ctx.load_texture(format!("{slot:?}"), color, options), pixels, hdr: None, native: None, first_pixel }
    }

    /// Sample what is drawn with `options` from now on. egui has no sampler-only delta: rewriting one
    /// unchanged texel updates its sampler without retaining or re-uploading a potentially large image.
    fn sample(&mut self, options: egui::TextureOptions) {
        if let Some(hdr) = self.hdr.as_mut() {
            hdr.sample(options);
        }
        if let Some(native) = self.native.as_mut() {
            native.sample(options);
        } else if let Some(pixel) = self.first_pixel {
            self.tex.set_partial([0, 0], egui::ColorImage::filled([1, 1], pixel), options);
        }
    }

    /// The texture to draw: the GPU-resident render when the slot shows one, else `tex`. Views are
    /// drawn with this (or [`Self::paint_id`]), never `tex.id()`: a draft that stayed on the GPU
    /// leaves `tex` a 1 × 1 placeholder.
    pub fn id(&self) -> egui::TextureId {
        self.native.as_ref().map_or_else(|| self.tex.id(), |n| n.id)
    }

    /// The texture to draw this picture with: its HDR rendition when it has one.
    pub fn paint_id(&self) -> egui::TextureId {
        self.hdr.as_ref().map_or_else(|| self.id(), |h| h.id)
    }
}

/// Draws renders that stayed on the GPU ([`lightcraft_engine::media::ScreenFrame`]): the window's
/// renderer registers their textures. Installed by a host whose GPU renderer runs on the window's
/// device (the desktop app); without one, every render comes back as pixels.
pub trait ScreenTextures {
    /// Show `frame` under `id` (one this returned before, updated in place) or a new id, sampled
    /// with `options` (nearest magnification for a native-resolution photo zoomed past 100 %,
    /// #2643); `None` when it can't be shown. Called again with the same frame and id when only
    /// `options` changed (the zoom crossed 100 % while the render stays).
    fn show(&mut self, frame: &ScreenFrame, id: Option<egui::TextureId>, options: egui::TextureOptions) -> Option<egui::TextureId>;
    /// Release `id` (and the texture it shows).
    fn free(&mut self, id: egui::TextureId);
    /// The pixels `frame` holds, read back from the GPU: only for a headless screenshot of a view
    /// that shows it ([`Renderer::cpu_textures`]). `None` when they can't be read (the view is
    /// then left out of the picture).
    fn read(&self, frame: &ScreenFrame) -> Option<egui::ColorImage> {
        let _ = frame;
        None
    }
}

/// The window's [`ScreenTextures`], shared by the renderer and the textures it registered.
type Screen = Rc<RefCell<Box<dyn ScreenTextures>>>;

/// A GPU-resident texture a slot shows: registered with the window until the view lets go of it
/// (another picture, the slot released, everything forgotten), then freed.
pub struct NativeTex {
    pub id: egui::TextureId,
    /// The render it shows: shown again when the sampler changes, and read back for a headless
    /// screenshot ([`Renderer::cpu_textures`]).
    frame: ScreenFrame,
    /// How the window samples it.
    options: egui::TextureOptions,
    screen: Screen,
}

impl NativeTex {
    /// The host registers the same texture with the other sampler.
    fn sample(&mut self, options: egui::TextureOptions) {
        if self.options != options
            && let Ok(mut screen) = self.screen.try_borrow_mut()
            && screen.show(&self.frame, Some(self.id), options).is_some()
        {
            self.options = options;
        }
    }

    /// A GPU-resident texture shown under `id` without a GPU, for a test that supplies its pixels itself.
    #[cfg(test)]
    pub(crate) fn posed(id: egui::TextureId) -> NativeTex {
        struct NoScreen;
        impl ScreenTextures for NoScreen {
            fn show(&mut self, _: &ScreenFrame, _: Option<egui::TextureId>, _: egui::TextureOptions) -> Option<egui::TextureId> {
                None
            }
            fn free(&mut self, _: egui::TextureId) {}
        }
        NativeTex {
            id,
            frame: ScreenFrame { width: 1, height: 1 },
            options: egui::TextureOptions::LINEAR,
            screen: Rc::new(RefCell::new(Box::new(NoScreen))),
        }
    }
}

impl Drop for NativeTex {
    fn drop(&mut self) {
        // (never re-entered: the screen is only borrowed for a call that drops no texture)
        if let Ok(mut s) = self.screen.try_borrow_mut() {
            s.free(self.id);
        }
    }
}

/// What a slot shows, with its egui texture (the facts derefs to [`TexView`]).
pub type Tex = Shown<TexView>;

/// The texture of a render: its pixels as egui wants them. Renders are opaque, so the common case
/// is a plain copy; only a pixel with alpha pays for premultiplying. (The generic conversion, on
/// the UI thread, was most of the time a 5 MP zoom window took to show.)
pub(crate) fn color_image(img: &lightcraft_raster::Rgba8) -> egui::ColorImage {
    let pixels = img
        .data
        .iter()
        .map(|p| if p[3] == 255 { egui::Color32::from_rgb(p[0], p[1], p[2]) } else { egui::Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]) })
        .collect();
    egui::ColorImage { size: [img.width, img.height], source_size: egui::vec2(img.width as f32, img.height as f32), pixels }
}

/// The active plot and Lab histogram can be visible together. Share one
/// render, one measurement worker and one result for the same frame.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ScopeRequest {
    plot: Option<crate::state::Scope>,
    lab: bool,
}

/// What was measured of a [`ScopeFrame`]: the plot of one scope (its vectorscope at each zoom of
/// [`crate::state::VectorscopeSettings::ZOOMS`], or its waveform), the Lab histogram, or both. A
/// measurement with no plot holds only the Lab histogram. Measured off the UI thread
/// (several milliseconds a zoom), so it lags the frame while a newer one is measured and the plot
/// keeps the last one. [`Renderer::scope_measurements`] keeps the last one of each scope, and the
/// last one with no plot.
pub struct ScopeMeasurement {
    pub photo: PhotoId,
    /// The frame and the measured area together key the density texture.
    pub key: u64,
    request: ScopeRequest,
    pub lab: Option<lightcraft_raster::scope::LabHistogram>,
    pub area: Option<lightcraft_engine::scope::ScopeArea>,
    /// The measured frame's pixel boundaries, for positioning the hover marker.
    pub(crate) sampled_area: Option<lightcraft_engine::scope::ScopeArea>,
    /// The colour space of the frame it was measured in: it is only ever drawn against that space's graticule.
    pub space: lightcraft_engine::pipeline::OutputSpace,
    vectorscopes: Vec<(u8, Arc<lightcraft_raster::scope::Vectorscope>)>,
    waveform: Option<Arc<lightcraft_raster::scope::Waveform>>,
}

/// The plot of one scope: its vectorscopes or its waveform.
struct ScopePlot {
    vectorscopes: Vec<(u8, Arc<lightcraft_raster::scope::Vectorscope>)>,
    waveform: Option<Arc<lightcraft_raster::scope::Waveform>>,
    sampled_area: Option<lightcraft_engine::scope::ScopeArea>,
}

impl ScopePlot {
    fn of(
        scope: crate::state::Scope,
        space: lightcraft_engine::pipeline::OutputSpace,
        area: Option<lightcraft_engine::scope::ScopeArea>,
        image: &lightcraft_raster::Rgba8,
    ) -> Self {
        use lightcraft_raster::scope::{Vectorscope, Waveform};
        // Crop once on the measurement worker. Pixel Values still reads the whole frame.
        let cropped = area.map(|a| a.crop_with_bounds(image));
        let sampled_area = cropped.as_ref().map(|(_, bounds)| *bounds);
        let image = cropped.as_ref().map_or(image, |(part, _)| part);
        let measured_in = space.scope_space();
        let (mut vectorscopes, mut waveform) = (Vec::new(), None);
        match scope {
            crate::state::Scope::Vectorscope => {
                vectorscopes = crate::state::VectorscopeSettings::ZOOMS
                    .iter()
                    .map(|&z| {
                        (
                            z,
                            Arc::new(if z <= 1 {
                                Vectorscope::of(image, &measured_in)
                            } else {
                                Vectorscope::zoomed_in(image, f32::from(z), &measured_in)
                            }),
                        )
                    })
                    .collect();
            }
            crate::state::Scope::Waveform => waveform = Some(Arc::new(Waveform::of(image, &measured_in))),
        }
        Self { vectorscopes, waveform, sampled_area }
    }
}

/// What one run of the measurement worker came back with. The plot and the Lab histogram are
/// measured, and fail, each on its own.
struct ScopeOutcome {
    /// The parts that were made; `None` when none was.
    measurement: Option<ScopeMeasurement>,
    plot_failed: Option<(crate::state::Scope, String)>,
    lab_failed: Option<String>,
}

impl ScopeOutcome {
    fn measure(
        photo: PhotoId,
        key: u64,
        request: ScopeRequest,
        space: lightcraft_engine::pipeline::OutputSpace,
        area: Option<lightcraft_engine::scope::ScopeArea>,
        image: &lightcraft_raster::Rgba8,
    ) -> Self {
        use lightcraft_engine::guard::catch;
        let plot = request.plot.map(|scope| (scope, catch("Measuring the scopes", || ScopePlot::of(scope, space, area, image))));
        let lab =
            request.lab.then(|| catch("Measuring the Lab histogram", || lightcraft_raster::scope::LabHistogram::of(image, &space.scope_space())));
        Self::of_parts(photo, key, space, area, plot, lab)
    }

    fn of_parts(
        photo: PhotoId,
        key: u64,
        space: lightcraft_engine::pipeline::OutputSpace,
        area: Option<lightcraft_engine::scope::ScopeArea>,
        plot: Option<(crate::state::Scope, Result<ScopePlot, String>)>,
        lab: Option<Result<lightcraft_raster::scope::LabHistogram, String>>,
    ) -> Self {
        let (plot, plot_failed) = match plot {
            Some((scope, Ok(made))) => (Some((scope, made)), None),
            Some((scope, Err(e))) => (None, Some((scope, e))),
            None => (None, None),
        };
        let (lab, lab_failed) = match lab {
            Some(Ok(made)) => (Some(made), None),
            Some(Err(e)) => (None, Some(e)),
            None => (None, None),
        };
        let measurement = (plot.is_some() || lab.is_some()).then(|| {
            // (kept under its plot only when that was made: a failed plot must not replace the scope's last one)
            let request = ScopeRequest { plot: plot.as_ref().map(|p| p.0), lab: lab.is_some() };
            let area = plot.as_ref().and(area);
            let (vectorscopes, waveform, sampled_area) =
                plot.map_or_else(|| (Vec::new(), None, None), |(_, p)| (p.vectorscopes, p.waveform, p.sampled_area));
            ScopeMeasurement { photo, key, request, lab, area, sampled_area, space, vectorscopes, waveform }
        });
        Self { measurement, plot_failed, lab_failed }
    }
}

impl ScopeMeasurement {
    /// The vectorscope at `zoom`; unmagnified for a zoom it was not measured at.
    pub fn vectorscope(&self, zoom: u8) -> Option<&Arc<lightcraft_raster::scope::Vectorscope>> {
        self.vectorscopes.iter().find(|(z, _)| *z == zoom).or_else(|| self.vectorscopes.first()).map(|(_, v)| v)
    }

    /// The waveform, when the measurement was made for it.
    pub fn waveform(&self) -> Option<&Arc<lightcraft_raster::scope::Waveform>> {
        self.waveform.as_ref()
    }
}

/// The app's render queue: the shared [`Scheduler`] with egui textures.
pub struct Renderer {
    sched: Scheduler<TexView>,
    /// Draws GPU-resident renders ([`Self::set_screen_textures`]); with it, interactive drafts of
    /// views stay on the GPU.
    screen: Option<Screen>,
    /// Keep a CPU copy of every texture so the UI can be rasterized headlessly (set when the app
    /// is driven by the control channel).
    pub keep_pixels: bool,
    /// Where HDR pictures become textures: the window's renderer, when it has a surface that can show
    /// them ([`Self::set_hdr_sink`]).
    hdr_sink: Option<Arc<dyn HdrSink>>,
    /// The context the pool's workers wake (see [`Self::wake_pool_for`]).
    #[cfg(not(target_arch = "wasm32"))]
    woken: Option<egui::Context>,
    /// Each view owns its zoom; automatic Fit/Fill views default to linear.
    texture_zoom: HashMap<Slot, Zoom>,
    /// The scheduler's [`Scheduler::epoch`] the measurements below belong to.
    scope_epoch: u64,
    /// The last measurement of each scope (at most one per scope, of any frame, so a scope brought to the
    /// front shows its last plot while the new one is made), and the one being made on a worker thread
    /// ([`Renderer::advance_scope_measurement`]).
    pub scope_measurements: Vec<Arc<ScopeMeasurement>>,
    scope_measuring: Option<(u64, std::sync::mpsc::Receiver<ScopeOutcome>)>,
    /// The frame, and the scope, whose plot failed to measure (not tried again for that scope).
    scope_measure_failed: Option<(u64, crate::state::Scope)>,
    /// The frame whose Lab histogram failed to measure (not tried again).
    lab_measure_failed: Option<u64>,
    /// The scope in front, so its frames are worth measuring (the pixel readout alone reads
    /// only the frame's pixels, and a scope behind a tab costs nothing); set every frame.
    pub measure_scope: Option<crate::state::Scope>,
    pub measure_lab: bool,
    pub scope_region: crate::state::ScopeRegion,
    #[cfg(test)]
    pub(crate) thumb_jobs_built: usize,
}

/// Render workers of an app built by this crate's own tests. Most of them build an app, several
/// run at once, and a test needs a render or two at a time, not the machine's six (issue #3067:
/// sixteen tests at once ran about 96 render threads on 16 cores). A test that needs more asks
/// for them with [`Renderer::with_worker_threads`].
#[cfg(test)]
pub(crate) const TEST_WORKERS: usize = 2;

impl Default for Renderer {
    #[cfg(not(test))]
    fn default() -> Self {
        Self::from_scheduler(Scheduler::default())
    }

    #[cfg(test)]
    fn default() -> Self {
        Self::with_worker_threads(TEST_WORKERS)
    }
}

impl Deref for Renderer {
    type Target = Scheduler<TexView>;
    fn deref(&self) -> &Scheduler<TexView> {
        &self.sched
    }
}

impl DerefMut for Renderer {
    fn deref_mut(&mut self) -> &mut Scheduler<TexView> {
        &mut self.sched
    }
}

/// Makes and updates the textures of finished renders.
struct Textures<'a> {
    ctx: &'a egui::Context,
    keep_pixels: bool,
    hdr: Option<&'a Arc<dyn HdrSink>>,
    screen: Option<&'a Screen>,
    zoom: &'a HashMap<Slot, Zoom>,
    /// The picture about to be shown holds the photo's own pixels ([`Present::sampled`]).
    full_res: bool,
}

impl Textures<'_> {
    /// How `slot`'s next picture is sampled.
    fn options(&self, slot: Slot) -> egui::TextureOptions {
        texture_options(slot, self.full_res, self.zoom.get(&slot).copied().unwrap_or_default())
    }
}

impl Present<TexView> for Textures<'_> {
    fn sampled(&mut self, _: Slot, full_res: bool) {
        self.full_res = full_res;
    }

    fn make(&mut self, slot: Slot, image: lightcraft_raster::Rgba8) -> TexView {
        TexView::of(self.ctx, slot, color_image(&image), self.options(slot), self.keep_pixels)
    }

    fn update(&mut self, slot: Slot, image: lightcraft_raster::Rgba8, view: &mut TexView) {
        let color = Arc::new(color_image(&image));
        view.pixels = self.keep_pixels.then(|| color.clone());
        view.first_pixel = color.pixels.first().copied();
        view.tex.set(color, self.options(slot));
        // pixels again: the slot's GPU-resident texture is let go
        view.native = None;
    }

    fn show_frame(&mut self, slot: Slot, frame: &ScreenFrame, view: Option<&mut TexView>) -> FrameShown<TexView> {
        let Some(screen) = self.screen else { return FrameShown::Refused };
        let reuse = view.as_ref().and_then(|v| v.native.as_ref().map(|n| n.id));
        let options = self.options(slot);
        let Some(id) = screen.try_borrow_mut().ok().and_then(|mut s| s.show(frame, reuse, options)) else { return FrameShown::Refused };
        let native = || NativeTex { id, frame: frame.clone(), options, screen: screen.clone() };
        // (`tex` is never drawn while `native` is set)
        let blank = || egui::ColorImage::filled([1, 1], egui::Color32::BLACK);
        match view {
            Some(v) => {
                // on the switch from pixels the full-size image is dropped for a 1 × 1 placeholder, so a view on the
                // GPU path doesn't keep a second copy of the picture
                if v.native.is_none() {
                    v.tex.set(blank(), egui::TextureOptions::LINEAR);
                }
                match v.native.as_mut() {
                    Some(n) if n.id == id => (n.frame, n.options) = (frame.clone(), options),
                    _ => v.native = Some(native()),
                }
                v.pixels = None;
                v.first_pixel = None;
                v.hdr = None;
                FrameShown::Updated
            }
            None => {
                let tex = self.ctx.load_texture(format!("{slot:?}"), blank(), egui::TextureOptions::LINEAR);
                FrameShown::Made(TexView { tex, pixels: None, hdr: None, native: Some(native()), first_pixel: None })
            }
        }
    }

    fn on_gpu(&self, view: &TexView) -> bool {
        view.native.is_some()
    }

    fn set_hdr(&mut self, slot: Slot, hdr: Option<Arc<HdrPicture>>, view: &mut TexView) {
        view.hdr = match (hdr, self.hdr) {
            (Some(picture), Some(sink)) => HdrTex::make(sink, &picture, view.hdr.take()),
            _ => None,
        };
        if let Some(hdr) = view.hdr.as_mut() {
            hdr.sample(self.options(slot));
        }
    }
}

impl Renderer {
    /// Explicit worker count for hosts and bounded validation runs (one to six on native).
    /// Browser hosts continue to use inline jobs or their installed worker offload.
    pub fn with_worker_threads(threads: usize) -> Self {
        Self::from_scheduler(Scheduler::with_worker_threads(threads))
    }

    #[cfg_attr(not(test), allow(unused_mut))]
    fn from_scheduler(mut sched: Scheduler<TexView>) -> Self {
        // (this crate's tests read the render decisions the scheduler logs)
        #[cfg(test)]
        {
            sched.record_decisions = true;
        }
        let scope_epoch = sched.epoch();
        Renderer {
            sched,
            screen: None,
            keep_pixels: false,
            hdr_sink: None,
            #[cfg(not(target_arch = "wasm32"))]
            woken: None,
            texture_zoom: HashMap::new(),
            scope_epoch,
            scope_measurements: Vec::new(),
            scope_measuring: None,
            scope_measure_failed: None,
            lab_measure_failed: None,
            measure_scope: None,
            measure_lab: false,
            scope_region: crate::state::ScopeRegion::default(),
            #[cfg(test)]
            thumb_jobs_built: 0,
        }
    }

    /// The window can draw HDR pictures, made by `sink` (`None`: it can't, and never could since the
    /// start). Whether they are *asked for* is [`Scheduler::set_hdr_display`]: the display the window
    /// is on can change under a surface that can.
    pub fn set_hdr_sink(&mut self, sink: Option<Arc<dyn HdrSink>>) {
        self.hdr_sink = sink;
    }

    /// Show GPU-resident renders through `screen` from now on (the desktop app, once its GPU
    /// renderer runs on the window's device).
    pub fn set_screen_textures(&mut self, screen: Box<dyn ScreenTextures>) {
        self.screen = Some(Rc::new(RefCell::new(screen)));
        self.sched.set_screen_frames(true);
    }

    /// Whether GPU-resident renders can be shown.
    pub fn has_screen_textures(&self) -> bool {
        self.screen.is_some() && self.sched.screen_frames()
    }

    /// A GPU-resident render couldn't be shown (the scheduler stopped asking for them): let go of the
    /// window's textures (the views drawn from them went with it).
    fn follow_screen(&mut self) {
        if !self.sched.screen_frames() {
            self.screen = None;
        }
    }

    /// Whether [`Self::set_hdr_sink`] gave the window a way to draw HDR.
    pub fn can_draw_hdr(&self) -> bool {
        self.hdr_sink.is_some()
    }

    /// An HDR picture is on screen: the loupe's render of an HDR edit, drawn in HDR.
    pub fn shows_hdr(&self) -> bool {
        self.textures.get(&Slot::Main).is_some_and(|t| t.hdr.is_some())
    }

    /// How the texture of `slot` is sampled: the same choice drives uploads, retained samplers and
    /// software copies.
    fn texture_options(&self, slot: Slot, full_res: bool) -> egui::TextureOptions {
        texture_options(slot, full_res, self.texture_zoom.get(&slot).copied().unwrap_or_default())
    }

    /// Automatic Fit views can borrow Main while their own render is pending, but must not
    /// enlarge its explicit-zoom nearest sampler. Shrinking it is still linear and safe.
    pub fn main_for_fit(&self, photo: PhotoId, physical_bounds: [f32; 2]) -> Option<&Tex> {
        self.textures.get(&Slot::Main).filter(|t| {
            t.photo == photo
                && (self.texture_options(Slot::Main, t.full_res) == egui::TextureOptions::LINEAR
                    || physical_bounds[0] <= t.size[0] as f32
                    || physical_bounds[1] <= t.size[1] as f32)
        })
    }

    /// Refresh a view's sampler even while navigation keeps its existing render (SizeHold).
    pub fn set_texture_zoom(&mut self, slot: Slot, zoom: Zoom) {
        let old = self.texture_zoom.insert(slot, zoom).unwrap_or_default();
        if let Some(t) = self.sched.textures.get_mut(&slot) {
            let options = texture_options(slot, t.full_res, zoom);
            if options != texture_options(slot, t.full_res, old) {
                t.view.sample(options);
            }
        }
    }

    /// Drop every texture, cached stage and scope measurement ([`Scheduler::forget_all`]).
    pub fn forget_all(&mut self) {
        self.sched.forget_all();
        self.follow_epoch();
    }

    /// The scheduler started over (another library: photo ids changed meaning): the scopes' measurements go too.
    fn follow_epoch(&mut self) {
        if self.scope_epoch != self.sched.epoch() {
            self.scope_epoch = self.sched.epoch();
            self.scope_measurements.clear();
            self.scope_measuring = None;
        }
    }

    /// Collect finished jobs into textures, and ask for a repaint while renders are in flight (or
    /// the idle trim is due). Returns true if anything changed.
    pub fn poll(&mut self, ctx: &egui::Context, session: &mut Session) -> bool {
        // before the results are collected: one that comes later wakes the window
        #[cfg(not(target_arch = "wasm32"))]
        self.wake_pool_for(ctx);
        let mut textures = Textures {
            ctx,
            keep_pixels: self.keep_pixels,
            hdr: self.hdr_sink.as_ref(),
            screen: self.screen.as_ref(),
            zoom: &self.texture_zoom,
            full_res: false,
        };
        let polled = self.sched.poll(session, &mut textures);
        self.follow_screen();
        self.follow_epoch();
        let measured = self.advance_scope_measurement(ctx);
        if let Some(after) = polled.wake_after {
            ctx.request_repaint_after(after);
        }
        polled.changed() | measured
    }

    /// Make the pool's workers wake `ctx` when a result is ready, so the window sleeps meanwhile.
    /// The root viewport is named: a plain request from another thread would go to whichever
    /// viewport is being drawn.
    #[cfg(not(target_arch = "wasm32"))]
    fn wake_pool_for(&mut self, ctx: &egui::Context) {
        if self.woken.as_ref() == Some(ctx) {
            return;
        }
        let wake = ctx.clone();
        self.sched.set_notify(Some(Arc::new(move || wake.request_repaint_after_for(RESULT_WAKE, egui::ViewportId::ROOT))));
        self.sched.workers_wake = true;
        self.woken = Some(ctx.clone());
    }

    /// In a slider drag, give the loupe's draft until `budget` to finish, so it is drawn in this
    /// frame ([`Scheduler::wait_for_draft`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn wait_for_draft(&mut self, ctx: &egui::Context, session: &mut Session, budget: std::time::Duration) {
        let mut textures = Textures {
            ctx,
            keep_pixels: self.keep_pixels,
            hdr: self.hdr_sink.as_ref(),
            screen: self.screen.as_ref(),
            zoom: &self.texture_zoom,
            full_res: false,
        };
        self.sched.wait_for_draft(session, &mut textures, budget);
        self.follow_screen();
    }

    /// The last measurement of `scope`, of whichever frame.
    pub fn scope_measurement(&self, scope: crate::state::Scope) -> Option<&Arc<ScopeMeasurement>> {
        self.scope_measurements.iter().find(|m| m.request.plot == Some(scope))
    }

    fn scope_request(&self) -> Option<ScopeRequest> {
        (self.measure_scope.is_some() || self.measure_lab).then_some(ScopeRequest { plot: self.measure_scope, lab: self.measure_lab })
    }

    pub(crate) fn lab_measurement(&self) -> Option<&ScopeMeasurement> {
        // Entries are kept per plot, so several can hold Lab data, of different edits. The newest
        // frame's comes first, whichever plot it was measured with (as `advance_scope_measurement`
        // counts it); until that frame is measured, the most recent one.
        let lab = || self.scope_measurements.iter().filter(|m| m.lab.is_some());
        let current = self.scope_frame.as_ref().and_then(|f| lab().find(|m| m.photo == f.photo && m.key == self.scope_key(f)));
        current.or_else(|| lab().next_back()).map(AsRef::as_ref)
    }

    /// Keep `m` as the last measurement of its scope.
    fn keep_scope_measurement(&mut self, m: ScopeMeasurement) {
        self.scope_measurements.retain(|old| old.request.plot != m.request.plot);
        self.scope_measurements.push(Arc::new(m));
    }

    /// Whether a scope frame is being measured on a worker thread.
    pub fn measuring_scopes(&self) -> bool {
        self.scope_measuring.is_some()
    }

    /// Undo can reuse a frame without a new render to clear a later edit's error.
    pub(crate) fn scope_render_failed(&self, key: u64) -> bool {
        self.failed.get(&Slot::Scopes).is_some_and(|f| f.0 == key) && !self.is_pending(Slot::Scopes)
    }

    /// The key of a measurement of `frame`: the frame and the measured area together.
    fn scope_key(&self, frame: &ScopeFrame) -> u64 {
        use std::hash::{Hash, Hasher};
        // (a plain hash: an egui id would keep a debug-name entry for every area a drag passes through)
        self.scope_region.for_photo(Some(frame.photo)).area.map_or(frame.key, |area| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            ("scope-area", frame.key, area.bounds().map(f32::to_bits)).hash(&mut h);
            h.finish()
        })
    }

    /// Whether measuring the newest scope frame for the scope in front failed.
    pub fn scope_measure_failed(&self) -> bool {
        self.scope_frame.as_ref().zip(self.measure_scope).is_some_and(|(f, scope)| self.scope_measure_failed == Some((self.scope_key(f), scope)))
    }

    /// Whether measuring the Lab histogram of the newest scope frame failed.
    pub(crate) fn lab_measure_failed(&self) -> bool {
        self.scope_frame.as_ref().is_some_and(|f| self.lab_measure_failed == Some(self.scope_key(f)))
    }

    /// Keep what a measurement of the frame `key` made, and note what of it failed.
    fn keep_scope_outcome(&mut self, key: u64, outcome: ScopeOutcome) -> bool {
        if let Some((scope, e)) = outcome.plot_failed {
            self.scope_measure_failed = Some((key, scope));
            log::warn!("scopes: {e}");
        }
        if let Some(e) = outcome.lab_failed {
            self.lab_measure_failed = Some(key);
            log::warn!("Lab histogram: {e}");
        }
        let Some(m) = outcome.measurement else { return false };
        self.keep_scope_measurement(m);
        true
    }

    /// Take a finished scope measurement, and start measuring the newest scope frame when
    /// a scope is in front, the frame has no measurement for it yet and nothing else is being measured: one worker at a time, which skips the frames
    /// that came while it worked. Whether a measurement arrived.
    fn advance_scope_measurement(&mut self, ctx: &egui::Context) -> bool {
        let mut arrived = false;
        if let Some((measuring, done)) = &self.scope_measuring {
            let measuring = *measuring;
            match done.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.scope_measuring = None,
                Ok(outcome) => {
                    self.scope_measuring = None;
                    arrived = self.keep_scope_outcome(measuring, outcome);
                }
            }
        }
        let Some(wanted) = self.scope_request() else { return arrived };
        let Some(frame) = self.scope_frame.as_ref() else { return arrived };
        // (what this frame still lacks, leaving out what failed on it: an older frame's plot is shown meanwhile)
        let key = self.scope_key(frame);
        let current = |m: &ScopeMeasurement| m.photo == frame.photo && m.key == key;
        let plot = wanted.plot.filter(|&scope| {
            self.scope_measure_failed != Some((key, scope)) && !self.scope_measurements.iter().any(|m| current(m) && m.request.plot == Some(scope))
        });
        let lab = wanted.lab && self.lab_measure_failed != Some(key) && !self.scope_measurements.iter().any(|m| current(m) && m.lab.is_some());
        if plot.is_none() && !lab {
            return arrived;
        }
        let request = ScopeRequest { plot, lab };
        let (photo, space, image) = (frame.photo, frame.space, frame.image.clone());
        let area = self.scope_region.for_photo(Some(photo)).area;
        let measure = move || ScopeOutcome::measure(photo, key, request, space, area, &image);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = ctx.clone();
            let measure = measure.clone();
            let spawned = std::thread::Builder::new().name("lc-scopes".into()).spawn(move || {
                let _ = tx.send(measure());
                ctx.request_repaint();
            });
            match spawned {
                Ok(_) => {
                    self.scope_measuring = Some((key, rx));
                    return arrived;
                }
                Err(e) => log::warn!("scopes: can't start a thread ({e}); measuring here"),
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = ctx;
        let outcome = measure();
        self.keep_scope_outcome(key, outcome);
        true
    }

    /// What the renderer holds: per-view stage caches (CPU images and GPU buffers) and textures.
    pub fn memory(&self) -> serde_json::Value {
        let mut m = self.sched.memory();
        let copies: usize = self.textures.values().filter_map(|t| t.pixels.as_ref()).map(|p| p.pixels.len() * 4).sum();
        m["textures"]["cpuCopyBytes"] = copies.into();
        m
    }

    /// Show `img` in `slot` (an image the app already has, such as a thumbnail a camera made:
    /// [`Slot::Camera`]).
    pub fn put_image(&mut self, ctx: &egui::Context, slot: Slot, img: &lightcraft_raster::Rgba8) {
        let view = TexView::of(ctx, slot, color_image(img), egui::TextureOptions::LINEAR, self.keep_pixels);
        let shown = Shown {
            look: None,
            key: 0,
            photo: lightcraft_catalog::PhotoId(0),
            size: [img.width, img.height],
            histogram: None,
            ms: 0.0,
            quick: None,
            full_res: false,
            request_id: 0,
            draft: false,
            slide_photo: None,
            view,
        };
        self.textures.insert(slot, shown);
    }

    /// CPU copies of the current textures by id (see [`Self::keep_pixels`]); a view drawn straight
    /// from the GPU is read back from it (only here: drawing it never does).
    pub fn cpu_textures(&self) -> HashMap<egui::TextureId, crate::softpaint::CpuTexture> {
        let mut all = HashMap::new();
        for (slot, t) in &self.textures {
            let options = self.texture_options(*slot, t.full_res);
            let sampled = |image| crate::softpaint::CpuTexture { image, magnification: options.magnification, minification: options.minification };
            if let Some(n) = &t.native {
                let read = if self.keep_pixels { n.screen.try_borrow().ok().and_then(|s| s.read(&n.frame)) } else { None };
                if let Some(image) = read {
                    all.insert(n.id, sampled(Arc::new(image)));
                }
                continue;
            }
            let Some(pixels) = t.pixels.clone() else { continue };
            // (the headless picture of an HDR texture is its 8-bit one)
            if let Some(h) = &t.hdr {
                all.insert(h.id, sampled(pixels.clone()));
            }
            all.insert(t.tex.id(), sampled(pixels));
        }
        all
    }
}

#[cfg(test)]
mod thumbnail_tests;

#[cfg(test)]
mod thumbnail_memory_tests;

#[test]
fn lab_histogram_recovers_when_undo_reuses_a_good_frame() {
    use crate::{LightcraftApp, Services, headless::Headless};
    use serde_json::json;
    use std::time::Duration;

    let app = LightcraftApp::new(Session::with_demo(), Services { png: None, ..Default::default() });
    let mut h = Headless::new(app, [1400.0, 1000.0], 1.0);
    h.view.ctx.enable_accesskit();
    let r = h.request("ui.set", json!({"view":"detail","right":"edit","histogramMode":"lab"}), Duration::from_secs(20));
    assert_eq!(r["ok"], true, "{r}");
    h.settle(Duration::from_secs(120));
    let frame = h.app.renderer.scope_frame.as_ref().unwrap();
    let (photo, key) = (frame.photo, frame.key);
    let measured = |h: &Headless| {
        h.view.accesskit.as_ref().unwrap().nodes.iter().any(|(_, n)| n.description().is_some_and(|d| d.contains("L*") && d.contains("a*")))
    };
    assert!(measured(&h));

    // A failed edit leaves the previous frame in place. Undo can reuse that frame
    // without another successful render to displace the error.
    let renderer = &mut h.app.renderer;
    let rev = renderer.catalog_rev;
    renderer.failed.insert(Slot::Scopes, (key.wrapping_add(1), "failed edit".into(), rev, photo));
    h.step();
    assert!(measured(&h), "the cached edit still has a valid Lab measurement");
}

#[test]
fn lab_and_plot_results_follow_the_frame_and_fail_on_their_own() {
    use crate::state::Scope;
    use lightcraft_engine::pipeline::OutputSpace::Srgb;
    let (photo, image) = (PhotoId(1), lightcraft_raster::Rgba8 { width: 1, height: 1, data: vec![[255; 4]] });
    let mut r = Renderer::default();
    let frame = |key| Some(ScopeFrame { photo, key, space: Srgb, image: Arc::new(image.clone()) });
    let measure = |key, plot, lab| ScopeOutcome::measure(photo, key, ScopeRequest { plot, lab }, Srgb, None, &image);
    let shown = |r: &Renderer| r.lab_measurement().map(|m| m.key);

    r.keep_scope_outcome(1, measure(1, None, true));
    r.keep_scope_outcome(2, measure(2, Some(Scope::Vectorscope), true));
    r.scope_frame = frame(2);
    assert_eq!(shown(&r), Some(2), "a newer edit measured under another plot");
    r.keep_scope_outcome(2, measure(2, Some(Scope::Waveform), false));
    r.measure_scope = Some(Scope::Waveform);
    assert_eq!(shown(&r), Some(2), "the plot in front has no Lab data, another has this frame's");

    r.measure_lab = true;
    r.scope_frame = frame(3);
    let lab = lightcraft_raster::scope::LabHistogram::of(&image, &Srgb.scope_space());
    r.keep_scope_outcome(3, ScopeOutcome::of_parts(photo, 3, Srgb, None, Some((Scope::Waveform, Err("plot".into()))), Some(Ok(lab))));
    assert!(r.scope_measure_failed() && !r.lab_measure_failed());
    assert_eq!(shown(&r), Some(3));
    assert_eq!(r.scope_measurement(Scope::Waveform).map(|m| m.key), Some(2), "the scope keeps its last plot");

    r.scope_frame = frame(4);
    let plot = ScopePlot::of(Scope::Waveform, Srgb, None, &image);
    r.keep_scope_outcome(4, ScopeOutcome::of_parts(photo, 4, Srgb, None, Some((Scope::Waveform, Ok(plot))), Some(Err("lab".into()))));
    assert!(r.lab_measure_failed() && !r.scope_measure_failed());
    assert_eq!(r.scope_measurement(Scope::Waveform).map(|m| m.key), Some(4));
}

#[cfg(test)]
mod color_image_tests {
    use super::*;

    // The texture a render becomes is what egui would make of its bytes, whatever the alpha
    #[test]
    fn the_fast_conversion_equals_eguis() {
        let img = lightcraft_raster::Rgba8::from_fn(37, 29, |x, y| {
            let a = match (x + y) % 5 {
                0 => 0,
                1 => 17,
                2 => 128,
                _ => 255,
            };
            [(x * 7) as u8, (y * 9) as u8, (x * y) as u8, a]
        });
        let want = egui::ColorImage::from_rgba_unmultiplied([img.width, img.height], &img.as_bytes());
        let got = color_image(&img);
        assert_eq!(got.size, want.size);
        assert_eq!(got.pixels, want.pixels);
    }

    #[test]
    fn an_empty_image_is_an_empty_texture() {
        let img = lightcraft_raster::Rgba8::new(0, 0);
        assert!(color_image(&img).pixels.is_empty());
    }
}

#[cfg(test)]
mod hdr_tests {
    use super::*;
    use crate::hdr::recorder::Recorder;

    fn picture() -> Arc<HdrPicture> {
        Arc::new(HdrPicture { width: 4, height: 2, rgba16f: vec![0; 4 * 2 * 4], peak: 8.0 })
    }

    // An HDR picture is drawn instead of the 8-bit one while the slot has it; an SDR render that takes
    // its place (HDR switched off, the window on another display) takes it away
    #[test]
    fn an_hdr_picture_replaces_the_8_bit_one_until_an_sdr_render_does() {
        let ctx = egui::Context::default();
        let rec = Arc::new(Recorder::default());
        let sink: Arc<dyn HdrSink> = rec.clone();
        let zoom = HashMap::from([(Slot::Main, Zoom::Percent(200.0))]);
        let mut t = Textures { ctx: &ctx, keep_pixels: true, hdr: Some(&sink), screen: None, zoom: &zoom, full_res: false };
        let mut view = t.make(Slot::Main, lightcraft_raster::Rgba8::new(4, 2));
        assert_eq!(view.paint_id(), view.tex.id());
        t.set_hdr(Slot::Main, Some(picture()), &mut view);
        assert_eq!(view.paint_id(), egui::TextureId::User(1));
        // the next one is written into the same texture
        t.set_hdr(Slot::Main, Some(picture()), &mut view);
        assert_eq!(view.paint_id(), egui::TextureId::User(1));
        assert_eq!(rec.log.lock().unwrap().len(), 2, "no new texture, no free");
        t.set_hdr(Slot::Main, None, &mut view);
        assert_eq!(view.paint_id(), view.tex.id());
        assert_eq!(rec.log.lock().unwrap().last().map(String::as_str), Some("free User(1)"));
        // a window with no way to draw HDR never has one
        let mut none = Textures { ctx: &ctx, keep_pixels: false, hdr: None, screen: None, zoom: &zoom, full_res: false };
        none.set_hdr(Slot::Main, Some(picture()), &mut view);
        assert!(view.hdr.is_none());
    }

    // The headless painter draws an HDR picture's id with the 8-bit pixels (the control channel's
    // screenshots of a window that shows HDR)
    #[test]
    fn headless_screenshots_draw_the_8_bit_pixels_of_an_hdr_picture() {
        let ctx = egui::Context::default();
        let sink: Arc<dyn HdrSink> = Arc::new(Recorder::default());
        let mut r = Renderer { keep_pixels: true, ..Default::default() };
        r.set_hdr_sink(Some(sink.clone()));
        assert!(r.can_draw_hdr() && !r.shows_hdr());
        let zoom = HashMap::from([(Slot::Main, Zoom::Percent(200.0))]);
        let mut t = Textures { ctx: &ctx, keep_pixels: true, hdr: Some(&sink), screen: None, zoom: &zoom, full_res: false };
        let mut view = t.make(Slot::Main, lightcraft_raster::Rgba8::new(4, 2));
        t.set_hdr(Slot::Main, Some(picture()), &mut view);
        let shown = Shown {
            look: None,
            key: 0,
            photo: lightcraft_catalog::PhotoId(1),
            size: [4, 2],
            histogram: None,
            ms: 0.0,
            quick: None,
            full_res: false,
            request_id: 0,
            draft: false,
            slide_photo: None,
            view,
        };
        r.textures.insert(Slot::Main, shown);
        assert!(r.shows_hdr());
        let cpu = r.cpu_textures();
        assert!(cpu.contains_key(&egui::TextureId::User(1)) && cpu.len() == 2);
    }

    // The HDR picture of a native-resolution render shows its pixels past 100 %, as the 8-bit one does (#2643)
    #[test]
    fn an_hdr_picture_is_sampled_like_the_8_bit_one() {
        let ctx = egui::Context::default();
        let rec = Arc::new(Recorder::default());
        let sink: Arc<dyn HdrSink> = rec.clone();
        let zoom = HashMap::from([(Slot::Main, Zoom::Percent(200.0))]);
        let mut t = Textures { ctx: &ctx, keep_pixels: false, hdr: Some(&sink), screen: None, zoom: &zoom, full_res: false };
        let last = || rec.log.lock().unwrap().last().cloned();
        t.sampled(Slot::Main, true);
        let mut view = t.make(Slot::Main, lightcraft_raster::Rgba8::new(4, 2));
        t.set_hdr(Slot::Main, Some(picture()), &mut view);
        assert_eq!(last().as_deref(), Some("sample User(1) Nearest"));
        view.sample(egui::TextureOptions::LINEAR);
        assert_eq!(last().as_deref(), Some("sample User(1) Linear"), "back at 100 %");
        let asked = rec.log.lock().unwrap().len();
        view.sample(egui::TextureOptions::LINEAR);
        assert_eq!(rec.log.lock().unwrap().len(), asked, "asked for only when it changes");
    }
}
