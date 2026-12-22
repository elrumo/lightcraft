//! Interchange the other way: one of our presets as a Lightroom develop preset, an `.xmp` file of `crs:` fields that
//! Lightroom and Lightroom Classic import (`preset.exportLightroom`). It is the inverse of [`super::to_partial`] and
//! writes from the same field table ([`super::sliders`]), so a preset exported here imports back with the same
//! settings. What has no `crs:` field (a LUT profile, film effects, glow, masks…) is not written: the export names it.
//!
//! The packet is RDF/XML as the public XMP specification (ISO 16684-1) writes it. The preset's own fields (`PresetType`,
//! `UUID`, the `Supports…` flags, `Name` and `Group` as language alternatives) are the ones [`super::NON_ADJUSTMENT`]
//! reads, as presets show them. No other program's code or preset files were used.

use lightcraft_develop::{DevelopSettings, Preset, SettingsGroup};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::{VIGNETTE_STYLES, put, setting_label, sliders};

/// What [`lightroom_preset`] made.
#[derive(Clone, Debug, PartialEq)]
pub struct LightroomPreset {
    /// The `.xmp` file's text.
    pub xmp: String,
    /// What the preset sets that Lightroom has no field for, as the edit panels name it (`Profile`, `Film Effects`),
    /// each once, in the preset's order.
    pub not_carried: Vec<String>,
}

/// Fields written with decimals; the others are whole numbers, as Lightroom's own sliders are.
const REAL: &[&str] = &[
    "Exposure2012",
    "SharpenRadius",
    "PerspectiveRotate",
    "PerspectiveX",
    "PerspectiveY",
    "CropLeft",
    "CropTop",
    "CropRight",
    "CropBottom",
    "CropAngle",
];

/// Settings a preset holds that mean nothing in another app: its grain's seed (Lightroom keeps its own,
/// `GrainSeed`) and a solved Upright correction (presets keep the mode, never a correction).
const IGNORED: &[&str] = &["grain.seed", "geometry.upright_transform"];

/// The point curves, as our settings and Lightroom name them.
const CURVES: [(&str, &str); 4] =
    [("master", "ToneCurvePV2012"), ("red", "ToneCurvePV2012Red"), ("green", "ToneCurvePV2012Green"), ("blue", "ToneCurvePV2012Blue")];

/// Our Upright modes and `crs:PerspectiveUpright`'s numbers ([`super::upright_mode`] reads them).
const UPRIGHT: [(&str, i64); 6] = [("off", 0), ("auto", 1), ("full", 2), ("level", 3), ("vertical", 4), ("guided", 5)];

#[derive(Default)]
struct Out {
    attrs: Vec<(String, String)>,
    seqs: Vec<(&'static str, Vec<String>)>,
    /// The settings paths written (a leaf, or the start of one: `curve.master` covers its points).
    written: Vec<String>,
}

impl Out {
    fn attr(&mut self, field: &str, value: String, path: &str) {
        self.attrs.push((field.to_string(), value));
        self.wrote(path);
    }
    fn wrote(&mut self, path: &str) {
        if !self.written.iter().any(|w| w == path) {
            self.written.push(path.to_string());
        }
    }
}

fn at<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    v.pointer(&format!("/{}", path.replace('.', "/")))
}

