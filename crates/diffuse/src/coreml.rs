//! Stable Diffusion 1.5 Inpainting run by a native frontend (Core ML on Apple's systems), `crate::sd`'s twin for
//! devices that limit an app's memory: the frontend runs the four networks (text encoder, VAE encoder, UNet, VAE
//! decoder) on the neural accelerator from 6-bit palettized weights (about 0.95 GB of files against 2.1 GB, and about 50 MB
//! of the app's footprint against the GPU's 3.8 GB and candle's ~2 GB of Metal buffers), and this crate keeps everything
//! else as [`crate::sd::StableDiffusion`] does: the tokens, the DPM-Solver++ steps, the guidance, the seam. The networks
//! are fixed in shape (a 512 × 512 canvas, a batch of two: the negative text and the prompt), so the canvas is the
//! default square frame, as MI-GAN's is. The conversion is `mBencheb/ai-offline-photo-tools-sd15-inpaint-coreml`'s
//! (CreativeML OpenRAIL-M, made with Apple's `ml-stable-diffusion` converter from Runway's weights); spike of 2026-11-27:
//! its UNet within 1 to 5 % of candle's fp32 answer, its VAE a 31 dB round trip equal to the GPU's within 50 dB.

use std::path::{Path, PathBuf};

use candle_core::{Device, Tensor};
use lightcraft_erase::Painter;
use lightcraft_erase::expand::Monitor;
use lightcraft_raster::Rgb32f;
use lightcraft_vision::host::{Input, Request, Units, run_watched};

use crate::models::{MERGES, VOCAB};
use crate::noise::gaussian;
use crate::schedule::{Betas, Dpm};
use crate::sd::Recipe;
use crate::tokenizer::{LENGTH, Pad, Tokenizer};
use crate::{Error, Result};

/// The model's id among the downloads (its folder under `models/`): the frontend's conversion of
/// [`crate::models::SD15`], whose label it shares.
pub const ID: &str = "sd15-inpaint-coreml";
/// The canvas side the networks are fixed to.
pub const SIDE: usize = 512;
/// The latents' side (the canvas's, over 8).
const LAT: usize = SIDE / 8;
/// SD 1.5's VAE scale.
const SCALE: f32 = 0.18215;
/// The text embedding's width.
const WIDTH: usize = 768;

/// Whether `dir` is the folder of this model (its name is [`ID`]).
pub fn is_host_dir(dir: &Path) -> bool {
    dir.file_name().is_some_and(|n| n == ID)
}

/// Stable Diffusion 1.5 Inpainting, run by the frontend from the files in `dir`.
pub struct HostStableDiffusion {
    dir: PathBuf,
    tokenizer: Tokenizer,
    recipe: Recipe,
}

impl HostStableDiffusion {
    /// The tokenizer's files are read here; the networks are the frontend's, which loads them when first asked.
    pub fn load(dir: &Path, recipe: Recipe) -> Result<HostStableDiffusion> {
        let file = |n: &str| {
            let p = dir.join(n);
            if p.is_file() { Ok(p) } else { Err(Error::Model(format!("{} isn't downloaded ({n} is missing)", crate::models::SD15.label))) }
        };
        let tokenizer = Tokenizer::load(&file(VOCAB)?, &file(MERGES)?, Pad::Eos)?;
        Ok(HostStableDiffusion { dir: dir.to_path_buf(), tokenizer, recipe })
    }

