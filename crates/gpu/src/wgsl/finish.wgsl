// The per-pixel stage: a straight port of `lightcraft_pipeline::finish` (keep in step with it).
// Bindings: img (rgb, pre-exposure), log_l, base, clar, tex, dark, masks (NMASK planes, then the
// blurred chromaticity when HAS_CHROMA), aux
// (tone LUT | chroma scales | sRGB LUT | curve LUTs | mask terms | a LUT profile's table), out (packed RGBA8; with HDR_OUT, the
// HDR picture follows: RGBA half floats, two words a pixel). PEAK above 1 is an HDR render
// (`OutputDepth::F32Hdr`): values up to PEAK survive instead of clipping at SDR white.

// `lightcraft_pipeline::finish::PAINT_LEVEL`: where a painted corner settles, as a fraction of white.
const PAINT_LEVEL: f32 = 0.08;

// `proraw::tone_eval`: the tone table at `aux` offset `o` (linear below its first entry).
fn tone_at(o: u32, y: f32) -> f32 {
    if (y <= 0.0) {
        return 0.0;
    }
    let ev = log2(y / GREY);
    let f = clamp((ev - TONE_MIN_EV) / (TONE_MAX_EV - TONE_MIN_EV), 0.0, 1.0) * f32(TONE_N - 1u);
    let i = min(u32(f), TONE_N - 2u);
    let t = f - f32(i);
    let v = aux[o + i] + (aux[o + i + 1u] - aux[o + i]) * t;
    if (ev < TONE_MIN_EV) {
        return v * (y / (GREY * TONE_MIN_GAIN));
    }
    return v;
}

fn tone_apply(y: f32) -> f32 {
    return tone_at(0u, y);
}

// The chroma scales follow the tone LUT in `aux`, one per tone entry (`ToneMap::chroma_at`).
fn chroma_at(y: f32) -> f32 {
    var ev = TONE_MIN_EV;
    if (y > 0.0) {
        ev = log2(y / GREY);
    }
    let f = clamp((ev - TONE_MIN_EV) / (TONE_MAX_EV - TONE_MIN_EV), 0.0, 1.0) * f32(TONE_N - 1u);
    let i = min(u32(f), TONE_N - 2u);
    let t = f - f32(i);
    let a = aux[TONE_N + i];
    let b = aux[TONE_N + i + 1u];
    if (a == b) {
        return a;
    }
    return a + (b - a) * t;
}

// The camera look's own chroma scale at display luminance `o` (`ToneMap::chroma_scale`), without an edit's.
fn chroma_scale(o: f32) -> f32 {
    let f = clamp(o, 0.0, 1.0) * f32(CHROMA_N - 1u);
    let i = min(u32(f), CHROMA_N - 2u);
    let a = pf(F_CHROMA_KNOTS + i);
    let b = pf(F_CHROMA_KNOTS + i + 1u);
    if (a == b) {
        return a;
    }
    return a + (b - a) * (f - f32(i));
}

// `finish::chroma_envelope`: bounds from each node, and from where q' = rise on a rising interval.
fn chroma_envelope(fit: f32, x: f32, p: f32, rise: f32, fall: f32) -> f32 {
    var q = fit;
    var prev = 0.0;
    for (var j = 0u; j < CHROMA_N; j++) {
        let t = f32(j);
        let k = pf(F_CHROMA_KNOTS + j);
        if (x > t) {
            q = min(q, max(t * k + (x - t) * rise, x * k));
        } else if (t < p) {
            q = min(q, max(t * k + (t - x) * fall, (p - x) * (t * k) / (p - t)));
        }
        let delta = k - prev;
        if (j > 0u && delta > 0.0 && x > t - 1.0) {
            let u = (k + t * delta - rise) / (2.0 * delta);
            if (u > 0.0 && u < 1.0 && x >= t - u) {
                q = min(q, (t - u) * (k - u * delta) + (x - (t - u)) * rise);
            }
        }
        prev = k;
    }
    return q;
}

// `finish::monotone_chroma`: the camera chroma bounded along the colour ray.
fn monotone_chroma(ray: vec3<f32>, o: f32, peak: f32) -> vec3<f32> {
    let s = mul3(mat_at(F_CHROMA_REF_M), ray);
    let rise = 1.0 / max(-min(s.x, min(s.y, s.z)), 1e-9);
    let fall = 1.0 / max(max(s.x, max(s.y, s.z)), 1e-9);
    let n = f32(CHROMA_N - 1u);
    let x = o * n;
    // Preserve small endpoint scales, including the constant HDR extension.
    let i = min(u32(min(x, n)), CHROMA_N - 2u);
    let f = min(x, n) - f32(i);
    var q = x * ((1.0 - f) * pf(F_CHROMA_KNOTS + i) + f * pf(F_CHROMA_KNOTS + i + 1u));
    if (rise < pf(F_CHROMA_NEED) || fall < pf(F_CHROMA_NEED + 1u)) {
        q = chroma_envelope(q, x, peak * n, rise, fall);
    }
    q = min(q, max(peak - o, 0.0) * n / max(max(ray.x, max(ray.y, ray.z)), 1e-9));
    return vec3<f32>(o) + ray * (q / n);
}

fn encode_srgb(v: f32) -> f32 {
    let o = pu(F_SRGB_OFF);
    let f = clamp(v, 0.0, 1.0) * f32(SRGB_N);
    let i = min(u32(f), SRGB_N - 1u);
    let t = f - f32(i);
    return aux[o + i] + (aux[o + i + 1u] - aux[o + i]) * t;
}

fn curve(ch: u32, x: f32) -> f32 {
    let o = pu(F_CURVE_OFF) + ch * CURVE_N;
    let f = clamp(x, 0.0, 1.0) * f32(CURVE_N - 1u);
    let i = min(u32(f), CURVE_N - 2u);
    let t = f - f32(i);
    return aux[o + i] + (aux[o + i + 1u] - aux[o + i]) * t;
}

// A LUT profile's table in `aux` (`lut::Lut3d::apply`: trilinear, red changing fastest).
fn lut_at(o: u32, n: u32, r: u32, g: u32, b: u32) -> vec3<f32> {
    let i = o + (r + n * (g + n * b)) * 3u;
    return vec3<f32>(aux[i], aux[i + 1u], aux[i + 2u]);
}

fn lut_apply(c: vec3<f32>) -> vec3<f32> {
    let n = pu(F_LUT_N);
    let o = pu(F_LUT_OFF);
    let s = f32(n - 1u);
    let mn = vec3<f32>(pf(F_LUT_MIN), pf(F_LUT_MIN + 1u), pf(F_LUT_MIN + 2u));
    let inv = vec3<f32>(pf(F_LUT_INV), pf(F_LUT_INV + 1u), pf(F_LUT_INV + 2u));
    let x = clamp((c - mn) * inv, vec3<f32>(0.0), vec3<f32>(1.0)) * s;
    let fl = min(floor(x), vec3<f32>(s - 1.0));
    let f = x - fl;
    let i = vec3<u32>(fl);
    let c00 = mix(lut_at(o, n, i.x, i.y, i.z), lut_at(o, n, i.x + 1u, i.y, i.z), f.x);
    let c10 = mix(lut_at(o, n, i.x, i.y + 1u, i.z), lut_at(o, n, i.x + 1u, i.y + 1u, i.z), f.x);
    let c01 = mix(lut_at(o, n, i.x, i.y, i.z + 1u), lut_at(o, n, i.x + 1u, i.y, i.z + 1u), f.x);
    let c11 = mix(lut_at(o, n, i.x, i.y + 1u, i.z + 1u), lut_at(o, n, i.x + 1u, i.y + 1u, i.z + 1u), f.x);
    return mix(mix(c00, c10, f.y), mix(c01, c11, f.y), f.z);
}

// The sRGB curve, decoded (`lightcraft_color::transfer::srgb_to_linear`; below the knee it is the signed line).
fn srgb_decode(v: f32) -> f32 {
    if (v <= 0.04045) {
        return v / 12.92;
    }
    return pow((v + 0.055) / 1.055, 2.4);
}

// `finish::look_pixel` for an output with sRGB's primaries: the table's colour (`lut`), blended by the amount, then
// Fade (`fade`).
fn look_through(e0: vec3<f32>, lut: bool, fade: bool, hdr: bool) -> vec3<f32> {
    var e = e0;
    if (lut) {
        let c = clamp(e, vec3<f32>(0.0), vec3<f32>(1.0));
        let m = lut_apply(c);
        let k = pf(F_LUT_AMT);
        if (hdr) {
            e = e + (m - c) * k;
        } else {
            e = e + (m - e) * k;
        }
    }
    if (fade) {
        // `finish::fade_apply`: all of the lift at black, none from the middle up, never below black
        let lift = vec3<f32>(pf(F_FADE), pf(F_FADE + 1u), pf(F_FADE + 2u));
        let t = clamp(1.0 - 2.0 * e, vec3<f32>(0.0), vec3<f32>(1.0));
        e = max(e + lift * (t * t), min(e, vec3<f32>(0.0)));
    }
    return e;
}

fn look_pixel(e: vec3<f32>, lut: bool, fade: bool, hdr: bool) -> vec3<f32> {
    if (pu(F_LUT_SPACE) == 0u) {
        return look_through(e, lut, fade, hdr);
    }
    // the output's primaries aren't sRGB's: look up in sRGB's and come back
    let to_s = array<vec3<f32>, 3>(
        vec3<f32>(pf(F_LUT_TO_S), pf(F_LUT_TO_S + 1u), pf(F_LUT_TO_S + 2u)),
        vec3<f32>(pf(F_LUT_TO_S + 3u), pf(F_LUT_TO_S + 4u), pf(F_LUT_TO_S + 5u)),
        vec3<f32>(pf(F_LUT_TO_S + 6u), pf(F_LUT_TO_S + 7u), pf(F_LUT_TO_S + 8u)),
    );
    let from_s = array<vec3<f32>, 3>(
        vec3<f32>(pf(F_LUT_FROM_S), pf(F_LUT_FROM_S + 1u), pf(F_LUT_FROM_S + 2u)),
        vec3<f32>(pf(F_LUT_FROM_S + 3u), pf(F_LUT_FROM_S + 4u), pf(F_LUT_FROM_S + 5u)),
        vec3<f32>(pf(F_LUT_FROM_S + 6u), pf(F_LUT_FROM_S + 7u), pf(F_LUT_FROM_S + 8u)),
    );
    let lin = vec3<f32>(srgb_decode(e.x), srgb_decode(e.y), srgb_decode(e.z));
    let t = mul3(to_s, lin);
    var s = vec3<f32>(srgb_exact(t.x), srgb_exact(t.y), srgb_exact(t.z));
    s = look_through(s, lut, fade, hdr);
    let b = mul3(from_s, vec3<f32>(srgb_decode(s.x), srgb_decode(s.y), srgb_decode(s.z)));
    return vec3<f32>(srgb_exact(b.x), srgb_exact(b.y), srgb_exact(b.z));
}

