//! Convert FilmNegative settings: omitted while default, read leniently, kept in range, and copied
//! with what belongs to one scan (its measurement too).

use serde_json::json;

use crate::presets::{Preset, SettingsGroup, extract_groups};
use crate::*;

fn on() -> DevelopSettings {
    let mut s = DevelopSettings::default();
    s.film_negative.enabled = true;
    s.film_negative.preset = "Portra 400".into();
    s.film_negative.base = Some([0.6, 0.35, 0.15]);
    s.film_negative.gray = Some([0.4, 0.4, 0.4]);
    s.film_negative.measured = Some(NegativeMeasurement { base: [0.6, 0.35, 0.15], black: [0.1; 3], white: [0.9; 3], balance: [1.0; 3] });
    s
}

#[test]
fn a_default_negative_is_not_written_and_keeps_the_hash() {
    let s = DevelopSettings::default();
    assert!(s.to_json().get("film_negative").is_none());
    let mut t = s.clone();
    t.film_negative.enabled = true;
    assert_ne!(s.hash64(), t.hash64());
}

#[test]
fn a_negative_round_trips() {
    let s = on();
    assert_eq!(DevelopSettings::from_json(&s.to_json()).unwrap(), s);
}

#[test]
fn a_partial_negative_takes_the_defaults_of_the_rest() {
    let s = DevelopSettings::from_json(&json!({"film_negative": {"enabled": true}})).unwrap();
    assert!(s.film_negative.enabled);
    assert_eq!((s.film_negative.range, s.film_negative.preset.as_str()), (3.0, "Standard"));
}

#[test]
fn untrusted_values_are_kept_in_range() {
    let mut v = on().to_json();
    v["film_negative"]["range"] = json!(99.0);
    v["film_negative"]["exposure"] = json!(-40.0);
    v["film_negative"]["base"] = json!([5.0, -1.0, 0.5]);
    v["film_negative"]["measured"]["balance"] = json!([100.0, 0.0, 1.0]);
    let n = DevelopSettings::from_untrusted_json(&v).unwrap().film_negative;
    assert_eq!((n.range, n.exposure), (10.0, -5.0));
    assert_eq!(n.base, Some([1.0, 0.0, 0.5]));
    assert_eq!(n.measured.unwrap().balance, [2.5, 0.4, 1.0]);
}

#[test]
fn a_measurement_without_a_balance_has_none() {
    let s = DevelopSettings::from_json(
        &json!({"film_negative": {"measured": {"base": [0.6, 0.4, 0.2], "black": [0.5, 0.5, 0.5], "white": [0.1, 0.1, 0.1]}}}),
    )
    .unwrap();
    assert_eq!(s.film_negative.measured.unwrap().balance, [1.0; 3]);
    assert_eq!(s.film_negative.sanitized().measured.unwrap().balance, [1.0; 3]);
}

#[test]
fn not_a_number_becomes_the_default() {
    let n = FilmNegative { range: f64::NAN, contrast: f64::INFINITY, gray: Some([f64::NAN, 0.5, 2.0]), ..FilmNegative::default() }.sanitized();
    assert_eq!((n.range, n.contrast, n.gray), (3.0, 0.0, Some([0.0, 0.5, 1.0])));
}

#[test]
fn the_sanitized_ranges_are_the_controls_ranges() {
    for c in controls::CONTROLS.iter().filter(|c| c.id.starts_with("filmNegative.")) {
        let mut s = DevelopSettings::default();
        for v in [c.min - 1e3, c.max + 1e3, f64::NAN] {
            controls::set(&mut s, c.id, v);
            let back = FilmNegative { ..s.film_negative.clone() }.sanitized();
            assert_eq!(controls::get(&back.into_settings(), c.id), controls::get(&s, c.id), "{}", c.id);
        }
        assert_eq!(controls::get(&DevelopSettings::default(), c.id), Some(c.default), "{} default", c.id);
    }
}

#[test]
fn copying_the_group_carries_the_measurement_to_the_rest_of_a_roll() {
    let copied = extract_groups(&on(), &[SettingsGroup::ConvertNegative, SettingsGroup::NegativeMeasurement]);
    let n = &copied["film_negative"];
    assert_eq!(n["preset"], json!("Portra 400"));
    for k in ["base", "gray", "measured"] {
        assert!(n.get(k).is_some(), "{k} is copied");
    }
}