/// `v` as field `field` writes it.
fn number(field: &str, v: f64) -> String {
    let s = if REAL.contains(&field) {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        format!("{v:.0}")
    };
    if s == "-0" { "0".into() } else { s }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

/// `preset` as a Lightroom develop preset.
pub fn lightroom_preset(preset: &Preset) -> LightroomPreset {
    let s = &preset.settings;
    let mut o = Out::default();
    for (field, path) in sliders() {
        if let Some(v) = at(s, &path).and_then(Value::as_f64).filter(|v| v.is_finite()) {
            o.attr(&field, number(&field, v), &path);
        }
    }
    if let Some(t) = at(s, "treatment").and_then(Value::as_str) {
        o.attr("ConvertToGrayscale", if t == "bw" { "True" } else { "False" }.into(), "treatment");
    }
    white_balance(s, &mut o);
    curves(s, &mut o);
    if let Some((n, _)) = at(s, "vignette.style").and_then(Value::as_str).and_then(|st| VIGNETTE_STYLES.iter().find(|(_, name)| *name == st)) {
        o.attr("PostCropVignetteStyle", n.to_string(), "vignette.style");
    }
    for (path, field) in [("optics.lens_profile", "LensProfileEnable"), ("optics.remove_ca", "AutoLateralCA"), ("hdr.enabled", "HDREditMode")] {
        if let Some(on) = at(s, path).and_then(Value::as_bool) {
            o.attr(field, if on { "1" } else { "0" }.into(), path);
        }
    }
    if let Some(on) = at(s, "profile.camera_local_tone").and_then(Value::as_bool) {
        o.attr("ProfileGainTableMap", if on { "100" } else { "0" }.into(), "profile.camera_local_tone");
    }
    if let Some((_, n)) = at(s, "geometry.upright").and_then(Value::as_str).and_then(|u| UPRIGHT.iter().find(|(name, _)| *name == u)) {
        o.attr("PerspectiveUpright", n.to_string(), "geometry.upright");
    }
    crop(s, &mut o);
    LightroomPreset { xmp: packet(preset, &o), not_carried: not_carried(s, &o.written) }
}

/// A named white balance, or a custom one: its Kelvin and tint for raws and the same white as a shift from as shot for
/// rendered photos (`Incremental…`, [`super::rel_to_kelvin`]'s scale), as Lightroom keeps the two apart.
fn white_balance(s: &Value, o: &mut Out) {
    let Some(mode) = at(s, "wb.mode").and_then(Value::as_str) else { return };
    let name = match mode {
        "asShot" => "As Shot",
        "auto" => "Auto",
        "daylight" => "Daylight",
        "cloudy" => "Cloudy",
        "shade" => "Shade",
        "tungsten" => "Tungsten",
        "fluorescent" => "Fluorescent",
        "flash" => "Flash",
        _ => "Custom",
    };
    o.attr("WhiteBalance", name.into(), "wb.mode");
    // (beside a named white, the numbers mean nothing)
    for p in ["wb.temp", "wb.tint", "wb.scale"] {
        o.wrote(p);
    }
    if name != "Custom" {
        return;
    }
    if let Some(t) = at(s, "wb.temp").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0) {
        let t = t.clamp(2000.0, 50000.0);
        o.attr("Temperature", number("Temperature", t), "wb.temp");
        let shift = ((1e6 / 6500.0 - 1e6 / t) / 0.8).clamp(-100.0, 100.0);
        o.attr("IncrementalTemperature", number("IncrementalTemperature", shift), "wb.temp");
    }
    if let Some(t) = at(s, "wb.tint").and_then(Value::as_f64).filter(|t| t.is_finite()) {
        o.attr("Tint", number("Tint", t.clamp(-150.0, 150.0)), "wb.tint");
        o.attr("IncrementalTint", number("IncrementalTint", t.clamp(-100.0, 100.0)), "wb.tint");
    }
}

/// The point curves: all four when the preset has any, since Lightroom reads the channel curves only beside the master
/// curve and the other two (a straight line for one the preset leaves out).
fn curves(s: &Value, o: &mut Out) {
    if !CURVES.iter().any(|(ch, _)| at(s, &format!("curve.{ch}")).is_some()) {
        return;
    }
    let line = vec!["0, 0".to_string(), "255, 255".to_string()];
    let mut custom = false;
    for (ch, field) in CURVES {
        let path = format!("curve.{ch}");
        // whole steps of 1/255, rising (Lightroom's own curves are), at least two
        let mut points: Vec<(f64, f64)> = Vec::new();
        for p in at(s, &path).and_then(Value::as_array).into_iter().flatten() {
            let (Some(x), Some(y)) = (p.get("x").and_then(Value::as_f64), p.get("y").and_then(Value::as_f64)) else { continue };
            if !(x.is_finite() && y.is_finite()) {
                continue;
            }
            let (x, y) = ((x.clamp(0.0, 1.0) * 255.0).round(), (y.clamp(0.0, 1.0) * 255.0).round());
            match points.last_mut() {
                Some(last) if last.0 == x => *last = (x, y),
                Some(last) if last.0 > x => {}
                _ => points.push((x, y)),
            }
        }
        let items: Vec<String> = points.iter().map(|(x, y)| format!("{x:.0}, {y:.0}")).collect();
        let items = if items.len() < 2 { line.clone() } else { items };
        custom |= items != line;
        o.seqs.push((field, items));
        o.wrote(&path);
    }
    o.attrs.push(("ToneCurveName2012".into(), if custom { "Custom" } else { "Linear" }.into()));
}

