//! The GPU renderer: the CPU pipeline's stages, evaluated on the device where a kernel exists and
//! on the CPU otherwise (per-stage hybrid). Stage results stay on the device and are cached per
//! view exactly like [`lightcraft_pipeline::StageCache`] (same keys, see [`lightcraft_pipeline::Plan`]).

use std::sync::{Arc, Mutex};

use lightcraft_develop::DevelopSettings;
use lightcraft_geom::Orientation;
use lightcraft_pipeline::finish::{FinishParams, FinishParamsInput, MASK_TERMS, mask_terms};
use lightcraft_pipeline::geometry::{SampleMode, SamplePlan, SourceCut};
use lightcraft_pipeline::local::plane_at;
use lightcraft_pipeline::masks::{self as cpu_masks, AlphaCache, AlphaKeys, BrushDabs, alpha_key};
use lightcraft_pipeline::nrc_joint::JointNoise;
use lightcraft_pipeline::{Plan, RenderRequest, Rendered, SourceInfo, local};
use lightcraft_raster::resample::Filter;
use lightcraft_raster::{Histogram, Plane, Rgb32f, Rgba8, SourcePixels, WeakSource, orient_map};

use crate::ctx::{Buf, FailKind, Gpu, fail, groups1, groups2};
use crate::params::{Present, finish_block};

/// Device-resident stages of one view, kept next to the CPU [`lightcraft_pipeline::StageCache`]
/// (as its extension). Holds the last two output sizes, like the CPU cache.
#[derive(Default)]
pub struct GpuStages {
    entries: Mutex<Vec<Entry>>,
    /// The uploaded source (a view renders one photo at several sizes).
    source: Mutex<Option<(WeakSource, Arc<Buf>)>>,
}

const CAPACITY: usize = 2;

#[derive(Clone)]
struct Entry {
    /// Identifies the source without keeping it alive (a source its owner evicted is freed, and its entries go the next time the cache is looked at).
    src: WeakSource,
    geo: u64,
    sampled: Arc<Buf>,
    lin: Option<(u64, Arc<Buf>)>,
    /// The joint colour NR's noise model of the whole frame, keyed by `Plan::noise_key`.
    colour_noise: Option<(u64, JointNoise)>,
    /// The noise at black the signed spot heal works in (`lightcraft_pipeline::black_noise`), keyed by `Plan::black_key`.
    black_noise: Option<(u64, Option<f32>)>,
    planes: Planes,
    /// Alphas of the last render's masks, as [`lightcraft_pipeline::masks::AlphaCache`] keeps them
    /// on the CPU (same keys).
    masks: AlphaCache<Buf>,
}

/// Spatial planes of one linear image (`key` = its `lin_key`), each tagged with its radius.
#[derive(Clone, Default)]
struct Planes {
    key: u64,
    /// The image's `pre_nr_key`: what it is before noise reduction (see [`Planes::for_other_nr`]).
    pre_nr: u64,
    log_l: Option<Arc<Buf>>,
    base: Option<(local::BaseKey, Arc<Buf>)>,
    clarity: Option<(u32, Arc<Buf>)>,
    texture: Option<(u32, Arc<Buf>)>,
    /// Capture sharpening's blur (process V3).
    sharpen: Option<(u32, Arc<Buf>)>,
    dark: Option<(u64, Arc<Buf>, f32)>,
    chroma: Option<(u32, Arc<Buf>)>,
}

impl Planes {
    /// The planes that still fit an image differing from this one only in noise reduction, close enough for a draft,
    /// as the CPU's (`local::Planes::for_other_nr`): the wide blurs (base, clarity, dehaze, chromaticity). Its `key`
    /// matches no image, so only another draft takes them.
    fn for_other_nr(self) -> Planes {
        Planes { key: 0, log_l: None, texture: None, sharpen: None, ..self }
    }
}

impl GpuStages {
    fn get(&self, src: &SourcePixels, geo: u64) -> Option<Entry> {
        self.lock().iter().find(|e| e.geo == geo && e.src.is(src)).cloned()
    }

    fn put(&self, e: Entry) {
        let mut v = self.lock();
        v.retain(|o| !(o.geo == e.geo && o.src.ptr_eq(&e.src)));
        v.push(e);
        while v.len() > CAPACITY {
            v.remove(0);
        }
    }

