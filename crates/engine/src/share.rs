//! Share payloads: a photo's edits, or presets, as a small piece of JSON that goes to a link or a QR code and comes
//! back on another device (`docs/sharing.md`).
//!
//! The payload is a `.lcpreset` file ([`crate::presets::PresetFile`]) with one extra top-level object,
//! `share: {kind: "edit" | "preset", author?}`, so an app that knows nothing of sharing still reads it as a preset
//! file. It never holds a photo, a file name, a place or anything else of the library: only develop settings, and of
//! those only the groups that mean something on another photo (not the crop, the local masks, the Remove spots, red
//! eye, the depth map, Lens Blur or the Upright correction, and not an Instant frame's caption or sketch).
//!
//! Nothing that arrives is trusted: [`decode`] bounds the size, the preset count, every text and the nesting, refuses
//! a document that is not a share, keeps only the shareable groups and brings every number into its control's range
//! by merging the settings over the defaults ([`DevelopSettings::merged`]) and reading the named leaves back.

use lightcraft_develop::{DevelopSettings, Preset, SettingsGroup, extract_groups};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::presets::{LCPRESET_FORMAT, slug};

/// The largest payload that is sent or accepted, in bytes.
pub const MAX_BYTES: usize = 64 * 1024;
/// The most presets in one share.
pub const MAX_PRESETS: usize = 20;
/// The longest name, author and group, in characters.
pub const MAX_NAME: usize = 80;
pub const MAX_AUTHOR: usize = 60;
/// The longest text value inside the settings (a profile id, a font id…), in characters.
const MAX_TEXT: usize = 256;
/// The group a shared preset goes into when it brings none.
pub const SHARED_GROUP: &str = "Shared";

/// What is shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The develop settings of one photo (the groups the person ticked).
    Edit,
    /// One or more presets or looks.
    Preset,
}

/// A decoded, checked share.
#[derive(Clone, Debug, PartialEq)]
pub struct Shared {
    pub kind: Kind,
    pub author: Option<String>,
    /// Each preset's settings are cleaned (see [`clean_settings`]); never built in, never a favourite.
    pub presets: Vec<Preset>,
    /// The shareable groups any preset touches.
    pub groups: Vec<SettingsGroup>,
    /// Top-level settings keys the share named that are not shared (and were dropped).
    pub dropped: Vec<String>,
    /// The size of the payload.
    pub bytes: usize,
}

/// The groups that can be shared: everything but what belongs to one picture or one camera body's geometry.
pub fn shareable_groups() -> Vec<SettingsGroup> {
    SettingsGroup::ALL.into_iter().filter(|g| is_shareable(*g)).collect()
}

fn is_shareable(g: SettingsGroup) -> bool {
    !matches!(
        g,
        SettingsGroup::Crop
            | SettingsGroup::Masks
            | SettingsGroup::Spots
            | SettingsGroup::RedEye
            | SettingsGroup::DepthMap
            | SettingsGroup::LensBlur
            | SettingsGroup::Geometry
            | SettingsGroup::Negative
            | SettingsGroup::ConvertNegative
            | SettingsGroup::NegativeMeasurement
    )
}

/// The groups a share ticks at first: what Copy Settings ticks, without the white balance (a white balance is of one
/// shot, a look is not).
pub fn default_groups() -> Vec<SettingsGroup> {
    SettingsGroup::default_copy().into_iter().filter(|g| is_shareable(*g) && *g != SettingsGroup::WhiteBalance).collect()
}

/// `text` without control characters, trimmed, at most `max` characters.
pub fn clean_text(text: &str, max: usize) -> String {
    let kept: String = text.chars().filter(|c| !c.is_control()).collect();
    kept.trim().chars().take(max).collect()
}

fn group_of(key: &str) -> Option<SettingsGroup> {
    shareable_groups().into_iter().find(|g| g.keys().contains(&key))
}

