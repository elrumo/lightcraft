# AI Remove

**Remove ▸ Generative AI** fills a Remove stroke with what the photo most likely shows behind it, painted by a neural
network: **MI-GAN**, small and fast, or, with **High quality**, **LaMa**, larger and slower. Without it, Remove copies texture from around the stroke (patch synthesis), which works well on
grass, sand and water but can't continue an edge or a shape it can't find nearby.

**The model is optional.** It isn't part of LightCraft, nothing requires it, and everything else works without it.

## Using it

1. Open Remove (`H`), keep the **Remove** tool and turn on **Generative AI** (desktop: the Remove panel; phone: the switch
   under Size). Turn it off to go back to filling from around the stroke; the switch stays as you leave it.
2. The first time, the switch offers the model: a one-time download of about 30 MB, its licence (MIT) and its authors.
   Nothing downloads until you press **Download**.
3. Paint over what should go. The stroke is there at once, filled from around it; "Removing with AI" shows in the
   activity stack while the network paints (about half a second with MI-GAN on a computer, seconds with LaMa), and its
   fill replaces the first one as a second undo step, "AI Remove" (Undo takes the AI fill back and leaves the stroke).
   In a browser, where there are no threads, the page waits a few seconds behind a "Removing with AI…" notice and the
   spot is added as one step.
4. Drag the spot's pin to move it and it is painted again at its new place. Copied spots (Copy / Paste settings,
   presets) leave their fill behind, so on another photo they fill from around them.

**High quality** (below Generative AI, on computers and on phones with the memory for it; not in the browser) paints with
**LaMa** (Apache-2.0, a 208 MB download after the same consent): larger and about ten times slower on a CPU, it continues
textures and large areas better than MI-GAN. It is used once downloaded; until then strokes use MI-GAN. A fill is
stored with its spot whichever network made it. The choice is saved with the app's settings.

