//! Base rendering profiles. A profile is a look applied *underneath* the user's sliders (the sliders
//! stay at their displayed values); `profile.amount` (0–200 %) scales it. All looks are our own.
//!
//! Every look is a set of *deltas* on the user's settings, each multiplied by the amount: slider
//! offsets (contrast, saturation, colour mixer, B&W mix…), colour-grading wheels (added as colour
//! vectors to the user's wheels) and point-curve fades (black/white output levels composed after
//! the user's point curves). The CPU pipeline and the GPU path both render [`effective`]
//! settings, so a profile needs no kernel of its own. No look adds grain.
//!
//! Imported profiles may carry develop settings of their own ([`Look`], resolved through the render's
//! [`crate::SourceInfo::profiles`]).

use std::borrow::Cow;

use lightcraft_develop::controls::{self, Section};
use lightcraft_develop::{DevelopSettings, ToneCurve, Treatment, VignetteStyle, Wheel};
use lightcraft_geom::Point;

/// Add a colour-grading wheel (`hue` °, `sat` 0..100, `lum` −100..100) scaled by `k` to `w`, as a
/// colour vector (so a profile's tint combines with the user's instead of replacing it).
fn wheel(w: &mut Wheel, hue: f64, sat: f64, lum: f64, k: f64) {
    if w.sat == 0.0 {
        // (no tint of the photo's own to combine with: the profile's, its hue exactly)
        *w = Wheel { hue, sat: (sat * k).clamp(0.0, 100.0), lum: (w.lum + lum * k).clamp(-100.0, 100.0) };
        return;
    }
    let (ua, ub) = (w.sat * w.hue.to_radians().cos(), w.sat * w.hue.to_radians().sin());
    let (pa, pb) = (sat * k * hue.to_radians().cos(), sat * k * hue.to_radians().sin());
    let (a, b) = (ua + pa, ub + pb);
    let s = a.hypot(b);
    if s > 1e-9 {
        w.hue = b.atan2(a).to_degrees().rem_euclid(360.0);
    }
    w.sat = s.clamp(0.0, 100.0);
    w.lum = (w.lum + lum * k).clamp(-100.0, 100.0);
}

/// Fade a point curve: output black level `black` and white level `white` (0..1, moved from the
/// identity by `k`), composed after the user's curve (`y → b + y·(w − b)`).
fn fade(pts: &mut Vec<Point>, black: f64, white: f64, k: f64) {
    let b = (black * k).clamp(0.0, 0.45);
    let w = (1.0 - (1.0 - white) * k).clamp(0.55, 1.0);
    if pts.len() < 2 {
        *pts = vec![Point::new(0.0, 0.0), Point::new(1.0, 1.0)];
    }
    for p in pts.iter_mut() {
        p.y = b + p.y.clamp(0.0, 1.0) * (w - b);
    }
}

/// The Camera Matching profile: the camera's own look where the source carries one ([`crate::CameraMatch`], swapped
/// in by the engine before the pipeline runs), else the same as `lc.color`. No slider deltas, no amount.
pub const CAMERA: &str = "lc.camera";