// `FrameRange::highlights` (process V19): Highlights scaled by the frame's tonal range HS_RANGE_LO..HS_RANGE_HI.
fn hs_range_highlights(hh: f32, base: f32) -> f32 {
    if (hh == 0.0) {
        return 0.0;
    }
    let span = clamp(pf(F_HS_RANGE_HI) - pf(F_HS_RANGE_LO), 0.1, HS_H_SPAN_MAX);
    let amp = max(HS_H_AMP * pow(span / HS_H_SPAN, HS_H_POW), HS_H_AMP_MIN);
    let low = -1.0 - HS_H_REACH * max(span - HS_H_SPAN, 0.0);
    return hh * amp * sstep(low, 2.8, base);
}

// `default_tone::rgb_tone`: the base tone on the largest and smallest linear ProPhoto channel, the middle
// channel keeping its place between them (process V19 with the fitted default curve).
fn rgb_tone(c: vec3<f32>) -> vec3<f32> {
    let p = max(mul3(PRO_FROM_2020, c), vec3<f32>(0.0));
    let a = max(p.x, max(p.y, p.z));
    let b = min(p.x, min(p.y, p.z));
    let fa = tone_apply(a);
    let fb = tone_apply(b);
    var o = vec3<f32>(fa);
    if (a > b) {
        o = vec3<f32>(fb) + vec3<f32>(fa - fb) * (p - vec3<f32>(b)) / (a - b);
    }
    return mul3(PRO_TO_2020, o);
}

// `mixer_stage::level`: the lower and upper of three keys around `x` and the upper's weight, clamped.
struct CLevel {
    a: u32,
    b: u32,
    f: f32,
}

fn mstage_level(k: vec3<f32>, x: f32) -> CLevel {
    if (x <= k.x) {
        return CLevel(0u, 0u, 0.0);
    }
    if (x <= k.y) {
        return CLevel(0u, 1u, (x - k.x) / (k.y - k.x));
    }
    if (x <= k.z) {
        return CLevel(1u, 2u, (x - k.y) / (k.z - k.y));
    }
    return CLevel(2u, 2u, 0.0);
}

// `MixerStage::look`, with the level keys at `keys` (9 chroma by lightness level, then 3 lightness) and the table
// after them: (hue shift, chroma factor, lightness change).
fn mstage_look(keys: u32, l: f32, c: f32, h: f32) -> vec3<f32> {
    let t = keys + 12u;
    let hd = ((h * 57.29577951308232) % 360.0 + 360.0) % 360.0 / 5.0;
    let i0 = u32(hd) % 72u;
    let i1 = (i0 + 1u) % 72u;
    let fh = hd - floor(hd);
    let lb = mstage_level(vec3<f32>(aux[keys + 9u], aux[keys + 10u], aux[keys + 11u]), l);
    var r = array<vec3<f32>, 2>(vec3<f32>(0.0), vec3<f32>(0.0));
    for (var j = 0u; j < 2u; j++) {
        let m = select(lb.a, lb.b, j == 1u);
        let ck = vec3<f32>(aux[keys + 3u * m], aux[keys + 3u * m + 1u], aux[keys + 3u * m + 2u]);
        let cb = mstage_level(ck, c);
        var v = vec3<f32>(0.0);
        for (var o = 0u; o < 3u; o++) {
            let r0 = t + ((m * 3u + cb.a) * 3u + o) * 72u;
            let r1 = t + ((m * 3u + cb.b) * 3u + o) * 72u;
            let a = aux[r0 + i0] * (1.0 - fh) + aux[r0 + i1] * fh;
            let b = aux[r1 + i0] * (1.0 - fh) + aux[r1 + i1] * fh;
            v[o] = a * (1.0 - cb.f) + b * cb.f;
        }
        if (c < ck.x) {
            v.z *= max(c / ck.x, 0.0);
        }
        r[j] = v;
    }
    return r[0] * (1.0 - lb.f) + r[1] * lb.f;
}

// `MixerStage::apply`: the colour mixer, through OkLCh.
fn mixer_stage(d: vec3<f32>) -> vec3<f32> {
    let lab = oklab(d);
    let l = lab.x;
    let c = sqrt(lab.y * lab.y + lab.z * lab.z);
    // atan2(0, 0) is undefined in WGSL; the CPU's gives 0
    let h = select(atan2(lab.z, lab.y), 0.0, c == 0.0);
    let r = mstage_look(pu(F_MSTAGE_OFF), l, c, h);
    let h2 = h + r.x;
    let c2 = c * r.y;
    return oklab_inv(vec3<f32>(max(l + r.z, 0.0), c2 * cos(h2), c2 * sin(h2)));
}

// A table of process V19's curve stage (`Lut1::eval`) at offset `o` in `aux`.
fn stage_lut(o: u32, x: f32) -> f32 {
    let f = clamp(x, 0.0, 1.0) * f32(CURVE_N - 1u);
    let i = min(u32(f), CURVE_N - 2u);
    let t = f - f32(i);
    return aux[o + i] + (aux[o + i + 1u] - aux[o + i]) * t;
}

// `curve_stage::hue_preserving`: the table at `o` on the largest and smallest channel of `e`, the middle one keeping
// its place between them in linear light (`pc`). Linear, in [0, 1].
fn stage_hue_preserving(o: u32, e: vec3<f32>, pc: vec3<f32>, hi: u32, lo: u32) -> vec3<f32> {
    let la = srgb_decode(stage_lut(o, e[hi]));
    let lb = srgb_decode(stage_lut(o, e[lo]));
    let pa = pc[hi];
    let pb = pc[lo];
    var out = vec3<f32>(0.0);
    for (var k = 0u; k < 3u; k++) {
        var t = 1.0;
        if (pa > pb) {
            t = (pc[k] - pb) / (pa - pb);
        }
        out[k] = clamp(lb + (la - lb) * t, 0.0, 1.0);
    }
    return out;
}

// `CurveStage::apply`: the base table on the largest and smallest channel of sRGB-encoded linear ProPhoto, the
// middle one keeping its place between them in linear light, then the red, green and blue curves per channel. Above white
// and below black each channel keeps slope 1.
fn curve_stage(d: vec3<f32>) -> vec3<f32> {
    let p = mul3(PRO_FROM_2020, d);
    var pc = clamp(p, vec3<f32>(0.0), vec3<f32>(1.0));
    var e = vec3<f32>(srgb_exact(pc.x), srgb_exact(pc.y), srgb_exact(pc.z));
    var hi = 0u;
    var lo = 0u;
    for (var k = 1u; k < 3u; k++) {
        if (e[k] > e[hi]) {
            hi = k;
        }
        if (e[k] < e[lo]) {
            lo = k;
        }
    }
    let off = pu(F_STAGE_OFF);
    let base = stage_hue_preserving(off + 3u * CURVE_N, e, pc, hi, lo);
    var curved = vec3<f32>(0.0);
    for (var k = 0u; k < 3u; k++) {
        curved[k] = stage_lut(off + k * CURVE_N, srgb_exact(base[k]));
    }
    var q = vec3<f32>(0.0);
    for (var k = 0u; k < 3u; k++) {
        q[k] = srgb_decode(clamp(curved[k], 0.0, 1.0));
    }
    let rs = pf(F_STAGE_REFINE);
    if (rs < 1.0) {
        // the saturation back towards the input's after Whites, at the curves' luminance
        var reference = e;
        if (pu(F_STAGE_WHITES) != 0u) {
            let w = stage_hue_preserving(off + 4u * CURVE_N, e, pc, hi, lo);
            reference = vec3<f32>(srgb_exact(w.x), srgb_exact(w.y), srgb_exact(w.z));
        }
        let rr = refine_saturation(reference, curved, rs);
        var r = vec3<f32>(0.0);
        for (var k = 0u; k < 3u; k++) {
            r[k] = srgb_decode(clamp(rr[k], 0.0, 1.0));
        }
        let yq = dot(q, PRO_Y);
        let yr = dot(r, PRO_Y);
        q = r;
        if (yr > 1e-6) {
            q = r * (yq / yr);
        }
    }
    for (var k = 0u; k < 3u; k++) {
        q[k] += max(p[k] - 1.0, 0.0) + min(p[k], 0.0);
    }
    return mul3(PRO_TO_2020, q);
}

// `proraw::tone_rgb`: the table at `o` on linear ProPhoto `p`, hue-preserving (the largest and
// smallest channel go through it, the middle one keeps its relative position between them).
fn tone_rgb_at(o: u32, p: vec3<f32>) -> vec3<f32> {
    let hi = max(p.x, max(p.y, p.z));
    let lo = min(p.x, min(p.y, p.z));
    let th = tone_at(o, hi);
    let tl = tone_at(o, lo);
    var q = vec3<f32>(th);
    if (hi - lo > 1e-9) {
        q = tl + (th - tl) * (p - lo) / (hi - lo);
    }
    return q;
}

// `proraw::tone_wb`: Whites / Blacks, hue-preserving moved towards a luminance gain by `ratio`.
fn tone_wb_at(o: u32, ratio: f32, p: vec3<f32>) -> vec3<f32> {
    let curve = tone_rgb_at(o, p);
    if (ratio == 0.0) {
        return curve;
    }
    let y = dot(p, PRO_Y);
    var k = 0.0;
    if (y > 1e-9) {
        k = tone_at(o, y) / y;
    }
    return curve + ratio * (p * k - curve);
}

// `proraw::lr_knot` on the table at field offset `off`.
fn lr_knot(off: u32, l: f32) -> f32 {
    let f = clamp((l - LR_K0) / LR_KSTEP, 0.0, f32(LR_KN - 1u));
    let i = min(u32(f), LR_KN - 2u);
    let t = f - f32(i);
    return pf(off + i) + (pf(off + i + 1u) - pf(off + i)) * t;
}

