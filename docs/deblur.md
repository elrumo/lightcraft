# Deblur

Takes slight blur out of a part of a photo, or out of all of it: missed focus, or camera shake. A native frontend runs the models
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

## The whole photo

An entry with `whole: true` is the whole photo instead of an area. It keeps no restored pixels: a 20 megapixel photo's
would be about 40 MB of text, written with every later edit. It keeps `detail`, what the model changed:

- For each pixel of the original, how many stops brighter or darker its luminance became. Blur takes light from one side of an edge
  to the other; giving it back in the pixel's own colour keeps the photo's colours, its light above white and its full
  precision where nothing changed. What only a colour channel lost (a coloured fringe left by a strong shake) stays.
- It is one grey JPEG in base64: 128 is no change, 255 is `range` stops brighter, 1 as many darker, `step` pixels of the original to
  one of the JPEG's.
- The text is at most 2,000,000 characters, about one area of 1024 pixels with noise. The best JPEG quality from 85 down to 35
  that fits is taken, then half the size.
- Under the changes, from the next multiple of 8 rows on, the JPEG holds up to nine 64 pixel squares of the original's own light, side
  by side, taken at `marks`. A renderer that decodes the raw with another decoder looks for them in its own picture, to
  find where the changes belong: an offset of one pixel would draw edges beside the photo's own.

A photo has one such entry, and `feather` and `size` say nothing for it. It lies on the original as the file's orientation shows it,
so a turn, flip, crop or lens correction changes nothing in it.

What the JPEG costs was measured on one sharp 20 megapixel photo, blurred by a computed shake with noise added, with the
unblurred photo standing in for the model's answer:

| Shake | Noise (of white, encoded) | Quality that fits | Text | Error at edges, before | After |
|---|---|---|---|---|---|
| 4 px | 0.4 % | 65 | 1.8 MB | 5.7 | 1.5 |
| 4 px | 1.5 % | 45 | 1.7 MB | 6.0 | 2.2 |
| 10 px | 0.4 % | 75 | 1.9 MB | 13.2 | 1.5 |
| 10 px | 1.5 % | 65 | 1.8 MB | 13.3 | 2.3 |

The error is the root mean square difference from the model's answer in 8-bit steps, so it is what storing it costs, not how
well a model restores a photo. The two columns count edges a little differently (the fifth of the photo with the most change;
pixels that change by more than 0.35 stops).

Making it goes over the original in the same tiles as an area, a row of tiles at a time, so a second copy of the photo is never held.
A 24 megapixel photo is 126 tiles. Drawing it is the first step of a render, on the decoded picture: `photo * (1 - o + o * 2^stops)` with
`o` the opacity, averaged over what a pixel of a smaller picture covers. A picture under an eighth of the original's size
leaves it out. AI Remove and Generative Expand read the photo with it, Deblur itself never does.

A version of the app from before it keeps the entry without `whole` and `detail` when it edits the photo, and then it draws nothing.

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
failed second run (`deblur.run`) leaves the area as it was. A photo turned while an area is restored drops the answer; the
whole photo's still fits.