/// The crop: its edges on the photo (fractions) and its straightening angle.
fn crop(s: &Value, o: &mut Out) {
    let Some(g) = at(s, "crop.geometry") else { return };
    let edge = |k: &str, d: f64| g.pointer(&format!("/rect/{k}")).and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(d).clamp(0.0, 1.0);
    let (l, t, r, b) = (edge("x0", 0.0), edge("y0", 0.0), edge("x1", 1.0), edge("y1", 1.0));
    let angle = g.get("angle").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(0.0).clamp(-45.0, 45.0);
    let whole = l == 0.0 && t == 0.0 && r == 1.0 && b == 1.0 && angle == 0.0;
    o.attr("HasCrop", if whole { "False" } else { "True" }.into(), "crop.geometry");
    for (field, v) in [("CropLeft", l), ("CropTop", t), ("CropRight", r), ("CropBottom", b), ("CropAngle", angle)] {
        o.attr(field, number(field, v), "crop.geometry");
    }
}

/// The `.xmp` file: the preset's own fields, the settings as attributes, the name, group and curves as elements.
fn packet(preset: &Preset, o: &Out) -> String {
    let digest = Sha256::digest(preset.id.as_bytes());
    let uuid: String = digest.iter().take(16).map(|b| format!("{b:02X}")).collect();
    let head = [
        ("PresetType", "Normal"),
        ("UUID", uuid.as_str()),
        ("SupportsAmount", "False"),
        ("SupportsColor", "True"),
        ("SupportsMonochrome", "True"),
        ("SupportsHighDynamicRange", "True"),
        ("SupportsNormalDynamicRange", "True"),
        ("SupportsSceneReferred", "True"),
        ("SupportsOutputReferred", "True"),
        ("RequiresRGBTables", "False"),
        ("Version", "15.0"),
    ];
    let mut x = String::from(concat!(
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\" x:xmptk=\"LightCraft\">\n",
        " <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n",
        "  <rdf:Description rdf:about=\"\"\n",
        "    xmlns:crs=\"http://ns.adobe.com/camera-raw-settings/1.0/\"",
    ));
    let attrs = head.iter().map(|(k, v)| (*k, *v)).chain(o.attrs.iter().map(|(k, v)| (k.as_str(), v.as_str()))).chain([("HasSettings", "True")]);
    for (k, v) in attrs {
        x.push_str(&format!("\n   crs:{k}=\"{}\"", esc(v)));
    }
    x.push_str(">\n");
    for (k, v) in [("Name", &preset.name), ("Group", &preset.group)] {
        x.push_str(&format!("   <crs:{k}>\n    <rdf:Alt>\n     <rdf:li xml:lang=\"x-default\">{}</rdf:li>\n    </rdf:Alt>\n   </crs:{k}>\n", esc(v)));
    }
    for (k, items) in &o.seqs {
        x.push_str(&format!("   <crs:{k}>\n    <rdf:Seq>\n"));
        for it in items {
            x.push_str(&format!("     <rdf:li>{it}</rdf:li>\n"));
        }
        x.push_str(&format!("    </rdf:Seq>\n   </crs:{k}>\n"));
    }
    x.push_str("  </rdf:Description>\n </rdf:RDF>\n</x:xmpmeta>\n");
    x
}

/// The leaves of `v` (objects are opened, a list is one leaf), as settings paths.
fn leaves(v: &Value, at: &str, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                leaves(v, &if at.is_empty() { k.clone() } else { format!("{at}.{k}") }, out);
            }
        }
        _ => out.push(at.to_string()),
    }
}

