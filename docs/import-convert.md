# Converting files as they are imported

> **Last reviewed:** 2026-12-24 · **Changes:** [revision history](#revision-history)

`library.import` can put another file into the library than the one it was given: a DNG for a camera raw, a HEIC, JPEG or
JPEG XL for a picture. It is off unless `convert` asks for it, raws and pictures each on their own. The engine host's
`import.start` takes the same parameter, and `library.importFormats` says which choices this build has
(`crates/engine/src/import/convert.rs`).

```json
{"paths": ["/Volumes/EOS_DIGITAL/DCIM"], "mode": "copy",
 "convert": {"raw": "dng", "compression": "jxl", "photos": "jxl", "lossless": true, "keepOriginal": false}}
```

| Parameter | |
|---|---|
| `raw` | `keep` (the default) or `dng` |
| `compression` | How the DNG holds the sensor's values: `uncompressed`, `lossless` (lossless JPEG, the default), `jxl` (lossless JPEG XL), `jxlHigh`, `jxlMedium`, `jxlSmall` (lossy JPEG XL) |
| `photos` | `keep` (the default), `heic`, `jpeg` or `jxl` |
| `quality` | 1 to 100 for a lossy picture (85) |
| `lossless` | `jxl` only: every pixel, and a JPEG as the JPEG it was |
| `keepOriginal` | The original goes into the library's folder too, beside the converted file; it is no photo of the library |
| `allowBigger` | Convert also what gets no smaller |

`dng: true`, the older option (Raw files ▸ Copy as DNG), is upstream's own and works for Copy only: the copied raw becomes a
lossless DNG, whatever its size. The same raw always gives the same bytes there, which is how a second copy finds the photo the
first one made, so that DNG names no file it was made from and has no record of it (below). `convert` goes before it.

## What it promises

The photo matters, not the smaller file.

- **The source is never touched.** Not by a Move either: where the converted file is all the library keeps, the original
  stays where it was and is listed in the answer's `kept`. With `keepOriginal` a Move takes the original along.
- **Each file is checked before it is used.** It is made in memory from the bytes the import read, decoded again and
  compared with the original, and only then written under a name nothing else has. A lossless DNG or JPEG XL must give
  every value back, a lossy one the same picture within the bounds below. Its size, capture time, camera, place, ISO and
  aperture must read the same.
- **Whatever can't be converted comes in as it is**, with the reason in the answer's `unconverted`: it is no smaller
  (`bigger`), it would lose something (`hdr`, `transparency`, `depth`, `bits`, `colours`), it holds more than one picture
  (`several`: a burst roll, a stereo pair, layers), it is half of a Live Photo or a motion photo
  (`motion`), it can't be read (`unsupported`), or the result wasn't right (`failed`, with what was wrong in `detail`).
- **The photo knows its original** (`Photo::converted_from`: hash, size, name and format). The original imported again, or
  reviewed again on its card, is that photo, and so is the converted file. An original kept with `keepOriginal` is found
  the same way.
- Videos, DNGs, pictures that are in the chosen format already and photos added in place (`mode: "add"`) are left alone
  without a word.

It runs where the import read each file already: as many at a time as the import reads, in the import's activity row, and
its ✕ stops between one step of a file and the next with nothing half written.

## Raws

The mosaic stays a mosaic: nothing is demosaiced, scaled or white-balanced, at any compression. The DNG carries the black
and white levels, the colour matrices this engine uses for the camera, the as-shot white balance, the noise profile, the
active area and crop, the lens corrections it can say as opcodes, the Exif, GPS and maker-note blocks, the original's file
name, and an embedded preview. A raw that holds a finished linear picture (Canon sRAW) becomes a linear DNG; no
other raw does. The camera's model is written as the raw said it.

**The photo is developed as the camera's raw, not as a DNG.** What a raw opens with here depends on more than a DNG's tags can
say: its maker's white-balance scale, how its black is taken, the tone and colours fitted to its camera JPEG, its camera's neutral look. So
the DNG also carries a private record (`DNGPrivateData`, `crates/raw/src/made_from.rs`): the original's name, size, hash and
format, the levels, white balance and colour as the raw's decoder gave them, and the fitted look
(`crates/engine/src/camera_preview/kept.rs`). `lightcraft_raw::decode` puts them back over the DNG's own sensor values, so
everything above it sees the NEF or CR3 it was, and `Photo::camera_format` says so where only the photo is at hand. It takes 1 to 42 KB. A test
(`a_converted_raw_is_drawn_like_the_original`) imports raws both ways and compares the settings and the pictures. *Convert to DNG* on a photo of the
library (`photo.convertToDng`) writes the same DNG, and the photo then says what it was made of as an imported one does
(`Op::Relink`'s `converted_from`, journal format 26), so its look stays too (`a_raw_converted_in_the_library_is_drawn_as_before`).

- The record counts only while it fits the image it is in (size, layout, sound numbers). Without one, or with a damaged one, a file is the DNG its
  tags describe, which is how every DNG from another program is read, those the *Convert to DNG* command wrote before it did this, and those the
  import's *Copy as DNG* and the DNG export write. A *Copy as DNG* has to give the same bytes for the same raw, which is how the import finds the
  photo again. An exported DNG is made for other programs, which don't read the record, and with it an import here would take the file for the
  photo already in the library.
- The fitted look counts as long as fitting again would ask the same (`LOOK_VERSION`, the camera profiles, the lens data). After
  that the DNG is fitted to its own preview, as a raw is to its JPEG. That preview is the camera's JPEG at 2,048 pixels.
- Other programs ignore the record and go by the standard tags, which describe the same look as closely as they can.
- The record stays when the DNG's metadata is written, and goes when another program writes the file anew without it.

What each costs, as a share of the raw's size, over the raws of the test set (one file a camera, so a rough guide; the test
`real_raws_through_the_import` with `LIGHTCRAFT_ALL_RAWS=1` measures them):

| Raw | Size | `lossless` | `jxl` | `jxlHigh` | `jxlMedium` | `jxlSmall` |
|---|---|---|---|---|---|---|
| Canon EOS RP, C-RAW CR3 | 7.4 MB | kept | kept | 65 % | 41 % | 29 % |
| Canon EOS 7D, sRAW CR2 | 11.1 MB | kept | kept | 23 % | 14 % | 10 % |
| Fujifilm X-E4, lossy RAF | 19.9 MB | kept | kept | 58 % | 38 % | 22 % |
| Fujifilm X100V, RAF | 32.3 MB | kept | 96 % | 38 % | 25 % | 19 % |
| Nikon D70, NEF | 5.5 MB | kept | 78 % | 58 % | 42 % | 31 % |
| Nikon Z 6, NEF | 13.5 MB | 72 % | 63 % | 31 % | 19 % | 15 % |
| Panasonic GH4, RW2 | 14.4 MB | 71 % | 65 % | 36 % | 23 % | 13 % |
| Pentax K10D, PEF | 9.6 MB | 90 % | 83 % | 46 % | 28 % | 17 % |
| Sony A7 III, ARW | 25.6 MB | kept | kept | 64 % | 48 % | 36 % |
| Sony A7S III, ARW | 15.5 MB | kept | 81 % | 57 % | 43 % | 34 % |

*kept*: the DNG would have been no smaller. The mean error of the lossy ones was at most 0.07, 0.17 and 0.34 % of the sensor's range.

- **`lossless`** opens in every DNG reader. Cameras that compress their raws well write files as small, so many raws
  gain nothing from it and are then kept.
- **`jxl`** holds the same values in less room, as DNG 1.7 (June 2023) allows. Older readers can't open it.
- **`jxlHigh`, `jxlMedium`, `jxlSmall`** store the mosaic as lossy JPEG XL on a curve that spreads the error as the
  sensor's own noise is spread, at distances 0.1, 0.25 and 0.5. The original values can't be had again.
- **`uncompressed`** is two bytes a pixel, whatever the camera did.

Kept as they are: raws this engine can't decode, Canon burst rolls (`several`), and raws a Panasonic body framed itself in
another aspect than its sensor's, which a DNG written here can't say yet (`unsupported`). `uncompressed` is made whatever
its size: it is asked for by those who know that it is bigger. The second image of a Canon dual-pixel raw is not in the DNG.

## Pictures

- **JPEG XL, lossless, from a JPEG** repacks the JPEG's own coefficients: about a fifth smaller (11 to 21 % over seven
  cameras' JPEGs), the pixels are the JPEG's, and the exact file comes back out (`lightcraft_codecs::jxl_to_jpeg`). From anything else, every pixel at 8 or 16 bits, with its colour profile.
- **JPEG XL, lossy** names its colour space instead of carrying a profile (sRGB, Display P3 or Rec. 2020: the smallest
  that holds the picture), at 16 bits where the source had more than 8.
- **JPEG** keeps the picture's own profile. An iPhone HEIC's gain map goes along, so its HDR rendition stays.
- **HEIC** is the host's to write (`set_heic_encoder`): the engine has no encoder for it. A frontend that brings one says how each file is
  written; the engine reads the result back like any other. Without one `heic` is an error before anything is imported.
- The Exif block goes over as it is but for the orientation, the XMP packet too; keywords and titles that were only in
  IPTC are written as XMP. A JPEG XL's picture is stored upright, a JPEG's as it was with its orientation.
- The two pictures are compared by area, 48 cells along the long side: a quality may lose detail, never move the colours,
  the brightness or the picture. At most 1.2 % off on average and 10 % in any cell, on sRGB's scale.

**Not offered: AVIF.** The encoder here can't store a colour profile, and is slow.
TIFF, PNG and WebP aren't either: they save nothing over what is there. A JPEG XL gets no gain map, so a photo with an HDR
rendition is kept when `jxl` is asked for. PSD and GIF files are never converted.

## In a synced library

The converted file is the photo's original from then on: it is what a sync server gets. `converted_from` came with catalog
format 25. A server that doesn't know that format yet keeps the photos but not what they were converted from, so update the
server first. A server or device of an older version also draws the DNG by its tags, a little off from the original's look.

## Revision history

| Date | Change | What |
|---|---|---|
| 2026-12-25 | major | *Convert to DNG* on a photo of the library keeps its look: its DNG has the record too |
| 2026-12-24 | major | A converted raw is developed as the raw it was made of |
| 2026-12-24 | major | Written with the feature |
