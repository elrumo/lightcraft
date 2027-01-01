# Optional AI models

LightCraft never bundles model weights. Each model is **optional**: it is downloaded only when the user asks, after
the app names its licence, and every file is verified (exact size and SHA-256 where pinned) before use. Without a
model, the feature that needs it says so and everything else works. Results are baked (SAM 3 stores its mask
logits, Lens Blur its estimated depth map; denoise and super resolution store an enhanced image), so renders and
exports never run a model.

`crates/fetch` is the downloader (ordered mirrors, resume, `.part` files, size cap, cancel, pinned SHA-256, pure-Rust
HTTPS) and the engine's `Downloader` runs it on a background thread. What to download belongs to the feature that
needs the model: `crates/segment` (SAM 3), `crates/enhance` (`models::NOMOS_SPAN_2X`: pinned size and SHA-256,
licence, credit), `crates/vision` (SigLIP 2, PP-OCRv6, YuNet + SFace). Inference lives in the same crates.
`crates/engine/src/models.rs` lists them all as one.

Models whose licence allows redistribution (Apache-2.0, MIT, BSD, CC-BY) can be mirrored by LightCraft with their
licence text and attribution next to them; gated or custom-licence models (SAM 3) cannot, and need the user's own
mirror or a manual install ([ai-masks.md](ai-masks.md)).

Today: **SAM 3** (Object and Describe masks, [ai-masks.md](ai-masks.md)), **Nomos Uni SPAN 2×** (Super
Resolution, [super-resolution.md](super-resolution.md)), **MI-GAN** (AI Remove, [ai-remove.md](ai-remove.md), and
Generative Expand: the one model that also runs in the browser, on rten, from `crates/erase`), **LaMa** (Generative
Expand on computers and capable phones, [generative-expand.md](generative-expand.md), also on rten), and Generative
Expand's diffusion models on candle (`crates/diffuse`): **Stable Diffusion 1.5 Inpainting**, **Kandinsky 2.2 Inpaint**
and **SDXL Inpainting**, and **Depth Anything 3** Small or Base (Lens Blur and Depth Range masks,
[lens-blur.md](lens-blur.md): the fp32 ONNX exports on rten, from `crates/depth`, on every device and in the browser).
**DDColor** Tiny and Large (Colorize, [colorize.md](colorize.md), Apache-2.0, trained on ImageNet) are listed and
downloaded here but run by a native frontend in Core ML (`HOST_RUN` in `crates/enhance`): the frontend names them, with
its own mirror, in the host's open options (`hostModels`), and nowhere else are they offered.
The rest of this page is the research behind what to add next
(2026-10-08; read from each repo's LICENSE and each Hugging Face model card — **re-check the licence of a model when
you add it**, and write the verdict and the URL you read in its `ModelSpec`).

Models that are public and ungated (Nomos) are downloaded from their author's own repository, pinned by size and
SHA-256: LightCraft hosts nothing and redistributes nothing. Only a gated model (SAM 3) needs a mirror of our own.

## Managing models