/// `s` with the look of a built-in profile (`s` itself for any other).
fn built_in(s: &DevelopSettings) -> Cow<'_, DevelopSettings> {
    let k = (s.profile.amount / 100.0).clamp(0.0, 2.0);
    let id = s.profile.id.as_str();
    if id == "lc.color" || id == CAMERA || id.is_empty() || k == 0.0 {
        return Cow::Borrowed(s);
    }
    let mut e = s.clone();
    let add = |v: &mut f64, d: f64| *v = (*v + d * k).clamp(-100.0, 100.0);
    match id {
        // ---- Basic
        "lc.neutral" => {
            add(&mut e.light.contrast, -18.0);
            add(&mut e.color.saturation, -10.0);
            add(&mut e.light.highlights, -10.0);
            add(&mut e.light.shadows, 8.0);
        }
        "lc.vivid" => {
            add(&mut e.light.contrast, 16.0);
            add(&mut e.color.saturation, 14.0);
            add(&mut e.color.vibrance, 14.0);
            add(&mut e.light.blacks, -6.0);
        }
        "lc.landscape" => {
            add(&mut e.light.contrast, 10.0);
            add(&mut e.color.vibrance, 10.0);
            add(&mut e.mixer.green.sat, 14.0);
            add(&mut e.mixer.aqua.sat, 10.0);
            add(&mut e.mixer.blue.sat, 14.0);
            add(&mut e.mixer.blue.lum, -6.0);
            add(&mut e.effects.clarity, 6.0);
        }
        "lc.portrait" => {
            add(&mut e.light.contrast, -6.0);
            add(&mut e.mixer.orange.sat, -8.0);
            add(&mut e.mixer.orange.lum, 6.0);
            add(&mut e.mixer.red.sat, -5.0);
            add(&mut e.effects.texture, -6.0);
        }
        "lc.mono" => {
            e.treatment = Treatment::Bw;
            add(&mut e.light.contrast, 8.0);
        }
        // ---- Film
        "lc.film.warm-print" => {
            add(&mut e.light.contrast, 6.0);
            add(&mut e.color.saturation, -4.0);
            add(&mut e.mixer.orange.lum, 4.0);
            fade(&mut e.curve.master, 0.04, 0.97, k);
            wheel(&mut e.grading.highlights, 40.0, 18.0, 0.0, k);
            wheel(&mut e.grading.shadows, 25.0, 8.0, 0.0, k);
        }
        "lc.film.cool-fade" => {
            add(&mut e.light.contrast, -8.0);
            add(&mut e.color.saturation, -10.0);
            fade(&mut e.curve.master, 0.07, 0.95, k);
            wheel(&mut e.grading.shadows, 210.0, 16.0, 0.0, k);
            wheel(&mut e.grading.highlights, 190.0, 6.0, 0.0, k);
        }
        "lc.film.golden-hour" => {
            add(&mut e.color.vibrance, 10.0);
            add(&mut e.curve.highlights, -8.0);
            add(&mut e.mixer.orange.sat, 8.0);
            add(&mut e.mixer.yellow.hue, -6.0);
            wheel(&mut e.grading.global, 45.0, 10.0, 0.0, k);
            wheel(&mut e.grading.highlights, 35.0, 20.0, 0.0, k);
        }
        "lc.film.faded-slide" => {
            add(&mut e.light.contrast, 14.0);
            add(&mut e.color.vibrance, 8.0);
            add(&mut e.color.saturation, 6.0);
            add(&mut e.curve.shadows, 10.0);
            fade(&mut e.curve.blue, 0.06, 1.0, k);
            fade(&mut e.curve.red, 0.0, 0.97, k);
        }
        // ---- Cinematic
        "lc.cine.teal-amber" => {
            add(&mut e.light.contrast, 10.0);
            add(&mut e.mixer.orange.sat, 6.0);
            add(&mut e.mixer.green.hue, 20.0);
            add(&mut e.mixer.green.sat, -20.0);
            add(&mut e.mixer.blue.hue, -8.0);
            wheel(&mut e.grading.shadows, 195.0, 30.0, 0.0, k);
            wheel(&mut e.grading.highlights, 38.0, 24.0, 0.0, k);
        }
        "lc.cine.night-blue" => {
            add(&mut e.light.contrast, 12.0);
            add(&mut e.color.saturation, -12.0);
            add(&mut e.curve.darks, -8.0);
            wheel(&mut e.grading.shadows, 220.0, 28.0, -4.0, k);
            wheel(&mut e.grading.midtones, 215.0, 10.0, 0.0, k);
        }
        "lc.cine.desert-heat" => {
            add(&mut e.light.contrast, 8.0);
            add(&mut e.curve.lights, 6.0);
            add(&mut e.mixer.blue.sat, -25.0);
            add(&mut e.mixer.aqua.sat, -20.0);
            wheel(&mut e.grading.global, 32.0, 16.0, 0.0, k);
            wheel(&mut e.grading.highlights, 48.0, 12.0, 0.0, k);
        }
        "lc.cine.neon-dusk" => {
            add(&mut e.light.contrast, 10.0);
            add(&mut e.color.vibrance, 18.0);
            add(&mut e.mixer.magenta.sat, 12.0);
            add(&mut e.mixer.purple.sat, 12.0);
            wheel(&mut e.grading.shadows, 265.0, 22.0, 0.0, k);
            wheel(&mut e.grading.highlights, 330.0, 14.0, 0.0, k);
        }
        // ---- Muted
        "lc.muted.matte-soft" => {
            add(&mut e.light.contrast, -12.0);
            add(&mut e.color.saturation, -14.0);
            add(&mut e.curve.highlights, -6.0);
            fade(&mut e.curve.master, 0.08, 0.96, k);
        }
        "lc.muted.bleached" => {
            add(&mut e.light.contrast, 22.0);
            add(&mut e.color.saturation, -38.0);
            add(&mut e.curve.lights, 6.0);
            add(&mut e.effects.clarity, 8.0);
        }
        "lc.muted.pastel-haze" => {
            add(&mut e.light.contrast, -18.0);
            add(&mut e.color.saturation, -20.0);
            add(&mut e.color.vibrance, 12.0);
            fade(&mut e.curve.master, 0.1, 1.0, k);
            wheel(&mut e.grading.highlights, 330.0, 6.0, 0.0, k);
            wheel(&mut e.grading.shadows, 200.0, 6.0, 0.0, k);
        }
        "lc.muted.quiet-green" => {
            add(&mut e.light.contrast, -4.0);
            add(&mut e.color.saturation, -8.0);
            add(&mut e.mixer.green.sat, -30.0);
            add(&mut e.mixer.green.hue, -10.0);
            add(&mut e.mixer.yellow.sat, -18.0);
            add(&mut e.mixer.aqua.sat, -15.0);
            fade(&mut e.curve.master, 0.04, 1.0, k);
        }
        // ---- B&W
        "lc.bw.mono-rich" => {
            e.treatment = Treatment::Bw;
            add(&mut e.light.contrast, 18.0);
            add(&mut e.curve.darks, -8.0);
            add(&mut e.curve.lights, 6.0);
            add(&mut e.bw_mix.red, 8.0);
            add(&mut e.bw_mix.orange, 10.0);
            add(&mut e.bw_mix.blue, -12.0);
        }
        "lc.bw.red-filter" => {
            e.treatment = Treatment::Bw;
            add(&mut e.light.contrast, 12.0);
            add(&mut e.bw_mix.red, 40.0);
            add(&mut e.bw_mix.orange, 30.0);
            add(&mut e.bw_mix.yellow, 10.0);
            add(&mut e.bw_mix.green, -20.0);
            add(&mut e.bw_mix.aqua, -30.0);
            add(&mut e.bw_mix.blue, -45.0);
        }
        "lc.bw.soft" => {
            e.treatment = Treatment::Bw;
            add(&mut e.light.contrast, -14.0);
            add(&mut e.bw_mix.orange, 12.0);
            fade(&mut e.curve.master, 0.06, 0.97, k);
        }
        "lc.bw.sepia" => {
            e.treatment = Treatment::Bw;
            add(&mut e.light.contrast, 6.0);
            fade(&mut e.curve.master, 0.04, 0.98, k);
            wheel(&mut e.grading.shadows, 28.0, 18.0, 0.0, k);
            wheel(&mut e.grading.highlights, 45.0, 14.0, 0.0, k);
        }
        _ => return Cow::Borrowed(s),
    }
    Cow::Owned(e)
}

