//! Parameter blocks: the per-pixel stage's [`FinishParams`] packed into the 32-bit words the
//! `finish` kernel reads (`F_*` constants, generated from [`FIELDS`]), plus its auxiliary tables.

use crate::ctx::{FailKind, fail};
use lightcraft_develop::{GrainStyle, VignetteStyle};
use lightcraft_pipeline::colorops::POINT_WORDS;
use lightcraft_pipeline::finish::{FinishParams, MASK_TERMS, srgb_lut};

/// Entries per tone-curve table (`lightcraft_pipeline::finish` builds them at this size).
pub const CURVE_N: u32 = 1024;

/// Field name and number of 32-bit words.
const FIELDS: &[(&str, usize)] = &[
    ("W", 1),
    ("H", 1),
    ("NMASK", 1),
    ("MASK_OFF", 1),
    ("SRGB_OFF", 1),
    ("CURVE_OFF", 1),
    ("CURVES", 1),
    ("STAGE", 1),
    ("STAGE_OFF", 1),
    ("STAGE_REFINE", 1),
    ("MSTAGE", 1),
    ("MSTAGE_OFF", 1),
    ("MGRADE", 1),
    ("MGRADE_OFF", 1),
    ("RGB_TONE", 1),
    ("HS_RANGE", 1),
    ("HS_RANGE_LO", 1),
    ("HS_RANGE_HI", 1),
    ("STAGE_WHITES", 1),
    ("GAIN", 1),
    ("EXPO_KNEE", 1),
    ("EV", 1),
    ("AIR", 1),
    ("AIR_PRE", 1),
    ("HL", 1),
    ("SH", 1),
    ("SH_SHIFT", 1),
    ("CLAR", 1),
    ("TEX", 1),
    ("DEHAZE", 1),
    ("DEHAZE_V4", 1),
    ("FORK_REFINEMENTS", 1),
    ("SHARPEN", 1),
    ("SHARPEN_MASK", 1),
    // sharpening reads the texture band (before process V3); capture sharpening's plane, weight and Detail
    ("BAND_SHARPEN", 1),
    ("HAS_SHARP", 1),
    ("SHARP_W", 1),
    ("SHARP_DETAIL", 1),
    ("HAS_CLAR", 1),
    ("HAS_TEX", 1),
    ("HAS_DARK", 1),
    ("HAS_CHROMA", 1),
    ("OPS_IDENTITY", 1),
    ("VIBRANCE", 1),
    ("SATURATION", 1),
    ("DENSITY", 1),
    ("MIXER", 1),
    ("MIX_HUE", 8),
    ("MIX_SAT", 8),
    ("MIX_LUM", 8),
    ("MIX_LSHAPE", 8),
    ("MIX_KEEP", 8),
    ("MIX_SAT_GREY", 1),
    ("NPC", 1),
    ("PC", 8 * POINT_WORDS),
    ("BW", 1),
    ("BW_MIX", 8),
    ("GRADING", 1),
    ("WHEELS", 12),
    ("BLENDING", 1),
    ("BALANCE", 1),
    ("SKIN", 1),
    ("BANDH", 8),
    ("VIG", 1),
    ("VIG_AMOUNT", 1),
    ("VIG_START", 1),
    ("VIG_WIDTH", 1),
    ("VIG_ASPECT_MIX", 1),
    ("VIG_POWER", 1),
    ("VIG_HL", 1),
    ("VIG_STYLE", 1),
    // darken only up to SDR white, keeping the excess (`Vig::keep_headroom`: an HDR render with an SDR-only profile)
    ("VIG_KEEP", 1),
    // the window's offset in the whole output and the whole output's size (pixels)
    ("VIG_VIEW", 4),
    ("GRAIN", 1),
    ("GRAIN_AMT", 1),
    ("GRAIN_SC", 1),
    ("GRAIN_COARSE", 1),
    ("GRAIN_SEED", 1),
    ("GRAIN_STYLE", 1),
    // 0 = the noise styles (GRAIN_AMT .. GRAIN_STYLE), 1 = crystal layers (process V8 on, the film styles)
    ("GRAIN_MODEL", 1),
    // crystal grain: amplitude, footprint (tile px per output px), the arrangement of the patches, the tori's tables in `aux`
    ("GRAIN_K", 1),
    ("GRAIN_FOOT", 1),
    ("GRAIN_PLACE", 1),
    ("GRAIN_SAT", 2),
    ("GRAIN_AFF", 6),
    ("REFINE_SAT", 1),
    ("CALIB", 1),
    ("CALIB_M", 9),
    ("SHADOW_TINT", 1),
    ("OUT_M", 9),
    ("OUT_Y", 3),
    ("OUT_TRC", 1),
    ("OUT_GAMMA", 1),
    // a LUT profile (`lightcraft_pipeline::lut`): its table's offset in `aux`, points a side, amount, domain
    ("LUT", 1),
    ("LUT_OFF", 1),
    ("LUT_N", 1),
    ("LUT_AMT", 1),
    ("LUT_CLIP", 1),
    // where a colour table's grid reaches 0 and SDR white (`color_table::hdr_knees`)
    ("LUT_KNEE0", 1),
    ("LUT_KNEE", 1),
    ("LUT_MIN", 3),
    ("LUT_INV", 3),
    // the output's primaries aren't sRGB's: the lookup and Fade happen in sRGB's (`finish::lut_space`)
    ("LUT_SPACE", 1),
    ("LUT_TO_S", 9),
    ("LUT_FROM_S", 9),
    ("LUT_MAX", 3),
    // the table is a profile's colour table: baked for the output's own primaries, whatever LUT_SPACE says
    ("LUT_TABLE", 1),
    // a colour table that clips: linear output RGB to its linear RGB and back (`color_table::ClipSpace`)
    ("LUT_INTO", 9),
    ("LUT_BACK", 9),
    // Fade, after the look: what it adds to each channel's black (`finish::fade_lift`)
    ("HAS_FADE", 1),
    ("FADE", 3),
    // soft proofing (matrix proofs; `ProofParams`): working → proof RGB, its luma, proof → output, warnings
    ("PROOF", 1),
    ("PROOF_M", 9),
    ("PROOF_Y", 3),
    ("PROOF_OUT", 9),
    ("PROOF_DEST_WARN", 1),
    ("PROOF_DISP_WARN", 1),
    // first row of a band dispatch (the kernel runs over rows Y0.., see `render`)
    ("Y0", 1),
    // Frame row corresponding to row zero of the bound storage.
    ("BAND_Y", 1),
    ("GRID_GROUPS", 1),
    ("GRID_DONE", 1),
    // the render's peak (linear, SDR white = 1; above 1 an HDR render) and its sRGB encoding
    ("PEAK", 1),
    ("PEAK_ENC", 1),
    // also write the HDR picture (half floats after the 8-bit one, see `render`)
    ("HDR_OUT", 1),
    ("MONOTONE_CHROMA", 1),
    // `finish::ChromaBound`: working → linear sRGB, and the slopes the fit needs
    ("CHROMA_REF_M", 9),
    ("CHROMA_NEED", 2),
    // the camera look's chroma scales by display luminance (`ChromaBound::knots`, `ToneMap::chroma_scale`)
    ("CHROMA_KNOTS", lightcraft_pipeline::tone::CHROMA_N),
    // Apple ProRAW's tone in Lightroom's chain (`FinishParams::proraw`, `proraw::ProRawMap`): on
    // (its table on greys is the tone LUT), then its stages (`proraw::ToneStages`, Whites / Blacks
    // set): on, the stage tables' offsets in `aux` and the Blacks / Whites luminance-gain share
    ("TONE_RGB", 1),
    ("TONE_STAGED", 1),
    ("TONE_PRE_OFF", 1),
    ("TONE_BK", 1),
    ("TONE_BK_OFF", 1),
    ("TONE_KB", 1),
    ("TONE_WH", 1),
    ("TONE_WH_OFF", 1),
    ("TONE_KW", 1),
    ("TONE_POST_OFF", 1),
    // Contrast as its own stage after Highlights / Shadows (`ProRawMap::apply_contrast_rgb`): on,
    // and its table's offset in `aux`
    ("TONE_CON", 1),
    ("TONE_CON_OFF", 1),
    // Highlights / Shadows inside the staged map (`ProRawMap::apply_rgb_hs`): on, the profile curve,
    // its inverse and the neighbourhood (base operator + curve) tables' offsets in `aux`
    ("TONE_HS_IN", 1),
    ("TONE_PROF_OFF", 1),
    ("TONE_PROFINV_OFF", 1),
    ("TONE_CTX_OFF", 1),
    // an HDR render's highlight lift over scene luminance (`ProRawMap::apply_hdr`): on, its offset
    ("TONE_HDR", 1),
    ("TONE_HDR_OFF", 1),
    // Highlights / Shadows after the tone map (`proraw::LrHs`): on, then per slider its amount
    // (relative to the reference), pixel / neighbourhood blend and table
    ("LR_HS", 1),
    ("LR_HL", 1),
    ("LR_HL_ALPHA", 1),
    ("LR_HL_TAB", lightcraft_pipeline::proraw::LR_KNOTS),
    ("LR_SH", 1),
    ("LR_SH_ALPHA", 1),
    ("LR_SH_TAB", lightcraft_pipeline::proraw::LR_KNOTS),
];

