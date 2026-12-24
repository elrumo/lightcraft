//! **Generative Expand**: the crop's Expand lets the frame reach past the photo's edges, and
//! Generate paints the new area on this device. The answer is stored with the photo's settings
//! ([`lightcraft_develop::ExpandFill`]), so renders and exports never run a model
//! (`lightcraft_pipeline::expand`).
//!
//! What paints, offered by the device's profile ([`ExpandModel::fits`],
//! [`crate::hardware::DeviceProfile`]):
//!
//! - **MI-GAN** (`migan`, ~30 MB, MIT): the AI Remove model. Fast everywhere: the desktop and
//!   phone apps and the browser.
//! - **LaMa** (`lama`, 208 MB, Apache-2.0): continues long structures across a wide strip best.
//!   Computers, and phones that may use 2 GB or more.
//! - **Stable Diffusion 1.5 Inpainting** (`sd15-inpaint`, 2.1 GB, CreativeML OpenRAIL-M): a
//!   diffusion model that draws new detail at 512 pixels. Computers with 8 GB or more, and phones
//!   with a GPU that may use 4 GB.
//! - **Kandinsky 2.2 Inpaint** (`kandinsky22-inpaint`, 9 GB, Apache-2.0): draws new detail at 768
//!   pixels, conditioned on the photo itself. Computers with 16 GB or more.
//! - **SDXL Inpainting** (`sdxl-inpaint`, 6.9 GB, CreativeML Open RAIL++-M): the most detail, at
//!   1024 pixels. Computers with a GPU and 16 GB, or 32 GB without one.
//! - **Classic** (`classic`): no model and no download; texture synthesized from the photo (the
//!   panorama's Fill Edges). Good on sky, water, grass and walls; it can't invent shapes.
//!
//! The user chooses one in the crop tool or in Settings → AI Models, or leaves it on Automatic: the
//! best model for this device ([`Session::recommended_expand_model`]). The diffusion models run on
//! the GPU (Metal) when there is one, else on the CPU, where they take minutes.
//
//! One more way lives outside the engine: **Apple Image Playground** (`appleCloud`), in a native
//! frontend on devices with Apple Intelligence. It is not on the lists above: it runs in Apple's cloud (the
//! app asks every time), through a sheet the user works in, so it is never the default. The engine
//! gives the app the canvas as a picture ([`Session::expand_canvas`], `crop.expandCanvas`) and takes
//! the picture the sheet made ([`Session::apply_expand_picture`], `crop.applyExpandPicture`): the
//! photo stays as it is, the new area comes from the picture in the photo's tones, joined to the
//! photo's edge, with its grain, and is stored like any other fill.
//!
//! The models are optional and never part of LightCraft: the user downloads them (Settings → AI
//! Models, or the crop tool's offer; agents `models.download {"id": "lama", "acknowledged":
//! true}`), and each file is checked against its pinned size and SHA-256 before use.
//!
//! The work runs off the UI thread with a row in the activity stack ([`Session::start_expand`]),
//! or inline for scripts and agents ([`Session::expand_now`]). Either way the result lands as one
//! undo step, "Generative Expand".

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex, PoisonError};

use lightcraft_catalog::{Op, PhotoId};
use lightcraft_develop::ExpandFill;
use lightcraft_erase::Painter;
use lightcraft_erase::expand::Monitor;
use lightcraft_erase::lama::Lama;
use lightcraft_pipeline::expand::ExpandInput;
use serde::Serialize;

use crate::Session;
use crate::activity::{Cancel, TaskGuard, Unit};
use crate::hardware::{DeviceClass, DeviceProfile, GB};
use crate::media::SourceLevel;

/// The start of the error when the chosen model isn't here: the apps offer the download on it.
pub const NOT_INSTALLED: &str = "The Generative Expand model is not downloaded";

/// Painters outside the engine that answer with a picture (`crop.applyExpandPicture`), by the id
/// the fill is stored with.
pub const EXTERNAL_MODELS: [&str; 1] = ["appleCloud"];

/// What a painter outside the engine is given: the canvas as a picture.
pub struct ExternalCanvas {
    /// Names the crop the canvas was made for: [`Session::apply_expand_picture`] refuses an answer for another.
    pub key: u64,
    pub width: usize,
    pub height: usize,
    /// The canvas as a PNG: the photo where it is and a placeholder over the new area (the Classic fill).
    pub png: Vec<u8>,
}

/// The canvas and the photo's pixels in it from a PNG another device sent ([`Session::expand_canvas`] with `mask`):
/// display-encoded, 0 where the model paints. Its size is read from the header before anything is inflated.
fn canvas_from_png(png: &[u8]) -> Result<(lightcraft_raster::Rgb32f, Vec<bool>), String> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let be = |at: usize| png.get(at..at + 4).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_be_bytes);
    let (w, h) = match (png.get(..8) == Some(&SIGNATURE[..]) && png.get(12..16) == Some(&b"IHDR"[..]), be(16), be(20)) {
        (true, Some(w), Some(h)) => (w as usize, h as usize),
        _ => return Err("The canvas isn't a PNG".into()),
    };
    let max = lightcraft_pipeline::expand::MAX_CANVAS;
    if w == 0 || h == 0 || w > max || h > max {
        return Err(format!("The canvas is {w} x {h}; at most {max} a side"));
    }
    let decoded = lightcraft_codecs::decode(png, Default::default()).map_err(|e| format!("The canvas couldn't be read: {e}"))?.to_srgb8();
    if (decoded.width, decoded.height) != (w, h) {
        return Err("The canvas couldn't be read".into());
    }
    let known: Vec<bool> = decoded.data.iter().map(|p| p[3] >= 128).collect();
    let image = lightcraft_raster::Rgb32f::from_fn(w, h, |x, y| {
        let p = decoded.get(x, y);
        if p[3] >= 128 { [p[0], p[1], p[2]].map(|v| f32::from(v) / 255.0) } else { [0.0; 3] }
    });
    Ok((image, known))
}

/// A painted canvas (display-encoded) as a PNG.
fn canvas_png(img: &lightcraft_raster::Rgb32f) -> Result<Vec<u8>, String> {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let rgba = lightcraft_raster::Rgba8::from_fn(img.width, img.height, |x, y| {
        let p = img.get(x, y);
        [byte(p[0]), byte(p[1]), byte(p[2]), 255]
    });
    lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&rgba), &lightcraft_codecs::EncodeMeta::default())
        .map_err(|e| format!("couldn't make the picture: {e}"))
}

/// Names photo `id`'s crop (FNV-1a over its settings, in 53 bits: a number every JSON reader keeps whole).
fn expand_key(id: PhotoId, d: &lightcraft_develop::DevelopSettings) -> u64 {
    let text = format!("{}:{}", id.0, serde_json::to_string(&d.crop).unwrap_or_default());
    text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)) & ((1 << 53) - 1)
}

/// Largest picture file taken from a painter outside the engine (bytes).
const MAX_PICTURE_BYTES: u64 = 64 << 20;

/// Taken by a test that sets the process-wide frontend runner (`lightcraft_vision::host::set_runner`), so two don't race.
#[cfg(test)]
#[cfg_attr(not(feature = "enhance"), allow(dead_code))] // (its tests need the engine's own models)
pub(crate) static HOST_RUNNER_TEST: Mutex<()> = Mutex::new(());

