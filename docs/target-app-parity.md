# Target-app parity: LightCraft vs Adobe Lightroom

> **Last reviewed:** 2026-11-17 · **Target:** Adobe Lightroom Classic 15.5 (August 2026) and Lightroom 9.6 (desktop) · **Changes:** [revision history](#revision-history)

The authoritative assessment of how close LightCraft is to Lightroom. The row-by-row checklist is
[parity-checklist.md](parity-checklist.md); the ranked work list is [gaps.md](gaps.md); deep areas
have their own documents: [raw-parity.md](raw-parity.md), [file-format-parity.md](file-format-parity.md),
[ui-parity.md](ui-parity.md), [hardware-parity.md](hardware-parity.md),
[localization-parity.md](localization-parity.md).

## Headline

| Number | Value | Kind |
|---|---:|---|
| **Feature breadth**, checklist | **83.4%** of 594 in-scope rows (P0 97.0%, P1 92.1%, P2 64.9%) | **measured**: recount of [parity-checklist.md](parity-checklist.md) rows (✅ 1, 🟡 ½, 🚫 left out), the same rule `cargo xtask parity` uses |
| **Feature breadth**, weighted by use | **~77%** | estimated: feature-area table below |
| **Ready for real work** (full target) | **~62%** (range 57–67%) | estimated: weighted sum over the dimensions with written weights, see [below](#ready-for-real-work-mainstream-practitioner-and-essentials-user) |
| **Mainstream practitioner** | **~51%** (range 46–56%) | estimated: weekly areas of a working photographer, depth 74.5% × 0.804 × colour 0.85 |
| **Essentials user** | **~65%** (range 60–70%) | estimated: core features at default settings, depth 78.1% × 0.830 |
| Remaining to **beta** | **~340–600 h** | estimated; ~60% parallelizes |
| Remaining to **full parity** | **~980–1,750 h** | estimated; ~70% parallelizes |
| **Stage** | **alpha** | see [Stage](#stage) |

## The target and how it was measured

- **Target:** Lightroom Classic 15.5 (August 2026; latest per Adobe's release notes) for the
  library, modules and depth; Lightroom 9.6 (the cloud-library desktop app), installed on the
  owner's Mac at `/Applications/Adobe Lightroom CC`, for the interface LightCraft's layout follows.
  Both share the Camera Raw engine.
- **Installed bundle, inspected by listing only** (the clean-room rule forbids reading contents):
  `Info.plist` document types (31 raw extensions, jpg, tif, heic, xmp, catalog bundles); 16
  `.lproj` localizations; `CameraProfiles` (1,500 Adobe Standard and 395 Camera Matching model
  names); `LensProfiles` (3,635 files, 56 makers); `ModelZoo` (37 AI model names). The app was not
  launched.
- **LightCraft side:** origin/main at `b70ae174` (2026-10-10): code counts (226 engine commands, 143
  UI commands, 122 + 10 develop controls, 2,561 tests, ≈ 202,000 Rust lines in 24 crates + 3 apps),
  the checklist rows, raw corpus manifests, locale catalogs, CI workflows, docs.
- **Behaviour and output** were not compared against a running Lightroom in this pass; the
  measured ΔE figures in [raw-parity.md](raw-parity.md) come from earlier work.

**Presence is not parity.** ✅ rows are set by whoever lands a feature and have not been checked
systematically against Lightroom's behaviour; bugs keep turning up in ✅ areas (CR2 colour-filter
phase #85, duplicate Local entries #22, black GPU exports on an Intel iGPU #78).

## By dimension

| Dimension | Breadth | Ready for real work | Remaining | Doc |
|---|---:|---:|---:|---|
| Features (weighted areas below) | ~77% (checklist 83.4%, measured) | ~62% | 600–1,100 h | [Features](#features) |
| ↳ RAW cameras, colour and lens profiles (part of features) | 87% of Adobe's 1,446 models decode (40% verified), measured | ~56% | 255–480 h | [raw-parity.md](raw-parity.md) |
| UI/UX fidelity | ~85% | ~70% | 32–54 h | [ui-parity.md](ui-parity.md) |
| File formats (non-raw: images, sidecars, presets, catalogs) | ~85% | ~70% | 30–55 h | [file-format-parity.md](file-format-parity.md) |
| Hardware | ~50% | ~40% | 40–80 h (+ tethering and printing, counted under Classic modules) | [hardware-parity.md](hardware-parity.md) |
| Localization (12 key languages) | 8 of 12 present | ~64% (mean of the 12, measured) | 130–210 h for the target's set; +135–239 h for Hindi, Arabic, Vietnamese, Korean | [localization-parity.md](localization-parity.md) |
| Performance | ~80% | ~70% | 30–50 h | 24 MP GPU slider 3.9 ms, export 0.3 s (measured, [gpu-pipeline.md](gpu-pipeline.md)); 85k library opens in 1.7–4.7 s; 100k test pending |
| Stability | — | ~60% | 30–60 h | never-crash lints and guards workspace-wide, crash-tested journal, 2,561 tests; CI runs them on Linux x64 (every pull request and push to `main`, `ci.yml`, the shared gate workflow) and FreeBSD (nightly), and the Windows-only code's tests on Windows (`ci-windows.yml`), not the rest on macOS and Windows (gap 9), user reports keep finding bugs in ✅ areas |
| Platforms | macOS, Windows (x64 / x86 / ARM64), Linux (AppImage, deb, rpm, Flatpak, Nix), FreeBSD, web | ~60% | 25–45 h | macOS is where it is tested; the Windows x64 installer is verified on Windows 11 (0.9.1) except for a confirmation after uninstalling from Settings → Apps (#892); web experimental (CPU only) |
| Ecosystem / plug-ins | ~25% | ~15% | 40–80 h + owner decision | no Lightroom SDK equivalent (export, publish, metadata plug-ins); beyond the target: JSON-lines control channel, MCP server with 28 tools + one per command, CLI |
| AI features | ~30% | ~20% | 120–220 h + model decisions | [AI](#ai) (overlaps the masking and Enhance rows; not added twice) |

## Features

Weights are a judgement of what Lightroom users spend their time on (library and develop dominate;
Classic output modules and video are used by few). Breadth and readiness per area are estimated
from the checklist sections and the deep-dive documents.

| Area | Weight | Breadth | Ready | Remaining | Notes |
|---|---:|---:|---:|---:|---|
| Import and library (import, folders, albums, smart albums, keywords, metadata, search, faces) | 15% | 90% | 80% | 25–45 h | checklist A–E 83–92%; robust journal; 85k-photo libraries |
| RAW decoding and camera coverage | 15% | 85% | 85% | 110–205 h | [raw-parity.md](raw-parity.md), measured model by model: 94% of photographers' cameras decode (use-weighted), × 0.9 for per-body bugs; CR3 variants, compressed ORF, HE NEF |
| Colour, camera profiles, render fidelity | 10% | 65% | 35% | 80–150 h | 13 bundled profiles vs Adobe's 1,500; per-file fits median ΔE ~5 vs the camera JPEG, ~10% far off; no fidelity suite ([raw-parity.md](raw-parity.md#colour)) |
| Global develop adjustments (light, colour, curves, grading, effects, detail) | 15% | 93% | 70% | 30–60 h | checklist F 91.7%; character tuned by eye |
| Optics, lens profiles, crop and geometry | 6% | 80% | 50% | 40–80 h | no lens database; crop / Upright complete |
| Masking | 8% | 67% | 45% | 60–110 h | checklist K 67.4%; AI masks heuristic or SAM 3 without mirror |
| Remove, heal, Enhance (denoise, Raw Details, Super Resolution, Lens Blur) | 7% | 45% | 30% | 70–130 h | checklist I 75%, P 0%; Lens Blur 🟡 (2026-10-14, not yet re-weighed) |
| Presets, profiles, versions, history, sync | 5% | 95% | 85% | 8–15 h | |
| Export | 6% | 89% | 75% | 15–30 h | checklist S 88.9% |
| Merge and HDR | 3% | 85% | 60% | 20–35 h | merge 63% (HDR merge 🟡: AI Denoise on merged DNGs, JPEG response, memory; gap 29; panorama and HDR panorama verification in moving scenes, gap 46), HDR 80% (HDR display on macOS; not on Windows and Linux; the hours are those of the last review) |
| Views, compare, zoom, culling | 5% | 90% | 70% | 15–30 h | zoom detail P0 gap |
| Classic output modules (Map, Book, Slideshow, Print, Web, publish, tethering) | 4% | 15% | 10% | 90–150 h | Classic extras 48% counts many small keys; the modules themselves are mostly ⬜ |
| Video | 1% | 0% | 0% | 25–45 h | clips import with a poster frame (H.264 / HEVC), can be trimmed, given a poster frame, edited and exported as H.264 MP4; no player in the desktop and web apps, no hardware encoder |
| **Weighted** | 100% | **~77%** | **~62%** (62.2%) | **600–1,100 h** | |

## AI

Lightroom 9.6 ships 37 on-device models (names listed from its `ModelZoo`), covering subject, sky,
portrait, skin and object selection with refinement, depth estimation, denoise, dust detection,
reflections removal, distraction / people detection, culling scores (eyes open, blur, aesthetics) and
search embeddings; generative remove runs in Adobe's cloud.

| Feature | LightCraft | Status |
|---|---|---|
| 2026-10-12 | minor | Mamiya MEF decoded (raw-parity.md): 241 verified, 35 unsupported; rounded numbers unchanged |
| 2026-10-12 | minor | Epson ERF decoded (raw-parity.md): 240 models verified, 229 preview-only; shares and rounded numbers unchanged |
| Subject / Background masks | SAM 3 when available (Find Subject's people / animals at the focus point or likeliest subject, else the object there; Background its inverse); without it, classical heuristics or the file's own DNG semantic mattes | 🟡 |
| People (faces, body, hair, skin…) and Landscape masks | — | ⬜ |
| Sky / Object / Describe masks | SAM 3 in pure Rust (Metal on macOS; elsewhere the image encoder, necks and text detector's DETR encoder and mask decoder on the GPU through wgpu, the rest of the heads on the CPU, CPU fallback); opt-in 3.4 GB download, no mirror configured; Sky falls back to legacy detection without the model; old Sky shapes retain their original rendering | 🟡 |
| Depth range mask, Lens Blur | the photo's own depth (Portrait HEIC / JPEG, DNG 1.5) or Depth Anything 3 Small / Base (Apache-2.0, opt-in 105 / 412 MB); refine brushes ([lens-blur.md](lens-blur.md)); from upstream also a focus mask (the subject or any mask, e.g. an Object mask), Transition and a focus Shape with disc bokeh | 🟡 |
| AI Denoise | Bayer only, built-in classical denoiser out of the box, RawNIND weights as a download after accepting its terms (CC BY 4.0) or user-installed weights, pure-Rust CPU / GPU | 🟡 |
| Raw Details, Super Resolution | — | ⬜ |
| Generative remove, distractions, reflections | — (generative is out of scope: cloud) | ⬜ |
| Dust detection | ✅ | ✅ |
| Faces / People | YuNet detection, SFace / AuraFace recognition (opt-in downloads), People view | ✅ (MVP, [faces.md](faces.md)) |
| Assisted culling | focus, bursts | 🟡 (no eyes-open / aesthetics scores) |
| Auto (tone), adaptive presets | Auto measures each photo and moves only what it needs ([auto.md](auto.md)), not compared with Lightroom's Auto; no adaptive presets | 🟡 |
| Natural-language search | — | ⬜ |

**Blocked on a model strategy** (maintainer decision): licensable weights or our own training;
pure-Rust inference is proven (faces, SAM 3, denoise).

## Ready for real work, mainstream practitioner and essentials user

Three readiness numbers. The full number is a weighted
sum over the dimensions with written weights. Mainstream and essentials take the weighted depth of
the areas their user touches, then apply written multiplicative discounts for what still stops real
work. Each has its own hours to ~95%, calibrated as in [How hours are calibrated](#how-hours-are-calibrated)
(essentials ⊂ mainstream ⊂ full):

| Audience | Ready | Opus 5.5 agent wall-clock hours to ~95% | Work that dominates |
|---|---:|---:|---|
| Full target (ready for real work) | **~62%** | **980–1,750 h** (~70% parallelizes) | raw colour, lens and camera data; AI models; Classic output modules; localization; plug-in ecosystem |
| Mainstream practitioner | **~51%** | **440–820 h** (~60% parallelizes) | camera colour and render fidelity; CR3 / compressed ORF / HE NEF; lens database; subject / sky masks; Lightroom XMP exchange; stability |
| Essentials user | **~65%** | **160–300 h** (~50% parallelizes) | default raw look for popular cameras; launch stability; basic-slider feel; opening CR3 / HEIC files people send |

### Full target (ready for real work): ~62%

Weighted sum over the dimensions of [By dimension](#by-dimension) (AI is left out because it
overlaps the masking and Enhance feature areas). RAW decoding and camera colour are their own rows,
valued from the model-by-model measurement in [raw-parity.md](raw-parity.md):

| Dimension | Weight | Ready |
|---|---:|---:|
| Features: the other 11 areas, weighted depth from [Features](#features) | 45% | 60.9% |
| RAW decoding and camera coverage | 9% | 85% (94% use-weighted × 0.9) |
| Camera colour and default rendering | 6% | 35% |
| UI/UX fidelity | 8% | 70% |
| File formats (non-raw) | 6% | 70% |
| Hardware | 3% | 40% |
| Localization | 3% | 64% |
| Performance | 6% | 70% |
| Stability | 8% | 60% |
| Platforms | 4% | 60% |
| Ecosystem / plug-ins | 2% | 15% |
| **Weighted sum** | 100% | **61.7% ≈ 62%** (range 57–67%) |

Mainstream comes out lower than full: its scope is the raw-develop core, where LightCraft is weakest
(camera colour, CR3 coverage), and its discounts are multiplicative, while the full sum is lifted by
strong library, presets, UI and format dimensions.

**Why the numbers moved with the RAW measurement:** decoding measured model by model against
Adobe's list is better than the earlier 50% estimate (84% of photographers' cameras decode, 76% after
a bug discount), colour is lower (35%, was 40%) and is now its own row. Net: full +2 points.
Mainstream now carries colour as a ×0.85 discount on top of the measured coverage (−2 points);
essentials replaces its guessed 45% raw look with 84% × 0.75 (+1 point).

### Discounts (evidence: open issues from users, 2026-10-10)

| Discount | Mainstream | Essentials | Evidence |
|---|---:|---:|---|
| Interaction fidelity / UI clarity | ×0.95 | ×0.95 | brush live preview gaps and feathering (#517, #518); crop artefacts and limits (#731, #742, #770, #771); Compare white-balance selector (#743–#745); low-res slider previews (#330); dialogs taller than the window (#781); mouse-wheel scroll (#714) |
| Stability on real machines | ×0.92 | ×0.92 | launch and quit crashes or silent startup failures (#250 macOS 12 Intel, #315 Windows Intel GPU, #431 Intel Mac, #260, #462, #783 Linux / Nouveau, #790 Windows installer, fixed in 0.9.1); tests run in CI on Linux x64 and FreeBSD (nightly), not on macOS or Windows (gap 9) |
| File exchange with Lightroom users (mainstream) / opening files people send (essentials) | ×0.92 | ×0.95 | Adobe XMP sidecars change colours (#290), XMP CameraProfile ignored (#204), Guided Upright and catalog Upright not carried over (#205), catalog import fails (#599), same Light values render differently (#523, #209), no write-back to `.lrcat`; for casual users: CR3 beyond verified bodies, unsupported ORF variants, HE NEF open as previews (#473, #485, #556), HEIC trouble (#693) |
| **Product** | **×0.804** | **×0.830** | |

### Mainstream practitioner: ~51%

A working photographer (wedding, portrait, events, landscape) shooting raw on one current camera,
weekly: import, cull, develop, a few masks, sync a look, export. Excluded: Classic output modules,
video, generative / cloud AI, plug-ins, tethering and other specialist hardware, languages other
than the user's own.

| Area | Weight | Depth |
|---|---:|---:|
| Import and library | 18% | 80% |
| Cull: views, compare, zoom, ratings | 12% | 70% |
| Raw decoding for their camera | 27% | 94% (measured use-weighted share whose camera fully works, [raw-parity.md](raw-parity.md#by-use-estimated)) |
| Global develop adjustments | 15% | 70% |
| Crop, geometry, lens corrections | 6% | 50% |
| Masking (manual, subject / sky; no generative) | 8% | 45% |
| Heal / remove (no generative), denoise | 5% | 40% |
| Presets, copy / paste / sync | 5% | 85% |
| Export | 4% | 75% |
| **Weighted depth** | 100% | **74.5%** |

Colour fidelity is a written discount, **×0.85**: most raws start near the camera's own look (median
ΔE ~5), about 10% far off (ΔE ~18), none calibrated to Adobe Standard, so a working photographer
corrects colour by hand (33 open colour issues). 74.5% × 0.804 × 0.85 = **~51%** (range 46–56%).

### Essentials user: ~65%

A casual photographer with default settings: import, look through, rate, fix a few photos with the
basic sliders, crop, apply a preset, undo, export JPEGs.

| Feature | Weight | Depth |
|---|---:|---:|
| Import photos | 15% | 80% |
| Browse grid and detail view | 10% | 85% |
| Rate and flag | 5% | 90% |
| Basic sliders (exposure, contrast, highlights, shadows, white balance, vibrance / saturation) | 22% | 70% (slider strength differs from Lightroom, #196, #521) |
| Auto | 5% | 65% (#318) |
| Crop and straighten | 10% | 80% |
| Presets and profiles | 8% | 80% |
| Undo and history | 5% | 90% |
| Their camera's raws: decode × default look | 10% | 70.5% (94% whose camera fully works × colour factor 0.75) |
| Export JPEG | 10% | 85% |
| **Weighted depth** | 100% | **78.1%** |

78.1% × 0.830 = **~65%** (range 60–70%).

### User evidence (GitHub issues, excluding the four maintainers)

- 324 issues from 159 users; 162 open. 8,719 stars, 2,698 forks (2026-10-10).
- Of the 162 open: **~92 core-path bugs** (33 colour / rendering, 16 decoding, ~36 UI / workflow, 7
  launch / stability), ~11 developer / test infrastructure, **~59 feature requests or niche asks**
  (plug-ins, mobile, sync servers, tablets, MIDI, geocoding, themes).
- Praise in issue text (love / amazing / great work / awesome): ~14 issues; "thank you" in 27.
  **No explicit "switched from Lightroom" report** was found ("switched" matches 6 issues, none a
  switch report).
- Reading: strong interest, but most open user issues are core-path, and raw colour dominates them,
  so the mainstream number is held down by default rendering rather than missing features.

### Why the full number moved (55% → 46% → 59%)

The first figure (~55%) was the feature depth "pulled down" by an unwritten judgement. A later pass
applied the mainstream discounts to it (~46%). The full number is a weighted
sum over the dimensions, so it is now that sum with the weights written above: ~59%. No new
evidence. The stage stays **alpha**.

## Stage

**Alpha.** Core workflows exist end to end (import, cull, develop, mask, export, catalog migration),
but ready-for-real-work is ~62%, below the ~75% beta bar, and the main file formats have blocking
gaps: Canon CR3 decodes from sensor data on 26 verified bodies, unsupported ORF variants and HE NEF use embedded previews when available, while colour on every non-DNG raw is estimated rather than measured.

**Alpha gate:** all six core workflows (import, cull, develop, save and reopen, batch looks, export)
work end to end on macOS; see the table in [roadmap.md](roadmap.md#alpha-gate). The partial rows (CR3
variants, HE NEF as previews) degrade but don't block a workflow.

**To beta:** ~14 points of readiness, **~340–600 h**: the `B` gaps in [gaps.md](gaps.md)
(~230–430 h), plus burning down the ~92 open core-path user issues (40–80 h) and stability work
around them. Beta needs: remaining CR3 variants and
HE NEF decoding from sensor data; measured colour for the popular models and a fidelity suite with
scores; Subject / Sky / People masks; a lens profile database for the
popular lenses; tests in CI on macOS and Windows, and the GPU tests in CI.

## How hours are calibrated

Hours are Opus 5.5 agent wall-clock hours, one session working sequentially, including tests and
verification. Calibrated on this repository's history (git log and GitHub PR open-to-merge times):

- **Project pace:** first commit 2026-09-30; by 2026-10-10, 1,066 non-merge commits and 325 merged
  PRs, commits in 159 distinct clock hours, with 4–6 parallel agents plus community contributors.
  On 2026-10-02 the ROADMAP recorded ≈ 105–145 agent-hours spent; M0–M13 took ≈ 25 active hours with
  parallel agents against an up-front estimate of 110–170 h.
- **UI and library rows:** a lead agent closed ≈ 45 checklist rows in ≈ 5 h (2026-10-01) and ≈ 60 in
  ≈ 12 h (2026-10-02): 6–12 minutes per small row.
- **Raw decoders:** RW2 in every format 6.5 h (#215), compressed RAF 8.6 h (#282), CR3 CRX 10 h
  (#279), NEF lossy after split 4.7 h (#633), ORF 12.8 bpp 1.7 h (#651), HEIC 7 h (#609).
- **Large features:** AI RAW denoise 8.3 h (#384, 12.8k lines), SAM 3 masks 14.9 h (#162),
  HDR editing and export 2.3 h (#646, on existing groundwork), contact-sheet PDF (#563), German UI
  13.8 h (#267).
- PR open time includes queueing and review, so these are upper bounds per feature; the ranges add
  a long-tail factor of 1.3–1.5× for verification against real files.

### Why the estimate went up

The previous estimate (2026-10-02, kept below) was ≈ 270–505 h to full parity. It counted checklist
rows only. New evidence since: the target's own lists (≈ 1,000 dedicated camera models, 3,635 lens
profiles, 37 AI models, 16 languages) measured from the installed bundle; per-maker verification
counts; that CI then tested only FreeBSD; and the added dimensions (localization, stability,
platforms, ecosystem). The raw-codec package it estimated at 40–80 h took roughly that and closed
most of its list; what remains is the data-heavy part (colour, lenses, models) it did not count.

## History of the numbers

| Date | Checklist (all / P0 / P1 / P2) | Ready for real work | Remaining to full parity | Source |
|---|---|---|---|---|
| 2026-12-22 | 83.4% / 97.0% / 92.1% / 64.9% (594 rows) | not reassessed | not reassessed | upstream main merged through 6fec379e3: both sides' rows, upstream's downgrades of ✅ rows kept |
| 2026-11-15 | 83.7% / 97.8% / 92.4% / 62.5% (575 rows) | ~62% full · ~51% mainstream · ~65% essentials | unchanged | upstream v0.21.1 merged into the fork: both sides' rows, 581 raw models verified, compressed ORF preview-only again |
| 2026-10-20 | 84.3% / 98.0% / 93.9% / 61.2% (554 rows) | ~61% full · ~51% mainstream · ~65% essentials | unchanged | the colour mixer fitted to Lightroom's single-slider exports (still 🟡); Calibration ✅ → 🟡 after an EOS R6 edit showed it far weaker than Lightroom's |
| 2026-10-16 | 84.3% / 98.3% / 94.5% / 60.0% (550 rows) | ~61% full · ~51% mainstream · ~65% essentials | unchanged | browser export runs on a Web Worker instead of freezing the page; one new 🟡 row (LR-BEHAV-WEB-EXPORT) |
| 2026-10-15 | 84.3% / 98.3% / 94.8% / 60.0% (549 rows) | ~61% full · ~51% mainstream · ~65% essentials | unchanged | upstream merged up to 0da998f2 (Slideshow, Print, 545 verified models) with this fork's rows counted |
| 2026-10-12 | 81.1% (unchanged) | ~61% full · ~51% mainstream · ~65% essentials | unchanged | 22 more CR3 bodies verified (raw-parity.md) |
| 2026-10-10 (RAW) | 81.1% (unchanged) | ~61% full · ~49% mainstream · ~64% essentials | unchanged | RAW measured model by model against Adobe's list; RAW decode and colour as explicit rows |
| 2026-10-10 (final) | 81.1% (unchanged) | ~59% full (weighted sum) · ~51% mainstream · ~63% essentials | full 1,000–1,800 h · mainstream 450–840 h · essentials 160–300 h | no new evidence |
| 2026-10-10 (later) | 81.1% (unchanged) | ~46% full · ~51% mainstream · ~63% essentials | 1,000–1,800 h | full × discounts (superseded) |
| 2026-10-10 | 81.1% / 98.0% / 95.1% / 46.9% (517 rows) | ~55% | 1,000–1,800 h | this re-measure |
| 2026-10-08 | 79.7% / 98.2% / 95.6% / 41.6% (509 rows) | 60–70% | — | ROADMAP *Where we stand* |
| 2026-10-02 | 75.6% | — | 270–505 h (cloud parity without AI / Classic: 130–255 h) | ROADMAP *Parity estimate* |

The 2026-10-08 assessment by dimension, kept for evidence: feature checklist 79.7%; RAW coverage
~55%; colour and image quality ~55–65%; AI and computational ~15–20%; workflow and library ~85%
(single machine); Classic modules ~30%; HDR and video ~25%; platform and robustness ~70%. By kind of
user: JPEG / DNG shooter ~85%; Nikon / Sony / Panasonic / older-Canon ~65%; Fujifilm ~65%; Canon
CR3 / Olympus compressed ~45%; Classic power user ~45%; relies on AI ~25%. Today's numbers per user:
JPEG / DNG ~75%; Sony, Panasonic, Fujifilm ~60%; Nikon ~55% (HE NEF); Canon CR3 ~40%; OM / Olympus
~30%; Classic power user ~40%; relies on AI ~20%.

The 2026-10-02 effort table, kept for calibration: remaining P0/P1 UI 5–10 h; raw codecs 40–80 h;
lens database 15–30 h; video 20–40 h; AI 80–150 h; HDR 15–25 h; Classic modules 60–100 h; smaller
P2 items 12–25 h; look tuning, performance, packaging, hardening 25–45 h.

## Revision history

| Date | Change | Summary |
|---|---|---|
| 2026-12-22 | minor | Upstream LightCraft main merged through 6fec379e3: compressed ORF decodes through the shared decoder, the Map view gains upstream's saved locations and track logs, film negatives have a second, film-model conversion; checklist rows merged from both sides and recounted 83.4% of 594 in-scope rows (P0 97.0%, P1 92.1%, P2 64.9%), the percentages below remain the 2026-11-15 count |
| 2026-11-17 | minor | Upstream LightCraft main through aa08a7706 (v0.22.0; 159 commits since the previous sync) merged, including later shared Craft image-codec, PDF print, MIME and plist cutovers; the measured percentages below remain the 2026-11-15 count. |
| 2026-11-15 | minor | Upstream v0.21.1 merged (1,219 commits): checklist recounted 83.7% of 575 in-scope rows (P0 97.8%, P1 92.4%, P2 62.5%); RAW coverage regenerated with both sides' decoders (Canon CRW from upstream; pre-X FinePix, GoPro GPR, Coolpix and the Olympus work from the fork): 581 verified (40%), 87% of Adobe's 1,446 models decode, ~95% use-weighted (86% on a verified body); compressed ORF stays preview-only (upstream withdrew its decoder, #3775); Ready for real work ~62% as upstream; Stability counts the Windows leg; the discount table's Stability and File exchange rows, listed three times by earlier merges, listed once |
| 2026-11-15 | minor | Lens Blur renders with AI subject focus and per-mask bokeh (the AI table's 🟡 and the missing depth map are unchanged); survey layout, opened-library folder safety, direct Lightroom backup-zip import, legacy shutter repair and the Highlights/Shadows block fix landed; craft-libs cutover (TIFF/JPEG/JXL/GIF/PSD/HEIF/raw, metadata, gain maps); v0.21.0 and v0.21.1 released. Headline numbers, coverage and estimates were not re-measured. |
| 2026-11-18 | minor | New Subject / Background selections run SAM 3 when available (Find Subject's selection, Background inverted), falling back to the heuristics without the model; numbers unchanged |
| 2026-11-03 | minor | New Sky selections prefer SAM 3 with the fixed sky prompt, falling back to legacy detection without the model, including mask components; existing edits keep their rendering. Gap 5 remains open; readiness and checklist status unchanged |
| 2026-11-07 | correction | Compressed ORF sensor support withdrawn pending provenance review; embedded preview fallback remains. Coverage regenerated without the removed decoder: 557 verified, 665 unverified, 187 preview-only, 37 unsupported; 94% use-weighted coverage. |
| 2026-10-27 | minor | Upstream merged again (up to v0.14.0); checklist recounted 84.5% of 561 rows; percentages as in each entry |
| 2026-10-25 | minor | Camera support from community pull requests integrated (X-Trans III Kelvin #2514, Blackmagic DNG #1305, two-field Coolpix #672, pre-X FinePix #2316, GoPro GPR #2787) and the Olympus family work (ORI files, five more uncompressed bodies verified, ORF preview details, aspect crop); Coolpix 5700, 8400 and 8800 move from unsupported to verified; RAW: 86% of Adobe's models decode, 40% verified (575), use-weighted share unchanged at ~94% (86% on a verified body); Canon CRW (#2512) and Nikon HE (#896) held back on clean-room provenance |
| 2026-10-25 | minor | Upstream #2787: GoPro GPR (VC-5) decoded (raw-parity.md): 556 verified, 28 unsupported; 84% of Adobe's models decode (was 83%); rounded readiness numbers unchanged |
| 2026-10-24 | minor | Upstream merged again (up to v0.13.0); CI is the shared gate workflow on Linux x64, so the Stability row no longer counts the macOS and Windows jobs; percentages as in each entry |
| 2026-10-20 | minor | Checklist recount 84.3% of 554 rows (P0 98.0%, P1 93.9%, P2 61.2%); colour mixer fitted to Lightroom exports, Calibration ✅ → 🟡 |
| 2026-10-19 | minor | Removed the mentions of a native app that moved to its own repository (the HDR row no longer lists iOS display); percentages unchanged |
| 2026-10-16 | minor | Browser export off the page's thread: new checklist row LR-BEHAV-WEB-EXPORT 🟡 (549 → 550 rows, P1 94.8% → 94.5%); other numbers unchanged |
| 2026-11-05 | minor | AI table: Lens Blur ⬜ → 🟡 (subject- or mask-focused disc blur, no depth map); headline numbers unchanged |
| 2026-11-04 | minor | Compressed ORF support was introduced in #3775; subsequently withdrawn pending provenance review. Earlier clean-room and verification claims are withdrawn; compressed files use embedded previews when available. See [ORF status](orf-compression.md). |
| 2026-10-16 | minor | LR-PROF-CAMERACOLOR: bundled Nikon D780, D750 and D90 profiles; the count of bundled profiles corrected to 13 with #3022's ILCE-7RM5 and the EOS D60 (it still read 5) |
| 2026-10-24 | patch | Stability, the stability discount, the Beta-needs list and the estimate history: tests run in CI on Linux x64 since #2667 (FreeBSD nightly), not on macOS or Windows (gap 9); percentages and hours unchanged |
| 2026-10-24 | patch | AI Denoise row: RawNIND weights (CC BY 4.0, #1760) are a download in the app (terms accepted first) instead of user-installed only; status and percentages unchanged |
| 2026-10-23 | minor | AI Denoise runs without a model (built-in denoiser); percentages unchanged, since it is a classical filter and Bayer-only |
| 2026-10-13 | minor | Canon CRW decoded (clean-room, craft-libs `crates/crw/clean-room/`): 551 models verified with the coverage sweep (557 with MRW after merging main), Canon preview rows 21 → 6; RAW decoding unchanged |
| 2026-10-19 | patch | Stability note: tests run in CI on Linux x64 (every PR) as well as FreeBSD; macOS and Windows remain (gap 9) |
| 2026-10-22 | minor | Tone Curve input histogram (#987); headline counts and readiness estimates unchanged. See [the stage contract](tone-curve-input.md). |
| 2026-10-19 | minor | Localization ~55% → ~64% (mean of the 12 key languages): Indonesian (`id`) catalog, every message but What's New; full target 61.2% → 61.5% (still ~61%) |
| 2026-10-19 | patch | Platforms: the Windows installer is no longer listed as unverified (the 0.9.1 x64 MSI is tested on Windows 11; a confirmation after uninstalling from Settings → Apps, #892, remains); #790 noted as fixed in 0.9.1; percentages and hours unchanged |
| 2026-10-21 | minor | Panorama and HDR panorama marked partial (#1765): omitted photos are reported; verification remains unresolved. Checklist recount 83.5% to 83.3% (543 rows); refreshed the stale headline from the checklist. Readiness estimates unchanged |
| 2026-10-17 | minor | Object / Describe masks: SAM 3's text detector mask decoder also on the GPU outside macOS; status unchanged |
| 2026-10-17 | minor | Object / Describe masks: SAM 3's necks and text detector's encoder also on the GPU outside macOS; status unchanged |
| 2026-10-17 | minor | Object / Describe masks: SAM 3's image encoder runs on the GPU through wgpu on Windows and Linux (CPU fallback); status and numbers unchanged |
| 2026-10-14 | minor | Localization ~52% → ~55% (mean of the 12 key languages): de, es, fr, ja and uk catalogs filled |
| 2026-10-14 | minor | Merge and HDR: merge 100% → 88% (LR-MERGE-HDR ✅ → 🟡 after testing on real 67 MP brackets; gap 29); area percentages unchanged |
| 2026-10-14 | minor | Gap 4 (full-resolution zoom) closed: removed from the interaction-fidelity notes, the alpha-gate partial rows and the beta needs; headline numbers and the ×0.95 interaction factor unchanged |
| 2026-10-18 | minor | Minolta MRW decodes from sensor data; 6 Konica Minolta bodies verified; headline numbers unchanged |
| 2026-10-14 | minor | Camera-coverage sweep (#1327): 30 models verified on 40 CC0 files (`coverage_sweep_corpus.rs`, `coverage-sweep.tsv`; `docs/raw/coverage.py` 515 → 545 verified rows); the counts above are not re-measured here. Sensor verification does not establish colour parity (#1277); headline numbers unchanged |
| 2026-10-14 | minor | RAW: 82% of Adobe's models decode, 36% verified (integration batch 36) |
| 2026-10-14 | minor | Lens Blur and Depth Range masks landed (AI table ⬜ → 🟡; LR-EDIT-LENSBLUR 🟡, LR-MASK-DEPTHRANGE ✅); the Remove / Enhance area is not re-weighed yet, percentages unchanged |
| 2026-10-12 | minor | UI/UX remaining 34–58 h → 32–54 h (canvas tools by keyboard); headline numbers unchanged |
| 2026-10-12 | minor | UI/UX remaining 40–70 h → 34–58 h (accessibility audit landed, ui-parity.md); percentages unchanged |
| 2026-10-11 | minor | Stability evidence: tests in CI on Linux, macOS and Windows (`ci.yml`, #1050), GPU equivalence on software adapters; not green on `main` yet, so the ×0.92 stability discount and the numbers are unchanged |
| 2026-10-12 | minor | Minolta MRW decoded (raw-parity.md): 241 models verified, 222 preview-only; use-weighted shares and the rounded numbers unchanged |
| 2026-10-12 | minor | File-exchange discount: "HEIC trouble (#693)" is no longer among its reasons (HEIC decodes in release builds since #609 and keeps its EXIF and XMP since #693); the factor (×0.92 / ×0.95) is not re-measured and stays as it is |
| 2026-10-12 | patch | File-exchange evidence: Lightroom's saved Upright correction is kept from XMP sidecars (#205); Guided Upright and catalogs aren't carried over yet; the ×0.92 / ×0.95 discount and all numbers are unchanged |
| 2026-10-12 | minor | 22 more CR3 bodies verified on one CC0 file each (raw-parity.md): use-weighted share whose camera decodes 85% → 92%, RAW decoding 77% → 83%; full 60.7% → 61.2% (~61%), mainstream depth 72.1% → 74.0% (~49% → ~51%), essentials depth 77.5% → 78.0% (~64% → ~65%) |
| 2026-10-12 | minor | 117 Nikon and Fujifilm bodies verified (raw-parity.md): use-weighted share whose camera decodes 85% → 86%, RAW decoding 77% (unchanged); mainstream depth 72.1% → 72.4%, essentials depth 77.5% → 77.6%; headline numbers unchanged |
| 2026-10-12 | minor | File-exchange discount: "HEIC trouble (#693)" is no longer among its reasons (HEIC decodes in release builds since #609 and keeps its EXIF and XMP since #693); the factor (×0.92 / ×0.95) is not re-measured and stays as it is |
| 2026-10-11 | minor | EOS R5 Mark II CR3 verified (raw-parity.md): use-weighted share whose camera decodes 84% → 85%, RAW decoding 76% → 77%; full 60.6% → 60.7%, mainstream depth 71.8% → 72.1%, essentials depth 77.4% → 77.5%; the rounded numbers (~61%, ~49%, ~64%) are unchanged |
| 2026-10-10 | minor | RAW measured model by model (raw-parity.md): RAW decoding (76%) and colour (35%) are explicit rows of the full sum (59% → 61%); mainstream uses the use-weighted 84% plus a ×0.85 colour discount (51% → 49%); essentials uses 84% × colour 0.75 (63% → 64%); beta ~14 points |
| 2026-10-10 | minor | Full number restored to an additive weighted sum over the dimensions (~59%; no new evidence); hours to ~95% for each of the three audiences; beta distance ~16 points |
| 2026-10-10 | minor | Added mainstream practitioner (~51%) and essentials user (~63%) numbers; full ready re-derived from written weights × discounts (55% → 46%); user-issue evidence; beta hours 340–600 |
| 2026-10-10 | minor | Stage re-checked against the core-workflow alpha gate: passes, stays alpha |
| 2026-10-10 | major | Created as progress docs: full re-measure (checklist recount, installed Lightroom 9.6 bundle listing, code counts, catalogs, CI), feature areas with weights, dimensions, AI, stage, calibration; merged ROADMAP's *Where we stand* and *Parity estimate* |
| 2026-10-19 | minor | Pre-X FinePix and SuperCCD RAFs decode (#2063, raw-parity.md): 562 models verified (39%), 85% of Adobe's 1,446 decode; use-weighted share unchanged at ~94%, so the RAW decoding score and headline numbers are unchanged |
| 2026-10-26 | minor | Canon CRW decoder moved to craft-libs as `craft-crw` (shared with the other Craft apps); LightCraft keeps the adapter, the EOS D60 colour work and its records; numbers unchanged |