**Settings → AI Models** lists every model in one place. For each: what it is for, whether it is **on this device**
(and the space it takes, with its folder and Show in Folder) or **not downloaded** (its size, and the host it would
come from), its licence and credit, **Use this model** (turn it off and its feature says so and does nothing; the files
stay), **Download…** (asks first, naming the size, the host and the licence), **Cancel Download**, and **Delete…**
(asks first; removes only the model's own files, never anything else in the folder; it can be downloaded again). A
model this build can't run (SAM 3 on an iPhone) is listed as not available, and so is one the device can't hold (the
search model on a phone that may use less than about 3.05 GB: `models.list` → `unavailable` says why). The first time a feature needs its model
it offers the download itself (Object / Describe masks, Super Resolution). The on / off choice is saved with the app
settings (`models_disabled` in `ui.json`).

Two downloads run at once; a model asked for while two run shows as queued (in Settings and as a row of the activity
stack, with ✕) and starts by itself when one ends, in the order asked. A running download shows its sizes, speed and
time left.

Agents get the same through commands: `models.list` (each download's `queued`, `rate` and `etaMs`), `models.download
{id, acknowledged: true}`, `models.cancel {id}`, `models.delete {id, confirm: true}`, `models.setEnabled {id, enabled}`.

## Core ML spike (2026-10-15)

Question: can the models LightCraft already uses (MI-GAN, LaMa) run on Apple's GPU or Neural Engine, so that AI Remove
and Generative Expand are fast on an iPhone, where LaMa is too slow on the CPU today? `tools/coreml_convert.py`
converts the pinned ONNX files (the ones `crates/erase` downloads) to Core ML (ML Program, fp16, iOS 17), checks them
against onnxruntime and times them on an Apple silicon Mac, on a 512 x 512 crop with an ellipse hole (best of three
runs after the first). The Mac was busy (load average in the hundreds) and **no iPhone was used**: read the ratios, not
the seconds.

| Model | Core ML size (ONNX) | CPU | CPU + GPU | CPU + Neural Engine | rten on the CPU |
|---|---|---|---|---|---|
| MI-GAN | 13.5 MB (29.5 MB) | 0.78 s | **0.022 s** | 0.039 s, **wrong answers** | about 0.35 s |
| LaMa | 98.7 MB (208 MB) | 7.8 s | **0.146 s** | 9.1 s | 7 to 11 s |

Against onnxruntime on the GPU path the answers differ by at most 1.7 (MI-GAN) and 4.0 (LaMa) levels of 255, 0.012 and
0.027 on average. Findings:
- **The GPU is the target** (`MLModelConfiguration.computeUnits = .cpuAndGPU`): 16x faster than the CPU for MI-GAN and
  50x for LaMa. Never let MI-GAN reach the Neural Engine (`.all`, `.cpuAndNeuralEngine`): its answer is wrong (errors up
  to 255, most likely fp16 range). LaMa's Neural Engine path ran at CPU speed, and `.all` specialized for 253 s on first
  load (the GPU path took 11 s); Core ML caches the result.
- **LaMa becomes possible on a phone**: 99 MB instead of 208 MB, about 0.15 s on a Mac GPU. An iPhone's GPU is slower
  and its memory tighter: measure there before promising it.
- **Conversion needs two fixes**, both in the script: fixed 512 x 512 shapes folded by onnx-simplifier (LaMa's graph
  is 17,480 nodes of FFT arithmetic, 3,028 after), and LaMa's reverse slices (`x[1:-1][::-1]`, the inverse FFT) rewritten
  as constant `Gather`s because Core ML mis-infers a negative-step slice's shape. MI-GAN's published file takes and
  answers uint8, so its uint8 casts become identities, as `vision::onnxfix` does for rten. The conversion goes through
  onnx2torch (MI-GAN's PyTorch weights are only on Google Drive; the ONNX files are the pinned, verified source).
- **Not done**: an iPhone measurement; the Rust side (an `objc2-core-ml` crate behind the `Painter` trait, `unsafe` only
  in it, `EraseModel` holding an `Arc<dyn Painter>`); where the converted packages are hosted (an `.mlpackage` is a
  folder, so a zip; the code and weights are MIT and Apache-2.0, which allow a mirror with their licence text; the
  Places2 terms are still unverified; LightCraft hosts nothing today).

**Shipped 2026-11-22 for a native frontend** (`lightcraft_vision::host`: the engine prepares the inputs and reads the
answer, the frontend runs the network): MI-GAN as `migan-coreml` (fp16, 512 x 512, on the GPU: 18 ms and 0.44 J a pass
on an M1 Max against rten's 0.40 s and 4.5 J) and Depth Anything 3 Small as `depth-anything-3-small-coreml` (Lens Blur,
on the Neural Engine). Both are listed in `crates/enhance`'s `HOST_RUN` and downloaded from the frontend's own mirror with
their licence text beside them; `fast_painter` and the depth model's `auto` choice prefer them once downloaded.

**And the per-photo models, 2026-11-23** (card #516), all fp16 on the Neural Engine, each checked against its fp32
original on photos before it was pinned:
- the sensitive-content classifiers, `falconsai-nsfw-coreml` and `adamcodd-nsfw-384-coreml` (`Nsfw::host`): on 34 photos
  their probability stayed within 0.0001 and 0.0005 of the fp32 models' and none crossed the line that flags a photo, 15
  and 43 ms a photo on an M1 Max. They keep the models' own scores and stand in for their files on the automatic choice
  of weights;
- SigLIP 2's image tower, `siglip2-b16-224-image-coreml` (`SigLip::set_host_images`), beside the full model, whose text
  tower reads the queries: its vectors at a cosine of 0.9994 or more; of 16 queries every one found the same best photo
  and 15 the same five (the other swapped two that tied within 0.0002); 15 ms a photo. The index keeps the vectors it has;
- YuNet and SFace, `yunet-2023mar-coreml` and `sface-2021dec-coreml`, only for the files they were converted from: in
  People's index (`Faces::with_host`, in place of rten; a photo the frontend fails on is read on rten) and in
  `faces.detect` (`crates/engine/src/face_host.rs`, through the face nets' accelerator seam, so the interpreter still
  checks them against the CPU at half precision's tolerance, `HALF_TOLERANCE`, and falls back on the first error). Over
  44 photos the same 109 of
  110 faces (the other sat on the score line), boxes within 1.7 pixels of the 640 square; the embeddings at a cosine of
  0.99998 (3 of 5,886 pairs of faces moved across SFace's same-person line, all on it); 9 ms a photo and 4 ms a face.

Verdict: **go** for Core ML on the GPU as a faster backend for both models (and LaMa on iPhone), after an iPhone
timing. Not scheduled.

## Runtime

Pure Rust only. The route is **candle 0.9.2 + `candle-transformers` 0.9.2** (already pinned for SAM 3; Metal on
macOS and iOS, CPU elsewhere; SigLIP 2 stays on the CPU on a phone, where copying its tensors to the GPU as they load
would hold its 786 MB token table twice). `candle-transformers` 0.9.2 adds only pure-Rust crates (`fancy-regex`, `regex-automata`,
`aho-corasick`, `serde_plain`; checked with `cargo tree`, and it type-checks for `aarch64-apple-ios`) and ships
`siglip`, `clip`, `dinov2`, `depth_anything_v2`, `hiera`, `segment_anything` (MobileSAM's TinyViT), `mobilenetv4`.
Do not upgrade candle past 0.9.2 until `tokenizers`/Oniguruma (a C library) is out of its dependency tree.
Gaps: no FFT (rules out LaMa), no `grid_sample`, no instance norm (use GroupNorm), slow depthwise convolutions, CPU
only on Windows and Linux.

Rejected: `candle-onnx` (CPU only, needs `protoc`, lacks ConvTranspose, GridSample, LayerNorm, InstanceNorm, Einsum,
DFT), `wonnx` (archived), `tract` (x86 convolutions 3.5–5.7× slower than ONNX Runtime in its own benchmarks, and its
`build.rs` compiles assembly with `cc`). To try if Windows/Linux CPU speed is not enough: Burn + `burn-onnx` (wgpu
on all three OSes, widest op coverage; a second GPU stack, Rust generated at build time, conv speed unmeasured).

## Candidates

"Weights licence" is what the model card says; *not stated* means only the code licence is on record, which must be
settled before LightCraft hosts a mirror.

| Feature | Model | Code / weights licence | Size | Notes |
|---|---|---|---|---|
| Super resolution | Nomos Uni SPAN 2x/4x (compact 2x on CPU) | Apache-2.0 / CC-BY-4.0 | 4.5 MB (1.2 MB) | plain convs; CC-BY needs attribution; training-image provenance undocumented |
| Denoise (sRGB) | SCUNet `real_psnr` | Apache-2.0 / *not stated* | 72 MB | synthetic training data; window attention, tile; works on sRGB, not raw |
| Depth | Depth Anything **3** Small (default) or Base, user's choice | Apache-2.0 / Apache-2.0 | Small 105 MB, Base 412 MB (fp32 graph + `.onnx_data` weights) | **in use** (Lens Blur, `crates/depth`): onnx-community's exports on rten with external data, pinned by revision, size and SHA-256; outputs depth (inverted to nearness); about 3× V2 Small int8's CPU time (2–3 s vs 0.75 s per photo on a loaded Apple-silicon machine, 2026-11-07); Large/Giant are CC-BY-NC (Large 1.1 is Apache-2.0 on its card but 1.4 GB, past the 512 MB loader cap); V2 Small stays as the GPU weights only |
| Face detection | YuNet | MIT / MIT | 0.2 MB | 5 landmarks |
| Face grouping | SFace | Apache-2.0 / Apache-2.0 | 37 MB | trained on MS-Celeb-1M, VGGFace2, CASIA; opt-in |
| Sensitive content (NSFW) | Falconsai `nsfw_image_detection` (ViT-B/16; onnx-community's `model_int8.onnx`) | Apache-2.0 / Apache-2.0 | 87 MB | **in use** (`crates/vision/src/nsfw.rs`, rten; pinned revision, size and SHA-256; opt-in, also on the server): flags, never hides ([hidden.md](hidden.md)); 224 px input, softmax of the `nsfw` logit, flagged at 0.7 (uncalibrated); training data not published; fp16 export (172 MB) is the fallback if int8 stops loading |
| Sensitive content, large (NSFW) | AdamCodd `vit-base-nsfw-detector` (ViT-B/16 at 384 px; its `onnx/model_int8.onnx`) | Apache-2.0 / Apache-2.0 | 89 MB | **in use** (`crates/vision/src/nsfw.rs`, rten on the CPU, or the original 344 MB weights on the GPU (candle, Mac and iPhone; `nsfw-large-gpu`, same scores to within 0.05, about 5x faster); pinned revision, size and SHA-256; opt-in download into `nsfw/large/`): replaces the compact model on `Auto` once installed, with its own scores (`adamcodd-nsfw-384`) so every photo is checked again; about 4x slower per photo on the CPU (more input pixels). Scores 0.01-0.09 on five photos the compact model's pipeline flagged; no labelled library to measure accuracy on here |
| Things in photos (people, animals, vehicles, food: COCO's 80 classes) | Megvii YOLOX-S (`yolox_s.onnx` of its 0.1.1rc0 release) | Apache-2.0 / Apache-2.0 | 36 MB | **in use** (`crates/vision/src/objects`, rten; pinned size and SHA-256; opt-in): filters photos by what they show and how many of it ([search-people.md](search-people.md)). 640 px input. On 235 labelled COCO photos at the cut-off used (0.35): precision 0.84, recall 0.76, the count of a kind exact for 68 % and within one for 87 %; "two people or more" 0.96 / 0.87. YOLOX-tiny (20 MB) 0.86 / 0.70 and -nano (4 MB) 0.87 / 0.58 on the same photos: they miss more, which is what a filter can't afford |
| Eyes closed, smile | MediaPipe Face Mesh V2 + eye aspect ratio | Apache-2.0 / Apache-2.0 | few MB | ships as TFLite; convert once |
| Search, similar, duplicates, keywords | SigLIP 2 B/16 (fallback SigLIP v1, OpenCLIP B/32) | Apache-2.0 / Apache-2.0 | vision 95–190 MB, text 283–565 MB | Gemma SentencePiece tokenizer needed; SigLIP 2 in candle 0.9.2 unverified |
| Personal aesthetic score | linear head on the SigLIP embedding, trained on the user's ratings | n/a | 0 | |
| Objects without SAM 3's 3.4 GB | SAM 2.1 tiny/small | Apache-2.0 / Apache-2.0 | 39–46 M params | `hiera` in `candle-transformers` |
| Sky | Sky U²-Net small | MIT / MIT | ~2 MB | training data not stated |
| Remove (large areas) | MI-GAN | MIT / MIT | 29.5 MB | **in use** (AI Remove, rten; `migan.onnx` from the authors' Hugging Face repo, MIT); separable convs, no FFT; Places2/FFHQ terms unverified |
| Generative expand, large holes | LaMa (big-lama; fp32 ONNX export `Carve/LaMa-ONNX`) | Apache-2.0 / Apache-2.0 | 208 MB | **in use** (Generative Expand on computers and on phones that may use 2 GB, `crates/erase/src/lama.rs`; `lama_fp32.onnx` at a pinned revision, size and SHA-256; its answers on rten match onnxruntime's to 2e-6, checked 2026-10-13); runs on rten as is (its FFTs are MatMul / Einsum / Cos / Sin), checked 2026-10-12: right on a synthetic hole, 7–11 s per 512 × 512 pass on a busy Apple-silicon CPU (MI-GAN: ~1 s), so desktop only; on a square crop widened back to 3:2 it continued sky, sea, bushes and a film border plausibly but softly, a little cleaner than MI-GAN; Places2 terms unverified |
| Deblur, missed focus | Restormer, single-image defocus weights (`restormer-defocus-coreml`) | MIT / MIT (the repository's one licence) | 53 MB (Core ML, fp16) | **chosen** (card #998), a native frontend only, on the GPU and CPU: 0.92 s a 512 px tile on an M1 Max, within 0.5 of 255 of fp32; wrong by up to 35 with every compute unit allowed. Trained on DPDD alone with an L1 loss, nothing generative. DPDD's repository is MIT; terms for the images themselves are not stated (below) |
| Deblur, camera shake | MLWNet, RealBlur-J weights, width 32 (`mlwnet-realblurj-coreml`) | MIT, parts Apache-2.0 / the same (the repository's one licence) | 50 MB (Core ML, fp16) | **chosen** (card #998), likewise: 0.16 s a tile, within 1.0 of 255. The paper and the training options say RealBlur-J alone, from scratch, with a PSNR loss; RealBlur is CC BY 4.0. Its wavelet code says it is modified from `ptwt` (EUPL-1.2), below |
| Generative expand, new detail | Stable Diffusion 1.5 Inpainting (`stable-diffusion-v1-5/stable-diffusion-inpainting`, the 16-bit diffusers files) | CreativeML OpenRAIL-M (use-based restrictions; not OSI) | 2.1 GB | **in use** (`crates/diffuse/src/sd.rs`, candle; computers with 8 GB, phones with a GPU that may use 4 GB): its text encoder, one UNet step and its VAE match diffusers to 2 × 10⁻³ (checked 2026-10-14); see [generative-expand.md](generative-expand.md) |
| Generative expand, new detail | Kandinsky 2.2 decoder-inpaint + the prior's image encoder (OpenCLIP ViT-bigG/14) | Apache-2.0 / Apache-2.0 | 9.0 GB | **in use** (`crates/diffuse/src/kandinsky.rs`, re-written from diffusers; computers with 16 GB): conditioned on the photo's own CLIP image embedding, no prompt; image encoder, UNet and MoVQ match diffusers to 5 × 10⁻⁵ (2026-10-14); the only permissively licensed diffusion inpainting model at a size a computer runs |
| Generative expand, the most detail | SDXL 1.0 Inpainting 0.1 (`diffusers/stable-diffusion-xl-1.0-inpainting-0.1`, 16-bit) | CreativeML Open RAIL++-M (use-based restrictions; not OSI) | 6.9 GB | **in use** (`crates/diffuse/src/sd.rs`, with the added time / text conditioning candle's UNet lacks; computers with a GPU and 16 GB, or 32 GB): its two text encoders, pooled embedding and one UNet step match diffusers to 5 × 10⁻⁴ (checked 2026-10-14) |

**AI Remove, better models (checked 2026-10-17, `remove_eval`, [ai-remove.md](ai-remove.md)).** MI-GAN stays the fast default;
**LaMa** is the High quality option (Apache-2.0, already shipped for Expand). **Stable Diffusion 1.5 Inpainting** with a
removal prompt (`quality: ultra`, experimental) was no better than LaMa on four strokes over real people and
painted a person-shaped blob into one hole, and cropping tighter made every network invent more. **PixelHacker**
(Apache-2.0, 0.8B, best published inpainting scores on Places2 at 512) needs `flash-attn`, `triton` and
`flash-linear-attention`, all CUDA-only: it can't run on a Mac or convert to Core ML until its gated linear attention is
rewritten in plain PyTorch. RORem and OSOR (removal-tuned, SDXL-based) are heavier than SD 1.5 and their weights'
licences (RAIL, FLUX non-commercial) were not cleared. A diffusion model fine-tuned for removal is the thing to try next.

Subject, Sky, People and Landscape masks can use SAM 3's Describe path with fixed prompts for users who have it.

**Generative expand (outpainting), checked 2026-10-12, extended 2026-10-14.** Nothing permissively licensed reaches
Lightroom's (diffusion) quality at a size a phone or browser can run. MI-GAN and LaMa (above) extend simple surroundings
(sky, sea, foliage, texture) at 512 × 512 over the whole canvas, so the new strip is soft and can't hold new objects.
**Built 2026-10-13** ([generative-expand.md](generative-expand.md)): MI-GAN on every device, LaMa on computers,
and Classic (diffused edge colours with synthesized texture) without a download; one whole-canvas pass for the
structure, the photo's grain added by patch synthesis. Windows repainted at full scale were tried and dropped (streaks
far from the photo). **Diffusion added 2026-10-14**, at the user's request, as optional downloads offered by the
device's profile (`crates/diffuse`, on candle; Metal on macOS / iOS, the CPU elsewhere): Stable Diffusion 1.5
Inpainting and SDXL Inpainting (CreativeML OpenRAIL-M / Open RAIL++-M: use, also commercial, is allowed, the
licence's Attachment A lists uses that are not; the app says so before the download, and these are the only
non-OSI licences among the models here besides SAM 3's) and Kandinsky 2.2 Inpaint (Apache-2.0, 9 GB). FLUX.1 Fill
stays out (non-commercial).

## Do not use

- **Non-commercial or research-only weights:** SCRFD, ArcFace and the rest of InsightFace's models, EdgeFace,
  Depth Anything V2 Base/Large and DA3 Large/Giant (the non-1.1 Large), Depth Pro, RMBG-1.4/2.0, SegFormer (and fine-tunes of it),
  Sapiens, Jina-CLIP v2, MobileCLIP, MAT, Zero-DCE, Deep White-Balance, Flare7K, pyiqa (PolyForm Noncommercial).
- **Copyleft code:** RawNIND (GPL-3), YOLO-World and the YOLO face detectors, Aesthetic Predictor V2.5 (AGPL-3),
  NNDemosaicAndDenoise.
- **Trained on MIT-Adobe FiveK (Adobe-derived):** AdaInt, CSRNet, SCI and some Retinexformer weights. There is no
  neural auto tone or white balance here; the classical ones stay.
- **Custom or gated licences:** DINOv3, EdgeSAM (NTU S-Lab), PaliGemma.
- **ADE20K-trained segmenters** (UperNet, OneFormer…): the dataset is research-only; use SAM 3 prompts instead.
- **Deblurring, by licence (read 2026-12-22):** CodeFormer (S-Lab 1.0), DeepRFT (Academic Public License) and Stripformer (an
  MIT text cut to non-commercial use) are non-commercial; DRBNet and IFAN are AGPL-3.
- **Deblurring, generative (maintainer rule, 2026-12-18: they make up detail the photo never had):** DeblurGAN-v2, GFPGAN,
  RestoreFormer++, and any other GAN, face prior or diffusion model, whatever its licence.

## Open questions

- **Raw-domain denoise has no clean open model.** Lightroom's Denoise runs on demosaiced raw; the only raw-trained
  candidate (RawNIND) is GPL-3 code with "GPL-3 + CC-BY-4.0" weights and a CC-BY-SA dataset. Ask the author, clean-room
  a U-Net from the paper, or train our own.
- Weights with no stated licence: SCUNet, MobileSAM, U²-Net, SCHP, BiSeNet; and YuNet's WIDER training data.
- Training-data terms that may restrict redistribution: DIV2K (Real-ESRGAN), Places2 (MI-GAN), MS-Celeb-1M (SFace),
  the Nomos images.
- Deblur's training data, read at the source 2026-12-22: **RealBlur** (MLWNet) is CC BY 4.0, so commercial use is allowed with credit,
  which the model's `LICENSE.txt` gives. **DPDD** (Restormer): the authors' repository is MIT, but neither it nor its README
  says that the licence covers the images, and the project page offered its files for "reasonable academic fair use". Not
  forbidden, not clearly allowed; the maintainer read this and had both models put on the mirror (2026-12-22). MLWNet's `wavelet_block.py` is
  "modified from ptwt", which is EUPL-1.2 (copyleft), though MLWNet publishes it as MIT; none of that source is in our
  repositories, but the converted network computes the same thing.
- Not verified: SigLIP 2 loading in candle 0.9.2, whether `kitoken` (SentencePiece) is pure Rust, Burn's dependency
  tree, MediaPipe `.task` contents, DA3's architecture.
- Face recognition is biometric data (GDPR Art. 9, Illinois BIPA; not verified here, not legal advice): keep it off by
  default, local, with a "delete all face data" action, and never sync face embeddings without consent.