/// Whether the Core ML conversions a frontend runs are among this system's models (`lightcraft_enhance::models::ALL` has
/// them on Apple's systems only): elsewhere none can be listed, downloaded or ready, with a runner or without.
#[cfg(test)]
#[cfg_attr(not(feature = "enhance"), allow(dead_code))]
pub(crate) const HOST_MODELS_LISTED: bool = cfg!(any(target_os = "macos", target_os = "ios"));

/// The id of the frontend's Core ML Stable Diffusion 1.5 among the downloads.
const SD15_HOST_ID: &str = "sd15-inpaint-coreml";

/// Whether this build runs in a browser (one pass at 512, on the page's thread).
const WEB: bool = cfg!(target_arch = "wasm32");

/// What paints the new area.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ExpandModel {
    MiGan,
    Lama,
    Sd15,
    Kandinsky,
    Sdxl,
    Classic,
}

impl ExpandModel {
    /// Every model, in the order the pickers list them (the networks from the smallest).
    pub const ALL: [ExpandModel; 6] =
        [ExpandModel::MiGan, ExpandModel::Lama, ExpandModel::Sd15, ExpandModel::Kandinsky, ExpandModel::Sdxl, ExpandModel::Classic];

    /// The id in commands and in the stored fill (the model's id in Settings → AI Models).
    pub fn id(self) -> &'static str {
        match self {
            ExpandModel::MiGan => lightcraft_erase::ID,
            ExpandModel::Lama => lightcraft_erase::lama::ID,
            ExpandModel::Sd15 => "sd15-inpaint",
            ExpandModel::Kandinsky => "kandinsky22-inpaint",
            ExpandModel::Sdxl => "sdxl-inpaint",
            ExpandModel::Classic => "classic",
        }
    }

    pub fn from_id(id: &str) -> Option<ExpandModel> {
        ExpandModel::ALL.into_iter().find(|m| m.id() == id)
    }

    /// Its name in the app.
    pub fn label(self) -> &'static str {
        match self {
            ExpandModel::MiGan => "MI-GAN",
            ExpandModel::Lama => "LaMa",
            ExpandModel::Sd15 => "Stable Diffusion 1.5",
            ExpandModel::Kandinsky => "Kandinsky 2.2",
            ExpandModel::Sdxl => "SDXL",
            ExpandModel::Classic => "Classic",
        }
    }

    /// A diffusion model (`lightcraft-diffuse`): draws new detail, takes much longer, and needs the
    /// enhancement models of this build.
    pub fn diffusion(self) -> bool {
        matches!(self, ExpandModel::Sd15 | ExpandModel::Kandinsky | ExpandModel::Sdxl)
    }

    /// Whether a device with profile `p` can run the engine's own copy of it (downloading it is another matter: builds
    /// without the model downloader take files put in the models folder by hand, and the browser fetches MI-GAN itself,
    /// `Session::install_eraser`). A phone whose frontend runs Stable Diffusion 1.5 on its neural accelerator is offered
    /// that copy instead ([`Session::expand_available`]).
    pub fn fits(self, p: &DeviceProfile) -> bool {
        let computer = p.class == DeviceClass::Computer;
        let phone = p.class == DeviceClass::Phone;
        // (unknown memory on a computer: offered, the user knows their machine)
        let diffusion = cfg!(feature = "enhance") && !WEB;
        match self {
            ExpandModel::Classic | ExpandModel::MiGan => true,
            ExpandModel::Lama => !WEB && (computer || (phone && p.has_memory(2 * GB, false))),
            // (on a phone the engine's copy, fp16 on the GPU, went past 6.6 GB of an iPhone 17 Pro's limit and was ended by
            // the system before it finished, card #616: only a phone that may use 8 GB runs it)
            ExpandModel::Sd15 => diffusion && ((computer && p.has_memory(8 * GB, true)) || (phone && p.gpu && p.has_memory(8 * GB, false))),
            ExpandModel::Kandinsky => diffusion && computer && p.has_memory(16 * GB, true),
            ExpandModel::Sdxl => diffusion && computer && ((p.gpu && p.has_memory(16 * GB, true)) || p.has_memory(32 * GB, true)),
        }
    }

    /// The model Automatic picks on a device with profile `p`: the most capable one that runs
    /// there in reasonable time. A phone: Stable Diffusion 1.5 when the engine's copy fits (an iPad
    /// that may use 8 GB; a phone whose frontend runs it gets it from [`Session::recommended_expand_model`]),
    /// else LaMa, else MI-GAN. A computer with a GPU: SDXL with 32 GB or more, else Stable
    /// Diffusion 1.5. A computer without one: Stable Diffusion 1.5 with 12 threads and 16 GB or
    /// more (a few minutes a Generate), else LaMa. The browser: MI-GAN.
    pub fn recommended(p: &DeviceProfile) -> ExpandModel {
        let pick = |order: &[ExpandModel]| order.iter().copied().find(|m| m.fits(p)).unwrap_or(ExpandModel::MiGan);
        match p.class {
            DeviceClass::Browser => ExpandModel::MiGan,
            DeviceClass::Phone => pick(&[ExpandModel::Sd15, ExpandModel::Lama]),
            DeviceClass::Computer if p.gpu && p.has_memory(32 * GB, false) => pick(&[ExpandModel::Sdxl, ExpandModel::Sd15, ExpandModel::Lama]),
            DeviceClass::Computer if p.gpu => pick(&[ExpandModel::Sd15, ExpandModel::Lama]),
            DeviceClass::Computer if p.cores >= 12 && p.has_memory(16 * GB, false) => pick(&[ExpandModel::Sd15, ExpandModel::Lama]),
            DeviceClass::Computer => pick(&[ExpandModel::Lama]),
        }
    }

    /// Download size (0 for Classic).
    pub fn download_bytes(self) -> u64 {
        match self {
            ExpandModel::MiGan => lightcraft_erase::FILE_SIZE,
            ExpandModel::Lama => lightcraft_erase::lama::FILE_SIZE,
            #[cfg(feature = "enhance")]
            ExpandModel::Sd15 => lightcraft_diffuse::models::SD15.bytes(),
            #[cfg(feature = "enhance")]
            ExpandModel::Kandinsky => lightcraft_diffuse::models::KANDINSKY.bytes(),
            #[cfg(feature = "enhance")]
            ExpandModel::Sdxl => lightcraft_diffuse::models::SDXL.bytes(),
            #[cfg(not(feature = "enhance"))]
            ExpandModel::Sd15 | ExpandModel::Kandinsky | ExpandModel::Sdxl => 0,
            ExpandModel::Classic => 0,
        }
    }

    /// What it is good at, for the pickers.
    pub fn note(self) -> &'static str {
        match self {
            ExpandModel::MiGan => "Fast, on every device",
            ExpandModel::Lama => "Best for wide areas of sky, water or texture",
            ExpandModel::Sd15 => "Draws new detail; slower",
            ExpandModel::Kandinsky => "Draws new detail, guided by the photo; slow",
            ExpandModel::Sdxl => "The most detail; slow",
            ExpandModel::Classic => "No download: texture from the photo",
        }
    }

    /// The licence and credit the pickers show (none for Classic).
    pub fn licence(self) -> (&'static str, &'static str) {
        match self {
            ExpandModel::MiGan => (lightcraft_erase::LICENCE, lightcraft_erase::CREDIT),
            ExpandModel::Lama => (lightcraft_erase::lama::LICENCE, lightcraft_erase::lama::CREDIT),
            #[cfg(feature = "enhance")]
            ExpandModel::Sd15 => (lightcraft_diffuse::models::SD15.licence, lightcraft_diffuse::models::SD15.credit),
            #[cfg(feature = "enhance")]
            ExpandModel::Kandinsky => (lightcraft_diffuse::models::KANDINSKY.licence, lightcraft_diffuse::models::KANDINSKY.credit),
            #[cfg(feature = "enhance")]
            ExpandModel::Sdxl => (lightcraft_diffuse::models::SDXL.licence, lightcraft_diffuse::models::SDXL.credit),
            #[cfg(not(feature = "enhance"))]
            ExpandModel::Sd15 | ExpandModel::Kandinsky | ExpandModel::Sdxl => ("", ""),
            ExpandModel::Classic => ("", ""),
        }
    }

    /// The licence restricts how the model may be used (an OpenRAIL licence).
    pub fn restricted(self) -> bool {
        matches!(self, ExpandModel::Sd15 | ExpandModel::Sdxl)
    }
}

