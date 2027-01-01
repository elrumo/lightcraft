//! Presets on a video clip (`docs/video.md` → *Presets on a clip*): the variant a shipped preset or an app pack's has for
//! clips, and the grades made for clips alone.
//!
//! A look made for photos is made for one picture seen for a long time, at the size of a print. On a clip the same numbers do
//! something else: grain finer than a clip's pixels is lost to its encoder (or turned into blocks by it), Clarity, Texture and
//! Dehaze bring out what the camera's sharpening and compression left in every picture, and a slide's mount or an instant
//! print's card stands round a moving picture. So the presets that ship with the app, and its packs' looks, go on a clip as
//! their clip variant ([`variant`]). The person's own presets go on as they were saved.
//!
//! A shipped preset may say more under its `clip` key: settings that replace the variant's (`{"clip": {"glow": {"amount": 8}}}`).
//! A photo never gets them.

use lightcraft_develop::{FilmFrame, FilmKind, FilmLayer, GrainStyle, Preset};
use serde_json::{Map, Value, json};

use super::{CLIP_FILM_GROUP, is_server_preset, p};

/// The group of the grades made for clips: a native frontend offers it on clips only.
pub const CLIP_GRADE_GROUP: &str = "Grades for Clips";

/// The key of a shipped preset's own settings for clips.
pub(crate) const CLIP_KEY: &str = "clip";

/// The preset is made for clips and offered on them only: one of a clip's own groups.
pub fn is_for_clips(preset: &Preset) -> bool {
    preset.builtin && (preset.group == CLIP_FILM_GROUP || preset.group == CLIP_GRADE_GROUP)
}

/// `preset` as it goes on a clip (`clip`) or a photo: a photo never gets what is a clip's alone, and a clip gets the variant of a
/// preset made for photos that ships with the app or comes in one of its packs.
pub(crate) fn for_source(preset: &Preset, clip: bool) -> Preset {
    let mut out = preset.clone();
    let Some(settings) = out.settings.as_object_mut() else { return out };
    let own = settings.remove(CLIP_KEY);
    if !clip {
        // (a clip film preset's frame rate)
        settings.remove("video");
    } else if preset.builtin && !is_for_clips(preset) && !is_server_preset(preset) {
        variant(settings);
        if let Some(own) = own.as_ref().and_then(Value::as_object) {
            merge(settings, own);
        }
    }
    out
}

/// A film picture's width next to a still's: a movie camera's frame (Super 35, 24.9 mm) is two thirds of a still camera's
/// (36 mm) on the same film, so the film's grain and the halo round its lights are half as large again in the picture.
const MOVIE_FRAME: f64 = 36.0 / 24.9;

/// What no clip has: work on one picture's own pixels, and settings of a raw's or a file's development.
const STILLS_ONLY: [&str; 9] = ["spots", "red_eye", "deblur", "exposure_layers", "expand_fill", "enhance", "hdr", "detail", "film_negative"];

/// The clip variant of a photo preset's settings.
fn variant(s: &mut Map<String, Value>) {
    for key in STILLS_ONLY {
        s.remove(key);
    }
    if let Some(grain) = s.get_mut("grain").and_then(Value::as_object_mut) {
        let digital = grain.get("style").and_then(|v| serde_json::from_value::<GrainStyle>(v.clone()).ok()) == Some(GrainStyle::Digital);
        // (less of it: it moves, and every picture's is new to the encoder; and no finer than a clip's pixels keep)
        scale(grain, "amount", |v| v * 0.7);
        scale(grain, "size", |v| if digital { v.max(10.0) } else { (v * MOVIE_FRAME).max(18.0) }.min(100.0));
        scale(grain, "roughness", |v| v.min(75.0));
    }
    if let Some(glow) = s.get_mut("glow").and_then(Value::as_object_mut) {
        scale(glow, "spread", |v| (v * MOVIE_FRAME).min(100.0));
    }
    if let Some(effects) = s.get_mut("effects").and_then(Value::as_object_mut) {
        // (softening stays as it is: that is a look, and hides what compression left)
        for (key, k) in [("clarity", 0.4), ("texture", 0.3), ("dehaze", 0.5)] {
            scale(effects, key, |v| if v > 0.0 { v * k } else { v });
        }
    }
    if let Some(film) = s.get_mut("film").and_then(Value::as_object_mut) {
        movie_film(film);
    }
}