// `proraw::LrHs::gain`: log2 gain of a pixel at display log luminance `l` in a neighbourhood at `ctx`.
fn lr_hs_gain(l: f32, ctx: f32) -> f32 {
    var o = l;
    let kh = pf(F_LR_HL);
    if (kh != 0.0) {
        o += kh * lr_knot(F_LR_HL_TAB, l + pf(F_LR_HL_ALPHA) * (ctx - l));
    }
    let ks = pf(F_LR_SH);
    if (ks != 0.0) {
        o += ks * lr_knot(F_LR_SH_TAB, l + pf(F_LR_SH_ALPHA) * (ctx - l));
    }
    return min(o, max(l, 0.0)) - l;
}

// `ProRawMap::apply_rgb_hs`: in linear ProPhoto RGB, hue-preserving; Lightroom's stages when Whites /
// Blacks are set, with Highlights / Shadows between the base operator and them (`F_TONE_HS_IN`) for
// a neighbourhood at display log luminance `ctx`.
fn proraw_rgb(c: vec3<f32>, ctx: f32) -> vec3<f32> {
    let p = mul3(PRO_FROM_2020, c);
    var q = vec3<f32>(0.0);
    if (pu(F_TONE_STAGED) != 0u) {
        q = tone_rgb_at(pu(F_TONE_PRE_OFF), p);
        if (pu(F_TONE_HS_IN) != 0u) {
            let shown = tone_rgb_at(pu(F_TONE_PROF_OFF), q);
            let yd = dot(shown, PRO_Y);
            if (yd > 1e-9) {
                let k = lr_hs_gain(log2(max(yd, 1e-6)), ctx);
                if (k != 0.0) {
                    let at = tone_at(pu(F_TONE_PROFINV_OFF), yd);
                    if (at > 1e-12) {
                        q = q * (tone_at(pu(F_TONE_PROFINV_OFF), yd * exp2(k)) / at);
                    }
                }
            }
        }
        if (pu(F_TONE_WH) != 0u) {
            q = tone_wb_at(pu(F_TONE_WH_OFF), pf(F_TONE_KW), q);
        }
        if (pu(F_TONE_BK) != 0u) {
            q = tone_wb_at(pu(F_TONE_BK_OFF), pf(F_TONE_KB), q);
        }
        q = tone_rgb_at(pu(F_TONE_POST_OFF), q);
    } else {
        q = tone_rgb_at(0u, p);
    }
    return mul3(PRO_TO_2020, q);
}

// `ProRawMap::apply_hdr`: an HDR render's highlights lifted past white by the luminance ratio, the
// colour pulled towards its luminance where a channel would pass the peak.
fn proraw_hdr(c: vec3<f32>, d0: vec3<f32>) -> vec3<f32> {
    let peak = pf(F_PEAK);
    let up = tone_at(pu(F_TONE_HDR_OFF), lum2020(c));
    if (up <= 0.0) {
        return d0;
    }
    let o = lum2020(d0);
    let lifted = min(o + up, peak);
    var d = vec3<f32>(lifted);
    if (o > 1e-9) {
        d = d0 * lifted / o;
    }
    let mx = max(d.x, max(d.y, d.z));
    if (mx > peak) {
        let t = clamp((mx - peak) / max(mx - lifted, 1e-6), 0.0, 1.0);
        d = d + (lifted - d) * t;
    }
    return d;
}

// `finish::proraw_tone`: Apple ProRAW's tone in Lightroom's chain on scene-linear `c`, with its
// Highlights / Shadows read at the neighbourhood `base` (log2 over grey after exposure).
fn proraw_tone(c: vec3<f32>, base: f32) -> vec3<f32> {
    var d = vec3<f32>(0.0);
    if (pu(F_LR_HS) == 0u) {
        d = proraw_rgb(c, 0.0);
    } else {
        var cx = 0.0;
        if (pu(F_TONE_HS_IN) != 0u) {
            cx = tone_at(pu(F_TONE_CTX_OFF), GREY * exp2(base));
        } else {
            cx = tone_apply(GREY * exp2(base));
        }
        let ctx = log2(max(cx, 1e-6));
        d = proraw_rgb(c, ctx);
        if (pu(F_TONE_HS_IN) == 0u) {
            let k = lr_hs_gain(log2(max(lum2020(d), 1e-6)), ctx);
            if (k != 0.0) {
                d = d * exp2(k);
            }
        }
        if (pu(F_TONE_CON) != 0u) {
            d = mul3(PRO_TO_2020, tone_rgb_at(pu(F_TONE_CON_OFF), mul3(PRO_FROM_2020, d)));
        }
    }
    if (pu(F_TONE_HDR) != 0u) {
        d = proraw_hdr(c, d);
    }
    return d;
}

fn band_weights(h: f32) -> array<f32, 8> {
    var w: array<f32, 8>;
    for (var i = 0u; i < 8u; i++) {
        let a = pf(F_BANDH + i);
        let b = pf(F_BANDH + (i + 1u) % 8u);
        let span = rem_euclid(wrap_angle(b - a), TAU);
        let d = rem_euclid(wrap_angle(h - a), TAU);
        if (d <= span) {
            let t = d / span;
            let s = 0.5 - 0.5 * cos(t * PI);
            w[i] += 1.0 - s;
            w[(i + 1u) % 8u] += s;
            break;
        }
    }
    return w;
}

// `lightcraft_color::perceptual::hsv_to_rgb` (hue in degrees).
fn hsv_to_rgb_(h: f32, s: f32, v: f32) -> vec3<f32> {
    let c = v * s;
    let hp = rem_euclid(h, 360.0) / 60.0;
    let x = c * (1.0 - abs(hp % 2.0 - 1.0));
    var rgb: vec3<f32>;
    switch u32(hp) {
        case 0u: { rgb = vec3<f32>(c, x, 0.0); }
        case 1u: { rgb = vec3<f32>(x, c, 0.0); }
        case 2u: { rgb = vec3<f32>(0.0, c, x); }
        case 3u: { rgb = vec3<f32>(0.0, x, c); }
        case 4u: { rgb = vec3<f32>(x, 0.0, c); }
        default: { rgb = vec3<f32>(c, 0.0, x); }
    }
    return rgb + vec3<f32>(v - c);
}

// `colorops::mix_hsv`: the colour mixer's Saturation / Hue / Luminance as HSV operations on the
// gamma-encoded colour.
fn mix_hsv(rgb: vec3<f32>, dh: f32, ds: f32, dl: f32, dp: f32, keep: f32) -> vec3<f32> {
    let lin0 = max(rgb, vec3<f32>(0.0));
    var g = pow(lin0, vec3<f32>(1.0 / 2.2));
    if (ds != 0.0) {
        let vmax = max(g.x, max(g.y, g.z));
        let grey = vmax + (pow(max(lum2020(lin0), 0.0), 1.0 / 2.2) - vmax) * pf(F_MIX_SAT_GREY);
        g = max(vec3<f32>(grey) + (g - vec3<f32>(grey)) * (1.0 + ds), vec3<f32>(0.0));
    }
    var lin = pow(g, vec3<f32>(2.2));
    if (dh != 0.0) {
        let mx = max(g.x, max(g.y, g.z));
        let mn = min(g.x, min(g.y, g.z));
        let d = mx - mn;
        let s = select(0.0, d / mx, mx > 0.0);
        if (s > 1e-6) {
            var hh = 0.0;
            if (mx == g.x) {
                hh = rem_euclid((g.y - g.z) / d, 6.0);
            } else if (mx == g.y) {
                hh = (g.z - g.x) / d + 2.0;
            } else {
                hh = (g.x - g.y) / d + 4.0;
            }
            let y0 = lum2020(lin);
            var o = pow(max(hsv_to_rgb_(hh * 60.0 + degrees(dh), s, mx), vec3<f32>(0.0)), vec3<f32>(2.2));
            let ov = max(o.x, max(o.y, o.z));
            let den = ov - lum2020(o);
            if (keep > 0.0 && den > 1e-6) {
                let k = 1.0 + keep * (clamp((ov - y0) / den, 0.0, 3.0) - 1.0);
                o = max(vec3<f32>(ov) + (o - vec3<f32>(ov)) * k, vec3<f32>(0.0));
            }
            lin = o;
        }
    }
    let vmax = max(lin.x, max(lin.y, lin.z));
    if (dp != 0.0 && vmax > 1e-9) {
        lin = vmax * pow(lin / vmax, vec3<f32>(exp(-dp)));
    }
    return lin * pow(max(1.0 + dl, 0.0), 2.2);
}

// `PointK::apply` for Point Color sample `k` (OkLCh in, OkLCh out).
fn point_color(k: u32, lch: vec3<f32>) -> vec3<f32> {
    let o = F_PC + k * POINT_WORDS;
    let sl = pf(o);
    let sc = pf(o + 1u);
    let sh = pf(o + 2u);
    let var_k = pf(o + 6u);
    let wh_ = pf(o + 7u);
    let wc_ = pf(o + 8u);
    let wl_ = pf(o + 9u);
    var l = lch.x;
    var c = lch.y;
    var h = lch.z;
    var wh = 1.0;
    if (sc >= 0.02) {
        wh = (1.0 - sstep(POINT_INNER * wh_, wh_, abs(wrap_angle(h - sh)))) * sstep(0.005, 0.025, c);
    }
    if (wh <= 0.0) {
        return lch;
    }
    let wc = 1.0 - sstep(POINT_INNER * wc_, wc_, abs(c - sc));
    let wl = 1.0 - sstep(POINT_INNER * wl_, wl_, abs(l - sl));
    let w = wh * wc * wl;
    if (w <= 0.0) {
        return lch;
    }
    h += w * (var_k * wrap_angle(h - sh) + pf(o + 3u));
    c += w * var_k * (c - sc);
    c = max(c * (1.0 + w * pf(o + 4u)), 0.0);
    l += w * var_k * (l - sl);
    // Luminance scales the whole colour: lightness and chroma alike
    let lum = exp(w * pf(o + 5u));
    return vec3<f32>(l * lum, c * lum, h);
}

