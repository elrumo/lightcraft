# Masks that follow the photo's depth

A drawn part of a mask (brush, radial, linear) can **follow depth**: it stays on the surface it was put on, bends over it
and leaves out what is turned away from the light. A straight strip across a face then looks like light falling on it: it
steps up over the nose, curves round the cheeks, is dark on the nose's far side, and doesn't touch the hair or the wall
behind. It is a setting of a part, so it combines with everything else a mask does.

It reads the same depth as Lens Blur, Relight and Depth Range ([lens-blur.md](lens-blur.md)): the photo's own depth map, or
the Depth Anything 3 estimate stored in `lens_blur.depth`. Without one the part is the plain shape until there is.

## The settings

`MaskComponent::depth` (`crates/develop/src/depth_follow.rs`), left out of the JSON for a plain part:

| Field | Control | What it does |
|---|---|---|
| `at` | the depth point | The point of the photo whose depth the part goes by. Absent: the part's own pin (a radial's centre, a linear's middle, a brush's first dab), so moving the part puts it on what is under it. |
| `reach` | Depth Reach, 0–100 | How far in front of and behind that depth it applies. 100: every depth. |
| `wrap` | Follow Surface, 0–100 | How much the shape bends over the surface. |
| `shading` | Shading, 0–100 | How much less a surface turned away from the light takes. |
| `angle` | Light Angle, −180–180 | Where the light comes from, in degrees clockwise from the top of the photo. |

With Depth Reach at 100 and the other two at 0 nothing is on, and the part draws exactly as one without the setting. A new
part starts at reach 30, wrap 40, shading 75, light from −60° (the upper left). A new brush has wrap 0, so the paint lands
under the pointer, and shading 40.

## The maths

`crates/pipeline/src/depth_follow.rs` is the reference; every constant is public in `depth_follow.rs` of `develop`. Depths are
nearness (0 the farthest part, 1 the nearest), lengths are in long edges, so previews and exports agree.

- **The part's depth** `a`: the median of 5 × 5 pixels of the depth map around the depth point, on the photo before the lens
  and perspective correction.
- **Depth Reach**: `range = max(2 · (reach / 100)², 0.02)`. The alpha is multiplied by `1 − smoothstep(range / 2, range, |n − a|)`,
  with `n` the depth at the pixel, its edges snapped to the photo's as Depth Range's are (`lensblur::nearness_out`).
- **Follow Surface**: a beam that falls from the side meets a nearer surface before it gets to the part's own depth. So the
  shape is read at `p − light · lean · (n − a)`, with `light` the unit vector to the light and `lean = 2 · wrap / 100` long
  edges per unit of nearness. Here `n` and `a` come from the smooth depth (below), so the shape stays put under its own
  point. Gradients are evaluated there; a brush's dabs are found through tiles over everywhere they reach, since such a place
  may be off the photo (`masks::bent_stroke`). Auto Mask strokes stay where they were painted: they follow the photo's own
  colours.
- **Shading**: with `h` the nearness as a height of one long edge and `∇h` its slope, a surface takes
  `clamp((1 − ∇h · light) / √(1 + |∇h|²), 0, 1)` of the light: 1 facing the camera or the light, 0 turned away. The alpha is
  multiplied by `1 − shading · (1 − that)`.

The bend and the slope read the depth levelled and smoothed as Relight's surface is (`relight::levelled`,
`relight::normal_sigma`): a stored depth has 256 steps, which would show as terraces. That surface is made once per depth and
kept for the last three.

The part's own Invert comes after all of it, then the mask's (Refine Edges, Shift Edge, Feather, Invert, Amount).

The GPU renderer (`lightcraft-gpu`) has no kernel for these parts: it takes the CPU's plane, as it does for Depth Range.

## Commands

- `mask.add` and `mask.addComponent`: `depth: true`, or an object of the fields to change, on `brush`, `linear`, `radial` and
  `line`. `line` is a soft strip: a radial of Roundness 0, long and thin.
- `mask.setDepth {id?, component?, on?, at?, reach?, wrap?, shading?, angle?}` turns it on (from a new part's settings),
  changes it, or with `on: false` takes it off; `at: null` goes back to the pin. Its answer says whether the photo has a depth
  (`hasDepth`); `lensBlur.estimate` makes one.
- `mask.shapeControls` lists a part's `depth_reach`, `depth_wrap`, `depth_shading` and `depth_angle` while it follows depth,
  whether it could (`canFollowDepth`) and its `depth`; `mask.setShapeControl` sets them.
- `mask.handles` gives a depth point of its own as handle 6 (kind `depth`), which `mask.grab` takes and `mask.drag` moves. It
  goes along when the whole part is dragged, and turns with the photo.

## Limits

- It is as good as the depth: an estimate flattens a face's relief and rounds hair off. Follow Surface and Shading make up for
  the flatness, Depth Reach for the rest.
- There is no cast shadow: light doesn't stop behind a nose, it only leaves the side turned away.
- With Depth Reach at 100, Follow Surface draws a thin line of the shape along a hard silhouette, where the depth passes
  through every value between the two surfaces. Any Depth Reach that leaves the background out takes it away.
- Clips have no stored depth, so a part on a clip is its plain shape.
- The egui frontend draws such parts but has no controls for them yet.