    /// One network's answer: `output` (its name and length) of `component` (the frontend's package of it) on `inputs`,
    /// let go of as soon as `mon` says stop (the first call of each network loads it, minutes the first time on a phone).
    fn call(&self, component: &str, inputs: &[Input<'_>], (output, len): (&str, usize), mon: &Monitor<'_>) -> Result<Vec<f32>> {
        let req = Request { model: ID, dir: &self.dir, function: Some(component), units: Units::NeuralEngine, inputs, output, output_len: len };
        run_watched(&req, mon.cancelled).map_err(Error::Model)?.ok_or(Error::Cancelled)
    }

    /// The text's embedding as the UNet takes it (`[768, 1, 77]`, channels first), from the text encoder.
    fn text(&self, text: &str, mon: &Monitor<'_>) -> Result<Vec<f32>> {
        let ids: Vec<f32> = self.tokenizer.encode(text).into_iter().map(|i| i as f32).collect();
        let input = Input { name: "input_ids", shape: vec![1, LENGTH], data: &ids };
        let h = self.call("TextEncoder", &[input], ("last_hidden_state", LENGTH * WIDTH), mon)?;
        let mut out = vec![0f32; h.len()];
        for s in 0..LENGTH {
            for c in 0..WIDTH {
                if let (Some(o), Some(v)) = (out.get_mut(c * LENGTH + s), h.get(s * WIDTH + c)) {
                    *o = *v;
                }
            }
        }
        Ok(out)
    }

    fn inpaint(&self, img: &Rgb32f, hole: &[bool], mon: &Monitor<'_>) -> Result<Rgb32f> {
        let n = SIDE * SIDE;
        if img.width != SIDE || img.height != SIDE || img.data.len() != n || hole.len() != n {
            return Err(Error::Image(format!("{} paints a {SIDE} × {SIDE} canvas, not {} × {}", crate::models::SD15.label, img.width, img.height)));
        }
        let stop = || if (mon.cancelled)() { Err(Error::Cancelled) } else { Ok(()) };
        stop()?;
        let r = &self.recipe;
        // [negative, prompt]: the batch of two the UNet is fixed to
        let context = [self.text(r.negative, mon)?, self.text(r.prompt, mon)?].concat();
        (mon.progress)(0.05);
        stop()?;
        // the picture in -1..=1 with the hole grey, as the model was trained, and its latents (the encoder answers a
        // mean and a log-variance: the mean is taken, so the same canvas gives the same answer)
        let mut px = vec![0f32; 3 * n];
        for (i, (p, &k)) in img.data.iter().zip(hole).enumerate() {
            for (c, v) in p.iter().enumerate() {
                if let Some(o) = px.get_mut(c * n + i) {
                    *o = if k { 0.0 } else { v.clamp(0.0, 1.0) * 2.0 - 1.0 };
                }
            }
        }
        let l = LAT * LAT;
        let enc = self.call("VAEEncoder", &[Input { name: "x", shape: vec![1, 3, SIDE, SIDE], data: &px }], ("latent", 8 * l), mon)?;
        let masked: Vec<f32> = enc.iter().take(4 * l).map(|v| v * SCALE).collect();
        // the hole at the latents' size: a latent is new when any of its 8 × 8 pixels is
        let mask: Vec<f32> = (0..l)
            .map(|i| {
                let (x, y) = (i % LAT * 8, i / LAT * 8);
                let any = (0..8).any(|dy| (0..8).any(|dx| hole.get((y + dy) * SIDE + x + dx).copied().unwrap_or(false)));
                if any { 1.0 } else { 0.0 }
            })
            .collect();
        (mon.progress)(0.1);
        let mut sched = Dpm::new(r.steps, 0.00085, 0.012, Betas::ScaledLinear);
        let noise = Tensor::from_vec(gaussian(4 * l, r.seed), (1, 4, LAT, LAT), &Device::Cpu)?;
        let ts = sched.timesteps().to_vec();
        let steps = ts.len().max(1);
        // (not from pure noise: from the photo's edge colours carried over the hole, noised to the first step, as `sd` does)
        let first = crate::seam::first_step(r.strength, steps);
        let mut latents = match ts.get(first) {
            Some(&t) if first > 0 => {
                let start = crate::seam::start_picture(img, hole);
                let px: Vec<f32> = (0..3).flat_map(|c| start.data.iter().map(move |p| p[c].clamp(0.0, 1.0) * 2.0 - 1.0)).collect();
                let enc = self.call("VAEEncoder", &[Input { name: "x", shape: vec![1, 3, SIDE, SIDE], data: &px }], ("latent", 8 * l), mon)?;
                let x0: Vec<f32> = enc.iter().take(4 * l).map(|v| v * SCALE).collect();
                sched.add_noise(&Tensor::from_vec(x0, (1, 4, LAT, LAT), &Device::Cpu)?, &noise, t)?
            }
            _ => noise,
        };
        let guidance = r.guidance as f32;
        for (i, &t) in ts.iter().enumerate().skip(first) {
            stop()?;
            let lat = latents.flatten_all()?.to_vec1::<f32>()?;
            // (the same input for both halves of the batch: guidance differs only in the text)
            let one = [lat.as_slice(), mask.as_slice(), masked.as_slice()].concat();
            let sample = [one.as_slice(), one.as_slice()].concat();
            let stamp = [t as f32; 2];
            let eps = self.call(
                "Unet",
                &[
                    Input { name: "sample", shape: vec![2, 9, LAT, LAT], data: &sample },
                    Input { name: "timestep", shape: vec![2], data: &stamp },
                    Input { name: "encoder_hidden_states", shape: vec![2, WIDTH, 1, LENGTH], data: &context },
                ],
                ("noise_pred", 2 * 4 * l),
                mon,
            )?;
            let (u, c) = eps.split_at(4 * l);
            let guided: Vec<f32> = u.iter().zip(c).map(|(u, c)| u + guidance * (c - u)).collect();
            latents = sched.step(i, &Tensor::from_vec(guided, (1, 4, LAT, LAT), &Device::Cpu)?, &latents)?;
            let (done, todo) = (i + 1 - first, steps - first);
            (mon.progress)(0.1 + 0.8 * done as f32 / todo as f32);
            (mon.step)(done, todo);
        }
        stop()?;
        let z: Vec<f32> = latents.flatten_all()?.to_vec1::<f32>()?.into_iter().map(|v| v / SCALE).collect();
        let v = self.call("VAEDecoder", &[Input { name: "z", shape: vec![1, 4, LAT, LAT], data: &z }], ("image", 3 * n), mon)?;
        let painted = Rgb32f::from_fn(SIDE, SIDE, |x, y| {
            let i = y * SIDE + x;
            [0, 1, 2].map(|c| v.get(c * n + i).copied().map_or(0.5, |u| (u.clamp(-1.0, 1.0) + 1.0) * 0.5))
        });
        (mon.progress)(1.0);
        Ok(crate::seam::match_edges(img, &painted, hole))
    }
}

impl Painter for HostStableDiffusion {
    fn paint(&self, img: &Rgb32f, hole: &[bool]) -> lightcraft_erase::Result<Rgb32f> {
        self.inpaint(img, hole, &Monitor::NONE).map_err(|e| e.into_erase(crate::models::SD15.label))
    }