/// One way to paint, as the apps and agents see it (`crop.expandModels`).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpandChoice {
    pub id: &'static str,
    pub label: &'static str,
    /// What it is good at, for the picker.
    pub note: &'static str,
    /// This build and device can run it.
    pub available: bool,
    /// It can run now: on the device and not turned off.
    pub ready: bool,
    /// The user turned its model off in Settings → AI Models.
    pub disabled: bool,
    pub download_bytes: u64,
    /// The id `models.download` takes for it on this device: its own, or a conversion this device's frontend runs
    /// ([`lightcraft_diffuse::coreml::ID`] for Stable Diffusion 1.5).
    pub download_id: &'static str,
    pub licence: &'static str,
    pub credit: &'static str,
    /// Its licence restricts how it may be used (OpenRAIL): the download says so.
    pub restricted: bool,
    /// A diffusion model: draws new detail, takes longer.
    pub diffusion: bool,
    /// What Automatic picks on this device.
    pub recommended: bool,
    /// What the pickers show as chosen (the user's choice, else Automatic's).
    pub chosen: bool,
    /// What Generate uses when no model is named.
    pub default: bool,
}

/// The models and the running job, kept for the session.
#[derive(Default)]
pub struct ExpandState {
    lama: Arc<Mutex<Option<Arc<Lama>>>>,
    task: Mutex<Option<ExpandTask>>,
    /// A canvas another device sent to be painted here ([`Session::start_paint_canvas`]).
    outside: Mutex<Option<OutsideTask>>,
    /// The model the user chose (`None`: Automatic, the best for this device).
    pub preferred: Option<ExpandModel>,
    /// The variation the next Generate paints (`crop.generate`'s `seed`, taken by the job it plans): 0 paints the fill a
    /// crop always got; another number another fill for the same crop (Regenerate).
    pub seed: u64,
}

/// A job on its worker thread.
struct ExpandTask {
    photo: PhotoId,
    model: ExpandModel,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Result<ExpandFill, String>>,
    status: Arc<ExpandStatus>,
    /// Its step joins a paste's ([`Session::joining`]).
    join: bool,
    /// Its row in the activity stack, kept until the result is stored, so a Stop (`activity.cancel`) still reaches a job
    /// that has just finished and keeps its fill out.
    _row: TaskGuard,
}

/// Painting a canvas another device sent, on its worker thread: the answer is a PNG of the painted canvas, stored by
/// nothing here.
struct OutsideTask {
    model: ExpandModel,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Result<Vec<u8>, String>>,
    status: Arc<ExpandStatus>,
    _row: TaskGuard,
}

/// Where painting a canvas another device sent is (`crop.paintCanvasState`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaintState {
    /// Nothing runs and no answer waits.
    Idle,
    Running {
        model: &'static str,
        stage: ExpandStage,
        step: usize,
        steps: usize,
        stopping: bool,
    },
    /// The painted canvas, as a PNG (taken: the next state is `Idle`).
    Done {
        model: &'static str,
        png: Vec<u8>,
    },
    Failed {
        error: String,
    },
}

/// Where a Generate is ([`ExpandStatus`]), for a frontend to say what is happening.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ExpandStage {
    /// The canvas is being made.
    Starting,
    /// The model is being loaded (LaMa, a diffusion model).
    Loading,
    /// The model (or Classic) paints the new area.
    Painting,
    /// The painted area is joined to the photo and stored.
    Finishing,
}

/// What a running Generate is doing, written by its worker.
#[derive(Default)]
pub struct ExpandStatus {
    stage: AtomicU8,
    step: AtomicUsize,
    steps: AtomicUsize,
}

impl ExpandStatus {
    fn set_stage(&self, stage: ExpandStage) {
        self.stage.store(stage as u8, Ordering::Relaxed);
    }

    fn set_step(&self, step: usize, steps: usize) {
        self.steps.store(steps, Ordering::Relaxed);
        self.step.store(step.min(steps), Ordering::Relaxed);
    }

    pub fn stage(&self) -> ExpandStage {
        match self.stage.load(Ordering::Relaxed) {
            1 => ExpandStage::Loading,
            2 => ExpandStage::Painting,
            3 => ExpandStage::Finishing,
            _ => ExpandStage::Starting,
        }
    }

    /// A diffusion model's steps done and in all (`(0, 0)` before its first step, and for a model that has none).
    pub fn step(&self) -> (usize, usize) {
        (self.step.load(Ordering::Relaxed), self.steps.load(Ordering::Relaxed))
    }
}

/// The running Generate, as `crop.expandModels` → `running` says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpandRunning {
    pub photo: u64,
    pub model: &'static str,
    pub stage: ExpandStage,
    /// A diffusion model's denoising steps done, and in all (0 and 0 until it paints, and for a model without steps).
    pub step: usize,
    pub steps: usize,
    /// Stop was asked: it ends at its next step and stores nothing.
    pub stopping: bool,
}

/// What paints, resolved before the work starts (LaMa and the diffusion models load on the
/// worker).
enum Brush {
    Net(Arc<dyn Painter>),
    LamaFile {
        file: std::path::PathBuf,
        slot: Arc<Mutex<Option<Arc<Lama>>>>,
    },
    /// A diffusion model's folder: loaded for the job and dropped after it (gigabytes).
    #[cfg_attr(not(feature = "enhance"), allow(dead_code))]
    Diffusion(std::path::PathBuf),
    Classic,
}

/// Everything a Generate needs, ready to run off the UI thread.
pub struct ExpandJob {
    pub photo: PhotoId,
    pub model: ExpandModel,
    input: ExpandInput,
    brush: Brush,
    /// The variation it paints ([`ExpandState::seed`]).
    seed: u64,
}

/// What a finished Generate did (`crop.generate`'s answer).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpandDone {
    pub photo: u64,
    pub model: &'static str,
    /// Network passes made (0 for Classic).
    pub passes: usize,
    /// The canvas the model painted, in pixels.
    pub width: usize,
    pub height: usize,
    /// Size of the stored fill in the settings (bytes of its encoded picture).
    pub stored_bytes: usize,
}

impl ExpandJob {
    /// Network passes the job makes (one for a model, none for Classic).
    pub fn passes(&self) -> usize {
        match self.brush {
            Brush::Classic => 0,
            _ => 1,
        }
    }