impl FilmNegative {
    fn into_settings(self) -> DevelopSettings {
        DevelopSettings { film_negative: self, ..DevelopSettings::default() }
    }
}

#[test]
fn resetting_the_section_switches_the_whole_conversion_off() {
    let mut s = on();
    s.film_negative.exposure = 2.0;
    s.reset_section(controls::Section::FilmNegative);
    assert_eq!(s.film_negative, FilmNegative::default());
}

#[test]
fn a_copy_states_the_conversion_even_when_it_is_off_or_has_no_picks() {
    // from a photo that is not a negative: the destination's conversion goes off
    let off = extract_groups(&DevelopSettings::default(), &[SettingsGroup::ConvertNegative, SettingsGroup::NegativeMeasurement]);
    assert_eq!(on().merged(&off).unwrap().film_negative, FilmNegative::default());
    // from a conversion without picks: the destination's picks go
    let mut plain = on();
    plain.film_negative.base = None;
    plain.film_negative.gray = None;
    let copied = extract_groups(&plain, &[SettingsGroup::ConvertNegative, SettingsGroup::NegativeMeasurement]);
    let pasted = on().merged(&copied).unwrap().film_negative;
    assert_eq!((pasted.base, pasted.gray), (None, None));
    assert_eq!(pasted.measured, plain.film_negative.measured);
    // stored JSON stays compact
    assert!(DevelopSettings::default().to_json().get("film_negative").is_none());
}

#[test]
fn a_preset_from_a_photo_that_is_not_a_negative_leaves_a_conversion_alone() {
    let mut plain = DevelopSettings::default();
    plain.light.exposure = 1.0;
    let groups = SettingsGroup::default_copy();
    let out = Preset::from_settings("p", "P", "User", &plain, &groups).apply(&on(), 1.0);
    assert_eq!(out.film_negative, on().film_negative);
    assert_eq!(out.light.exposure, 1.0);
    // one made from a negative carries its conversion
    let out = Preset::from_settings("q", "Q", "User", &on(), &groups).apply(&DevelopSettings::default(), 1.0);
    assert_eq!(out.film_negative, on().film_negative);
}

#[test]
fn a_partial_measurement_replaces_the_photos_whole() {
    let s = on();
    let merged = |m: serde_json::Value| s.merged(&json!({"film_negative": {"measured": m}})).unwrap().film_negative.measured;
    // a measurement that leaves a level out is none, not the photo's old levels or zeros
    assert_eq!(merged(json!({"base": [0.6, 0.5, 0.4]})), None);
    assert_eq!(merged(json!({})), None);
    // a missing balance is none, and the rest replaces the photo's measurement whole
    let m = merged(json!({"base": [0.6, 0.5, 0.4], "black": [0.5, 0.4, 0.3], "white": [0.0, 0.1, 0.2]})).unwrap();
    assert_eq!((m.base, m.black, m.white, m.balance), ([0.6, 0.5, 0.4], [0.5, 0.4, 0.3], [0.0, 0.1, 0.2], [1.0; 3]));
    assert_eq!(merged(json!(null)), None);
}

#[test]
fn the_default_measure_balance_is_not_written_and_a_scene_one_round_trips() {
    // neutral is the default: a stored conversion keeps its JSON, and so its hash and caches
    let neutral = on();
    assert!(neutral.film_negative.measure_neutral);
    assert!(neutral.to_json()["film_negative"].get("measure_neutral").is_none());
    let mut scene = neutral.clone();
    scene.film_negative.measure_neutral = false;
    assert_eq!(scene.to_json()["film_negative"]["measure_neutral"], json!(false));
    assert_ne!(scene.hash64(), neutral.hash64());
    assert_eq!(DevelopSettings::from_json(&scene.to_json()).unwrap(), scene);
    // a file that predates the choice reads as neutral
    let old = DevelopSettings::from_json(&json!({"film_negative": {"enabled": true}})).unwrap();
    assert!(old.film_negative.measure_neutral);
}