**Ultra** (`quality: "ultra"`, experimental; a native frontend can offer it as **Ultra quality (experimental)** under High quality, where the device runs a diffusion model: `crop.expandModels` → `ultra` names it, Stable Diffusion 1.5 on a recent iPhone or iPad, with the same licence offer and download as Fill With; egui has no switch): a diffusion model, Stable Diffusion 1.5 Inpainting (2.1 GB, the
one Generative Expand offers) or whichever of Kandinsky 2.2 and SDXL this device runs, asked for the empty background
behind the stroke (`sd::Recipe::for_removal`). Tried 2026-10-17 with `remove_eval --removal` (Stable Diffusion 1.5 on an M1
Max's GPU, about 30 s a stroke): **no better than LaMa**, and it painted a person-shaped blob into one of four holes;
cropping tighter around the stroke (0.5 and 0.9 box sides of context instead of 1.5) made every network paint more
objects, SD 1.5 included. Kept as a way to try a diffusion model made for removal, which is what would change this.

**Tap to Remove (native frontends).** A frontend with a selection model of its own ([ai-masks.md](ai-masks.md) → Native
frontends) can remove by tapping: the tapped object's own outline, not a stroke, is the spot's area (Generative AI when
it is on and downloaded, else filled from around it). One undo step; Undo takes it back. The spot stores the object's
shape (`Spot.shape`: a segmentation over the object's box, a few kilobytes) and its `points` are the object's centre and
the corners of its box (the pin sits at the centre); `size` is how far past the object's edge the spot reaches: 0.4 % of
the long edge by default. Dragging the pin moves the shape with it. A
spot with a shape belongs to its photo: Copy Settings and presets leave it behind. Agents: `spot.add {bitmap: {width,
height, data}, ai?}` with a selection from outside the engine (`mask.inputImage` shows what the bitmap must line up with).

Agents and scripts: `spot.add {points, size?, feather?, opacity?, "ai": true, quality?: "fast" | "high", wait?: bool}`,
`spot.erase {index?, quality?, wait?}` (paint an existing Remove spot again). `wait` (default true) answers when the fill
is painted; with `wait: false` the answer is `{index, started: true}` at once and the fill follows on a worker (a row
`erase` in `activity.list`; an app's host loop stores it: `Session::poll_erase`), dropped
if the stroke was moved, resized or deleted meanwhile (moving it starts a new one).

**Cancelling** (✕ on the row, `activity.cancel`) works at any moment, a model still being read or made ready included. The
row goes at the next tick; a stroke `spot.add` made goes with it, as if it had never been painted (its undo step and
History step too; edits made since stay, their steps without it), and a spot painted again with `spot.erase` stays as it
was. What can't be interrupted (a native frontend's first load of a model is minutes in the system's compiler) is let go
of, not waited for: its answer is dropped, and the next stroke waits for that same load instead of starting a second one
(`lightcraft_vision::host::run_watched`; Generative Expand's Stable Diffusion runs through it too). The models:
`models.download {"id": "migan" | "lama", "acknowledged": true}` (only after the user agreed), `models.list`,
`models.cancel`, `models.delete`. Without the model the commands fail with "The AI Remove model (MI-GAN) is not
downloaded…" (or "…(LaMa)…") and add nothing; `quality: "high"` on a device that doesn't run LaMa says so.

## How it works

- The model sees 512 × 512 pixels. LightCraft gives it the stroke's area and about four times as much around it, at
  the retouching stage **in the photo's plain light**: the decode with the AI Denoise the photo has (the clean photo
  you are looking at), without the Camera Matching look, the camera's local tone mapping (a ProRAW's), the white
  balance, Defringe or red eye, with the earlier spots. The same stroke gets the same picture whatever the profile and
  the sliders say. It keeps what the model paints **with the spot**, in that light (an 8-bit
  picture of at most 512 pixels a side over the spot, compressed: 30–70 KB for strokes the size of a person in a 2 MP
  photo, up to about 400 KB for the largest, in the photo's settings, marked `plain`). Renders
  and exports never run the model, and look the same at every size.
- When the spot renders, the fill gets the per-pixel steps the photo around it got before the retouching stage, in the
  same order: the Camera Matching look (with that profile), the local tone gain at its place (with the option on), the
  white balance of the moment. Every edit after the retouching stage (exposure, tone, colour, masks, grain…) applies to
  it as to the photo. So a profile, local tone or white balance change made after painting carries over exactly. Fills
  painted before 2026-11-07 hold the light of the stage and source they were painted from and keep it (the match along
  the edge, below, carries a later change over).
- When the spot renders, the painted picture gives the broad structure, and the fine grain and texture come from the
  patch synthesis that classic Remove uses, so the fill doesn't look smoother than the photo around it.
- The fill is matched to the photo along the stroke's edge, as Heal's patch is: the fill just inside the edge is
  compared with the photo just outside it (a gain per channel, averaged over 3 % of the stroke's radius so grain doesn't
  decide) and that is spread over the stroke as a membrane, so no seam is left however the photo's tones change along
  the edge. Because it is a gain, a change of the light around the stroke carries over in the shadows and the
  highlights alike. The gain is applied to the fill's tones, not its grain. Where one place on the edge differs from
  the edge's usual mismatch by more than about half (a neighbour's coat, what is left of the object), that place is
  only followed part of the way: forcing it coloured the whole fill. Classic Remove, whose fill is made from the photo
  around the stroke, is not matched (it looked worse that way).

## Limits (be aware)

- It is a small local model, not Lightroom's cloud generative fill: one result, no variations, no prompt.
- A large area on a large photo has at most 512 × 512 pixels of painted detail; the patch synthesis adds texture, not
  shapes.
- In busy scenes (a crowd, a market) it can paint a person-like shape into the hole. Paint a little wider, or use
  classic Remove, Heal or Clone there.
- Defringe (a filter over a pixel's neighbourhood) is not applied to a fill: the model's picture has no lens fringes.
- The fill has the Denoise the photo had when it was painted. Changing Denoise later leaves the fill as painted (its
  pixels are a model's, and Denoise can't be put on pixels the photo never had): paint the spot again.
- Changing Upright, lens corrections or Transform after painting moves the photo under a fill made for the old geometry;
  paint the spot again (`spot.erase`, or move its pin) after such changes.
- In the browser the model runs on the page's thread, so the page pauses for a few seconds per stroke (the notice is
  shown first). Running it in a Web Worker is the next step. Elsewhere it runs on a worker, one stroke at a time, and a
  stroke whose fill is still being painted renders as classic Remove.
- The settings of a photo with many AI spots grow by the size of their fills. Every undo step holds the photo's whole
  settings, so a fill's data is one shared string (`Arc<str>`): the steps share it instead of each keeping a copy.
- Copy Settings leaves a photo's fills behind (a picture of that photo), and a Remove spot arrives as a classic one.
  `develop.paste` and `develop.pastePrevious` answer `ai: [{photo, masks, spots, expand}]`, what the copied photo's models
  made (Object and Describe selections, AI fills, Generative Expand), so a frontend can make it again on each photo it
  landed on (`spot.erase`, `mask.setObject`, `crop.generate`) and say so.
- **Memory (2026-10-22).** The networks stay loaded 45 s after the last stroke (the next one is usually seconds away),
  then MI-GAN and LaMa are dropped and their pages go back to the system (`Session::unload_erasers`, called by the tick;
  a memory warning drops them at once). A job also hands its pictures and working memory back when it ends. Measured
  with `cargo run --release -p lightcraft-apphost --example remove_bench -- <photo> <strokes> heal remove fast high`
  (`BENCH_MEMORY_MB` acts as a phone, `BENCH_IDLE=<s>` waits before the last reading): on an iPhone ProRAW, 20 strokes of
  MI-GAN left the process 250 MB above where it started, LaMa the same; classic Heal and Remove strokes left nothing.
- The fill is not written to Lightroom's XMP fields; LightCraft keeps it in its own settings (and its XMP block).

## Managing the model

Settings → AI Models shows it (where it is stored, its size), and lets you turn it off or delete it. The same file
paints the crop tool's Generative Expand ([generative-expand.md](generative-expand.md)): one download serves both. In the browser
it is kept in the site's storage (`models/migan/migan.onnx`): Back Up Library leaves it out, and `?reset` removes it.
On iPhone it is stored in the app's caches, which iOS may empty when storage runs low (the switch then offers it again).

## Licence and credit

**MI-GAN** (Andranik Sargsyan, Shant Navasardyan, Xingqian Xu, Humphrey Shi: "MI-GAN: A Simple Baseline for Image
Inpainting on Mobile Devices", ICCV 2023), Picsart AI Research. Code and weights are **MIT**:
<https://github.com/Picsart-AI-Research/MI-GAN> (`LICENSE`, `LICENSE-WEIGHTS`). The file is `migan.onnx` from the
authors' Hugging Face repository (<https://huggingface.co/andraniksargsyan/migan>, MIT), downloaded at a fixed revision
and checked against its pinned size and SHA-256 (`crates/erase/src/lib.rs`). The training images (Places2) have terms of
their own, not checked here.

LightCraft runs it with its own code on [rten](https://github.com/robertknight/rten), a pure-Rust ONNX runtime; the
ONNX file's `uint8` casts are made `Identity` in memory (`lightcraft_vision::onnxfix`), never on disk. No code from
other inpainting apps (for example inpaint-web, which is GPL-3.0) is used.

## Measuring Remove, Heal and AI Remove

`cargo run --release -p lightcraft-engine --example remove_eval -- [--out sheet.png] [--tile 220] [photo.jpg …]` paints
dabs of two sizes at six places on each picture (the CC0 photos in `corpus/cc0-remove/`, the demo scenes and any files
named), with Heal, Remove and, when `LIGHTCRAFT_MIGAN` / `LIGHTCRAFT_LAMA` name the model files, AI Remove with each
network. It compares each result with the untouched picture: **seam** (how much more the colour steps across the dab's
edge than it does in the photo), **tone** (the fill's blurred colour against the photo's) and **grain** (|ln| of the
fill's fine-detail strength over the photo's around it). Lower is better; it also writes a contact sheet (photo | modes).
The feather defaults to 0 here, because a feathered edge hides what is measured. The dabs are at most 5 % of the long
edge, so the numbers rank *seams* and *tones*, not how well a network continues a large structure.

Edge matching (2026-10-17), 312 cases, median seam error before → after: Heal 0.116 → 0.046, AI Remove (MI-GAN) 0.037 →
0.028, classic Remove unchanged at 0.038; median tone error 0.038 → 0.025, 0.017 → 0.017; grain within 0.05 of before
(Heal 0.54 → 0.59). `--removal` adds strokes over real people in the two CC0 photos for looking at, as a sheet (photo |
Heal | Remove | each network). Tried and dropped: matching over a wide window (it counts the photo's own gradient across
the edge as a mismatch: seam error 0.087 for Remove), smoothing the match along the edge (worse seams, little grain
gained), asking the model to fill a hole 15–50 % wider than the visible stroke (worse on every measure), and matching
classic Remove (better on the numbers, grey smudges and colour glows beside leftover legs and neighbours on the real strokes).

`--objects` paints a dark disc (an object) at seven places on each picture, from the middle to past its edge and into a
corner, removes it with a stroke over it at the app's default feather (50, `--feather`), and compares the result with
the untouched picture: **tone** (the blurred colour inside the stroke) and **seam** (the step across the stroke's edge,
on the part of it inside the picture). Soft edges and edges of the picture (2026-12-13), three pictures, tone before →
after: a soft edge mixed the photo back from 0.6 of the radius out (at feather 100 from a fifth), so a ring of the
object stayed under every Heal, Remove and AI Remove; Heal, Remove and Fill now replace everything under the brush and
feather outward past it, to 1.3 radii at feather 100 (Clone still feathers inward), and the ring is gone. A spot on the
picture's edge got no source (any candidate whose rings left the picture was dropped, and a spot on the edge always has
some) and healed from a fixed place past the right edge, which smeared the edge's own pixels in: sources are now scored
on the part of the spot inside the picture. And a spot on or past the edge works on its surroundings mirrored past that
edge (the stroke is mirrored with them; a window of a larger render mirrors at the render's edge, not its own), so the
synthesis, the match and the model's fill see the photo on every side: Remove on the edge 1.09 → 0.45, in a corner
1.49 → 0.69, past the edge 0.29 → 0.02; MI-GAN in a corner 0.11 → 0.09. Strokes may run past the picture: what lands in
it is kept. By a crop's edge the spot works on the photo the crop leaves out instead of the mirror (`spots::around`: the
whole output's frame grown past the crop, sampled and given the steps before the retouching, with what it covers past the
warp's blank edge left to the mirror; not with Generative Expand, whose fill is past the photo): a Heal or Remove there
is the same, pixel for pixel, as on the uncropped photo, where the mirror was up to 0.19 off (Heal) and 0.06 (Remove).

Heal's automatic source (2026-12-14): a Heal over a shadow by a portrait's edge copied the face. The source's inside was
scored against the mean of the target's surroundings, so beside a wall lit on one side and dark on the other a source
whose rings fit could hold anything inside; it is now compared spoke by spoke with the surroundings on the same spoke.
A source whose inside lies under the stroke is refused (a long stroke down the shadow copied its lower half over its
upper half), and a long stroke gets candidates past its ends that clear it. The patch is copied at whole pixels (read
between pixels it was a blend of four, about 0.7 of the photo's grain). 312 cases: Heal seam mean 0.150 → 0.146, tone
mean 0.068 → 0.065; Remove, whose synthesis starts from the same source, seam median 0.0261 → 0.0242, tone median
0.0147 → 0.0132; `--objects` about even for Heal, Remove in a corner 0.109 → 0.064. A stroke wider than any clean patch
of the photo still has no good source: there Remove is the tool. The "grain ln" column is the grain's median with its
sign: Remove's fills are smoother than the photo around them (−0.40), Heal's less so (−0.20). Tried and dropped: giving
Remove's synthesized fill the fine detail (below σ 1) of each pixel's own best patch in place of the vote's average.
Remove's grain moved toward the photo's (median with the sign −0.40 → −0.25, mean 1.45 → 1.33) and LaMa's detail with it
(median 0.63 → 0.59), but the spread widened (Remove's median 0.55 → 0.59), and it left bright specks where a best patch
copied an outlier and blotches where neighbours copied from different places.

A Heal from a source that does not fit (2026-12-14, card #917): on the same portrait, the source the stroke got was
part dark wall, part the body's lit rim. The edge match (`boundary_match`) applied its median gain (x2.1, set by the
dark part) to the whole patch and lit the rim up into a bright blob. Where the mismatches along the edge lie far apart
(their interquartile range in log gain, in the widest channel, from 1.0 to 2.0: on the portrait 3.0 to 4.7, on the
eval's Heals 0.12 at the median and under 1.2 for 95 %), a patch of the photo itself now keeps only its grain (finer
than 1.5 pixels) on the tones of the photo around the stroke, spread over it as a membrane; the grain is turned down
where the source is brighter than the tone it lands on (a lit part's grain on a dark wall showed as dark specks). An AI
fill keeps the match as it was. 312 cases: Heal seam mean 0.146 to 0.126, tone mean 0.065 to 0.062, medians unchanged,
grain median with the sign -0.20 to -0.26 (only the fine grain of such a source is kept); `--objects` better or even in
six places of seven (inside 0.165/0.123 to 0.148/0.113, corner 0.113/0.060 to 0.098/0.049, on the edge 0.208/0.278 to
0.217/0.241). Tried and dropped: bringing that grain to the photo's typical strength (median absolute detail) with a
soft limit (4 or 8 times it) left fills smoother (-0.33), and with no limit the seam was worse (0.133). A sharp edge in
such a source can still leave a faint line.