// `colorops::vibrance_scale`.
fn vibrance_scale(vib: f32, c: f32, h: f32) -> f32 {
    if (vib > 0.0) {
        let protect = VIBRANCE_PROTECT
            * (1.0 - sstep(0.5 * VIBRANCE_PROTECT_WIDTH, VIBRANCE_PROTECT_WIDTH, abs(wrap_angle(h - pf(F_SKIN)))));
        return 1.0 + vib * VIBRANCE_UP * clamp(1.0 - c / VIBRANCE_CHROMA, 0.0, 1.0) * (1.0 - protect);
    }
    return exp(vib * VIBRANCE_DOWN);
}

// `ColorOps::apply`.
fn color_ops(rgb: vec3<f32>, local_sat: f32, local_hue: f32) -> vec3<f32> {
    if (pu(F_OPS_IDENTITY) != 0u && local_sat == 0.0 && local_hue == 0.0) {
        return rgb;
    }
    let lab0 = oklab(rgb);
    var l = lab0.x;
    var c = sqrt(lab0.y * lab0.y + lab0.z * lab0.z);
    // a neutral (black or grey) pixel has no hue: atan2(0, 0) is undefined in WGSL (NaN on some
    // GPUs, which a later lightening such as the vignette then shows); the CPU's atan2 gives 0
    var h = select(atan2(lab0.z, lab0.y), 0.0, c == 0.0);
    if (pu(F_MIXER) != 0u) {
        let w = band_weights(h);
        var dh = 0.0;
        var ds = 0.0;
        var dl = 0.0;
        var dp = 0.0;
        var kn = 0.0;
        var kd = 0.0;
        for (var i = 0u; i < 8u; i++) {
            dh += w[i] * pf(F_MIX_HUE + i);
            ds += w[i] * pf(F_MIX_SAT + i);
            dl += w[i] * pf(F_MIX_LUM + i);
            dp += w[i] * pf(F_MIX_LSHAPE + i);
            let turn = abs(w[i] * pf(F_MIX_HUE + i));
            kn += turn * pf(F_MIX_KEEP + i);
            kd += turn;
        }
        let keep = select(0.0, kn / kd, kd > 0.0);
        let chroma_w = min(c / 0.12, 1.0);
        let m = oklab(mix_hsv(rgb, dh * chroma_w, ds, dl * chroma_w, dp * chroma_w, keep));
        l = m.x;
        c = sqrt(m.y * m.y + m.z * m.z);
        h = select(atan2(m.z, m.y), 0.0, c == 0.0);
    }
    for (var k = 0u; k < pu(F_NPC); k++) {
        let r = point_color(k, vec3<f32>(l, c, h));
        l = r.x;
        c = r.y;
        h = r.z;
    }
    let vib = pf(F_VIBRANCE);
    if (vib != 0.0) {
        c *= vibrance_scale(vib, c, h);
    }
    let sat = pf(F_SATURATION);
    if (sat != 0.0 || local_sat != 0.0) {
        c *= max(1.0 + sat + local_sat, 0.0);
    }
    // `colorops::deepen`
    let dens = pf(F_DENSITY);
    if (dens != 0.0) {
        let k = dens * min(c / DENSITY_CHROMA, 1.0);
        if (k >= 0.0) {
            l *= 1.0 - DENSITY_DEPTH * k;
        } else {
            l -= max(1.0 - l, 0.0) * DENSITY_DEPTH * k;
            c *= 1.0 + DENSITY_DEPTH * k;
        }
    }
    h += local_hue;
    if (pu(F_BW) != 0u) {
        let w = band_weights(h);
        var mix = 0.0;
        for (var i = 0u; i < 8u; i++) {
            mix += w[i] * pf(F_BW_MIX + i);
        }
        l = max(l + mix * min(c / 0.2, 1.0) * 0.25, 0.0);
        c = 0.0;
    }
    var lab = vec3<f32>(l, c * cos(h), c * sin(h));
    if (pu(F_GRADING) != 0u) {
        // `colorops::grading_weights` and `grading_fade` (F_BLENDING: the wide windows' share, F_BALANCE: the
        // exponent on lightness; a base of 0 is kept off `pow`)
        let gl = clamp(lab.x, 0.0, 1.0);
        let x = pow(max(gl, 1e-6), pf(F_BALANCE));
        let wide = pf(F_BLENDING);
        let ws = 1.0 - mix(sstep(GRADING_SN0, GRADING_SN1, x), sstep(GRADING_SW0, GRADING_SW1, x), wide);
        let wh = mix(sstep(GRADING_HN0, GRADING_HN1, x), sstep(GRADING_HW0, GRADING_HW1, x), wide);
        let wm = 1.0 - sstep(0.0, 1.0, abs(x - GRADING_MID) / GRADING_MID_WIDTH);
        var fade = 1.0;
        if (gl < GRADING_FADE_AT) {
            fade = 1.0 - pow(max((GRADING_FADE_AT - gl) / GRADING_FADE_AT, 1e-6), GRADING_FADE_DARK);
        } else {
            fade = 1.0 - pow(max((gl - GRADING_FADE_AT) / (1.0 - GRADING_FADE_AT), 1e-6), GRADING_FADE_BRIGHT);
        }
        let wts = array<f32, 4>(ws, wm, wh, 1.0);
        for (var k = 0u; k < 4u; k++) {
            let wt = wts[k];
            lab.y += pf(F_WHEELS + 3u * k) * wt * fade;
            lab.z += pf(F_WHEELS + 3u * k + 1u) * wt * fade;
            lab.x += pf(F_WHEELS + 3u * k + 2u) * wt;
        }
    }
    if (pu(F_MGRADE) != 0u) {
        lab = measured_grade(lab);
    }
    return oklab_inv(lab);
}

// `grading_stage` lightness grid (65 entries at `o`), clamped.
fn mgrade_grid(o: u32, l: f32) -> f32 {
    let p = clamp(l, 0.0, 1.0) * 64.0;
    let i = min(u32(p), 63u);
    return aux[o + i] + (aux[o + i + 1u] - aux[o + i]) * (p - f32(i));
}

// `GradingStage::apply`: each wheel's damped tint by its lightness profile, then the Luminance curve.
fn measured_grade(lab: vec3<f32>) -> vec3<f32> {
    let off = pu(F_MGRADE_OFF);
    let n = pu(F_MGRADE) - 1u;
    let c = sqrt(lab.y * lab.y + lab.z * lab.z);
    // atan2(0, 0) is undefined in WGSL; the CPU's gives 0
    let hue = select(atan2(lab.z, lab.y), 0.0, c == 0.0);
    var out = lab;
    for (var k = 0u; k < n; k++) {
        let w = off + 65u + k * 85u;
        let p = mgrade_grid(w + 20u, lab.x);
        if (p == 0.0) {
            continue;
        }
        let ta = aux[w];
        let tb = aux[w + 1u];
        let diff = abs(wrap_angle(hue - atan2(tb, ta)));
        // linear between the 30° bins' centres (15°, 45° … 165°)
        let pos = clamp(diff * 57.29577951308232 / 30.0 - 0.5, 0.0, 5.0);
        let j = min(u32(pos), 4u);
        let fa = pos - f32(j);
        let d0 = aux[w + 2u + j] * (1.0 - fa) + aux[w + 3u + j] * fa;
        let d1 = aux[w + 8u + j] * (1.0 - fa) + aux[w + 9u + j] * fa;
        let d2 = aux[w + 14u + j] * (1.0 - fa) + aux[w + 15u + j] * fa;
        // the damping's chroma levels (`grading_stage::CHROMA`)
        var damp = 1.0;
        if (c <= 0.04) {
            damp = 1.0 + (d0 - 1.0) * c / 0.04;
        } else if (c <= 0.08) {
            let f = (c - 0.04) / 0.04;
            damp = d0 * (1.0 - f) + d1 * f;
        } else if (c <= 0.12) {
            let f = (c - 0.08) / 0.04;
            damp = d1 * (1.0 - f) + d2 * f;
        } else {
            damp = d2;
        }
        out.y += p * ta * damp;
        out.z += p * tb * damp;
    }
    out.x = max(lab.x + mgrade_grid(off, lab.x), 0.0);
    return out;
}

// `colorops::calibrate`: the shadows tint (light taken away, following Exposure), then the primaries matrix.
fn calibrate(c0: vec3<f32>) -> vec3<f32> {
    var c = c0;
    let st = pf(F_SHADOW_TINT);
    if (st != 0.0) {
        var axis = vec3<f32>(SHADOW_TINT_MR, SHADOW_TINT_MG, SHADOW_TINT_MB);
        if (st > 0.0) {
            axis = vec3<f32>(SHADOW_TINT_PR, SHADOW_TINT_PG, SHADOW_TINT_PB);
        }
        c = max(c - axis * (abs(st) * pf(F_GAIN)), vec3<f32>(0.0));
    }
    if (pu(F_CALIB) != 0u) {
        let m = array<vec3<f32>, 3>(
            vec3<f32>(pf(F_CALIB_M), pf(F_CALIB_M + 1u), pf(F_CALIB_M + 2u)),
            vec3<f32>(pf(F_CALIB_M + 3u), pf(F_CALIB_M + 4u), pf(F_CALIB_M + 5u)),
            vec3<f32>(pf(F_CALIB_M + 6u), pf(F_CALIB_M + 7u), pf(F_CALIB_M + 8u)),
        );
        c = max(mul3(m, c), vec3<f32>(0.0));
    }
    return c;
}

// `finish::refine_saturation`.
fn refine_saturation(before: vec3<f32>, after: vec3<f32>, refine: f32) -> vec3<f32> {
    return refine_saturation_in(before, after, refine, vec3<f32>(0.2126, 0.7152, 0.0722));
}

// `finish::refine_saturation_in`: pivoting on the luminance weights `lw`.
fn refine_saturation_in(before: vec3<f32>, after: vec3<f32>, refine: f32, lw: vec3<f32>) -> vec3<f32> {
    let y0 = dot(before, lw);
    let y1 = dot(after, lw);
    let s0 = (max(before.x, max(before.y, before.z)) - min(before.x, min(before.y, before.z))) / max(y0, 1e-4);
    let s1 = (max(after.x, max(after.y, after.z)) - min(after.x, min(after.y, after.z))) / max(y1, 1e-4);
    if (s1 <= 1e-6 || s0 <= 1e-6) {
        return after;
    }
    let k = clamp(pow(s0 / s1, 1.0 - refine), 0.0, 4.0);
    return y1 + (after - y1) * k;
}