/// `(name, index)` of every field (for the WGSL constants).
pub fn finish_fields() -> Vec<(&'static str, usize)> {
    let mut i = 0;
    FIELDS
        .iter()
        .map(|(n, len)| {
            let r = (*n, i);
            i += len;
            r
        })
        .collect()
}

/// Offset of field `name`; `None` (and a debug assertion) for a name not in [`FIELDS`].
pub fn index(name: &str) -> Option<usize> {
    let mut i = 0;
    for (n, len) in FIELDS {
        if *n == name {
            return Some(i);
        }
        i += len;
    }
    debug_assert!(false, "unknown finish field {name}");
    None
}

/// A parameter block being filled by name.
pub struct Block(pub Vec<u32>);

impl Block {
    fn new() -> Block {
        Block(vec![0; FIELDS.iter().map(|f| f.1).sum()])
    }
    fn f(&mut self, name: &str, v: f32) {
        self.u(name, v.to_bits());
    }
    fn u(&mut self, name: &str, v: u32) {
        if let Some(slot) = index(name).and_then(|i| self.0.get_mut(i)) {
            *slot = v;
        }
    }
    fn b(&mut self, name: &str, v: bool) {
        self.u(name, v as u32);
    }
    fn fs(&mut self, name: &str, v: &[f32]) {
        let Some(i) = index(name) else { return };
        for (slot, x) in self.0.iter_mut().skip(i).zip(v) {
            *slot = x.to_bits();
        }
    }
}