/// Ids of the built-in looks [`effective`] implements (besides the identity `lc.color`).
pub const LOOK_IDS: &[&str] = &[
    "lc.neutral",
    "lc.vivid",
    "lc.landscape",
    "lc.portrait",
    "lc.mono",
    "lc.film.warm-print",
    "lc.film.cool-fade",
    "lc.film.golden-hour",
    "lc.film.faded-slide",
    "lc.cine.teal-amber",
    "lc.cine.night-blue",
    "lc.cine.desert-heat",
    "lc.cine.neon-dusk",
    "lc.muted.matte-soft",
    "lc.muted.bleached",
    "lc.muted.pastel-haze",
    "lc.muted.quiet-green",
    "lc.bw.mono-rich",
    "lc.bw.red-filter",
    "lc.bw.soft",
    "lc.bw.sepia",
];

/// The develop settings an imported profile applies as part of its look, as differences from the
/// default settings, so they add to the photo's own sliders (which don't move) in proportion to
/// the profile's Amount, like the built-in profiles' looks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Look {
    /// (control id, difference from its default at 100 %).
    deltas: Vec<(&'static str, f64)>,
    /// The profile turns the photo black and white (at any Amount above 0).
    bw: bool,
    /// Point curves (master, red, green, blue) that aren't the identity.
    curves: [Option<Vec<Point>>; 4],
    /// The post-crop vignette's style, when the look has a vignette of its own in a style other
    /// than the default, or in a style its settings state ([`Look::with_style_stated`]): it applies
    /// with the look's vignette, at any Amount above 0.
    vignette_style: Option<VignetteStyle>,
    /// Whether the Amount scales the look; a profile that doesn't support it always applies fully.
    supports_amount: bool,
}