/// Settings `partial` (a JSON object of develop settings) as it is shared: only the shareable groups, no caption,
/// every value in range. Returns the cleaned settings, the groups they hold and the top-level keys left out.
pub fn clean_settings(partial: &Value) -> Result<(Value, Vec<SettingsGroup>, Vec<String>), String> {
    let Value::Object(map) = partial else {
        return Err("the settings are not an object".into());
    };
    let (mut kept, mut dropped) = (Map::new(), Vec::new());
    for (key, value) in map {
        if group_of(key).is_some() {
            kept.insert(key.clone(), value.clone());
        } else {
            dropped.push(key.clone());
        }
    }
    // (an Instant frame's words and sketch are a person's own: never shared)
    if let Some(film) = kept.get_mut("film").and_then(Value::as_object_mut) {
        film.remove("caption");
    }
    // (the Upright correction a photo solved is of that photo)
    let kept = Value::Object(kept);
    let merged = DevelopSettings::default().merged(&kept).map_err(|e| format!("the settings are not valid: {e}"))?;
    let full = merged.to_json_full();
    let out = read_back(&kept, &full, 0)?;
    let out = if out.as_object().is_some_and(Map::is_empty) { return Err("there is nothing to share in these settings".into()) } else { out };
    let groups: Vec<SettingsGroup> = shareable_groups().into_iter().filter(|g| g.keys().iter().any(|k| out.get(*k).is_some())).collect();
    dropped.sort();
    Ok((out, groups, dropped))
}

/// The leaves `named` has, with the values `full` (the same settings merged, so in range) holds there. A leaf `full`
/// does not have is left out; a text longer than [`MAX_TEXT`] is refused.
fn read_back(named: &Value, full: &Value, depth: usize) -> Result<Value, String> {
    if depth > 24 {
        return Err("the settings are nested too deeply".into());
    }
    match (named, full) {
        (Value::Object(n), Value::Object(f)) => {
            let mut out = Map::new();
            for (k, nv) in n {
                if let Some(fv) = f.get(k) {
                    out.insert(k.clone(), read_back(nv, fv, depth + 1)?);
                }
            }
            Ok(Value::Object(out))
        }
        (_, leaf) => {
            check_texts(leaf, 0)?;
            Ok(leaf.clone())
        }
    }
}

fn check_texts(v: &Value, depth: usize) -> Result<(), String> {
    if depth > 24 {
        return Err("the settings are nested too deeply".into());
    }
    match v {
        Value::String(s) if s.chars().count() > MAX_TEXT => Err("a value in the settings is too long".into()),
        Value::Array(a) => a.iter().try_for_each(|x| check_texts(x, depth + 1)),
        Value::Object(o) => o.values().try_for_each(|x| check_texts(x, depth + 1)),
        _ => Ok(()),
    }
}

fn payload(kind: Kind, author: Option<&str>, presets: Vec<Preset>) -> Result<String, String> {
    let author = author.map(|a| clean_text(a, MAX_AUTHOR)).filter(|a| !a.is_empty());
    let mut share = json!({"kind": kind});
    if let (Some(a), Some(o)) = (author, share.as_object_mut()) {
        o.insert("author".into(), Value::String(a));
    }
    let doc = json!({"format": LCPRESET_FORMAT, "version": 1, "share": share, "presets": presets});
    let text = serde_json::to_string(&doc).map_err(|e| e.to_string())?;
    if text.len() > MAX_BYTES {
        return Err(format!("this is too large to share ({} KB at most)", MAX_BYTES / 1024));
    }
    Ok(text)
}

fn shared_preset(id_seed: &str, name: &str, group: &str, settings: Value) -> Preset {
    let name = clean_text(name, MAX_NAME);
    let name = if name.is_empty() { "Shared edit".to_string() } else { name };
    let group = clean_text(group, MAX_NAME);
    let group = if group.is_empty() { SHARED_GROUP.to_string() } else { group };
    Preset { id: format!("shared.{}.{id_seed}", slug(&name)), name, group, settings, favorite: false, builtin: false }
}