/// Which optional planes are bound.
pub struct Present {
    pub clarity: bool,
    pub texture: bool,
    pub dark: bool,
    /// The blurred chromaticity follows the mask planes in the `masks` buffer.
    pub chroma: bool,
}

/// Apple ProRAW's Lightroom chain (process V18): its tables appended to `aux`, and the fields
/// that switch the finish kernel to it and point at them.
fn proraw_fields(p: &mut Block, aux: &mut Vec<f32>, fp: &FinishParams) {
    let mut push = |t: &[f32]| {
        let off = aux.len() as u32;
        aux.extend_from_slice(t);
        off
    };
    let proraw = fp.proraw.as_ref().map(|map| {
        let stages = map
            .stages()
            .map(|s| (push(&s.pre), s.blacks.as_ref().map(|(t, k)| (push(t), *k)), s.whites.as_ref().map(|(t, k)| (push(t), *k)), push(&s.post)));
        let contrast = map.contrast_table().map(&mut push);
        let hs_in = map.stages().filter(|_| map.hs_inside()).map(|s| (push(&s.profile), push(&s.profile_inv), push(&s.context)));
        let hdr = map.hdr().map(|(_, t)| push(t));
        (stages, contrast, hs_in, hdr)
    });
    if let Some((stages, contrast, hs_in, hdr)) = proraw {
        p.b("TONE_RGB", true);
        if let Some((pre, blacks, whites, post)) = stages {
            p.b("TONE_STAGED", true);
            p.u("TONE_PRE_OFF", pre);
            p.u("TONE_POST_OFF", post);
            if let Some((off, k)) = blacks {
                p.b("TONE_BK", true);
                p.u("TONE_BK_OFF", off);
                p.f("TONE_KB", k);
            }
            if let Some((off, k)) = whites {
                p.b("TONE_WH", true);
                p.u("TONE_WH_OFF", off);
                p.f("TONE_KW", k);
            }
        }
        if let Some(off) = contrast {
            p.b("TONE_CON", true);
            p.u("TONE_CON_OFF", off);
        }
        if let Some((prof, inv, ctx)) = hs_in {
            p.b("TONE_HS_IN", true);
            p.u("TONE_PROF_OFF", prof);
            p.u("TONE_PROFINV_OFF", inv);
            p.u("TONE_CTX_OFF", ctx);
        }
        if let Some(off) = hdr {
            p.b("TONE_HDR", true);
            p.u("TONE_HDR_OFF", off);
        }
    }
    if let Some(lr) = &fp.lr_hs {
        p.b("LR_HS", true);
        p.f("LR_HL", lr.hl.1);
        p.f("LR_HL_ALPHA", lr.hl.0.alpha);
        p.fs("LR_HL_TAB", &lr.hl.0.tab);
        p.f("LR_SH", lr.sh.1);
        p.f("LR_SH_ALPHA", lr.sh.0.alpha);
        p.fs("LR_SH_TAB", &lr.sh.0.tab);
    }
}