/// A [`Look`]'s content as plain data ([`Look::parts`]).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LookParts {
    deltas: Vec<(String, f64)>,
    bw: bool,
    curves: [Option<Vec<Point>>; 4],
    vignette_style: Option<VignetteStyle>,
    supports_amount: bool,
}

/// The sections whose sliders a profile's look may move: not white balance, the photo's framing,
/// lens corrections, the profile itself or per-photo retouching.
fn look_section(c: &controls::ControlSpec) -> bool {
    !c.id.starts_with("wb.")
        && !matches!(c.section, Section::Optics | Section::Geometry | Section::Profile | Section::PointColor | Section::RedEye | Section::LensBlur)
}

/// The parts of a colour-grading wheel, as its sliders' ids end.
const WHEEL: [&str; 3] = [".hue", ".sat", ".lum"];

/// Whether slider `id` is a part of a grading wheel, which [`wheel`] adds whole.
fn is_wheel(id: &str) -> bool {
    id.starts_with("grading.") && WHEEL.iter().any(|part| id.ends_with(part))
}

/// Whether point curve `c` changes nothing: the renderer's own test ([`ToneCurve::point_curve_is_identity`]), so a
/// curve the render treats as the identity (any number of points on the diagonal) is one here too, both for the look's
/// curves and for the photo's own, which a look's curve replaces only when it is the identity.
fn identity(c: &[Point]) -> bool {
    ToneCurve::point_curve_is_identity(c)
}

impl Look {
    /// The look of a profile whose settings are `look` (its partial settings over the defaults).
    pub fn new(look: &DevelopSettings, supports_amount: bool) -> Look {
        Look::with_style_stated(look, supports_amount, false)
    }

    /// [`Look::new`] for a profile whose settings state their vignette's style (`style_stated`): with a vignette of
    /// its own, the look then puts that style on the photo even when it is the default one, as it does any other.
    pub fn with_style_stated(look: &DevelopSettings, supports_amount: bool, style_stated: bool) -> Look {
        let base = DevelopSettings::default();
        let deltas = controls::CONTROLS
            .iter()
            .filter(|c| look_section(c))
            .filter_map(|c| {
                let d = controls::get(look, c.id)? - controls::get(&base, c.id)?;
                (d.is_finite() && d != 0.0).then_some((c.id, d))
            })
            .collect();
        let curve = |c: &Vec<Point>| (!identity(c)).then(|| c.clone());
        let v = &look.vignette;
        let vignette_style = ((style_stated || v.style != VignetteStyle::default()) && v.amount != 0.0).then_some(v.style);
        Look {
            deltas,
            bw: look.treatment == Treatment::Bw,
            curves: [curve(&look.curve.master), curve(&look.curve.red), curve(&look.curve.green), curve(&look.curve.blue)],
            vignette_style,
            supports_amount,
        }
    }