    fn label(&self) -> &'static str {
        crate::models::SD15.label
    }

    fn paint_watched(&self, img: &Rgb32f, hole: &[bool], mon: &Monitor<'_>) -> lightcraft_erase::Result<Rgb32f> {
        self.inpaint(img, hole, mon).map_err(|e| e.into_erase(crate::models::SD15.label))
    }

    fn detailed(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_is_known_by_its_name() {
        assert!(is_host_dir(Path::new("/models/sd15-inpaint-coreml")));
        assert!(!is_host_dir(Path::new("/models/sd15-inpaint")));
    }

    #[test]
    fn a_missing_tokenizer_is_an_error_not_a_panic() {
        let e = HostStableDiffusion::load(Path::new("/nonexistent/sd15-inpaint-coreml"), Recipe::for_kind(crate::sd::Kind::Sd15, true));
        assert!(e.err().is_some_and(|e| e.to_string().contains("isn't downloaded")));
    }

    /// A frontend's runner that answers a flat picture (the networks' shapes, no weights): every step, every unit and
    /// the stop are checked, and nothing is needed but the tokenizer's files (synthetic here).
    // (one test: the runner is process-wide)
    #[test]
    fn the_steps_run_on_the_frontend_with_its_shapes_and_stop_between_them() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        let dir = std::env::temp_dir().join(format!("lc-sd-coreml-{}/{ID}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(VOCAB), r#"{"<|startoftext|>": 1, "<|endoftext|>": 2, "!": 3}"#).unwrap();
        std::fs::write(dir.join(MERGES), "#version: 0.2\n").unwrap();
        let recipe = Recipe { steps: 4, ..Recipe::for_kind(crate::sd::Kind::Sd15, true) };
        let sd = HostStableDiffusion::load(&dir, recipe).unwrap();
        let seen: Arc<Mutex<Vec<(String, Vec<Vec<usize>>)>>> = Arc::default();
        let unets = Arc::new(AtomicUsize::new(0));
        let (log, count) = (seen.clone(), unets.clone());
        lightcraft_vision::host::set_runner(Some(Arc::new(move |r: &Request<'_>| {
            assert_eq!((r.model, r.units), (ID, Units::NeuralEngine));
            let f = r.function.ok_or("no component")?;
            log.lock().unwrap().push((f.to_string(), r.inputs.iter().map(|i| i.shape.clone()).collect()));
            if f == "Unet" {
                count.fetch_add(1, Ordering::SeqCst);
            }
            // (the VAE decoder's picture is -1..=1: 0 is mid grey)
            Ok(vec![0.0; r.output_len])
        })));
        let img = Rgb32f::filled(SIDE, SIDE, [0.8; 3]);
        let hole: Vec<bool> = (0..SIDE * SIDE).map(|i| i % SIDE >= 300).collect();
        let out = sd.paint(&img, &hole).unwrap();
        assert_eq!(unets.load(Ordering::SeqCst), 4, "one UNet pass a step (the guidance pair is one batch)");
        let calls = seen.lock().unwrap().clone();
        let order: Vec<&str> = calls.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(order, ["TextEncoder", "TextEncoder", "VAEEncoder", "Unet", "Unet", "Unet", "Unet", "VAEDecoder"]);
        let unet = calls.iter().find(|c| c.0 == "Unet").unwrap();
        assert_eq!(unet.1, [vec![2, 9, 64, 64], vec![2], vec![2, 768, 1, 77]]);
        // every pixel is the network's answer (mid grey here; the caller keeps the photo's own), every number a picture's
        assert_eq!(out.get(10, 10), [0.5; 3]);
        assert!(out.data.iter().all(|p| p.iter().all(|v| v.is_finite() && (0.0..=1.0).contains(v))));
        // (the seam is matched to the photo's brighter edge, so the new area has moved toward it)
        assert!(out.get(305, 100)[0] > 0.5, "{:?}", out.get(305, 100));
        // each step is told as it ends, for a frontend's "step 2 of 4"
        let told = Mutex::new(Vec::new());
        let step = |i: usize, n: usize| told.lock().unwrap().push((i, n));
        sd.paint_watched(&img, &hole, &Monitor { cancelled: &|| false, progress: &|_| {}, step: &step }).unwrap();
        assert_eq!(*told.lock().unwrap(), [(1, 4), (2, 4), (3, 4), (4, 4)]);
        // a canvas of another size and a stop are errors, and the frontend failing is too
        assert!(sd.paint(&Rgb32f::filled(64, 64, [0.5; 3]), &vec![true; 64 * 64]).is_err());
        let stopped = || true;
        let progress = |_: f32| {};
        let e = sd.paint_watched(&img, &hole, &Monitor { cancelled: &stopped, progress: &progress, step: &|_, _| {} }).unwrap_err();
        assert!(matches!(e, lightcraft_erase::Error::Cancelled), "{e}");
        // … and a stop while a network runs (or loads, for minutes) is answered before the frontend is done with it
        let (open, gate) = std::sync::mpsc::channel::<()>();
        let (gate, running) = (Mutex::new(gate), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let started = running.clone();
        lightcraft_vision::host::set_runner(Some(Arc::new(move |r: &Request<'_>| {
            started.store(true, Ordering::SeqCst);
            let _ = gate.lock().unwrap().recv();
            Ok(vec![0.0; r.output_len])
        })));
        let e = sd.paint_watched(&img, &hole, &Monitor { cancelled: &|| running.load(Ordering::SeqCst), progress: &progress, step: &|_, _| {} });
        assert!(matches!(e, Err(lightcraft_erase::Error::Cancelled)));
        drop(open);
        let (log, count) = (seen.clone(), unets.clone());
        lightcraft_vision::host::set_runner(Some(Arc::new(move |r: &Request<'_>| {
            let f = r.function.ok_or("no component")?;
            log.lock().unwrap().push((f.to_string(), Vec::new()));
            if f == "Unet" {
                count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(vec![0.0; r.output_len])
        })));
        // Expand's recipe starts 0.9 of the way from noise: the start picture is encoded too, the first step is skipped
        // and the steps told are the ones taken
        let expand = HostStableDiffusion::load(&dir, Recipe { steps: 10, ..Recipe::for_kind(crate::sd::Kind::Sd15, true) }).unwrap();
        seen.lock().unwrap().clear();
        unets.store(0, Ordering::SeqCst);
        told.lock().unwrap().clear();
        expand.paint_watched(&img, &hole, &Monitor { cancelled: &|| false, progress: &|_| {}, step: &step }).unwrap();
        assert_eq!(unets.load(Ordering::SeqCst), 9);
        assert_eq!(seen.lock().unwrap().iter().filter(|c| c.0 == "VAEEncoder").count(), 2, "the canvas and the start picture");
        assert_eq!(told.lock().unwrap().last(), Some(&(9, 9)));
        lightcraft_vision::host::set_runner(Some(Arc::new(|_: &Request<'_>| Err("the model is missing".to_string()))));
        assert!(sd.paint(&img, &hole).unwrap_err().to_string().contains("the model is missing"));
        lightcraft_vision::host::set_runner(None);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