/// A still's film as a movie's: a strip or a Super 8 frame is the clip's own gauge, which runs; a filed carrier's edge and an
/// instant print's card are a print's and go; dust and scratches come with the gate's weave.
fn movie_film(film: &mut Map<String, Value>) {
    let frame = film.get("frame").and_then(|v| serde_json::from_value::<FilmFrame>(v.clone()).ok()).unwrap_or_default();
    if frame != FilmFrame::None {
        film.insert("frame".into(), json!(FilmFrame::None));
        film.remove("caption");
    }
    let Some(layers) = film.get_mut("layers").and_then(Value::as_array_mut) else { return };
    let mut next = layers.iter().filter_map(|l| l.get("id").and_then(Value::as_u64)).max().unwrap_or(0).min(u64::from(u32::MAX) - 2) as u32;
    let marked = layers.iter().any(|l| matches!(l.get("kind").and_then(Value::as_str), Some("dust" | "scratches")));
    let clips = layers.iter().any(|l| l.get("kind").and_then(|k| serde_json::from_value::<FilmKind>(k.clone()).ok()).is_some_and(FilmKind::is_clip));
    let mut add = |layer: FilmLayer| {
        next += 1;
        if let Ok(v) = serde_json::to_value(FilmLayer { id: next, ..layer })
            && layers.len() < lightcraft_develop::MAX_FILM_LAYERS
        {
            layers.push(v);
        }
    };
    if marked && !clips {
        add(FilmLayer { amount: 14.0, ..FilmLayer::new(0, FilmKind::Weave, 201) });
    }
    match frame {
        FilmFrame::Strip => add(FilmLayer::new(0, FilmKind::Gauge35, 202)),
        FilmFrame::Super8 => add(FilmLayer::new(0, FilmKind::Gauge8, 203)),
        FilmFrame::None | FilmFrame::Filed | FilmFrame::Instant => {}
    }
}

/// The number at `key` of `group` put through `f`; anything else there is left.
fn scale(group: &mut Map<String, Value>, key: &str, f: impl Fn(f64) -> f64) {
    if let Some(v) = group.get(key).and_then(Value::as_f64).map(f).filter(|v| v.is_finite()) {
        // (tenths, as the sliders hold)
        group.insert(key.into(), json!((v * 10.0).round() / 10.0));
    }
}

/// `own` over `s`: a group's settings one by one, anything else whole.
fn merge(s: &mut Map<String, Value>, own: &Map<String, Value>) {
    for (key, v) in own {
        match (s.get_mut(key).and_then(Value::as_object_mut), v.as_object()) {
            (Some(group), Some(more)) => group.extend(more.iter().map(|(k, v)| (k.clone(), v.clone()))),
            _ => {
                s.insert(key.clone(), v.clone());
            }
        }
    }
}

