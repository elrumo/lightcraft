# Auto Settings: what it measures

`develop.auto` (Auto, ⇧A) sets the Light sliders, Vibrance and, when a photo has a clear colour cast, its white balance to
what that photo needs. There is no recipe: a slider answers to one thing the picture shows and stays at 0 when the picture
doesn't need it. It writes ordinary slider values in one undo step, so everything can be changed afterwards. Photos edited
before are not touched.

The code is `crates/pipeline/src/auto_look.rs` (`measured`), used by the command, by HDR and panorama merges and by the desktop
app's Auto. Its measurements are plain statistics of small renders; no AI model is involved. Its numbers are our own judgement
on public-domain and CC0 photos (below), not fitted to another app's output. Up to 2026-12 Auto was a fixed recipe (Highlights
-66, Shadows +52, Contrast +68, Vibrance +30 on every photo, only Exposure measured), which darkened and hardened photos that
were fine.

## How it works

The photo is rendered at 256 px on its long edge with its white balance, profile, colour matrices, black & white mix and crop,
the tone sliders at 0, and without the look on top (curves, grading, effects, masks). The render is read as lightness (CIE L*,
0 to 100). Each slider is then chosen in the order below, and measured on another small render with the ones before it set, so
what is measured is what the photo will look like, with its own camera's tone.

| Slider | Answers to | Stays at 0 when |
|---|---|---|
| Exposure | the faces' lightness when there are any, else the mean lightness of the frame (the middle counts more). A dark photo goes 65 % of the way to a normal one, less past +0.8 EV, and never much further than its lightest tones allow | the mean lies between L* 46 and 64 |
| Highlights | how much of the frame is about to blow out, and whether pulling it down shows detail | hardly anything is |
| Shadows | how much of the frame is dark, and whether lifting it shows detail; a subject on black keeps its black. A face Exposure alone leaves in the dark is lifted too | hardly anything is, or it is empty |
| Contrast | the spread between the darkest and the lightest tenth: up to +24 on a flat photo, down to -12 on a harsh one | the spread is ordinary |
| Whites, Blacks | how far the ends of the range are from white and black, 60 % of the way at most, up to +35 and -40; fog stays soft | the photo reaches them |
| Vibrance | how colourful the photo is: up to +26 on a dull one, less where there is skin | it is colourful, or has no colour |

At the end a check takes back what makes clearly more of the frame white or black than before, a face that was light enough
lighter still, or one just brought out of the dark darker again.

## Faces

`faces` (`[[x0, y0, x1, y1], …]`, 0 to 1 of the uncropped, upright photo, y down) are the ones a detector found. A frontend that
has one passes them with a single photo; without them Auto reads the whole frame. For a selection it runs Auto photo by photo,
each with its own faces and the same number as `run`: they are one undo step as long as nothing else is done in between.

A face in the dark is brought most of the way to a normal one even when a window behind it gets brighter; a face that is lit
well keeps the photo from being brightened past it; one that is nearly blown out brings Exposure down. Faces outside the crop,
and ones much smaller than the largest, don't count; ones that are small in the frame count less than the scene around them.

## White balance

Auto changes the white balance only of a colour photo that is still As Shot, and only for a clear cast (`clear_cast`): one shade
a little off neutral fills the dark, the middle and the light tones alike, the lightest tones carry it too, and hardly anything is
neutral. Sunsets, stage light and auroras are stronger than that or differ between dark and light, and leaves or earth stand
beside highlights of another colour, so they keep their colour. Two thirds of a cool, green or magenta cast is taken out, and
40 % of a warm one (22 mired at most), because warm light is often liked. It errs on the side of leaving a cast: on photos given an
artificial one it finds about a third. White Balance ▸ Auto, and Auto Fix (`develop.autoFix`), correct any cast they find.

## Checking it

`crates/engine/examples/auto_sheet.rs` renders a list of photos unedited and with Auto and prints the values. The numbers were
chosen on 62 photos (31 JPEGs from NASA's image library, 31 raws from raw.pixls.us, one per camera) and then looked at on 43
others (19 and 24) that had not been looked at before; Shadows and Contrast were made a little gentler and a little stronger
after that, on all of them. On those 105 photos Exposure stays at 0 on half, Contrast on a quarter, and Whites, Blacks and Highlights on more than
40 % each; the white balance changes on five. Measuring takes about 0.2 s a photo on one core.

Known limits: it does not know what a photo is of, apart from faces, so a dark photo that is meant to be dark gets lighter
(at most part of the way); a colour chart or a poster is treated like any picture.