    /// Its content as plain data ([`LookParts`]): what crosses to a render worker, which has no session to build it
    /// from. [`Look::from_parts`] gives the same look back.
    pub fn parts(&self) -> LookParts {
        LookParts {
            deltas: self.deltas.iter().map(|(id, d)| ((*id).to_string(), *d)).collect(),
            bw: self.bw,
            curves: self.curves.clone(),
            vignette_style: self.vignette_style,
            supports_amount: self.supports_amount,
        }
    }

    /// The look [`Look::parts`] was taken from (a control id this build doesn't know is left out).
    pub fn from_parts(p: LookParts) -> Look {
        let deltas = p
            .deltas
            .iter()
            .filter_map(|(id, d)| controls::CONTROLS.iter().find(|c| c.id == id.as_str() && look_section(c)).map(|c| (c.id, *d)))
            .collect();
        Look { deltas, bw: p.bw, curves: p.curves, vignette_style: p.vignette_style, supports_amount: p.supports_amount }
    }

    /// Whether the look changes a render at profile Amount `amount` (0–200 %): it has something to apply, and the
    /// Amount applies it ([`effective`]: a look without an Amount applies fully at any).
    pub fn applies_at(&self, amount: f64) -> bool {
        !self.is_empty() && (!self.supports_amount || (amount / 100.0).clamp(0.0, 2.0) > 0.0)
    }

    /// Whether the Amount scales the look (a profile that doesn't support it always applies fully).
    pub fn supports_amount(&self) -> bool {
        self.supports_amount
    }

    /// Whether the look changed a render at strength `k` (the fraction its profile applies it at:
    /// [`crate::imported::ImportedProfile::look_strength`]): `k` is above 0 and something of it is in the resolved
    /// settings. `look_applied` is what the resolution put in them ([`resolve`], [`crate::Plan::profile_look_applied`]):
    /// a look whose only part is a point curve the photo has one of its own of (which stays: [`Self::apply`]) applied
    /// nothing, and that can't be read from the resolved curve (the photo's own can equal the look's).
    pub fn applied_to(&self, look_applied: bool, k: f64) -> bool {
        if self.is_empty() || k.is_nan() || k <= 0.0 {
            return false;
        }
        !self.deltas.is_empty() || self.bw || self.vignette_style.is_some() || look_applied
    }