#[test]
fn an_untrusted_measure_balance_is_a_choice_or_the_default() {
    let read = |v: serde_json::Value| {
        DevelopSettings::from_untrusted_json(&json!({"film_negative": {"enabled": true, "measure_neutral": v}}))
            .map(|s| s.film_negative.measure_neutral)
    };
    assert!(!read(json!(false)).unwrap());
    assert!(read(json!(true)).unwrap());
    // not a boolean: the settings do not read, so nothing of them is trusted
    assert!(read(json!("scene")).is_err());
    assert!(!FilmNegative { measure_neutral: false, ..FilmNegative::default() }.sanitized().measure_neutral);
}

#[test]
fn copying_the_group_carries_the_measure_balance_both_ways() {
    let mut scene = on();
    scene.film_negative.measure_neutral = false;
    let copied = extract_groups(&scene, &[SettingsGroup::ConvertNegative, SettingsGroup::NegativeMeasurement]);
    assert!(!on().merged(&copied).unwrap().film_negative.measure_neutral);
    // and a neutral source puts a scene destination back to neutral
    let copied = extract_groups(&on(), &[SettingsGroup::ConvertNegative, SettingsGroup::NegativeMeasurement]);
    assert!(scene.merged(&copied).unwrap().film_negative.measure_neutral);
}

#[test]
fn a_preset_takes_the_measure_balance_with_the_measurement() {
    let mut scene = on();
    scene.film_negative.measure_neutral = false;
    let groups = SettingsGroup::default_copy();
    let p = Preset::from_settings("p", "P", "User", &scene, &groups);
    let hi = p.apply(&on(), 1.0).film_negative;
    assert_eq!((hi.measure_neutral, hi.measured), (false, scene.film_negative.measured));
    // below half amount the photo keeps both its own
    let lo = p.apply(&on(), 0.25).film_negative;
    assert_eq!((lo.measure_neutral, lo.measured), (true, on().film_negative.measured));
}

#[test]
fn the_default_measure_border_is_not_written_and_a_stated_one_round_trips() {
    let plain = on();
    assert!(plain.to_json()["film_negative"].get("measure_border").is_none());
    let mut wide = plain.clone();
    wide.film_negative.measure_border = 0.2;
    assert_eq!(wide.to_json()["film_negative"]["measure_border"], json!(0.2));
    assert_ne!(wide.hash64(), plain.hash64());
    assert_eq!(DevelopSettings::from_json(&wide.to_json()).unwrap(), wide);
    // a file that predates the field reads as 8 %
    let old = DevelopSettings::from_json(&json!({"film_negative": {"enabled": true}})).unwrap();
    assert_eq!(old.film_negative.measure_border, DEFAULT_MEASURE_BORDER);
    // copying states it, so a photo with the default resets the target's
    assert_eq!(plain.to_json_for_merge()["film_negative"]["measure_border"], json!(DEFAULT_MEASURE_BORDER));
}

/// A measurement that comes without a border was made at the default one: merging it must not leave it with
/// the border of the photo it lands on.
#[test]
fn a_merged_measurement_without_a_border_comes_with_the_default_border() {
    let mut wide = on();
    wide.film_negative.measure_border = 0.2;
    let m = NegativeMeasurement { base: [0.7, 0.4, 0.2], black: [0.2; 3], white: [0.8; 3], balance: [1.0; 3] };
    let merged = wide.merged(&json!({"film_negative": {"measured": m}})).unwrap().film_negative;
    assert_eq!((merged.measured, merged.measure_border), (Some(m), DEFAULT_MEASURE_BORDER));
    // one that states its border keeps it, and a partial without a measurement leaves the border alone
    let stated = wide.merged(&json!({"film_negative": {"measured": m, "measure_border": 0.3}})).unwrap().film_negative;
    assert_eq!(stated.measure_border, 0.3);
    assert_eq!(wide.merged(&json!({"film_negative": {"exposure": 1.0}})).unwrap().film_negative.measure_border, 0.2);
}

#[test]
fn an_untrusted_measure_border_is_fitted_to_its_range() {
    let read = |v: serde_json::Value| {
        DevelopSettings::from_untrusted_json(&json!({"film_negative": {"enabled": true, "measure_border": v}}))
            .map(|s| s.film_negative.measure_border)
    };
    let inside = read(json!(0.3)).unwrap();
    assert_eq!(inside, 0.3, "a value in range is kept");
    let (high, low) = (read(json!(9.0)).unwrap(), read(json!(-1.0)).unwrap());
    assert!(high > inside && high < 9.0, "too wide is brought back to the widest border: {high}");
    assert!((0.0..inside).contains(&low), "negative is brought back to no border: {low}");
    assert!(read(json!("x")).is_err());
    assert_eq!(FilmNegative { measure_border: f64::NAN, ..FilmNegative::default() }.sanitized().measure_border, DEFAULT_MEASURE_BORDER);
}

