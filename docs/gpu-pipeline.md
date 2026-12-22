# GPU develop pipeline (M5.2)

The CPU pipeline (`crates/pipeline`) is the reference ("oracle"). `lightcraft-gpu` (`crates/gpu`, L3)
evaluates the same stages with wgpu compute shaders (WGSL) on Metal / Vulkan / DX12. Everything is
pure Rust (wgpu, naga); the drivers are the system's. No GL backend is compiled in.

CPU fast guided-filter allocation measurements and reproduction commands are documented in
[guided-filter-memory.md](guided-filter-memory.md). That optimization retains the full-size base
and does not change the GPU's coefficient buffers.

Upstream's process V4 (calibrated Contrast and Blacks on the camera-look path, [light-v3.md](light-v3.md)) is not
adopted here: V4 is this fork's dehaze change ([process-versions.md](process-versions.md)), and Contrast and Blacks stay
in the tone map on the CPU and the GPU.

Warped geometry uses a CPU-computed coverage bit mask for the source boundary.
The CPU reference evaluates that boundary in double precision; GPU float
rounding otherwise can turn a blank edge pixel into a photo pixel. The mask
uses one bit per output pixel (rows padded to 32 bits). Sampling and color
corrections remain on the GPU, and existing geometry stage caching reuses the
result. The mask is built per 32 × 16 block (`Warp::block_coverage`): the warp
formulas are written once, generic over `lightcraft_geom::Real`, and evaluated
with outward-rounded `Interval`s over the block. Those bounds enclose the f64
result of every pixel in the block, so a block whose bounds lie inside the
image edges (the same f64 comparisons, no margin), or beyond one of them, is
filled at once; only blocks across the edge, or whose bounds are undecided (a
perspective denominator that may vanish), evaluate each pixel (`Warp::covers`,
the framing chain `Warp::frame` the CPU resample uses too). The bits equal the
per-pixel decision. At 6000 × 4000 with lens warp + perspective the mask takes
~2.7 ms (32 threads; ~24.5 ms on one) instead of ~30 ms (~580 ms), and only
when warped geometry rebuilds.

## Lens Blur

The CPU prepares a circle of confusion for each pixel from the focus shape,
subject estimate, brushes or mask. Each active pass uploads that single float
plane. For a 24 MP global blur this transfers 96 MB instead of reading and
writing 288 MB of scene-linear RGB each way. A linear-stage cache hit skips
the pass entirely.

The GPU reuses one weighted grid to build four disc-filtered levels. The grids
follow the full image origin when the renderer zooms. A single pass samples
the two levels around each pixel’s blur strength and writes the result back
to the linear image. The strength plane takes 4 bytes per pixel, the weighted
grid takes 16 bytes per cell of the largest level, and the filtered levels
take 12 bytes per cell in total. These figures exclude the input, staging
buffers and pooled allocations.

Masks run in order. A single blur pass checks its buffer limits before
changing any pixels. With multiple passes the renderer also keeps one RGB
copy, so if a later mask needs image data (for example a luminance range
or Auto Mask), or a later pass exceeds a device limit or the free-memory
budget, the CPU can replay the stack from the original.