/// What the preset sets and Lightroom gets nothing for: settings not written whose value is not the default (what
/// the preset would set on a photo with default settings is checked, so a group left at its defaults is no loss).
fn not_carried(s: &Value, written: &[String]) -> Vec<String> {
    let mut all = Vec::new();
    leaves(s, "", &mut all);
    let covered = |l: &str| written.iter().any(|w| l == w || l.strip_prefix(w.as_str()).is_some_and(|rest| rest.starts_with('.')));
    let rest: Vec<String> = all.into_iter().filter(|l| !l.is_empty() && !covered(l) && !IGNORED.contains(&l.as_str())).collect();
    let mut partial = Value::Object(Map::new());
    for l in &rest {
        if let Some(v) = at(s, l) {
            put(&mut partial, l, v.clone());
        }
    }
    let base = DevelopSettings::default();
    let (before, after) = (base.to_json_for_merge(), base.merged(&partial).map(|m| m.to_json_for_merge()).unwrap_or(Value::Null));
    let mut out: Vec<String> = Vec::new();
    for l in &rest {
        // a profile Lightroom names (a preset imported from it) is kept only as that name: it is not written back
        let lost = at(&after, l) != at(&before, l) || l.starts_with("profile.look.");
        if !lost {
            continue;
        }
        let top = l.split('.').next().unwrap_or(l);
        let label = Some(setting_label(l))
            .filter(|s| !s.is_empty())
            .or_else(|| SettingsGroup::ALL.into_iter().find(|g| g.keys().contains(&top)).map(SettingsGroup::label))
            .unwrap_or(top)
            .to_string();
        if !out.contains(&label) {
            out.push(label);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;
    use serde_json::json;

    /// Settings off their defaults in every group a Lightroom preset carries.
    fn edited() -> DevelopSettings {
        let mut partial = json!({
            "treatment": "bw",
            "wb": {"mode": "custom", "temp": 5200.0, "tint": 12.0, "scale": "kelvin"},
            "light": {"exposure": 0.65, "contrast": 18.0, "highlights": -40.0, "shadows": 35.0, "whites": 10.0, "blacks": -12.0},
            "hdr": {"enabled": true},
            "curve": {
                "shadows": -10.0, "darks": 5.0, "lights": 8.0, "highlights": -6.0,
                "split_shadows": 20.0, "split_mid": 55.0, "split_highlights": 80.0, "refine_saturation": 90.0,
                "master": [{"x": 0.0, "y": 0.0}, {"x": 64.0 / 255.0, "y": 50.0 / 255.0}, {"x": 1.0, "y": 1.0}],
                "blue": [{"x": 0.0, "y": 20.0 / 255.0}, {"x": 1.0, "y": 1.0}]
            },
            "color": {"vibrance": 25.0, "saturation": -15.0},
            "grading": {
                "shadows": {"hue": 210.0, "sat": 30.0, "lum": -5.0}, "midtones": {"hue": 40.0, "sat": 10.0, "lum": 3.0},
                "highlights": {"hue": 45.0, "sat": 20.0, "lum": 4.0}, "global": {"hue": 30.0, "sat": 6.0, "lum": -2.0},
                "blending": 70.0, "balance": -20.0
            },
            "effects": {"texture": 12.0, "clarity": 22.0, "dehaze": 9.0},
            "vignette": {"amount": -30.0, "midpoint": 40.0, "roundness": 10.0, "feather": 60.0, "highlights": 15.0, "style": "colorPriority"},
            "grain": {"amount": 30.0, "size": 40.0, "roughness": 70.0},
            "detail": {"sharpen_amount": 60.0, "sharpen_radius": 1.4, "sharpen_detail": 30.0, "sharpen_masking": 20.0, "nr_luminance": 15.0, "nr_color": 30.0},
            "optics": {"lens_profile": true, "remove_ca": true, "distortion": 4.0, "vignetting": 20.0, "defringe_purple_amount": 3.0},
            "calibration": {"shadows_tint": 8.0, "red_hue": -10.0, "red_sat": 15.0, "blue_sat": 20.0},
            "geometry": {"upright": "vertical", "vertical": -12.0, "rotate": 1.5, "scale": 96.0, "offset_x": 2.5},
            "crop": {"geometry": {"rect": {"x0": 0.1, "y0": 0.05, "x1": 0.9, "y1": 0.95}, "angle": 2.25}}
        });
        for (i, band) in lightcraft_develop::MIXER_BANDS.iter().enumerate() {
            let n = i as f64;
            put(&mut partial, &format!("mixer.{band}"), json!({"hue": n - 4.0, "sat": 2.0 * n, "lum": -n}));
            put(&mut partial, &format!("bw_mix.{band}"), json!(10.0 * n - 30.0));
        }
        DevelopSettings::default().merged(&partial).unwrap()
    }

    fn groups() -> Vec<SettingsGroup> {
        use SettingsGroup::*;
        vec![
            Treatment,
            WhiteBalance,
            Light,
            ToneCurve,
            Color,
            ColorMixer,
            ColorGrading,
            Effects,
            Vignette,
            Grain,
            Detail,
            Optics,
            Geometry,
            Crop,
            Calibration,
        ]
    }

    /// A preset of every group Lightroom has a field for comes back from its `.xmp` through the preset import with the
    /// same settings, and nothing is said to be left behind.
    #[test]
    fn a_lightroom_preset_imports_back_with_the_same_settings() {
        let settings = edited();
        let p = Preset::from_settings("user.p", "Tom & Jerry <1>", "My \"Looks\"", &settings, &groups());
        let out = lightroom_preset(&p);
        assert_eq!(out.not_carried, Vec::<String>::new(), "{}", out.xmp);
        for want in [
            "crs:PresetType=\"Normal\"",
            "crs:HasSettings=\"True\"",
            "crs:Exposure2012=\"0.65\"",
            "crs:Contrast2012=\"18\"",
            "<rdf:li>64, 50</rdf:li>",
        ] {
            assert!(out.xmp.contains(want), "{want} in {}", out.xmp);
        }
        let back = super::super::preset_from_xmp(&out.xmp, "file").unwrap();
        assert_eq!((back.name.as_str(), back.group.as_str()), ("Tom & Jerry <1>", "My \"Looks\""));
        let base = DevelopSettings::default();
        let (a, b) = (base.merged(&p.settings).unwrap(), base.merged(&back.settings).unwrap());
        assert_eq!(a.to_json_for_merge(), b.to_json_for_merge());
        // (and the values are the edit's, not the defaults)
        assert_eq!((b.light.exposure, b.wb.temp, b.geometry.upright), (0.65, 5200.0, lightcraft_develop::Upright::Vertical));
        // the file is valid XMP with the same UUID each time (Lightroom updates a preset it has instead of adding one)
        let d = lightcraft_meta::parse_xmp(&out.xmp).unwrap();
        assert_eq!(d.properties.get("crs:UUID").map(Vec::len), Some(1));
        assert_eq!(lightroom_preset(&p).xmp, out.xmp);
    }

    /// An app pack's look is a LUT profile and grain: the grain is written, the profile named as left behind; settings at
    /// their defaults (the default profile, film effects left off) are no loss.
    #[test]
    fn what_lightroom_has_no_field_for_is_named() {
        let look = Preset {
            id: "pack.film.vivid".into(),
            name: "Vivid".into(),
            group: "Film Looks".into(),
            settings: json!({
                "profile": {"id": "lut:pack-film-vivid", "amount": 100.0},
                "grain": {"amount": 8, "size": 1, "roughness": 100, "seed": 7},
                "color": {"density": 20.0}
            }),
            favorite: false,
            builtin: true,
        };
        let out = lightroom_preset(&look);
        assert!(out.xmp.contains("crs:GrainAmount=\"8\"") && out.xmp.contains("crs:GrainFrequency=\"100\""), "{}", out.xmp);
        assert!(out.not_carried.iter().any(|l| l == "Profile"), "{:?}", out.not_carried);
        assert_eq!(out.not_carried.len(), 2, "{:?}", out.not_carried);
        assert!(!out.not_carried.iter().any(|l| l == "Grain"), "{:?}", out.not_carried);
        // the default profile and an empty film group change nothing
        let plain = Preset { settings: json!({"profile": {"id": "lc.color", "amount": 100.0}, "film": {}, "light": {"exposure": 1.0}}), ..look };
        assert_eq!(lightroom_preset(&plain).not_carried, Vec::<String>::new());
    }

    /// `preset.exportLightroom` writes the `.xmp` that `preset.import` reads back as the same preset, and bad requests are
    /// errors.
    #[test]
    fn export_command_writes_a_file_the_import_reads_back() {
        let d = std::env::temp_dir().join(format!("lc-lr-preset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut s = Session::with_demo();
        s.execute("develop.set", &json!({"control": "light.exposure", "value": 0.5})).unwrap();
        s.execute("develop.set", &json!({"control": "effects.clarity", "value": 20})).unwrap();
        s.execute("preset.create", &json!({"name": "Crisp", "group": "Mine"})).unwrap();
        let mine = s.presets.iter().find(|p| p.name == "Crisp").unwrap().clone();
        let r = s.execute("preset.exportLightroom", &json!({"id": mine.id, "path": d.join("Crisp").to_string_lossy()})).unwrap();
        let path = r["path"].as_str().unwrap().to_string();
        assert!(path.ends_with("Crisp.xmp") && std::path::Path::new(&path).is_file(), "{r}");
        let mut t = Session::new();
        let r = t.execute("preset.import", &json!({"paths": [path]})).unwrap();
        assert_eq!(r["imported"].as_array().map(Vec::len), Some(1), "{r}");
        let back = t.presets.iter().find(|p| p.name == "Crisp").unwrap();
        let base = DevelopSettings::default();
        let (a, b) = (base.merged(&mine.settings).unwrap(), base.merged(&back.settings).unwrap());
        assert_eq!((a.light.exposure, a.effects.clarity, back.group.as_str()), (b.light.exposure, b.effects.clarity, "Mine"));
        assert!(s.execute("preset.exportLightroom", &json!({"path": d.join("x.xmp").to_string_lossy()})).is_err());
        assert!(s.execute("preset.exportLightroom", &json!({"id": "nope", "path": d.join("x.xmp").to_string_lossy()})).is_err());
        assert!(s.execute("preset.exportLightroom", &json!({"id": mine.id})).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