    /// Whether the look changes anything.
    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty() && !self.bw && self.curves.iter().all(Option::is_none) && self.vignette_style.is_none()
    }

    /// The look at full strength over the default settings: what of a profile's settings it
    /// carries (compare with them to find what it leaves out).
    pub fn at_full(&self) -> DevelopSettings {
        let mut d = DevelopSettings::default();
        let _ = self.apply(&mut d, 1.0);
        d
    }

    /// A fingerprint of the look's content (stable across runs: the same look gives the same
    /// number), for render cache keys.
    pub fn fingerprint(&self) -> u64 {
        let mut h = crate::imported::Fnv::new();
        h.str("look");
        for (id, d) in &self.deltas {
            h.str(id).f64(*d);
        }
        h.u64(u64::from(self.bw));
        for c in &self.curves {
            match c {
                Some(c) => {
                    h.u64(c.len() as u64);
                    for p in c {
                        h.f64(p.x).f64(p.y);
                    }
                }
                None => {
                    h.u64(u64::MAX);
                }
            }
        }
        h.u64(self.vignette_style.map_or(0, |s| s as u64 + 1)).u64(u64::from(self.supports_amount));
        h.finish()
    }

    /// `s` with this look applied at `k` (the Amount as a fraction, 0–2). Returns whether it put anything in them: a
    /// slider, black and white, a vignette style, or a point curve where the photo had none of its own.
    fn apply(&self, s: &mut DevelopSettings, k: f64) -> bool {
        let mut applied = !self.deltas.is_empty() || self.bw || self.vignette_style.is_some();
        for (id, d) in self.deltas.iter().filter(|(id, _)| !is_wheel(id)) {
            if let Some(v) = controls::get(s, id) {
                controls::set(s, id, v + d * k);
            }
        }
        // (a wheel's hue is an angle: scaled with the rest, blue shadows at Amount 200 were pink ones)
        let g = &mut s.grading;
        for (name, w) in [("shadows", &mut g.shadows), ("midtones", &mut g.midtones), ("highlights", &mut g.highlights), ("global", &mut g.global)] {
            let [hue, sat, lum] = WHEEL.map(|part| {
                let own = |id: &str| id.strip_prefix("grading.").and_then(|r| r.strip_suffix(part)) == Some(name);
                self.deltas.iter().find(|(id, _)| own(id)).map_or(0.0, |(_, d)| *d)
            });
            if hue != 0.0 || sat != 0.0 || lum != 0.0 {
                wheel(w, hue, sat, lum, k);
            }
        }
        if self.bw {
            s.treatment = Treatment::Bw;
        }
        if let Some(style) = self.vignette_style {
            s.vignette.style = style;
        }
        // a curve the photo has of its own stays: two point curves don't add up
        let mine = [&mut s.curve.master, &mut s.curve.red, &mut s.curve.green, &mut s.curve.blue];
        for (theirs, mine) in self.curves.iter().zip(mine) {
            if let Some(c) = theirs
                && identity(mine)
            {
                *mine = scaled(c, k);
                applied = true;
            }
        }
        applied
    }
}

/// A look's point curve `c` at `k` (the Amount as a fraction, 0–2): each point moved that far from the diagonal.
fn scaled(c: &[Point], k: f64) -> Vec<Point> {
    c.iter().map(|p| Point::new(p.x, (p.x + (p.y - p.x) * k).clamp(0.0, 1.0))).collect()
}

/// The settings the pipeline actually renders: user settings plus the profile's look (an imported
/// profile's from `info`'s snapshot of the session's imported profiles). See [`resolve`] for whether the look put
/// anything in them.
pub fn effective<'a>(s: &'a DevelopSettings, info: &crate::SourceInfo) -> Cow<'a, DevelopSettings> {
    resolve(s, info).0
}

