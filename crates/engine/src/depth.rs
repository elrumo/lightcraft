//! **Lens Blur's depth**: how far each part of a photo is. A photo that carries depth of its own
//! (a portrait HEIC or JPEG, a DNG with a depth map) uses it; it is read with the photo
//! (`files.rs`) and rides on the source's mattes, never stored. Any other photo (iPhone ProRAW
//! included: it stores mattes but no depth) gets an estimate from Depth Anything 3
//! (`lightcraft-depth`), stored in its settings ([`lightcraft_develop::LensBlur::depth`]), so
//! renders and exports never run the model.
//!
//! The model is optional (Small 105 MB, Base 412 MB, Apache-2.0) and never part of LightCraft; the
//! user picks the size ([`Session::set_depth_size`], Small by default). The desktop and phone apps
//! download it like the other models, after the user agreed (`models.download {"id":
//! "depth-anything-3-small", "acknowledged": true}`, Settings → AI Models), into
//! `<models>/depth-anything-3-small/` (the graph and its weights); the browser build fetches them
//! itself and hands the bytes over ([`Session::install_depth_model`]). Either way the files must be
//! exactly the pinned ones.

use std::sync::{Arc, Mutex, PoisonError};

use lightcraft_catalog::PhotoId;
use lightcraft_depth::Estimator;
use lightcraft_develop::{DepthMap, NormalMap};
use lightcraft_raster::Rgb32f;
use lightcraft_raster::resample::{Filter, resize};

use crate::Session;
use crate::media::SourceLevel;

pub use lightcraft_depth::{CREDIT, DATA_FILE, GPU_FILE, GPU_FILE_SIZE, GPU_ID, GRAPH_FILE, LICENCE, Pinned, Size};

/// The start of the error when the model isn't here: the apps offer the download on it.
pub const NOT_INSTALLED: &str = "The depth model (Depth Anything 3) is not downloaded";
/// The start of the error when the surface model isn't here (Relight's Estimate Surface): the apps offer its download on it.
pub const SURFACE_NOT_INSTALLED: &str = "The surface model (MoGe-2) is not downloaded";
/// Long side of the normals stored with the settings ([`lightcraft_develop::NormalMap`]): fine enough for a face's
/// shape, about 100 KB.
pub const SURFACE_STORED_LONG: usize = 384;

/// Long edge of the picture handed to the model (it works on ~690 × 518 itself).
const INPUT_EDGE: usize = 1036;

/// The loaded model, kept for the session once loaded.
#[derive(Default)]
pub struct DepthModel {
    loaded: Mutex<Option<Arc<Estimator>>>,
    /// Which weights estimate: `auto` (Depth Anything 3 when it is downloaded, else the GPU's V2; the default, also when empty), `cpu` or `gpu`.
    choice: Mutex<String>,
    /// Which size of Depth Anything 3 estimates (Small when unset).
    size: Mutex<Size>,
    /// Relight's surface model (MoGe-2), kept for the session once loaded.
    surface: Mutex<Option<Arc<lightcraft_depth::surface::Surface>>>,
}

/// Where a photo's depth comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepthSource {
    /// The file's own depth map.
    Photo,
    /// The model's estimate, stored in the settings.
    Estimated,
}

impl DepthSource {
    pub fn name(self) -> &'static str {
        match self {
            DepthSource::Photo => "photo",
            DepthSource::Estimated => "estimated",
        }
    }
}

/// `src` (scene-linear Rec. 2020) as the model wants it: display-encoded sRGB, exposed so its
/// median sits at mid-grey, highlights rolled off, at most [`INPUT_EDGE`] pixels long.
fn model_input(src: &Rgb32f) -> Rgb32f {
    model_input_at(src, INPUT_EDGE, true)
}

