# Negative conversion

A photo of film (a phone or flatbed scan, or a camera photo of a negative on a light box) shows the film as it is: a
colour negative orange and inverted, a black-and-white negative inverted, a slide tinted by the light behind it. The
`negative` develop group turns it into a positive **first, in the scene-linear picture**, before White Balance, Exposure
and every other tool, so all of them then work forwards on the positive, exactly as on any photo.

Code: `crates/pipeline/src/negative.rs` (the conversion and the analysis), `crates/engine/src/cmd/negative.rs` (the
commands), settings `Negative` in `crates/develop/src/settings.rs`. A native frontend's renderer implements the same
per-pixel formula; its constants are public in the pipeline module.

## The model

The darkroom's, in densities, per channel of linear Rec. 2020:

- **Film base.** `t = I / base`: the picture divided by the clear film's own colour (the orange mask of a colour
  negative, the light through a slide). `base` is read from the rebate (the unexposed film between frames or at the
  edge), or picked with the eyedropper.
- **Density above the base.** `d = -log10(max(t, 1e-6))`. A negative is dense where the scene was bright, and film's
  density grows with the log of the exposure.
- **Back to light.** `L = 10^(range · (d - high) / (high - low))`: white (1.0) at the highlights' density `high`, the
  shadows' density `low` a `range` of decades below it. Each channel has its own `low` and `high` (each layer of a colour
  film has its own speed and contrast, the base and the light their own colour), so a neutral highlight and a neutral
  shadow come out neutral.
- **Black and white**: one density, from the luminance of `t`; the positive is grey.
- **Slide**: only `t`, the light's colour taken out (with the slide's own Exposure and Contrast as a gain and a power).

The sliders adjust what the analysis found:

| Control | Range | What it does |
|---|---|---|
| `negative.contrast` | -100..100 | `range × 2^(contrast / 100)` |
| `negative.white` (Highlight Clip) | -100..100 | moves `high` by up to 30 % of the density range: positive brightens the highlights |
| `negative.black` (Shadow Clip) | -100..100 | a floor `f = black/100 × 2 × 10^-range`: `L' = (L - f) / (1 - f)`, positive deepens the blacks, negative lifts them |
| `negative.cyanRed`, `negative.magentaGreen`, `negative.yellowBlue` | -50..50 CC | enlarger filtration: a gain of `10^(0.01 × CC)` per channel toward the second colour, brightness (Rec. 2020 luminance) kept |

## The analysis (`negative.auto`)

On a 512-pixel proxy of the photo's linear source:

- **Base**: the median colour of the brightest 1 % of the pixels that are not clipped and, for a colour negative, orange
  (red over green over blue, blue under 85 % of red), so light around the film is not taken for the base. The rebate is
  the clearest film when the scan shows it; without one, the thinnest shadows stand in. A slide's light is the median
  of its brightest 0.5 %.
- **Clip points**: each channel's densities inside the frame, a 10 % border left out (the holder, the rebate, light
  around the film): `low` at the 0.1th percentile, `high` at the 99.7th.
- **Range**: the mean density range over the film's typical contrast (0.6 for colour, 0.65 for black and white),
  kept within 1 to 3.5 decades.

**A roll** (`roll: true`) is analysed once: each frame keeps its own base's brightness (a scan's exposure may change
from frame to frame) with the roll's colour of it (the frames' median), and all frames share the clip points of their
densities pooled. A frame shot darker stays darker, and every frame has the same balance.

## Where it runs

At the start of the white balance (`local::wb_gain`), so the render and every analysis of the white-balanced picture
(Auto tone, the shadows key, Dehaze's airlight, the colour noise model, a colour range mask's sample) see the positive;
`develop.wb` Auto and the white balance picker read the positive too. A converted negative:

- turns the camera's local tone mapping off (it would fight the conversion);
- is not held white by a raw's Kelvin white balance where it is bright (its whites are the film's densest parts, not
  the sensor's clip);
- runs its scene-linear stage on the CPU in the GPU renderer, as Colorize does.

A raw of a negative is converted on its linear development, as a scan is.

## Settings and copies

The group is left out of the settings JSON while it is the default, and written out in full by `to_json_full`. It is
its own copy group (`negative`, "Negative"), **not ticked by default**: a look copied, synced or saved as a preset never
converts or un-converts a photo by accident, and a share never carries it (a conversion is of one roll's scans). Tick it
to copy a conversion. Sidecars carry it in our own namespace with the rest of the settings (`lc:settings`).

## Commands

- `negative.auto {ids?, kind?: "color"|"bw"|"slide", roll?: bool}` → `{converted, failed?}`
- `negative.pickBase {x, y}` (normalized, oriented, uncropped) → `{base}`: the base becomes the colour there and the clip
  points are found again from it; the sliders are kept.
- `negative.info {id?}` → the analysed values, and the film base as a display colour (`baseColor`, `#rrggbb` in sRGB) for a swatch.
- `negative.detect {id?}` → `{negative: bool, kind?}`: whether the photo looks like an unconverted colour negative
  (orange from its clearest to its densest parts, its clearest as orange as a film base, orange or red nearly all over,
  in film's narrow range of light, and with the film's clear base in view: its rebate, the gap between frames or a
  scene's deep shadows make a ceiling of light that a positive's trailing highlights do not; clipped pixels are left
  out). Of the 188 test photos (every test camera, warm indoor and sunset shots among them), none is offered, and none
  comes within one check of it. A scan cropped inside the frame is not offered; it converts the same from the Negative
  group.

## Accuracy

`negative::tests::a_film_round_trip_comes_back` puts a synthetic scene of colour patches through a forward film model
(per-channel gamma 0.55 to 0.62, a flare toe, an orange mask, a scanner light, unexposed rebate around the frame) and back
through the analysis and the conversion: after one exposure and one balance (a gain per channel, as a print's filtration
gives), the median CIE ΔE76 is printed by the test and asserted under 3.