/// [`effective`], and whether the profile's imported look put something of its own in the settings ([`Look::apply`]).
/// That is render-only state of this resolution, so it is returned beside the settings (and kept on
/// [`crate::Plan::profile_look_applied`]), never stored in them: settings a photo holds, saves, copies or syncs
/// can't carry it.
pub fn resolve<'a>(s: &'a DevelopSettings, info: &crate::SourceInfo) -> (Cow<'a, DevelopSettings>, bool) {
    let out = built_in(s);
    let Some(p) = info.profiles.get(&s.profile.id) else {
        return (out, false);
    };
    // (the strength whether the profile changes a render is judged by too: [`crate::imported::ImportedProfile::applies_at`])
    let k = p.look_strength(s.profile.amount);
    let Some(look) = p.look.as_ref().filter(|_| k > 0.0) else {
        return (out, false);
    };
    let mut out = out.into_owned();
    // (what the look put in, recorded where it is applied: see `Look::applied_to`)
    let applied = look.apply(&mut out, k);
    (Cow::Owned(out), applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_is_borrowed_and_others_change_things() {
        let s = DevelopSettings::default();
        assert!(matches!(built_in(&s), Cow::Borrowed(_)));
        for id in LOOK_IDS {
            let mut t = s.clone();
            t.profile.id = (*id).into();
            assert_ne!(*built_in(&t), t, "{id}");
            t.profile.amount = 0.0;
            assert_eq!(*built_in(&t), t, "{id} at 0%");
        }
    }

    #[test]
    fn looks_scale_with_amount_and_never_add_grain() {
        let mut s = DevelopSettings::default();
        s.light.contrast = 5.0;
        for id in LOOK_IDS {
            s.profile.id = (*id).into();
            let at = |a: f64| {
                let mut t = s.clone();
                t.profile.amount = a;
                built_in(&t).into_owned()
            };
            let (half, full, double) = (at(50.0), at(100.0), at(200.0));
            // slider deltas are linear in the amount
            let d = |e: &DevelopSettings| e.light.contrast - s.light.contrast;
            assert!((d(&full) - 2.0 * d(&half)).abs() < 1e-9, "{id}");
            assert!((d(&double) - 2.0 * d(&full)).abs() < 1e-9, "{id}");
            // wheels and point-curve fades grow with the amount
            let lift = |e: &DevelopSettings| e.curve.master.first().map_or(0.0, |p| p.y);
            for (a, b) in [(&half, &full), (&full, &double)] {
                assert!(a.grading.shadows.sat <= b.grading.shadows.sat + 1e-9, "{id}");
                assert!(a.grading.highlights.sat <= b.grading.highlights.sat + 1e-9, "{id}");
                assert!(lift(a) <= lift(b) + 1e-9, "{id}");
            }
            if lift(&full) > 0.0 {
                assert!((lift(&full) - 2.0 * lift(&half)).abs() < 1e-9, "{id}");
            }
            assert_eq!(full.grain, s.grain, "{id} adds no grain");
            assert_eq!(full.profile, s.profile, "{id}");
        }
    }

    #[test]
    fn wheels_and_fades_compose_with_user_settings() {
        let mut s = DevelopSettings::default();
        s.grading.shadows = Wheel { hue: 195.0, sat: 10.0, lum: 0.0 };
        s.curve.master = vec![Point::new(0.0, 0.0), Point::new(0.5, 0.6), Point::new(1.0, 1.0)];
        s.profile.id = "lc.cine.teal-amber".into();
        let e = built_in(&s);
        assert!((e.grading.shadows.hue - 195.0).abs() < 1e-6 && (e.grading.shadows.sat - 40.0).abs() < 1e-6, "{:?}", e.grading.shadows);
        assert_eq!(e.curve.master, s.curve.master, "no fade in this look: the user's curve stays");
        s.profile.id = "lc.muted.matte-soft".into();
        let e = built_in(&s);
        assert_eq!(e.curve.master.len(), 3, "user points kept");
        let ys: Vec<f64> = e.curve.master.iter().map(|p| p.y).collect();
        for (y, want) in ys.iter().zip([0.08, 0.08 + 0.6 * 0.88, 0.96]) {
            assert!((y - want).abs() < 1e-9, "{ys:?}");
        }
    }

    /// Whether a look applied is reported by the resolution, beside the settings: the resolved settings stay plain
    /// settings that save and load unchanged. Before, the flag lived on `DevelopSettings` (never serialized), so
    /// resolved settings that went through saving came back different from what was rendered.
    #[test]
    fn whether_a_look_applied_is_reported_beside_the_settings_not_in_them() {
        let mut l = DevelopSettings::default();
        l.light.contrast = 30.0;
        let mut info = crate::SourceInfo::default();
        info.profiles.set("test:look-flag", crate::imported::Registration { look: Some(Look::new(&l, true)), ..Default::default() });
        let mut s = DevelopSettings::default();
        s.profile.id = "test:look-flag".into();
        s.profile.amount = 100.0;
        let (once, applied) = resolve(&s, &info);
        let once = once.into_owned();
        assert!(applied, "the look applies at 100");
        let json = serde_json::to_string(&once).unwrap();
        assert!(!json.contains("look_applied"), "{json}");
        let back: DevelopSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, once, "resolved settings save and load unchanged");
        let mut other = once.clone();
        other.profile.amount = 0.0;
        assert!(!resolve(&other, &info).1, "Amount 0: no look applies");
        other.profile.id = "lc.color".into();
        other.profile.amount = 100.0;
        assert!(!resolve(&other, &info).1, "a profile without a look");
        assert!(resolve(&once, &info).1, "a look that applies again says so again");
    }

    #[test]
    fn a_registered_look_adds_to_the_sliders_at_the_amount() {
        let mut l = DevelopSettings::default();
        l.light.contrast = 30.0;
        l.color.saturation = -40.0;
        l.wb.temp = 3000.0; // never part of a look
        l.curve.master = vec![Point::new(0.0, 0.1), Point::new(1.0, 1.0)];
        let info = |look: Look| {
            let mut info = crate::SourceInfo::default();
            info.profiles.set("test:look-amount", crate::imported::Registration { look: Some(look), ..Default::default() });
            info
        };
        let with = info(Look::new(&l, true));
        let mut s = DevelopSettings::default();
        s.profile.id = "test:look-amount".into();
        s.light.contrast = 80.0;
        for (amount, contrast, sat, y0) in [(0.0, 80.0, 0.0, None), (50.0, 95.0, -20.0, Some(0.05)), (200.0, 100.0, -80.0, Some(0.2))] {
            s.profile.amount = amount;
            let e = effective(&s, &with);
            assert_eq!((e.light.contrast, e.color.saturation, e.wb.temp), (contrast, sat, s.wb.temp), "{amount}");
            let y = e.curve.master.first().map(|p| p.y);
            assert!(y.zip(y0).map_or(y0.is_none() && identity(&e.curve.master), |(a, b)| (a - b).abs() < 1e-9), "{amount}: {y:?}");
        }
        // a photo curve of three points on the diagonal is the identity to the renderer, and so to the look: the look's
        // curve applies (before, only two points counted, and the photo's do-nothing curve kept the look's off)
        s.profile.amount = 100.0;
        s.curve.master = vec![Point::new(0.0, 0.0), Point::new(0.5, 0.5), Point::new(1.0, 1.0)];
        assert_eq!(effective(&s, &with).curve.master.first().map(|p| p.y), Some(0.1), "the look's curve applies");
        s.curve.master.clear();
        // and a look whose curve is three points on the diagonal has no curve of its own
        let mut flat = l.clone();
        flat.curve.master = vec![Point::new(0.0, 0.0), Point::new(0.5, 0.5), Point::new(1.0, 1.0)];
        assert_eq!(Look::new(&flat, true).curves[0], None);
        // a tint keeps its hue at every Amount, and adds to the photo's own as a built-in look's does
        let mut tint = DevelopSettings::default();
        tint.grading.shadows = Wheel { hue: 210.0, sat: 30.0, lum: 0.0 };
        let tinted = info(Look::new(&tint, true));
        for (amount, sat) in [(50.0, 15.0), (100.0, 30.0), (200.0, 60.0)] {
            s.profile.amount = amount;
            assert_eq!(effective(&s, &tinted).grading.shadows, Wheel { hue: 210.0, sat, lum: 0.0 }, "{amount}");
        }
        s.profile.amount = 100.0;
        s.grading.shadows = Wheel { hue: 210.0, sat: 10.0, lum: 5.0 };
        let both = effective(&s, &tinted).grading.shadows;
        assert!((both.hue - 210.0).abs() < 1e-9 && (both.sat - 40.0).abs() < 1e-9 && both.lum == 5.0, "{both:?}");
        s.grading.shadows = Wheel::default();
        // a look without Amount applies fully
        let fixed = info(Look::new(&l, false));
        s.profile.amount = 0.0;
        assert_eq!(effective(&s, &fixed).color.saturation, -40.0);
        assert!(matches!(effective(&s, &crate::SourceInfo::default()), Cow::Borrowed(_)), "a render without it: nothing");
    }
}