// Grain (`finish.rs`: grain_node, grain_weights, grain_field, grain_noise, grain_strength).
fn ghash(i: i32, j: i32, seed: u32) -> f32 {
    var v = (bitcast<u32>(i) * GRAIN_H0) ^ (bitcast<u32>(j) * GRAIN_H1) ^ (seed * GRAIN_H2);
    v ^= v >> 16u;
    v = v * GRAIN_H3;
    v ^= v >> 13u;
    v = v * 0x85ebca6bu;
    v ^= v >> 16u;
    return ((f32(v & 0xffffu) + f32(v >> 16u)) * (1.0 / 32768.0) - 2.0) * 1.2247449;
}

fn grain_near(x: f32) -> f32 {
    return 0.966667 + x * x * (1.4 * x - 2.35);
}

fn grain_far(x: f32) -> f32 {
    return 1.933333 + x * (-3.8 + x * (2.35 - 0.466667 * x));
}

fn grain_weights(t: f32) -> vec4<f32> {
    return vec4<f32>(grain_far(1.0 + t), grain_near(t), grain_near(1.0 - t), grain_far(2.0 - t));
}

fn grain_field(x: f32, y: f32, seed: u32) -> f32 {
    let x0 = floor(x);
    let y0 = floor(y);
    let wx = grain_weights(x - x0);
    let wy = grain_weights(y - y0);
    let i = i32(x0);
    let j = i32(y0);
    var sum = 0.0;
    for (var dj = 0; dj < 4; dj++) {
        for (var di = 0; di < 4; di++) {
            sum += wx[di] * wy[dj] * ghash(i + di - 1, j + dj - 1, seed);
        }
    }
    let norm = dot(wx, wx) * dot(wy, wy);
    return sum / max(sqrt(norm), 1e-6);
}

fn grain_noise(x: f32, y: f32, coarse: f32, seed: u32) -> f32 {
    let g = grain_field(x, y, seed);
    if (coarse > 0.0) {
        return g * sqrt(max(1.0 - coarse * coarse, 0.0)) + grain_field(x / 3.0, y / 3.0, seed ^ 0x55u) * coarse;
    }
    return g;
}

fn grain_strength(v: f32) -> f32 {
    let c = clamp(v, 0.0, 1.0);
    return 0.0575 + 0.106 * c * (1.0 - c);
}

fn noise_strength(v: f32) -> f32 {
    return 0.10 - 0.06 * clamp(v, 0.0, 1.0);
}

// Crystal grain (process V8 on, the film styles): `lightcraft_pipeline::crystal` (keep in step with
// it). The tori's summed-area tables follow the other tables in `aux` (offsets F_GRAIN_SAT).
fn cg_bilinear(o: u32, t: u32, x: f32, y: f32) -> f32 {
    let s = t + 1u;
    let i = min(u32(max(x, 0.0)), t - 1u);
    let j = min(u32(max(y, 0.0)), t - 1u);
    let fx = x - f32(i);
    let fy = y - f32(j);
    let b = o + j * s + i;
    let a = aux[b] + (aux[b + 1u] - aux[b]) * fx;
    let c = aux[b + s] + (aux[b + s + 1u] - aux[b + s]) * fx;
    return a + (c - a) * fy;
}

fn cg_integral(o: u32, t: u32, x: f32, y: f32) -> f32 {
    let tf = f32(t);
    let wx = x >= tf;
    let wy = y >= tf;
    let rx = select(x, x - tf, wx);
    let ry = select(y, y - tf, wy);
    var v = cg_bilinear(o, t, rx, ry);
    if (wx) {
        v += cg_bilinear(o, t, tf, ry);
    }
    if (wy) {
        v += cg_bilinear(o, t, rx, tf);
    }
    if (wx && wy) {
        v += cg_bilinear(o, t, tf, tf);
    }
    return v;
}

fn cg_box(o: u32, t: u32, x0_: f32, y0_: f32, w: f32) -> f32 {
    let tf = f32(t);
    let x0 = x0_ - floor(x0_ / tf) * tf;
    let y0 = y0_ - floor(y0_ / tf) * tf;
    return cg_integral(o, t, x0 + w, y0 + w) - cg_integral(o, t, x0, y0 + w) - cg_integral(o, t, x0 + w, y0) + cg_integral(o, t, x0, y0);
}

fn cg_mix(x_: u32) -> u32 {
    var x = x_ ^ (x_ >> 16u);
    x = x * 0x7feb352du;
    x = x ^ (x >> 15u);
    x = x * 0x846ca68bu;
    return x ^ (x >> 16u);
}

fn cg_hash(a: u32, b: u32, c: u32, d: u32) -> u32 {
    return cg_mix(cg_mix(cg_mix(cg_mix(a ^ 0x9e3779b9u) ^ b) ^ (c * 0x85ebca6bu)) ^ (d * 0xc2b2ae35u));
}

// A patch's weight at `d` tile pixels inside its side (`crystal::patch_weight`).
fn cg_weight(d: f32) -> f32 {
    let t = clamp(0.5 + d / CRYSTAL_FADE, 0.0, 1.0);
    return select(t / sqrt(t * t + (1.0 - t) * (1.0 - t)), 1.0, t >= 1.0);
}

// The grain of torus `which` (its table at `o`) over the square of side `w` centred on (x, y): the patches
// there, each from its own place of the torus and mirrored or not (`crystal::CrystalTile::field`).
fn cg_field(which: u32, o: u32, t: u32, side: f32, x: f32, y: f32, w: f32) -> f32 {
    let c = floor(vec2<f32>(x, y) / side);
    let f = vec2<f32>(x, y) - c * side;
    let low = f < vec2<f32>(0.5 * side);
    let d = select(side - f, f, low);
    let next = select(vec2<i32>(1), vec2<i32>(-1), low);
    var sum = 0.0;
    for (var b = 0; b < 2; b++) {
        let wy = cg_weight(select(-d.y, d.y, b == 0));
        for (var a = 0; a < 2; a++) {
            let weight = wy * cg_weight(select(-d.x, d.x, a == 0));
            if (weight > 0.0) {
                let i = vec2<i32>(c) + vec2<i32>(a, b) * next;
                let h = cg_hash(pu(F_GRAIN_PLACE), which, u32(i.x), u32(i.y));
                let at = vec2<f32>(f32(((h & 0x7fffu) * t) >> 15u), f32((((h >> 15u) & 0x7fffu) * t) >> 15u));
                let dir = vec2<f32>(select(-1.0, 1.0, (h & 0x40000000u) == 0u), select(-1.0, 1.0, (h & 0x80000000u) == 0u));
                let p = at + dir * (vec2<f32>(x, y) - vec2<f32>(i) * side) - 0.5 * w;
                sum += weight * cg_box(o, t, p.x, p.y, w);
            }
        }
    }
    return sum;
}

fn cg_lift(v: f32) -> f32 {
    let c = clamp(v, 0.0, 1.0);
    return select((c + 0.055) / 2.4, c, c <= 0.04045);
}

fn cg_srgb_to_linear(v: f32) -> f32 {
    return select(pow((v + 0.055) / 1.055, 2.4), v / 12.92, v <= 0.04045);
}

fn crystal_grain(e: vec3<f32>, gx: f32, gy: f32) -> vec3<f32> {
    let w = pf(F_GRAIN_FOOT);
    let x = gx * CRYSTAL_TPL;
    let y = gy * CRYSTAL_TPL;
    let g = (cg_field(0u, pu(F_GRAIN_SAT), CRYSTAL_T0, CRYSTAL_P0, x, y, w) + cg_field(1u, pu(F_GRAIN_SAT + 1u), CRYSTAL_T1, CRYSTAL_P1, x, y, w)) / (w * w);
    let lum = clamp(0.2126 * e.x + 0.7152 * e.y + 0.0722 * e.z, 0.0, 1.0);
    let k = pf(F_GRAIN_K) * g * (1.0 - cg_srgb_to_linear(lum));
    return e + k * vec3<f32>(cg_lift(e.x), cg_lift(e.y), cg_lift(e.z));
}

// `finish.rs`: grain_apply (style 0 film, 1 digital, 2 colour).
fn grain_apply(e: vec3<f32>, x: f32, y: f32, amt: f32, coarse: f32, seed: u32, style: u32) -> vec3<f32> {
    if (style == 1u) {
        let g = 0.8 * grain_noise(x, y, coarse, seed);
        let own = vec3<f32>(grain_noise(x, y, coarse, seed ^ GRAIN_C0), grain_noise(x, y, coarse, seed ^ GRAIN_C1), grain_noise(x, y, coarse, seed ^ GRAIN_C2));
        return e + amt * (g + 0.6 * own) * vec3<f32>(noise_strength(e.x), noise_strength(e.y), noise_strength(e.z));
    }
    if (style == 2u) {
        let c = vec3<f32>(
            grain_noise(x / 2.0, y / 2.0, coarse, seed ^ GRAIN_C0),
            grain_noise(x / 2.0, y / 2.0, coarse, seed ^ GRAIN_C1),
            grain_noise(x / 2.0, y / 2.0, coarse, seed ^ GRAIN_C2),
        );
        let mean = (c.x + c.y + c.z) / 3.0;
        return e + amt * (c - mean) * 1.2247449 * vec3<f32>(noise_strength(e.x), noise_strength(e.y), noise_strength(e.z));
    }
    let g = amt * grain_noise(x, y, coarse, seed);
    return e + g * vec3<f32>(grain_strength(e.x), grain_strength(e.y), grain_strength(e.z));
}

// (`color_table::hdr_axis`) a colour table's bake past SDR white or below 0 has the SDR bake's grid from 0 (at
// `LUT_KNEE0`) to SDR white (at `LUT_KNEE`, `color_table::hdr_knees`) and ones sized to its reach below and above
// them, over `lo`-`hi`: where `c` lies on the even axis `lut_apply` samples.
fn lut_hdr_axis(c: vec3<f32>, lo: vec3<f32>, hi: vec3<f32>) -> vec3<f32> {
    let n = pu(F_LUT_N);
    let last = f32(max(n, 2u) - 1u);
    let k0 = f32(pu(F_LUT_KNEE0));
    let k1 = f32(pu(F_LUT_KNEE));
    var out = c;
    for (var k = 0u; k < 3u; k++) {
        var at = k0 + clamp(c[k], 0.0, 1.0) * (k1 - k0);
        if (c[k] < 0.0 && lo[k] < 0.0) {
            at = (max(c[k], lo[k]) - lo[k]) / -lo[k] * k0;
        } else if (c[k] > 1.0 && hi[k] > 1.0) {
            at = k1 + (min(c[k], hi[k]) - 1.0) / (hi[k] - 1.0) * (last - k1);
        }
        out[k] = lo[k] + at / last * (hi[k] - lo[k]);
    }
    return out;
}

