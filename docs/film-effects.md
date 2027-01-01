# Film effects

> **Last reviewed:** 2026-11-11 · **Status:** built (core settings, commands and renderer; `ctl:film.border`, `filmLayer.<i>.*`, `cmd:film.add`; grain styles; Film Effects presets); the editing UI is a native frontend's, not egui's · **Changes:** [revision history](#revision-history)

Film effects put a photo on film and mark it as film gets marked: a **frame** the photo sits in (a 35mm strip with its
sprocket holes, a filed-out negative carrier's black edge, an instant print's frame, a Super 8 frame in its gate) and a **stack of marks** drawn over
the finished picture, bottom to top: light leaks, light streaks, a burnt-out edge, dust with hairs, scratches, and the
picture turned into a negative. All of it
is procedural (no texture files): numbers, a seed and a hash. Nothing here is fitted to or taken from another
application.

## Settings

`film` in the develop settings (`lightcraft_develop::Film`), left out of the JSON while it is the default, so settings
without film effects keep their JSON and `hash64`. The Film eye (section `film`) switches it all off; Reset Section
`film` clears it; Copy Settings, presets and sync carry it as the **Film Effects** group (`SettingsGroup::Film`), and a
copy of a photo without film effects clears them on the photo it is pasted onto.

| Setting | Values | Default | What it does |
|---|---|---|---|
| `film.frame` | `none`, `strip`, `filed`, `instant`, `super8` | `none` | the frame; the photo shrinks into its window, the output keeps its size |
| `film.frame_tone` | `dark`, `light` | `dark` | strip and Super 8: black slide base or amber negative base; instant: black or white frame |
| `film.border` (`ctl:film.border`) | 0..100 | 30 | filed edge and instant frame: how wide the border is |
| `film.markings` | bool | true | strip: a frame number and an arrow along the edge |
| `film.vary` | bool | true | each photo draws its own marks; off, the same marks on every photo ("Same on Every Photo") |
| `film.layers[]` | at most 8 | none | the marks, bottom to top (below) |

A layer: `{id, kind, visible, seed, amount, size, angle, offset, color, texture, tone, fibres}`. The numbers are
generic; each kind reads its own, and their sliders are indexed controls `filmLayer.<i>.<field>` (`develop.set`).
Angles are degrees counter-clockwise: 0 the right edge (a horizontal line), 90 the top, −90 the bottom.

**Gallery effects** (kind `shader`, 2026-11-26): a native frontend can keep its own shader effects in the same stack, so
they share the layer list, its undo steps, reordering, copy and paste, presets and sync. The layer names the effect in
`shader` (an id of 1 to 40 characters: lower case letters, digits, `_`; left out of the JSON when empty) and keeps its
sliders in the numeric fields (`amount` is the opacity, the other six hold the effect's own sliders, each stretched over its
field's range by the frontend). The core draws nothing for it (`FilmKind::is_mark` is false, so a photo with only such
layers has no film pass), a frontend that does not have the effect skips the layer, and the order of the stack is the order
the frontend draws the effects in, each over the one before. `film.add {kind: "shader", shader, values?}` adds one and
`film.setShader {id, shader, values?}` gives a layer another effect in the same place, each one undo step. A kind this build
does not know (written by a newer build) reads as `unknown`, is kept in the stack and drawn as nothing, so the photo's other
edits load; a build older than this one, whose `FilmKind` has no such fallback, cannot read the layer.

| Kind | Fields (label) | Starting values |
|---|---|---|
| `leak` Light Leak | amount, size (Reach), angle (Direction), offset (Position), color, texture | 60, 45, 90, 0, 0, 50 |
| `streak` Light Streak | amount, size (Width), angle, offset, color, texture | 50, 25, 0, 0, 0, 50 |
| `burn` Edge Burn | amount, size (Depth), angle (Edge), color, texture (Roughness) | 80, 12, −90, 20, 60 |
| `dust` Dust | amount, size, fibres (Hairs), tone (Dark ↔ Light), texture (Softness) | 40, 40, 25, 100, 30 |
| `scratches` Scratches | amount, size (Width), angle, tone, texture (Breaks) | 30, 20, 0, 100, 50 |
| `negative` Negative | amount, texture (Orange Mask) | 100, 60 |

Commands (`crates/engine/src/cmd/film.rs`), each one undo step: `film.add {kind, seed?}` (a random seed, the kind's
starting values, on top), `film.delete {id}`, `film.visible {id, visible?}`, `film.duplicate {id}` (above the original,
its own seed), `film.move {id, to | delta}` (0 = bottom), `film.shuffle {id, seed?}`, `film.list`. The frame and the
switches are plain settings: `develop.merge {settings: {film: {frame, frame_tone, border, markings, vary}}}`.

### Per-photo variation

A layer's seed as drawn is `hash(seed, salt, 0x68e31da4)` while `vary` is on, else `seed`. `salt` is FNV-1a (32-bit)
of the photo's id as a decimal string (the id sync uses, so every device draws the same marks); a render of no
particular photo (the CLI) uses 0. So a preset or a paste that puts the same layers on many photos gives each its own
dust and leaks with no seed rewritten, and Shuffle changes `seed`.

## Method (`crates/pipeline/src/film.rs`)

The effects are drawn over the finished picture (after grain and the LUT, the last step of a render), in **linear light
of the output's primaries**, SDR white 1. Colours are linear sRGB, taken to the output's primaries once. Every position
is in units of the whole output's **long edge** from its top-left, from the pixel's centre in the whole output: `u =
(x + 0.5) / long`, so a zoom window, a preview, a thumbnail and an export draw the same marks. `pu = 1 / long` is a
pixel's size; shapes are antialiased over `0.75 pu` and a shape thinner or smaller than a pixel fades by its area, so a
small render looks like a large one scaled down.

### Noise

- `hash(x, y, seed)`: `h = seed ^ x·0x8da6b343 ^ y·0xd8163841` (wrapping, 32-bit), then `h ^= h >> 16; h *= 0x7feb352d;
  h ^= h >> 15; h *= 0x846ca68b; h ^= h >> 16`. `rand = (hash >> 8) / 2^24`; `rand_n(x, y, seed, n) = rand(x, y, seed +
  n·0x9e3779b9)`.
- `value_noise`: `rand` on the integer lattice joined by the quintic `t³(t(6t − 15) + 10)`.
- `fbm(x, y, seed, octaves, footprint)`: octave `o` at frequency `2^o`, weight `0.5^o`, seed `seed + o·0x632be5ab`, each
  faded to 0.5 by `1 − smoothstep(0.25, 1, footprint · 2^o)`, normalised by the weights.

### Light: leaks, streaks, burns

An intensity `I` becomes leaked light through film's response, `L = 1 − e^(−I·k)` per channel, with `k = (1, 0.42,
0.15)` turned by Color toward `(1, 0.18, 0.30)` (magenta red, −100) or `(1, 0.85, 0.22)` (yellow, 100): weak light reads
deep red, then orange and yellow, white where it burns. It is added as `c + L·(1 − clamp(c, 0, 1))`: a screen in SDR,
nothing added over white in an HDR render.

With `dir = (cos θ, −sin θ)`, `q` the position from the frame's centre, `ext = |dir.x|·w/2 + |dir.y|·h/2`: the depth from
the edge the light comes from is `t = ext − q·dir` and the place along that edge `s = −q.x·dir.y + q.y·dir.x`.

- **Leak**: reach `R = 0.05 + 0.6·size`; a patch centred at `((rand_n(0,0,seed,1) − 0.5)·0.9 + offset·0.5)·edge length`
  (the seed's place along the edge, moved by Position; edge length `|dir.y|·w + |dir.x|·h`), width `(R·(0.6
  + 0.8·rand_n(0,0,seed,2)) + 0.08)·(1 + 0.8·t/R)`, Gaussian across it; falloff `0.65·e^(−t/0.25R) + 0.35·e^(−2(t/R)²)`;
  bands `n = fbm((s + 0.6R·warp)·1.8/R, t·0.5/R, seed, 2)`, `warp = fbm(s·1.5/R, t·0.8/R, seed ^ 0x1111, 2) − 0.5`;
  `I = amount·3·falloff·patch·(1 − texture + texture·1.6·smoothstep(0.2, 0.8, n))`.
- **Streak**: normal `n = (−dir.y, dir.x)`; distance `d = q·n − offset·ext_n`; width `W = 0.01 + 0.3·size^1.5`; band
  `e^(−2(d/W)²) + 0.6·e^(−2(d/0.25W)²)`; `I = amount·2.4·band·mod(fbm(along/3W, d/W, seed, 4))`.
- **Burn**: depth `D = 0.006 + 0.22·size^1.6`; edge `D·max(1 + rough·1.6·(fbm(s/(1.5D + 0.01), 0.5, seed, 3) − 0.5), 0.15)`;
  a grainy boundary `(fbm(u/0.0015, v/0.0015, seed ^ 0x2222, 2) − 0.5)·rough·0.6D` added to `t`; inside =
  `smoothstep(edge + soft, edge − soft, t')`, `soft = max(0.75pu, 0.12D)`; glow `e^(−max(t − edge, 0)/(0.8D + 0.015))`;
  `I = amount·(5·inside + 1.2·glow·(1 − inside))`.

### Moving a mark on the photo

A frontend that lets a leak, a streak or a burn be dragged on the photo sets its sliders from the finger's place `q`
(from the frame's centre): a **streak** keeps its angle and passes through it, `offset = clamp(q·n / ext_n, −1, 1)·100`;
a **leak** or a **burn** comes from the edge the finger is toward, `angle = atan2(−q.y, q.x)`, and the leak is centred
on that direction by the offset that undoes its seed's place, `offset = −(rand_n(0,0,seed,1) − 0.5)·1.8·100` (`seed` as
drawn, per-photo variation included). `film::tests::a_leak_moves_along_its_edge_with_its_offset` pins the number a
native frontend's arithmetic is checked against. No engine command: it is one drag of the layer's sliders.

### Marks: dust, hairs, scratches

Marks mix the picture toward light `(0.92, 0.92, 0.90)` or dark `(0.006, 0.006, 0.006)` by their coverage; each speck,
hair or scratch is light when its own random number is under `(tone + 1)/2`.

- **Dust**: three octaves of cells — `(cell, chance at Amount 100, radius range in cells)` = `(1/10, 0.06, 0.03–0.10)`,
  `(1/28, 0.10, 0.03–0.10)`, `(1/75, 0.12, 0.04–0.12)` — each cell of the 3 × 3 around the pixel holding a speck when
  `rand_n(cell, seed_o, 0) < chance·amount`. A speck sits at `(cell + 0.2 + 0.6·r1)·size`, radius `(rmin + (rmax −
  rmin)·r3³)·cell·(0.45 + 1.4·size)`, turned by `r4·2π`, squashed by `1 + 2·r5²`, its outline `0.65 + 0.7·value_noise`
  read round a circle; softened by `texture·radius·0.8`, opacity `0.55 + 0.45·r8`.
- **Hairs**: cells of 1/6 holding a hair when `rand < 0.6·amount·fibres`: a cubic Bézier of length `(0.35 + 0.6 r3)·cell`
  with two bends, width `(0.00025 + 0.0006 r6)·(0.45 + 1.4·size)`, thinner toward its ends, distance along 16 pieces.
- **Scratches**: slots of 0.025 across the line's normal, each holding a scratch when `rand_n(j, 0, seed, 0) < 0.5·amount`;
  a slow wobble (`0.006·(value_noise(along·2.5, 7.3 j) − 0.5) + 0.0015·(value_noise(along·14, 1.9 j) − 0.5)`), width
  `(0.0002 + 0.0022·size^1.5)·(0.5 + r2)`, a faint halo, broken where `value_noise(along·3 + 17 j, 0.5)` is under
  `0.75·texture`, running a random part of the frame.

### Negative

The layer turns what is under it into a negative, per channel of the picture (clamped to 0..1): `n = (1 −
c^(1/2.2))^2.2` (film inverts densities; inverted in linear light the picture is washed out), tinted by a colour
negative's orange mask, `n · (1 + mask·(M − 1))` with `M = (1, 0.52, 0.26)`, and mixed in by the amount, `c + (n − c)·
amount`. Marks under it in the stack are inverted with the photo; marks over it are drawn on the negative. It has no
pattern (Shuffle changes nothing).

### Frames

The frame's window is a rectangle in whole output pixels (rounded half up); the picture is shrunk into it covering it,
centred, with an area-weighted resample in linear light, and the frame is drawn round it per pixel. The output keeps its
size. A windowed render with a frame works on the whole output and keeps its window.

- **35mm strip** (the public 35mm dimensions, millimetres): film 35 wide, frames 36 × 24 at a 38 mm pitch, perforations
  1.98 along × 2.79 across with 0.5 corners, their outer edge 2.01 from the film's edge, one every 4.75. The strip runs
  along the output's long edge; the film's width fills the short side unless 38 mm would not fit along the long one
  (then the scanner's light shows past the film's edges). Dark: slide base `(0.006, 0.006, 0.007)`, holes and the light
  past the film `(0.95, 0.94, 0.90)` with a faint glow into the base; light: amber negative base `(0.70, 0.27, 0.09)`.
  The base's density wanders ±6 %. Edges soften over at least 0.06 mm (a scan is never sharp). Markings: an arrow and
  the frame number (1–36, from the seeds), and the number with an A half a frame on, as 5 × 7 dots (pitch 0.17 mm) in
  the margin outside the holes on one side, orange on a slide, dark brown on a negative. The window has 0.3 mm corners.
- **Filed edge**: a black border `0.012 + 0.10·border` wide, its inner edge filed by hand (a slow fBm wander and fine
  teeth reaching into the photo by up to about a third of the border).
- **Super 8** (the public Super 8 camera aperture and pitch, millimetres): the frame 5.79 × 4.01 (its width along the
  output's long edge) and the gate round it (0.16 past it across the film, 0.36 along it), on the side that fills first. The window has
  0.12 corners, and its edge and the next frames' wander by up to 0.01 (`fbm` along the edge, seeds `0x297a2d39 ^ n`).
  Past the 0.22 frame lines (pitch 4.234) the next frames' edges show bright `(0.80, 0.74, 0.60)`, varied ±10 %. The
  perforation, 0.914 across × 1.143 along with 0.18 corners, sits beside the frame's middle on its left, reaching 0.07
  into it: dark inside (the base), its rim 0.035 wide lit in the neighbours' colour at 85 %. Edges soften over at least
  0.03 mm. Base and tone as the strip's, its density wandering ±6 % (seed `0x2c1b3c6d`).
- **Instant**: sides and top `0.02 + 0.07·border`, the bottom 3.5 times that (the window keeps 30 % of the height),
  white `(0.80, 0.79, 0.76)` or black paper with a faint texture, and a soft shadow on the picture along its top and left.

## Grain

The photo's grain (`grain` in the settings, the Effects panel's Grain: `ctl:grain.amount`, `grain.size`,
`grain.roughness`) is not a layer of the stack: it is added to the encoded picture after the LUT and before the film effects
(`finish::grain_apply`), so a look neither colours the grain nor makes it stronger. A frontend may show it as the stack's first layer; it is the same setting. `grain.style`
(`GrainStyle`, left out of the JSON while it is `film`, so older settings keep their hash; a copy writes it, and Auto
Sync compares it) says what the grain is. The first three use the same lattice noise (`grain_noise`: Size, Roughness and the
attenuation at small sizes are shared), with `n_k` the noise of seed `seed ^ GRAIN_CHANNEL[k]` for channel `k`:

| Style | Added to channel `k` of the encoded pixel `e` |
|---|---|
| `film` | `amount·n·strength(e_k)`, one noise for the three channels, film grain's strength (0.0575 at the ends, 0.084 at mid grey) |
| `digital` Digital Noise | `amount·(0.8·n + 0.6·n_k)·(0.10 − 0.06·e_k)`: a sensor's noise, partly each channel's own, strongest in the shadows |
| `color` Color Noise | `amount·(n_k − mean(n))·1.2247·(0.10 − 0.06·e_k)` on a lattice twice as coarse: blotches of colour that leave a grey its brightness |
| `realistic` Realistic Film Grain | crystals exposed one by one by the photo, drawn by a native (non-Rust) frontend's renderer; here the crystal grain of `film` from process V8, on every process ([grain.md](grain.md)) |

Tests: `finish::tests::grain_styles_are_film_a_sensor_and_colour`, the GPU equivalence cases `grain (digital)` and
`grain (colour)`, `presets::tests::grain_style_wire_names_and_copies`.

## Presets

The built-in **Film Effects** group (`presets::film_effects`): Light Leak, First Frame (a burnt edge and a leak),
Dusty Negative (filed edge, dust, scratches), 35mm Slide, Negative Strip, Instant Print and Old Projector. Each sets
`film` (a frame and marks with fixed seeds; every photo still draws its own, `film.vary`) with film's grain and a
little tone. `presets::tests::film_effects_presets_draw_film`. On a clip they go on as their clip variant: a strip or a Super 8 frame
becomes the running gauge, a filed edge and an instant card are left out ([video](video.md#presets-on-a-clip)).

## On a clip

A clip's pictures are drawn with `DevelopSettings::at_clip_time(seconds)`: film's grain and the dust are drawn anew for each
picture (their seeds mixed with the picture's step of `CLIP_GRAIN_PERIOD`, 1/240 s, by `clip_seed`), scratches every
`CLIP_SCRATCH_PERIOD` (half a second), and light leaks, streaks and burns pulse slowly (`clip_pulse`: 0.55..1 of their
amount over a 2.5 to 5 s wave from their seed). The engine's clip export (`video_export`) does it for every picture; a native
frontend does the same on its own renderer, so its playback, scrubbing and export agree. A photo keeps its settings as they are.

A clip also takes film kinds of its own (`FilmKind::CLIP`, never in a photo's panel; `film.add` refuses one when the
active photo is not a clip). They are not marks (`FilmKind::is_mark` is false): the core's film pass draws them only on a
picture with a time in its clip (`SourceInfo::clip_time`, `film::Setup::new_at`), after the frame and marks, in the app's
order: halation, then the picture's own pass (flicker, bleach, fade, breathe, letterbox), then the gauge round it, then the
weave. Each kind once (the topmost layer of it wins), each by the layer's own seed; their wander is `clip_wander`, the same
smooth noise as the app's `ClipTime.wander`. The engine's clip export and `video.frame {edits: true}` give each picture its
time; a clip's loupe and thumbnails take its cover time (or its start). A photo has no clip time, so it renders exactly as
before, whatever kinds its settings carry. Halation, a gauge and the weave need the whole picture
(`Setup::needs_whole`), so a zoomed render of a clip with one of them renders the whole output first.

| Kind | Fields | What it draws |
|---|---|---|
| `weave` | amount, size (speed), texture (jitter) | the picture wanders in the gate, more along the film than across |
| `flicker` | amount, size (speed), color (each colour its own), texture (jitter) | the exposure flickers, up to ±½ stop |
| `halation` | amount, size (reach), color (hue), tone (threshold) | a red glow round bright light |
| `fade` | amount, color (magenta red .. cyan), tone (lifted blacks), texture (colour lost) | a faded print |
| `bleach` | amount, texture (contrast) | bleach bypass: less colour, more contrast |
| `breathe` | amount, size (how far in), texture (how much it moves) | a vignette that breathes |
| `gauge8`, `gauge16`, `gauge35`, `gauge70` | size (film shown), tone (print black .. negative orange), fibres (edge markings), texture (soft gate) | Super 8, 16 mm, 35 mm or 65/70 mm film round the picture: perforations, frame lines with the next frames, edge markings; our own drawing |
| `letterbox` | amount (bars' opacity), size (ratio, `FilmKind::letterbox_ratio`: 1 + size / 50) | black bars to 1.33, 1.66, 1.85 or 2.39:1 |

The **Film for Clips** presets (`presets::clip_film`, `CLIP_FILM_GROUP`): Holiday Reel (Super 8 at 18 fps), Newsreel (16 mm
black and white), Feature Print (2.39:1), Epic Wide (65/70 mm), Silver Retained (bleach bypass) and Faded Reel. Each sets a
look, film's grain, a clip's film kinds and `video.fps`; `preset.apply` gives the frame rate to clips only, a photo takes the
rest. `presets::tests::clip_film_presets_carry_a_clips_film_and_frame_rate`,
`tests_video::a_clip_film_preset_gives_a_clip_its_frame_rate_and_a_photo_only_its_film`.

## Renderers

- **CPU** (`render_impl`): after `finish` (8-bit, before the histogram) and `finish_deep` (16-bit and float, before the
  window is cut).
- **GPU** (`lightcraft-gpu`): drawn on the CPU over the read-back 8-bit picture. A deep render with film effects goes to
  the CPU renderer (`gpu_renders`).
- **Without the frame**: an uncropped view (the Crop tool, `apply_crop: false`) and a loupe asked with `render.view {filmFrame:
  false}` (`RenderJob::with_film_frame`: a screen that maps taps onto the photo, as Masking, Remove and Red Eye do) leave the
  frame out, so a tap lands where it shows; the marks stay.
- **A native (non-Rust) frontend** draws the same with its own kernel; the numbers above are its specification, and
  `film::tests` its reference. The LightBites app's clip kinds (`VideoFilmPlan`, `VideoFilmKernel`) are the reference for
  the core's: same parameters, seeds and order.

## Caption: writing and drawing on the instant frame

An Instant frame's bottom strip takes words and a freehand sketch, as the white strip of a real print does. `film.caption` is
optional (left out of the saved settings while there is none, so a photo without one keeps its JSON and hash):

| Field | Values | Default | |
|---|---|---|---|
| `text` | at most 120 characters, `\n` starts a line (about three fit) | empty | the words |
| `show_text`, `show_sketch` | bool | true | each part can be hidden without losing it |
| `font` | an id the frontend knows (`hand`, `note`, `script`, `marker`, `sans`, `type`); a name it does not know draws as `hand` | `hand` | the core keeps the id only: fonts are the device's |
| `size` | 0 (as large as fits) or 5..100, percent of the strip's height a line | 0 | the type never overflows the strip |
| `color` | sRGB 0..1, or none | none | none: dark ink on a white frame, light on a black one |
| `align`, `bold` | `left`, `center`, `right`; bool | `center`, false | |
| `tilt` | −15..15 degrees, clockwise on the screen | −1.5 | the natural lift of handwriting |
| `strokes` | at most 200 strokes of at most 2,000 points (20,000 in all) | none | `{color?, width, points: [[x, y, pressure]]}` |

Everything is in the strip's own units, so a caption looks the same in a loupe, a thumbnail and an export at any size: a
point's `x` and `y` are 0..1 across and down the strip (the window's width, from the window's bottom edge to just above the
print's bottom edge), a stroke's `width` a fraction of the strip's height, the pressure 0..1 (a finger is 1). Strokes are
vector: a renderer smooths them with a curve through the points. `FilmCaption::sane` brings every value into range when settings
are merged or read, so a hostile file cannot make a renderer allocate or loop without bound.

It is **per photo**: Copy Settings, Film presets and preset creation take the frame and leave the caption out
(`extract_groups`), and the photo they land on keeps its own. The commands are `film.captionStroke` (one stroke, one undo step)
and `film.captionErase` (one stroke by index, or the whole sketch); the words and options are `develop.merge {film:
{caption: {...}}}`.

**This core's renderer draws the frame and not the caption** (it needs the device's fonts): a native frontend draws the
caption over the strip after the frame, from the numbers above. A frontend that cannot should treat a photo with a caption as
one it does not render.

## Tests

`film::tests` (each kind marks where it should and leaves the rest; a negative inverts what is under it; dust and scratches follow their tone; hairs come with
fibres; the same marks at any size; a window is cut from the whole; seeds, salts and Same on Every Photo; the strip's
window and hole pitch, the negative's amber; filed and instant borders; hostile numbers and one-pixel pictures; 8-bit and
deep alike; each clip kind drawn on a clip's picture and never on a photo, moving with its time, the same at any size), `lightcraft_develop` (`default_film_is_not_serialized_so_existing_hashes_stay`, `an_instant_frames_caption_is_bounded_and_leaves_no_trace_without_one`,
`amount_scales_groups_the_photo_leaves_out`), and the engine's `tests/film.rs` (the commands as undo steps, Copy and
Paste carrying or clearing the group), and `tests_video::a_clips_own_film_kinds_are_drawn_on_its_pictures_and_go_on_clips_only`
(the export and `video.frame` draw a letterbox on every picture; `film.add` refuses it on a photo).

## Border

A border round the photo (`border`, a group of `develop` settings of its own) sits beside the film frame: a plain border, a mat or a picture
frame, with the photo shrunk inside it so the output keeps its size. A native (non-Rust) frontend draws it; this core keeps it (it syncs,
copies, goes in presets and sidecars) and renders the photo plain, as it does a layer's style. It travels with the Film Effects group of Copy
Settings and presets (no border is a choice too: the group clears the one it lands on), and is left out of the JSON and the hash while it is the
default.

| Setting | Values | Default | |
|---|---|---|---|
| `border.style` | `none`, or an id of 1 to 32 letters, digits, `-` and `_` | `none` | the frontend's own ids: the core keeps what it is given, so a newer frontend's style survives an older one; anything else reads as `none` |
| `border.width` (`ctl:border.width`) | 0..100 | 30 | the margin round the photo, 0 to 30 % of the short edge |
| `border.frame` (`ctl:border.frame`) | 0..100 | 50 | a framed style: the share of the width that is the moulding (the rest is mat) |
| `border.corners` (`ctl:border.corners`) | 0..100 | 0 | the photo's corner radius |
| `border.shadow` (`ctl:border.shadow`) | 0..100 | 0 | the shadow under the photo |
| `border.color` | sRGB, 0..1 each, or `null` | none | the mat's (or a plain border's) colour; none: the style's own |

Moving a border slider with no border on turns the `plain` style on. `reset_section(Border)` starts the group over. Test: `lightcraft_develop`
`a_border_is_kept_copied_and_bounded_and_leaves_no_trace_when_off`.

## Gradient map

The photo's tones in a gradient's colours (`gradient_map`, a group of `develop` settings of its own): the photo's shadows take the gradient's
first colours, its highlights the last. A native (non-Rust) frontend draws it; this core keeps it (it syncs, copies, goes in presets and
sidecars) and renders the photo plain, as it does a border. It is a group of its own in Copy Settings and presets (`gradientMap`, copied by
default; no gradient map is a choice too), and is left out of the JSON and the hash while it is the default.

| Setting | Values | Default | |
|---|---|---|---|
| `gradient_map.enabled` | on or off | off | the gradient and how it is laid over the photo are kept while it is off |
| `gradient_map.stops` | 2 to 8 of `{at, color}` | black to white | `at`: the tone, 0 (black) to 1 (white), as a screen shows it; `color`: sRGB, 0..1 each. Kept in the order of their tones; a merge gives the whole list |
| `gradient_map.amount` (`ctl:gradientMap.amount`) | 0..100 | 100 | the opacity |
| `gradient_map.blend` | an id of 1 to 32 letters, digits, `-` and `_` | `normal` | the frontend's own ids, as `border.style`: the core keeps what it is given; anything else reads as `normal` |

`develop.sectionEnabled {section: "gradientMap"}` switches it off and on, `reset_section(GradientMap)` starts it over. A server from before
catalog format 29 would drop it, so a device holds it back from one ([`sync.md`](sync.md)). Test: `lightcraft_develop`
`a_gradient_map_is_kept_copied_and_bounded_and_leaves_no_trace_when_off`.

## Open

- No egui panel (the core renders the settings any frontend makes).
- A zoomed engine render with a frame renders the whole output; a banded export with a frame is not banded.

## Revision history

| Date | Change |
|---|---|
| 2027-01-01 | The presets' frames and marks on a clip are a movie film's (`presets/clip.rs`). |
| 2026-12-30 | The Gradient map group (`gradient_map`): the photo's tones in a gradient's colours, kept by the core and drawn by a native frontend. |
| 2026-12-25 | Grain style `realistic`: film simulated crystal by crystal by a native frontend's own renderer; the core draws it as its crystal grain. |
| 2026-12-21 | The Border group (`border.*`): a border, mat or frame round the photo, kept by the core and drawn by a native frontend. |
| 2026-12-09 | The core draws a clip's own film kinds on its pictures (`SourceInfo::clip_time`), like the app; `film.add` keeps them off photos. |
| 2026-12-08 | On a clip: grain and marks move by the picture's time (`at_clip_time`), a clip's own film kinds (weave, flicker, halation, fade, bleach, breathe, four film gauges, letterbox) and the Film for Clips presets. |
| 2026-11-28 | Instant frame caption: `film.caption` (words and a vector sketch on the bottom strip), `film.captionStroke`, `film.captionErase`; per photo, left out of copies and presets. |
| 2026-11-26 | Gallery effects: layer kind `shader` with a `shader` id, `film.setShader`, an `unknown` fallback for kinds from newer builds. |
| 2026-11-19 | The Super 8 frame (`film.frame: super8`). |
| 2026-11-15 | Header in the revision-history form upstream's `cargo xtask parity` asks for (upstream v0.21.1 merged). |
| 2026-11-11 | Last change before the header rule (recorded in the old header, no note). |
