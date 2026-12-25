# Process versions

> **Changes:** [revision history](#revision-history)

Every photo's develop settings record the **rendering process** they are interpreted by
(`DevelopSettings::process`, a `ProcessVersion` in `crates/develop/src/settings.rs`). Lightroom calls
this the process version. It lets the look of LightCraft improve (a new default tone curve, issue #146;
stronger Light sliders, issue #196) with a record of which rendering each photo's settings were made for. Every
photo is moved to the latest process automatically ([Automatic update](#automatic-update)); a developer can pin
one photo to an older process to compare them (`develop.setProcess`).

| Process | What it changes |
|---|---|
| **V1** | LightCraft's rendering from before process versions existed. Frozen. |
| **V2** | Highlights and Shadows keep fine detail (issue #632): their base layer (`local::tone_base`) is the edge-aware filter of a separable median of log luminance (radius 0.15 % of the long edge, at most 24 px, `local::BASE_DETAIL`) instead of log luminance itself, so twigs, lines and texture take their surroundings' shift and keep their contrast; region edges stay sharp. CPU (`local::prepare`) and GPU prepare branch on `local::tone_base_detail` (0 = no median under V1); the base plane is cached per process (`local::BaseKey`). Renders without Highlights or Shadows (global or local) are the same as V1's. Tone map unchanged. |
| **V3** | Sharpening is capture sharpening, as in Lightroom. Before, Sharpening (and a mask's Sharpness) boosted the detail of log luminance against the texture band, a blur at 0.18 % of the long edge (about 10 px on a 24 MP photo, 3 px in a phone's fitted view), and Radius and Detail did nothing: it drew halos at every size, the fitted view included. From V3 it takes the detail against a blur of **Radius** pixels of the original (`local::capture_sharpen`, at `Plan::detail_scale`; below a 1 px blur it takes that blur weighted by the ratio of variances, as noise reduction does, so a preview shows about what the full-size render scaled down shows), and **Detail** sets how much of it strong edges get, where halos show (`finish::capture_delta`; fine texture always gets all of it). Same amount scale and Masking as before. CPU (`local::prepare`) and GPU (the plane follows the texture plane in the kernel's `tex` binding) take the same parameters; the texture band is left to Texture, local Noise and Defringe. Renders without sharpening (global or local) are the same as V2's. |
| **V4** | Everything in V3, and Dehaze (issue #1237): the haze plane is the Gaussian of a patch minimum (`local::min_hv`, radius 0.5 % of the long edge, at most 64 px, `local::dehaze_patch_radius`) of each pixel's darkest channel instead of the Gaussian of that channel itself, so textured, haze-free regions are no longer read as haze; positive amounts ease in (`k·(0.4 + 0.6·k)`), the transmission floor is 0.15, and the veil removed never exceeds 90 % of the pixel's darkest channel (`finish::dehaze_v4_pixel`), so shadows next to bright sky no longer clip to black. Negative dehaze is V1's. The dark plane's cache key carries the patch radius (`local::dark_key`). Renders without Dehaze are the same as V2's. |
| **V5** | The fork renderer at the restoration of process versions, including its current tone, sharpening and dehaze refinements. Settings without a process number load as this fixed process, preserving edits saved while versioning was disabled. |
| **V6** | V5 plus: a raw's tone curve rolls off into white in stops instead of reaching it within about a stop of the sensor's white, so raising Exposure keeps the highlights the sensor recorded (issue #1632). **Camera curve** (the look fitted to the embedded JPEG, or a DNG's `ProfileToneCurve`; `CameraTone`): past its last knot `CameraTone::apply_rolloff` closes the gap to white by `gap / (1 + c·(2^t − 1))` at `t` stops past the knot, with `c` matching the curve's slope there and the gap halving every stop in the end (`tone::ROLLOFF_STOPS`); `ToneMap::camera_rolloff_hdr` builds the table from it. Under V1 to V5 the curve past its last knot (fitted only to camera JPEG tones below 0.85, so 1 to 3 stops below the sensor's white on most photos) closes on white exponentially in linear light: the sensor's white renders at 8-bit 246 to 254 at Exposure 0 and 254 to 255 from Exposure +1. On the 11 CC0 corpus files with a fitted look (8 Sony, 2 Nikon, 1 Fujifilm) it now renders at 239 to 250 at Exposure 0 and 247 to 253 at +1. A DNG curve that reaches white at the sensor's white renders as before. **Generic curve** (raws without a camera curve, `ToneMap::rolloff_hdr`): from half a stop below its white point (`tone::GENERIC_KNEE_STOPS`) the same shoulder takes over, with the extended Reinhard curve's value and slope at the join, where V1 to V5 clip at the white point (scene 1.18 at default settings, ¼ stop above the sensor's white). The sensor's white renders at about 235, 248 and 252 at Exposure 0, +1 and +2 (V1 to V5: 239, 255, 255; the CC0 Canon R8 file and 6 CC0 DNGs without a camera curve). Content past the old clip point, such as a clipped sky, now renders up to 15 codes below white at Exposure 0 and reaches 255 about 5 stops past the sensor's white. Below the last knot or the join, JPEGs and other display-referred sources, and the camera fit itself are unchanged; CPU and GPU share the tone LUT. |
| **V7** | V6 plus: colour noise reduction filters the linear colour differences R−Y and B−Y with the joint method (issue #815, `docs/nr-color-joint.md`): edge-aware weights from a denoised guide shared by both differences, anisotropic diffusion over scales, a brake for isolated colour specks; Y is kept exactly. V1 to V6 keep the blurred chromaticity (`local::denoise`). CPU (`local::denoise`) and GPU (`render::denoise`) branch on `local::joint_colour_nr`. Renders with Color 0 are the same as V6's. |
| **V8** | V7 plus: film grain from crystal layers ([grain.md](grain.md), `crates/pipeline/src/crystal.rs`), after Aurélien Pierre's model: resolution independent (a preview is the export's grain box-downscaled), fading out at black and white, calibrated to Lightroom Classic's strength and width at mid grey. V1 to V7 keep the grain they had exactly (on the GPU `F_GRAIN_MODEL` 0); `finish::GrainModel::new` picks the model per process. (2026-12-25: its tiles are laid down in random patches, so the pattern no longer repeats across the photo; a fix in place, strength, width and tone unchanged.) Renders without grain don't depend on this. |
| **V9** | V8 plus: Highlights and Shadows take their edge-aware filter of log luminance without its fine detail (`local::detail_free`: each value clamped between its separable median at the V2 radius and the median of a 3× wider neighbourhood) instead of V2's plain median (`local::base_keeps_gaps`), so the gaps in dark lettering on a bright panel are not lifted into bright blocks (issue #3460). CPU (`local::tone_base`) and GPU (`render::tone_base`) branch on it; the base plane is keyed by process. Renders without Highlights or Shadows (global or local) are the same as V8's. |
| **V10** *(none)* | No process has this number (upstream's 9, which names none either): a saved 10 renders as V9, and the automatic update and Update to Current Process move it to the latest. |
| **V11** | V9 plus (upstream's V10): checked Bradford white-balance fallback (`craft_color_transform::cct::wb_matrix`, returning `Mat3::IDENTITY` when a source illuminant's Bradford blue cone response `s[2] <= 0.0`, `craft-libs#587`). V1 to V9 keep the legacy Bradford result for saved edits (`local::wb_matrix_for`). |
| **V12**, **V13** *(none)* | No process has these numbers (upstream's 11 and 12, which name none either). A photo saved with either renders as V11, and the automatic update and Update to Current Process move it to the latest. |
| **V14** | V11 plus (from upstream's V13): a negative global Texture smooths at 0.67 of V7's strength (`finish::texture_slider`; at −27, V7 left the 1–8 px detail of four full-size Lightroom exports of Canon EOS R6 edits at 0.87–0.94 of theirs, and 0.67 brings it to 0.94–1.02). Positive Texture and masks are unchanged. Upstream's V13 also eases global Shadows off at large amounts and tints less with the Global grading wheel; neither is in this fork, whose Shadows and grading are fitted to Lightroom exports already. |
| **V15** | V14 plus (upstream's V14): Heal spots, and Remove spots with their automatic source, are pinned to the photo on the spot's edge (`spots::pinned`, [heal-pinned.md](heal-pinned.md)). The patch is the source times `e^P`, `P` the membrane fill (`lightcraft_inpaint::membrane_fill`) of the log ratio of photo to source, known only on the ring of pixels touching the spot and blurred there over the outside only (1.5 px), so the patch meets its surroundings at the edge, takes nothing from features that don't touch it, and carries the source's texture at its contrast relative to the new light. The source's fine detail (log luminance minus a 1.5 px blur) is scaled to the detail around the spot, by the ratio of medians around the spot (1.05 to 2 radii) and inside the source (0.9 radii), within 0.5 to 2×. Every spot, Clone included, reads its source at whole pixels (read between pixels, bilinear sampling halved the grain). V1 to V14 keep the source plus a Gaussian-weighted average of the difference around the spot (σ 0.6 radii) in linear light. A Heal or Remove spot whose working box holds more than `MAX_SPOT_SPAN² / 2` pixels (about 33.5 million; 8.4 million on the web) is too big for the pinned heal's working memory and gets the V14 averaged correction instead, still reading its source at whole pixels. Fill is unchanged. CPU and GPU branch on `spots::HealMethod`; the GPU renderer reads the image back for the spot stage on V15 photos with spots and keeps the rest of the render on the device. Renders without Heal, Remove or Clone spots are the same as V14's. |
| **V16** | V15 plus (upstream's V15): brush Flow is the coverage a stroke adds per brush radius it travels, as in Lightroom Classic (#4045): each dab adds `1 − (1 − flow)^(d / r)` for a dab `d` past the previous one (the first dab counts one radius, so a click paints its flow), `masks::travel_flow`. A point a stroke passes over for a length `L` is then covered by `1 − (1 − flow)^(L / r)` however densely the dabs lie: a straight stroke's centre by 44 % at Flow 25 and 75 % at Flow 50, where Lightroom Classic measures 41 % and 76 % on a grey card. V1 to V15 add the full flow per dab (r/4 apart on a fast drag, closer on a slow one): 90 % at Flow 25 on a fast stroke, more on a slow one. CPU (`masks::brush_dabs_within`), GPU (a flow per dab in the `shape` kernel's brush data) and the live stroke (`brush_live`, the masking and Lens Blur brushes) all branch on `masks::flow_per_radius`. Renders without brush strokes, or with Flow 100 only, are the same as V15's. |
| **V17** | V16 plus (upstream's V16): a brush stroke's edge is feathered as one dab's is. Each stroke keeps its Flow build-up (every dab that reaches a pixel adds its flow, `masks::feather_dab`) apart from its edge (the highest falloff of those dabs), and covers their product up to Density (`masks::stroke_coverage`). V1 to V16 accumulate each dab's falloff times its flow, so the soft edges of dabs r/4 apart piled up: at Feather 100 and Flow 100 a straight stroke covered 0.90 halfway out from its centre line, where one dab covers 0.50; V17 covers 0.50. Below Flow 100 the centre now builds up by Flow per radius travelled whatever the Feather (a straight stroke's 44 % at Flow 25), where V16 also weakened a soft brush's centre (25 %). CPU (`masks::rasterize_brush`), GPU (a stroke-record word in the `shape` kernel's brush data) and the live stroke (`brush_live`, the masking and Lens Blur brushes) branch on `masks::stroke_feather`. Auto Mask strokes keep V16's accumulation (their edge follows the photo's edges, not the feather). Renders without brush strokes, or with Feather 0 or Auto Mask brushes only, are the same as V16's; a saved V1 to V16 photo keeps its strokes until Update to Current Process. |
| **V18** | V17 plus (upstream's V17): Apple ProRAW (Make `Apple` and a DNG `ProfileToneCurve`) renders its Light sliders through Lightroom Classic's fitted tone chain (`crates/pipeline/src/proraw.rs`, #613): base operator (BaselineExposure + Exposure), Highlights / Shadows on a Gaussian neighbourhood at 6.4 % of the long edge, Whites, Blacks, the 128-knot profile tone curve per channel (hue-preserving in linear ProPhoto), then Contrast adapting to the image's key. HDR keeps the chain through the midtones and lifts highlights past white (`camera_hdr_lift`). V1 to V17 keep the 32-knot camera curve on luminance; non-ProRAW photos and older offline smart previews without the curve render identically to V17. CPU and GPU share the stage tables and Highlights / Shadows curves. |
| **V19** | V18 plus (upstream's V18): Whites, the parametric curve and the point curves as Lightroom applies them ([curve-stage.md](curve-stage.md), `crates/pipeline/src/curve_stage.rs`), measured on Camera Raw renders of synthetic grey steps; the point curves keep LightCraft's spline shape, and what was measured is how Lightroom applies them. Whites leaves the tone map (Apple ProRAW keeps Whites in V18's chain, and the stage then applies only the curves) and, with the parametric curve at Lightroom's default splits, comes from LightCraft's model fitted to those measurements (Whites reaches into the midtones; the regions are broad and add; moved splits keep the analytic model of V1 to V18); the master curve acts hue-preserving on sRGB-encoded linear ProPhoto RGB (largest and smallest channel through the curve, the middle one in proportion in linear light), then the red, green and blue curves per channel, between the calibrated Contrast and Blacks and the colour stage. V1 to V18 keep Whites in the tone map (Apple ProRAW from V18: in its own chain) and their per-channel curves on the output. CPU (`finish::finish_with`) and GPU (`finish.wgsl::curve_stage`) share the curve tables built from the model. With Whites, the parametric curve and the point curves neutral the curve stage does not run. The colour mixer follows LightCraft's model fitted to Camera Raw's measured response on synthetic OkLCh charts ([mixer-stage.md](mixer-stage.md), `crates/pipeline/src/mixer_stage.rs`): per band and slider the hue shift, chroma change and lightness change by input hue, chroma and lightness, applied before Whites and the tone curves; V1 to V18 keep their mixer model (`ColorOps::mixer`), after Whites (in the tone map) and before the output curves. Colour Grading follows LightCraft's model fitted to Camera Raw's measured response ([grading-stage.md](grading-stage.md), `crates/pipeline/src/grading_stage.rs`): per wheel a tint by hue and saturation, a lightness profile by Blending and Balance, a damping for colours already leaning the tint's way, and Luminance as a lightness change; V1 to V18 keep their grading (`ColorOps::grading`). A raw whose camera profile has no tone curve of its own (a DCP without `ProfileToneCurve`, such as Adobe Standard) gets a default base curve, LightCraft's model fitted to a synthetic chart measured on Camera Raw, applied hue preserving on linear ProPhoto channels and shifted by the camera's measured exposure offset ([default-tone.md](default-tone.md), `crates/pipeline/src/default_tone.rs`); V1 to V18 keep the photo's own tone (the file's curve or the one fitted to its camera JPEG), scaled by luminance, and Apple ProRAW keeps V18's chain. Highlights acts relative to the frame's tonal range (the base layer's 2nd to 99th percentile, from a 384 px render of the whole frame): stronger and reaching further down on a wide range ([hs-range.md](hs-range.md), `crates/pipeline/src/hs_range.rs`); global Shadows keeps this fork's amount, as in every version (upstream drops its V13 easing here), and Apple ProRAW keeps its chain's Highlights. |
| **V20** | V19 plus (upstream's V19) signed RAW shadows through joint colour noise reduction (#840). White balance keeps negative samples so the filter can average both halves of the noise near black. Spot removal preserves the sign and pinned healing uses a generalized log scaled to the frame’s noise at the level where the signal equals its noise (without a measurement, the unsigned log of V1 to V19, clamped at black), and never goes below the darkest sample of the photo or source in the box. Luminance noise reduction takes its guide from the pixel clamped to black and leaves a pixel whose signed luminance is at or below zero unscaled (on nonnegative pixels it is V19's filter). CPU and GPU clamp after filtering, before lens blur. Without joint RAW colour noise reduction the clamp stays at white balance. |
| **V21**, **V22** *(none)* | No process has these numbers (upstream's 20 and 21, which name none either). A photo saved with either renders as V20, and the automatic update and Update to Current Process move it to the latest. |
| **V23** | V20 plus (upstream's V22): Exposure on a display-referred source (a JPEG, PNG or TIFF) follows its gain up to 50 % (73 % in sRGB) of white and then compresses what it lifts past white along an extended Reinhard shoulder that puts the source's white on white, instead of clipping it. A pixel already above white (a channel a warm white balance lifted past 1) keeps its excess, grown by the gain as a plain Exposure would, so raising Exposure never darkens a pixel and the order above white is kept; a tiny Exposure renders like none (`finish::expose`, issue #4586). Per pixel on its largest channel, so hue and saturation are kept. The compression comes after Dehaze, which works on the plain gain like its airlight, so Dehaze doesn't turn raising Exposure into darkening (the factor `finish::exposure_scale` is read off the plain-gain pixel before Moiré, Defringe and Dehaze and multiplied in after Dehaze in `finish::adjust_scene_pixel`; `finish::compress_exposed` applies it for the local Exposure). CPU and GPU (`finish.wgsl::exposure_scale`) share the curve. Moiré, Defringe and Dehaze act on the plain gain's pixel as in V20, so the source's white lands on white also with Dehaze on, as long as the airlight is white; with a darker airlight Dehaze lifts white a little above 1, and nothing gets darker. A negative Dehaze adds its haze after the compression instead, towards the airlight compressed the same way: the factor read before it is larger for a darker pixel, and applied after the haze brought two tones close it would swap them. Exposure's local brushes and masks take the same shoulder on their own gain. Every non-raw SDR source takes it (a floating-point TIFF's values past white keep the above-white rule). Raws keep their tone curve's roll-off (V6), darkening stays a plain gain, and HDR renders with headroom (a peak above 1) are unchanged; an HDR render with 0 EV of headroom has SDR range and takes the shoulder. |
| **V24** | V23 plus (upstream's V23): a raw rendered through an imported camera profile (a `.dcp`) with a tone curve of its own (`ProfileToneCurve`, such as Adobe's Camera Standard profiles) takes that curve hue preserving on linear ProPhoto channels, as Adobe applies it (DNG SDK `RefBaselineRGBTone`): the largest and smallest channel through the curve, the middle one keeping its place between them (`default_tone::rgb_tone`, as V19's default curve; `SourceInfo::camera_tone_rgb`, issue #5147). Under an S-shaped curve this spreads a saturated colour's channels apart, where a luminance curve keeps their ratios: flash-lit red fruit through the Panasonic DC-ZS70's Camera Standard profile rendered about 13 C* duller than Camera Raw on luminance. V1 to V23 keep the curve on luminance. CPU (`finish::luminance_tone`) and GPU (`finish.wgsl::rgb_tone`) share the rule through `FinishParams::rgb_tone`. Raws without an imported profile, DNGs with their own curve, Apple ProRAW and fitted camera looks render as on V23. |
| **V25** | V24 plus (upstream's V24): the vignette's Paint style is a flat paint of its own instead of rendering as Color (issue #905, `finish::PAINT_LEVEL`). Darkening blends the corner toward a fixed paint level of 0.08 of white instead of scaling it toward black, so the black point lifts and contrast and saturation fall; lightening blends toward 0.92 and never pulls a pixel down, so anything brighter (HDR included) is left alone. Color and Highlight are unchanged. CPU (`finish::finish_with`) and GPU (`finish.wgsl`, `VIG_STYLE` 2) branch on `Vig::paint_flat`; V1 to V24 render Paint like Color. |
| **V26** *(none)* | No process has this number (upstream's 25, which names none either): a saved 26 renders as V25, and the automatic update and Update to Current Process move it to the latest. |
| **V27** | V25 plus (upstream's V26) bounded Bradford white balance at extreme tint (issue #5615). The fallback limits the requested and as-shot whites toward their untinted whites before a cone response approaches zero, avoiding the near-black render and abrupt jump at low Temperature and high positive Tint. CPU and GPU use the same matrix from `local::wb_matrix_for`. Camera-space rebalancing still takes precedence when available. V1 to V25 keep their earlier white-balance matrices. |
| **V28** *(none)* | No process has this number (upstream's 27, reserved there by the open pull request #5439): a saved 28 renders as V27, and the automatic update and Update to Current Process move it to the latest. |
| **V29** (the latest) | V27 plus (upstream's V28): the camera look's chroma is bounded along each colour ray, so no channel falls as scene brightness rises, after the gamut map into any destination containing sRGB (#3865). Details below. |
| **V30** *(none)* | No process has this number (upstream's 29, reserved there by the open pull request #5563): a saved 30 renders as V29, the latest in this build. |

Unversioned data does not identify which renderer originally wrote it. This fork treats it as its own pre-migration rendering, V5. An unversioned library from upstream may therefore require an explicit V1 assignment before import if its original V1 rendering is wanted. No automatic test can infer that provenance from the missing field.

The restored legacy branch points cover tone-base filtering, sharpening and dehaze. Other fork improvements already shared by its renderer remain shared; this migration does not reconstruct every historical binary. The fixed V5 migration preserves the fork's current unversioned interpretation for future process changes.

**Numbers shared with upstream.** This fork's V1 to V5 are its own (V3 capture sharpening, V4 the dehaze patch minimum, V5 the fixed migration process); upstream's V3 and V4 are not adopted. Every upstream process from V5 on is this fork's number plus one: upstream's V5 to V8 are V6 to V9 here, its V10 is V11, its V13 to V19 are V14 to V20, its V22 to V24 are V23 to V25, its V26 is V27 and its V28 is V29. The numbers upstream leaves empty stay empty here, one higher: 10, 12, 13, 21, 22, 26, 28 and 30 name no process (10 renders as V9, 12 and 13 as V11, 21 and 22 as V20, 26 as V25, 28 as V27, 30 as V29). Code and docs merged from upstream that name `Process::V<n>` or `ProcessVersion(<n>)` with n of 5 or more mean n + 1 here.

### V29 — camera chroma along a colour ray

V29 is V27 with a change to the camera look. It keeps V19's tone curve and the eight chroma scales stored with the look, and changes how
the CPU and GPU read those scales, so it also works with an offline smart preview. V1 through V27 keep the original interpolation. The new
reading applies only when a camera chroma correction is present; a curve of all ones takes the original path. Where the tone applies
per channel (V19's fitted default curve, V24's imported profile curve) the original path applies too.

On a fixed scene RGB ray, let `o` be display luminance, `P` the peak and `r = RGB/Y − 1`. The older operator returns `o + r q(o)` with
`q(o) = o k(o)` for the linearly interpolated scale `k`. Where the embedded preview has little highlight data the fit shrinks
independently towards one, so a sudden recovery of saturation can darken a channel below luminance, and a steep loss can darken one above
it (#3865).

**Guarantee:** after the final gamut map into any destination that contains sRGB, no channel falls as scene brightness rises along a ray
(with a nondecreasing tone map, up to floating-point rounding).

The bound is taken against linear sRGB, whatever the destination, so the same colour renders alike in every output space and on every
display. With `s` the ray in linear sRGB, `R = 1/max(−s)` and `F = 1/max(s)`:

- Rising: while the colour is inside sRGB's lower boundary (`k ≤ R`), `q' ≤ R`. Outside it, `k` does not rise.
- Falling: while it is inside sRGB's top (`q/(P−o) ≤ F`), `q' ≥ −F`. Outside it, `q/(P−o)` does not fall.

V29 takes the greatest `q` at or below the fit that satisfies both, then applies V27's highlight roll on the working channels. It adds no
black floor and does not clip to the destination gamut: colours a destination cannot hold reach the gamut map out of range, so soft-proof
warnings still see them. `finish::monotone_chroma` has the per-pixel search; rays whose limits allow the fit's steepest rise and fall
skip it.

Limits:

- A display smaller than sRGB can still show a channel falling.
- Later edits (curves, grading, colour tools) can reorder channels.
- Wide-gamut outputs move further from V27 than their own gamut would require, since the bound follows sRGB.

## The rule

**A change that alters how existing settings render ships as a new process. V1 is frozen.**

- A deliberate change of look (tone model, slider response, default curve, how a stage interprets a
  value) goes into a new process. The older processes stay implemented, so a pinned photo, a library
  opened by an older build and a History step keep drawing as they did; the photos of a library move to
  the new process the next time it is opened ([Automatic update](#automatic-update)).
- Bug fixes that make output correct where it was broken (a crash, NaN or black output, a decoder
  error, CPU and GPU disagreeing) are not looks and can land in place, as before.
- Changes to how a file is decoded or which camera colour it gets change the source, not how settings
  are interpreted; the process doesn't reach that stage today.

**AI mask edges** (Object and Describe selections stored as a model's grid) follow the photo's edges
when they are enlarged to the output (issue #3272): the plain enlargement spilled 1–2 px onto the
background, which a raised Exposure turned into a bright outline around the subject in previews and
exports. Existing AI masks become 1–2 px tighter at a subject's edges, on every process; their
inside, their outside and edges without contrast in the photo are unchanged. It landed in place as
a bug fix: the outline is output that isn't in the photo nor in the edit, not a look anyone chose.

**A mask whose first component is Intersect** starts from that component, on the CPU and the GPU
(issue #1889). It used to start from nothing, so alone it selected nothing, with a later Add it gave
only what was added, and with the mask's Invert it gave the whole photo. Such masks now include the
first component, on every process. It landed in place as a bug fix: intersecting with nothing is not
a look anyone chose.

**Lettering under Highlights and Shadows** (V9) no longer grows blocks of the wrong tone. V2's base
is the edge-aware filter of a separable median alone. Dark lettering on a bright panel (a bus
number, a sign) has strokes and gaps about as wide as the median's radius, so each row and column
window was close to half letter and half panel, and the median picked one tone or the other in
rectangles: it filled the gaps between the letters and their counters with the letters' tone.
Shadows then lifted those patches of panel by over 1 EV, into bright blocks beside the letters. From V9 each
value moves toward that median only as far as the median of a 3× wider neighbourhood agrees
(`local::detail_free`). A twig against a wall has both medians on the wall's side and takes its tone,
as before (#632); the gap between two strokes sits in a wider neighbourhood that is mostly panel, the
two medians disagree, and the gap keeps its own tone. The letters themselves count as fine dark detail
on the panel and keep their contrast, as twigs do. V9 differs from V8 under Highlights or Shadows only in detail
about as fine as the radius, mostly where it is packed closely (lettering, grilles). V2 to V8
are released and keep the blocks (`tests_legacy` locks V1 and V2); Update to Current Process moves a photo past them.

## Adding a process

1. Add a variant to `Process` (`V2`), append it to `Process::ALL` (oldest first), give it its number in
   `Process::version` and make it `Process::LATEST`.
2. The compiler then points at every `match` on `Process`. The base tone map is chosen in one place,
   `lightcraft_pipeline::finish::base_tone` (both the CPU and the GPU renderer take it from there): give
   V2 its own arm and leave V1's alone. A process that changes another stage branches there the same
   way, on `s.process.process()`; if that stage is cached (`Plan::lin_key`, the planes in `local.rs`),
   add the process to its key.
3. Keep `unversioned_fork_settings_keep_the_fork_rendering` passing. The missing-field default
   must remain the fixed migration process V5, even when a newer process becomes the latest.
   Serialize every process explicitly so V1 remains V1 after saving and reloading.
4. Render a few procedural scenes on both processes and compare, and update `docs/parity-checklist.md`.

## What gets which process

| | Process |
|---|---|
| A newly imported, merged or Lightroom-imported photo | the latest |
| Settings saved without the field (including catalogs, snapshots, versions, history, sidecars and browser libraries) | fixed fork migration process V5 |
| An explicit but damaged process value | V1 |
| Reset (`develop.reset`) | the latest |
| Reset of a section or a slider | unchanged |
| Opening a library, another device's changes arriving (sync) | the latest, for every photo on an older one but those pinned ([Automatic update](#automatic-update)) |
| `develop.setProcess` (a developer's tool) | the one chosen, as one undo step; pinned there unless it is the latest |
| Update to Current Process (`develop.updateProcess`) | the latest, for photos on an older one; one undo step. The menu item follows the selection; a call with `ids` / `id` acts on those photos whatever is selected |
| Virtual copy, duplicate | the source's |
| Copy / paste / sync / Auto Sync / presets | unchanged (see below) |
| `crs:` edits (XMP from other raw developers, Lightroom catalogs, imported presets) | unchanged; a new photo has the latest |
| Restoring a version or history step | the one it had |

**Copy, paste, sync and presets** never carry the process: it is in no settings group, so the photos
they change keep their own and interpret the pasted values with it. (Lightroom offers the process
version as a separate checkbox when syncing; LightCraft's groups are coarser and keep it out.) Partial
settings JSON that names `process` itself (`develop.merge`, a hand-written preset) sets it.

**Lightroom edits** are re-interpreted by LightCraft's mapper (`crates/engine/src/crs.rs`), which is
written against the current rendering. `crs:ProcessVersion` numbers Adobe's renderer, not ours, and is
ignored; a photo imported with Lightroom edits is on LightCraft's latest process, and an existing
LightCraft photo that receives them keeps its own.

**A number above this build's latest** (a library or sidecar written by a newer LightCraft) loads, is
kept when saved, and renders with the newest process this build has. Update to Current Process never
moves a photo to an older process; Reset does move it to this build's latest.

**A damaged value** (anything but a whole number from 0 to 2^32 - 1; `2.0` counts as 2) reads as V1,
and costs nothing else: the rest of the settings load from the catalog, a
snapshot, the op log or an `lc:settings` sidecar as usual. The damaged value isn't kept: the photo is
saved as V1.

## Automatic update

Every photo renders with the latest process. When a library opens, and when another device's changes
arrive through sync (once the server's library has been read, never during a slider drag), each photo on
an older process than this build's latest is moved to it (`Session::update_outdated_processes`,
`crates/engine/src/process_update.rs`). It is LightCraft's own bookkeeping, like a decode filling in a
raw's as-shot white: saved, but not an undo step, no History entry, and the photo's edit time
is kept (the process is not an edit). Its sliders keep their values; its look can change, as with Update to
Current Process. A large library is moved in pieces of 1,000 photos, each written to the log before the
next, then the log is folded into a snapshot.

In a synced library the move is not sent to the server: every device moves its own copy, and the server's
copy keeps its process until an edit made on a device carries the latest. 0.8.5 builds queued every move,
each with the photo's whole settings (about 5.5 KB): a phone's queue for 228,000 photos reached 669 MB, read
at every launch and written again at every save, which held "Opening your library…", the info panel and the
sliders (HB-627, HB-628). Loading the queue now drops those moves and keeps the edits
(`Outbox::drop_process_moves`). A synced library is not moved while it opens, nor while the server's library
is read: its photos move a piece of 100 at a time once a sync tick (which answers the app's commands too,
`Session::process_update_step`). A request that ends only notes that some are due: run after each of them,
while a phone's previews downloaded, the pieces kept the engine busy and the loupe and the info panel waited
(HB-626). Cached thumbnails and previews of the moved photos are
keyed by process and are drawn again as they are needed.

Why: a photo left on an older process drew the newer sliders' fixes the old way. Highlights and Shadows on
V5, on a dark frame, barely moved the photo, while photos of the same camera imported later on V9 answered
as expected; nothing in the editor said why.

**Pins.** `develop.setProcess {id?, process}` (any process from V1 to the latest) puts a photo on that
process as one undo step and, unless it is the latest, pins it there: the automatic update leaves it. The
pins are saved with the library's preferences (`prefs.json`, `processPins`: photo id to process). A pin is
dropped when its photo is gone or no longer on the pinned process (Reset, Update to Current Process, an
undo, `develop.setProcess` with the latest), and then the photo moves with the others. A frontend offers it
only to developers.

A number above this build's latest (a newer LightCraft's) is never moved down.

## Storage

The process is always saved as `"process": <number>` in settings JSON, including V1 and the
migration process V5. `develop.get` always states it. Recording a previously missing process
changes settings hashes; cached previews may be regenerated after migration.

## Revision history

| Date | Change | Summary |
|---|---|---|
| 2026-12-25 | patch | V8's crystal grain no longer repeats across the photo (random patches of its tiles, [grain.md](grain.md)): a fix in place, no new version |
| 2026-12-22 | minor | Upstream merged again: its V15 to V19 are V16 to V20 here, its V22 to V24 are V23 to V25, its V26 is V27 and its V28 is V29, the latest; 21, 22, 26, 28 and 30 name no process |
| 2026-12-20 | minor | V29 (upstream's V28) keeps camera chroma monotone per channel (#3865), first claimed as 21 (upstream's 20). V1 to V27 keep the earlier interpolation; 21 and 22 render as V20, 26 as V25, 28 (upstream's 27, #5439) as V27; 30 (upstream's 29) is reserved by #5563. |
| 2026-12-20 | minor | V27 (upstream's V26) bounds Bradford white balance at extreme tint (#5615). V26 renders as V25 in this build. |
| 2026-12-18 | minor | V25 (upstream's V24): Paint vignette is a flat paint of its own (#905). V1 to V24 render Paint like Color. |
| 2026-12-16 | minor | V24 (upstream's V23): an imported camera profile's own tone curve applies per channel in linear ProPhoto, as Adobe applies it (#5147); V1 to V23 keep it on luminance |
| 2026-12-15 | minor | V23 (upstream's V22; 21 and 22 left to open claims): Exposure on JPEG, PNG and TIFF compresses towards white instead of clipping (#4586); V1 to V20 keep theirs |
| 2026-12-11 | minor | V20 (upstream's V19) filters signed RAW shadow samples before clamping (#2598). V1 to V19 keep the earlier clamp. |
| 2026-12-03 | minor | V19 (upstream's V18): Whites and the tone curves measured against Lightroom ([curve-stage.md](curve-stage.md)); V1 to V18 keep theirs |
| 2026-12-03 | minor | V19 (upstream's V18): the colour mixer measured against Lightroom, before Whites and the tone curves ([mixer-stage.md](mixer-stage.md)); V1 to V18 keep theirs |
| 2026-12-03 | minor | V19 (upstream's V18): Colour Grading measured against Lightroom ([grading-stage.md](grading-stage.md)); V1 to V18 keep theirs |
| 2026-12-03 | minor | V19 (upstream's V18): Lightroom's default base curve for a raw whose camera profile has none ([default-tone.md](default-tone.md)); V1 to V18 keep the photo's own tone |
| 2026-12-03 | minor | V19 (upstream's V18): Highlights relative to the frame's tonal range ([hs-range.md](hs-range.md)); V1 to V18 keep theirs |
| 2026-12-03 | minor | V18 (upstream's V17): fitted Apple ProRAW tone chain (#613, #4196); V1 to V17 and non-ProRAW photos remain unchanged |
| 2026-12-02 | minor | V17 (upstream's V16): a brush stroke's edge is feathered as one dab's is; V1 to V16 keep the accumulated soft edges |
| 2026-12-02 | minor | Upstream merged again: its V10 (checked Bradford white-balance fallback), V13 (negative Texture fitted to Lightroom exports; not its Shadows easing or global wheel) and V14 (pinned Heal and Remove spots) are V11, V14 and V15 here; V15 is the latest; 10, 12 and 13 name no process |
| 2026-12-02 | minor | Every photo moves to the latest process automatically, when the library opens and after sync brings changes in; `develop.setProcess` pins a photo to any process for comparisons |
| 2026-11-24 | minor | V16 (upstream's V15): brush Flow per brush radius travelled, as in Lightroom Classic; V1 to V15 keep the flow per dab. 13 (upstream's 12) is no longer claimed |
| 2026-11-24 | minor | V15 (upstream's V14): Heal and Remove spots pinned to the photo on the spot's edge in log space, source detail matched to the surroundings, sources read at whole pixels |
| 2026-11-23 | minor | V14 (from upstream's V13): negative Texture acts less, fitted to Lightroom exports; upstream's Shadows easing and global wheel are not taken |
| 2026-11-15 | minor | Upstream v0.21.1 merged: upstream's V5 to V8 become V6 to V9 here (raw highlight roll-off, joint colour noise reduction, crystal grain, Highlights / Shadows lettering); V9 is the latest. Upstream's V3 (pixel-scale sharpening) and V4 (calibrated Contrast and Blacks) are not adopted: V3 and V4 keep this fork's meanings. Upstream's AI mask edge and first-Intersect fixes landed in place |
| 2026-11-08 | minor | V9 (upstream's V8): the Highlights/Shadows base keeps the gaps in dark lettering (#3460) |
| 2026-11-07 | minor | V8 (upstream's V7): film grain from crystal layers ([grain.md](grain.md)); V1 to V7 keep their grain |
| 2026-11-05 | minor | V6 (upstream's V5): a raw's tone curve rolls off into white in stops, so raising Exposure keeps recorded highlights (#1632) |
| 2026-10-26 | minor | Process versions restored in this fork: V1 to V4 as before, unversioned fork settings fixed at V5 |
