# Deblur

Takes slight blur out of a part of a photo: missed focus, or camera shake. A native frontend runs the models
(`lightcraft_vision::host`, Core ML in the LightBites app); without one the commands say that Deblur does not run here,
and photos already deblurred still show and export as they are, because the result is stored with the photo's settings.

## Models

| Kind | Model | Id |
|---|---|---|
| `focus` | Restormer, single-image defocus | `restormer-defocus-coreml` |
| `shake` | MLWNet, RealBlur-J | `mlwnet-realblurj-coreml` |

Both restore what is in the photo. Generative models are out by a maintainer rule: they make up detail. Licences, sizes
and what was compared are in [ai-models.md](ai-models.md). Both take `image` and answer `restored`, `[1, 3, 512, 512]`
floats, and run with `Units::CpuAndGpu` only.

## The setting

`DevelopSettings.deblur` is a list, left out of the JSON while empty; the first 32 areas are read. An area has a `kind`,
`points` and `size` (a brush stroke, as a spot's) or a `shape` (a selection), `feather`, `opacity`, and its `fill`: the
restored pixels, one for each pixel of the original, in the photo's plain light (the decode with its Denoise, before the
camera look, white balance and every other edit). Areas hold one photo's pixels, so Copy Settings, presets, Sync and Auto
Sync leave them behind. A rotation or flip turns them with the photo.

A new area is at most 1024 pixels of the original a side (`deblur.status` → `maxSide`): the stroke with its brush, or the
selection's box, cut to the photo. The stored picture is a little larger, since it holds what Feather 100 reaches.
Readers take a fill of up to 2048 pixels a side, so the limit for making one can rise later without a change in them.

### What a fill costs

Size of its base64 text in MB, measured with a script that encodes test pictures as the core does (clean pictures, then
pictures with noise):

| Side | Clean | With noise |
|---|---|---|
| 512 px | 0.26 to 0.50 | 0.63 to 0.66 |
| 1024 px | 0.97 to 2.03 | 2.54 to 2.66 |
| 2048 px | 3.97 to 8.19 | 10.05 to 10.56 |

Read from code, not timed:

- Pixels far outside the area are stored flat, so a thin stroke costs less than its box.
- In memory the undo steps share one copy of the text, and a snapshot of the catalog writes it once.
- A render's cache key uses a digest of the text, not the text.
- The catalog's log and the sync push write the whole settings, the fill included, for each later edit of the photo. That
  is what the 1024 limit is for.

## Making a fill (`crates/pipeline/src/deblur.rs`)

1. The original is read at its own size; a preview is never a substitute. On a device whose memory can't hold it the
   command is refused.
2. The area with 64 pixels around it is cut into 512 pixel tiles that overlap by at least 64.
3. Each answer is matched to the photo's own tones: `out - G16(out) + G16(photo)`, a Gaussian of 16 pixels. The networks
   shift a tile's brightness a little; this keeps their detail and drops the shift, so tiles meet without a seam.
4. Pixels too bright for the network keep the photo's values.

It reads neither other areas nor spots, so a second run starts from the photo again.

## Drawing it

Just before the spots, in list order: `photo * (1 - a) + fill * a`, with `a` the opacity and the feathered edge. The fill gets
the same steps as the photo before that point, so later changes of exposure, white balance or profile apply to it. No
texture is synthesized and no edge is matched.

## Work and undo (`crates/engine/src/deblur.rs`)

`deblur.add {wait: false}` adds the area at once and restores it on a worker, one network at a time with AI Remove's, with
a cancellable `deblur` row in the activity stack. The picture joins the area's undo step when nothing else was done
meanwhile; otherwise it is a step of its own. A cancelled or failed new area is taken back with its step. A cancelled or
failed second run (`deblur.run`) leaves the area as it was. A photo turned while an area is restored drops the answer.