/// A photo's edits, the ticked `groups` (those that can be shared), as a payload of kind [`Kind::Edit`].
pub fn encode_edit(settings: &DevelopSettings, groups: &[SettingsGroup], name: &str, author: Option<&str>) -> Result<String, String> {
    let groups: Vec<SettingsGroup> = groups.iter().copied().filter(|g| is_shareable(*g)).collect();
    if groups.is_empty() {
        return Err("tick at least one group to share".into());
    }
    let (cleaned, _, _) = clean_settings(&extract_groups(settings, &groups))?;
    payload(Kind::Edit, author, vec![shared_preset("1", name, SHARED_GROUP, cleaned)])
}

/// Presets as a payload of kind [`Kind::Preset`]. A preset with nothing shareable in it is an error.
pub fn encode_presets(presets: &[Preset], author: Option<&str>) -> Result<String, String> {
    if presets.is_empty() {
        return Err("choose a preset to share".into());
    }
    if presets.len() > MAX_PRESETS {
        return Err(format!("at most {MAX_PRESETS} presets in one share"));
    }
    let mut out = Vec::new();
    for (i, p) in presets.iter().enumerate() {
        let (cleaned, _, _) = clean_settings(&p.settings).map_err(|e| format!("{}: {e}", p.name))?;
        out.push(shared_preset(&(i + 1).to_string(), &p.name, &p.group, cleaned));
    }
    payload(Kind::Preset, author, out)
}