/// [`model_input`] at most `edge` pixels long (Colorize's model takes 512). `expose`: the exposure to mid-grey and the
/// highlight roll-off, which a scene-linear raw needs; without it the picture is only encoded, as a developed photo (a
/// JPEG, a scan) should reach a model trained on such pictures: Colorize's colours are closer to a photo's own that way
/// (CIEDE2000 10.8 against 10.0 over 126 photos made grey, `docs/colorize.md`).
pub(crate) fn model_input_at(src: &Rgb32f, edge: usize, expose: bool) -> Rgb32f {
    let (w, h) = (src.width.max(1), src.height.max(1));
    let k = (edge.max(1) as f64 / w.max(h) as f64).min(1.0);
    let small = resize(src, ((w as f64 * k).round() as usize).max(1), ((h as f64 * k).round() as usize).max(1), Filter::Box);
    let lum = |c: &[f32; 3]| 0.2627 * c[0] + 0.6780 * c[1] + 0.0593 * c[2];
    let gain = if expose {
        let mut l: Vec<f32> = small.data.iter().map(lum).filter(|v| v.is_finite()).collect();
        l.sort_by(f32::total_cmp);
        let median = l.get(l.len() / 2).copied().unwrap_or(0.18).max(1e-4);
        (0.18 / median).clamp(0.05, 64.0)
    } else {
        1.0
    };
    let m = lightcraft_color::REC2020.to_space(&lightcraft_color::SRGB).to_f32();
    let mut out = small;
    for p in out.data.iter_mut() {
        let c = p.map(|v| if v.is_finite() { v.max(0.0) * gain } else { 0.0 });
        *p = std::array::from_fn(|r| {
            let x = (m[r][0] * c[0] + m[r][1] * c[1] + m[r][2] * c[2]).max(0.0);
            // (an extended Reinhard roll-off, white at 4)
            let x = if expose { x * (1.0 + x / 16.0) / (1.0 + x) } else { x };
            lightcraft_color::transfer::linear_to_srgb(x.min(1.0))
        });
    }
    out
}