/// The `finish` kernel's parameter block and auxiliary table (tone LUT | chroma scales | sRGB LUT | curve LUTs | mixer
/// stage | measured grading | mask terms | ProRAW tone tables | LUT profile) for `fp` with `masks`
/// (their local adjustments' terms). The crystal grain's tables go after `aux` in the kernel's buffer
/// ([`crate::render`] copies them there).
///
/// `grid_groups`: the workgroups the warped or resampled source took, which the kernel checks against the count they
/// left (`GRID_DONE`) before it writes anything.
///
/// A curve whose length is not [`CURVE_N`] fails the render ([`FailKind::Fatal`]) and returns an
/// empty parameter block with a truncated aux table, which the caller discards (CPU fallback).
pub fn finish_block(fp: &FinishParams, masks: &[[f32; MASK_TERMS]], present: &Present, grid_groups: u32) -> (Vec<u32>, Vec<f32>) {
    let (tone, chroma): (&[f32], &[f32]) = match &fp.proraw {
        Some(map) => (map.lut(), &[1.0; lightcraft_pipeline::tone::CHROMA_N]),
        None => (fp.tone.lut(), fp.tone.chroma_lut()),
    };
    let mut aux = tone.to_vec();
    aux.extend_from_slice(chroma);
    let srgb_off = aux.len();
    aux.extend_from_slice(&srgb_lut()[..]);
    let curve_off = aux.len();
    let stage_off = curve_off + fp.curves.as_ref().map_or(0, |c| c.len() * CURVE_N as usize);
    // process V19's stage (red, green, blue, then the base table) or the earlier processes' curves
    // (and Whites alone after the base table, when Refine Saturation needs it)
    let tables = fp.curves.iter().flatten().chain(fp.curve_stage.iter().flat_map(|c| c.chan.iter().chain([&c.base]).chain(c.whites.iter())));
    for l in tables {
        if l.v.len() != CURVE_N as usize {
            // a wrong-length curve would shift every later aux offset (CURVE_OFF, MASK_OFF and
            // the mask terms that follow) and make the kernel read the wrong data. `fail()`
            // records the failure on this thread so the render falls back to the CPU; the
            // partial `(p, aux)` returned here is never bound to a pipeline.
            fail(FailKind::Fatal, format!("curve table has {} entries, expected {}", l.v.len(), CURVE_N));
            // `p` is only assembled below the curve loop, so an empty block is as good as any:
            // the caller (render.rs) gates on `failed()` right after this returns and bails to
            // the CPU fallback before indexing `p` or uploading `aux`.
            return (Vec::new(), aux);
        }
        aux.extend_from_slice(&l.v);
    }
    // process V19's mixer stage: its 9 chroma and 3 lightness keys, then its table
    let mstage_off = aux.len();
    if let Some(cs) = &fp.mixer_stage {
        aux.extend(cs.chroma.iter().flatten());
        aux.extend_from_slice(&cs.light);
        aux.extend_from_slice(&cs.table[..]);
    }
    // process V19's Colour Grading: the Luminance curve, then per wheel its tint, damping and profile
    let mgrade_off = aux.len();
    let mgrade = fp.ops.measured_grading.as_ref();
    if let Some(g) = mgrade {
        aux.extend_from_slice(&g.lum);
        for w in &g.wheels {
            aux.extend_from_slice(&w.tint);
            aux.extend(w.damping.iter().flatten());
            aux.extend_from_slice(&w.profile);
        }
    }
    let mask_off = aux.len();
    for m in masks {
        aux.extend_from_slice(m);
    }
    let mut p = Block::new();
    proraw_fields(&mut p, &mut aux, fp);

    // a LUT profile's table follows (r changes fastest, as in the .cube file); a colour table's bake bounds its own size
    let lut = fp.lut().filter(|(l, _)| fp.table.is_some() || l.size <= lightcraft_pipeline::lut::GPU_MAX_SIZE);
    let lut_off = aux.len();
    if let Some((l, _)) = lut {
        aux.reserve(l.data.len() * 3);
        for v in &l.data {
            aux.extend_from_slice(v);
        }
    }

    p.b("MONOTONE_CHROMA", fp.chroma_bound.is_some());
    if let Some(bound) = &fp.chroma_bound {
        p.fs("CHROMA_REF_M", bound.reference.as_flattened());
        p.fs("CHROMA_NEED", &bound.need);
    }
    let last = (lightcraft_pipeline::tone::CHROMA_N - 1) as f32;
    let knots = fp.chroma_bound.as_ref().map_or_else(|| std::array::from_fn(|i| fp.tone.chroma_scale(i as f32 / last)), |b| b.knots);
    p.fs("CHROMA_KNOTS", &knots);
    p.u("GRID_GROUPS", grid_groups);
    p.u("W", fp.w as u32);
    p.u("H", fp.h as u32);
    p.u("NMASK", masks.len() as u32);
    p.u("MASK_OFF", mask_off as u32);
    p.u("SRGB_OFF", srgb_off as u32);
    p.u("CURVE_OFF", curve_off as u32);
    p.b("CURVES", fp.curves.is_some());
    p.b("STAGE", fp.curve_stage.is_some());
    p.u("STAGE_OFF", stage_off as u32);
    p.f("STAGE_REFINE", fp.curve_stage.as_ref().map_or(1.0, |c| c.refine));
    p.b("MSTAGE", fp.mixer_stage.is_some());
    p.u("MSTAGE_OFF", mstage_off as u32);
    // 0: off, else 1 + the number of wheels with a tint
    p.u("MGRADE", mgrade.map_or(0, |g| 1 + g.wheels.len() as u32));
    p.u("MGRADE_OFF", mgrade_off as u32);
    p.b("RGB_TONE", fp.rgb_tone);
    p.b("HS_RANGE", fp.hs_range.is_some());
    p.f("HS_RANGE_LO", fp.hs_range.map_or(0.0, |r| r.lo));
    p.f("HS_RANGE_HI", fp.hs_range.map_or(0.0, |r| r.hi));
    p.b("STAGE_WHITES", fp.curve_stage.as_ref().is_some_and(|c| c.whites.is_some()));
    p.f("REFINE_SAT", fp.refine_sat);
    p.f("GAIN", fp.gain);
    p.f("EXPO_KNEE", fp.expo_knee);
    p.f("EV", fp.ev);
    p.f("AIR", fp.air);
    p.f("AIR_PRE", fp.air_pre);
    p.f("HL", fp.hl);
    p.f("SH", fp.sh);
    p.f("SH_SHIFT", fp.sh_shift);
    p.f("CLAR", fp.clar);
    p.f("TEX", fp.tex);
    p.f("DEHAZE", fp.dehaze);
    p.b("DEHAZE_V4", fp.dehaze_v4);
    p.b("FORK_REFINEMENTS", fp.fork_refinements);
    p.f("SHARPEN", fp.sharpen);
    p.f("SHARPEN_MASK", fp.sharpen_mask);
    p.b("BAND_SHARPEN", fp.band_sharpen);
    // (its plane follows the texture plane in the `tex` binding)
    p.b("HAS_SHARP", fp.capture.is_some());
    if let Some(c) = fp.capture {
        p.f("SHARP_W", c.w);
        p.f("SHARP_DETAIL", c.detail);
    }
    p.b("HAS_CLAR", present.clarity);
    p.b("HAS_TEX", present.texture);
    p.b("HAS_DARK", present.dark);
    p.b("HAS_CHROMA", present.chroma);

    let ops = &fp.ops;
    p.b("OPS_IDENTITY", ops.is_identity());
    p.f("VIBRANCE", ops.vibrance);
    p.f("SATURATION", ops.saturation);
    p.f("DENSITY", ops.density);
    p.b("MIXER", ops.mixer);
    p.fs("MIX_HUE", &ops.hue);
    p.fs("MIX_SAT", &ops.sat);
    p.fs("MIX_LUM", &ops.lum);
    p.fs("MIX_LSHAPE", &ops.lum_shape);
    p.fs("MIX_KEEP", &lightcraft_pipeline::colorops::MIXER_HUE_KEEP_Y);
    p.f("MIX_SAT_GREY", lightcraft_pipeline::colorops::MIXER_SAT_GREY);
    p.u("NPC", ops.points.len().min(8) as u32);
    let pc: Vec<f32> = ops.points.iter().take(8).flat_map(|k| k.words()).collect();
    p.fs("PC", &pc);
    p.b("BW", ops.bw.is_some());
    p.fs("BW_MIX", &ops.bw.unwrap_or([0.0; 8]));
    if let Some((wheels, blending, balance)) = &ops.grading {
        p.b("GRADING", true);
        let w: Vec<f32> = wheels.iter().flat_map(|k| [k.a, k.b, k.lum]).collect();
        p.fs("WHEELS", &w);
        p.f("BLENDING", *blending);
        p.f("BALANCE", *balance);
    }
    p.f("SKIN", ops.skin);
    p.fs("BANDH", lightcraft_pipeline::colorops::band_hues());

    // (always: the window's place in the whole output is also where the 8-bit dither's pattern starts)
    p.fs("VIG_VIEW", &fp.view);
    if let Some(v) = &fp.vig {
        p.b("VIG", true);
        p.f("VIG_AMOUNT", v.amount);
        p.f("VIG_START", v.start);
        p.f("VIG_WIDTH", v.width);
        p.f("VIG_ASPECT_MIX", v.aspect_mix);
        p.f("VIG_POWER", v.power);
        p.f("VIG_HL", v.highlights);
        p.b("VIG_KEEP", v.keep_headroom);
        p.u(
            "VIG_STYLE",
            match v.style {
                VignetteStyle::HighlightPriority => 1,
                // 2 is the flat paint (process V25 and later); before that Paint renders like Color
                VignetteStyle::PaintOverlay if v.paint_flat => 2,
                VignetteStyle::PaintOverlay => 0,
                VignetteStyle::ColorPriority => 0,
            },
        );
    }
    if let Some(m) = &fp.calib {
        p.b("CALIB", true);
        p.fs("CALIB_M", m.as_flattened());
    }
    p.f("SHADOW_TINT", fp.shadow_tint);
    p.fs("OUT_M", fp.to_out.as_flattened());
    p.fs("OUT_Y", &fp.out_luma);
    let (trc, gamma) = fp.out_trc.code();
    p.u("OUT_TRC", trc);
    p.f("OUT_GAMMA", gamma);
    if let Some((l, amount)) = lut {
        p.b("LUT", true);
        p.u("LUT_OFF", lut_off as u32);
        p.u("LUT_N", l.size as u32);
        p.f("LUT_AMT", *amount);
        p.b("LUT_CLIP", fp.lut_clips());
        let (k0, k1) = lightcraft_pipeline::color_table::hdr_knees(l.size, &l.domain_min, &l.domain_max);
        p.u("LUT_KNEE0", k0 as u32);
        p.u("LUT_KNEE", k1 as u32);
        p.fs("LUT_MIN", &l.domain_min);
        p.fs("LUT_INV", &std::array::from_fn::<f32, 3, _>(|k| 1.0 / (l.domain_max[k] - l.domain_min[k]).max(1e-6)));
        p.fs("LUT_MAX", &l.domain_max);
        p.b("LUT_TABLE", fp.table.is_some());
        if let Some(c) = fp.lut_clip_space() {
            p.fs("LUT_INTO", c.into.as_flattened());
            p.fs("LUT_BACK", c.back.as_flattened());
        }
    }
    if let Some(lift) = &fp.fade {
        p.b("HAS_FADE", true);
        p.fs("FADE", lift);
    }
    if ((lut.is_some() && fp.table.is_none()) || fp.fade.is_some())
        && let Some((to_s, from_s)) = lightcraft_pipeline::finish::lut_space(&fp.to_out)
    {
        p.b("LUT_SPACE", true);
        p.fs("LUT_TO_S", to_s.as_flattened());
        p.fs("LUT_FROM_S", from_s.as_flattened());
    }
    p.f("PEAK", fp.peak);
    p.f("PEAK_ENC", lightcraft_color::transfer::linear_to_srgb(fp.peak));
    if let Some(pp) = fp.proof.as_ref().filter(|pp| pp.table.is_none()) {
        p.b("PROOF", true);
        p.fs("PROOF_M", pp.to_proof.as_flattened());
        p.fs("PROOF_Y", &pp.luma);
        p.fs("PROOF_OUT", pp.proof_to_out.as_flattened());
        p.b("PROOF_DEST_WARN", pp.dest_warning);
        p.b("PROOF_DISP_WARN", pp.display_warning);
    }
    if let Some(g) = &fp.crystal {
        // the crystal grain's tables follow `aux` on the GPU without being part of it: they stay
        // resident between renders (`Gpu::grain_tables`) and the render copies them in
        p.b("GRAIN", true);
        p.u("GRAIN_MODEL", 1);
        p.f("GRAIN_K", g.k);
        p.f("GRAIN_FOOT", g.foot);
        p.u("GRAIN_PLACE", g.place);
        let mut off = aux.len();
        if let Some(i) = index("GRAIN_SAT") {
            for (slot, sat) in p.0.iter_mut().skip(i).take(2).zip(&g.tile.sats) {
                *slot = off as u32;
                off += sat.len();
            }
        }
        grain_affine(&mut p, fp);
    }
    if let Some((amt, cell, coarse, seed, style)) = fp.grain {
        p.b("GRAIN", true);
        p.f("GRAIN_AMT", amt);
        p.f("GRAIN_SC", fp.px_per_long as f32 / cell);
        p.f("GRAIN_COARSE", coarse);
        p.u("GRAIN_SEED", seed);
        p.u(
            "GRAIN_STYLE",
            match style {
                GrainStyle::Film | GrainStyle::Realistic => 0,
                GrainStyle::Digital => 1,
                GrainStyle::Color => 2,
            },
        );
        grain_affine(&mut p, fp);
    }
    (p.0, aux)
}

/// Output pixel → grain position (fractions of the long edge), as the CPU's `finish` places grain.
fn grain_affine(p: &mut Block, fp: &FinishParams) {
    let long = fp.ow.max(fp.oh);
    let [a, b, c, d, e, f] = fp.out_to_norm.0;
    let (kx, ky) = (fp.ow / long, fp.oh / long);
    p.fs("GRAIN_AFF", &[(a * kx) as f32, (b * ky) as f32, (c * kx) as f32, (d * ky) as f32, (e * kx) as f32, (f * ky) as f32]);
}