    /// Paint the new area. `cancelled` is asked between passes (and a diffusion model's steps);
    /// `progress` hears the fraction done, and `status` the stage and a diffusion model's step.
    pub fn run(&self, cancelled: &(dyn Fn() -> bool + Sync), progress: &(dyn Fn(f32) + Sync), status: &ExpandStatus) -> Result<ExpandFill, String> {
        let paint = || paint(&self.brush, self.model, self.seed, &self.input.image, &self.input.known, cancelled, progress, status);
        let filled = match &self.brush {
            Brush::Classic => {
                if cancelled() {
                    return Err("cancelled".into());
                }
                status.set_stage(ExpandStage::Painting);
                let f = self.input.classic();
                progress(1.0);
                f
            }
            // a diffusion model's answer has its own detail
            Brush::Diffusion(_) => paint()?,
            // the network's structure, the photo's grain on it
            Brush::Net(_) | Brush::LamaFile { .. } => self.input.with_texture(&paint()?),
        };
        status.set_stage(ExpandStage::Finishing);
        progress(1.0);
        self.input.finish(&filled, self.model.id()).ok_or_else(|| "Generative Expand made no fill".to_string())
    }
}

/// The canvas `image` painted by `brush` where `known` isn't set: the model's own answer, before the photo's grain a
/// network's answer gets ([`ExpandInput::with_texture`]). Classic paints no canvas of its own.
#[allow(clippy::too_many_arguments)] // (one painting's inputs and its three monitors)
fn paint(
    brush: &Brush,
    model: ExpandModel,
    seed: u64,
    image: &lightcraft_raster::Rgb32f,
    known: &[bool],
    cancelled: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(f32) + Sync),
    status: &ExpandStatus,
) -> Result<lightcraft_raster::Rgb32f, String> {
    // (the network's pass is most of a model's time on a phone, the texture after it on a computer)
    let net_progress = |f: f32| progress(0.6 * f);
    let step = |i: usize, n: usize| status.set_step(i, n);
    let mon = Monitor { cancelled, progress: &net_progress, step: &step };
    let outpaint = |p: &dyn Painter, mon: &Monitor<'_>| {
        status.set_stage(ExpandStage::Painting);
        lightcraft_erase::expand::outpaint(p, image, known, mon).map_err(|e| e.to_string())
    };
    match brush {
        Brush::Classic => Err("Classic paints no canvas of its own".into()),
        Brush::Net(p) => outpaint(&**p, &mon),
        Brush::LamaFile { file, slot } => {
            status.set_stage(ExpandStage::Loading);
            let lama = load_lama(file, slot)?;
            outpaint(&*lama, &mon)
        }
        // loading a diffusion model is the first fifth
        Brush::Diffusion(dir) => {
            status.set_stage(ExpandStage::Loading);
            let load = |f: f32| progress(0.2 * f);
            let painter = load_diffusion_seeded(model, dir, &Monitor { cancelled, progress: &load, step: &|_, _| {} }, false, seed)?;
            let paint = |f: f32| progress(0.2 + 0.8 * f);
            outpaint(&*painter, &Monitor { cancelled, progress: &paint, step: &step })
        }
    }
}

/// Diffusion model `model` from its folder `dir` (on the GPU when there is one), asked to paint what AI Remove needs
/// (`removal`: the background behind an object, no new object) instead of what Generative Expand needs (more of the scene).
pub(crate) fn load_diffusion_for(model: ExpandModel, dir: &std::path::Path, mon: &Monitor<'_>, removal: bool) -> Result<Box<dyn Painter>, String> {
    load_diffusion_seeded(model, dir, mon, removal, 0)
}