impl Session {
    /// The chosen size's graph and weights in the models folder (desktop and phone apps).
    fn depth_files(&self, size: Size) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        let dir = self.enhancer.model_dir(size.id())?;
        Some((dir.join(GRAPH_FILE), dir.join(DATA_FILE)))
    }

    /// The GPU weights' file (a model of its own, in a folder of its own).
    fn depth_gpu_file(&self) -> Option<std::path::PathBuf> {
        self.enhancer.model_dir(GPU_ID).map(|d| d.join(GPU_FILE))
    }

    /// This device has a GPU the depth model can run on (its weights are offered as a model).
    pub fn depth_gpu_available(&self) -> bool {
        cfg!(feature = "vision") && cfg!(any(target_os = "macos", target_os = "ios"))
    }

    /// Which size of Depth Anything 3 estimates.
    pub fn depth_size(&self) -> Size {
        *self.depth_model.size.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Choose the size that estimates: the loaded model is let go, so the next estimate loads the chosen one.
    pub fn set_depth_size(&self, name: &str) -> Result<(), String> {
        let size = Size::from_name(name).ok_or_else(|| format!("`{name}` is not a size: small, base or large"))?;
        *self.depth_model.size.lock().unwrap_or_else(PoisonError::into_inner) = size;
        *self.depth_model.loaded.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Ok(())
    }

    /// Both files of `size` are in the models folder (by size: the SHA-256 is checked when it loads); Large's Core ML
    /// model, for Large.
    fn depth_size_installed(&self, size: Size) -> bool {
        let len = |f: &std::path::Path, want: u64| std::fs::metadata(f).is_ok_and(|m| m.len() == want);
        match (size.graph(), size.data()) {
            (Some(graph), Some(data)) => self.depth_files(size).is_some_and(|(g, d)| len(&g, graph.size) && len(&d, data.size)),
            _ => self.enhancer.host_dir(size.id()).is_some(),
        }
    }

    fn depth_cpu_installed(&self) -> bool {
        self.depth_size_installed(self.depth_size())
    }

    fn depth_gpu_installed(&self) -> bool {
        self.depth_gpu_file().is_some_and(|f| std::fs::metadata(f).is_ok_and(|m| m.len() == GPU_FILE_SIZE))
    }

    /// The folder of Depth Anything 3 in the frontend's format, when a frontend runs models and it is downloaded and on:
    /// Mono Large's when Large is the size (it exists only there), else Small's when the choice is automatic, which
    /// estimates for a fraction of the energy ([`lightcraft_depth::HOST_ID`]).
    fn depth_host_dir(&self) -> Option<std::path::PathBuf> {
        if self.depth_size() == Size::Large {
            return self.enhancer.host_dir(lightcraft_depth::LARGE_HOST_ID);
        }
        (self.depth_backend() == "auto").then(|| self.enhancer.host_dir(lightcraft_depth::HOST_ID)).flatten()
    }

    /// Whether depth can be estimated now: the model is loaded, or a file of it is in place, and the
    /// user hasn't turned it off.
    pub fn depth_model_ready(&self) -> bool {
        self.depth_host_dir().is_some()
            || (self.depth_size() != Size::Large
                && !self.enhancer.disabled.contains(self.depth_size().id())
                && (self.depth_model.loaded.lock().unwrap_or_else(PoisonError::into_inner).is_some()
                    || self.depth_cpu_installed()
                    || (self.depth_gpu_available() && self.depth_gpu_installed())))
    }

    /// Which weights estimate: `auto`, `cpu` or `gpu`.
    pub fn depth_backend(&self) -> String {
        let c = self.depth_model.choice.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if c.is_empty() { "auto".to_string() } else { c }
    }

    /// Choose the weights that estimate: the loaded model is let go, so the next estimate loads the chosen one.
    pub fn set_depth_backend(&self, choice: &str) -> Result<(), String> {
        if !matches!(choice, "auto" | "cpu" | "gpu") {
            return Err(format!("`{choice}` is not a choice: auto, cpu or gpu"));
        }
        *self.depth_model.choice.lock().unwrap_or_else(PoisonError::into_inner) = choice.to_string();
        *self.depth_model.loaded.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Ok(())
    }

    /// The choice, what is installed and what runs now (`cpu`, `gpu`, or null before the model loads).
    pub fn depth_backend_status(&self) -> serde_json::Value {
        let using = self.depth_model.loaded.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|e| e.backend());
        serde_json::json!({
            "choice": self.depth_backend(),
            "using": using,
            "size": self.depth_size().name(),
            "sizesInstalled": Size::ALL.iter().filter(|s| self.depth_size_installed(**s)).map(|s| s.name()).collect::<Vec<_>>(),
            "cpuInstalled": self.depth_cpu_installed(),
            "gpuInstalled": self.depth_gpu_installed(),
            "gpuAvailable": self.depth_gpu_available(),
            "hostInstalled": self.depth_host_dir().is_some(),
        })
    }

    /// Use the model in `graph` and `data` (the browser build's copy): they must be exactly the files of one
    /// of the sizes, which then becomes the chosen one.
    pub fn install_depth_model(&self, graph: &[u8], data: Vec<u8>) -> Result<(), String> {
        let Some(size) = Size::ONNX.into_iter().find(|s| s.verify(graph, &data)) else {
            return Err("the depth model files are damaged or not the expected ones: download them again".into());
        };
        let e = Estimator::load(graph, data).map_err(|e| e.to_string())?;
        *self.depth_model.size.lock().unwrap_or_else(PoisonError::into_inner) = size;
        *self.depth_model.loaded.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(e));
        Ok(())
    }

    /// The model, loaded once (from the models folder the first time).
    fn depth_model(&self) -> Result<Arc<Estimator>, String> {
        let size = self.depth_size();
        let host = self.depth_host_dir();
        let mut slot = self.depth_model.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        // (the frontend's model, when it is here: before the engine's, and in place of one loaded before it came)
        if let Some(dir) = host {
            if let Some(e) = slot.as_ref().filter(|e| e.backend() == "host") {
                return Ok(e.clone());
            }
            let e = Arc::new(Estimator::host(dir, size == Size::Large));
            *slot = Some(e.clone());
            return Ok(e);
        }
        if self.enhancer.disabled.contains(size.id()) {
            return Err("Depth estimation is turned off: turn its model on in Settings → AI Models.".into());
        }
        if let Some(e) = slot.as_ref().filter(|e| e.backend() != "host") {
            return Ok(e.clone());
        }
        let missing = || {
            let mb = match (size.graph(), size.data()) {
                (Some(g), Some(d)) => format!("about {} MB, ", (g.size + d.size) / 1_000_000),
                _ => String::new(),
            };
            format!(
                "{NOT_INSTALLED}. Download {} ({mb}Apache-2.0 licence) when LightCraft offers it, or with `models.download {{\"id\": \"{}\", \"acknowledged\": true}}`.",
                size.label(),
                size.id()
            )
        };
        // (Large runs only in a frontend's runtime, which isn't here)
        if size == Size::Large {
            return Err(missing());
        }
        // the V2 GPU weights, when chosen (or when automatic and Depth Anything 3 isn't here: they stay as they were)
        #[cfg(feature = "vision")]
        {
            let choice = self.depth_backend();
            let gpu = self.depth_gpu_file().filter(|f| (choice == "gpu" || (choice == "auto" && !self.depth_cpu_installed())) && f.is_file());
            match gpu {
                Some(file) => {
                    let loaded = std::fs::read(&file).map_err(|e| e.to_string()).and_then(|bytes| {
                        if lightcraft_depth::verify_gpu(&bytes) {
                            Estimator::load_gpu(&file).map_err(|e| e.to_string())
                        } else {
                            Err(format!(
                                "{} is damaged or not the expected file: delete the GPU model in Settings → AI Models and download it again",
                                file.display()
                            ))
                        }
                    });
                    match loaded {
                        Ok(Some(e)) => {
                            let e = Arc::new(e);
                            *slot = Some(e.clone());
                            return Ok(e);
                        }
                        Ok(None) if choice == "gpu" => {
                            return Err("This device has no GPU to run the depth model on: choose Automatic or CPU in Settings → AI Models.".into());
                        }
                        Err(e) if choice == "gpu" => return Err(e),
                        // (automatic: the CPU model goes on)
                        _ => {}
                    }
                }
                None if choice == "gpu" => {
                    return Err("The depth model's GPU weights are not downloaded: download them in Settings → AI Models.".into());
                }
                None => {}
            }
        }
        let (graph_file, data_file) = self.depth_files(size).ok_or_else(missing)?;
        let graph = std::fs::read(&graph_file).map_err(|_| missing())?;
        let data = std::fs::read(&data_file).map_err(|_| missing())?;
        if !size.verify(&graph, &data) {
            return Err(format!(
                "{} or {} is damaged or not the expected file: delete {} in Settings → AI Models and download it again",
                graph_file.display(),
                data_file.display(),
                size.label()
            ));
        }
        let e = Arc::new(Estimator::load(&graph, data).map_err(|e| e.to_string())?);
        *slot = Some(e.clone());
        Ok(e)
    }

    /// The surface model's file in the models folder.
    fn surface_file(&self) -> Option<std::path::PathBuf> {
        self.enhancer.model_dir(lightcraft_depth::surface::ID).map(|d| d.join(lightcraft_depth::surface::FILE.name))
    }

    /// Whether Relight's surface can be estimated now: the model is loaded or its file is in place (by size: the
    /// SHA-256 is checked when it loads), and the user hasn't turned it off.
    pub fn surface_model_ready(&self) -> bool {
        !self.enhancer.disabled.contains(lightcraft_depth::surface::ID)
            && (self.depth_model.surface.lock().unwrap_or_else(PoisonError::into_inner).is_some()
                || self.surface_file().is_some_and(|f| std::fs::metadata(f).is_ok_and(|m| m.len() == lightcraft_depth::surface::FILE.size)))
    }

    /// The surface model, loaded once (from the models folder the first time).
    fn surface_model(&self) -> Result<Arc<lightcraft_depth::surface::Surface>, String> {
        use lightcraft_depth::surface;
        if self.enhancer.disabled.contains(surface::ID) {
            return Err("Surface estimation is turned off: turn its model on in Settings → AI Models.".into());
        }
        let mut slot = self.depth_model.surface.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(m) = slot.as_ref() {
            return Ok(m.clone());
        }
        let missing = || {
            format!(
                "{SURFACE_NOT_INSTALLED}. Download {} (about {} MB, {} licence) when LightCraft offers it, or with `models.download {{\"id\": \"{}\", \"acknowledged\": true}}`.",
                surface::LABEL,
                surface::FILE.size / 1_000_000,
                surface::LICENCE,
                surface::ID
            )
        };
        let file = self.surface_file().ok_or_else(missing)?;
        let bytes = std::fs::read(&file).map_err(|_| missing())?;
        if !surface::FILE.matches(&bytes) {
            return Err(format!(
                "{} is damaged or not the expected file: delete {} in Settings → AI Models and download it again",
                file.display(),
                surface::LABEL
            ));
        }
        let m = Arc::new(surface::Surface::load(&bytes).map_err(|e| e.to_string())?);
        *slot = Some(m.clone());
        Ok(m)
    }

    /// Estimate which way each part of photo `id` faces with the surface model: normals over the whole uncropped
    /// photo, as stored in [`lightcraft_develop::Relight::normals`].
    pub fn estimate_surface(&mut self, id: PhotoId) -> Result<NormalMap, String> {
        let model = self.surface_model()?;
        let row = self.activity.start("depth", "Estimating the surface…", crate::activity::Cancel::No);
        row.set_photo(id.0);
        let src = self.source_now(id, SourceLevel::Preview)?;
        let n = model.estimate(&model_input(&src)).map_err(|e| e.to_string())?;
        let k = (SURFACE_STORED_LONG as f64 / n.width.max(n.height).max(1) as f64).min(1.0);
        let (w, h) = (((n.width as f64 * k).round() as usize).max(1), ((n.height as f64 * k).round() as usize).max(1));
        let n = lightcraft_depth::surface::shrunk(&n, w, h);
        NormalMap::from_normals(n.width, n.height, &n.data).ok_or_else(|| "the surface model gave no usable answer".to_string())
    }

    /// Whether photo `id`'s file carries depth of its own (read with its source).
    pub fn photo_has_depth(&mut self, id: PhotoId) -> bool {
        if self.source_now(id, SourceLevel::Preview).is_err() {
            return false;
        }
        self.source_info(id).mattes.as_deref().and_then(lightcraft_pipeline::masks::Mattes::depth).is_some()
    }

    /// Where the depth photo `id` renders with comes from: a stored estimate, else the file's own.
    pub fn depth_source(&mut self, id: PhotoId) -> Option<DepthSource> {
        if self.develop_of(id).is_some_and(|d| d.lens_blur.depth.is_some()) {
            return Some(DepthSource::Estimated);
        }
        self.photo_has_depth(id).then_some(DepthSource::Photo)
    }

    /// Estimate photo `id`'s depth with the model: nearness over the whole uncropped photo, as
    /// stored in [`lightcraft_develop::LensBlur::depth`].
    pub fn estimate_depth(&mut self, id: PhotoId) -> Result<DepthMap, String> {
        let model = self.depth_model()?;
        // (a second or more: it shows in the activity stack while it runs)
        let row = self.activity.start("depth", "Estimating depth…", crate::activity::Cancel::No);
        row.set_photo(id.0);
        let src = self.source_now(id, SourceLevel::Preview)?;
        let mut d = model.estimate(&model_input(&src)).map_err(|e| e.to_string())?;
        lightcraft_pipeline::lensblur::normalize_estimate(&mut d);
        DepthMap::from_nearness(d.width, d.height, &d.data).ok_or_else(|| "the depth model gave no usable answer".to_string())
    }

    /// Estimate the depth of a picture that is no photo of the library (`bytes`: a PNG or JPEG, such as a frame of a
    /// clip a native frontend reads itself) with the model Lens Blur uses: nearness over the whole picture, stored as
    /// [`estimate_depth`](Self::estimate_depth) stores a photo's. No row in the activity stack: the caller's own work
    /// (a clip's analysis, many frames) shows there.
    pub fn estimate_picture_depth(&mut self, bytes: &[u8]) -> Result<DepthMap, String> {
        let model = self.depth_model()?;
        let (src, _) = crate::files::load_bytes(bytes, INPUT_EDGE)?;
        let mut d = model.estimate(&model_input(&src)).map_err(|e| e.to_string())?;
        lightcraft_pipeline::lensblur::normalize_estimate(&mut d);
        DepthMap::from_nearness(d.width, d.height, &d.data).ok_or_else(|| "the depth model gave no usable answer".to_string())
    }

    /// The focal distance (0–100) on photo `id`'s subject, with `depth` (an estimate about to be
    /// stored) or the depth it renders with.
    pub fn subject_focus(&mut self, id: PhotoId, depth: Option<&DepthMap>) -> Option<f64> {
        let _ = self.source_now(id, SourceLevel::Preview);
        let info = self.source_info(id);
        let plane = match depth.or(self.develop_of(id).and_then(|d| d.lens_blur.depth.clone()).as_ref()) {
            Some(d) => Arc::new(lightcraft_raster::Plane { width: d.w as usize, height: d.h as usize, data: d.nearness()? }),
            None => info.mattes.as_deref().and_then(lightcraft_pipeline::masks::Mattes::depth)?.clone(),
        };
        Some(lightcraft_pipeline::lensblur::subject_focus(&plane, info.mattes.as_deref()))
    }

    /// Photo `id` with settings `d` seen as the depths a Depth Range mask reads (0 near, 1 far), at most 512 pixels long:
    /// the whole photo (`crop` false: the frame masks are drawn on) or as framed. `None` without depth.
    pub fn depth_view(
        &mut self,
        id: PhotoId,
        d: &lightcraft_develop::DevelopSettings,
        crop: bool,
    ) -> Option<lightcraft_pipeline::lensblur::DepthView> {
        let src = self.source_now(id, SourceLevel::Preview).ok()?;
        let info = self.source_info(id);
        lightcraft_pipeline::lensblur::depth_view(&src, &info, d, crop, 512)
    }

    /// The focal distance (0–100) at normalized image point `p` (the coordinates of masks and
    /// spots) of photo `id` with settings `d`.
    pub fn focus_at(&mut self, id: PhotoId, d: &lightcraft_develop::DevelopSettings, p: lightcraft_geom::Point) -> Option<f64> {
        let src = self.source_now(id, SourceLevel::Preview).ok()?;
        let info = self.source_info(id);
        let n = lightcraft_pipeline::lensblur::nearness_at(&src, &info, d, p)?;
        Some((100.0 * (1.0 - f64::from(n))).clamp(0.0, 100.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_weights_that_estimate_depth_are_a_choice() {
        let s = Session::new();
        assert_eq!(s.depth_backend(), "auto");
        assert!(s.set_depth_backend("tpu").is_err());
        s.set_depth_backend("gpu").unwrap();
        let st = s.depth_backend_status();
        assert_eq!(
            (st["choice"].as_str(), st["using"].is_null(), st["cpuInstalled"].as_bool(), st["gpuInstalled"].as_bool()),
            (Some("gpu"), true, Some(false), Some(false)),
            "{st}"
        );
        assert_eq!(st["size"], "small", "Small is the default");
        // asking for the GPU without its weights says so, rather than quietly using the CPU
        let e = s.depth_model().err().unwrap_or_default();
        assert!(!e.is_empty(), "no model is installed");
        s.set_depth_backend("auto").unwrap();
        assert_eq!(s.depth_backend(), "auto");
    }

    #[test]
    fn the_size_of_depth_anything_is_a_choice() {
        let s = Session::new();
        assert_eq!(s.depth_size(), Size::Small);
        assert!(s.set_depth_size("giant").is_err());
        s.set_depth_size("base").unwrap();
        assert_eq!(s.depth_backend_status()["size"], "base");
        // a size that isn't downloaded says which one to get
        let e = s.depth_model().err().unwrap_or_default();
        assert!(e.contains(NOT_INSTALLED) && e.contains("depth-anything-3-base"), "{e}");
        // Large too: its Core ML model, the one thing that runs it
        s.set_depth_size("large").unwrap();
        assert_eq!(s.depth_backend_status()["size"], "large");
        let e = s.depth_model().err().unwrap_or_default();
        assert!(e.contains(NOT_INSTALLED) && e.contains(lightcraft_depth::LARGE_HOST_ID), "{e}");
        assert!(!s.depth_model_ready());
        assert!(s.install_depth_model(b"not", b"the model".to_vec()).is_err());
    }

    #[test]
    fn a_pictures_depth_needs_a_picture_and_the_model() {
        let mut s = Session::new();
        let q = |s: &mut Session, p: serde_json::Value| s.execute("depth.estimatePicture", &p).map_err(|e| e.to_string());
        let e = q(&mut s, serde_json::json!({})).unwrap_err();
        assert!(e.contains("`png`"), "{e}");
        let e = q(&mut s, serde_json::json!({"png": "not base64!"})).unwrap_err();
        assert!(e.contains("base64"), "{e}");
        // a real picture, but no model here: says which one to download
        let px = [90u8, 120, 200].repeat(8 * 6);
        let img = lightcraft_codecs::EncodeImage::new(8, 6, 3, lightcraft_codecs::Samples::U8(&px));
        let png = lightcraft_codecs::encode_png(&img, &lightcraft_codecs::EncodeMeta::default()).unwrap();
        use base64::Engine as _;
        let e = q(&mut s, serde_json::json!({"png": base64::engine::general_purpose::STANDARD.encode(&png)})).unwrap_err();
        assert!(e.contains(NOT_INSTALLED), "{e}");
    }

    #[test]
    fn the_model_input_is_display_encoded_and_bounded() {
        let src = Rgb32f::from_fn(3000, 2000, |x, _| [x as f32 / 3000.0 * 4.0, 0.1, f32::NAN]);
        let i = model_input(&src);
        assert_eq!(i.width.max(i.height), INPUT_EDGE);
        assert!(i.data.iter().flatten().all(|v| (0.0..=1.0).contains(v)), "0..1, NaN gone");
        // brighter stays brighter
        assert!(i.data[i.width - 1][0] > i.data[0][0]);
        // a developed photo is only encoded (Colorize): a dark grey stays dark, where the exposed input lifts it to mid-grey
        let dark = Rgb32f::from_fn(64, 48, |_, _| [0.02; 3]);
        let (plain, exposed) = (model_input_at(&dark, 32, false), model_input_at(&dark, 32, true));
        assert_eq!((plain.width, plain.height), (32, 24));
        assert!((plain.data[0][1] - lightcraft_color::transfer::linear_to_srgb(0.02)).abs() < 1e-3, "{:?}", plain.data[0]);
        assert!(exposed.data[0][1] > 0.4, "{:?}", exposed.data[0]);
    }
}