    fn source(&self, src: &SourcePixels, upload: impl FnOnce() -> Buf) -> Arc<Buf> {
        let mut g = self.source.lock().unwrap_or_else(|e| e.into_inner());
        match &*g {
            Some((s, b)) if s.is(src) => b.clone(),
            _ => {
                *g = None; // free the previous photo's buffer first
                let b = Arc::new(upload());
                *g = Some((src.downgrade(), b.clone()));
                b
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        g.retain(|e| e.src.strong_count() > 0); // entries of a freed source can never hit
        let mut s = self.source.lock().unwrap_or_else(|e| e.into_inner());
        if s.as_ref().is_some_and(|(w, _)| w.strong_count() == 0) {
            *s = None; // free the dead source's device upload
        }
        drop(s);
        g
    }

    /// Number of cached output sizes.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Device bytes held (each buffer counted once).
    pub fn bytes(&self) -> usize {
        let mut seen: Vec<*const Buf> = Vec::new();
        let mut total = 0;
        let mut add = |b: &Arc<Buf>| {
            let p = Arc::as_ptr(b);
            if !seen.contains(&p) {
                seen.push(p);
                total += b.len * 4;
            }
        };
        for e in self.lock().iter() {
            add(&e.sampled);
            if let Some((_, b)) = &e.lin {
                add(b);
            }
            let p = &e.planes;
            p.log_l.iter().for_each(&mut add);
            p.base.iter().for_each(|(_, b)| add(b));
            p.clarity.iter().for_each(|(_, b)| add(b));
            p.texture.iter().for_each(|(_, b)| add(b));
            p.sharpen.iter().for_each(|(_, b)| add(b));
            p.dark.iter().for_each(|(_, b, _)| add(b));
            p.chroma.iter().for_each(|(_, b)| add(b));
            e.masks.planes().for_each(&mut add);
        }
        if let Some((_, b)) = &*self.source.lock().unwrap_or_else(|e| e.into_inner()) {
            add(b);
        }
        total
    }

    /// Drop everything (e.g. when memory is needed).
    pub fn clear(&self) {
        self.lock().clear();
        *self.source.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A render in progress: the device and the commands recorded so far. Reading a result back
/// submits everything recorded before it.
pub(crate) struct Cx<'a> {
    pub gpu: &'a Gpu,
    enc: Option<wgpu::CommandEncoder>,
    /// Kernel invocations recorded since the last submit.
    pending: u64,
    /// Geometry and resampling workgroups expected, and the counter they update on the device.
    grid_groups: u32,
    completed: Option<Buf>,
    partial_crop: bool,
    /// Buffers shared with other renders that recorded commands read from (the resident grain
    /// tables): kept until those commands are submitted. Declared after `enc`, so an unsubmitted
    /// encoder is dropped before them.
    held: Vec<Arc<Buf>>,
}

/// Kernel invocations recorded before a render submits them (under one full-size pass over a
/// 24 MP export, several passes over a preview): no single submission runs long.
const FLUSH_INVOCATIONS: u64 = 16 << 20;

/// Target pixels per dispatch of the resampling and finish stages.
const BAND_PIXELS: usize = 4 << 20;

impl<'a> Cx<'a> {
    pub fn new(gpu: &'a Gpu) -> Cx<'a> {
        Cx { gpu, enc: Some(gpu.encoder()), pending: 0, grid_groups: 0, completed: None, partial_crop: false, held: Vec::new() }
    }

    /// The finish kernel's `aux` buffer: `aux`, then the crystal grain's tables when it has them
    /// (copied on the GPU from the resident ones, see [`Gpu::grain_tables`]).
    pub fn finish_aux(&mut self, aux: &[f32], crystal: Option<&lightcraft_pipeline::crystal::CrystalGrain>) -> Buf {
        let Some(g) = crystal else { return self.gpu.upload(aux) };
        let tables: usize = g.tile.sats.iter().map(Vec::len).sum();
        let out = self.gpu.buffer(aux.len().saturating_add(tables));
        if !aux.is_empty() && out.raw().size() >= (aux.len() as u64) * 4 {
            self.gpu.queue.write_buffer(out.raw(), 0, bytemuck::cast_slice(aux));
        }
        let enc = self.enc.get_or_insert_with(|| self.gpu.encoder());
        self.held.extend(self.gpu.grain_tables(enc, &g.tile, &out, aux.len()));
        out
    }

    /// Record kernel `name` (see [`Gpu::run`]).
    pub fn run(&mut self, name: &str, p: &[u32], bufs: &[Option<&Buf>], groups: [u32; 3]) {
        // A thin image can fit the buffer limit and still need more groups along
        // one axis than the device supports. A validation error would disable
        // the GPU for every later photo, even those well inside the limits.
        let limit = self.gpu.device.limits().max_compute_workgroups_per_dimension;
        if groups.iter().any(|&n| n > limit) {
            fail(FailKind::Limit, format!("{name} dispatch {groups:?} exceeds the device limit of {limit} groups per axis"));
            return;
        }
        let invocations = groups.iter().map(|g| *g as u64).product::<u64>() * 256;
        if self.pending > 0 && self.pending + invocations > FLUSH_INVOCATIONS {
            self.flush();
        }
        let enc = self.enc.get_or_insert_with(|| self.gpu.encoder());
        let completed = self.completed.as_ref().filter(|_| name == "main");
        self.gpu.run(enc, name, p, bufs, groups, completed);
        // every kernel runs 256 invocations per workgroup
        self.pending += invocations;
        if self.pending >= FLUSH_INVOCATIONS {
            self.flush();
        }
    }

    /// Issue #3037: a single full-resolution resample can exceed the submission budget
    /// before `run` gets a chance to flush. Keep each dispatch short and count its tiles:
    /// the finish pass alone cannot tell missing RGB rows from real black pixels.
    fn grid(&mut self, name: &str, params: &[u32], inputs: [Option<&Buf>; 3], (w, h): (usize, usize)) {
        let completed = self.completed.take().unwrap_or_else(|| self.zeroed(1));
        let [nx, ny, _] = groups2(w, h, [16, 16]);
        self.grid_groups += nx * ny;
        let rows = (BAND_PIXELS as u32 / 256 / nx).max(1);
        let mut p = params.to_vec();
        p.push(0);
        // Fault injection: the tail of the dispatch silently disappears.
        let end = if self.partial_crop && name == "sample_affine" { ny * 2 / 3 } else { ny };
        for y in (0..end).step_by(rows as usize) {
            p[params.len()] = y * 16;
            self.run(name, &p, &[inputs[0], inputs[1], inputs[2], Some(&completed)], [nx, rows.min(end - y), 1]);
        }
        self.completed = Some(completed);
    }

    // White balance has no neighbours. Keep each workgroup on 256 contiguous
    // pixels, including across row boundaries, and count it like a grid tile.
    // `signed`: the negative half of the noise is kept (`Plan::signed_nr`).
    fn white_balance(&mut self, n: usize, balance: Option<local::Balance>, signed: bool, src: &Buf, dst: &Buf) {
        /// Where `wb_k` reads the first pixel of its dispatch.
        const FIRST: usize = 12;
        let completed = self.completed.take().unwrap_or_else(|| self.zeroed(1));
        self.grid_groups += n.div_ceil(256) as u32;
        let mut p = vec![n as u32, balance.is_some() as u32];
        p.extend(balance.map(|b| b.matrix).unwrap_or_default().iter().flatten().map(|v| v.to_bits()));
        // (blown highlights stay white: `local::Balance::apply`)
        p.extend([u32::from(signed), 0, balance.is_some_and(|b| b.keeps_white) as u32]);
        p.extend(local::Balance::BLOWN.map(f32::to_bits));
        for start in (0..n).step_by(BAND_PIXELS) {
            p[FIRST] = start as u32;
            self.run("wb_k", &p, &[Some(src), Some(dst), None, Some(&completed)], groups1(BAND_PIXELS.min(n - start)));
        }
        self.completed = Some(completed);
    }

    /// Submit what is recorded and read back `len` values of `b`.
    pub fn read<T: bytemuck::Pod>(&mut self, b: &Buf, len: usize) -> Vec<T> {
        self.read_at(b, 0, len)
    }

    /// [`Self::read`] from value `offset` of `b` on.
    pub fn read_at<T: bytemuck::Pod>(&mut self, b: &Buf, offset: usize, len: usize) -> Vec<T> {
        self.pending = 0;
        let enc = self.enc.take().unwrap_or_else(|| self.gpu.encoder());
        let out = self.gpu.finish_and_read(enc, b, offset, len);
        self.held.clear();
        out
    }

    /// Submit what is recorded so far without waiting. Renders submit stage by stage and every
    /// [`FLUSH_INVOCATIONS`]: long submissions are what GPU watchdogs reset (Windows TDR, the
    /// i915 hang check; issue #78's iGPU spent seconds on an export recorded as one submission),
    /// and buffers dropped by earlier work become reusable by later work (lower peak memory).
    pub fn flush(&mut self) {
        self.pending = 0;
        if let Some(enc) = self.enc.take() {
            self.gpu.submit([enc.finish()]);
        }
        self.held.clear();
    }

    /// Submit what is recorded and wait for it (profiling only: stage timings).
    pub fn sync(&mut self) {
        self.pending = 0;
        if let Some(enc) = self.enc.take() {
            self.gpu.submit([enc.finish()]);
        }
        self.held.clear();
        let _ = self.gpu.poll(wgpu::PollType::wait_indefinitely());
    }

    /// A zero-filled buffer (the clear is recorded).
    pub fn zeroed(&mut self, len: usize) -> Buf {
        let out = self.gpu.buffer(len);
        let enc = self.enc.get_or_insert_with(|| self.gpu.encoder());
        enc.clear_buffer(out.raw(), 0, None);
        out
    }

    /// A copy of `b` (recorded).
    pub fn copy(&mut self, b: &Buf) -> Buf {
        let out = self.gpu.buffer(b.len);
        let enc = self.enc.get_or_insert_with(|| self.gpu.encoder());
        enc.copy_buffer_to_buffer(b.raw(), 0, out.raw(), 0, (b.len * 4) as u64);
        out
    }

    /// `len` values of `b` from `offset` (both in 32-bit words), as a new buffer (recorded).
    pub fn slice(&mut self, b: &Buf, offset: usize, len: usize) -> Buf {
        let out = self.gpu.buffer(len);
        let enc = self.enc.get_or_insert_with(|| self.gpu.encoder());
        enc.copy_buffer_to_buffer(b.raw(), (offset * 4) as u64, out.raw(), 0, (len * 4) as u64);
        out
    }

    /// Copy all of `src` into `dst` at `offset` (32-bit words; recorded).
    pub fn copy_into(&mut self, src: &Buf, dst: &Buf, offset: usize) {
        let enc = self.enc.get_or_insert_with(|| self.gpu.encoder());
        enc.copy_buffer_to_buffer(src.raw(), 0, dst.raw(), (offset * 4) as u64, (src.len * 4) as u64);
    }

    pub fn read_rgb(&mut self, b: &Buf, w: usize, h: usize) -> Rgb32f {
        Rgb32f { width: w, height: h, data: self.read(b, w * h * 3) }
    }

    pub fn read_plane(&mut self, b: &Buf, w: usize, h: usize) -> Plane {
        Plane { width: w, height: h, data: self.read(b, w * h) }
    }
}

pub(crate) fn rgb_words(img: &Rgb32f) -> &[f32] {
    bytemuck::cast_slice(&img.data)
}

// ---------------------------------------------------------------------------------------------
// Filters (twins of `lightcraft_raster::blur` / `resample` and `lightcraft_pipeline::local`)

/// Rows each `box_v` thread slides its running sum over (at least; longer for large radii, up to
/// the image height, so the priming sum stays a small share of the work).
const CHUNK: usize = 16;

/// Horizontal radius from which the horizontal passes of [`gaussian`] run as vertical passes on the
/// transposed image: two transposes, then O(1) work per pixel per pass instead of `box_h`'s 2r + 1
/// reads per pixel, which at Dehaze's radii runs seconds on an iGPU (long enough for a GPU reset).
/// From `bench_kernels` on 6000 × 4000: at sigma 8 (radii 7–8) the transposed blur takes half the
/// time on an Intel iGPU (Raptor Lake, 222 → 108 ms for one channel) and about the same on an
/// RTX 4060 (one channel 7.9 → 7.1 ms, three 31 → 38 ms); below it `box_h` is as fast.
const TRANSPOSE_FROM: usize = 8;

/// One box pass of radius `r` (clamped edges) over a `w × h` image of `nc` interleaved channels,
/// `src → dst`: horizontal or vertical.
fn box_pass(cx: &mut Cx<'_>, horizontal: bool, src: &Buf, dst: &Buf, (w, h): (usize, usize), nc: usize, r: usize) {
    // Not capped: priming reads at most one pixel per output row (`box_v` primes over the window
    // clamped to the image), so the work per pixel stays bounded at any radius.
    let chunk = (2 * r + 1).max(CHUNK).min(h.max(CHUNK));
    let p = [w as u32, h as u32, nc as u32, r as u32, chunk as u32];
    let (k, groups) = if horizontal { ("box_h", groups2(w, h, [64, 4])) } else { ("box_v", groups2(w, h.div_ceil(chunk), [64, 4])) };
    cx.run(k, &p, &[Some(src), Some(dst)], groups);
}

/// Transpose of a `w × h` image of `nc` interleaved channels, `src → dst` (an `h × w` image).
fn transpose(cx: &mut Cx<'_>, src: &Buf, dst: &Buf, (w, h): (usize, usize), nc: usize) {
    cx.run("transpose", &[w as u32, h as u32, nc as u32], &[Some(src), Some(dst)], groups2(w, h, [16, 16]));
}

/// A step of [`gaussian`]: a box pass over an image of the given dimensions (horizontal or
/// vertical), or a transpose of it.
enum Step {
    Box { horizontal: bool, r: usize, dims: (usize, usize) },
    Transpose((usize, usize)),
}

/// Gaussian blur of a `w × h` image of `nc` interleaved channels: three box passes each way
/// (`lightcraft_raster::blur::gaussian`). Wide horizontal radii run as vertical passes on the
/// transposed image (see [`TRANSPOSE_FROM`]).
pub(crate) fn gaussian(cx: &mut Cx<'_>, src: &Buf, w: usize, h: usize, nc: usize, sigma: f32) -> Buf {
    let Some(radii) = lightcraft_raster::blur::radii_for(sigma, w, h) else {
        return cx.copy(src);
    };
    let nonzero = || radii.iter().copied().filter(|r| *r > 0);
    let mut steps: Vec<Step> = Vec::new();
    if nonzero().any(|r| r >= TRANSPOSE_FROM) {
        steps.push(Step::Transpose((w, h)));
        steps.extend(nonzero().map(|r| Step::Box { horizontal: false, r, dims: (h, w) }));
        steps.push(Step::Transpose((h, w)));
    } else {
        steps.extend(nonzero().map(|r| Step::Box { horizontal: true, r, dims: (w, h) }));
    }
    steps.extend(nonzero().map(|r| Step::Box { horizontal: false, r, dims: (w, h) }));
    if steps.is_empty() {
        return cx.copy(src);
    }
    // ping-pong between two buffers (a transposed image has the same size)
    let mut bufs = [cx.gpu.buffer(w * h * nc), cx.gpu.buffer(w * h * nc)];
    for (i, step) in steps.iter().enumerate() {
        let (out, prev) = (&bufs[i % 2], &bufs[(i + 1) % 2]);
        let from = if i == 0 { src } else { prev };
        match *step {
            Step::Box { horizontal, r, dims } => box_pass(cx, horizontal, from, out, dims, nc, r),
            Step::Transpose(dims) => transpose(cx, from, out, dims, nc),
        }
    }
    let last = (steps.len() - 1) % 2;
    let [a, b] = std::mem::replace(&mut bufs, [cx.gpu.buffer(0), cx.gpu.buffer(0)]);
    if last == 0 { a } else { b }
}

/// Resample taps (`lightcraft_raster::resample::weights`: a first source index and weights per output pixel),
/// packed for the `resize_*` kernels.
fn taps(w: &[(usize, Vec<f32>)]) -> Vec<u32> {
    let dst = w.len();
    let mut t = Vec::with_capacity(dst * 3);
    let mut weights = Vec::new();
    let base = dst * 3;
    for (lo, ws) in w {
        t.extend_from_slice(&[*lo as u32, ws.len() as u32, (base + weights.len()) as u32]);
        weights.extend(ws.iter().map(|v| v.to_bits()));
    }
    t.extend(weights);
    t
}

/// `lightcraft_raster::resample::resize` of an `nc`-channel image.
pub(crate) fn resize(cx: &mut Cx<'_>, src: &Buf, (sw, sh): (usize, usize), (dw, dh): (usize, usize), nc: usize, filter: Filter) -> Buf {
    let (dw, dh) = (dw.max(1), dh.max(1));
    if (sw, sh) == (dw, dh) {
        return cx.copy(src);
    }
    use lightcraft_raster::resample::weights;
    resize_with(cx, src, (sw, sh), &weights(sw, dw, filter), &weights(sh, dh, filter), nc)
}

/// `lightcraft_raster::resample::resize_with` of an `nc`-channel image with the taps given: `wx` makes the columns of
/// the result, `wy` its rows.
fn resize_with(cx: &mut Cx<'_>, src: &Buf, (sw, sh): (usize, usize), wx: &[(usize, Vec<f32>)], wy: &[(usize, Vec<f32>)], nc: usize) -> Buf {
    let (dw, dh) = (wx.len().max(1), wy.len().max(1));
    let tx = cx.gpu.upload(&taps(wx));
    let tmp = cx.gpu.buffer(dw * sh * nc);
    cx.grid("resize_h", &[sw as u32, sh as u32, dw as u32, nc as u32], [Some(src), Some(&tx), Some(&tmp)], (dw, sh));
    let ty = cx.gpu.upload(&taps(wy));
    let out = cx.gpu.buffer(dw * dh * nc);
    cx.grid("resize_v", &[dw as u32, sh as u32, dh as u32, nc as u32], [Some(&tmp), Some(&ty), Some(&out)], (dw, dh));
    out
}

/// An element-wise kernel of the `map` module over `n` items.
pub(crate) fn map(cx: &mut Cx<'_>, k: &str, n: usize, extra: &[u32], ins: [Option<&Buf>; 3], out: &Buf) {
    let mut p = vec![n as u32];
    p.extend_from_slice(extra);
    cx.run(k, &p, &[ins[0], ins[1], ins[2], Some(out)], groups1(n));
}

/// Self-guided filter of a plane (`local::guided`).
fn guided(cx: &mut Cx<'_>, p: &Buf, w: usize, h: usize, sigma: f32, eps: f32) -> Buf {
    let ab = guided_coeffs(cx, p, w, h, sigma, eps);
    let q = cx.gpu.buffer(w * h);
    map(cx, "guided_apply", w * h, &[], [Some(p), Some(&ab), None], &q);
    q
}

/// Blurred (a, b) coefficients, interleaved.
fn guided_coeffs(cx: &mut Cx<'_>, p: &Buf, w: usize, h: usize, sigma: f32, eps: f32) -> Buf {
    let n = w * h;
    let pp = cx.gpu.buffer(2 * n);
    map(cx, "guided_pre", n, &[], [Some(p), None, None], &pp);
    let m = gaussian(cx, &pp, w, h, 2, sigma);
    let ab = cx.gpu.buffer(2 * n);
    map(cx, "guided_ab", n, &[eps.to_bits()], [Some(&m), None, None], &ab);
    gaussian(cx, &ab, w, h, 2, sigma)
}

/// Pixels per thread along the pass of `median_h` / `median_v` (`MED_K` in `blur.wgsl`).
const MEDIAN_K: usize = 4;

/// Separable median of a plane (`local::median_hv`).
fn median_hv(cx: &mut Cx<'_>, p: &Buf, w: usize, h: usize, r: usize) -> Buf {
    if r == 0 || w * h == 0 {
        return cx.copy(p);
    }
    let pr = [w as u32, h as u32, 1, r.min(local::BASE_DETAIL_MAX) as u32];
    let tmp = cx.gpu.buffer(w * h);
    cx.run("median_h", &pr, &[Some(p), Some(&tmp)], groups2(w.div_ceil(MEDIAN_K), h, [16, 16]));
    let out = cx.gpu.buffer(w * h);
    cx.run("median_v", &pr, &[Some(&tmp), Some(&out)], groups2(w, h.div_ceil(MEDIAN_K), [16, 16]));
    out
}

/// Separable minimum of a plane (`local::min_hv`).
fn min_hv(cx: &mut Cx<'_>, p: Buf, w: usize, h: usize, r: usize) -> Buf {
    if r == 0 || w * h == 0 {
        return p;
    }
    let pr = [w as u32, h as u32, 1, r.min(local::DEHAZE_PATCH_MAX) as u32];
    let tmp = cx.gpu.buffer(w * h);
    cx.run("min_h", &pr, &[Some(&p), Some(&tmp)], groups2(w, h, [16, 16]));
    let out = cx.gpu.buffer(w * h);
    cx.run("min_v", &pr, &[Some(&tmp), Some(&out)], groups2(w, h, [16, 16]));
    out
}

/// The highlights/shadows base (`local::tone_base`; `detail` 0: V1, no detail removal). `origin`: where the
/// plane sits in the whole output.
#[allow(clippy::too_many_arguments)]
fn tone_base(cx: &mut Cx<'_>, l: &Buf, w: usize, h: usize, sigma: f32, detail: usize, keeps_gaps: bool, origin: [usize; 2]) -> Buf {
    if detail == 0 {
        return guided_fast(cx, l, w, h, sigma, local::BASE_EPS);
    }
    let m = if keeps_gaps { detail_free(cx, l, w, h, detail, origin) } else { median_hv(cx, l, w, h, detail) };
    guided_fast(cx, &m, w, h, sigma, local::BASE_EPS)
}

/// Log luminance without detail finer than `r` px (`local::detail_free`): clamped between its
/// median at `r` and the median of a `local::BASE_COARSE_STEP`× downscaled copy, enlarged, on the
/// whole frame's coarse grid (`local::coarse_taps`) from `origin`.
fn detail_free(cx: &mut Cx<'_>, l: &Buf, w: usize, h: usize, r: usize, origin: [usize; 2]) -> Buf {
    if r == 0 || w * h == 0 {
        return cx.copy(l);
    }
    let fine = median_hv(cx, l, w, h, r);
    let ((dx, ux), (dy, uy)) = (local::coarse_taps(w, origin[0]), local::coarse_taps(h, origin[1]));
    let (lw, lh) = (dx.len().max(1), dy.len().max(1));
    let lo = resize_with(cx, l, (w, h), &dx, &dy, 1);
    let lo_median = median_hv(cx, &lo, lw, lh, r);
    let coarse = resize_with(cx, &lo_median, (lw, lh), &ux, &uy, 1);
    let out = cx.gpu.buffer(w * h);
    map(cx, "clamp_between_k", w * h, &[], [Some(l), Some(&fine), Some(&coarse)], &out);
    out
}

/// Fast guided filter (`local::guided_fast`): coefficients on a subsampled grid.
fn guided_fast(cx: &mut Cx<'_>, p: &Buf, w: usize, h: usize, sigma: f32, eps: f32) -> Buf {
    let s = local::guided_fast_step(sigma);
    if s <= 1 {
        return guided(cx, p, w, h, sigma, eps);
    }
    let (lw, lh) = (w.div_ceil(s).max(1), h.div_ceil(s).max(1));
    let lo = resize(cx, p, (w, h), (lw, lh), 1, Filter::Box);
    let ab = guided_coeffs(cx, &lo, lw, lh, sigma / s as f32, eps);
    let up = resize(cx, &ab, (lw, lh), (w, h), 2, Filter::Bilinear);
    let q = cx.gpu.buffer(w * h);
    map(cx, "guided_apply", w * h, &[], [Some(p), Some(&up), None], &q);
    q
}

// ---------------------------------------------------------------------------------------------
// Geometry (`Frame::sample`)

fn affine_bits(a: &lightcraft_geom::Affine) -> [u32; 6] {
    a.0.map(|v| (v as f32).to_bits())
}

/// The `sample_warp` kernel's parameters (layout documented in `geom.wgsl`).
fn warp_params(
    wp: &lightcraft_pipeline::optics::Warp,
    base: (usize, usize),
    out: (usize, usize),
    o2t: &lightcraft_geom::Affine,
    sx: f64,
    sy: f64,
) -> Vec<u32> {
    let f = |v: f64| (v as f32).to_bits();
    let mut p = vec![base.0 as u32, base.1 as u32, out.0 as u32, out.1 as u32];
    p.extend(affine_bits(o2t));
    p.extend([f(sx), f(sy), f(wp.w), f(wp.h)]);
    let persp = wp.persp != lightcraft_geom::Homography::IDENTITY;
    p.push(persp as u32);
    p.extend(wp.persp_inv.0.map(f));
    p.push(f(wp.k1));
    p.extend(wp.ca.map(f));
    p.push(f(wp.lens_dist));
    let warp = wp.lens.and_then(|l| l.warp);
    p.push(warp.is_some() as u32);
    let w = warp.unwrap_or_default();
    p.extend(w.planes.iter().flatten().map(|v| f(*v)));
    p.extend([f(w.center.x), f(w.center.y), f(w.radius)]);
    p.extend([f(wp.vig_stops), f(wp.vig_power), f(wp.lens_vig)]);
    let vig = wp.lens.and_then(|l| l.vignette);
    p.push(match vig.map(|v| v.k) {
        None => 0,
        Some(lightcraft_develop::VignettePolynomial::Gain(_)) => 1,
        Some(lightcraft_develop::VignettePolynomial::Attenuation { .. }) => 2,
    });
    let v = vig.unwrap_or_default();
    p.extend(v.k.coefficients().map(f));
    p.extend([f(v.center.x), f(v.center.y), f(v.radius)]);
    p.push(wp.per_channel() as u32);
    p.push(wp.has_gain() as u32);
    debug_assert_eq!(p.len(), 65);
    p
}

/// Output rows per block of [`coverage_mask`]; a block is one mask word (32 px) wide. 16 rows measured
/// ~20 % faster than 8 at 6000 × 4000 (fewer interval evaluations, few more edge pixels).
const COVER_ROWS: usize = 16;

/// The largest source (bytes on the device) a view's stages keep uploaded between renders.
const RETAIN_SOURCE_BYTES: usize = 96 << 20;

/// Big sources uploaded to the shared copy so far (diagnostics and tests).
static SOURCE_UPLOADS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The one big source (the original a zoom window is cut from) kept on the device for all the
/// views of the photo: the Before and After windows and every pan share it, instead of each
/// view's stages holding (or re-uploading) 288 MB of a 24 MP photo. It does not count as a view's
/// stages; it is released with the buffer pool when the app idles.
static SHARED_SOURCE: std::sync::Mutex<Option<(std::sync::Weak<Rgb32f>, Arc<Buf>)>> = std::sync::Mutex::new(None);

fn shared_source(src: &Arc<Rgb32f>, upload: impl FnOnce() -> Buf) -> Arc<Buf> {
    let mut g = SHARED_SOURCE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((weak, buf)) = &*g
        && weak.upgrade().is_some_and(|s| Arc::ptr_eq(&s, src))
    {
        return buf.clone();
    }
    // the previous photo's copy goes (on a render thread it is retired with the render's other
    // buffers, so for a moment both exist)
    *g = None;
    SOURCE_UPLOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let buf = Arc::new(upload());
    *g = Some((Arc::downgrade(src), buf.clone()));
    buf
}

/// Free the shared big source (see [`shared_source`]).
pub(crate) fn release_shared_source() {
    *SHARED_SOURCE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Device bytes of the shared big source, 0 when there is none.
pub(crate) fn shared_source_bytes() -> usize {
    SHARED_SOURCE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |(_, b)| b.len * 4)
}

pub(crate) fn source_uploads() -> u64 {
    SOURCE_UPLOADS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The reference framing decision ([`Warp::covers`](lightcraft_pipeline::optics::Warp::covers)) for every
/// output pixel, one bit per pixel, rows padded to 32-bit words. Blocks of 32 × [`COVER_ROWS`] pixels whose
/// interval bounds place them clearly inside or outside the image are filled at once
/// ([`Warp::block_coverage`](lightcraft_pipeline::optics::Warp::block_coverage), the same formulas evaluated
/// with outward-rounded intervals); only blocks near the image edge evaluate each pixel. Same bits as
/// evaluating every pixel.
fn coverage_mask(wp: &lightcraft_pipeline::optics::Warp, o2t: &lightcraft_geom::Affine, w: usize, h: usize) -> Vec<u32> {
    let words = w.div_ceil(32);
    let mut coverage = vec![0u32; words * h];
    if words == 0 {
        return coverage;
    }
    lightcraft_raster::par_rows(&mut coverage, words * COVER_ROWS, |band, rows| {
        let y0 = band * COVER_ROWS;
        let y1 = y0 + rows.len() / words;
        for word in 0..words {
            let (x0, x1) = (word * 32, (word * 32 + 32).min(w));
            let full = if x1 - x0 == 32 { u32::MAX } else { (1u32 << (x1 - x0)) - 1 };
            let block = wp.block_coverage(o2t, x0, x1, y0, y1);
            for (y, row) in (y0..y1).zip(rows.chunks_exact_mut(words)) {
                let Some(bits) = row.get_mut(word) else { continue };
                *bits = match block {
                    Some(true) => full,
                    Some(false) => 0,
                    None => (x0..x1).filter(|&x| wp.covers(o2t, x, y)).fold(0, |b, x| b | 1 << (x - x0)),
                };
            }
        }
    });
    coverage
}

/// The base [`resample`] reads for the whole source `src_buf` (`Frame::sample`): oriented and prefiltered on
/// the device. May be the source buffer itself.
fn whole_base(cx: &mut Cx<'_>, (sw, sh): (usize, usize), src_buf: Arc<Buf>, plan: &Plan<'_>, sp: &SamplePlan) -> (Arc<Buf>, (usize, usize)) {
    let fr = &plan.frame;
    let oriented = if fr.orient == Orientation::Normal {
        src_buf
    } else {
        let out = cx.gpu.buffer(sp.ow * sp.oh * 3);
        let mut p = vec![sw as u32, sh as u32, sp.ow as u32, sp.oh as u32];
        p.extend(orient_map(fr.orient, sw, sh).map(|v| v as u32));
        cx.grid("orient", &p, [Some(&src_buf), Some(&out), None], (sp.ow, sp.oh));
        Arc::new(out)
    };
    match sp.prefilter {
        Some(d) => (Arc::new(resize(cx, &oriented, (sp.ow, sp.oh), d, 3, fr.downscale)), d),
        None => (oriented, (sp.ow, sp.oh)),
    }
}

/// The base [`resample`] reads, from the part of the source a window reads ([`SourceCut`]): made on the CPU
/// (cut, oriented and prefiltered with the whole image's taps, as `Frame::sample` makes it) and uploaded. The
/// whole source is never on the device: a window of a 48 MP original uploads tens of MB instead of 560 (and its
/// oriented, prefiltered copies).
fn cut_base(cx: &mut Cx<'_>, src: &SourcePixels, cut: &SourceCut, plan: &Plan<'_>, sp: &SamplePlan) -> (Arc<Buf>, (usize, usize)) {
    (Arc::new(cx.gpu.upload(rgb_words(&cut.base(src.view(), plan.frame.orient, sp)))), cut.base_size())
}

/// Resample the base (the prefiltered oriented source, of which `base` holds the `bw × bh` from `off` on) into
/// the output frame (`Frame::sample`). May return `base` itself when the frame is the identity.
fn resample(cx: &mut Cx<'_>, base: Arc<Buf>, (bw, bh): (usize, usize), off: [usize; 2], plan: &Plan<'_>, sp: &SamplePlan) -> Arc<Buf> {
    let (w, h) = (plan.w, plan.h);
    let fr = &plan.frame;
    // (an integer offset is subtracted exactly: the same sample positions as in the whole base)
    let off = off.map(|v| (v as f32).to_bits());
    let mut affine = |xf: &lightcraft_geom::Affine| {
        let out = if cx.partial_crop { cx.zeroed(w * h * 3) } else { cx.gpu.buffer(w * h * 3) };
        let mut p = vec![bw as u32, bh as u32, w as u32, h as u32];
        p.extend(affine_bits(xf));
        p.extend(off);
        cx.grid("sample_affine", &p, [Some(&base), Some(&out), None], (w, h));
        Arc::new(out)
    };
    match (&sp.mode, fr.warp.as_ref()) {
        (SampleMode::Copy, _) => base,
        (SampleMode::Affine(xf), _) => affine(xf),
        // `sample_plan` plans a warp only when there is one; without it the same mapping is affine
        (SampleMode::Warp(o2t), None) => affine(&(lightcraft_geom::Affine::scale(sp.sx, sp.sy) * *o2t)),
        (SampleMode::Warp(o2t), Some(wp)) => {
            let out = cx.gpu.buffer(w * h * 3);
            let mut p = warp_params(wp, (bw, bh), (w, h), o2t, sp.sx, sp.sy);
            p.extend(off);
            // f32 rounding can cross a source edge. Keep the reference f64
            // framing decision in a bit mask; color sampling stays on the GPU.
            let coverage = cx.gpu.upload(&coverage_mask(wp, o2t, w, h));
            cx.grid("sample_warp", &p, [Some(&base), Some(&out), Some(&coverage)], (w, h));
            Arc::new(out)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The render

/// CPU copies made along the way (for stages that still run on the CPU).
#[derive(Default)]
struct Host {
    sampled: Option<Rgb32f>,
    lin: Option<Arc<Rgb32f>>,
    log_l: Option<Arc<Plane>>,
    /// What [`linear`] measures on the source, as the view's [`Entry`] keeps it.
    colour_noise: Option<(u64, JointNoise)>,
    black_noise: Option<(u64, Option<f32>)>,
}

impl Host {
    fn mask_guide(&mut self, cx: &mut Cx<'_>, lin: &Buf, log_l: &Buf, w: usize, h: usize) -> (&Rgb32f, &Plane) {
        let img = self.lin.get_or_insert_with(|| Arc::new(cx.read_rgb(lin, w, h)));
        let l = self.log_l.get_or_insert_with(|| Arc::new(cx.read_plane(log_l, w, h)));
        (img, l)
    }
}

pub(crate) fn profiling() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LIGHTCRAFT_PROFILE").is_some())
}

/// Render on `gpu`, reusing `stages` (if given). `None` (or a result the caller discards) when the
/// render failed: the reason is recorded with [`crate::ctx::fail`]. A float HDR request
/// ([`OutputDepth::F32Hdr`](lightcraft_pipeline::OutputDepth::F32Hdr)) also comes with its HDR
/// picture (see [`crate::try_render_hdr`]); the 8-bit image is its reduction.
#[allow(clippy::cognitive_complexity)] // fork code that predates the lint; split it when it is next reworked
pub fn render(
    gpu: &Gpu,
    src: &SourcePixels,
    info: &SourceInfo,
    s: &DevelopSettings,
    req: &RenderRequest,
    stages: Option<&GpuStages>,
    fault: Option<crate::Fault>,
) -> Option<(Rendered, Option<Vec<u16>>)> {
    let mut t = profiling().then(std::time::Instant::now);
    // Each stage is submitted on its own; under `LIGHTCRAFT_PROFILE` also waited for, so the
    // timings are real.
    let lap = |what: &str, t: &mut Option<std::time::Instant>, cx: &mut Cx<'_>| match t {
        Some(t) => {
            cx.sync();
            eprintln!("  gpu {what}: {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
            *t = std::time::Instant::now();
        }
        None => cx.flush(),
    };
    // A complete dispatch cannot detect missing source rows: out-of-bounds
    // storage reads can return zeros. Validate the raster before planning,
    // which can itself sample the image on the CPU.
    let (sw, sh) = (src.width(), src.height());
    let pixels = match src {
        SourcePixels::F32(i) => i.data.len(),
        SourcePixels::F16(i) => i.data.len(),
    };
    if sw == 0 || sh == 0 || sw.checked_mul(sh) != Some(pixels) {
        fail(FailKind::Limit, format!("invalid {sw}×{sh} source with {pixels} pixels"));
        return None;
    }
    let plan = lightcraft_pipeline::plan(src.view(), info, s, req);
    let (w, h) = (plan.w, plan.h);
    let Some(n) = w.checked_mul(h).filter(|n| n.checked_mul(12).is_some()) else {
        fail(FailKind::Limit, format!("{w}×{h} output is too large"));
        return None;
    };
    let _limit = match fault {
        Some(crate::Fault::Limit(bytes)) => Some(crate::ctx::LimitOverride::new(bytes)),
        _ => None,
    };
    // The largest image binding is either RGB or all visible mask alphas
    // followed by the three optional chromaticity channels.
    let count = lightcraft_pipeline::masks::evaluated(&plan.settings.masks, &plan.frame, w, h).count();
    let chroma = count != 0 && local::plane_sigmas(&plan.settings, plan.px_per_long, req.quality, plan.lr_tone).chroma.is_some();
    let stride = (count + if chroma { 3 } else { 0 }).max(3);
    if n as u64 > gpu.limit() / 4 / stride as u64 {
        let rows = (gpu.limit() / 4 / stride as u64 / w.max(1) as u64) as usize;
        // A view with a stage cache (interactive renders) is not banded: banding redoes the whole CPU preparation
        // on every frame, where the CPU fallback reuses the view's cached stages. Exports have no stage cache.
        // An HDR picture isn't either (the CPU renders it).
        if stages.is_some()
            || rows == 0
            || req.overlay != lightcraft_pipeline::Overlay::None
            || req.depth != lightcraft_pipeline::OutputDepth::U8
            || lightcraft_pipeline::check_output_size(w, h).is_err()
        {
            fail(FailKind::Limit, format!("{w}×{h} render exceeds the device's {} MiB storage-buffer limit", gpu.limit() >> 20));
            return None;
        }
        return banded(gpu, src, info, &plan, req, rows.min((BAND_PIXELS / w).max(1)), fault).map(|r| (r, None));
    }
    let s = &*plan.settings;
    let cached = stages.and_then(|c| c.get(src, plan.geo));
    let mut host = Host {
        colour_noise: cached.as_ref().and_then(|e| e.colour_noise).filter(|(k, _)| *k == plan.noise_key),
        black_noise: cached.as_ref().and_then(|e| e.black_noise).filter(|(k, _)| *k == plan.black_key),
        ..Host::default()
    };
    let mut cx = Cx::new(gpu);
    cx.partial_crop = fault == Some(crate::Fault::PartialCrop);
    lap("plan", &mut t, &mut cx);

    // 1. geometry (on the CPU when the source exceeds the device's buffer limit)
    let sp = plan.frame.sample_plan(sw, sh, w, h);
    // a window of a source too big for a view to keep (the original a zoom window is cut from) uploads only
    // what it reads; a smaller one stays on the device for the view's next render. A source in half floats is a big
    // original: a window of it is widened from its cut, never from the whole picture.
    let compact = src.as_f32().is_none();
    let big = compact || sw * sh * 12 > RETAIN_SOURCE_BYTES;
    let cut = (cached.is_none() && big).then(|| plan.frame.source_cut(&sp, w, h)).flatten().filter(|c| {
        let (bw, bh) = c.base_size();
        gpu.fits(bw * bh * 3)
    });
    let sampled = match &cached {
        Some(e) => e.sampled.clone(),
        // (a WarpRectilinear2 chain also goes to the CPU: its degree-14 polynomial needs f64; so
        // does Generative Expand, whose fill is put in at the resample)
        None if (cut.is_some() || gpu.fits(sw * sh * 3)) && !plan.frame.warp.as_ref().is_some_and(|w| w.needs_f64()) && !plan.frame.expands() => {
            let (base, size, off) = match &cut {
                Some(c) => {
                    let (base, size) = cut_base(&mut cx, src, c, &plan, &sp);
                    (base, size, [c.base[0], c.base[1]])
                }
                None => {
                    // (a source in half floats is widened for the upload, and the floats go when it is done)
                    let upload = || gpu.upload(rgb_words(&src.to_f32()));
                    // (a source too big for a view's stages to keep is the one shared copy: a
                    // whole-frame render of the original, e.g. a large preview size)
                    let src_buf = match (stages, src.as_f32()) {
                        (Some(c), _) if !big => c.source(src, upload),
                        (Some(_), Some(f)) => shared_source(f, upload),
                        _ => Arc::new(upload()),
                    };
                    let (base, size) = whole_base(&mut cx, (sw, sh), src_buf, &plan, &sp);
                    (base, size, [0; 2])
                }
            };
            resample(&mut cx, base, size, off, &plan, &sp)
        }
        None => {
            let img = plan.frame.sample(src.view(), w, h);
            let b = Arc::new(gpu.upload(rgb_words(&img)));
            host.sampled = Some(img);
            b
        }
    };
    lap("sample", &mut t, &mut cx);

    // 2. white balance, defringe, spots, noise reduction
    let base = match cached.as_ref().and_then(|e| e.lin.clone()).filter(|(k, _)| *k == plan.base_key) {
        Some((_, b)) => b,
        None => Arc::new(linear(&mut cx, &sampled, src.view(), info, &plan, &mut host, req.quality == lightcraft_pipeline::Quality::Draft)),
    };
    lap("wb/nr", &mut t, &mut cx);
    // the glow, on the CPU (as Lens Blur), over the image the cache keeps without it
    let lin = match &plan.glow {
        Some(g) => {
            let cpu = cx.read_rgb(&base, w, h);
            let lit = Arc::new(cx.gpu.upload(rgb_words(&lightcraft_pipeline::glow::apply_in(&cpu, g, &plan.frame))));
            lap("glow", &mut t, &mut cx);
            lit
        }
        None => base.clone(),
    };

    // 3. spatial planes
    let mut alphas = cached.as_ref().map(|e| e.masks.clone()).unwrap_or_default();
    let mut planes = match cached.map(|e| e.planes) {
        Some(p) if p.key == plan.lin_key => p,
        // a draft while noise reduction changes (a slider drag): the wide planes of the image before the change stand
        // in, as on the CPU (noise reduction barely moves a blur that wide); the rest is redone
        Some(p) if req.quality == lightcraft_pipeline::Quality::Draft && p.pre_nr == plan.pre_nr_key => p.for_other_nr(),
        _ => Planes { key: plan.lin_key, pre_nr: plan.pre_nr_key, ..Default::default() },
    };
    let mut prep = prepare(&mut cx, &lin, &plan, req, &mut planes);
    // a window dehazes with the whole frame's airlight
    if let Some(a) = plan.fixed_air {
        prep.air = a;
    }
    lap("planes", &mut t, &mut cx);

    // 4. masks
    let (masks, terms) = masks(&mut cx, &lin, &prep, &plan, &mut host, &mut alphas);
    lap("masks", &mut t, &mut cx);
    let entry = stages.map(|c| {
        let lin = Some((plan.base_key, base.clone()));
        let (colour_noise, black_noise) = (host.colour_noise, host.black_noise);
        (c, Entry { src: src.downgrade(), geo: plan.geo, sampled, lin, colour_noise, black_noise, planes, masks: alphas })
    });

    // 5. per-pixel stage
    let present = Present {
        clarity: prep.clarity.is_some(),
        texture: prep.texture.is_some(),
        dark: prep.dark.is_some(),
        chroma: masks.is_some() && prep.chroma.is_some(),
    };
    let mut finish = Finish::new(&mut cx, &plan, info, req, prep.air, &terms, &present)?;
    // capture sharpening's plane follows the texture plane in its binding (the kernel has no binding to spare)
    let tex = match &prep.sharpen {
        Some((_, sharp)) => {
            let both = cx.gpu.buffer(2 * n);
            if let Some(t) = &prep.texture {
                cx.copy_into(t, &both, 0);
            }
            cx.copy_into(sharp, &both, n);
            Some(Arc::new(both))
        }
        None => prep.texture.clone(),
    };
    let inputs = FinishInputs {
        lin: &lin,
        log_l: &prep.log_l,
        base: &prep.base,
        clarity: prep.clarity.as_deref(),
        tex: tex.as_deref(),
        dark: prep.dark.as_deref(),
        masks: masks.as_ref(),
    };
    // the histogram's counts are copied in after the picture (`tail`), to come back with it
    let hdr_out = finish.hdr_out;
    let tail = finish.words(n);
    let out = finish.dispatch(&mut cx, &inputs, 0..h, HIST_WORDS, fault)?;
    // the alpha a mask overlay shows: copied out before the readback below submits. A mask shows as drawn: under the
    // photo's Blur, whose spread the render's alphas have had (`blur::Spread`), it is evaluated again on the CPU.
    let spreads = lightcraft_pipeline::mask_spread(&plan).is_some();
    let overlay_mask = req.overlay.mask(s).map(|m| {
        let list = lightcraft_pipeline::masks::evaluated(&s.masks, &plan.frame, w, h);
        match (list.map(|m| m.id).position(|id| id == m.id), masks.as_ref()) {
            (Some(mi), Some(all)) if !spreads => Ok(cx.slice(all, mi * n, n)),
            _ => Err(m),
        }
    });
    // every visible mask's alpha, for `Overlay::AllMasks` (one tint over all masks at once).
    // The masks buffer holds each visible mask's alpha back-to-back in the same `list` order the
    // single-mask overlay uses, so read the whole buffer back in ONE GPU->CPU transfer and split it
    // on the CPU, instead of one synchronous readback per mask (which stalls the pipeline N times).
    let all_overlay_alphas: Option<Vec<Plane>> = if matches!(req.overlay, lightcraft_pipeline::Overlay::AllMasks { .. }) {
        masks.as_ref().map(|all| {
            let list: Vec<_> = lightcraft_pipeline::masks::evaluated(&s.masks, &plan.frame, w, h).collect();
            if list.is_empty() {
                return Vec::new();
            }
            // (as drawn, under the photo's Blur: see `overlay_mask`)
            if spreads {
                let img = host.lin.get_or_insert_with(|| Arc::new(cx.read_rgb(&lin, w, h))).clone();
                let l = host.log_l.get_or_insert_with(|| Arc::new(cx.read_plane(&prep.log_l, w, h))).clone();
                let (ev, mattes) = (s.light.exposure as f32, plan.mattes.as_deref());
                return list.iter().map(|m| lightcraft_pipeline::masks::evaluate_one(m, &plan.frame, w, h, &img, &l, ev, mattes)).collect();
            }
            let raw: Vec<f32> = cx.read(all, n * list.len());
            let mut alphas = Vec::with_capacity(list.len());
            for mi in 0..list.len() {
                let s = mi * n;
                alphas.push(Plane { width: w, height: h, data: raw[s..s + n].to_vec() });
            }
            alphas
        })
    } else {
        None
    };
    // The histogram of what the request keeps, counted on the GPU: an HDR render's is its picture's HDR one; an SDR
    // one's samples the pixels `Histogram::of_srgb8` does and counts the picture's unwritten pixels too. Its counts
    // come back with the picture (an SDR one in the same readback).
    let (kx, ky, kw, kh) = plan.keep.map_or((0, 0, w, h), |k| (k.x, k.y, k.w, k.h));
    let step = Histogram::srgb8_step(kw * kh);
    let hist = if hdr_out {
        let hist = cx.zeroed(HIST_WORDS);
        cx.run("hdr_hist", &[w, kx, ky, kw, kh, n].map(|v| v as u32), &[Some(&out), Some(&hist)], groups2(kw, kh, [16, 16]));
        hist
    } else {
        hist8(&mut cx, &out, (w, h), (kx, ky, kw, kh), step)
    };
    cx.copy_into(&hist, &out, tail);
    let (data, halves, counts): (Vec<[u8; 4]>, Option<Vec<u16>>, Vec<u32>) = if hdr_out {
        // (its half floats, four a pixel, and the counts after them come in a second readback: the 8-bit picture's
        // buffer holds only its own bytes)
        let data = cx.read(&out, n);
        let mut halves: Vec<u16> = cx.read_at(&out, n, 2 * n + HIST_WORDS);
        let counts =
            halves.split_off((4 * n).min(halves.len())).as_chunks::<2>().0.iter().map(|&[lo, hi]| u32::from(lo) | (u32::from(hi) << 16)).collect();
        (data, Some(halves), counts)
    } else {
        let mut data: Vec<[u8; 4]> = cx.read(&out, n + HIST_WORDS);
        let counts = data.drain(n.min(data.len())..).map(u32::from_le_bytes).collect();
        (data, None, counts)
    };
    let image = Rgba8 { width: w, height: h, data };
    lap("finish + readback", &mut t, &mut cx);
    // The per-pixel kernel writes alpha 255 everywhere and `out` was cleared: a pixel with any
    // other alpha means work silently did not run (a driver that reset or dropped a submission
    // without reporting it — issue #78's all-black exports).
    let last = counts.get(4 * Histogram::BINS).copied();
    written(if hdr_out { unwritten(&image.data) } else { last.map_or(n, |c| c as usize) }, n, None)?;
    let histogram =
        if hdr_out { counted_histogram(&counts, kw * kh, true) } else { counted_histogram(&counts, kw.div_ceil(step) * kh.div_ceil(step), false) };
    lap("histogram", &mut t, &mut cx);
    // (every pixel counted once: a histogram kernel that did not run is no histogram)
    if histogram.luma.iter().map(|c| u64::from(*c)).sum::<u64>() != u64::from(histogram.total) {
        fail(FailKind::Fatal, "the GPU returned an incomplete histogram".into());
        return None;
    }
    nonblank(&histogram, n)?;
    // A concurrent view must not reuse these stages before the checks above verified their workgroup count.
    if let Some((cache, entry)) = entry {
        cache.put(entry);
    }
    let (mut image, mut halves, mut histogram) = (image, halves, histogram);
    // Generative Expand: area past the photo with nothing generated yet is the empty canvas, transparent (after the
    // check above, which reads alpha)
    if let Some(gone) = lightcraft_pipeline::expand::mark_missing(&mut image, &plan.frame, req.space) {
        match &mut halves {
            // (the HDR picture's alpha is left: it shows the canvas's neutral, as the CPU's float render does. Its
            // histogram counted the photo's edge there.)
            Some(v) => {
                for (p, _) in v.as_chunks_mut::<4>().0.iter_mut().zip(&gone).filter(|(_, gone)| **gone) {
                    (p[0], p[1], p[2]) = (CANVAS_HALF, CANVAS_HALF, CANVAS_HALF);
                }
            }
            None => histogram = Histogram::of_srgb8(&image.crop(kx, ky, kw, kh)),
        }
    }
    // film effects, drawn on the CPU over the read-back picture (ponytail: a kernel of their own if profiles ask for it)
    if let Some(f) = plan.film.as_ref().filter(|_| !hdr_out) {
        f.apply_rgba8(&mut image, plan.origin, plan.full, req.space.trc());
        lap("film", &mut t, &mut cx);
    }
    let overlay_mask = overlay_mask.map(|r| match r {
        Ok(b) => cx.read_plane(&b, w, h),
        Err(m) => cpu_overlay_mask(&mut cx, &lin, &prep, &plan, &mut host, m),
    });
    // a sharpening view: the detail planes this render sharpened with
    let overlay_mask = overlay_mask.or_else(|| {
        req.overlay.reads_detail().then(|| {
            let l = host.log_l.get_or_insert_with(|| Arc::new(cx.read_plane(&prep.log_l, w, h))).clone();
            let tex = prep.texture.as_deref().map(|b| cx.read_plane(b, w, h));
            let capture = prep.sharpen.as_ref().map(|(c, b)| (*c, cx.read_plane(b, w, h)));
            let capture = capture.as_ref().map(|(c, p)| (c, p));
            lightcraft_pipeline::visualize::sharpen_plane(req.overlay, &plan, &l, tex.as_ref(), capture)
        })?
    });
    lightcraft_pipeline::visualize::apply(&mut image, req.overlay, &plan, overlay_mask.as_ref(), all_overlay_alphas.as_deref());
    // spots grew the window the render worked on: cut it back to the request
    if let Some(k) = plan.keep {
        image = image.crop(k.x, k.y, k.w, k.h);
        // (four halves a pixel; a short result fails the caller's size check)
        halves = halves.map(|v| (k.y..k.y + k.h).flat_map(|y| v.get((y * w + k.x) * 4..(y * w + k.x + k.w) * 4).unwrap_or(&[])).copied().collect());
    }
    Some((Rendered { image, histogram, deep: None }, halves))
}

/// The histogram the `hdr_hist` or `hist8` kernel counted (R, G, B and luma, [`Histogram::BINS`] each) over `total`
/// pixels; `hdr`: with an HDR edit's bins (as `lightcraft_engine`'s HDR histograms) and the pixels above SDR white in any
/// channel, which `hdr_hist` counts last.
fn counted_histogram(counts: &[u32], total: usize, hdr: bool) -> Histogram {
    let n = Histogram::BINS;
    let ch = |k: usize| counts.get(k * n..(k + 1) * n).map_or_else(|| vec![0; n], <[u32]>::to_vec);
    Histogram {
        r: ch(0),
        g: ch(1),
        b: ch(2),
        luma: ch(3),
        total: u32::try_from(total).unwrap_or(u32::MAX),
        hdr: hdr.then_some(lightcraft_raster::HdrBins { from: Histogram::HDR_FROM, stops: lightcraft_develop::Hdr::MAX_EV_LIMIT as f32 }),
        hdr_union: hdr.then(|| counts.get(4 * n).copied()).flatten(),
    }
}

// The output was cleared. A missing marker means a driver silently dropped
// work (#78). Reject the whole render as soon as one band fails.
fn read_pixels(cx: &mut Cx<'_>, out: &Buf, n: usize, band: Option<Band>) -> Option<Vec<[u8; 4]>> {
    let pixels = cx.read(out, n);
    written(unwritten(&pixels), n, band)?;
    Some(pixels)
}

/// The rows of a `width`×`height` frame that one banded readback covers.
#[derive(Clone, Copy)]
struct Band {
    y: usize,
    rows: usize,
    width: usize,
    height: usize,
}

fn written(unwritten: usize, n: usize, band: Option<Band>) -> Option<()> {
    if crate::ctx::failed() {
        return None;
    }
    if unwritten > 0 {
        let what = match band.filter(|b| b.rows < b.height) {
            Some(b) => format!("{unwritten} of {n} pixels unwritten in rows {}..{} of the {}×{} image", b.y, b.y + b.rows, b.width, b.height),
            None => format!("{unwritten} of {n} pixels unwritten"),
        };
        fail(FailKind::Incomplete, format!("the GPU returned an incomplete image ({what})"));
        return None;
    }
    Some(())
}

fn nonblank(histogram: &Histogram, n: usize) -> Option<()> {
    // An entirely black result (upstream work that did not run would give that too): redo it on
    // the CPU, which costs time only for the rare photo that really is black.
    if n >= 4096 && [&histogram.r, &histogram.g, &histogram.b].iter().all(|c| c.first() == Some(&histogram.total)) {
        fail(FailKind::Blank, "the GPU result is entirely black; rendering it on the CPU to be sure".into());
        return None;
    }
    Some(())
}

// The photo-wide coordinate system, curves and grain tables stay fixed across
// storage bands. Only buffer-local strides and the first frame row change.
struct Finish {
    params: Vec<u32>,
    aux: Buf,
    /// An HDR render writes its HDR picture too: two words of half floats a pixel after the 8-bit image.
    hdr_out: bool,
    width: usize,
}

struct FinishInputs<'a> {
    lin: &'a Buf,
    log_l: &'a Buf,
    base: &'a Buf,
    clarity: Option<&'a Buf>,
    /// The texture plane, then capture sharpening's (at the pixel count, whether or not there is a texture plane).
    tex: Option<&'a Buf>,
    dark: Option<&'a Buf>,
    masks: Option<&'a Buf>,
}

impl Finish {
    fn new(
        cx: &mut Cx<'_>,
        plan: &Plan<'_>,
        info: &SourceInfo,
        req: &RenderRequest,
        air: f32,
        terms: &[[f32; MASK_TERMS]],
        present: &Present,
    ) -> Option<Self> {
        let mut fp = FinishParams::new(FinishParamsInput {
            settings: &plan.settings,
            frame: &plan.frame,
            info,
            image_size: (plan.w, plan.h),
            px_per_long: plan.px_per_long,
            air_pre: air,
            shadow_key: plan.shadow_key,
            hs_range: plan.hs_range,
            space: req.space,
            draft: req.quality == lightcraft_pipeline::Quality::Draft,
            profile_look_applied: plan.profile_look_applied,
        });
        fp.capture = local::capture_sharpen(&plan.settings, plan.detail_scale);
        // soft proofing as the CPU's `finish` sets it up (an output-device table never gets here: see `render`)
        fp.proof = req.proof.map(|pr| pr.params(req.space));
        if let Some(d) = &req.display {
            fp.for_display(d, req.proof);
        }
        let (mut params, aux) = finish_block(&fp, terms, present, cx.grid_groups);
        if crate::ctx::failed() {
            return None; // a malformed parameter block failed the render: the CPU fallback redoes it
        }
        let hdr_out = req.depth == lightcraft_pipeline::OutputDepth::F32Hdr;
        set(&mut params, "HDR_OUT", hdr_out as u32)?;
        let aux = cx.finish_aux(&aux, fp.crystal.as_ref());
        if crate::ctx::failed() {
            return None;
        }
        Some(Self { params, aux, hdr_out, width: plan.w })
    }

    /// Words of the output of `n` pixels.
    fn words(&self, n: usize) -> usize {
        if self.hdr_out { 3 * n } else { n }
    }

    /// Run the per-pixel stage over the rows `band` of the frame, which `inputs` hold from their first row on, into a
    /// new buffer with `room` spare words at its end.
    fn dispatch(
        &mut self,
        cx: &mut Cx<'_>,
        inputs: &FinishInputs<'_>,
        band: std::ops::Range<usize>,
        room: usize,
        fault: Option<crate::Fault>,
    ) -> Option<Buf> {
        let (w, h, gpu) = (self.width, band.len(), cx.gpu);
        // cleared, so that work which never ran cannot pass for an image (see `written`)
        let out = cx.zeroed(self.words(w * h) + room);
        if fault == Some(crate::Fault::Validation) {
            // a dispatch the device rejects (too many workgroups), past the check of `Cx::run`
            let enc = cx.enc.get_or_insert_with(|| gpu.encoder());
            let groups = [gpu.device.limits().max_compute_workgroups_per_dimension + 1, 1, 1];
            gpu.run(enc, "box_h", &[0; 5], &[Some(&self.aux), Some(&out)], groups, None);
        }
        // in bands of rows: each dispatch (and submission) stays short on a slow GPU
        let rows = (BAND_PIXELS / w.max(1) / 16 * 16).max(16); // whole workgroups: bands never overlap
        let p = &mut self.params;
        set(p, "H", h as u32)?;
        set(p, "BAND_Y", band.start as u32)?;
        for y0 in (0..h).step_by(rows).filter(|_| fault != Some(crate::Fault::DropWork)) {
            set(p, "Y0", y0 as u32)?;
            cx.run(
                "main",
                p,
                &[
                    Some(inputs.lin),
                    Some(inputs.log_l),
                    Some(inputs.base),
                    inputs.clarity,
                    inputs.tex,
                    inputs.dark,
                    inputs.masks,
                    Some(&self.aux),
                    Some(&out),
                ],
                groups2(w, rows.min(h - y0), [16, 16]),
            );
        }
        Some(out)
    }
}

/// Set a field of the finish kernel's parameters.
fn set(p: &mut [u32], field: &str, v: u32) -> Option<()> {
    *p.get_mut(crate::params::index(field)?)? = v;
    Some(())
}

/// Offsets are in f32 words. Each readback completes before these bindings are refilled.
fn write_band(gpu: &Gpu, dst: &Buf, offset: usize, data: &[f32]) -> Option<()> {
    let bytes = bytemuck::cast_slice(data);
    let size = wgpu::BufferSize::new(bytes.len() as u64)?;
    let Some(mut view) = gpu.queue.write_buffer_with(dst.raw(), offset as u64 * 4, size) else {
        fail(FailKind::OutOfMemory, "out of device memory staging an export band".into());
        return None;
    };
    view.copy_from_slice(bytes);
    Some(())
}

#[cfg(test)]
thread_local! {
    static BAND_PREPARATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Keep filters, global statistics and mask evaluation on the whole photo.
/// Only the pointwise finish is independent of neighbouring rows. Read each
/// band before allocating the next so device storage stays bounded.
/// (8-bit renders without an overlay: see `render`.)
fn banded(
    gpu: &Gpu,
    src: &SourcePixels,
    info: &SourceInfo,
    plan: &Plan<'_>,
    req: &RenderRequest,
    rows: usize,
    fault: Option<crate::Fault>,
) -> Option<Rendered> {
    let mut cx = Cx::new(gpu);
    let (w, h) = (plan.w, plan.h);
    // The mask terms and optional planes are known before evaluating any
    // pixels. Bind the actual tables once so a device limit rejects this
    // path before the CPU has run noise reduction and the other filters.
    let terms: Vec<_> = lightcraft_pipeline::masks::evaluated(&plan.settings.masks, &plan.frame, w, h).map(|m| mask_terms(&m.adjust)).collect();
    let planes = local::plane_sigmas(&plan.settings, plan.px_per_long, req.quality, plan.lr_tone);
    let sharpens = local::capture_sharpen(&plan.settings, plan.detail_scale).is_some();
    let present = Present {
        clarity: planes.clarity.is_some(),
        texture: planes.texture.is_some(),
        dark: planes.dark.is_some(),
        chroma: !terms.is_empty() && planes.chroma.is_some(),
    };
    Finish::new(&mut cx, plan, info, req, 0., &terms, &present)?;
    #[cfg(test)]
    BAND_PREPARATIONS.set(BAND_PREPARATIONS.get() + 1);
    let p = lightcraft_pipeline::prepare_for_finish(src.view(), info, plan, req);
    // (the prepared photo gives the airlight)
    let mut finish = Finish::new(&mut cx, plan, info, req, p.air, &terms, &present)?;
    // Allocate once. Dropping fresh uploads after each readback would fill
    // the device pool with buffers the next upload never uses.
    let cap = rows * w;
    let lin = gpu.buffer(3 * cap);
    let log_l = gpu.buffer(cap);
    let base = (!Arc::ptr_eq(&p.log_l, &p.base)).then(|| gpu.buffer(cap));
    let clarity = present.clarity.then(|| gpu.buffer(cap));
    let dark = present.dark.then(|| gpu.buffer(cap));
    let tex = (present.texture || sharpens).then(|| gpu.buffer(cap * if sharpens { 2 } else { 1 }));
    let masks = (!terms.is_empty()).then(|| gpu.buffer(cap * (terms.len() + if present.chroma { 3 } else { 0 })));
    let inputs = FinishInputs {
        lin: &lin,
        log_l: &log_l,
        base: base.as_ref().unwrap_or(&log_l),
        clarity: clarity.as_ref(),
        tex: tex.as_ref(),
        dark: dark.as_ref(),
        masks: masks.as_ref(),
    };
    let mut pixels = Vec::new();
    pixels.reserve_exact(w * h);
    for y in (0..h).step_by(rows) {
        let height = rows.min(h - y);
        let range = y * w..(y + height) * w;
        let n = range.len();
        write_band(gpu, &lin, 0, bytemuck::cast_slice(p.img.data.get(range.clone())?))?;
        write_band(gpu, &log_l, 0, p.log_l.data.get(range.clone())?)?;
        if let Some(b) = &base {
            write_band(gpu, b, 0, p.base.data.get(range.clone())?)?;
        }
        if let Some((b, plane)) = clarity.as_ref().zip(p.clarity_blur.as_ref()) {
            write_band(gpu, b, 0, plane.data.get(range.clone())?)?;
        }
        if let Some((b, plane)) = dark.as_ref().zip(p.dark.as_ref()) {
            write_band(gpu, b, 0, plane.data.get(range.clone())?)?;
        }
        // The last band can be shorter. The shader uses its actual pixel
        // count as the stride of every packed plane.
        if let Some(b) = &tex {
            if let Some(plane) = &p.texture_blur {
                write_band(gpu, b, 0, plane.data.get(range.clone())?)?;
            }
            if let Some((_, plane)) = &p.sharpen {
                write_band(gpu, b, n, plane.data.get(range.clone())?)?;
            }
        }
        if let Some(b) = &masks {
            for (i, m) in p.masks.iter().enumerate() {
                write_band(gpu, b, i * n, m.alpha.data.get(range.clone())?)?;
            }
            if let Some(c) = &p.chroma_blur {
                write_band(gpu, b, terms.len() * n, bytemuck::cast_slice(c.data.get(range)?))?;
            }
        }
        // Exercise the partial-result case on injected failures, after earlier bands succeeded.
        let last_fault = fault.filter(|_| y + height == h);
        let out = finish.dispatch(&mut cx, &inputs, y..y + height, 0, last_fault)?;
        pixels.extend(read_pixels(&mut cx, &out, n, Some(Band { y, rows: height, width: w, height: h }))?);
    }
    drop(p);
    let mut image = Rgba8 { width: w, height: h, data: pixels };
    nonblank(&Histogram::of_srgb8(&image), w * h)?;
    // what follows the per-pixel stage on the CPU, as in `render`
    lightcraft_pipeline::expand::mark_missing(&mut image, &plan.frame, req.space);
    if let Some(f) = &plan.film {
        f.apply_rgba8(&mut image, plan.origin, plan.full, req.space.trc());
    }
    if let Some(k) = plan.keep {
        image = image.crop(k.x, k.y, k.w, k.h);
    }
    let histogram = Histogram::of_srgb8(&image);
    Some(Rendered { image, histogram, deep: None })
}

/// The empty canvas's neutral ([`BLANK`](lightcraft_pipeline::geometry::BLANK), 0.55 of linear light) as the HDR
/// picture holds it: 0.7674 on the sRGB curve, as a half float.
const CANVAS_HALF: u16 = 0x3a24;

/// The counts of the histogram kernels: the four histograms, then `hist8`'s unwritten pixels, or `hdr_hist`'s pixels
/// above SDR white in any channel.
const HIST_WORDS: usize = 4 * Histogram::BINS + 1;
/// Rows each `hist8` invocation reads (`HIST8_ROWS` in hist.wgsl).
const HIST8_ROWS: usize = 4;

/// Count the `region` (x, y, w, h) of the `w × h` packed RGBA8 `out` every `step` pixels, and all its unwritten pixels
/// ([`HIST_WORDS`]).
fn hist8(cx: &mut Cx<'_>, out: &Buf, (w, h): (usize, usize), (kx, ky, kw, kh): (usize, usize, usize, usize), step: usize) -> Buf {
    let hist = cx.zeroed(HIST_WORDS);
    let p = [w, h, kx, ky, kw, kh, step].map(|v| v as u32);
    cx.run("hist8", &p, &[Some(out), Some(&hist)], groups2(w, h.div_ceil(HIST8_ROWS), [16, 16]));
    hist
}

/// Pixels whose alpha is not 255 (cheap: no early exit, so it vectorizes).
fn unwritten(data: &[[u8; 4]]) -> usize {
    data.chunks(4096).filter(|c| c.iter().fold(255u8, |a, p| a & p[3]) != 255).map(|c| c.iter().filter(|p| p[3] != 255).count()).sum()
}

/// The white-balanced, retouched, denoised image, with Depth Map, Relight and Lens Blur (on the CPU;
/// `draft`: their interactive quality). `src`: the source `sampled` was sampled from (the colour noise is measured on
/// it, and a spot by a crop's edge reads the photo past it).
fn linear(
    cx: &mut Cx<'_>,
    sampled: &Buf,
    src: lightcraft_raster::PixelView<'_>,
    info: &SourceInfo,
    plan: &Plan<'_>,
    host: &mut Host,
    draft: bool,
) -> Buf {
    // (measured on the CPU, once a source, framing and what comes before them)
    if host.colour_noise.is_none() {
        host.colour_noise = lightcraft_pipeline::colour_noise(src, info, plan).map(|n| (plan.noise_key, n));
    }
    let colour_noise = host.colour_noise.map(|(_, n)| n);
    let (_, black) = *host.black_noise.get_or_insert_with(|| (plan.black_key, lightcraft_pipeline::black_noise(src, info, plan)));
    let (w, h) = (plan.w, plan.h);
    let n = w * h;
    let s = &*plan.settings;
    let img = if lightcraft_pipeline::lin_needs_cpu(s, info) {
        // defringe / spot removal / local tone mapping: CPU
        let mut img = match host.sampled.take() {
            Some(i) => i,
            None => cx.read_rgb(sampled, w, h),
        };
        lightcraft_pipeline::lin_cpu_around(&mut img, info, plan, Some(src), black);
        cx.gpu.upload(rgb_words(&img))
    } else {
        let out = cx.gpu.buffer(n * 3);
        cx.white_balance(n, local::balance_for(info, s), plan.signed_nr, sampled, &out);
        if plan.eyes.is_empty() {
            out
        } else {
            let mut p = vec![w as u32, plan.eyes.len() as u32];
            p.extend(plan.eyes.iter().flat_map(|e| e.words()).map(f32::to_bits));
            let eyed = cx.gpu.buffer(n * 3);
            map(cx, "redeye_k", n, &p, [Some(&out), None, None], &eyed);
            eyed
        }
    };
    let img = denoise(cx, img, plan, colour_noise.as_ref());
    // (the signed samples process V20 keeps end with the joint colour noise reduction)
    let img = if plan.signed_nr {
        let out = cx.gpu.buffer(n * 3);
        map(cx, "clamp_rgb_k", n, &[], [Some(&img), None, None], &out);
        out
    } else {
        img
    };
    // (Depth Map, Relight and Lens Blur: on the CPU)
    if lightcraft_pipeline::has_after_denoise(plan) {
        let mut cpu = cx.read_rgb(&img, w, h);
        lightcraft_pipeline::after_denoise(&mut cpu, plan, draft);
        cx.gpu.upload(rgb_words(&cpu))
    } else {
        img
    }
}

/// Noise reduction (`local::denoise`). `colour_noise`: the whole frame's noise model for the joint colour NR of
/// process V7 on (`lightcraft_pipeline::colour_noise`; `None`: measured on the image), which runs on the device
/// (`crate::nrcj`) and, where that declines (an image under 3 px a side, `LIGHTCRAFT_NR_JOINT_CPU=1`), on the CPU.
fn denoise(cx: &mut Cx<'_>, img: Buf, plan: &Plan<'_>, colour_noise: Option<&lightcraft_pipeline::nrc_joint::JointNoise>) -> Buf {
    let (w, h) = (plan.w, plan.h);
    let n = w * h;
    let s = &*plan.settings;
    let (lum, col) = local::nr_params(s, plan.detail_scale);
    let joint = col.is_some() && local::joint_colour_nr(s);
    let col = if joint { None } else { col };
    let mut img = img;
    if let Some(nr) = lum {
        let l = cx.gpu.buffer(n);
        // (the guide of the clamped pixel: `local::apply_luminance`)
        map(cx, "log_lum_pos_k", n, &[], [Some(&img), None, None], &l);
        let f = guided(cx, &l, w, h, nr.sigma, nr.eps);
        let out = cx.gpu.buffer(n * 3);
        map(cx, "nr_lum", n, &[nr.k.to_bits()], [Some(&img), Some(&l), Some(&f)], &out);
        img = out;
    }
    if let Some(nr) = col {
        let chroma = cx.gpu.buffer(n * 3);
        map(cx, "chroma_k", n, &[], [Some(&img), None, None], &chroma);
        let b = gaussian(cx, &chroma, w, h, 3, nr.sigma);
        let out = cx.gpu.buffer(n * 3);
        map(cx, "nr_col", n, &[nr.t.to_bits()], [Some(&img), Some(&chroma), Some(&b)], &out);
        img = out;
    }
    if joint && let Some(p) = local::nrc_params(s, plan.detail_scale) {
        let d = &s.detail;
        let (detail, amount) = ((d.nr_color_detail / 100.0) as f32, (d.nr_color / 100.0) as f32);
        match crate::nrcj::denoise(cx, &img, (w, h), &p, (detail, amount), colour_noise) {
            Some(out) => img = out,
            None => {
                let mut cpu = cx.read_rgb(&img, w, h);
                lightcraft_pipeline::nrc_joint::denoise(&mut cpu, &p, detail, amount, colour_noise);
                img = cx.gpu.upload(rgb_words(&cpu));
            }
        }
    }
    img
}

/// The planes the per-pixel stage reads.
struct Prep {
    log_l: Arc<Buf>,
    base: Arc<Buf>,
    clarity: Option<Arc<Buf>>,
    texture: Option<Arc<Buf>>,
    /// Capture sharpening (process V3) and its blur.
    sharpen: Option<(local::Capture, Arc<Buf>)>,
    dark: Option<Arc<Buf>>,
    /// Blurred chromaticity (local Moiré / Noise).
    chroma: Option<Arc<Buf>>,
    air: f32,
}

/// The spatial planes (`local::prepare`), reusing those in `planes`.
fn prepare(cx: &mut Cx<'_>, lin: &Buf, plan: &Plan<'_>, req: &RenderRequest, planes: &mut Planes) -> Prep {
    let (w, h) = (plan.w, plan.h);
    let n = w * h;
    let sig = local::plane_sigmas(&plan.settings, plan.px_per_long, req.quality, plan.lr_tone);
    let log_l = match &planes.log_l {
        Some(b) => b.clone(),
        None => {
            let l = cx.gpu.buffer(n);
            map(cx, "log_lum_k", n, &[], [Some(lin), None, None], &l);
            let b = Arc::new(l);
            planes.log_l = Some(b.clone());
            b
        }
    };
    // a window on Apple ProRAW reads Highlights / Shadows' neighbourhood from the whole frame
    let whole = plan.frame_context.as_ref().zip(plan.frame.view).filter(|_| sig.base_gaussian);
    let base = match (sig.base.zip(sig.base_key(&plan.settings)), whole) {
        (Some((_, key)), Some((ctx, view))) => plane_at(&mut planes.base, key, || cx.gpu.upload(&local::context_window(ctx, view, w, h).data)),
        (Some((sg, key)), None) if sig.base_gaussian => plane_at(&mut planes.base, key, || gaussian(cx, &log_l, w, h, 1, sg)),
        (Some((sg, key)), None) => {
            plane_at(&mut planes.base, key, || tone_base(cx, &log_l, w, h, sg, sig.base_detail, local::base_keeps_gaps(&plan.settings), plan.origin))
        }
        (None, _) => log_l.clone(),
    };
    let clarity = sig.clarity.map(|sg| plane_at(&mut planes.clarity, sg.to_bits(), || guided_fast(cx, &log_l, w, h, sg, local::CLARITY_EPS)));
    let texture = sig.texture.map(|sg| plane_at(&mut planes.texture, sg.to_bits(), || gaussian(cx, &log_l, w, h, 1, sg)));
    let sharpen = local::capture_sharpen(&plan.settings, plan.detail_scale)
        .map(|c| (c, plane_at(&mut planes.sharpen, c.sigma.to_bits(), || gaussian(cx, &log_l, w, h, 1, c.sigma))));
    let (dark, air) = match sig.dark {
        None => (None, 1.0),
        Some(sg) => match &planes.dark {
            Some((k, d, air)) if *k == local::dark_key(sg, sig.dark_patch) => (Some(d.clone()), *air),
            _ => {
                let d0 = cx.gpu.buffer(n);
                map(cx, "dark_k", n, &[], [Some(lin), None, None], &d0);
                let d0 = min_hv(cx, d0, w, h, sig.dark_patch);
                let d = gaussian(cx, &d0, w, h, 1, sg);
                // airlight: a percentile of every 7th value, as on the CPU
                let m = n.div_ceil(local::AIRLIGHT_STEP);
                let sub = cx.gpu.buffer(m);
                map(cx, "subsample", m, &[local::AIRLIGHT_STEP as u32], [Some(&d), None, None], &sub);
                let air = local::airlight_of(cx.read(&sub, m));
                cx.flush();
                let b = Arc::new(d);
                planes.dark = Some((local::dark_key(sg, sig.dark_patch), b.clone(), air));
                (Some(b), air)
            }
        },
    };
    let chroma = sig.chroma.map(|sg| {
        plane_at(&mut planes.chroma, sg.to_bits(), || {
            let ch = cx.gpu.buffer(n * 3);
            map(cx, "chroma_k", n, &[], [Some(lin), None, None], &ch);
            gaussian(cx, &ch, w, h, 3, sg)
        })
    });
    Prep { log_l, base, clarity, texture, sharpen, dark, chroma, air }
}

/// Most brush dabs the mask kernel evaluates per pixel (more: the CPU rasterizes the brush).
const MAX_DABS: usize = 4096;

/// The brush kernel and its data: 12-word stroke headers followed by dab records. Each dab
/// stores x, y and flow, followed by radius and hard core if any stroke has varying pressure.
fn brush_aux(dabs: &[BrushDabs], erase: bool) -> (&'static str, Vec<f32>) {
    const STROKE_WORDS: usize = 12;
    let varying = dabs.iter().any(|d| d.pressure.windows(2).any(|p| p[0] != p[1]));
    let (kernel, stride) = if varying { ("shape_pressure", 5) } else { ("shape", 3) };
    let mut aux = vec![0.0; STROKE_WORDS * dabs.len()];
    for (k, d) in dabs.iter().enumerate() {
        let off = aux.len();
        let (radius, core, _) = d.dab(0);
        aux.reserve(stride * d.dabs.len());
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for (i, q) in d.dabs.iter().enumerate() {
            // The nominal radius bounds every pressed dab.
            (x0, y0, x1, y1) = (x0.min(q.x - d.r), y0.min(q.y - d.r), x1.max(q.x + d.r), y1.max(q.y + d.r));
            let (r, hard, flow) = d.dab(i);
            aux.extend([q.x as f32, q.y as f32, flow]);
            if varying {
                aux.extend([r as f32, hard as f32]);
            }
        }
        let header = &mut aux[STROKE_WORDS * k..STROKE_WORDS * (k + 1)];
        header.copy_from_slice(&[
            off as f32,
            d.dabs.len() as f32,
            radius as f32,
            core as f32,
            d.density,
            (erase && d.erase) as u8 as f32,
            x0 as f32,
            y0 as f32,
            x1 as f32,
            y1 as f32,
            d.auto as u8 as f32,
            d.feather_by_stroke as u8 as f32,
        ]);
    }
    (kernel, aux)
}

/// How [`guided_cross`] combines the filtered plane with its input.
#[derive(Clone, Copy)]
enum Combine {
    /// The larger of the two (Auto Mask strokes).
    Max,
    /// The input moved towards the filtered plane by this much (Refine Edges).
    Mix(f32),
}

/// Cross guided filter (`masks::guided_cross`) of `p` steered by `guide`, combined with `p`.
#[allow(clippy::too_many_arguments)]
fn guided_cross(cx: &mut Cx<'_>, guide: &Buf, p: &Buf, w: usize, h: usize, sigma: f32, eps: f32, how: Combine) -> Buf {
    let n = w * h;
    let (m0, m1) = (cx.gpu.buffer(2 * n), cx.gpu.buffer(2 * n));
    map(cx, "xguided_pre", n, &[0], [Some(guide), Some(p), None], &m0);
    map(cx, "xguided_pre", n, &[1], [Some(guide), Some(p), None], &m1);
    let (b0, b1) = (gaussian(cx, &m0, w, h, 2, sigma), gaussian(cx, &m1, w, h, 2, sigma));
    let ab = cx.gpu.buffer(2 * n);
    map(cx, "xguided_ab", n, &[eps.to_bits()], [Some(&b0), Some(&b1), None], &ab);
    let ab = gaussian(cx, &ab, w, h, 2, sigma);
    let q = cx.gpu.buffer(n);
    let mode = match how {
        Combine::Max => [0, 0],
        Combine::Mix(k) => [1, k.to_bits()],
    };
    map(cx, "xguided_apply", n, &mode, [Some(guide), Some(&ab), Some(p)], &q);
    q
}

/// Evaluate the masks (`lightcraft_pipeline::masks::evaluate`): their alpha planes (concatenated,
/// followed by the blurred chromaticity when local Moiré / Noise need it) and their adjustment
/// terms. Shapes without a kernel (Sky, Subject, …) run on the CPU. A mask whose alpha `alphas`
/// holds (same [`alpha_key`]) is copied from there; `alphas` keeps this render's.
fn masks(
    cx: &mut Cx<'_>,
    lin: &Buf,
    prep: &Prep,
    plan: &Plan<'_>,
    host: &mut Host,
    alphas: &mut AlphaCache<Buf>,
) -> (Option<Buf>, Vec<[f32; MASK_TERMS]>) {
    use lightcraft_develop::{MaskOp, MaskShape};
    let s = &*plan.settings;
    let list: Vec<_> = lightcraft_pipeline::masks::evaluated(&s.masks, &plan.frame, plan.w, plan.h).collect();
    let old = alphas.take(plan.mattes.as_ref());
    if list.is_empty() {
        return (None, Vec::new());
    }
    let keys = AlphaKeys { geo: plan.geo, image: plan.lin_key };
    // (each alpha spread by the photo's Blur, which `lin` has had: on the CPU, as the CPU renderer spreads it)
    let spread = lightcraft_pipeline::mask_spread(plan);
    let mut used = Vec::with_capacity(list.len());
    let (w, h) = (plan.w, plan.h);
    let n = w * h;
    let frame = &plan.frame;
    let ev = s.light.exposure as f32;
    let long = frame.ow.max(frame.oh);
    let [a, b, c, d, e, f] = frame.out_to_norm(w, h).0;
    let (kx, ky) = (frame.ow / long, frame.oh / long);
    let aff = [a * kx, b * ky, c * kx, d * ky, e * kx, f * ky].map(|v| (v as f32).to_bits());
    let alpha = cx.zeroed(n * list.len() + if prep.chroma.is_some() { 3 * n } else { 0 });
    if let Some(ch) = &prep.chroma {
        cx.copy_into(ch, &alpha, n * list.len());
    }
    let comp_plane = cx.gpu.buffer(n);
    for (mi, m) in list.iter().enumerate() {
        let key = alpha_key(m, keys, ev);
        let key = spread.as_ref().map_or(key, |s| s.keyed(key));
        if let Some((_, b)) = old.iter().find(|(k, _)| *k == key) {
            cx.copy_into(b, &alpha, mi * n);
            used.push((key, b.clone()));
            continue;
        }
        // its coordinates on the photo before the warp (`masks::evaluate_one`): through a lens or
        // perspective warp the kernels' affine positions don't hold, so its shapes run on the CPU
        let mframe = plan.frame.for_mask(m.on_photo);
        let frame = &*mframe;
        let warped = frame.mask_warp().is_some();
        let mut first = true;
        for comp in &m.components {
            let op = match comp.op {
                _ if first => 0u32,
                MaskOp::Add => 1,
                MaskOp::Subtract => 2,
                MaskOp::Intersect => 3,
            };
            first = false;
            let mut p = vec![w as u32, h as u32, 0, comp.invert as u32];
            p.extend_from_slice(&aff);
            let f32s = |v: &[f64]| v.iter().map(|x| (*x as f32).to_bits()).collect::<Vec<u32>>();
            let mut aux: Vec<f32> = Vec::new();
            let mut shape_kernel = "shape";
            let mut own: Option<Buf> = None;
            // a part that follows the photo's depth has no kernel here: the CPU's is the reference
            let follows = comp.follows().is_some() && plan.mattes.as_deref().is_some_and(|m| m.depth().is_some());
            let kind = match &comp.shape {
                _ if warped || follows => None,
                MaskShape::Linear { start, end } => {
                    let (a, b) = (frame.norm_to_long(*start), frame.norm_to_long(*end));
                    let d = b - a;
                    p.extend(f32s(&[a.x, a.y, d.x, d.y, d.dot(d).max(1e-12)]));
                    Some(0)
                }
                MaskShape::Radial { center, rx, ry, angle, feather, invert, roundness } => {
                    let c = frame.norm_to_long(*center);
                    let (sn, co) = (-angle.to_radians()).sin_cos();
                    p.extend(f32s(&[c.x, c.y, co, sn, rx.max(1e-6), ry.max(1e-6), (*feather / 100.0).clamp(0.0, 1.0)]));
                    p.push(*invert as u32);
                    // Roundness below 100: core, scale (0: the ellipse), mu and where the fade starts
                    let q = lightcraft_develop::radial::RadialFade::new(*roundness, *feather);
                    p.extend(f32s(&q.map_or([0.0; 4], |q| [q.core, q.scale, q.mu, q.start])));
                    Some(1)
                }
                MaskShape::LuminanceRange { lo, hi, lo_feather, hi_feather } => {
                    p.extend(f32s(&[*lo, *hi, lo_feather.max(1e-3), hi_feather.max(1e-3)]));
                    p.push(ev.to_bits());
                    Some(2)
                }
                MaskShape::ColorRange { samples, refine } => {
                    let tol = lightcraft_pipeline::masks::color_range_tolerance(*refine);
                    p.extend([tol.to_bits(), ev.exp2().to_bits(), samples.len() as u32]);
                    aux.extend(samples.iter().flat_map(|s| s.map(|v| v as f32)));
                    Some(3)
                }
                MaskShape::Brush { strokes } => {
                    // The kernel takes at most MAX_DABS across the whole mask, so no more than that (plus one, to tell "at
                    // it" from "past it") is ever built: each stroke may otherwise construct two million dabs before the sum
                    // below rejects them all (#1520).
                    let mut room = MAX_DABS + 1;
                    let dabs: Vec<_> = strokes
                        .iter()
                        .map(|st| {
                            let d = lightcraft_pipeline::masks::brush_dabs_within(st, frame, w, h, room);
                            room -= d.dabs.len().min(room);
                            d
                        })
                        .collect();
                    // pen tilt shapes a dab beyond what the kernel's records hold: the CPU rasterizes such a brush
                    if dabs.iter().map(|d| d.dabs.len()).sum::<usize>() > MAX_DABS || dabs.iter().any(|d| !d.tilt.is_empty()) {
                        None
                    } else if dabs.iter().any(|d| d.auto) {
                        // Auto Mask: stroke by stroke (each one refined before it's combined)
                        let brush = cx.zeroed(n);
                        let stroke = cx.gpu.buffer(n);
                        for d in &dabs {
                            let mut q = p.clone();
                            q[2] = 4;
                            q[3] = 0;
                            q.push(1);
                            let (kernel, aux) = brush_aux(std::slice::from_ref(d), false);
                            let aux = cx.gpu.upload(&aux);
                            cx.run(kernel, &q, &[Some(lin), Some(&prep.log_l), Some(&aux), Some(&stroke), Some(&brush)], groups2(w, h, [16, 16]));
                            let refined = d.auto.then(|| {
                                let (sigma, eps) = lightcraft_pipeline::masks::auto_refine(d.r);
                                guided_cross(cx, &prep.log_l, &stroke, w, h, sigma, eps, Combine::Max)
                            });
                            let op = if d.erase { 2 } else { 1 };
                            cx.run(
                                "combine",
                                &[n as u32, 0, 0, op],
                                &[None, None, None, Some(refined.as_ref().unwrap_or(&stroke)), Some(&brush)],
                                groups1(n),
                            );
                        }
                        if comp.invert {
                            cx.run("finalize", &[n as u32, 0, 0, 1, 1f32.to_bits()], &[None, None, None, Some(&stroke), Some(&brush)], groups1(n));
                        }
                        own = Some(brush);
                        None
                    } else {
                        p.push(dabs.len() as u32);
                        (shape_kernel, aux) = brush_aux(&dabs, true);
                        Some(4)
                    }
                }
                _ => None,
            };
            let plane = match kind {
                _ if own.is_some() => own,
                Some(k) => {
                    p[2] = k;
                    let aux = (!aux.is_empty()).then(|| cx.gpu.upload(&aux));
                    cx.run(shape_kernel, &p, &[Some(lin), Some(&prep.log_l), aux.as_ref(), Some(&comp_plane), Some(&alpha)], groups2(w, h, [16, 16]));
                    None
                }
                None => {
                    // no kernel: evaluate on the CPU
                    let mattes = plan.mattes.as_deref();
                    let mut v =
                        lightcraft_pipeline::depth_follow::component_alpha_without_guide(comp, frame, w, h, ev, mattes).unwrap_or_else(|| {
                            let (img, l) = host.mask_guide(cx, lin, &prep.log_l, w, h);
                            lightcraft_pipeline::depth_follow::component_alpha(comp, frame, w, h, img, l, ev, mattes)
                        });
                    if comp.invert {
                        v.data.iter_mut().for_each(|x| *x = 1.0 - *x);
                    }
                    Some(cx.gpu.upload(&v.data))
                }
            };
            let cbuf = plane.as_ref().unwrap_or(&comp_plane);
            let k = [n as u32, 0, mi as u32, op];
            cx.run("combine", &k, &[None, None, None, Some(cbuf), Some(&alpha)], groups1(n));
        }
        if m.refine > 0.0 {
            // Refine Edges (`masks::evaluate_one`): the combined alpha follows the photo's edges,
            // before the mask's invert and amount
            let k = (m.refine / 100.0).clamp(0.0, 1.0) as f32;
            let sigma = (0.04 * frame.output_long(w, h) as f32 * k).max(1.0);
            let plane = cx.slice(&alpha, mi * n, n);
            let refined = guided_cross(cx, &prep.log_l, &plane, w, h, sigma, 0.02, Combine::Mix(k.sqrt()));
            cx.copy_into(&refined, &alpha, mi * n);
        }
        let amt = (m.adjust.amount / 100.0) as f32;
        cx.run(
            "finalize",
            &[n as u32, 0, mi as u32, m.invert as u32, amt.to_bits()],
            &[None, None, None, Some(&comp_plane), Some(&alpha)],
            groups1(n),
        );
        if let Some(sp) = &spread {
            let drawn = cx.slice(&alpha, mi * n, n);
            let spread = sp.apply(&cx.read_plane(&drawn, w, h));
            if spread.data.len() == n {
                let b = cx.gpu.upload(&spread.data);
                cx.copy_into(&b, &alpha, mi * n);
            }
        }
        used.push((key, Arc::new(cx.slice(&alpha, mi * n, n))));
    }
    alphas.keep(plan.mattes.as_ref(), used);
    let terms = list.iter().map(|m| mask_terms(&m.adjust)).collect();
    (Some(alpha), terms)
}

/// Evaluate an overlay whose mask has no alpha in the visible mask buffer.
fn cpu_overlay_mask(cx: &mut Cx<'_>, lin: &Buf, prep: &Prep, plan: &Plan<'_>, host: &mut Host, m: &lightcraft_develop::Mask) -> Plane {
    let (w, h) = (plan.w, plan.h);
    let ev = plan.settings.light.exposure as f32;
    let mattes = plan.mattes.as_deref();
    cpu_masks::evaluate_one_without_guide(m, &plan.frame, w, h, ev, mattes).unwrap_or_else(|| {
        let (img, l) = host.mask_guide(cx, lin, &prep.log_l, w, h);
        cpu_masks::evaluate_one(m, &plan.frame, w, h, img, l, ev, mattes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_brush_alpha_matches_cpu() {
        use lightcraft_develop::{BrushStroke, Mask, MaskComponent, MaskOp, MaskShape, Process};
        use lightcraft_geom::Point;
        use lightcraft_pipeline::masks::evaluate_one;

        let _serial = crate::DEVICE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(gpu) = crate::device() else {
            let why = crate::unavailable_reason().unwrap_or_default();
            assert!(!why.contains("kernels failed to build"), "{why}");
            return lightcraft_testkit::skip!(Gpu, "no GPU adapter");
        };
        let _scope = crate::ctx::RenderScope::new(gpu);
        let (w, h) = (64, 32);
        // A synthetic colour and luminance edge across the brush path for Auto Mask.
        let img = Rgb32f::from_fn(w, h, |x, _| if x < 35 { [0.10, 0.12, 0.18] } else { [0.36, 0.31, 0.22] });
        let log_l = img.map(local::log_lum);
        let lin = gpu.upload(rgb_words(&img));
        let req = RenderRequest::fit(w, h);
        let paint = BrushStroke {
            points: vec![Point::new(0.125, 0.46875), Point::new(0.375, 0.46875), Point::new(0.875, 0.46875)],
            pressure: vec![0.0, 1.0, 0.25],
            size: 0.125,
            feather: 70.0,
            flow: 42.0,
            density: 75.0,
            ..Default::default()
        };
        let erase = BrushStroke {
            points: vec![Point::new(0.3125, 0.5625), Point::new(0.5625, 0.5625)],
            pressure: vec![0.8, 0.2],
            erase: true,
            ..paint.clone()
        };
        let mouse = BrushStroke { points: vec![Point::new(0.375, 0.6875), Point::new(0.75, 0.6875)], pressure: Vec::new(), ..paint.clone() };
        let auto = BrushStroke { auto_mask: true, ..paint.clone() };
        let fixed = BrushStroke { pressure: vec![0.6; 3], ..paint.clone() };
        for process in [Process::V15, Process::V16, Process::V17] {
            let s = DevelopSettings {
                process: process.version(),
                masks: [
                    vec![paint.clone(), mouse.clone()],
                    vec![paint.clone(), mouse.clone(), erase.clone()],
                    vec![auto.clone(), mouse.clone(), erase.clone()],
                    vec![fixed.clone()],
                ]
                .into_iter()
                .enumerate()
                .map(|(id, strokes)| Mask {
                    id: id as u32,
                    components: vec![MaskComponent { name: None, op: MaskOp::Add, invert: false, shape: MaskShape::Brush { strokes }, depth: None }],
                    ..Default::default()
                })
                .collect(),
                ..Default::default()
            };
            let plan = lightcraft_pipeline::plan(&img, &SourceInfo::default(), &s, &req);
            let mut cx = Cx::new(gpu);
            let prep = prepare(&mut cx, &lin, &plan, &req, &mut Planes::default());
            let mut host = Host::default();
            let (alpha, _) = masks(&mut cx, &lin, &prep, &plan, &mut host, &mut AlphaCache::default());
            assert!(host.lin.is_none() && host.log_l.is_none(), "{process:?} read back inputs for CPU mask evaluation");
            let got: Vec<f32> = cx.read(&alpha.expect("brush alpha buffer"), w * h * s.masks.len());
            let planes = got.chunks_exact(w * h);
            assert_eq!(planes.len(), s.masks.len());
            for (m, plane) in s.masks.iter().zip(planes) {
                let want = evaluate_one(m, &plan.frame, w, h, &img, &log_l, 0.0, None);
                for (i, (&g, &c)) in plane.iter().zip(&want.data).enumerate() {
                    assert!((g - c).abs() < 2e-4, "{process:?}, mask {}, pixel {i}: GPU {g}, CPU {c}", m.id);
                }
            }
            assert!(got[..w * h].iter().zip(&got[w * h..2 * w * h]).any(|(&painted, &erased)| painted - erased > 0.01));
        }
    }

    #[test]
    fn source_matte_masks_match_cpu_without_a_host_guide() {
        use lightcraft_develop::{Mask, MaskComponent, MaskOp, MaskShape};
        use lightcraft_geom::Rect;
        use lightcraft_pipeline::masks::{MatteKind, Mattes};
        use lightcraft_pipeline::visualize::{MaskView, Overlay};
        use lightcraft_raster::Image;

        let _serial = crate::DEVICE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(gpu) = crate::device() else {
            let why = crate::unavailable_reason().unwrap_or_default();
            assert!(!why.contains("kernels failed to build"), "{why}");
            return lightcraft_testkit::skip!(Gpu, "no GPU adapter");
        };
        let _scope = crate::ctx::RenderScope::new(gpu);
        let src = Rgb32f::from_fn(64, 48, |x, _| if x < 28 { [0.10, 0.12, 0.18] } else { [0.36, 0.31, 0.22] });
        let mut mattes = Mattes::default();
        mattes.push(MatteKind::Sky, Image::from_fn(16, 12, |x, y| if 2 * y < x { 240 } else { 0 }));
        mattes.push(MatteKind::Skin, Image::from_fn(16, 12, |x, y| if x < 8 && y > 3 { 210 } else { 0 }));
        mattes.push(MatteKind::Hair, Image::from_fn(16, 12, |x, y| if x > 6 && y < 8 { 170 } else { 0 }));
        let info = SourceInfo { mattes: Some(Arc::new(mattes)), ..Default::default() };
        let people = |parts: &[&str]| MaskShape::People { person: 0, parts: parts.iter().map(ToString::to_string).collect() };
        let cases = [
            ("sky", MaskShape::Sky, false, false, false),
            ("subject", MaskShape::Subject, false, false, false),
            ("background", MaskShape::Background, true, false, false),
            ("person parts", people(&["Face Skin", "Hair"]), false, true, false),
            ("missing part", people(&["Teeth"]), false, false, true),
        ];
        for (label, shape, invert_component, invert_mask, needs_guide) in cases {
            let refine = if matches!(shape, MaskShape::Sky) { 35.0 } else { 0.0 };
            let visible = Mask {
                id: 1,
                invert: invert_mask,
                components: vec![MaskComponent { name: None, op: MaskOp::Add, invert: invert_component, shape, depth: None }],
                ..Default::default()
            };
            let hidden = Mask { id: 2, visible: false, refine, ..visible.clone() };
            let mut s = DevelopSettings { orientation: Orientation::Rotate90, masks: vec![visible, hidden], ..Default::default() };
            s.crop.geometry.rect = Rect::new(0.08, 0.13, 0.86, 0.9);
            s.crop.geometry.angle = 4.0;
            s.geometry.horizontal = 12.0;
            let mut req = RenderRequest::fit(48, 64);
            req.overlay = Overlay::Mask { id: 2, view: MaskView::WhiteOnBlack, color: [0; 3], opacity: 100 };
            let plan = lightcraft_pipeline::plan(&src, &info, &s, &req);
            assert!(plan.frame.for_mask(true).mask_warp().is_some());
            let (w, h) = (plan.w, plan.h);
            let img = plan.frame.sample(&src, w, h);
            let log_l = img.map(local::log_lum);
            let lin = gpu.upload(rgb_words(&img));
            let mut cx = Cx::new(gpu);
            let prep = prepare(&mut cx, &lin, &plan, &req, &mut Planes::default());

            let mut host = Host::default();
            let (alpha, _) = masks(&mut cx, &lin, &prep, &plan, &mut host, &mut AlphaCache::default());
            assert_eq!((host.lin.is_some(), host.log_l.is_some()), (needs_guide, needs_guide), "{label}, visible");
            let visible_alpha: Vec<f32> = cx.read(&alpha.expect("visible alpha buffer"), w * h);
            let mut host = Host::default();
            let hidden = req.overlay.mask(&plan.settings).expect("hidden overlay mask");
            let hidden_alpha = cpu_overlay_mask(&mut cx, &lin, &prep, &plan, &mut host, hidden);
            let needs_guide = needs_guide || refine > 0.0;
            assert_eq!((host.lin.is_some(), host.log_l.is_some()), (needs_guide, needs_guide), "{label}, overlay");
            for (m, got) in [(&plan.settings.masks[0], &visible_alpha), (hidden, &hidden_alpha.data)] {
                let want = cpu_masks::evaluate_one(m, &plan.frame, w, h, &img, &log_l, 0.0, info.mattes.as_deref());
                for (i, (&g, &c)) in got.iter().zip(&want.data).enumerate() {
                    assert!((g - c).abs() < 2e-4, "{label}, mask {}, pixel {i}: GPU {g}, CPU {c}", m.id);
                }
            }
        }
    }

    #[test]
    fn oversized_auxiliary_binding_skips_band_preparation() {
        if !crate::available() {
            lightcraft_testkit::skip!(Gpu, "no GPU adapter");
            return;
        }
        let src = Arc::new(Rgb32f::from_fn(512, 343, |_, _| [0.2; 3]));
        let info = SourceInfo::default();
        let mut s = DevelopSettings::default();
        s.grain.amount = 25.;
        let req = RenderRequest::fit(512, 343);
        let before = BAND_PREPARATIONS.get();
        crate::inject_fault(crate::Fault::Limit(1 << 20));
        let result = crate::try_render(&src, &info, &s, &req, None);
        assert!(matches!(result, Err(crate::Fallback::Failed(ref why)) if why.contains("exceeds")), "{:?}", result.err());
        assert_eq!(BAND_PREPARATIONS.get(), before);
        s.grain.amount = 0.;
        crate::inject_fault(crate::Fault::Limit(1 << 20));
        assert!(crate::try_render(&src, &info, &s, &req, None).is_ok());
        assert_eq!(BAND_PREPARATIONS.get(), before + 1);
    }

    #[test]
    fn missing_final_storage_band_invalidates_the_whole_render() {
        if !crate::available() {
            lightcraft_testkit::skip!(Gpu, "no GPU adapter");
            return;
        }
        // 1 MiB fits 170 RGB rows. Two complete bands precede the last three rows.
        let _limit = crate::ctx::LimitOverride::new(1 << 20);
        let src = Arc::new(Rgb32f::from_fn(512, 343, |_, _| [0.2; 3]));
        let info = SourceInfo::default();
        let s = DevelopSettings::default();
        // (8-bit renders only: a float HDR one this large is the CPU's)
        let req = RenderRequest::fit(512, 343);
        crate::inject_fault(crate::Fault::DropWork);
        let result = crate::try_render(&src, &info, &s, &req, None);
        crate::reset_failures();
        assert!(
            matches!(result, Err(crate::Fallback::Failed(ref why)) if why.contains("1536 of 1536 pixels unwritten in rows 340..343 of the 512×343 image")),
            "{:?}",
            result.err()
        );
        assert!(crate::try_render(&src, &info, &s, &req, None).is_ok());
    }

    #[test]
    fn an_unwritten_pixel_outside_the_histogram_grid_is_counted() {
        let _serial = crate::DEVICE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(gpu) = crate::device() else { return lightcraft_testkit::skip!(Gpu, "no GPU adapter") };
        let _scope = crate::ctx::RenderScope::new(gpu);
        let (w, h) = (1001, 1001);
        let mut pixels = vec![u32::from_le_bytes([32, 64, 128, 255]); w * h];
        // A frame over one megapixel is sampled every other row and column, skipping (1, 1).
        pixels[w + 1] = 0;
        let out = gpu.upload(&pixels);
        let step = Histogram::srgb8_step(w * h);
        assert_eq!(step, 2);
        let mut cx = Cx::new(gpu);
        let hist = hist8(&mut cx, &out, (w, h), (0, 0, w, h), step);
        let counts: Vec<u32> = cx.read(&hist, HIST_WORDS);
        assert_eq!(counts.get(4 * Histogram::BINS), Some(&1), "unwritten pixels");
        assert_eq!(counts.iter().take(Histogram::BINS).sum::<u32>(), 501 * 501, "sampled pixels");
        assert!(written(1, w * h, None).is_none());
        assert_eq!(crate::ctx::take_failure().map(|f| f.kind), Some(FailKind::Incomplete));
    }

    /// The tiled median kernels select exactly what the CPU's sorted window does: edge tiles,
    /// planes smaller than a tile or a window, every radius and many ties.
    #[test]
    fn median_matches_cpu_bit_for_bit() {
        // (creating the device writes the crash sentinel another test swaps out)
        let _serial = crate::DEVICE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(gpu) = crate::device() else { return lightcraft_testkit::skip!(Gpu, "no GPU adapter") };
        let _scope = crate::ctx::RenderScope::new(gpu);
        let mut seed = 0x9e37_79b9_u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for (w, h) in [(1, 1), (2, 3), (5, 70), (70, 5), (63, 65), (130, 67), (200, 129)] {
            // a coarse level set gives ties; a smooth ramp and fine noise give distinct values
            let mut p = Plane::new(w, h);
            for (i, o) in p.data.iter_mut().enumerate() {
                let (x, y) = (i % w, i / w);
                *o = match (next() % 3, next()) {
                    (0, v) => (v % 7) as f32 * 0.5 - 2.0,
                    (1, v) => (x + 2 * y) as f32 * 0.01 + (v % 100) as f32 * 1e-4,
                    (_, v) => (v % 10_000) as f32 * 1e-3 - 5.0,
                };
            }
            let src = gpu.upload(&p.data);
            for r in 1..=local::BASE_DETAIL_MAX {
                let mut cx = Cx::new(gpu);
                let out = median_hv(&mut cx, &src, w, h, r);
                let got: Vec<f32> = cx.read(&out, w * h);
                let want = local::median_hv(&p, r);
                let bad = got.iter().zip(&want.data).position(|(g, c)| g.to_bits() != c.to_bits());
                assert!(bad.is_none(), "{w}×{h} r={r}: pixel {bad:?}");
            }
        }
    }

    #[test]
    fn coverage_mask_matches_per_pixel_decision() {
        use lightcraft_develop::{EmbeddedLens, EmbeddedWarp};
        let lens = EmbeddedLens {
            warp: Some(EmbeddedWarp {
                planes: [[1.0, -0.03, 0.01, 0.0, 0.001, -0.002]; 3],
                center: lightcraft_geom::Point::new(0.52, 0.48),
                radius: 0.6,
            }),
            vignette: None,
            ..Default::default()
        };
        let mut s = DevelopSettings::default();
        s.optics.lens_profile = true;
        s.optics.distortion = -40.0;
        s.geometry.horizontal = -15.0;
        s.geometry.rotate = 3.0;
        for orientation in [Orientation::Normal, Orientation::Rotate270] {
            s.orientation = orientation;
            let f = lightcraft_pipeline::geometry::Frame::with_lens(900, 600, &s, true, Some(&lens));
            let wp = f.warp.as_ref().expect("warp");
            // widths that do and don't fill the last word; heights that do and don't fill the last band
            for (w, h) in [f.fit(700, 700), (333, 221), (64, 16), (1, 1)] {
                let o2t = f.out_to_oriented(w, h);
                let mask = coverage_mask(wp, &o2t, w, h);
                let words = w.div_ceil(32);
                assert_eq!(mask.len(), words * h);
                for y in 0..h {
                    for x in 0..w {
                        let bit = mask[y * words + x / 32] >> (x % 32) & 1 == 1;
                        assert_eq!(bit, wp.covers(&o2t, x, y), "{orientation:?} {w}x{h}: pixel {x},{y}");
                    }
                    let pad = mask[y * words + words - 1] >> (w % 32);
                    assert!(w.is_multiple_of(32) || pad == 0, "padding bits set");
                }
            }
        }
    }

    /// The perspective horizon in view: its denominator is exactly 0 on output row 75 (clamped to 1e-300) and
    /// changes sign there, so the blocks around it are undecided (clamp, and division by a range that may hold
    /// zero) and are decided per pixel, while blocks clear of it are filled at once.
    #[test]
    fn coverage_mask_with_the_horizon_in_view() {
        use lightcraft_geom::{Affine, Homography};
        let (w, h) = (900, 600);
        let mut wp = lightcraft_pipeline::optics::Warp::identity(w as f64, h as f64);
        // centred coordinates: v = (y − 300) / 450, denominator 2·v + m8, exactly 0 at y = 75.5
        let m8 = -((75.5 - 300.0) / 450.0 * 2.0);
        wp.persp_inv = Homography([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 2.0, m8]);
        wp.persp = wp.persp_inv.inverse().expect("invertible");
        let o2t = Affine::IDENTITY;
        assert_eq!(wp.block_coverage(&o2t, 0, 32, 64, 80), None, "the block holding the horizon");
        assert_eq!(wp.block_coverage(&o2t, 0, 32, 0, 16), Some(false), "beyond the horizon");
        assert_eq!(wp.block_coverage(&o2t, 448, 480, 288, 304), Some(true), "the centre");
        let mask = coverage_mask(&wp, &o2t, w, h);
        let words = w.div_ceil(32);
        let mut covered = 0;
        for y in 0..h {
            for x in 0..w {
                let bit = mask[y * words + x / 32] >> (x % 32) & 1 == 1;
                assert_eq!(bit, wp.covers(&o2t, x, y), "pixel {x},{y}");
                covered += bit as usize;
            }
        }
        assert!(covered > 0 && covered < w * h, "{covered} px covered");
    }

    /// The blur against `lightcraft_raster::blur::gaussian`: widths that do and don't fill the last
    /// workgroup, windows wider than the image, 1, 2 (as two planes) and 3 channels, and the transposed
    /// path of wide radii (sizes that don't fill the 16×16 transpose tiles, tall and wide).
    #[test]
    fn gaussian_matches_cpu() {
        use lightcraft_raster::blur;
        let Some(gpu) = crate::device() else { return };
        let _scope = crate::ctx::RenderScope::new(gpu);
        let v = |x: usize, y: usize, c: usize| ((x * 7 + y * 13 + c * 5) % 17) as f32 / 16.0 + if x % 61 < 3 { 2.0 } else { 0.0 };
        for (w, h) in [(1000, 5), (257, 3), (5, 4), (1, 9), (300, 70), (70, 300)] {
            for sigma in [0.8f32, 2.0, 4.5, 30.0, 250.0, 1000.0] {
                let planes: Vec<Plane> = (0..3).map(|c| Plane::from_fn(w, h, |x, y| v(x, y, c))).collect();
                let want: Vec<Plane> = planes.iter().map(|p| blur::gaussian(p, sigma)).collect();
                for nc in [1, 2, 3] {
                    let words: Vec<f32> = (0..w * h).flat_map(|i| (0..nc).map(move |c| (i, c))).map(|(i, c)| planes[c].data[i]).collect();
                    let mut cx = Cx::new(gpu);
                    let src = gpu.upload(&words);
                    let out = gaussian(&mut cx, &src, w, h, nc, sigma);
                    let got: Vec<f32> = cx.read(&out, w * h * nc);
                    for (i, g) in got.iter().enumerate() {
                        let want = want[i % nc].data[i / nc];
                        assert!((g - want).abs() < 1e-5 * (1.0 + sigma / 10.0), "{w}×{h} nc={nc} sigma={sigma}: word {i} {g} vs {want}");
                    }
                }
            }
        }
    }

    /// A noisy linear picture for the joint colour NR: a gradient, a colour edge, an isoluminant line, colour specks
    /// (their luminance barely moves) and noise that grows with brightness.
    fn noisy_scene(w: usize, h: usize) -> Rgb32f {
        let mut seed = 0x2545_f491_u32;
        let mut uniform = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as f32 / u32::MAX as f32 - 0.5
        };
        let mut img = Rgb32f::new(w, h);
        for (i, p) in img.data.iter_mut().enumerate() {
            let (x, y) = (i % w, i / w);
            let lum = 0.05 + 0.5 * x as f32 / w as f32;
            let mut c = if x > w / 2 { [lum * 1.4, lum * 0.7, lum * 0.5] } else { [lum * 0.6, lum * 1.1, lum * 0.8] };
            if y == h / 3 || y == h / 3 + 1 {
                c = [lum * 1.25, lum * 0.92, lum * 0.8];
            }
            // (four uniforms: variance 1/3, so a standard deviation of 0.02 · √lum, a variance of 4e-4 · lum as `model` says)
            let sigma = 0.02 * lum.sqrt() * 3f32.sqrt();
            for v in &mut c {
                *v += sigma * (uniform() + uniform() + uniform() + uniform());
            }
            *p = c;
        }
        for k in 1..7 {
            if let Some(p) = img.data.get_mut((h * k / 8) * w + w * k / 8) {
                p[0] += 0.2;
            }
        }
        img
    }

    /// The joint colour NR on the device against `nrc_joint::denoise`, on the same picture, parameters and noise model
    /// (given, or measured on the picture). Both run the same operations in the same order, on the same guide and
    /// weights; they differ in what the device's compiler does with a float expression (fused multiply-add, `exp` and
    /// `pow` to a few ulps) and in the box blur's running sums (`gaussian_matches_cpu` allows 1e-5). Every step is a
    /// continuous function of the last (the weights fade, the decisions fade in, the diffusion is a contraction), so
    /// these stay rounding (3e-7 on an Apple GPU): the bound is 5e-5, a sixth of one 8-bit sRGB step in linear light at the dark end (3e-4) and far below it above.
    /// Each case also runs in the smallest bands of rows the driver makes (`nrcj::band_shape`), which must give the
    /// whole picture's result: a halo too small for a step's reach is off by far more than rounding there.
    #[test]
    fn joint_colour_nr_matches_cpu() {
        let _serial = crate::DEVICE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(gpu) = crate::device() else { return lightcraft_testkit::skip!(Gpu, "no GPU adapter") };
        let _scope = crate::ctx::RenderScope::new(gpu);
        let model = lightcraft_pipeline::nrc_joint::JointNoise {
            model: local::NrcNoise { alpha: [4e-4; 3], beta: [1e-6; 3] },
            ymax: [0.6; 3],
            tolerance: 1.0,
        };
        let (mut worst_overall, mut banded_cases) = (0.0f32, 0);
        // sizes that do and don't fill a workgroup, rows and columns a few pixels thick, just big enough for the brake,
        // and tall enough for several bands at every setting
        for (w, h) in [(211, 137), (96, 7), (7, 96), (5, 5), (4, 9), (48, 1100)] {
            for (amount, detail, smoothness) in [(25.0, 50.0, 0.0), (60.0, 0.0, 50.0), (100.0, 100.0, 100.0)] {
                let mut s = DevelopSettings::default();
                (s.detail.nr_color, s.detail.nr_color_detail, s.detail.nr_color_smoothness) = (amount, detail, smoothness);
                let params = local::nrc_params(&s, 1.0).expect("Color above 0");
                let (amount, detail) = ((amount / 100.0) as f32, (detail / 100.0) as f32);
                let plan = lightcraft_pipeline::nrc_joint::scale_plan(params.passes.last().map_or(0.0, |p| p.sigma), w, h);
                let (rows, _) = crate::nrcj::band_shape(w, h, crate::nrcj::halo(&plan), 1);
                banded_cases += usize::from(rows < h);
                let scene = noisy_scene(w, h);
                for noise in [Some(model), None] {
                    let mut cx = Cx::new(gpu);
                    let src = gpu.upload(rgb_words(&scene));
                    let out = crate::nrcj::denoise(&mut cx, &src, (w, h), &params, (detail, amount), noise.as_ref()).expect("the device runs it");
                    let whole: Vec<f32> = cx.read(&out, w * h * 3);
                    let out = crate::nrcj::denoise_in_bands(&mut cx, &src, (w, h), &params, (detail, amount), noise.as_ref(), 1)
                        .expect("the device runs it");
                    let banded: Vec<f32> = cx.read(&out, w * h * 3);
                    let mut want = scene.clone();
                    lightcraft_pipeline::nrc_joint::denoise(&mut want, &params, detail, amount, noise.as_ref());
                    let (mut worst, mut bands_off, mut changed) = (0.0f32, 0.0f32, 0.0f32);
                    for (((g, b), c), o) in whole.iter().zip(&banded).zip(want.data.iter().flatten()).zip(scene.data.iter().flatten()) {
                        worst = worst.max((g - c).abs()).max((b - c).abs());
                        bands_off = bands_off.max((b - g).abs());
                        changed = changed.max((c - o).abs());
                    }
                    eprintln!(
                        "joint NR {w}×{h} Color {amount} Detail {detail} measured: {}: worst {worst:.2e}, bands {bands_off:.2e} from whole (the CPU moved a value by up to {changed:.2e})",
                        noise.is_none()
                    );
                    // (a handful of pixels has no noise to fit: the stage then leaves the picture alone)
                    assert!(w * h < 1000 || changed > 1e-3, "{w}×{h}: the CPU stage hardly acted ({changed:.2e}), the check proves nothing");
                    assert!(
                        worst <= 5e-5,
                        "{w}×{h} Color {amount} Detail {detail} measured {}: the device is {worst:.2e} from the CPU",
                        noise.is_none()
                    );
                    assert!(bands_off <= 1e-5, "{w}×{h} Color {amount} Detail {detail}: in bands {bands_off:.2e} from the whole picture");
                    worst_overall = worst_overall.max(worst);
                }
            }
        }
        assert!(banded_cases >= 3, "only {banded_cases} case(s) ran in more than one band");
        eprintln!("joint NR: worst difference {worst_overall:.2e}");
    }

    /// What the device leaves to the CPU: a picture too small to measure the noise on (and so the stage's output is
    /// the CPU's, from the caller), and Color 0.
    #[test]
    fn joint_colour_nr_declines_what_the_cpu_does() {
        let _serial = crate::DEVICE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(gpu) = crate::device() else { return lightcraft_testkit::skip!(Gpu, "no GPU adapter") };
        let _scope = crate::ctx::RenderScope::new(gpu);
        let mut s = DevelopSettings::default();
        s.detail.nr_color = 25.0;
        let params = local::nrc_params(&s, 1.0).expect("Color above 0");
        let src = gpu.upload(&vec![0.5f32; 2 * 9 * 3]);
        let mut cx = Cx::new(gpu);
        assert!(crate::nrcj::denoise(&mut cx, &src, (2, 9), &params, (0.5, 0.25), None).is_none(), "2 px wide: no noise to measure");
        let src = gpu.upload(&vec![0.5f32; 40 * 30 * 3]);
        assert!(crate::nrcj::denoise(&mut cx, &src, (40, 30), &params, (0.5, 0.0), None).is_none(), "Color 0: nothing to do");
        assert!(crate::nrcj::denoise(&mut cx, &src, (40, 30), &params, (0.5, 0.25), None).is_some());
    }

    /// Kernel timings on a 24 MP plane: `cargo test --release -p lightcraft-gpu -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_kernels() {
        let Some(gpu) = crate::device() else { return };
        let _scope = crate::ctx::RenderScope::new(gpu);
        let (w, h) = (6000, 4000);
        eprintln!("{} ({:?})", gpu.info.name, gpu.info.backend);
        let src = gpu.upload(&vec![0.5f32; w * h * 3]);
        let time = |name: &str, f: &mut dyn FnMut(&mut Cx<'_>)| {
            let mut best = f64::MAX;
            for _ in 0..5 {
                let mut cx = Cx::new(gpu);
                cx.sync();
                let t = std::time::Instant::now();
                f(&mut cx);
                cx.sync();
                best = best.min(t.elapsed().as_secs_f64() * 1e3);
            }
            // a failed render records no more work (and the failure sticks to this thread): a
            // timing after one would measure nothing
            match crate::ctx::take_failure() {
                Some(f) => eprintln!("{name:<40} failed: {}", f.reason),
                None => eprintln!("{name:<40} {best:.1} ms"),
            }
        };
        for nc in [1, 2, 3] {
            let out = gpu.buffer(w * h * nc);
            // noise reduction's radii, Texture's and Dehaze's at 6000 px
            for r in [2, 8, 16, 32, 64, 120, 500, 2000] {
                for (k, horizontal) in [("box_h", true), ("box_v", false)] {
                    // (a wider `box_h` alone runs seconds on an iGPU, long enough for the driver to
                    // reset the device: what `gaussian`'s transposed passes avoid)
                    if horizontal && r > 120 {
                        continue;
                    }
                    time(&format!("{k} nc={nc} r={r}"), &mut |cx| box_pass(cx, horizontal, &src, &out, (w, h), nc, r));
                }
            }
            let t = gpu.buffer(w * h * nc);
            time(&format!("transpose nc={nc}"), &mut |cx| transpose(cx, &src, &t, (w, h), nc));
        }
        // sigma 120 is Dehaze at 6000 px
        for nc in [1, 3] {
            for sigma in [2.0f32, 8.0, 16.0, 32.0, 120.0, 500.0] {
                time(&format!("gaussian nc={nc} sigma={sigma}"), &mut |cx| drop(gaussian(cx, &src, w, h, nc, sigma)));
            }
        }
        time("gaussian nc=2 sigma=2", &mut |cx| drop(gaussian(cx, &src, w, h, 2, 2.0)));
        time("gaussian nc=3 sigma=4.5 (colour NR)", &mut |cx| drop(gaussian(cx, &src, w, h, 3, 4.5)));
        time("map log_lum", &mut |cx| {
            let o = cx.gpu.buffer(w * h);
            map(cx, "log_lum_k", w * h, &[], [Some(&src), None, None], &o);
        });
        time("guided sigma=1.75", &mut |cx| drop(guided(cx, &src, w, h, 1.75, 0.01)));
    }
}