/// A payload read and checked. Every refusal is a sentence a person can read.
pub fn decode(bytes: &[u8]) -> Result<Shared, String> {
    if bytes.len() > MAX_BYTES {
        return Err(format!("this is too large to be a share ({} KB at most)", MAX_BYTES / 1024));
    }
    let doc: Value = serde_json::from_slice(bytes).map_err(|_| "this is not a LightBites share".to_string())?;
    let doc = doc.as_object().ok_or("this is not a LightBites share")?;
    if doc.get("format").and_then(Value::as_str) != Some(LCPRESET_FORMAT) {
        return Err("this is not a LightBites share".into());
    }
    if doc.get("version").and_then(Value::as_u64).is_none_or(|v| v == 0 || v > 1) {
        return Err("this share is from a newer LightBites: update the app to open it".into());
    }
    let share = doc.get("share").and_then(Value::as_object);
    let kind = match share.and_then(|s| s.get("kind")).and_then(Value::as_str) {
        Some("edit") => Kind::Edit,
        Some("preset") | None => Kind::Preset,
        Some(_) => return Err("this share is from a newer LightBites: update the app to open it".into()),
    };
    let author = share.and_then(|s| s.get("author")).and_then(Value::as_str).map(|a| clean_text(a, MAX_AUTHOR)).filter(|a| !a.is_empty());
    let list = doc.get("presets").and_then(Value::as_array).ok_or("this share holds no settings")?;
    if list.is_empty() {
        return Err("this share holds no settings".into());
    }
    if list.len() > MAX_PRESETS || (kind == Kind::Edit && list.len() != 1) {
        return Err("this share holds more than it should".into());
    }
    let (mut presets, mut groups, mut dropped) = (Vec::new(), Vec::<SettingsGroup>::new(), Vec::<String>::new());
    for (i, item) in list.iter().enumerate() {
        let item = item.as_object().ok_or("this share has a preset that is not valid")?;
        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
        let group = item.get("group").and_then(Value::as_str).unwrap_or_default();
        let settings = item.get("settings").ok_or("this share has a preset without settings")?;
        let (cleaned, g, d) = clean_settings(settings)?;
        for x in g {
            if !groups.contains(&x) {
                groups.push(x);
            }
        }
        for x in d {
            if !dropped.contains(&x) {
                dropped.push(x);
            }
        }
        presets.push(shared_preset(&(i + 1).to_string(), name, group, cleaned));
    }
    let order = SettingsGroup::ALL;
    groups.sort_by_key(|g| order.iter().position(|o| o == g));
    Ok(Shared { kind, author, presets, groups, dropped, bytes: bytes.len() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited() -> DevelopSettings {
        let mut d = DevelopSettings::default();
        d.light.exposure = 0.8;
        d.color.vibrance = 30.0;
        d.grain.amount = 25.0;
        d
    }

    #[test]
    fn an_edit_round_trips_with_only_the_ticked_groups() {
        let text = encode_edit(&edited(), &[SettingsGroup::Light, SettingsGroup::Grain], "Warm and soft", Some("  Mia\u{7} ")).unwrap();
        let s = decode(text.as_bytes()).unwrap();
        assert_eq!((s.kind, s.author.as_deref(), s.presets.len()), (Kind::Edit, Some("Mia"), 1));
        assert_eq!(s.groups, vec![SettingsGroup::Light, SettingsGroup::Grain]);
        let settings = &s.presets[0].settings;
        assert_eq!(settings["light"]["exposure"], json!(0.8));
        assert!(settings.get("color").is_none(), "an unticked group is not in it");
        // ...and it is still an ordinary preset file
        let as_file = crate::presets::parse_preset_file("x.lcpreset", text.as_bytes()).unwrap();
        assert_eq!(as_file[0].name, "Warm and soft");
    }

    #[test]
    fn what_belongs_to_one_picture_never_leaves() {
        let mut d = edited();
        d.crop.geometry.angle = 3.0;
        let all = SettingsGroup::ALL;
        let text = encode_edit(&d, &all, "Everything", None).unwrap();
        for private in ["crop", "orientation", "masks", "spots", "red_eye", "depth_map", "lens_blur", "geometry"] {
            assert!(!text.contains(&format!("\"{private}\"")), "{private} was shared");
        }
        // a payload that names them anyway has them dropped, and says so
        let doc = json!({"format": LCPRESET_FORMAT, "version": 1, "presets": [{"id": "a", "name": "n", "group": "g",
            "settings": {"light": {"exposure": 1.0}, "crop": {"geometry": {"angle": 9}}, "masks": [], "spots": []}}]});
        let s = decode(doc.to_string().as_bytes()).unwrap();
        assert_eq!(s.dropped, vec!["crop", "masks", "spots"]);
        assert_eq!(s.presets[0].settings, json!({"light": {"exposure": 1.0}}));
    }

    #[test]
    fn an_instant_frame_caption_is_never_shared() {
        let doc = json!({"format": LCPRESET_FORMAT, "version": 1, "presets": [{"id": "a", "name": "n", "group": "g",
            "settings": {"film": {"frame": "instant", "caption": {"text": "Mia and Leo, our flat"}}}}]});
        let s = decode(doc.to_string().as_bytes()).unwrap();
        assert!(!serde_json::to_string(&s.presets[0].settings).unwrap().contains("Mia"));
        assert_eq!(s.presets[0].settings["film"]["frame"], json!("instant"));
    }

    #[test]
    fn values_come_back_in_range_and_only_the_named_ones() {
        let doc = json!({"format": LCPRESET_FORMAT, "version": 1, "presets": [{"id": "a", "name": "n", "group": "g",
            "settings": {"light": {"exposure": 900.0}, "grain": {"amount": -50.0}}}]});
        let s = decode(doc.to_string().as_bytes()).unwrap();
        let light = s.presets[0].settings["light"].as_object().unwrap();
        assert_eq!(light.len(), 1, "the other light sliders are not named, so not touched");
        assert!(light["exposure"].as_f64().unwrap() <= 10.0, "{light:?}");
        assert!(s.presets[0].settings["grain"]["amount"].as_f64().unwrap() >= 0.0);
    }

    #[test]
    fn hostile_input_is_an_error_never_a_panic() {
        let big = format!("{{\"format\":\"{LCPRESET_FORMAT}\",\"pad\":\"{}\"}}", "a".repeat(MAX_BYTES));
        for bad in [
            "".to_string(),
            "not json".into(),
            "[]".into(),
            "null".into(),
            r#"{"format":"other","version":1,"presets":[]}"#.into(),
            format!(r#"{{"format":"{LCPRESET_FORMAT}","version":2,"presets":[]}}"#),
            format!(r#"{{"format":"{LCPRESET_FORMAT}","version":1,"presets":[]}}"#),
            format!(r#"{{"format":"{LCPRESET_FORMAT}","version":1,"presets":[3]}}"#),
            format!(r#"{{"format":"{LCPRESET_FORMAT}","version":1,"presets":[{{"name":"a"}}]}}"#),
            format!(r#"{{"format":"{LCPRESET_FORMAT}","version":1,"presets":[{{"name":"a","settings":{{"light":{{"exposure":"x"}}}}}}]}}"#),
            format!(r#"{{"format":"{LCPRESET_FORMAT}","version":1,"presets":[{{"name":"a","settings":{{"crop":{{}}}}}}]}}"#),
            format!(r#"{{"format":"{LCPRESET_FORMAT}","version":1,"share":{{"kind":"video"}},"presets":[]}}"#),
            big,
            "{\"a\":".repeat(5000),
        ] {
            assert!(decode(bad.as_bytes()).is_err(), "accepted: {}", bad.chars().take(60).collect::<String>());
        }
        // texts and counts are bounded
        let long = "x".repeat(MAX_TEXT + 1);
        let doc = json!({"format": LCPRESET_FORMAT, "version": 1, "presets": [{"name": "a", "settings": {"profile": {"id": long}}}]});
        assert!(decode(doc.to_string().as_bytes()).is_err());
        let many: Vec<Value> = (0..=MAX_PRESETS).map(|i| json!({"name": format!("p{i}"), "settings": {"light": {"exposure": 1.0}}})).collect();
        let doc = json!({"format": LCPRESET_FORMAT, "version": 1, "presets": many});
        assert!(decode(doc.to_string().as_bytes()).is_err());
    }

    #[test]
    fn names_and_groups_are_cleaned() {
        let doc = json!({"format": LCPRESET_FORMAT, "version": 1, "share": {"kind": "preset", "author": "\u{0}\u{1b}[31mBob"},
            "presets": [{"id": "../../etc", "name": "  \u{7}", "group": "", "favorite": true, "builtin": true,
            "settings": {"light": {"exposure": 1.0}}}]});
        let s = decode(doc.to_string().as_bytes()).unwrap();
        let p = &s.presets[0];
        assert_eq!((p.name.as_str(), p.group.as_str(), p.favorite, p.builtin), ("Shared edit", SHARED_GROUP, false, false));
        assert!(p.id.starts_with("shared."), "the sender's id is never kept: {}", p.id);
        assert_eq!(s.author.as_deref(), Some("[31mBob"));
        assert!(s.author.as_deref().is_some_and(|a| a.chars().all(|c| !c.is_control())));
    }

    #[test]
    fn presets_share_and_an_empty_one_is_refused() {
        let list = vec![
            Preset {
                id: "u.1".into(),
                name: "Dusk".into(),
                group: "Mine".into(),
                settings: json!({"light": {"exposure": -0.5}}),
                favorite: true,
                builtin: false,
            },
            Preset {
                id: "u.2".into(),
                name: "Soft".into(),
                group: "Mine".into(),
                settings: json!({"color": {"vibrance": 10.0}}),
                favorite: false,
                builtin: false,
            },
        ];
        let s = decode(encode_presets(&list, None).unwrap().as_bytes()).unwrap();
        assert_eq!((s.kind, s.presets.len(), s.presets[0].group.as_str()), (Kind::Preset, 2, "Mine"));
        assert!(!s.presets[0].favorite);
        let only_crop = Preset { settings: json!({"crop": {}}), ..list[0].clone() };
        assert!(encode_presets(&[only_crop], None).is_err());
        assert!(encode_presets(&[], None).is_err());
        assert!(encode_edit(&DevelopSettings::default(), &[SettingsGroup::Crop], "x", None).is_err());
    }

    #[test]
    fn the_checklist_defaults_leave_out_the_white_balance() {
        let d = default_groups();
        assert!(d.contains(&SettingsGroup::Light) && !d.contains(&SettingsGroup::WhiteBalance) && !d.contains(&SettingsGroup::Crop));
        assert!(shareable_groups().contains(&SettingsGroup::WhiteBalance));
    }
}