## Backends, environment variables and troubleshooting (issue #136)
wgpu loads the driver of **every** backend in an instance's set while it enumerates adapters — even
when it then picks another one. A Vulkan driver that crashes there (issue #136: an access violation
in Intel's `igvk64.dll` on a UHD 630 under Windows 11) takes the process down before any window
appears, and a native crash cannot be caught. So LightCraft only lets wgpu touch the backends it
means to use (`lightcraft_gpu::backend`), for its compute device *and* for the desktop window
(eframe/egui-wgpu, `window_wgpu_options` in `apps/lightcraft/src/main.rs`):

| platform | default (window and compute) |
|---|---|
| Windows | DX12 only — the Vulkan driver is never loaded unless asked for |
| macOS | Metal |
| Linux / BSD | Vulkan (the window also lists GL, eframe's default; no GL backend is compiled in) |

Overrides (read once at launch):
- `LIGHTCRAFT_GPU_BACKEND=dx12 | vulkan | metal | gl | auto | off` (comma lists allowed, e.g.
  `vulkan,dx12`): the backends for both the window and GPU rendering; `off` turns GPU rendering off
  (CPU pipeline) — the window still needs a backend and keeps the platform default. A backend this
  build doesn't contain (`gl`) is ignored with a warning.
- else `WGPU_BACKEND` (wgpu's own variable, same names) — before #136 only the window honoured it,
  the compute device always used Vulkan + DX12 (+ Metal).
- `LIGHTCRAFT_GPU=0`: GPU rendering off for the process (the window is unaffected).
- `LIGHTCRAFT_GPU_ALLOW_SOFTWARE=1`: accept a software adapter (llvmpipe / lavapipe, WARP), which is
  otherwise refused because the CPU pipeline is faster. For tests on machines without a GPU (CI);
  the app never sets it.
- `LIGHTCRAFT_GPU=1` (also `on`, `true`, `yes`): GPU rendering on whatever the card. It overrides the
  older-AMD rule below (the preference still applies in the app).
- On macOS, an older AMD card (GCN up to Polaris, driven by `AMDRadeonX4000`: Radeon R7/R9 M-series,
  HD 7000/8000, FirePro D300/D500/D700, Radeon Pro 450–580X, RX 460–590; `backend::is_older_amd`) keeps the
  GPU off for the process, because GPU rendering has frozen the whole Mac there (issues #5813, #5951). The
  card `pick_adapter` would choose is looked up once, adapter only, never a device. The CLI and MCP
  stay on the CPU unless `LIGHTCRAFT_GPU=1`. The desktop app lets its preference decide instead
  (`gpu::allow_older_amd`): the first start on such a Mac saves *Use the GPU for rendering* unchecked
  (`olderAmdChecked` in `ui.json`) with a notice, and after that the checkbox rules, live. The AI mask
  model (SAM 3 on Metal) follows the same switch, except that with `LIGHTCRAFT_GPU=1` set it can use Metal
  even while the box is unchecked; choose CPU under Settings ▸ Performance ▸ AI masks ▸ Run on to keep it
  off the GPU.
- Both `LIGHTCRAFT_GPU=0` and `LIGHTCRAFT_GPU_BACKEND=off` also keep AI Denoise, the face models
  and the AI mask model (SAM 3 on Metal) on the CPU.
- `LIGHTCRAFT_GPU_ADAPTER=<part of a card's name>` (any case, e.g. `4070`, `radeon`, `"rtx 4070 super"`):
  the graphics card for GPU rendering, AI Denoise and the face models, on a machine with more than one
  (`backend::pick_adapter`). Of the hardware cards whose name contains it, the one whose whole name it
  is wins, then dedicated before built-in before virtual cards, then wgpu's order
  (`backend::choose_named_adapter`); the log says which when several match (`… matches 2 graphics
  cards (…): using …`). Software renderers (WARP, llvmpipe) never: a name that matches only one is
  logged as such. A name that matches no card is logged
  (`gpu: LIGHTCRAFT_GPU_ADAPTER=… names none of the graphics cards (…); using the default choice`) and
  the default high-performance card is used. Each line is logged once, though the render device, AI
  Denoise and the face models each ask. Each of those makes its own wgpu instance and device, so
  devices on different cards share no buffer, pipeline or queue. The window keeps the card wgpu picks for it by power preference, and
  rendering runs on a device of its own on the chosen card (the photo is copied to the window's card).
  Rendering shares the window's device when the variable is unset or names the window's card
  (`backend::may_adopt_window_device`). The log's `gpu: LIGHTCRAFT_GPU_ADAPTER=…: using …` line names the card
  used. Handy to keep test runs or a long export off the card the screens hang on.
- `LIGHTCRAFT_GPU_ALLOW_SOFTWARE=1`: accept a software adapter (llvmpipe / lavapipe, WARP), which is
  otherwise refused because the CPU pipeline is faster. For running the GPU tests on a machine
  without a GPU (below); the app never sets it.

**DX12 shader compiler (issue #471).** Every instance (window and compute) compiles DX12 shaders with
FXC (`d3dcompiler_47.dll`, part of Windows; `lightcraft_gpu::backend::backend_options`). wgpu's
default, `Auto`, loads whichever `dxcompiler.dll` the DLL search path finds first. LightCraft ships
none, so that copy belongs to another program (a Windows SDK, a folder on `PATH`). An older copy without
`dxil.dll` beside it (e.g. DXC 1.7) warns that the DXIL is unsigned, wgpu treats the warning as a
compile error, its indirect-validation pipelines fail, the device is lost, and the window never opened
(`WGPU error: Parent device is lost`). `WGPU_DX12_COMPILER=dxc | auto | fxc` (wgpu's variable) still
chooses; with `dxc`, put `dxcompiler.dll` *and* `dxil.dll` (DXC ≥ 1.8.2502) next to `lightcraft.exe`.
FXC builds the compute kernels somewhat slower than DXC (≈ 9 s vs 7.5 s for the GPU test suite on an
RTX 4080), off the startup path.

FXC merges stores to neighbouring elements of a storage array into one wider store. NVIDIA's DX12 driver ran
the 16-byte store it made of a denoise convolution's output wrong on a GTX 1070 (every second pixel's channels
shifted; DXC and Vulkan were right), so `nn_conv.wgsl` steps those stores by `1 + zero` from its uniform and FXC
leaves them apart. The transposed convolution's merged store ran right on that card, but it steps the same way.
`nn::tests::a_layer_stores_every_pixels_channels_where_the_next_reads_them` catches the fault on such a card;
`a_transposed_convolution_stores_every_pixels_channels_where_the_next_reads_them` checks the other store exactly.

FXC also cannot address two things the WGSL looks harmless with, and answers with `X3550 … forcing loop to unroll`
and then `X3511 unable to unroll loop` (the shader module fails, so the pipeline is never made): an array handed to a
function through a pointer (`ptr<function, array<…>>`) that the function then indexes with a loop variable, and a vector
indexed with a loop variable on the left of an assignment (`acc[ch] = …` with `acc: vec4<f32>`). The block-matching
kernels (`wgsl/bm3d_*.wgsl`) keep their working arrays at module scope (`var<private>`, one copy of the transforms
generated per array, `bm3d_transform.wgsl`) and accumulate in `array<f32, 4>` instead. A GPU test that only records a
skip when the device cannot build the kernels hides this, so read the skip note (`cargo test … -- --nocapture`).

**Off the startup path.** The compute device is created on a background thread once the window is
up (`gpu::warm_up` from the first frame's settings), and never while GPU rendering is off: with
Settings ▸ Performance ▸ *Use the GPU for rendering* unchecked (applied before the window opens),
`LIGHTCRAFT_GPU=0` or `LIGHTCRAFT_GPU_BACKEND=off`, no GPU driver is loaded for rendering at all.

**Quitting.** The devices are never dropped, and renders run on worker threads: a render still inside
the driver while the process exits crashes there (a SIGSEGV in the NVIDIA Vulkan driver on Linux,
issue #620), which no panic hook catches. So every entry into a device counts as work in flight
(`crates/gpu/src/exit.rs`), and the desktop app ends with `LightcraftApp::shutdown` (from `on_exit`,
after settings and library are saved): `gpu::begin_shutdown()` — from then on `gpu::render` returns
`None`, no device is created, denoise tiles fail over and a render job gives up instead of rendering
on the CPU — then the render pool stops (queued jobs dropped, running ones waited for) and
`gpu::wait_idle` waits for GPU work on other threads (export, denoise, the device warm-up). One
deadline of 2 s covers it all; past it the app quits anyway — except for a device warm-up still
loading the driver, which can't be given up on: `shutdown` waits for it (`gpu::wait_warm_up`) up to
30 s more, since a process that ends meanwhile hangs in or crashes inside the Vulkan loader. A job
pool that is dropped (headless hosts, tests) waits for its running jobs the same way (`JobPool::shutdown`, `crates/preview/src/pool.rs`),
and a dropped `LightcraftApp` waits, bounded, for a device warm-up still loading the driver
(`gpu::wait_warm_up`; the warm-up counts from the moment `gpu::warm_up` is called) unless `shutdown`
already ran. Without that, a test process ending a few milliseconds after its first frame crashed or
hung inside the Vulkan loader as it opened the driver.

**Crash sentinel.** The desktop app writes `gpu-init.marker` into its settings folder (next to
`ui.json`: `%APPDATA%\LightCraft`, `~/Library/Application Support/LightCraft`,
`~/.config/lightcraft`) just before the compute device is created and its kernels are compiled (and, on the first
AI denoise, before that network's kernels are) and removes it as soon as that returns, successfully or
not (issue #250: Apple's Metal compiler, `MTLCompilerService`, aborting on a kernel on an older Intel
Mac). The file is flushed to disk when it is written, as a machine reset can follow. It also covers
GPU renders (#5951): from the start of each render until the first one in the process has finished on the GPU, and
afterwards only for a render that has run longer than 5 s (a watcher thread writes it then, and
removes it when that render ends; renders that finish sooner touch no file). A kernel the driver refuses without crashing is caught by wgpu error scopes: the log says why
(`gpu: rendering on the CPU: …`) and renders stay on the CPU. `LIGHTCRAFT_GPU=0` (or Settings ▸
uncheck *Use the GPU for rendering*) forces the CPU path from the start. If the marker is still there at the next launch, the process died inside
the driver: LightCraft starts with GPU rendering off (the preference is saved unchecked), removes the
marker and says so in a notice. Checking *Use the GPU for rendering* again tries the GPU once more
(and re-arms the sentinel). The marker is per settings folder, so starting a second LightCraft while the
first is in a marked render can read that marker, report a crash and turn the GPU off. Not with `LIGHTCRAFT_NO_PREFS` (tests, scripts), and not in a `--memory` session,
which writes nothing: it neither arms the sentinel nor removes a marker it finds (it still starts with GPU
rendering off when one is there, and the next ordinary launch reports and clears it). Killing the app during
the ~0.3 s of device creation, or two instances starting at the same moment, can trip it falsely —
harmless: rendering is then on the CPU until the box is checked again. The sentinel covers the compute
device and every kernel build; a crash while the window's renderer starts is avoided by the backend defaults above
or worked around with `LIGHTCRAFT_GPU_BACKEND`.

**The window's renderer and its fallback (Windows).** Before the window opens, each renderer is probed in
order: DX12, Vulkan, GL, then eframe's OpenGL renderer (glow). A probe creates a device and builds egui's
pipeline inside wgpu error scopes, so a driver that cannot compile egui's shaders ("The parameter is
incorrect. (0x80070057)" in `egui_pipeline`) is logged and skipped instead of killing the app; no pop-up
unless that renderer was forced (#1624). The renderer
that worked is remembered in the settings folder (`window-renderer`); a start that dies before the window is up
leaves the renderer's name in `window-init.marker` (emptied once the window is up), and the next start
(relaunched automatically, at most 4 times) tries that renderer last. Where the file system supports locks, the
starting copy holds an
operating-system lock on the marker until its window is up, so a second copy started on the same settings folder
while the first is still starting leaves the first's marker alone and does not read it as a failed start (no
"could not start with its … renderer last time" notice, and Windows does not remember a weaker renderer because
of it). That second copy writes no marker while the first holds it, so if its own start dies it is not relaunched.
A crash or kill releases the lock, so a marker with no live owner (also one an older version left) still counts as
a failed start; a copy that hangs inside the driver without dying keeps the lock until it is ended.
`LIGHTCRAFT_GPU_BACKEND=dx12 | vulkan | gl | glow` (or `WGPU_BACKEND`) forces one; DX12 stays
first because a broken Vulkan driver can crash the process uncatchably (#136). Compute keeps its own
device and falls back to the CPU as before.

**The window's surface: one frame in flight.** The window's wgpu options start from eframe's defaults
(`NativeOptions::default().wgpu_options`, `window_gpu::base_options`), whose surface is egui-wgpu's
`SurfaceConfig::LOW_LATENCY`: vsync, at most one frame queued ahead of the display (two drawables on
Metal). egui-wgpu's bare `WgpuConfiguration::default()` is `HIGH_THROUGHPUT` (two frames queued, three
drawables), and the window used it from #136 until this change, so a drag reached the screen one frame
(8.3 ms at 120 Hz, 16.7 ms at 60 Hz) later. The window's own GPU work is small (egui's meshes and
texture uploads; renders run on the compute device), which is what `LOW_LATENCY` is meant for.
During a live window resize egui-wgpu still uses three drawables on macOS.

**Troubleshooting a crash at startup (Windows).** Start LightCraft from a `.cmd` file or a terminal
with `set LIGHTCRAFT_GPU_BACKEND=dx12` (the default since #136), or `=off` to keep the GPU out of
rendering; `set VK_LOADER_DRIVERS_DISABLE=*igvk64*` (Vulkan loader) hides a specific Vulkan driver
from every program started with it. Help ▸ System Info and `app.gpu` show the adapter and backend in
use (e.g. `Intel(R) UHD Graphics 630 (Dx12)`).

**LightCraft restarts during an export or a render; the log says "device lost" (Windows DX12 issue #1337; Linux/Vulkan issue #5566).**
When the graphics driver resets the GPU (the Windows watchdog, a driver hang: DXGI `0x887A0005`, "GPU
device instance has been suspended"; on Linux/Vulkan a driver reset), the window's renderer (egui-wgpu)
panics on the lost device. LightCraft treats that panic as a GPU loss when its message says the device
was lost (`Err` value `Lost`, "device lost"), or, whatever the message ("Failed to create staging
buffer" on Linux), when renders share the window's device and wgpu has already reported that device
lost. Any other renderer panic, such as a staging-buffer panic with `LIGHTCRAFT_GPU_WINDOW=0` or before
wgpu reports the loss, ends in the "LightCraft stopped" dialog. On a loss LightCraft records it in
`gpu-lost.marker` in the settings folder and restarts once with *Use the GPU for rendering* off, so
photos render on the CPU, and the restarted window says why. A second loss within 2 minutes of that
restart, or launch files still waiting for the library chooser, end in the "LightCraft stopped"
dialog instead, and the next start renders on the CPU; a `--memory` session also stops, but records
nothing. Turn the GPU back on in Settings ▸ Performance after a driver update.

**The whole Mac freezes or restarts while photos render (macOS, older AMD cards; issues #5813, #5951).**
On Radeon cards driven by `AMDRadeonX4000` (a MacBook Pro with a Radeon Pro 4xx/5xx or R9 M-series,
an iMac or Mac Pro with an older Radeon or FirePro) the driver can hang in GPU rendering and take
WindowServer, and then the Mac, with it. LightCraft starts with GPU rendering off on such a Mac and says
so. Turn it on in Settings ▸ Performance ▸ *Use the GPU for rendering* at your own risk. If a freeze or
reset happens while the render marker above is written, it is found at the next launch and the GPU goes off
again. After the first render of a run has succeeded, a whole-machine freeze within the first 5 s of a later
render can leave no marker: then uncheck the box yourself. Start with `LIGHTCRAFT_GPU=0` to keep GPU rendering off for certain. If the window itself
freezes, `LIGHTCRAFT_GPU_BACKEND=glow` draws it with OpenGL instead of Metal. `LIGHTCRAFT_GPU=1`
overrides the older-AMD rule for that start. A render that came back with pixels the GPU never wrote ("incomplete image") is
recorded in `gpu-lost.marker` too, so the next launch renders on the CPU.

**Window never appears, "not responding" (Windows, NVIDIA; issue #374).** With *Shader Cache Size*
set to **Disabled** in NVIDIA Control Panel (Manage 3D settings → Global Settings), NVIDIA's driver
walks the whole system drive while the window's GPU device is created (`D3D12CreateDevice` →
`nvwgf2umx.dll` → `NvMemMapStoragex.dll!TotalDiskUsage`), before the first frame: a black,
unresponsive window for minutes. The Vulkan driver shares that code, so another backend doesn't
help. Set *Shader Cache Size* back to **Driver Default** (or any size); the setting is global, there
is no per-program override. Other programs that create a DX12 or Vulkan device at startup hang the
same way (PhotoCraft does). It is a driver issue: nothing in LightCraft itself
walks the drive.

## Where it is used
- `lightcraft_engine::media::develop` (called by every `RenderJob`): loupe / before / compare views,
  `render_now` (CLI, MCP, control channel renders) and exports render on the GPU when one is
  available. Thumbnails (grid, filmstrip, preset and profile previews, faces) render on the GPU
  once the device is ready (`lightcraft_gpu::ready()`) and on the CPU until then, so they never
  wait for device creation at startup. Six workers rendering 256 px thumbnails: 3.6 ms each on an
  RTX 5070 vs 4.3–5.2 ms on 32 CPU threads (`crates/gpu/tests/it/thumbs_bench.rs`), and the cores stay
  free for raw decoding.
- 8-bit renders take the GPU path with LUT profiles (the `.cube` table rides in the kernel's
  `aux` buffer, trilinear like `Lut3d::apply`, after grain), masks with Refine Edges (the cross
  guided filter of Auto Mask, blended by √refine before the mask's invert and amount) and soft
  proofs into a colour space (proof-space gamut mapping and both gamut warnings, into an output
  space or a display). The float HDR render (`OutputDepth::F32Hdr`) takes the GPU path too: the
  `finish` kernel keeps values up to the edit's peak, encodes with the exact sRGB curve and writes
  three linear floats per pixel into `out` (within 1 step of 8 on the sRGB curve of the CPU's float
  render, 0.02 on average: `hdr_float_render_matches`). These render on the CPU: 16-bit and linear float exports,
  Visualize HDR (it draws the float render over the 8-bit one), and soft proofs to an output device's
  profile (a printer or paper profile).
- Anything the GPU path cannot do returns `None` and the CPU renders instead: no adapter (CI
  machines, software-only adapters), `LIGHTCRAFT_GPU=0` or `LIGHTCRAFT_GPU_BACKEND=off` (whole
  process; see [Backends](#backends-environment-variables-and-troubleshooting-issue-136)), the `app.gpu {enabled}`
  command (runtime preference; `ui.inspect` → `perf.gpu` shows the adapter), a view render (with a
  stage cache), an overlay, a row, or an auxiliary table larger than the device's storage-buffer
  limit, or a render the device did not complete correctly (see
  [Limits, failures and the CPU fallback](#limits-failures-and-the-cpu-fallback)). An export whose
  frame buffers exceed that limit does not fall back: the GPU finishes it in row bands (see
  [Limits](#limits-failures-and-the-cpu-fallback)).
- The loupe's HDR picture of an HDR edit on a display with headroom (`lightcraft_gpu::try_render_hdr`,
  `media::develop_hdr`, [hdr-display](hdr-display.md)): the per-pixel kernel runs with the edit's peak
  (`PEAK`: values above SDR white kept, the exact sRGB curve carried on past 1, tone curves continued with
  slope 1 above white, the HDR vignette and gamut map, as `finish_with`'s HDR branches) and writes the
  picture's RGBA half floats after the 8-bit image (`HDR_OUT`, two words a pixel), and `hdr_hist` counts its
  HDR histogram with workgroup atomics, so no CPU pass touches the pixels. It falls back where an SDR
  render does (refined masks, a LUT profile over 65 points a side) and to the CPU's float render when it fails. HDR exports stay
  on the CPU (`try_render` declines high bit depths).
- wasm32: the crate compiles to the CPU fallback (WebGPU needs asynchronous device creation and a
  device shared with the canvas — open item below).

## Structure
- Shared parameters, so the two implementations cannot drift apart: `pipeline::plan` (effective
  settings, frame, output size, stage-cache keys), `Frame::sample_plan`, `local::{wb_matrix_for,
  nr_params, plane_sigmas, guided_fast_step, airlight_of}`, `finish::{FinishParams, mask_terms}`,
  `masks::brush_dabs`; exact tables (tone LUT, sRGB LUT, curve LUTs, a LUT profile's table, resample taps) and the OkLab
  matrices are uploaded / generated into the WGSL prelude from the CPU values. On Apple ProRAW
  from process V18 the tone map's Lightroom stages (`proraw::ToneStages`: base operator, Whites,
  Blacks, profile curve, Contrast) are more tone tables in `aux`, and Highlights / Shadows
  (`proraw::LrHs`) are their curves sampled on the `proraw::LR_KNOTS` grid in the parameter block:
  both sides interpolate the same values. A windowed render's Highlights / Shadows neighbourhood
  comes from the CPU (`local::context_window`, the whole frame at reduced size) and is uploaded as
  the base plane.
- Buffers, not textures: images are `array<f32>` with the CPU's interleaved layout (RGB, 1–3
  channels), so upload / readback are plain copies of `Rgb32f` / `Plane` / `Rgba8` data.
- Kernels (`crates/gpu/src/wgsl/`): `geom` (orientation pixel map, bilinear through the
  crop/straighten/flip affine or the full lens + perspective warp), `resize` (separable resample
  with the CPU's taps; Mitchell prefilter, box/bilinear for the fast guided filter), `blur` (box
  passes, three each way = the CPU's Gaussian: horizontal ones sum each pixel's window, so adjacent
  threads read adjacent pixels; vertical ones slide running sums down chunks of a column), `map`
  (log luminance, dark channel, guided-filter steps, white balance, luminance / colour NR, airlight
  sampling), `mask` (linear / radial / luminance / colour range / brush shapes, combine, finalize),
  `finish` (the whole per-pixel stage), `nrcj` (the joint colour NR of process V7 on, `nrc_joint`: noise samples,
  speck brake, guide, diffusion scales, reconstruction; driver `crates/gpu/src/nrcj.rs`, `docs/nr-color-joint.md`);
  each mirrors a named CPU function.
- Defringe (`fringe_lab`, a separable lightness `minmax` filter, `fringe_apply`; parameters from
  `optics::defringe_params`) and spot removal (`spot` module, spot by spot in place: `spot_prep`,
  the Heal tone correction as two device Gaussians, `spot_apply`; Remove's 48 candidate sources are
  scored by `spot_score` and only the scores are read back; layout and candidates from
  `spots::{layout, candidates, ring_dirs, score_radii, rank}`) run on the device in `lin_cpu`'s
  order. Content-aware Fill in every process version and all spots from V15 onward use the
  CPU for each spot's rectangle. They read patches from the original image, blend against the
  current pixels in stroke order and upload the corrected rectangle. The rest of the render
  stays on the device. The histogram is counted on the device (`hist`, atomics, the same sampling grid as
  `Histogram::of_srgb8`, so it is exact).
- Soft proofing against an output space (`RenderRequest::proof`, with its destination and display gamut
  warnings) runs in `finish`; a proof against an output-device profile (its 3D table) renders on the CPU.
- Per-stage hybrid: the camera's local tone mapping (ProRAW gain tables, a per-photo option) runs the
  scene-linear stage on the CPU and uploads; heuristic mask shapes (Sky, Subject, Background, …) and brushes of more
  than 4096 dabs are evaluated on the CPU and uploaded; sources over the buffer limit are resampled
  on the CPU.
- Stage cache: `GpuStages` mirrors `StageCache` (same keys: source identity + `geo`, `lin_key`,
  per-plane radii) and lives in it as an extension, so the UI needs no change. The uploaded source is
  kept per view. A tone / colour / exposure drag re-runs one dispatch of `finish` plus the readback.
  Mask alphas are cached too, on both sides (`masks::AlphaCache`, one plane per visible mask of the
  last render), each keyed by `masks::alpha_key`: the mask's components, Refine Edges, Invert and
  Amount, `geo`, plus `lin_key` when it reads the image (range masks, Sky / Subject / Background
  heuristics, Auto Mask brushes, Refine Edges) and the exposure when it reads that (luminance and
  colour range, Sky). An Exposure drag over gradient and brush masks, or a drag of a mask's own
  sliders, evaluates no mask; a cached alpha is the buffer a fresh evaluation produced, so warm and
  fresh renders stay bit-identical. Both caches' `bytes()` count the alphas and the blurred
  chromaticity.
- The picture's histogram is counted on the GPU too, and its counts are copied in after the picture to come back
  with it: an SDR picture's by `hist8` (the pixels `Histogram::of_srgb8` samples, bin for bin, and the picture's
  unwritten pixels, in the picture's own readback, so no CPU pass reads the picture: ~1–2 ms a draft before), an
  HDR one's by `hdr_hist` (with its half floats, in a second readback).
- One command encoder per render; the only mid-render readback is the airlight samples (dehaze, when
  the dark channel is recomputed). Dropped buffers are recycled (exact size, ≤ 2 GB pool) once the
  thread that dropped them has submitted — allocating and zero-filling fresh 100–300 MB buffers
  per pass cost as much as the passes.
- `LIGHTCRAFT_PROFILE=1` prints GPU stage timings (each stage is then submitted and waited for).

## Limits, failures and the CPU fallback
Issue #78: on an Intel UHD (ICL GT1) iGPU with Mesa/Vulkan, exports from the desktop app came out
as valid JPEGs that were entirely black, while previews, `lightcraft-cli render` and
`LIGHTCRAFT_GPU=0` were fine — and the GPU export took ~15 s against ~3 s on the CPU. The readback
returned a buffer the per-pixel stage had never written, with no error. The likeliest cause: the
whole export was recorded as one command submission lasting seconds on that GPU, and the driver
reset it (GPU hang check / preemption timeout — the app's own window keeps the GPU busy, the CLI
doesn't) without the error reaching wgpu. wgpu also reports a lost device only through the
device-lost callback, which was not set. So a GPU render now refuses to hand back anything it
cannot vouch for:

- **Short submissions.** Each stage submits separately. The renderer flushes before another dispatch
  would cross the 16 M invocation budget (`FLUSH_INVOCATIONS`). Orientation, resizing, crop and warp,
  white balance and finish run in bands of about 4 MP to keep individual dispatches short on slow GPUs.
  Buffers released by earlier stages are reused by later ones, lowering peak device memory.
- **Incomplete geometry (#3037).** Each 16×16 resampling group and each contiguous 256-pixel white
  balance group increments a counter once. Finish compares the device count with the number requested across all
  bands. A mismatch leaves the output unwritten, so the existing completeness check rejects it before
  the view can cache it or an export can encode it. Checking finish alone would accept missing input
  rows as opaque black. This detects missing workgroups. It cannot verify individual writes or
  identify the driver operation behind the reports. The renderer also checks that the source holds
  its declared pixel count before sampling. A dispatch exceeding a per-axis device limit falls back
  for that render alone, even when the image fits in a storage buffer.
- **Error scopes.** Each render runs inside out-of-memory, validation and internal error scopes
  (thread-local in wgpu): errors fail that render instead of disappearing into the uncaptured
  handler. The device-lost callback and the uncaptured handler (other threads) stop GPU use.
- **Readback.** The wait has a timeout (60 s); a failed wait, map error or missing map callback
  fails the render (before, a lost device left the readback waiting forever).
- **Limits.** The device is created with the adapter's limits; every buffer is checked against
  `min(max_storage_buffer_binding_size, max_buffer_size)` when it is created. If RGB f32 or the packed mask
  and chroma planes exceed that limit (24 MP RGB needs 275 MiB on a 128 MiB adapter), ordinary
  8-bit and float HDR renders without a view's stage cache (exports) prepare the full frame on the CPU. This keeps neighbourhood
  filters and global values such as dehaze airlight consistent. The GPU finishes one band of
  rows at a time, using local buffer indices and full-frame coordinates for vignette, grain
  and dither. The same input buffers are refilled after each checked readback. Mask and
  detail planes are packed directly at the actual row count, including a short final band.
  A failed band invalidates the entire result. Different band heights yield identical samples
  for the same preparation. Whole-frame GPU preparation can round differently from CPU
  preparation, so comparisons across that boundary use the CPU/GPU tolerances above.
  A view's render (with a stage cache) is not banded: it falls back to the CPU render, which
  reuses the cached stages instead of redoing the whole preparation on every slider frame.
  Host memory still scales with the full frame. Oversized diagnostic overlays, a row that cannot fit, or an oversized auxiliary
  table still trigger CPU fallback. Dispatches stay under 65535 workgroups per dimension
  (`groups1` folds 1-D kernels onto two axes).
- **Sanity checks on the result.** The output buffer is cleared before the per-pixel stage, which
  writes alpha 255 everywhere: any pixel without it (counted by `hist8` for an SDR picture) means work
  did not run, and the GPU is not used again (`incomplete image`); so does a histogram that did not
  count every pixel it samples. An entirely black result (n ≥ 4096 pixels) is re-rendered on the CPU
  for that render only — a really black photo costs one extra CPU render, nothing else; there are
  no false positives because the CPU result is what is returned.

| failure | this render | later renders |
|---|---|---|
| buffer over the device limit | CPU | GPU |
| out of device memory | CPU (buffer pool emptied) | GPU |
| entirely black result | CPU | GPU |
| validation / internal error, device lost, readback failure or timeout, incomplete image, panic | CPU | CPU (whole process) |

**Diagnosing.** `ui.inspect` → `perf.gpu` (adapter in use), `perf.gpuReason` (why renders don't use
the GPU, e.g. `"disabled by LIGHTCRAFT_GPU=0"`, `"software adapter (llvmpipe (LLVM 21.1.8, 256 bits))
skipped: …"`, `"stopped after a GPU failure: device lost …"`), `perf.gpuFallback` (the latest render
redone on the CPU and why, e.g. `"6000×4000: the GPU returned an incomplete image (24000000 of
24000000 pixels unwritten); the GPU is not used again"`). The same in `app.gpu` (`reason`,
`lastFallback`), Help ▸ System Info and Settings ▸ Performance. `LIGHTCRAFT_PROFILE=1` prints the
fallback with the stage timings; `RUST_LOG=warn` logs it.
`perf.gpuFallback` is one value for the whole process, overwritten by the latest render on any
thread. A render's *own* reason comes from `lightcraft_gpu::try_render` (`Err(Fallback::Failed(why))`;
`Fallback::NotTried` when the GPU was not used at all), which `lightcraft_engine::media::develop_reporting`
passes on as `RenderResult::gpu_fallback`; an export carries it as `Exported::gpu_fallback`, and
each file of an `app.export` batch result has `gpuFallback` when its render fell back (issue #675).
**Reproducing a smaller GPU:** `LIGHTCRAFT_GPU_LIMITS=webgpu` (or `downlevel`) creates the device
with 128 MiB storage bindings / 256 MiB buffers, `LIGHTCRAFT_GPU_LIMITS=<n>` with n MiB / 2n MiB;
the window's device, when adopted, is capped the same way.
Tests inject failures with `lightcraft_gpu::inject_fault` (`crates/gpu/tests/it/fallback.rs`,
`export_falls_back_to_the_cpu_when_gpu_work_is_lost`). The fault is thread-local, and so are its
consequences: a simulated fatal failure stops GPU use on the injecting thread only (`available()`
false, `unavailable_reason()` set there), until `reset_failures()`, which undoes nothing else — a
real failure still stops the whole process. Such a test asserts on its own render's reason, not on
`last_fallback()`, so it can run beside other tests rendering on the GPU (issue #675).

## Correctness: CPU oracle and equivalence tests
`crates/gpu/tests/it/equivalence.rs` renders the same settings on both and compares 8-bit sRGB:
bounds **mean |Δ| < 0.5 LSB and max |Δ| ≤ 3 LSB** per channel. Measured (Apple M4 Pro, Metal):
**max 1 LSB, mean ≤ 0.0003 LSB** for every case — 26 settings cases (all tone/colour/effects tools,
3 vignette styles, grain (value noise and crystal layers), curves, grading, B&W, WB, NR, crop/straighten/flip, lens + perspective,
three mask sets incl. CPU-evaluated shapes, spots + defringe), all 8 orientations ± crop, embedded
DNG lens data, display-referred sources, draft quality, full-size renders; the 24 MP export in
`render_bench` also differs by max 1 LSB. Cached (slider-drag) GPU renders are bit-identical to
fresh ones. `windows_match` runs the settings cases again as a window of a 3000 × 2000 frame
(`RenderRequest::window`, the zoomed loupe, issue #323) plus a vignette in a corner and a spot reading
from outside the window: the vignette geometry arrives as the `VIG_VIEW` parameter, the airlight and
noise-reduction size come from the whole frame, and a window that spots or Auto Mask strokes grew is
cut back after the readback. The tests skip (pass with a note) when no adapter exists.

`every_control_matches_the_cpu_at_both_ends_and_through_the_stage_cache` (FB-SLIDER) renders every develop control
(`lightcraft_develop::CONTROLS`, 126) at its default, minimum, maximum and default again, on a rendered file and on a
raw, through one `StageCache` as a slider drag does, and holds each GPU picture to the bounds above against the
CPU's fresh render (`controls::prepare_to_show` sets what a control needs to show). A control added later is covered
the day it is added. Run on an Apple M1 Max (Metal, 2026-10-25): all 126 inside the bounds.

`hdr_pictures_match` renders the settings cases (and a camera tone curve) as HDR edits (+1 EV, 3 stops of
headroom, Display P3) and compares the GPU's HDR picture with the CPU's float render encoded the same way
(extended sRGB curve, held to the peak), in steps of 1/255 of the encoded value, with the 8-bit bounds above:
measured (M1 Max, Metal, 2026-10-16) **max 0.25, mean ≤ 0.05** for every case, with 27–64% of the samples
above SDR white: one half-float rounding step at twice SDR white. The 8-bit reduction differs by max 1 LSB,
and the GPU's HDR histogram has ≤ 1.4% of the samples one bin away from `Histogram::of_hdr`'s (half floats
rounding across bin edges; the test allows 2%).

**AMD Radeon 8060S (RADV STRIX_HALO, Vulkan 1.4, Mesa 26.2.4, Linux 7.2), 2026-10-12**, the first
non-Apple GPU verified: all 16 tests pass, 135 compared cases. 124 differ by max 1 LSB, 10 are
bit-identical, and one (the point colour range overlay) has max 2 LSB on 0.0002% of pixels. Worst
mean 0.0003 LSB. That is the same picture as on Metal, inside the bounds
(`cargo test -p lightcraft-gpu --release --test it equivalence:: -- --nocapture`).
**In CI** (`.github/workflows/ci.yml`, issue #1050) they ran on every platform: on Metal on the macOS
runners, and on software adapters on Linux (Mesa lavapipe) and Windows (WARP, DX12 with FXC), which
`LIGHTCRAFT_GPU_ALLOW_SOFTWARE=1` admits (tests only: the app never sets it). The step fails if they
skip. Since CI moved to the shared gate workflow, which runs on Linux only, the macOS and Windows runs are
no longer part of it. Measured on lavapipe (CI and locally) and WARP: all 134 compared renders within **max 1 LSB,
mean ≤ 0.0003 LSB**, as on the M4 Pro; on the macOS runner's (paravirtual) Metal device one case reaches
2 LSB (point colour range overlay, 0.0002% of pixels over 1), the rest max 1. The suite takes about
50 s on lavapipe, 30 s on the macOS runner and 2–7.5 min on WARP. lavapipe's
storage bindings stop at 128 MiB (the WebGPU default), so the two big-source tests use a 117 MiB
source: above what a view keeps with its stages (96 MiB) and small enough to be uploaded there.

**Intel Iris Xe (RPL-U, ANV, Mesa 26.0.8, Linux 7.0), 2026-12-11**, the first Intel GPU verified: all
35 tests pass with an empty skip log, 419 compared cases. 28 are bit-identical and every 8-bit case
differs by max 1 LSB. The float HDR cases differ by at most 0.135 of an 8-bit step (the banded
3000 × 2000 render), the others by at most 0.028.

**Running them without a GPU (issue #1050).** `Gpu::new` turns down software adapters, so on a
machine without a hardware GPU (a VM, a container) every GPU test skips.
`LIGHTCRAFT_GPU_ALLOW_SOFTWARE=1` lets them through for one run (tests only: the app never sets it):

```sh
log="$(mktemp -d)/gpu-skips.jsonl"   # a new private directory; an absolute path, as tests run in crates/gpu
LIGHTCRAFT_GPU_ALLOW_SOFTWARE=1 LIGHTCRAFT_SKIP_LOG="$log" cargo test -p lightcraft-gpu --tests
grep '"need":"gpu"' "$log" | grep -v -e 'lost on purpose' -e 'memory never ran out'   # no output: only the two below skipped
```

- **Linux:** Mesa's lavapipe (Vulkan; `mesa-vulkan-drivers` on Debian and Ubuntu). Its storage
  bindings stop at 128 MiB (the WebGPU default), so the two big-source tests use a 117 MiB source:
  above what a view keeps with its stages (96 MiB) and small enough to be uploaded there.
- **Windows:** WARP, the DX12 software rasterizer that ships with Windows (shaders through FXC, as
  above).
- **macOS:** Metal is a hardware adapter, so the tests run without the variable.

A machine with a hardware GPU picks it over the software adapter, variable or not. Each test that
skips prints `skipped (gpu): …` and appends a line to the `LIGHTCRAFT_SKIP_LOG` file; with a software
adapter the only ones left should be the device-loss test (`no GPU device, or one that can't be lost on
purpose here`) and the device-memory test (`no GPU device, or its memory never ran out`: on lavapipe its
allocations never fail, seen 2026-10-31). Measured 2026-10-11 on lavapipe and WARP, and again 2026-10-30 on lavapipe (Mesa's
llvmpipe on LLVM 20, 143 compared renders), every compared render stayed within **max 1 LSB, mean ≤
0.0003 LSB**, as on the M4 Pro. The equivalence binary takes about 20 s on lavapipe and several
minutes on WARP.

Remaining differences come from f32 vs f64 coordinate math, fast-math transcendental functions on
Metal and summation order in the box filters — all far below one 8-bit step.

## Measurements
**In the app:** Help ▸ Debug ▸ Show Frame Rate (`view.frameRate`, `{show?}`; `LIGHTCRAFT_FPS=1`
starts with it on, never saved) draws frames per second, each frame's UI CPU time against its
time spent waiting (for vsync, or for the GPU), the latest whole-frame and zoom-window render
times, the render queue, renders thrown away as superseded, the GPU adapter and its memory, and a
graph of the last frames with a tick where a render arrived. Once a second it logs the same
numbers (`fps-hud:`), so a scripted drag (`ui.dragWidget`) can be measured from the log.

`render_bench` on `corpus/raw/arw-sony-a7m3-compressed.arw` (24 MP; loupe = 2560 px preview →
1920×1280), min of 7 runs, wall clock, on a heavily shared machine (load average 60–110 on 14 cores,
so CPU numbers are pessimistic; the GPU numbers are less affected):

| scenario | CPU | GPU |
|---|---|---|
| loupe 1920×1280 cold (new photo, incl. upload) | 415 ms | 32 ms |
| loupe draft 1152×768 cold | 169 ms | 21 ms |
| exposure drag 1920×1280 (warm) | 22–42 ms | 3.9 ms |
| highlights drag, draft (warm) | 14 ms | 3.2 ms |
| clarity drag, draft (warm) | 16–23 ms | 3.0 ms |
| NR drag, draft / 1920×1280 (warm) | 186 / 301–471 ms | 10 / 18 ms |
| per-pixel stage 1920×1280, + vibrance/saturation | 53–65 ms | 5 ms |
| export render 6000×4000 | 1037–1414 ms | 291–330 ms |

On Windows (Radeon 780M iGPU, DX12), a full-size JPEG export of the same raw with heavy edits (NR 30
/ 25, clarity, texture, dehaze, sharpening, highlights / shadows) took 3.6–4.0 s on the GPU against
1.9–2.0 s on the CPU: the horizontal box pass had each thread slide a running sum over 16 pixels, so
the threads of a workgroup read pixels 16 apart, and it took 9–15× as long as the vertical pass.
Summing each pixel's window instead (adjacent threads, adjacent pixels): 1.9–2.0 s, with the GPU's
NR stage 1.5 → 0.4 s and spatial planes 0.89 → 0.29 s (`LIGHTCRAFT_PROFILE`). Summing the window
costs 2r + 1 reads per pixel, though: at Dehaze's radius (sigma = 2 % of the long edge) one
horizontal pass took 1.8 s on an Intel iGPU at 6000 × 4000, and 8.8 s at radius 500. So when any of
a blur's box radii is 8 or more (`TRANSPOSE_FROM`), all of its horizontal passes run as vertical
passes on the transposed image (`transpose` in `blur.wgsl`: two transposes, then a running sum with
coalesced reads), including passes whose own radius is below 8, and the vertical pass's run
grows with the radius, so the work per pixel is bounded at any radius. Whole blur at sigma 120, before
→ after: 2482 → 120 ms (one channel) and 9192 → 404 ms (three) on the Intel iGPU; 75.6 → 9.3 ms and
118 → 46.5 ms on an RTX 4060. The ignored test `bench_kernels` (`crates/gpu/src/render.rs`) times the
passes on a 24 MP plane.

GPU timings include the readback of the 8-bit result and the histogram. Device creation + kernel
compilation: ~0.4 s once per process — the desktop app starts it on a background thread at launch
(`lightcraft_gpu::warm_up`), so the first loupe render doesn't wait for it; other processes create
the device on their first GPU render. `lightcraft_gpu::ready()` asks without blocking.

On Windows / DX12 the kernels cost more: FXC compiles each pipeline single-threaded inside
`create_compute_pipeline` (issue #471). Built one after another, the 27 took ~2.2 s on an Intel Core
Ultra 7 165U iGPU (`app.gpu` 2.4 s median, up to 7 s on the first run after an install), so
`ctx::build_kernels` shares them out to worker threads (issue #2936): ~1.05 s there (`app.gpu` 1.2 s),
most likely the largest kernel (`finish.wgsl`) alone (not timed per kernel). wgpu's error scopes are per thread, so every worker
opens its own; a refused kernel still means no GPU. The `gpu:` info log line gives the kernel count
and build time.

## Drawing renders straight from the GPU
The desktop app creates the window's wgpu device with the adapter's limits and hands it to the GPU
renderer (`lightcraft_gpu::adopt_window_device`, on a background thread at startup: the kernels
build there; the crash sentinel covers it), so rendering and drawing share one device. A slider
drag's drafts of the views (Detail, Before, the zoomed window, hover, Compare, the second window)
are then marked `RenderJob::on_screen`: the render ends in an `Rgba8Unorm` texture
(`lightcraft_gpu::render_display` → `Output::Display`) that egui-wgpu draws as a native texture
(`ScreenTextures` in `ui-egui`, implemented by the app) - no readback, no conversion to egui's
pixels, no re-upload. The per-render checks run on the device instead: every pixel written (an
atomic count), not entirely black (the device histogram). Rows are re-laid at a 256-byte stride
for the texture copy when the width needs it.

Renders that need pixels keep the readback: the settled full-quality render after a drag (the cached
view preview, overlays, screenshots), thumbnails, exports, overlays (Visualize Spots, mask
overlays), windows that spots grew (cut on the CPU), a monitor profile (corrected on the CPU), and
anything the GPU path declines. A device that doesn't suit (software adapter, too few storage
buffers, kernels that don't build there) makes the renderer create a device of its own, as before.
A headless `ui.screenshot` (the control channel keeps CPU copies of what is drawn) taken while a
view shows a GPU-resident draft reads that texture back for the picture (`ScreenTextures::read`,
`lightcraft_gpu::read_texture`); drawing never does.

- `LIGHTCRAFT_GPU_WINDOW=0`: never adopt the window's device (a device of its own, renders read
  back) - to compare, or for a driver that misbehaves with compute and drawing on one device.
- `ui.inspect` → `perf.gpuWindowDevice` (renders run on the window's device), `perf.screenTextures`
  (the UI can draw GPU-resident renders), `perf.mainOnGpu` (the loupe shows one now).
- Measured (RTX 5070, DX12, a 45 MP CR3, 90 exposure steps of a drag at 30 Hz): the loupe's draft
  render 1.69 ms median from the texture vs 2.05 ms with the readback; the UI thread unchanged
  within noise (~1 ms). The difference grows with the loupe's size (4K/5K displays, zoom).
- With the renderer on the window's device, errors the device raises outside a render (the window's
  own included) are logged and stop GPU rendering (CPU from then on) instead of wgpu's default
  panic.

## Drafts during slider drags
While a slider drags, the loupe renders a draft (`RenderJob::draft`: smaller wide-radius blurs, a smaller picture).
The picture's linear scale used to be a fixed 0.6 of the loupe's size; it now comes from `DraftBudget`
(`crates/apphost/src/render.rs`, shared by egui and native frontends), which learns the host's cost per pixel from
the drafts that finish (the median of the latest five, so one draft held up by other GPU work doesn't shrink a
drag) and picks the scale once per drag (lowering it mid-drag only when drafts take about three times the target:
a draft of a new size starts from a cold stage cache): natively between 0.2 and 1 (the view's own size), aiming at 20 ms a draft
(one renders at a time, so that is about 50 pictures a second), and in the browser between 0.2 and 0.6 at 40 ms.
Each slider learns its own cost (the drag's interaction label): a slow one (Noise Reduction) shrinks its own
drafts, not the next slider's, which would otherwise start at a new size, from a cold stage cache (0.8–1.6 s for a
Vibrance drag's first picture after a Noise Reduction one, in a native app at 4.5 MP). A slider not dragged yet
drafts at the view's own size when a GPU renders (the sharp picture before it left the stage cache warm at that
size); without a GPU it starts from what drafts of any slider cost, and a session's first drag at 0.6 (0.35 in the
browser). A GPU renders most drags at full size in time (an M1 Max: 3–5 ms for a 24 MP
raw's Retina loupe, `crates/apphost/examples/drag_bench.rs`), so the photo stays sharp while it moves and nothing
jumps when the slider is let go. The ones that shrink: the browser, whose CPU
pipeline costs 100–500 ns a pixel (docs/web.md), and the sliders that rebuild every spatial plane, White Balance
and Noise Reduction, which are 30–100 ms a tick even on the GPU at 1920 × 1280 (`render_bench`, M1 Max, 20 MP CR3,
2026-10-13, on a machine so loaded that only CPU time was usable):

| drag, warm (CPU time, one thread)   | ms | ns per pixel |
|-------------------------------------|---:|-------------:|
| exposure, 1920 × 1280               | 329 | 134 |
| highlights / clarity, draft 1152 × 768 | 119 / 115 | 135 / 130 |
| noise reduction, draft / 1920 × 1280 | 163 / 767 | 184 / 312 |
| temperature, draft 1152 × 768       | 228 | 258 |
| the same exposure drag + vibrance / saturation | 621 | 253 |

On the GPU the same drags are 4 (exposure), 3 (highlights, clarity), 12 / 24 (noise reduction, draft / full) and
11 ms (temperature, draft) of CPU time, and 16 / 4 / 4 / 45–103 / 33 ms of wall clock on that loaded machine.
Vibrance and Saturation nearly double the per-pixel stage (OkLab: three `cbrt` per pixel). A sample of the
single-thread bench puts ~75 % of the time in the per-pixel closure itself and ~23 % in `log2f`, `expf` and
`exp2f`. A CPU profile of a browser worker (names kept, a fast-compile build) found another ~27 % in
`[f32; 3]::map` (`try_map`, the array drain), left as calls instead of inlined; the per-pixel loops now use
`lightcraft_color::Map3::map3` (always inlined, same order, same results: the pipeline and colour tests pass
unchanged), which took the learned cost from 362 to 286 ms per megapixel and the sharp render after a release from
~1040 to ~780 ms in that browser (alternating runs on a loaded Mac). Drafts also skip the filmstrip thumbnail of the
photo being dragged (`grid::request_thumb`): a render per tick of a picture nobody is looking at.

Measured 2026-10-21 in a native frontend on an M1 Max (load average 70–350 from other builds), a 30 MP CR3 in a
2584 × 1723 loupe (4.5 MP drafts, the slider stepping at 120 Hz): Exposure and Clarity held 117–120 pictures a
second at 6–10 ms a draft, White Balance 48–57 at 18–20 ms, Noise Reduction 31–38 at 29–35 ms; the sharp picture
was sent 10 ms after the slider was let go. `crates/apphost/examples/drag_bench.rs` (engine only) now also prints
each draft's age when it lands (`step→picture`: 3–7 ms for most sliders at 1.7–4.5 MP), and
`LIGHTCRAFT_HOST_TRACE=1` makes the engine host print every request it handles and every picture it sends, timed.
What helped there besides the above: the allocator keeps a few freed large blocks for the next allocation of the same
size (`lightcraft_sysmem::ReturningAlloc`: a fresh 15 MB picture's pages faulted in for ~2.5 ms against 0.56 ms to
write a kept block), and the frontend asks for each draft right behind its value instead of after the value's answer
came back.

CPU per draft (2026-10-21, `drag_bench`, which prints the process's CPU time per draft that landed; the same CR3 at
2584 × 1723, ~118 drafts a second): 4.1 ms → 2.0 ms once the readback buffers are kept for the next readback of their
size (`Gpu::finish_and_read`, three at most, dropped by `trim_pool(0)`): copying the picture out of a new buffer cost
~1.7 ms, its pages being mapped in as the CPU first read them. What is left is mostly the Metal driver's command-buffer
submissions (~1 ms a draft, on its own dispatch thread) and the per-render parameter set-up (`FinishParams::new`, the
camera tone map: ~0.2 ms). An idle loupe, the grid and the seconds after a drag cost ~0.1–0.2 % of a core; the engine
thread no longer looks for the search index's files on disk at every tick (a dozen `stat`s per tick at a drag's rate)
but every 2 s.

## Opening a photo (M5.4)
- The loupe shows a stand-in at once (`media::QuickJob`): the photo's cached view render for its
  current settings, else (raws with their import look) the embedded camera JPEG, else a
  thumbnail-level render; the full render replaces it in place.
- Raw sources for previews (2560 px) and thumbnails are binned straight from the mosaic
  (`RawImage::develop_binned`, 2× for a 24 MP preview); exports / 1:1, and previews `files::bin_factor` can't bin
  (Bayer sensors under about 4600 px on the long side, X-Trans under about 5760 px, such as 16 MP X-Trans), demosaic
  at full size, on the CPU, with the mosaic white balanced as shot (`RawImage::develop_balanced_masked`, issue #1328).
  The GPU starts from the decoded source either way.
- The next and previous photos in filmstrip order are prepared in the background once the current
  one is rendered (decoded source kept, view render cached): stepping through photos shows the
  developed image in ~50 ms.
- Culling (PERF-CULL): the stand-ins of the next five photos in the direction of travel and the one
  behind are made ahead (`render::Slot::QuickAhead`) and taken over at the step, so a step shows
  the camera JPEG at once; while an arrow key is held (a photo left within 0.25 s) the raw render
  of a photo waits until it has stayed 0.12 s, and a render queued for a photo already left is
  dropped. `ui.inspect` → `perf.loupeSteps` times each step on the frames drawn.

## Memory (M5.6)
A zoom window never uploads the whole original. `Frame::source_cut` bounds what the window's resample reads (the four corners through the affine; through a lens warp, every plane's source position bounded with intervals over 32 px blocks, `Warp::source_bounds`) and `SourceCut::base` makes just those base pixels on the CPU: cut (and turned upright) from the source, or for a frame smaller than the photo prefiltered with the whole image's Mitchell taps, reading the source's rows in place (`resize_with`). The GPU uploads that base and samples it at the same positions less the cut's offset (`sample_affine` / `sample_warp` take it as their last two parameters; an integer offset subtracts exactly), so the window is the same pixels as before (the pipeline test `a_window_is_sampled_from_its_cut_of_the_source` checks the CPU's are identical; GPU windows stay within 1 LSB of the CPU's, `windows_cut_from_a_big_original_match`). A 1:1 window of a 48 MP ProRAW on a phone uploads ~110 MB where the whole source was 560 MB (plus its upright copy for a rotated photo, and a whole-image prefilter at every zoom between fit and 1:1), and the CPU no longer turns or prefilters the whole image for a window either. A view's stages keep an uploaded source only up to 96 MB (a Preview-level source); a bigger one that a whole-frame render reads (a preview size above the Preview level) is kept once, outside the views' stages, for all views of the photo, and given back when the app idles (issue #323: kept per view it counted against the stage budget on every tick of a drag). Measured with `crates/apphost/examples/drag_bench.rs` in `zoom` mode (48 MP ProRAW, a phone's view): 1:1 went from 3.2 to 1.27 GB, 8x from 2.7 to 1.10 GB, the fit view being 0.39 GB.

The original a window is cut from is held in half floats (`lightcraft_raster::Rgb16f`, 6 bytes a pixel; card #384 stage 2): the engine loads a full-size source for 8-bit renders that way (a picture file is decoded straight to half floats, a raw is developed in floats and narrowed), and the pipeline reads it through `PixelView`: `SourceCut::base` widens only the cut's rows (`resample::resize_view_with`), a whole-frame proxy (Shadows' key, Dehaze's airlight, Upright's analysis) is prefiltered from its rows widened one at a time, and only a whole-frame render at the photo's own size widens it whole, for that render. A render of the half floats is bit for bit what the floats they widen to give; against the original floats an 8-bit render is within one level (`tests_compact`), but where a clipped channel meets a nearly empty one, whose tone mapping turns any rounding into a few levels (112 of 5.4 M pixels of a synthetic ramp, up to 9; 2 values of 800 M on a real 267 MP JPEG, by 1). 16-bit, float and HDR exports read floats. Zoom on the same ProRAW: the pinned original 561 → 282 MB, 1:1 1.02 → 0.72 GB above the fit view, the peak 1.69 → 1.47 GB.
- `library.memory` reports what the engine's caches hold (decoded thumbnail / preview / full-size
  sources, rendered previews) and the GPU renderer's device buffers (allocated, of which pooled
  and retired), and beside them the `catalog`: how many photos it holds and the least their
  records take, which no share of the budget limits. `ui.inspect` → `memory` adds the loupe's
  stage caches (CPU images, GPU buffers), the textures, and the grid's `thumbnails`: how many
  pictures, their bytes, the budget (a quarter of the memory budget) past which the ones off
  screen are dropped (those on screen or asked for in the last two frames stay, over it if need
  be) and the failures remembered (past 1,024 those of photos off screen are dropped).
- Heap profile: build `lightcraft-cli` with `--features dhat-heap`; `library.memory` then also
  reports live/peak heap bytes and the run writes `dhat-heap.json` (`LIGHTCRAFT_DHAT_FILE`), whose
  allocation sites at the peak (`t-gmax`) show who holds the memory.
- Measuring the scenario (import 14 raws from `corpus/raw`, open the loupe, step 12 times):
  `/usr/bin/time -l lightcraft-cli snapshot <files> --script steps.jsonl -o out.png` → "maximum
  resident set size" and "peak memory footprint". Run it several times: the high-water mark is
  noisy (allocator caching, scheduling). On Apple silicon GPU buffers count in the footprint.
- Imports read raw headers only (`lightcraft_raw::probe_info`): no pixel data is decompressed,
  except the first rows a few vendor formats need for facts their headers lack (Nikon NEF: the
  first 128 rows for the masked trailing columns, issue #708).
- One budget (`memory::budget`, default min(25 % of RAM, 1.5 GiB); `LIGHTCRAFT_MEMORY_MB` or
  `app.memoryBudget {mb}`): half for the engine caches (decoded thumbnail / preview / full
  sources and rendered previews, evicted least recently used *across* them; the photo on screen
  stays), a quarter for decodes in flight (`memory::work_gate`: grid thumbnails, neighbour
  prefetch and import probes wait for room, loupe and export loads never wait), an eighth for the
  GPU buffer pool (reuse by best fit within 25 %; freed after 3 s idle). "RAM" honours container
  and cgroup limits: on Linux it is the smaller of `MemTotal` and the process's cgroup memory limit
  (`memory.max`, walking the process's cgroup and up to 64 ancestor levels towards the mount point;
  v1 `memory.limit_in_bytes`), as is merge's 75 %.
- On desktop, after 60 s without rendering, the renderer clears per-view CPU and GPU stage
  caches and frees any buffers they return to the pool. The displayed textures stay on screen.
  The next edit rebuilds the stages. Pending work or a zoom window (including Before and
  Compare) prevents both idle trims so the next pan can reuse the uploaded original.
- Decodes free the file's bytes and the raw samples as soon as they are consumed and colour /
  crop / orient in place. macOS keeps freed large blocks resident ("reusable") until the system
  is short of memory, so the resident size climbed with every photo decoded; the apps install
  `malloc_zone_pressure_relief` as `memory::set_release_hook`, called after each decode, import
  and idle trim.
- Result (M4 Pro, 14 raws, loupe, 12 steps): peak RSS 1.9–2.3 GB → 0.83–0.99 GB, peak footprint
  2.5–2.6 GB → 0.91–0.96 GB, heap peak 930 → ~600 MB; stepping median ~13 ms (unchanged).

## SAM 3 backbone (M12)
AI masks (Object, Subject, Describe) spend almost all of their time in SAM 3's vision backbone, a 32-layer ViT
(`crates/segment/src/vit.rs`, ~4.6 TFLOP plus attention per photo): ~37–40 s on the CPU through candle. With the
`sam` feature, `lightcraft_gpu::sam3::backbone(&WeightReader)` runs it with wgpu compute kernels instead and returns
a `lightcraft_segment::BackboneAccel` for `Sam3::load_accelerated`; the heads stay on candle (the necks: below). It has a
device of its own (like denoise and faces) with the same switches, crash sentinel, shutdown gate and
stop-after-a-device-error handling; any failure is an `Err` and the candle backbone runs instead.
- Same math as `vit.rs`: patch embedding (im2col + matrix product, 24 × 24 position table tiled), `ln_pre`, then per
  layer LN → one q|k|v product (the three weights concatenated) → 2-D RoPE (`rope_tables`, recomputed bit for bit)
  → attention over 24 × 24 windows, or all 5184 tokens in layers 7/15/23/31 → output projection + residual → LN →
  MLP 1024 → 4736 → 1024 with GELU (erf form; A&S 7.1.26, |error| < 1.5e-7) + residual.
- Tokens stay in *window order* (window-major, row-major inside a window) from the patch embedding to the last
  layer: a window is a contiguous range of keys, the position table repeats per window (a bias table indexed by
  row % 576), and global attention does not depend on order (its RoPE table is stored in window order). The last
  kernel writes the `[1024, 72, 72]` channels-first output.
- Kernels (`wgsl/sam3_*.wgsl`): `sam3_matmul` (Y = X · Wᵀ with the checkpoint's `[N, K]` weights as they are,
  64 × 64 tiles, 4 × 4 per thread, k in steps of 16 through padded workgroup memory, bias/GELU/residual in the
  epilogue; written out per tile size with one variable per accumulator), `sam3_attention` (flash style: one query
  per thread, keys and values 32 at a time through workgroup memory, online softmax; the 16 × 5184² scores of a
  global layer never exist; also written out, since arrays indexed in loops spilled to local memory and ran 3.5 ×
  slower), `sam3_ops` (layer norm, RoPE in place with the 1/8 scale folded into q, im2col, the final reorder). No
  subgroups and no shader-f16 needed.
- All 228 dispatches, their parameters (one uniform buffer) and bind groups are recorded once with the weights; a
  forward pass writes the pixels, submits one command buffer per layer and reads the result back once.
- Limits requested: WebGPU downlevel defaults plus 98 MB storage bindings / buffers (the MLP's activations,
  5184 × 4736 floats) and 16 KB of workgroup memory. Device memory: 1.8 GB of f32 weights + 0.2 GB of work
  buffers. When the f32 weights don't fit (out-of-memory while uploading), it retries with f16 weights (pairs
  packed in u32, unpacked with `unpack2x16float`, products still in f32): 0.9 GB, but ~20 × the error (below).
  An adapter short of a limit gets no device (`short_limits`, e.g. "max_storage_buffer_binding_size 67108864 <
  98205696"), nor does one whose device creation fails or panics (the crash sentinel keeps a driver crash from
  repeating on the next start); SAM 3 then runs in candle on the CPU, and `segment.model.status` → `backend.fallback`
  and Settings ▸ Performance ▸ AI masks say why.
- Measured (RTX 5070, Vulkan, `examples/sam3_backbone_bench.rs`): device + kernel compile 0.16–0.3 s (≈1 s with a
  cold driver shader cache), weight upload 1.1 s, first forward 0.43–0.47 s, warm forward 0.43–0.44 s; candle on
  the CPU 36–40 s. Matrix products ~13.5 TFLOP/s (~80 % of the time), attention ~12 TFLOP/s. f16 weights: 0.47 s
  (no faster: the products are compute-bound), upload 2.9 s.
- Accuracy (`tests/it/sam3_backbone.rs`, a photo with a Hugging Face reference from `tools/sam3_reference.py`): GPU vs
  CPU backbone max abs 5.3e-2 at a scale of 223 (max rel 2.4e-4), mean abs 2.2e-5; against Hugging Face the GPU is
  as close as the CPU port (max rel 1.4e-4 vs 2.0e-4). Click masks and a Describe mask ("person") from either
  backbone: IoU 1.0. With f16 weights: max rel 3.8e-3, mean abs 5.4e-4, mask IoU ≥ 0.9997.
- Tests: kernel unit tests against plain loops (`src/sam3/tests.rs`: cut-off tiles, K not a multiple of the tile,
  windowed and global attention, LN, RoPE, im2col/reorder, f16 rounding), skipped without a GPU; the end-to-end
  test runs with `LIGHTCRAFT_SAM3_DIR` set. Tested on NVIDIA (RTX 5070, Vulkan), Apple silicon (M4 Pro, Metal
  through wgpu: first forward 3.1 s, CPU 17.2 s; max rel 4.9e-5, masks IoU ≥ 0.99992) and AMD (RX 7900 XTX on
  Windows 11, DX12 and Vulkan, all four `sam3_` tests: backbone 0.46 s on DX12 and 0.51 s on Vulkan against 26 s in
  candle on the CPU, max rel 4.3e-5 / 5.1e-5; on DX12 Describe, semantic and click masks IoU ≥ 0.9993). Intel is untested.

### SAM 3 necks
After the backbone, the click decoder needs the tracker neck (`tracker_neck`) and Describe the detector's
(`detector_model.vision_encoder.neck`): the same `Sam3VisionNeck` (`crates/segment/src/neck.rs`) with other weights,
three levels each (288², 144² and 72², 256 channels; the 36² level is used by neither head). In candle on the CPU
they took ~2.3 and ~2.6 s per photo, more than the GPU backbone. `BackboneAccel::neck` runs them with the backbone's
device (`crates/gpu/src/sam3/neck.rs`); `Sam3` turns the levels into candle tensors on its device, checks their
sizes and values, and on any `Err` warns once and runs that neck in candle from then on (the other neck and the
backbone stay on the GPU).
- Images are pixel rows (`[pixels, channels]`), so every step is the backbone's matrix kernel. A 2 × 2 stride-2
  transposed convolution is one product per input pixel, `[pixels, cin] · [cin, 4 · cout]` (PyTorch's
  `[cin, cout, 2, 2]` weight laid out as `[(ky, kx, cout), cin]` on upload, the bias repeated 4 ×), GELU (erf)
  between level 0's two in the epilogue. Its output rows hold each pixel's four outputs one after the other; `proj1`
  (1 × 1) doesn't care about pixel order, so one reorder (`unshuffle` in `wgsl/sam3_neck.wgsl`) after it puts the
  pixels of one or two up-samplings in row-major order.
- `proj2` (3 × 3, padding 1) is an implicit GEMM: the matrix kernel with another A-tile loader
  (`wgsl/sam3_conv.wgsl`, spliced in place of the dense one between `// #if dense` marks of `sam3_matmul.wgsl`) that
  reads the 9 · 256 numbers of a pixel's neighbourhood straight from the image (K ordered tap-major, so each vec4 is
  four channels of one pixel; zero outside). The im2col matrix (764 MB at 288²) never exists. The weights go to
  `[cout, ky, kx, cin]` on upload. The last step is `to_chw` with one window over the whole image.
- Built on first use, not with the backbone: the three kernels compile (≈0.2 s with a cold driver cache, a few ms
  warm), the work buffers are made (pixel rows of the backbone, 21 MB, and two 85 MB buffers the steps alternate
  between, shared by both necks), and the neck's weights (~27 MB) are read, laid out and uploaded (~0.1 s). Each
  level is recorded once and is one submission with its own read-back (85 / 21 / 5 MB), so no buffer exceeds the
  backbone's 98 MB limits and no limit is raised. Device memory: ~245 MB with both necks built.
- Measured (RTX 5070, Vulkan, `examples/sam3_backbone_bench.rs`; `--app` times the app's per-photo steps,
  `--cpu-necks` the same with candle's necks): a neck 38 ms warm (level 0: 13 ms of products at ~12 TFLOP/s, the
  rest mostly the 85 MB read-back), first use 0.08–0.12 s (0.4 s with a cold driver shader cache); candle 2.3–3.5 s.
  Per photo in the app's order: click features (the tracker neck plus the tracker's two 1 × 1 convolutions, still
  candle) 0.11–0.19 s instead of 2.0–2.3 s, so encode + click features 0.56–0.69 s instead of 2.4–2.9 s; the first
  Describe 5.1–5.8 s instead of 7.0–7.4 s (the rest of it is the DETR encoder and decoder in candle).
- Accuracy (`tests/it/sam3_necks.rs`, both models fed the same GPU backbone output): every level of both necks within
  max rel 2.1e-6, mean abs ≤ 7.7e-7 of candle; click and Describe masks IoU 1.0.
- Tests: kernel unit tests against plain f64 loops (`src/sam3/neck/tests.rs`: transposed convolutions + reorder
  with odd sides, the 3 × 3 convolution at every border, single-pixel and odd sizes, cut-off tiles, the weight
  layouts, a whole small neck against a transcription of `Neck::forward`); `crates/segment` tests the fallback
  (wrong sizes, NaN) with a fake accelerator.

### SAM 3 DETR encoder
Each text prompt (Describe; Subject's "person") runs the text detector (`crates/segment/src/detector.rs`), whose
DETR encoder fuses the prompt into the 72 × 72 image tokens: ~4–5 s of the ~5–7 s a prompt took on the CPU. The
same accelerator runs it (`BackboneAccel::detr_encoder`, `src/sam3/detr.rs`); `Detector::predict` uses its result
as the encoder memory and runs the rest in candle. Any failure (no such accelerator, out of memory, a wrong-sized
or non-finite result) is logged once and noted (`Sam3::detr_fallback`), and from then on candle runs the encoder
for that model.
- Same math as `detector.rs`, six layers over 5184 tokens of 256: LN (eps 1e-5, PyTorch's default) → self-attention
  (8 heads of 32; q and k from the normed tokens plus their sine position encoding, v from the normed tokens; q | k
  one product with the weights concatenated) → output projection + residual → LN → cross-attention to the prompt's
  32 tokens (k | v one product) with the key-padding bias → output projection + residual → LN → MLP 256 → 2048 →
  256 with ReLU + residual.
- Kernels: the backbone's matrix product (ReLU as a third epilogue activation) and layer norm (with eps 1e-5), and
  `wgsl/sam3_detr.wgsl`: attention for heads of 32 (flash style, written out like the backbone's) whose q, k and v
  come from separate buffers with their own strides and offsets, with an optional per-key bias stored after the
  prompt's k | v (0 or f32::MIN, as candle's `padding_bias`; the running maximum starts at f32::MIN, so a padded key
  weighs exactly nothing and an all-padding prompt averages, as candle's softmax does); and a sum (tokens + position).
- Loaded on the first prompt, not with the backbone: kernels, 38 MB of f32 weights, 80 MB of work buffers (model
  load time and memory before the first Describe are unchanged). 84 dispatches, recorded once; a prompt writes the
  tokens, their position encoding, the prompt's tokens and its padding bias, submits one command buffer per layer
  and reads the memory back.
- Measured (RTX 5070, Vulkan; CPU busy with parallel builds, load ~7–10): the encoder 23–25 ms with uploads and
  read-back (self-attention 2.2 ms a layer at 12 TFLOP/s, products 10–12 TFLOP/s), candle 4.6–5.7 s (3.9–4.4 s on
  an idle CPU). A Describe on a photo already analyzed (second prompt) 6.6 s → 2.0 s. What remains, per prompt:
  CLIP text encoder 0.27–0.46 s, DETR decoder 0.75–1.3 s (of it the box relative-position bias ~75 ms a layer),
  mask head ~0.9–1.4 s (pixel decoder 3 × 3 convs at 144² and 288² ~0.75–1.2 s, 1 × 1 instance projection 0.12 s,
  mask products 25 ms; now on the GPU, below).
- Accuracy (`tests/it/sam3_detr.rs`, the photo of `tools/sam3_reference.py`, prompts "person", "sky", "the red car";
  both models share one GPU backbone, so only the encoder differs): memory max rel 1.7e-6–4.2e-6, mean abs
  2.3e-6–7.7e-6; query logits max abs ≤ 2.5e-4; presence logits ≤ 2.3e-5 apart; boxes ≤ 1.2e-4; the same instances
  and Describe mask IoU 1.0. Kernel unit tests (`src/sam3/detr/tests.rs`): self-attention with 8 × 32 heads and a
  part-empty last workgroup, cross-attention to 32 keys with 0, 1, 5 and 32 real tokens, ReLU, the sum, the eps.

### SAM 3 mask head
A prompt's masks come from the detector's mask decoder (`mask_decoder` in the checkpoint): the encoder memory attends
to the prompt (`prompt_cross_attn`, after its layer norm) and is added to it; the pixel decoder brings it from 72² to
288² in two stages, each nearest 2 × up-sampling + the detector neck's level of that size → 3 × 3 convolution →
GroupNorm (8 groups, eps 1e-5) → ReLU; the 1 × 1 instance projection follows, and each query's mask embedding (the
`mask_embedder` MLP on the decoder's queries) times that is its mask logits. ~0.7–1.4 s per prompt in candle on the
CPU, most of it the 288² convolution. `BackboneAccel::mask_decoder` runs it on the accelerator (`src/sam3/pixel.rs`);
any failure (out of memory, a wrong-sized or non-finite result) is logged once and noted (`Sam3::mask_fallback`), and
candle runs the decoder for that model from then on.
- Interface: the encoder memory, the prompt's tokens and which are real, both neck levels (channels-first, as
  `Features` holds them) and `rows` `[r, 256]` with a bias `[r]` (r ≤ 256), each row a 1 × 1 projection of the pixel
  decoder's output; it returns `[r, 288, 288]`. The detector folds the instance projection into its 200 mask
  embeddings on the CPU (e · (W x + b) = (e W) x + e b: 13 MFLOP instead of the projection's 11 GFLOP), so one
  product `[82944, 256] · [200, 256]ᵀ` on the GPU gives the masks and the CPU fallback stays the candle code as it was.
  SAM 3's semantic segmentation head (the semantic mask Describe and Subject share out to their instances, #1963) is
  another 1 × 1 read-out of the same output, so it is one more row: 201 rows, the last one the semantic mask.
- Kernels: the prompt attention is the DETR encoder's (torch-eps layer norm, products, attention with the padding
  bias); the convolutions are the necks' implicit GEMM; `wgsl/sam3_pixel.wgsl` adds the up-sampling, which adds the
  neck level as uploaded (channels-first, so no separate reorder), and GroupNorm + ReLU: two-pass statistics per
  chunk of 256 pixels (thread = channel, so the loads are contiguous), merged per group with the parallel variance
  formula, then normalized in place. The projection's `[pixels, r]` goes channels-first with `to_chw`.
- Loaded on the first prompt, like the encoder: kernels, 6 MB of weights, 282 MB of work buffers (and an 85 MB
  read-back buffer in host memory). 17 dispatches, recorded once per row count; a prompt uploads the memory (5 MB),
  the prompt, both neck levels (106 MB) and the rows, submits once and reads `r · 288²` numbers back (66 MB).
  Keeping the levels on the device after `BackboneAccel::neck` would save the 106 MB upload (a few ms) but needs an
  image identity in the interface and another 106 MB of device memory per photo; not done.
- Measured (RTX 5070, Vulkan, `examples/sam3_backbone_bench.rs`, quiet machine): the decoder 33 ms warm with the
  uploads and the read-back (by FLOP count about a third of it kernels, the 288² convolution ~8 ms at ~12 TFLOP/s;
  the rest transfers), first use 0.09–0.17 s. Per prompt in the app (`--app`, against `--cpu-masks`): a Describe on a
  photo already analyzed 1.9–2.2 s → 1.04–1.06 s, the first on a photo 2.0–2.1 s → 1.11–1.12 s (2.5 s → 1.65 s with
  the first load); under load (~15, parallel builds) 1.9 s → 1.1–1.2 s. With the CPU-side text cache and one-pass box
  bias as well: a new prompt on an analyzed photo ~0.7 s, a prompt used before 0.45–0.46 s. What remains is in candle
  on the CPU: the DETR decoder (~0.4 s) and, for a new prompt, the CLIP text encoder (~0.25 s).
- Accuracy (`tests/it/sam3_mask_decoder.rs`; both models share one GPU accelerator, so only the mask decoder differs):
  against the decoder transcribed with candle's tensor ops in f64, the GPU's instance features are within max rel
  4.2e-6, mean abs 1.7e-7; candle's own f32 decoder is 1.1e-3–1.5e-3 / 2e-4 from it, all of that from its GroupNorm's
  f32 sums over 2.6 M numbers per group (with those in f64 the f32 transcription is within 1.1e-6). So GPU vs candle,
  all 200 queries' mask logits: max rel 1.0e-3–1.7e-3; the same instances, Describe mask IoU 1.0 ("person", "sky",
  "the red car" on the photo of `tools/sam3_reference.py`). Kernel unit tests (`src/sam3/pixel/tests.rs`): the
  up-sampling + level (odd sizes), GroupNorm + ReLU (cut-off chunks, a mean of 50, 1–8 groups), a two-stage small
  decoder (up-sampling → convolution at every border → GroupNorm) against f64 loops, and the size checks.
- Not done: masks only for the queries above the threshold (`merge` keeps sigmoid(logit) · sigmoid(presence) > 0.5).
  `Sam3::detect` returns all 200 and the reference test (`crates/segment/tests/reference.rs`) checks the
  best-scoring query's mask, which need not pass the threshold; with `rows` it is a matter of passing fewer of them.

### SAM 3 on the GPU: device memory in all
With every part on the GPU (after a photo's analysis and a first Describe): the backbone's 1.8 GB of f32 weights and
0.2 GB of work buffers, both necks ~245 MB, the DETR encoder 38 MB of weights and 80 MB of work buffers, the mask
decoder 6 MB and 282 MB: ~2.7 GB of device memory, ~1.8 GB when the backbone falls back to f16 weights. The parts
after the backbone load on first use, each on its own; one that runs out of memory (or fails otherwise) stays in
candle on the CPU from then on (`Sam3::detr_fallback`, `Sam3::mask_fallback`, the necks per kind) and the others stay
on the GPU. Settings ▸ Performance ▸ AI masks ▸ Run on: CPU keeps all of it off the GPU.

## Open items
- WebGPU in the browser build (async init, single device per canvas).
- Sky/Subject heuristics (replaced by the segmenter in M12); the ProRAW local tone map.
- Streaming or tiled export, and whole-frame GPU preparation, for outputs beyond the buffer limit
  (24 MP+ on WebGPU-default limits, 60 MP+ on most desktop adapters): these now prepare on the
  CPU and finish on the GPU in row bands, with host memory still scaling with the frame. Tile with
  overlap equal to the largest filter radius, with global values (airlight) from a first pass.
- Integrated GPUs much slower than the CPU (issue #78's GT1): a measured per-device choice of the
  faster path for exports.
- Large-radius blurs at full size (dehaze dark channel at 24 MP) dominate the export: a summed-area
  table or a downsampled dark channel would cut them further.
- Noise Reduction drafts reuse the wide planes of the image before the change (as on the CPU) but redo the
  denoise itself every tick: ~5 ms a 2 MP draft on an M1 Max, the slowest slider. A draft could denoise at a
  lower resolution.