/// The grades made for clips: colour and tone alone, on the sliders anyone can go on from. Gentle on the brightest and darkest
/// light, where a clip's 8 bits show steps first; no Clarity, Texture, sharpening or grain, which a clip's encoder pays for.
pub(super) fn grades() -> Vec<Preset> {
    let wheel = |hue: f64, sat: f64| json!({"hue": hue, "sat": sat, "lum": 0.0});
    let g = CLIP_GRADE_GROUP;
    vec![
        p(
            g,
            "clip-grade-natural",
            "Clean Natural",
            json!({"light": {"contrast": 10.0, "highlights": -25.0, "shadows": 12.0, "blacks": -6.0}, "color": {"vibrance": 12.0}}),
        ),
        p(
            g,
            "clip-grade-teal-amber",
            "Teal and Amber",
            json!({"light": {"contrast": 16.0, "highlights": -20.0, "blacks": -8.0}, "color": {"vibrance": 8.0},
                "grading": {"shadows": wheel(195.0, 24.0), "midtones": wheel(30.0, 6.0), "highlights": wheel(38.0, 20.0), "blending": 60.0, "balance": 5.0},
                "mixer": {"blue": {"hue": -12.0, "sat": -10.0, "lum": 0.0}, "green": {"hue": 10.0, "sat": -18.0, "lum": 0.0}}}),
        ),
        p(
            g,
            "clip-grade-steel",
            "Cold Steel",
            json!({"light": {"contrast": 20.0, "highlights": -20.0, "blacks": -10.0}, "color": {"saturation": -18.0},
                "grading": {"shadows": wheel(218.0, 22.0), "midtones": wheel(210.0, 10.0), "highlights": wheel(200.0, 8.0), "blending": 55.0}}),
        ),
        p(
            g,
            "clip-grade-last-light",
            "Last Light",
            json!({"light": {"contrast": 8.0, "highlights": -30.0, "shadows": 14.0}, "color": {"vibrance": 14.0},
                "grading": {"shadows": wheel(20.0, 10.0), "midtones": wheel(34.0, 12.0), "highlights": wheel(42.0, 26.0), "blending": 60.0}}),
        ),
        p(
            g,
            "clip-grade-day-for-night",
            "Day for Night",
            json!({"light": {"exposure": -1.3, "contrast": 12.0, "highlights": -45.0, "whites": -25.0}, "color": {"saturation": -38.0},
                "grading": {"shadows": wheel(226.0, 36.0), "midtones": wheel(220.0, 28.0), "highlights": wheel(212.0, 16.0), "blending": 60.0},
                "vignette": {"amount": -22.0, "midpoint": 40.0, "feather": 80.0}}),
        ),
        p(
            g,
            "clip-grade-documentary",
            "Soft Documentary",
            json!({"light": {"contrast": -10.0, "highlights": -35.0, "shadows": 22.0}, "curve": {"shadows": 12.0}, "color": {"saturation": -12.0, "vibrance": 6.0},
                "grading": {"shadows": wheel(200.0, 8.0), "highlights": wheel(45.0, 8.0), "blending": 60.0}}),
        ),
        p(
            g,
            "clip-grade-deep-forest",
            "Deep Forest",
            json!({"light": {"exposure": -0.15, "contrast": 14.0, "highlights": -30.0, "blacks": -6.0},
                "grading": {"shadows": wheel(165.0, 16.0), "highlights": wheel(50.0, 10.0), "blending": 55.0},
                "mixer": {"green": {"hue": 18.0, "sat": -35.0, "lum": -14.0}, "yellow": {"hue": 8.0, "sat": -22.0, "lum": -6.0}}}),
        ),
        p(
            g,
            "clip-grade-summer",
            "Summer Print",
            json!({"light": {"exposure": 0.1, "contrast": 14.0, "highlights": -20.0, "shadows": 10.0}, "color": {"vibrance": 28.0},
                "grading": {"highlights": wheel(44.0, 10.0), "blending": 50.0},
                "mixer": {"aqua": {"hue": 0.0, "sat": 12.0, "lum": -6.0}, "blue": {"hue": -6.0, "sat": 10.0, "lum": -8.0}}}),
        ),
        p(
            g,
            "clip-grade-neon",
            "Neon City",
            json!({"light": {"contrast": 18.0, "highlights": -25.0, "blacks": -10.0}, "color": {"vibrance": 18.0},
                "grading": {"shadows": wheel(238.0, 26.0), "midtones": wheel(310.0, 8.0), "highlights": wheel(330.0, 12.0), "blending": 55.0}}),
        ),
        p(
            g,
            "clip-grade-mono",
            "Quiet Monochrome",
            json!({"treatment": "bw", "light": {"contrast": 22.0, "highlights": -20.0, "shadows": 8.0, "blacks": -10.0}, "bw_mix": {"orange": 10.0, "blue": -18.0}}),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use lightcraft_develop::DevelopSettings;

    use super::*;
    use crate::presets::builtin;

    fn pack(settings: Value) -> Preset {
        Preset { id: "lbpack.one".into(), name: "One".into(), group: "Pack".into(), settings, favorite: false, builtin: true }
    }

    /// A pack's photo look goes on a clip with grain its pixels can hold, less of what compression makes ugly and its table as it is.
    #[test]
    fn a_shipped_look_has_a_variant_for_clips() {
        let look = pack(json!({
            "profile": {"id": "lut:pack-x", "amount": 100.0}, "grain": {"style": "realistic", "amount": 20, "size": 15, "roughness": 100},
            "glow": {"style": "halation", "amount": 2, "range": 40, "spread": 8}, "effects": {"clarity": 30.0, "texture": -10.0}, "detail": {"sharpen_amount": 60}
        }));
        let clip = for_source(&look, true).settings;
        assert_eq!(clip["profile"], look.settings["profile"]);
        assert_eq!(clip["grain"], json!({"style": "realistic", "amount": 14.0, "size": 21.7, "roughness": 75.0}));
        assert_eq!((&clip["glow"]["amount"], &clip["glow"]["spread"]), (&json!(2), &json!(11.6)));
        assert_eq!(clip["effects"], json!({"clarity": 12.0, "texture": -10.0}));
        assert!(clip.get("detail").is_none(), "a photo's sharpening");
        assert_eq!(for_source(&look, false).settings, look.settings, "a photo gets the look as it is");
    }

    /// The person's own presets, a sync server's and the clip groups' go on a clip as they are.
    #[test]
    fn what_is_not_a_photo_look_of_the_apps_goes_on_as_it_is() {
        let settings = json!({"grain": {"amount": 20.0, "size": 3.0}, "effects": {"clarity": 30.0}});
        let own = Preset { builtin: false, ..pack(settings.clone()) };
        assert_eq!(for_source(&own, true).settings, settings);
        let server = Preset { id: format!("{}one", crate::presets::SERVER_PREFIX), ..pack(settings.clone()) };
        assert_eq!(for_source(&server, true).settings, settings);
        for preset in builtin().iter().filter(|p| is_for_clips(p)) {
            assert_eq!(for_source(preset, true).settings, preset.settings, "{}", preset.id);
        }
    }

    /// What a preset says under `clip` is a clip's alone, over its variant.
    #[test]
    fn a_presets_own_clip_settings_are_a_clips_alone() {
        let look =
            pack(json!({"grain": {"amount": 40, "size": 30}, "clip": {"grain": {"amount": 12}, "vignette": {"amount": -10}}, "video": {"fps": 24}}));
        let clip = for_source(&look, true).settings;
        assert_eq!(clip, json!({"grain": {"amount": 12, "size": 43.4}, "vignette": {"amount": -10}, "video": {"fps": 24}}));
        assert_eq!(for_source(&look, false).settings, json!({"grain": {"amount": 40, "size": 30}}));
        let own = Preset { builtin: false, ..look };
        assert!(for_source(&own, true).settings.get("clip").is_none());
    }

    /// A still's frame is a movie's on a clip: the film it is on runs past, a print's border goes.
    #[test]
    fn a_stills_frame_becomes_the_clips_film() {
        let kinds = |frame: &str, layers: Value| -> (String, Vec<FilmKind>, Vec<u32>) {
            let preset = pack(json!({"film": {"frame": frame, "frame_tone": "dark", "layers": layers}}));
            let film = for_source(&preset, true).apply(&DevelopSettings::default(), 1.0).film;
            (
                serde_json::to_value(film.frame).unwrap().as_str().unwrap().into(),
                film.layers.iter().map(|l| l.kind).collect(),
                film.layers.iter().map(|l| l.id).collect(),
            )
        };
        let dust = || json!([{"id": 4, "kind": "dust", "seed": 9, "amount": 20.0}]);
        assert_eq!(kinds("strip", dust()), ("none".into(), vec![FilmKind::Dust, FilmKind::Weave, FilmKind::Gauge35], vec![4, 5, 6]));
        assert_eq!(kinds("super8", json!([])), ("none".into(), vec![FilmKind::Gauge8], vec![1]));
        assert_eq!(kinds("instant", json!([])), ("none".into(), vec![], vec![]));
        assert_eq!(kinds("none", json!([{"id": 1, "kind": "leak", "seed": 9}])), ("none".into(), vec![FilmKind::Leak], vec![1]));
    }

    /// Odd settings (a file's, a newer app's) come through without a panic.
    #[test]
    fn odd_settings_pass() {
        for odd in [
            json!(null),
            json!([1]),
            json!({"grain": 3, "glow": [], "effects": {"clarity": "x"}, "film": {"frame": 7, "layers": [1, {"id": 1e300}, {"id": 18446744073709551615u64, "kind": "dust"}]}}),
            json!({"film": {"frame": "strip", "layers": null}, "clip": 5}),
        ] {
            let _ = for_source(&pack(odd.clone()), true);
            let _ = for_source(&pack(odd), false);
        }
    }

    /// Every shipped preset's variant is settings the engine takes, and each grade does something and carries nothing a clip's encoder pays for.
    #[test]
    fn every_variant_applies_and_the_grades_are_colour_and_tone() {
        let base = DevelopSettings::default();
        for preset in builtin() {
            let (out, fallbacks) = for_source(&preset, true).apply_on_reporting(&base, &base, 1.0);
            assert!(!fallbacks.merge_failed && fallbacks.masks_skipped == 0, "{}", preset.id);
            assert!(
                out != base || preset.settings.get("film").is_some() || preset.settings.get("detail").is_some(),
                "{} does nothing on a clip",
                preset.id
            );
        }
        let grades = grades();
        assert!(grades.len() >= 8);
        for preset in grades {
            assert!(is_for_clips(&preset), "{}", preset.id);
            let out = preset.apply(&base, 1.0);
            assert!(out.grain == base.grain && out.effects == base.effects && out.detail == base.detail && out.video.is_none(), "{}", preset.id);
            assert_ne!(preset.apply(&base, 0.5), out, "{} has an amount", preset.id);
        }
    }
}