#[test]
fn the_conversion_and_the_measurement_are_two_groups() {
    let (conversion, measurement) = (SettingsGroup::ConvertNegative, SettingsGroup::NegativeMeasurement);
    let keys = |g| -> Vec<String> { extract_groups(&on(), &[g])["film_negative"].as_object().unwrap().keys().cloned().collect() };
    let (c, m) = (keys(conversion), keys(measurement));
    assert!(c.iter().all(|k| !m.contains(k)), "no key in both: {c:?} {m:?}");
    assert!(c.contains(&"preset".to_string()) && c.contains(&"base".to_string()), "{c:?}");
    assert!(m.contains(&"measured".to_string()) && m.contains(&"measure_neutral".to_string()) && m.contains(&"measure_border".to_string()), "{m:?}");
    assert!(!c.contains(&"measured".to_string()));
    // together they are the whole conversion
    assert_eq!(
        on().merged(&json!({})).unwrap().film_negative,
        DevelopSettings::default().merged(&extract_groups(&on(), &[conversion, measurement])).unwrap().film_negative
    );
    // pasting the conversion keeps the photo's own measurement
    let mut target = DevelopSettings::default();
    target.film_negative.measured = Some(NegativeMeasurement { base: [0.5; 3], black: [0.2; 3], white: [0.8; 3], balance: [1.0; 3] });
    target.film_negative.measure_border = 0.2;
    let pasted = target.merged(&extract_groups(&on(), &[conversion])).unwrap().film_negative;
    assert_eq!((pasted.measured, pasted.measure_border), (target.film_negative.measured, 0.2));
    assert_eq!(pasted.preset, "Portra 400");
}

/// `negative` names this app's own density conversion ([`Negative`]), never the film-model one: the two are copied apart.
#[test]
fn the_negative_group_is_the_density_conversions_own() {
    let named: Vec<SettingsGroup> = serde_json::from_value(json!(["negative", "convertNegative", "negativeMeasurement"])).unwrap();
    assert_eq!(named, [SettingsGroup::Negative, SettingsGroup::ConvertNegative, SettingsGroup::NegativeMeasurement]);
    assert!(named.iter().all(|g| SettingsGroup::ALL.contains(g)));
    assert!(extract_groups(&on(), &[SettingsGroup::Negative]).get("film_negative").is_none());
    assert!(!SettingsGroup::default_copy().contains(&SettingsGroup::Negative));
    assert!(SettingsGroup::default_copy().contains(&SettingsGroup::ConvertNegative));
    assert!(SettingsGroup::default_copy().contains(&SettingsGroup::NegativeMeasurement));
}

/// Settings, sidecars and presets written by upstream LightCraft keep the film-model conversion under `negative`: they
/// are read as that conversion, and this app's own `negative` as itself.
#[test]
fn an_upstream_conversion_is_read_as_the_film_model_one() {
    let mut upstream = on().to_json();
    let n = upstream.as_object_mut().unwrap().remove("film_negative").unwrap();
    upstream["negative"] = n.clone();
    let read = DevelopSettings::from_json(&upstream).unwrap();
    assert_eq!((read.film_negative, read.negative), (on().film_negative, Negative::default()));
    let merged = DevelopSettings::default().merged(&json!({"negative": n})).unwrap();
    assert_eq!((merged.film_negative, merged.negative), (on().film_negative, Negative::default()));
    let own = json!({"negative": {"enabled": true, "kind": "bw", "base": [0.5, 0.4, 0.3], "range": 1.5, "contrast": 80.0}});
    let read = DevelopSettings::from_json(&own).unwrap();
    assert_eq!((read.negative.enabled, read.negative.kind, read.negative.contrast), (true, NegativeKind::Bw, 80.0));
    assert!(read.film_negative.is_default());
}