/// A recipe's noise seed varied by a Generate's `seed` (0 keeps it).
#[cfg_attr(not(feature = "enhance"), allow(dead_code))]
fn varied(base: u64, seed: u64) -> u64 {
    base ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// [`load_diffusion_for`] with its starting noise varied by `seed` ([`ExpandState::seed`]).
#[cfg(feature = "enhance")]
fn load_diffusion_seeded(model: ExpandModel, dir: &std::path::Path, mon: &Monitor<'_>, removal: bool, seed: u64) -> Result<Box<dyn Painter>, String> {
    use lightcraft_diffuse::{Target, kandinsky, sd};
    let recipe = |kind| {
        let mut r = if removal { sd::Recipe::for_removal(kind, true) } else { sd::Recipe::for_kind(kind, true) };
        r.seed = varied(r.seed, seed);
        r
    };
    // the frontend's Core ML copy: its networks are the frontend's, which holds almost no memory of the app's
    if model == ExpandModel::Sd15 && lightcraft_diffuse::coreml::is_host_dir(dir) {
        let r = recipe(sd::Kind::Sd15);
        return lightcraft_diffuse::coreml::HostStableDiffusion::load(dir, r)
            .map(|m| Box::new(m) as Box<dyn Painter>)
            .map_err(|e| e.into_erase(model.label()).to_string());
    }
    // (on a phone iOS ends an app that goes over its limit: ask what is left now, after giving back what the allocator keeps)
    crate::memory::release();
    if let Some(e) = room_error(model, lightcraft_sysmem::available_memory()) {
        return Err(e);
    }
    let target = Target::best();
    let gpu = target.gpu();
    let recipe = |kind| {
        let mut r = if removal { sd::Recipe::for_removal(kind, gpu) } else { sd::Recipe::for_kind(kind, gpu) };
        r.seed = varied(r.seed, seed);
        r
    };
    let r: Result<Box<dyn Painter>, lightcraft_diffuse::Error> = match model {
        ExpandModel::Sd15 => {
            sd::StableDiffusion::load(sd::Kind::Sd15, dir, target, recipe(sd::Kind::Sd15), mon).map(|m| Box::new(m) as Box<dyn Painter>)
        }
        ExpandModel::Sdxl => {
            sd::StableDiffusion::load(sd::Kind::Sdxl, dir, target, recipe(sd::Kind::Sdxl), mon).map(|m| Box::new(m) as Box<dyn Painter>)
        }
        ExpandModel::Kandinsky => {
            let mut r = kandinsky::Recipe::new(gpu);
            r.seed = varied(r.seed, seed);
            kandinsky::Kandinsky::load(dir, target, r, mon).map(|m| Box::new(m) as Box<dyn Painter>)
        }
        _ => return Err(format!("{} isn't a diffusion model", model.label())),
    };
    r.map_err(|e| e.into_erase(model.label()).to_string())
}

/// What [`load_diffusion_for`] says of the folder `dir` (for a test of which painter it went to).
#[cfg(all(test, feature = "enhance"))]
pub(crate) fn load_diffusion_for_test(model: ExpandModel, dir: &std::path::Path) -> String {
    load_diffusion_for(model, dir, &Monitor::NONE, false).err().unwrap_or_default()
}

#[cfg(not(feature = "enhance"))]
fn load_diffusion_seeded(
    model: ExpandModel,
    _dir: &std::path::Path,
    _mon: &Monitor<'_>,
    _removal: bool,
    _seed: u64,
) -> Result<Box<dyn Painter>, String> {
    Err(format!("{} isn't available in this build", model.label()))
}

/// What a diffusion model needs free at the moment it loads on a device that limits the app (a phone or tablet): its
/// weights held on the GPU plus the peak of a pass. Stable Diffusion 1.5 (fp16, 512 pixels), measured on an iPhone 17 Pro
/// (card #616): 4.6 GB of GPU memory and still growing when iOS ended the app at its 6.6 GB limit (about 6 GB of it free
/// at launch), so 7 GB. `None`: the model only runs on computers.
#[cfg_attr(not(feature = "enhance"), allow(dead_code))] // (a build without the engine's own models loads none)
fn room_needed(model: ExpandModel) -> Option<u64> {
    match model {
        ExpandModel::Sd15 => Some(7 * GB),
        _ => None,
    }
}

/// Why `model` can't load now, when the system says only `available` bytes are left before it ends the app (`None`: no
/// such limit, as on a computer).
#[cfg_attr(not(feature = "enhance"), allow(dead_code))]
pub(crate) fn room_error(model: ExpandModel, available: Option<usize>) -> Option<String> {
    let (need, left) = (room_needed(model)?, available? as u64);
    (left < need).then(|| {
        format!(
            "Not enough memory is free right now for {} ({:.1} GB free, about {:.1} GB needed). Close other photos or apps and try again, or choose LaMa or MI-GAN.",
            model.label(),
            left as f64 / GB as f64,
            need as f64 / GB as f64
        )
    })
}

/// LaMa from `file`, loaded once into `slot`.
fn load_lama(file: &std::path::Path, slot: &Mutex<Option<Arc<Lama>>>) -> Result<Arc<Lama>, String> {
    let mut g = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(l) = g.as_ref() {
        return Ok(l.clone());
    }
    let missing = || lama_missing();
    let bytes = std::fs::read(file).map_err(|_| missing())?;
    if !lightcraft_erase::lama::verify(&bytes) {
        return Err(format!("{} is damaged or not the expected file: delete it in Settings → AI Models and download it again", file.display()));
    }
    let l = Arc::new(Lama::load(&bytes).map_err(|e| e.to_string())?);
    *g = Some(l.clone());
    Ok(l)
}

fn lama_missing() -> String {
    format!(
        "{NOT_INSTALLED} (LaMa). Download it (about 208 MB, Apache-2.0 licence) when LightCraft offers it, or with `models.download {{\"id\": \"{}\", \"acknowledged\": true}}`.",
        lightcraft_erase::lama::ID
    )
}

/// Longest canvas side a model paints on this device.
fn canvas_side(model: ExpandModel) -> usize {
    match model {
        // one pass on the page's thread
        _ if WEB => lightcraft_erase::SIDE,
        _ => lightcraft_pipeline::expand::MAX_CANVAS,
    }
}

impl Session {
    /// Set this device's profile (a host that knows better than detection, or a test).
    pub fn set_device(&mut self, p: DeviceProfile) {
        self.device = p;
        self.vision.unfit = crate::vision::search_unfit(&self.device);
    }

    /// On a phone: what the system lets the app allocate (`os_proc_available_memory` at launch),
    /// the memory the profile counts (which Generative Expand models run here, and whether the search model does).
    pub fn set_app_memory(&mut self, bytes: Option<usize>) {
        if self.device.class == DeviceClass::Phone {
            self.device.memory_bytes = bytes.map(|b| b as u64);
            self.vision.unfit = crate::vision::search_unfit(&self.device);
        }
    }

    /// Whether `model` runs on this device. Stable Diffusion 1.5 also runs on a phone with a neural accelerator for it
    /// (its frontend runs it from 6-bit weights, about 50 MB of the app's footprint) that may use 2 GB, where the engine's
    /// own copy wants 4 GB.
    pub fn expand_available(&self, model: ExpandModel) -> bool {
        model.fits(&self.device)
            || (model == ExpandModel::Sd15
                && self.sd15_host_offered()
                && self.device.class == DeviceClass::Phone
                && self.device.has_memory(2 * GB, false))
    }

    /// Whether a frontend runs Stable Diffusion 1.5 here (Core ML) and says where to download it.
    pub fn sd15_host_offered(&self) -> bool {
        cfg!(feature = "enhance") && lightcraft_vision::host::available() && self.enhancer.host_models.contains_key(SD15_HOST_ID)
    }

    /// The folder of the frontend's Stable Diffusion 1.5 when it runs models, it is downloaded and it is on.
    pub(crate) fn sd15_host_dir(&self) -> Option<std::path::PathBuf> {
        self.enhancer.host_dir(SD15_HOST_ID)
    }

    /// What downloading `model` here costs: Stable Diffusion 1.5's conversion where a frontend runs it, else its own files.
    pub fn expand_download_bytes(&self, model: ExpandModel) -> u64 {
        #[cfg(feature = "enhance")]
        if model == ExpandModel::Sd15 && self.sd15_host_offered() {
            return lightcraft_enhance::models::SD15_COREML.bytes();
        }
        model.download_bytes()
    }

    /// The id `models.download` takes for `model` here.
    pub fn expand_download_id(&self, model: ExpandModel) -> &'static str {
        if model == ExpandModel::Sd15 && self.sd15_host_offered() { SD15_HOST_ID } else { model.id() }
    }

    /// Whether LaMa's file is in place and the user hasn't turned it off.
    pub(crate) fn lama_ready(&self) -> bool {
        self.expand_available(ExpandModel::Lama)
            && !self.enhancer.disabled.contains(lightcraft_erase::lama::ID)
            && (self.expand.lama.lock().unwrap_or_else(PoisonError::into_inner).is_some()
                || self.lama_file().is_some_and(|f| std::fs::metadata(f).is_ok_and(|m| m.len() == lightcraft_erase::lama::FILE_SIZE)))
    }

    /// LaMa, loaded once (from the models folder the first time).
    pub(crate) fn lama(&self) -> Result<Arc<Lama>, String> {
        if self.enhancer.disabled.contains(lightcraft_erase::lama::ID) {
            return Err("LaMa is turned off: turn its model on in Settings → AI Models.".into());
        }
        load_lama(&self.lama_file().ok_or_else(lama_missing)?, &self.expand.lama)
    }

    /// Drop LaMa when no job holds it and its file is there to load again. Whether it was loaded.
    pub(crate) fn unload_lama(&self) -> bool {
        let mut slot = self.expand.lama.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().is_some_and(|l| Arc::strong_count(l) == 1) && self.lama_file().is_some_and(|f| f.exists()) {
            *slot = None;
            return true;
        }
        false
    }

    fn lama_file(&self) -> Option<std::path::PathBuf> {
        self.enhancer.model_dir(lightcraft_erase::lama::ID).map(|d| d.join(lightcraft_erase::lama::FILE))
    }

    /// Whether `model` can paint now.
    pub fn expand_ready(&self, model: ExpandModel) -> bool {
        match model {
            ExpandModel::Classic => true,
            ExpandModel::MiGan => self.expand_available(model) && self.eraser_ready(),
            ExpandModel::Lama => self.lama_ready(),
            ExpandModel::Sd15 if self.sd15_host_dir().is_some() => self.expand_available(model),
            // (the engine's own copy only where it fits: a phone that is offered the frontend's copy may still hold the
            // engine's files from an older version, and loading them there gets the app ended)
            m => m.fits(&self.device) && !self.enhancer.disabled.contains(m.id()) && self.enhancer.installed(m.id()),
        }
    }

    /// What Automatic picks on this device (it may still need its download): on a phone whose frontend runs Stable
    /// Diffusion 1.5, that.
    pub fn recommended_expand_model(&self) -> ExpandModel {
        let pick = ExpandModel::recommended(&self.device);
        // (from 4 GB, as the engine's copy was before card #616; the frontend's holds little of the app's memory)
        let host = self.device.class == DeviceClass::Phone && self.device.has_memory(4 * GB, false) && self.expand_available(ExpandModel::Sd15);
        if host { ExpandModel::Sd15 } else { pick }
    }

    /// What the pickers show as chosen: the user's choice when this device runs it, else
    /// Automatic's.
    pub fn chosen_expand_model(&self) -> ExpandModel {
        self.expand.preferred.filter(|m| self.expand_available(*m)).unwrap_or_else(|| self.recommended_expand_model())
    }

    /// Choose what Generate paints with (`None`: Automatic). Refused for a model this device
    /// doesn't run.
    pub fn set_expand_preference(&mut self, model: Option<ExpandModel>) -> Result<(), String> {
        if let Some(m) = model.filter(|m| !self.expand_available(*m)) {
            return Err(format!("{} doesn't run on this device ({})", m.label(), self.device.describe()));
        }
        self.expand.preferred = model;
        Ok(())
    }

    /// What Generate uses when no model is named: the chosen model when it is here, else the most
    /// capable one that is (as Automatic orders them), else Classic.
    pub fn default_expand_model(&self) -> ExpandModel {
        let chosen = self.chosen_expand_model();
        if self.expand_ready(chosen) {
            return chosen;
        }
        [ExpandModel::Sdxl, ExpandModel::Kandinsky, ExpandModel::Sd15, ExpandModel::Lama, ExpandModel::MiGan]
            .into_iter()
            .filter(|m| self.expand_available(*m))
            .find(|m| self.expand_ready(*m))
            .unwrap_or(ExpandModel::Classic)
    }

    /// The ways to paint on this device, for the picker and agents.
    pub fn expand_choices(&self) -> Vec<ExpandChoice> {
        let (default, recommended, chosen) = (self.default_expand_model(), self.recommended_expand_model(), self.chosen_expand_model());
        ExpandModel::ALL
            .into_iter()
            .map(|m| {
                let (licence, credit) = m.licence();
                ExpandChoice {
                    id: m.id(),
                    label: m.label(),
                    note: m.note(),
                    available: self.expand_available(m),
                    ready: self.expand_ready(m),
                    disabled: m != ExpandModel::Classic && self.enhancer.disabled.contains(m.id()),
                    download_bytes: self.expand_download_bytes(m),
                    download_id: self.expand_download_id(m),
                    licence,
                    credit,
                    restricted: m.restricted(),
                    diffusion: m.diffusion(),
                    recommended: m == recommended,
                    chosen: m == chosen,
                    default: m == default,
                }
            })
            .collect()
    }

    fn diffusion_missing(&self, model: ExpandModel) -> String {
        format!(
            "{NOT_INSTALLED} ({}). Download it (about {:.1} GB, {} licence) when LightCraft offers it, or with `models.download {{\"id\": \"{}\", \"acknowledged\": true}}`.",
            model.label(),
            self.expand_download_bytes(model) as f64 / 1e9,
            model.licence().0,
            self.expand_download_id(model)
        )
    }

    /// Plan Generate for photo `id` with `model` (the default if `None`): check the model, render
    /// the canvas the model will see.
    pub fn expand_job(&mut self, id: PhotoId, model: Option<ExpandModel>) -> Result<ExpandJob, String> {
        let model = model.unwrap_or_else(|| self.default_expand_model());
        if !self.expand_available(model) {
            return Err(format!(
                "{} isn't available on this device ({}); use {} or Classic",
                model.label(),
                self.device.describe(),
                ExpandModel::MiGan.label()
            ));
        }
        let d = self.develop_of(id).ok_or("no such photo")?;
        if !d.crop.expand {
            return Err("Turn on Expand in the crop tool first, then drag the crop past the photo's edges".into());
        }
        let brush = self.expand_brush(model)?;
        let mut input = self.expand_canvas_input(id, canvas_side(model))?;
        let seed = std::mem::take(&mut self.expand.seed);
        input.seed = seed;
        Ok(ExpandJob { photo: id, model, input, brush, seed })
    }

    /// What paints with `model` here, or why it can't.
    fn expand_brush(&self, model: ExpandModel) -> Result<Brush, String> {
        Ok(match model {
            ExpandModel::Classic => Brush::Classic,
            ExpandModel::MiGan => Brush::Net(self.fast_painter().map_err(|e| e.replace("AI Remove", "Generative Expand"))?),
            ExpandModel::Lama => {
                if self.enhancer.disabled.contains(lightcraft_erase::lama::ID) {
                    return Err("LaMa is turned off: turn it on in Settings → AI Models.".into());
                }
                let loaded = self.expand.lama.lock().unwrap_or_else(PoisonError::into_inner).clone();
                match loaded {
                    Some(l) => Brush::Net(l),
                    None if self.lama_ready() => Brush::LamaFile { file: self.lama_file().ok_or_else(lama_missing)?, slot: self.expand.lama.clone() },
                    None => return Err(lama_missing()),
                }
            }
            // the frontend's copy of Stable Diffusion 1.5 (the neural accelerator, almost no memory) first
            ExpandModel::Sd15 if self.sd15_host_dir().is_some() => {
                Brush::Diffusion(self.sd15_host_dir().ok_or("Stable Diffusion 1.5 isn't downloaded")?)
            }
            // only the frontend's copy runs here (a phone): the engine's, even when its files are here, would be ended
            m if !m.fits(&self.device) => return Err(self.diffusion_missing(m)),
            m => {
                if self.enhancer.disabled.contains(m.id()) {
                    return Err(format!("{} is turned off: turn it on in Settings → AI Models.", m.label()));
                }
                match self.enhancer.model_dir(m.id()) {
                    Some(dir) if self.enhancer.installed(m.id()) => Brush::Diffusion(dir),
                    _ => return Err(self.diffusion_missing(m)),
                }
            }
        })
    }

    /// The canvas photo `id` shows for Generative Expand at up to `side` pixels a side: what every
    /// painter is given.
    fn expand_canvas_input(&mut self, id: PhotoId, side: usize) -> Result<ExpandInput, String> {
        let d = self.develop_of(id).ok_or("no such photo")?;
        if !d.crop.expand {
            return Err("Turn on Expand in the crop tool first, then drag the crop past the photo's edges".into());
        }
        // (the photo in its plain light, with its Denoise: the fill is stored in it and a render puts the Camera Matching
        // look on it where it goes in, as on the photo's source)
        let (mut src, mut info) = self.plain_source_now(id, &d, SourceLevel::Preview)?;
        let nothing = "The crop shows nothing past the photo: drag its edges outward (or pick a wider aspect) first";
        let mut input = lightcraft_pipeline::expand::expand_input(&src, &info, &d, side).ok_or(nothing)?;
        // the preview has fewer pixels than the canvas wants: read the original (where it fits in this device's memory: else
        // the preview's pixels make the canvas, a little softer)
        let full = self.catalog.photo(id).map_or(0, |p| p.width.max(p.height) as usize);
        if input.native < side as f64 && full > src.width().max(src.height()) && self.original_fits(id) {
            (src, info) = self.plain_source_now(id, &d, SourceLevel::Full)?;
            input = lightcraft_pipeline::expand::expand_input(&src, &info, &d, side).ok_or(nothing)?;
        }
        Ok(input)
    }

    /// The canvas for a painter outside the engine (`crop.expandCanvas`), as a picture of at most
    /// `max_side` pixels a side (the photo where it is, the Classic fill over the new area). `mask`: the alpha channel
    /// says which pixels are the photo (255) and which the model paints (0), for a device that paints it with a model
    /// of the engine's ([`Session::start_paint_canvas`]).
    pub fn expand_canvas(&mut self, id: PhotoId, max_side: usize, mask: bool) -> Result<ExternalCanvas, String> {
        let input = self.expand_canvas_input(id, max_side.clamp(64, lightcraft_pipeline::expand::MAX_CANVAS))?;
        let d = self.develop_of(id).ok_or("no such photo")?;
        let (width, height) = input.size();
        let guard = self.activity.start("expand", "Generative Expand", Cancel::No);
        guard.set_photo(id.0);
        let canvas = input.placeholder();
        drop(guard);
        let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        let rgba = lightcraft_raster::Rgba8::from_fn(width, height, |x, y| {
            let p = canvas.get(x, y);
            let known = input.known.get(y * width + x).copied().unwrap_or(true);
            [byte(p[0]), byte(p[1]), byte(p[2]), if mask && !known { 0 } else { 255 }]
        });
        let png = lightcraft_codecs::encode_png(&lightcraft_codecs::EncodeImage::rgba8(&rgba), &lightcraft_codecs::EncodeMeta::default())
            .map_err(|e| format!("couldn't make the picture: {e}"))?;
        Ok(ExternalCanvas { key: expand_key(id, &d), width, height, png })
    }

    /// Store the picture a painter outside the engine made of the canvas (`bytes`: PNG, JPEG, HEIC…;
    /// `key` from [`Session::expand_canvas`]; `model` one of [`EXTERNAL_MODELS`]) as photo `id`'s
    /// fill: one undo step, "Generative Expand". Refused when the crop changed meanwhile or the
    /// picture isn't the canvas's shape.
    pub fn apply_expand_picture(&mut self, id: PhotoId, bytes: &[u8], key: u64, model: &str) -> Result<ExpandDone, String> {
        // a model of the engine's that painted the canvas on another device (`crop.paintCanvas` there)
        let engine = ExpandModel::from_id(model).filter(|m| *m != ExpandModel::Classic);
        if !EXTERNAL_MODELS.contains(&model) && engine.is_none() {
            return Err(format!("unknown painter `{model}` (expected {} or a Generative Expand model)", EXTERNAL_MODELS.join(", ")));
        }
        let d = self.develop_of(id).ok_or("no such photo")?;
        if expand_key(id, &d) != key {
            return Err("The crop changed while the picture was being made: Generate again".into());
        }
        let options = lightcraft_codecs::DecodeOptions { max_size: Some((2048, 2048)), ..Default::default() };
        let decoded = lightcraft_codecs::decode(bytes, options).map_err(|e| format!("The picture couldn't be read: {e}"))?.to_srgb8();
        let (aw, ah) = (decoded.width, decoded.height);
        let answer = lightcraft_raster::Rgb32f::from_fn(aw, ah, |x, y| {
            let p = decoded.get(x, y);
            [p[0], p[1], p[2]].map(|v| f32::from(v) / 255.0)
        });
        let input = self.expand_canvas_input(id, lightcraft_pipeline::expand::MAX_CANVAS)?;
        let (width, height) = input.size();
        let guard = self.activity.start("expand", "Generative Expand", Cancel::No);
        guard.set_photo(id.0);
        guard.detail(model);
        let filled = match engine {
            Some(m) => input.from_painted(&answer, m.diffusion()),
            None => input.from_picture(&answer),
        }
        .ok_or_else(|| format!("The picture ({aw} x {ah}) doesn't have the shape of the area ({width} x {height}); Generate again"))?;
        let fill = input.finish(&filled, model).ok_or("Generative Expand made no fill")?;
        drop(guard);
        let stored_bytes = fill.fill.data.len();
        self.finish_expand(id, fill)?;
        Ok(ExpandDone {
            photo: id.0,
            model: engine.map(ExpandModel::id).or_else(|| EXTERNAL_MODELS.iter().copied().find(|m| *m == model)).unwrap_or(EXTERNAL_MODELS[0]),
            passes: 0,
            width,
            height,
            stored_bytes,
        })
    }

    /// [`Session::apply_expand_picture`] with the picture in file `path` (at most 64 MB).
    pub fn apply_expand_picture_file(&mut self, id: PhotoId, path: &std::path::Path, key: u64, model: &str) -> Result<ExpandDone, String> {
        let len = std::fs::metadata(path).map_err(|e| format!("The picture couldn't be read: {e}"))?.len();
        if len > MAX_PICTURE_BYTES {
            return Err("The picture is too large".into());
        }
        let bytes = std::fs::read(path).map_err(|e| format!("The picture couldn't be read: {e}"))?;
        self.apply_expand_picture(id, &bytes, key, model)
    }

    /// Store a finished fill on photo `id`: one undo step. Refused when Expand was turned off
    /// meanwhile. An interaction open on the photo (a slider or a pinch held) gets the fill as a step
    /// of its own under it: stored into what the interaction began from as well as into what it shows,
    /// so its cancel (a frontend's when another tool opens) keeps the fill and its end commits only
    /// its own edit. (Stored as any edit during an interaction is, into what it shows, a cancel took it
    /// away.) When the interaction itself turned Expand on, its cancel turns it off and the fill goes.
    pub fn finish_expand(&mut self, id: PhotoId, fill: ExpandFill) -> Result<(), String> {
        let mut d = (*self.develop_of(id).ok_or("the photo is gone")?).clone();
        if !d.crop.expand {
            return Err("Expand was turned off while the new area was painted".into());
        }
        d.expand_fill = Some(fill.clone());
        let Some(mut i) = self.interaction.take_if(|i| i.photo == id && i.original.crop.expand) else {
            return self.set_develop(id, d, "Generative Expand").map_err(|e| e.to_string());
        };
        let mut began = (*i.original).clone();
        began.expand_fill = Some(fill);
        // back to where the interaction began (the step's undo goes there), the fill there as a step, then what it showed
        let stored = self
            .apply_silent(Op::SetDevelop { id, settings: i.original.clone(), label: i.label.clone(), edited: None })
            .and_then(|()| self.set_develop(id, began, "Generative Expand"));
        if stored.is_ok() {
            i.original = self.develop_of(id).unwrap_or(i.original);
        }
        let shown = self.apply_silent(Op::SetDevelop { id, settings: Arc::new(d), label: i.label.clone(), edited: None });
        self.interaction = Some(i);
        stored.and(shown).map_err(|e| e.to_string())
    }

    /// Generate for photo `id` here and now (scripts, agents, the browser), as one undo step.
    pub fn expand_now(&mut self, id: PhotoId, model: Option<ExpandModel>) -> Result<ExpandDone, String> {
        let job = self.expand_job(id, model)?;
        let passes = job.passes();
        let (width, height) = job.input.size();
        let guard = self.activity.start("expand", "Generative Expand", Cancel::No);
        guard.set_photo(id.0);
        guard.set_unit(Unit::Percent);
        guard.detail(job.model.label());
        let h = guard.handle();
        let fill = job.run(&|| false, &|f| h.progress((f * 100.0).round() as u64, 100), &ExpandStatus::default())?;
        drop(guard);
        let stored_bytes = fill.fill.data.len();
        self.finish_expand(id, fill)?;
        Ok(ExpandDone { photo: id.0, model: job.model.id(), passes, width, height, stored_bytes })
    }

    /// Start Generate for photo `id` on a worker thread, with a row in the activity stack (✕
    /// cancels). The result is stored by [`Session::poll_expand`], and [`Session::expand_state`]
    /// says what it is doing meanwhile. In the browser it runs inline.
    ///
    /// `join`: a Generate a paste left to be made again (`develop.paste` → `ai`), whose step joins the paste's.
    pub fn start_expand(&mut self, id: PhotoId, model: Option<ExpandModel>, join: bool) -> Result<(), String> {
        if self.expand_running().is_some() {
            return Err("Generative Expand is already running".into());
        }
        let job = self.expand_job(id, model)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let guard = self.activity.start("expand", "Generative Expand", Cancel::Flag(cancel.clone()));
        guard.set_photo(id.0);
        guard.set_unit(Unit::Percent);
        guard.detail(job.model.label());
        let (tx, rx) = channel();
        let (photo, model) = (job.photo, job.model);
        let flag = cancel.clone();
        let status = Arc::new(ExpandStatus::default());
        let said = status.clone();
        let h = guard.handle();
        let work = move || {
            let run = || job.run(&|| flag.load(Ordering::Relaxed), &|f| h.progress((f * 100.0).round() as u64, 100), &said);
            // a panicking job reports an error (stored by `poll_expand`, which ends the row) instead of leaving it up forever
            let r =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_else(|_| Err("Generative Expand failed unexpectedly".into()));
            let _ = tx.send(r);
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::Builder::new().name("generative-expand".into()).spawn(work).map_err(|e| e.to_string())?;
        #[cfg(target_arch = "wasm32")]
        work();
        *self.expand.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(ExpandTask { photo, model, cancel, rx, status, join, _row: guard });
        Ok(())
    }

    /// What the running Generate is doing (its stage, a diffusion model's step, whether Stop was asked), if one runs.
    pub fn expand_state(&self) -> Option<ExpandRunning> {
        self.expand.task.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|t| {
            let (step, steps) = t.status.step();
            ExpandRunning { photo: t.photo.0, model: t.model.id(), stage: t.status.stage(), step, steps, stopping: t.cancel.load(Ordering::Relaxed) }
        })
    }

    /// The photo and model of the running Generate, if one runs.
    pub fn expand_running(&self) -> Option<(PhotoId, ExpandModel)> {
        self.expand.task.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|t| (t.photo, t.model))
    }

    /// Paint a canvas another device sent (a phone that leaves a model too big for it to this computer): `png` as
    /// [`Session::expand_canvas`] makes it with `mask` (at most [`lightcraft_pipeline::expand::MAX_CANVAS`] a side; alpha
    /// 0 where the model paints), with `model` as Generate here would (`seed` as `crop.generate`'s). Runs off the UI
    /// thread with a row in the activity stack; [`Session::paint_canvas_state`] says how it goes and hands over the
    /// answer. Nothing of this session's photos is read or changed.
    pub fn start_paint_canvas(&mut self, model: ExpandModel, png: &[u8], seed: u64) -> Result<(), String> {
        if self.expand.outside.lock().unwrap_or_else(PoisonError::into_inner).is_some() {
            return Err("This computer is already painting a canvas for another device".into());
        }
        if self.expand_running().is_some() {
            return Err("Generative Expand is already running on this computer".into());
        }
        if model == ExpandModel::Classic {
            return Err("Classic runs on every device: paint it there".into());
        }
        if !self.expand_available(model) {
            return Err(format!("{} isn't available on this computer ({})", model.label(), self.device.describe()));
        }
        let (image, known) = canvas_from_png(png)?;
        let brush = self.expand_brush(model)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let guard = self.activity.start("expand", "Generative Expand", Cancel::Flag(cancel.clone()));
        guard.set_unit(Unit::Percent);
        guard.detail(model.label());
        let (tx, rx) = channel();
        let flag = cancel.clone();
        let status = Arc::new(ExpandStatus::default());
        let said = status.clone();
        let h = guard.handle();
        let work = move || {
            let run = || {
                let progress = |f: f32| h.progress((f * 100.0).round() as u64, 100);
                let painted = paint(&brush, model, seed, &image, &known, &|| flag.load(Ordering::Relaxed), &progress, &said)?;
                said.set_stage(ExpandStage::Finishing);
                canvas_png(&painted)
            };
            let r =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_else(|_| Err("Generative Expand failed unexpectedly".into()));
            let _ = tx.send(r);
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::Builder::new().name("generative-expand-canvas".into()).spawn(work).map_err(|e| e.to_string())?;
        #[cfg(target_arch = "wasm32")]
        work();
        *self.expand.outside.lock().unwrap_or_else(PoisonError::into_inner) = Some(OutsideTask { model, cancel, rx, status, _row: guard });
        Ok(())
    }

    /// How painting a canvas for another device goes ([`Session::start_paint_canvas`]); `cancel` stops it first (it
    /// ends at its next step). A finished answer is handed over once.
    pub fn paint_canvas_state(&mut self, cancel: bool) -> PaintState {
        let mut slot = self.expand.outside.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(t) = slot.as_ref() else { return PaintState::Idle };
        if cancel {
            t.cancel.store(true, Ordering::Relaxed);
        }
        let r = match t.rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => {
                let (step, steps) = t.status.step();
                return PaintState::Running { model: t.model.id(), stage: t.status.stage(), step, steps, stopping: t.cancel.load(Ordering::Relaxed) };
            }
            Err(TryRecvError::Disconnected) => Err("Generative Expand stopped unexpectedly".into()),
        };
        let Some(t) = slot.take() else { return PaintState::Idle };
        match r {
            _ if t.cancel.load(Ordering::Relaxed) => PaintState::Failed { error: "cancelled".into() },
            Ok(png) => PaintState::Done { model: t.model.id(), png },
            Err(error) => PaintState::Failed { error },
        }
    }

    /// Stop the running Generate. Whether one was running.
    pub fn cancel_expand(&self) -> bool {
        match self.expand.task.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            Some(t) => {
                t.cancel.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// Store the running Generate's result once it is done (call every frame). `None` while it
    /// runs or when none does; `Some(Ok(model))` when the fill was stored, `Some(Err(..))` when it
    /// failed or was cancelled (the message then starts with "cancelled"). A job stopped after it
    /// had finished (its result not stored yet) stores nothing either: Stop never leaves a fill.
    pub fn poll_expand(&mut self) -> Option<Result<ExpandModel, String>> {
        let done = {
            let mut slot = self.expand.task.lock().unwrap_or_else(PoisonError::into_inner);
            let t = slot.as_ref()?;
            let r = match t.rx.try_recv() {
                Ok(r) => r,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => Err("Generative Expand stopped unexpectedly".into()),
            };
            let t = slot.take()?;
            let r = if t.cancel.load(Ordering::Relaxed) { Err("cancelled".to_string()) } else { r };
            (t.photo, t.model, t.join, r)
        };
        let (photo, model, join, r) = done;
        let store = |s: &mut Self, fill| match join {
            true => s.joining(|s| s.finish_expand(photo, fill).map_err(crate::EngineError::Other)).map_err(|e| e.to_string()),
            false => s.finish_expand(photo, fill),
        };
        Some(r.and_then(|fill| store(self, fill)).map(|()| model))
    }
}