// (`color_table::ClipSpace::hold`) an encoded output colour held to the space of a colour table that clips: to the
// table's linear RGB (`LUT_INTO`), clamped to its cube, and back (`LUT_BACK`), the sRGB curve odd-symmetric. A colour
// outside the table's space is clipped where the table clips it, never to the bake's domain channel by channel first.
fn lut_hold(c: vec3<f32>) -> vec3<f32> {
    var lin = c;
    for (var k = 0u; k < 3u; k++) {
        lin[k] = sign(c[k]) * srgb_decode(abs(c[k]));
    }
    let t = clamp(mul3(mat_at(F_LUT_INTO), lin), vec3<f32>(0.0), vec3<f32>(1.0));
    let o = mul3(mat_at(F_LUT_BACK), t);
    var out = o;
    for (var k = 0u; k < 3u; k++) {
        out[k] = sign(o[k]) * srgb_exact(abs(o[k]));
    }
    return out;
}

// 0 for a NaN or an infinity (by its bits: NaN comparisons may be optimized away).
fn finite_or_0(v: f32) -> f32 {
    if ((bitcast<u32>(v) & 0x7f800000u) == 0x7f800000u) {
        return 0.0;
    }
    return v;
}

// The 8×8 ordered Bayer pattern of the 8-bit output's dither (`finish::bayer_dither_offset`).
const BAYER_8X8 = array<f32, 64>(
     0.0, 32.0,  8.0, 40.0,  2.0, 34.0, 10.0, 42.0,
    48.0, 16.0, 56.0, 24.0, 50.0, 18.0, 58.0, 26.0,
    12.0, 44.0,  4.0, 36.0, 14.0, 46.0,  6.0, 38.0,
    60.0, 28.0, 52.0, 20.0, 62.0, 30.0, 54.0, 22.0,
     3.0, 35.0, 11.0, 43.0,  1.0, 33.0,  9.0, 41.0,
    51.0, 19.0, 59.0, 27.0, 49.0, 17.0, 57.0, 25.0,
    15.0, 47.0,  7.0, 39.0, 13.0, 45.0,  5.0, 37.0,
    63.0, 31.0, 55.0, 23.0, 61.0, 29.0, 53.0, 21.0,
);

// An encoded value (0..1) to 8 bits with the dither offset `d` (0..1): `finish::enc`.
fn enc8(v: f32, d: f32) -> u32 {
    let y = clamp(v, 0.0, 1.0) * 255.0;
    if (y >= 254.9) {
        return 255u;
    }
    return u32(clamp(y + d, 0.0, 255.0));
}

// sRGB-curve-encoded value → the output space's own curve (`OutputTrc`: 0 sRGB, 1 gamma, 2 Rec.709).
fn out_encode(v: f32) -> f32 {
    let kind = pu(F_OUT_TRC);
    if (kind == 0u) {
        return v;
    }
    let e = clamp(v, 0.0, 1.0);
    var l = e / 12.92;
    if (e > 0.04045) {
        l = pow((e + 0.055) / 1.055, 2.4);
    }
    if (kind == 1u) {
        return pow(l, 1.0 / pf(F_OUT_GAMMA));
    }
    if (l < 0.018) {
        return l * 4.5;
    }
    return 1.099 * pow(l, 0.45) - 0.099;
}

// The 3×3 matrix stored row by row from field `o`.
fn mat_at(o: u32) -> array<vec3<f32>, 3> {
    return array<vec3<f32>, 3>(
        vec3<f32>(pf(o), pf(o + 1u), pf(o + 2u)),
        vec3<f32>(pf(o + 3u), pf(o + 4u), pf(o + 5u)),
        vec3<f32>(pf(o + 6u), pf(o + 7u), pf(o + 8u)),
    );
}

// `finish::gamut_map_to`: the chroma scale that brings `r` into 0..peak towards its luminance (1: in gamut) ...
fn gamut_scale(r: vec3<f32>, luma: vec3<f32>, peak: f32) -> f32 {
    let yy = clamp(dot(luma, r), 0.0, peak);
    var tg = 1.0;
    for (var k = 0u; k < 3u; k++) {
        let cc = r[k];
        if (cc < 0.0) {
            tg = min(tg, yy / max(yy - cc, 1e-9));
        } else if (cc > peak) {
            tg = min(tg, (peak - yy) / max(cc - yy, 1e-9));
        }
    }
    return tg;
}

// ... and `r` scaled by it.
fn gamut_apply(r: vec3<f32>, luma: vec3<f32>, tg: f32, peak: f32) -> vec3<f32> {
    if (tg < 1.0) {
        let yy = clamp(dot(luma, r), 0.0, peak);
        return yy + (r - yy) * tg;
    }
    return r;
}

// `finish::out_of_gamut`: `r` needed desaturating by `t` to fit and isn't just a neutral beyond white or below black.
fn out_of_gamut(r: vec3<f32>, t: f32) -> bool {
    let lo = min(r.x, min(r.y, r.z));
    let hi = max(r.x, max(r.y, r.z));
    return t < 0.995 && (hi - lo) > 0.02 * max(abs(hi), 1e-3) && hi - lo > 1e-3 && (lo < -1e-3 || (hi > 1.0 && lo < 1.0));
}