#[test]
fn a_preset_from_an_unconverted_photo_keeps_its_measurement_and_no_conversion() {
    let mut s = on();
    s.film_negative.enabled = false;
    let measured = crate::presets::preset_settings(&s, &[SettingsGroup::NegativeMeasurement]);
    let keys: Vec<&str> = measured["film_negative"].as_object().unwrap().keys().map(String::as_str).collect();
    assert!(keys.contains(&"measured") && !keys.contains(&"enabled"), "{keys:?}");
    assert!(crate::presets::preset_settings(&s, &[SettingsGroup::ConvertNegative]).get("film_negative").is_none());
}

/// The ids of the Advanced toning controls, with a value off the default for each.
const TONING: [(&str, f64); 11] = [
    ("filmNegative.separation", 20.0),
    ("filmNegative.highlightHue", 45.0),
    ("filmNegative.highlightAmount", 60.0),
    ("filmNegative.highlightReach", 70.0),
    ("filmNegative.shadowHue", 220.0),
    ("filmNegative.shadowAmount", 35.0),
    ("filmNegative.shadowReach", 10.0),
    ("filmNegative.midHue", 120.0),
    ("filmNegative.midAmount", 25.0),
    ("filmNegative.highlightRolloff", 40.0),
    ("filmNegative.shadowRolloff", 80.0),
];

#[test]
fn the_toning_controls_are_not_written_at_their_defaults_and_stated_values_round_trip() {
    let plain = on();
    let negative = plain.to_json()["film_negative"].clone();
    for (id, _) in TONING {
        let key = id.trim_start_matches("filmNegative.");
        assert!(controls::find(id).is_some(), "{id}");
        // (the JSON keys are snake case)
        assert!(
            negative.as_object().unwrap().keys().all(|k| k.replace('_', "").to_lowercase() != key.to_lowercase()),
            "{id} is written at its default"
        );
    }
    let mut s = plain.clone();
    for (id, v) in TONING {
        assert!(controls::set(&mut s, id, v), "{id}");
        assert_eq!(controls::get(&s, id), Some(v), "{id}");
    }
    assert_ne!(s.hash64(), plain.hash64());
    assert_eq!(DevelopSettings::from_json(&s.to_json()).unwrap(), s);
    // copying states them all, so a photo at the defaults resets the target's
    let copied = s.merged(&plain.to_json_for_merge()).unwrap();
    assert_eq!(copied.film_negative, plain.film_negative);
    // a file that predates them reads at the defaults
    let old = DevelopSettings::from_json(&json!({"film_negative": {"enabled": true}})).unwrap();
    assert_eq!(controls::get(&old, "filmNegative.highlightReach"), Some(30.0));
    assert_eq!(controls::get(&old, "filmNegative.separation"), Some(0.0));
}

#[test]
fn untrusted_toning_values_are_fitted_to_their_ranges() {
    let read = |k: &str, v: serde_json::Value| {
        DevelopSettings::from_untrusted_json(&json!({"film_negative": {"enabled": true, k: v}})).map(|s| s.film_negative.sanitized())
    };
    assert_eq!(read("separation", json!(900.0)).unwrap().separation, 50.0);
    // a hue goes round the circle rather than stopping at its end
    assert_eq!(read("highlight_hue", json!(9100.0)).unwrap().highlight_hue, 100.0);
    assert_eq!(read("shadow_hue", json!(400.0)).unwrap().shadow_hue, 40.0);
    assert_eq!(read("mid_hue", json!(-30.0)).unwrap().mid_hue, 330.0);
    assert_eq!(read("mid_hue", json!(360.0)).unwrap().mid_hue, 360.0);
    assert_eq!(read("shadow_amount", json!(-5.0)).unwrap().shadow_amount, 0.0);
    assert_eq!(read("shadow_reach", json!(101.0)).unwrap().shadow_reach, 100.0);
    assert_eq!(read("highlight_rolloff", json!(1e9)).unwrap().highlight_rolloff, 100.0);
    assert!(read("mid_amount", json!("x")).is_err());
    let hostile = FilmNegative { highlight_reach: f64::NAN, mid_hue: f64::INFINITY, separation: f64::NAN, ..FilmNegative::default() }.sanitized();
    assert_eq!((hostile.highlight_reach, hostile.mid_hue, hostile.separation), (30.0, 0.0, 0.0));
}
