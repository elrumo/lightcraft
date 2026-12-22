# Colour NR: joint guide

From process V6 (`docs/process-versions.md`) colour noise reduction uses this method on the CPU
(`crates/pipeline/src/nrc_joint.rs`) and the GPU (kernels `crates/gpu/src/wgsl/nrcj.wgsl`, driver
`crates/gpu/src/nrcj.rs`). Edits on V1 and V2 keep the blurred chromaticity. The history
of the method, including the square-root and per-channel variants it replaced, is in
`docs/nr-color-v2-history.md`.

## Method

- Filter signed, linear `R-Y` and `B-Y`, with original Rec.2020 luminance restored at each
  pixel. No channel clipping, root transform or Jensen correction is used in this filter.
- Estimate Y/chroma noise from median squared high-pass residuals at spacings 1, 2 and 4.
  Larger spacings account for positive correlations from demosaicing. Fit equal-count
  luminance bands with nonnegative coefficients, reject texture-dominated outliers and
  stop extrapolating beyond the bands supported by usable noise measurements.
- Speck brake (before the guide): a pixel whose chroma stands out from the median of the 8
  pixels at distance 2 by more than a threshold (in noise variances), whose luminance step is
  small against that colour step, and whose colour shift does not reach the 16-pixel border of
  its 5 × 5 square at two places (a line or an edge through it always does) gets its chroma moved
  towards that median.
  Threshold 64 and at most half at Color 25, threshold 25 and fully at 100. Luminance is never
  changed, so a bright point (a star) keeps its brightness and, by the luminance test, its colour.
- Make a fixed, lightly denoised guide. At a clear directional edge, average along the
  smoother axis; this keeps thin isoluminant lines visible to the guide.
- Apply conservative, symmetric colour exchanges at increasing spatial scales. The two
  chroma components have identical neighbour weights. Subtract the expected noise from
  guide distances; luminance texture cannot simply increase the raw-pixel retention factor.
  Long taps also check the guide edges between their endpoints.
- Symmetric exchanges preserve channel sums on the full-resolution grid, including its
  borders. This does not promise identical means inside arbitrary cropped regions.
- Colour amount controls the radius and ramps the filtered contribution continuously from
  zero to the normal default of 25. Colour Detail changes edge tolerance; Smoothness changes
  radius (`local::nrc_params`: the coarse reach is three times `(2 + 10 · Color) · (1 + Smoothness)`
  px at full size, scaled with the output).
- Windowed 8-bit renders request extra surrounding pixels for the diffusion's spatial
  dependencies. The existing window/full-frame comparison retains its original tolerance.
- The noise model belongs to the whole frame, not to the pixels a render holds
  (`lightcraft_pipeline::colour_noise`). A frame larger than 12 × 12 tiles of 128 px is measured
  on that grid of tiles spread over it (`nrc_joint::tiles`), resampled, tone-mapped, white-balanced and
  luminance-denoised like the frame (retouching and defringe are left out); a smaller frame
  rendered whole is measured on itself, a window of it on the whole frame. So a loupe window
  is filtered like the same pixels of the full render or the export
  (`joint_colour_nr_measures_the_noise_of_the_whole_frame`). The model is kept in the stage
  cache with the image before the noise reduction: moving a colour slider does not measure again.
- The stage cache keys the denoised image by the colour filter in use, so a change of process
  (Update to Current Process, undo) never reuses the other filter's result
  (`a_process_change_does_not_reuse_the_other_colour_filter`).

## On the GPU

`crates/gpu/src/nrcj.rs` runs the kernels of `nrcj.wgsl` in the order of
`nrc_joint::denoise_with` (transform, speck brake, guide, then the scales, then the reconstruction); every
decision's input comes from the CPU module (`scale_plan`, `strength`, `tolerance`, `speck_brake`, and the
noise model's fit, which takes the samples the `nrcj_samples` kernel writes when the render has no whole-frame
model). The noise is measured on the whole frame; the filter then runs in bands of rows: a picture over 6 MP
(`BAND_PX`; `LIGHTCRAFT_NR_JOINT_BAND_MP` sets another size, 0 the whole picture in one band) is filtered a band
at a time, each band with a halo of rows above and below that it filters but does not keep (`halo`: twice the
scales' steps, plus the largest step, plus 10 rows; 168 rows at Color 25), so a kept row comes out as it would
from the whole frame. The stage's peak is six planes of three floats a pixel in device buffers (the input and five
of its own), so it holds a band's planes (about 0.43 GB) and not the picture's (1.7 GB at 24 MP). Measured with
`lightcraft-cli render --set detail.nrColor=25` on an Apple silicon Mac (HB-574), the render's peak footprint went
from 4.2 to 2.4 GB at 20 MP (Canon EOS R6) and from 6.3 to 3.8 GB at 30 MP (Canon EOS R), at the same speed, with
the same output as the whole-frame filter. A buffer the device refuses fails the render over to the CPU like any GPU stage. The CPU stage
stays the reference and the fallback: for a picture under 3 px a side (no noise to measure), and with
`LIGHTCRAFT_NR_JOINT_CPU=1` (GPU renders then read the picture back for this stage, as they did before the
kernels had a driver in this fork). `joint_colour_nr_matches_cpu` (`crates/gpu/src/render.rs`) compares the two on
the same noisy picture, with the noise model given and measured, filtered whole and in the smallest bands.

## Local checks

```sh
cargo test --release -p lightcraft-pipeline --lib nrc_joint
cargo test --release -p lightcraft-pipeline --lib probe_nrc -- --ignored --nocapture
cargo test --release -p lightcraft-gpu joint_colour_nr
cargo test --release -p lightcraft-gpu --test it
LIGHTCRAFT_GPU=0 cargo run --release -p lightcraft-cli -- render INPUT.ARW -o OUTPUT.png --set detail.nrColor=100
```

`LIGHTCRAFT_PROFILE=1` prints the filter's steps and times and the fitted Y/R-Y/B-Y model.

The regression tests cover signed dark means, luminance, chroma-noise reduction, leaf/black and
isoluminant edges, a two-pixel isoluminant line, structured highlights, spatially correlated noise,
the speck brake (specks removed, stars kept) and the routing by process (`colour_nr_follows_the_process`).
`nrc_joint_reference.rs` keeps an earlier version of the filter for bit-for-bit checks of later speedups.