// Process V23's compression towards white past `knee`, on display-referred sources: the factor that takes a pixel
// `c` already multiplied by Exposure's plain `gain` onto the shoulder (`lightcraft_pipeline::finish::exposure_scale`).
// The scene stage reads it off the pixel right after the plain gain, before Dehaze, and applies it after Dehaze,
// whose airlight is scaled by the plain gain.
fn exposure_scale(c: vec3<f32>, gain: f32, knee: f32) -> f32 {
    let y = max(c.x, max(c.y, c.z));
    if (knee <= 0.0 || gain <= 1.0 || y <= knee) {
        return 1.0;
    }
    let m = y / gain;
    // past the source's white the excess grows with the gain, so raising Exposure never darkens a pixel
    if (m >= 1.0) {
        return (1.0 + (m - 1.0) * gain) / y;
    }
    let zw = (gain - knee) / (1.0 - knee);
    let z = (y - knee) / (1.0 - knee);
    let f = knee + (1.0 - knee) * z * (1.0 + z / (zw * zw)) / (1.0 + z);
    return f / y;
}
@compute @workgroup_size(16, 16)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let w = pu(F_W);
    let h = pu(F_H);
    let x = gid.x;
    let row = gid.y + pu(F_Y0);
    // Leave the output unwritten on incomplete geometry. The same check then
    // rejects a display texture, an 8-bit readback and a float export.
    if (pu(F_GRID_DONE) != pu(F_GRID_GROUPS)) {
        return;
    }
    if (x >= w || row >= h) {
        return;
    }
    let i = row * w + x;
    let y = row + pu(F_BAND_Y);
    let n = w * h;
    let gain = pf(F_GAIN);
    let ev = pf(F_EV);
    let peak = pf(F_PEAK);
    let hdr = peak > 1.0;
    var c = vec3<f32>(img[3u * i], img[3u * i + 1u], img[3u * i + 2u]);
    if (gain != 1.0) {
        c = c * gain;
    }
    // (the shoulder's factor is read here, off the plain gain's pixel, and applied after Dehaze; a negative Dehaze
    // adds its haze after it)
    var shoulder = exposure_scale(c, gain, pf(F_EXPO_KNEE));
    let l_pre = log_l[i];
    let l0 = l_pre + ev;

    // --- local (mask) contributions
    var lt: array<f32, MASK_SUMS>;
    var tint_on = false;
    var tint_dir = vec2<f32>(0.0, 0.0);
    var tint_amt = 0.0;
    let nm = pu(F_NMASK);
    for (var m = 0u; m < nm; m++) {
        let a = masks[m * n + i];
        if (a <= 0.0) {
            continue;
        }
        let t = pu(F_MASK_OFF) + m * MASK_TERMS;
        for (var k = 0u; k < MASK_SUMS; k++) {
            lt[k] += a * aux[t + k];
        }
        if (aux[t + MASK_SUMS] > 0.0) {
            tint_on = true;
            tint_dir = vec2<f32>(aux[t + MASK_SUMS + 1u], aux[t + MASK_SUMS + 2u]);
            tint_amt = a * aux[t + MASK_SUMS + 3u];
        }
    }
    let l_exp = lt[0];
    let l_temp = lt[1];
    let l_tint = lt[2];
    let l_noise = lt[14];

    // --- local Moiré (and the colour part of Noise): chromaticity towards its blur
    let mt = clamp(lt[15] + 0.5 * max(l_noise, 0.0), -1.0, 1.0);
    if (mt != 0.0 && pu(F_HAS_CHROMA) != 0u) {
        let raw = vec3<f32>(img[3u * i], img[3u * i + 1u], img[3u * i + 2u]);
        let y = lum2020(c);
        let ch0 = raw / max(lum2020(raw), 1e-6);
        let o = nm * n + 3u * i;
        let cb = vec3<f32>(masks[o], masks[o + 1u], masks[o + 2u]);
        c = max((ch0 + (cb - ch0) * mt) * y, vec3<f32>(0.0));
    }
    // --- local Defringe: desaturate purple / green fringes along edges
    let df = clamp(lt[16], 0.0, 1.0);
    if (df > 0.0 && pu(F_HAS_TEX) != 0u) {
        let yd = max(lum2020(c), 1e-6);
        let purple = (min(c.x, c.z) - c.y) / yd;
        let green = (c.y - max(c.x, c.z)) / yd;
        let k = df * sstep(0.04, 0.3, abs(l_pre - tex[i])) * max(sstep(0.02, 0.2, purple), sstep(0.02, 0.2, green));
        if (k > 0.0) {
            let y = lum2020(c);
            c = c + (y - c) * k;
        }
    }

    // --- dehaze (scene linear)
    let dz = pf(F_DEHAZE) + lt[10];
    if (dz != 0.0 && pu(F_HAS_DARK) != 0u) {
        // the dark channel is a blur, not a patch minimum: never attribute more veil than the
        // pixel's own minimum channel, or dark pixels next to bright ones crush to black (#2504)
        let air = pf(F_AIR);
        let cmin = min(c.x, min(c.y, c.z));
        let raw_d = select(0.0, dark[i] / pf(F_AIR_PRE), pf(F_AIR_PRE) > 0.0);
        let d = clamp(select(raw_d, min(raw_d, select(0.0, cmin / air, air > 0.0)), pu(F_FORK_REFINEMENTS) != 0u), 0.0, 1.0);
        if (dz > 0.0 && pu(F_DEHAZE_V4) != 0u) {
            // (`finish::dehaze_v4_pixel`)
            let k = clamp(dz, 0.0, 1.0);
            let t = max(1.0 - POS_DEHAZE_STRENGTH * k * d, POS_DEHAZE_FLOOR);
            let veil = min(air * (1.0 - t), POS_DEHAZE_VEIL * max(min(c.x, min(c.y, c.z)), 0.0));
            c = max((c - veil) / t, vec3<f32>(0.0));
        } else if (dz > 0.0) {
            let t = max(1.0 - 0.95 * min(dz, 1.0) * d, 0.12);
            c = max((c - air * (1.0 - t)) / t, vec3<f32>(0.0));
        } else {
            // the haze goes on after the compression, towards the airlight compressed the same way, so a darker
            // pixel's larger factor can't lift it past a brighter neighbour (`adjust_scene_pixel`)
            let air_c = air * exposure_scale(vec3<f32>(air), gain, pf(F_EXPO_KNEE));
            c = c * shoulder;
            shoulder = 1.0;
            // (`finish::add_haze`)
            if (pu(F_FORK_REFINEMENTS) != 0u) {
                let k = min(-dz, 1.0) * NEG_DEHAZE_STRENGTH * (NEG_DEHAZE_FLOOR + (1.0 - NEG_DEHAZE_FLOOR) * d);
                let ig = 1.0 / NEG_DEHAZE_GAMMA;
                let tg = pow(max(air_c * NEG_DEHAZE_TARGET, 0.0), ig);
                let h = pow(pow(max(c, vec3<f32>(0.0)), vec3<f32>(ig)) * (1.0 - k) + vec3<f32>(tg * k), vec3<f32>(NEG_DEHAZE_GAMMA));
                let y = lum2020(h);
                c = max(vec3<f32>(y) + (h - vec3<f32>(y)) * pow(max(1.0 - k, 0.0), NEG_DEHAZE_DESATURATE), vec3<f32>(0.0));
            } else {
                let k = min(-dz, 1.0) * 0.8 * (0.35 + 0.65 * d);
                c = c + (vec3<f32>(air_c * 0.9) - c) * k;
            }
        }
    }
    c = c * shoulder;

    // --- local exposure / temp / tint
    if (l_exp != 0.0) {
        // a brush or mask's brightening takes the same shoulder as the global Exposure
        let lg = exp2(l_exp);
        c = c * lg;
        c = c * exposure_scale(c, lg, pf(F_EXPO_KNEE));
    }
    if (l_temp != 0.0 || l_tint != 0.0) {
        let y0 = lum2020(c);
        c = vec3<f32>(c.x * (1.0 + 0.3 * l_temp), c.y * (1.0 - 0.22 * l_tint), c.z * max(1.0 - 0.3 * l_temp, 0.0));
        let y1 = max(lum2020(c), 1e-9);
        c = c * y0 / y1;
    }

    // --- local tone in log luminance
    var l1 = l0;
    // (Exposure's compression towards white changes the pixel's luminance from `l0`'s plain gain)
    if (dz != 0.0 || l_exp != 0.0 || (pf(F_EXPO_KNEE) > 0.0 && gain > 1.0)) {
        l1 = log_lum(c);
    }
    let shift = l1 - l0;
    let base = base_p[i] + ev + shift;
    var delta = 0.0;
    let hh = pf(F_HL) + lt[4];
    let ss = pf(F_SH) + lt[5];
    if (hh != 0.0 || ss != 0.0) {
        let ws = 1.0 - sstep(-2.15 + pf(F_SH_SHIFT), 1.05 + pf(F_SH_SHIFT), base);
        delta += ss * 1.07 * ws * sqrt(ws);
        if (pu(F_HS_RANGE) != 0u) {
            delta += hs_range_highlights(hh, base);
        } else {
            let wh = sstep(-3.3, 4.5, base);
            delta += hh * select(0.6 + 1.1 * sstep(1.6, 3.0, max(base, l1)), HIGHLIGHTS_UP, hh > 0.0 && pu(F_FORK_REFINEMENTS) != 0u) * wh;
        }
    }
    if (lt[6] != 0.0) {
        delta += lt[6] * 0.8 * sstep(0.5, 3.0, l1);
    }
    if (lt[7] != 0.0) {
        delta += lt[7] * 0.8 * (1.0 - sstep(-6.0, -1.5, l1));
    }
    if (lt[3] != 0.0) {
        delta += lt[3] * 0.14 * clamp(l1, -6.0, 4.0);
    }
    let cl = pf(F_CLAR) + lt[9];
    if (cl != 0.0 && pu(F_HAS_CLAR) != 0u) {
        let det = clamp(l_pre - clar[i], -2.5, 2.5);
        let q = base / 3.2;
        let mid = exp(-(q * q));
        delta += cl * 0.85 * det * (0.35 + 0.65 * mid);
    }
    let tx = pf(F_TEX) + lt[8];
    let sp = lt[13] * 0.6 + pf(F_SHARPEN);
    // (before V3 sharpening reads the texture band; from V3 its own plane, after the texture plane)
    var sp_band = 0.0;
    if (pu(F_BAND_SHARPEN) != 0u) {
        sp_band = sp;
    }
    if ((tx != 0.0 || sp_band != 0.0) && pu(F_HAS_TEX) != 0u) {
        let det = l_pre - tex[i];
        let tame = 1.0 - 0.6 * sstep(0.4, 1.6, abs(det));
        delta += tx * 1.1 * clamp(det, -1.0, 1.0) * tame;
        if (sp_band != 0.0) {
            let sm = pf(F_SHARPEN_MASK);
            var mk = 1.0;
            if (sm > 0.0) {
                mk = sstep(sm * 0.25, sm * 0.25 + 0.15, abs(det));
            }
            delta += sp_band * 1.3 * clamp(det, -0.8, 0.8) * mk;
        }
    }
    // capture sharpening (`finish::capture_delta`)
    if (sp != 0.0 && pu(F_HAS_SHARP) != 0u) {
        let det = (l_pre - tex[n + i]) * pf(F_SHARP_W);
        let a = abs(det);
        let sm = pf(F_SHARPEN_MASK);
        var mk = 1.0;
        if (sm > 0.0) {
            mk = sstep(sm * 0.25, sm * 0.25 + 0.15, a);
        }
        let dl = pf(F_SHARP_DETAIL);
        let keep = dl + (1.0 - dl) * (1.0 - sstep(0.15, 1.0, a));
        delta += sp * 1.3 * clamp(det, -0.8, 0.8) * mk * keep;
    }
    // local Noise: smooth (or, negative, boost) small-amplitude detail, keep edges
    if (l_noise != 0.0 && pu(F_HAS_TEX) != 0u) {
        let det = l_pre - tex[i];
        delta -= clamp(l_noise, -1.0, 1.0) * 0.9 * det * (1.0 - sstep(0.1, 0.5, abs(det)));
    }
    if (delta != 0.0) {
        c = c * exp2(delta);
    }

    // --- calibration (scene linear, before the tone map)
    if (pu(F_CALIB) != 0u || pf(F_SHADOW_TINT) != 0.0) {
        c = calibrate(c);
    }

    // --- tone map: on luminance with highlight desaturation, or Apple ProRAW's in Lightroom's
    // chain (per channel, with its Highlights / Shadows)
    var d = vec3<f32>(0.0);
    if (pu(F_TONE_RGB) != 0u) {
        d = proraw_tone(c, base);
    } else {
        let yl = lum2020(c);
        let o = tone_apply(yl);
        // (the scale left to apply, as `finish::luminance_tone`: the edit's beside a bounded look, the curve's alone per
        // channel, both together otherwise)
        var k = 1.0;
        let bounded = pu(F_MONOTONE_CHROMA) != 0u;
        if (bounded) {
            if (yl > 1e-9) {
                d = monotone_chroma(c / yl - vec3<f32>(1.0), o, peak);
            }
            k = chroma_at(yl);
        } else if (pu(F_RGB_TONE) != 0u) {
            d = rgb_tone(c);
            k = chroma_scale(o);
        } else {
            if (yl > 1e-9) {
                d = c * o / yl;
            }
            k = chroma_at(yl);
        }
        if (k != 1.0) {
            d = vec3<f32>(o) + (d - vec3<f32>(o)) * k;
        }
        if (!bounded || k != 1.0) {
            let mx = max(d.x, max(d.y, d.z));
            if (mx > peak) {
                let t = clamp((mx - peak) / max(mx - o, 1e-6), 0.0, 1.0);
                d = d + (o - d) * t;
            }
        }
    }

    // --- process V19: the colour mixer, then Whites and the tone curves
    if (pu(F_MSTAGE) != 0u) {
        d = mixer_stage(d);
    }
    if (pu(F_STAGE) != 0u) {
        d = curve_stage(d);
    }
    // --- colour
    d = color_ops(d, lt[11], lt[12]);
    if (tint_on) {
        let lab = oklab(d);
        d = oklab_inv(vec3<f32>(lab.x, lab.y + tint_dir.x * 0.08 * tint_amt, lab.z + tint_dir.y * 0.08 * tint_amt));
    }

    // --- vignette (display linear, post-crop)
    if (pu(F_VIG) != 0u) {
        // the vignette belongs to the whole output frame, not to the window being drawn
        let fw = pf(F_VIG_VIEW + 2u);
        let fh = pf(F_VIG_VIEW + 3u);
        let aspect = fw / fh;
        let amount = pf(F_VIG_AMOUNT);
        let mixa = pf(F_VIG_ASPECT_MIX);
        let power = pf(F_VIG_POWER);
        let u = (pf(F_VIG_VIEW) + f32(x) + 0.5) / fw * 2.0 - 1.0;
        let vv = (pf(F_VIG_VIEW + 1u) + f32(y) + 0.5) / fh * 2.0 - 1.0;
        let sx = 1.0 + (aspect - 1.0) * mixa;
        let sy = 1.0 + (1.0 / aspect - 1.0) * mixa;
        let ax = abs(u * max(sx, 1.0) / max(sx, sy));
        let ay = abs(vv * max(sy, 1.0) / max(sx, sy));
        let dist = pow(pow(ax, power) + pow(ay, power), 1.0 / power);
        let start = pf(F_VIG_START);
        let t = sstep(start, start + pf(F_VIG_WIDTH), dist);
        if (t > 0.0) {
            let lum = clamp(lum2020(d), 0.0, 1.0);
            let style = pu(F_VIG_STYLE);
            if (amount < 0.0) {
                var scale = 1.0 + amount * t;
                var base = 0.0;
                if (style == 2u) {
                    // paint the corner: it settles on the paint's own level instead of scaling towards zero
                    let k = (-amount) * t;
                    scale = 1.0 - k;
                    base = PAINT_LEVEL * k;
                } else if (style == 1u) {
                    scale += (1.0 - scale) * pf(F_VIG_HL) * sstep(0.4, 1.0, lum);
                }
                if (pu(F_VIG_KEEP) != 0u) {
                    // the part up to SDR white darkens, the excess above it stays (an SDR-only profile in HDR)
                    d = min(d, vec3<f32>(1.0)) * scale + vec3<f32>(base) + max(d - 1.0, vec3<f32>(0.0));
                } else {
                    d = d * scale + vec3<f32>(base);
                }
            } else if (style == 2u) {
                let k = amount * t;
                let flat = 1.0 - PAINT_LEVEL;
                // never pulls a pixel down, so anything brighter than the paint (HDR highlights included)
                // is left alone
                d = d + max(vec3<f32>(flat) - d, vec3<f32>(0.0)) * k;
            } else if (hdr) {
                // lighten towards SDR white; never pull HDR highlights down to it
                d = d + max(1.0 - d, vec3<f32>(0.0)) * amount * t * 0.85;
            } else {
                d = d + (1.0 - d) * amount * t * 0.85;
            }
        }
    }

    // SDR: the curves work in their own wide space before the gamut map (`finish::curve_space`)
    if (pu(F_CURVES) != 0u && !hdr) {
        let w = mul3(CURVE_TO_WIDE, d);
        let e0 = vec3<f32>(srgb_exact(max(w.x, 0.0)), srgb_exact(max(w.y, 0.0)), srgb_exact(max(w.z, 0.0)));
        var e = vec3<f32>(curve(0u, e0.x), curve(1u, e0.y), curve(2u, e0.z));
        let top = vec3<f32>(curve(0u, 1.0), curve(1u, 1.0), curve(2u, 1.0)) + e0 - 1.0;
        e = select(e, top, e0 > vec3<f32>(1.0));
        let rs = pf(F_REFINE_SAT);
        if (rs < 1.0) {
            e = refine_saturation_in(e0, e, rs, CURVE_LUMA);
        }
        d = mul3(CURVE_FROM_WIDE, vec3<f32>(srgb_decode(e.x), srgb_decode(e.y), srgb_decode(e.z)));
    }

    // --- gamut map to the output space (desaturate towards luminance until in range);
    // soft proofing maps into the proof space first and shows that in the output space
    // (warn: 0 none, 1 destination gamut, 2 display gamut)
    var warn = 0u;
    var r: vec3<f32>;
    if (pu(F_PROOF) != 0u) {
        let q0 = mul3(mat_at(F_PROOF_M), d);
        let tq = gamut_scale(q0, vec3<f32>(pf(F_PROOF_Y), pf(F_PROOF_Y + 1u), pf(F_PROOF_Y + 2u)), peak);
        if (pu(F_PROOF_DEST_WARN) != 0u && out_of_gamut(q0, tq)) {
            warn = 1u;
        }
        r = mul3(mat_at(F_PROOF_OUT), gamut_apply(q0, vec3<f32>(pf(F_PROOF_Y), pf(F_PROOF_Y + 1u), pf(F_PROOF_Y + 2u)), tq, peak));
    } else {
        r = mul3(mat_at(F_OUT_M), d);
    }
    let oy = vec3<f32>(pf(F_OUT_Y), pf(F_OUT_Y + 1u), pf(F_OUT_Y + 2u));
    let tg = gamut_scale(r, oy, peak);
    if (pu(F_PROOF) != 0u && pu(F_PROOF_DISP_WARN) != 0u && warn == 0u && out_of_gamut(r, tg)) {
        warn = 2u;
    }
    r = gamut_apply(r, oy, tg, peak);

    // --- encode, curves, LUT profile, grain (on the looked-up colour, `finish.rs`)
    var e = vec3<f32>(encode_srgb(r.x), encode_srgb(r.y), encode_srgb(r.z));
    if (hdr || pu(F_HDR_OUT) != 0u) {
        // HDR: the (unbounded) curve, so values above SDR white encode above 1; a float output
        // takes the exact curve (`finish_with`'s `exact`)
        e = vec3<f32>(srgb_exact(max(r.x, 0.0)), srgb_exact(max(r.y, 0.0)), srgb_exact(max(r.z, 0.0)));
    }
    if (pu(F_CURVES) != 0u && hdr) {
        let e0 = e;
        e = vec3<f32>(curve(0u, e.x), curve(1u, e.y), curve(2u, e.z));
        // above SDR white the curves continue with slope 1 from their end point
        let top = vec3<f32>(curve(0u, 1.0), curve(1u, 1.0), curve(2u, 1.0)) + e0 - 1.0;
        e = select(e, top, e0 > vec3<f32>(1.0));
        let rs = pf(F_REFINE_SAT);
        if (rs < 1.0) {
            e = refine_saturation(e0, e, rs);
        }
    }
    let cube = pu(F_LUT) != 0u && pu(F_LUT_TABLE) == 0u;
    let fades = pu(F_HAS_FADE) != 0u;
    if (pu(F_LUT) != 0u) {
        let clips = hdr && pu(F_LUT_CLIP) != 0u;
        // (`lut_hdr` in finish.rs) a colour table that clips to its space is baked over that space
        // past SDR white and below 0: the colour is held to the table's space (`lut_hold`), which lies within the
        // bake's domain, never to the output's 0-1 first
        // (a branch, not `select`: `select` evaluates both sides, so every pixel would pay for `lut_hold` whenever a
        // table is on, SDR and tables that don't clip included)
        var held = e;
        if (clips) {
            held = lut_hold(e);
        }
        if (clips) {
            let lo = vec3<f32>(pf(F_LUT_MIN), pf(F_LUT_MIN + 1u), pf(F_LUT_MIN + 2u));
            let hi = max(vec3<f32>(pf(F_LUT_MAX), pf(F_LUT_MAX + 1u), pf(F_LUT_MAX + 2u)), lo);
            let lc = clamp(held, lo, hi);
            let two = any(hi > vec3<f32>(1.0)) || any(lo < vec3<f32>(0.0));
            let m = lut_apply(select(lc, lut_hdr_axis(lc, lo, hi), two));
            // nothing is carried over: the table's result is all there is
            e = lc + (m - lc) * pf(F_LUT_AMT);
        } else {
            // the LUT sees SDR values; an HDR render keeps the part above SDR white (`finish_with`). A colour table
            // is baked for the output's own primaries; a `.cube` table and Fade are for sRGB's
            if (pu(F_LUT_TABLE) != 0u) {
                e = look_through(e, true, false, hdr);
            }
        }
    }
    if (cube || fades) {
        e = look_pixel(e, cube, fades, hdr);
    }
    if (pu(F_GRAIN) != 0u) {
        let px = f32(x) + 0.5;
        let py = f32(y) + 0.5;
        let gx = pf(F_GRAIN_AFF) * px + pf(F_GRAIN_AFF + 2u) * py + pf(F_GRAIN_AFF + 4u);
        let gy = pf(F_GRAIN_AFF + 1u) * px + pf(F_GRAIN_AFF + 3u) * py + pf(F_GRAIN_AFF + 5u);
        if (pu(F_GRAIN_MODEL) == 1u) {
            e = crystal_grain(e, gx, gy);
        } else {
            let sc = pf(F_GRAIN_SC);
            let coarse = pf(F_GRAIN_COARSE);
            let seed = pu(F_GRAIN_SEED);
            e = grain_apply(e, gx * sc, gy * sc, pf(F_GRAIN_AMT), coarse, seed, pu(F_GRAIN_STYLE));
        }
    }
    if (pu(F_HDR_OUT) != 0u) {
        // the HDR picture (`hdr_view::HdrPicture`): the encoded values held to the peak's encoding
        let top = pf(F_PEAK_ENC);
        let q = clamp(vec3<f32>(finite_or_0(e.x), finite_or_0(e.y), finite_or_0(e.z)), vec3<f32>(0.0), vec3<f32>(top));
        out[n + 2u * i] = pack2x16float(q.xy);
        out[n + 2u * i + 1u] = pack2x16float(vec2<f32>(q.z, 1.0));
    }
    if (warn == 1u) {
        e = vec3<f32>(1.0, 0.0, 0.0);
    } else if (warn == 2u) {
        e = vec3<f32>(0.0, 0.25, 1.0);
    }
    let o8 = vec3<f32>(out_encode(e.x), out_encode(e.y), out_encode(e.z));
    // dithered as the CPU's `finish` dithers, in the whole output's pixels; an HDR render's 8-bit picture is the
    // reduction of its float one (`DeepImage::to_rgba8`), which is not dithered
    var dither = 0.5;
    if (pu(F_HDR_OUT) == 0u) {
        let abs_x = u32(max(pf(F_VIG_VIEW), 0.0) + 0.5) + x;
        let abs_y = u32(max(pf(F_VIG_VIEW + 1u), 0.0) + 0.5) + y;
        dither = (BAYER_8X8[(abs_y & 7u) * 8u + (abs_x & 7u)] + 0.5) / 64.0;
    }
    out[i] = enc8(o8.x, dither) | (enc8(o8.y, dither) << 8u) | (enc8(o8.z, dither) << 16u) | (255u << 24u);
}
