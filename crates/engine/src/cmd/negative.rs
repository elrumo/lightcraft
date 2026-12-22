//! Negative conversion commands (`lightcraft_pipeline::negative`, `docs/negative-conversion.md`): the analysis that
//! fills a photo's `negative` group, frame by frame or once for a roll, the film base picked on the photo, and whether
//! a photo looks like a film negative. The sliders are develop controls (`negative.*` through `develop.set`); the
//! group's eye is the section `negative` (`develop.sectionEnabled`).

use std::sync::Arc;

use lightcraft_catalog::{Op, PhotoId};
use lightcraft_develop::{DevelopSettings, NegativeKind};
use lightcraft_pipeline::negative;
use lightcraft_raster::Rgb32f;
use serde_json::{Value, json};

use super::{CommandSpec, bad, cmd, f64_req, has_active, has_selection, photo_id};
use crate::media::SourceLevel;
use crate::{Result, Session};

const LABEL: &str = "Convert Negative";

fn kind_param(p: &Value, c: &str) -> Result<Option<NegativeKind>> {
    match p.get("kind") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|_| bad(c, "`kind` is \"color\", \"bw\" or \"slide\"")),
    }
}

fn target(s: &Session, p: &Value, c: &str) -> Result<PhotoId> {
    match photo_id(p, c)? {
        Some(id) => Ok(id),
        None => s.active().ok_or_else(|| bad(c, "no active photo")),
    }
}

/// Photo `id`'s conversion as the apps show it.
fn info(s: &Session, id: PhotoId) -> Value {
    let n = s.develop_of(id).unwrap_or_default().negative;
    json!({"photo": id.0, "enabled": n.enabled, "kind": n.kind, "base": n.base, "baseColor": base_color(n.base), "low": n.low, "high": n.high, "range": n.range})
}

/// The film base as a display colour, `#rrggbb` in sRGB: what a frontend draws its swatch with.
fn base_color(base: [f64; 3]) -> String {
    let rgb = lightcraft_color::REC2020.to_space(&lightcraft_color::SRGB).apply(base);
    let [r, g, b] = rgb.map(|v| lightcraft_color::transfer::encode_srgb8(v as f32));
    format!("#{r:02x}{g:02x}{b:02x}")
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "negative.auto",
            "Convert Negative",
            [],
            None,
            "{ids?: [photo ids] (the selection), kind?: \"color\"|\"bw\"|\"slide\" (a photo's own when it has one, else color), roll?: bool (one analysis for all the photos, so a roll converts alike: each keeps its own exposure of the film base, all share its colour and the clip points)} → {converted: n, failed?: n}. Finds each photo's film base and clip points and turns the conversion on, its sliders at 0; a photo that can't be read is left out",
            has_selection,
            |s, p| {
                const C: &str = "negative.auto";
                let ids = s.targets(p)?;
                if ids.is_empty() {
                    return Err(bad(C, "no photos"));
                }
                if let Some(id) = ids.iter().find(|id| s.catalog.photo(**id).is_none()) {
                    return Err(bad(C, format!("no such photo: {}", id.0)));
                }
                let asked = kind_param(p, C)?;
                let roll = p.get("roll").and_then(Value::as_bool).unwrap_or(false);
                let mut frames: Vec<(PhotoId, Arc<Rgb32f>, Arc<DevelopSettings>)> = Vec::new();
                let mut failed = None;
                let mut missed = 0usize;
                for id in ids {
                    match s.source_now(id, SourceLevel::Thumb) {
                        Ok(src) => frames.push((id, src, s.develop_of(id).unwrap_or_default())),
                        Err(e) => {
                            missed += 1;
                            failed.get_or_insert(e);
                        }
                    }
                }
                let kind_of = |d: &DevelopSettings| asked.unwrap_or(if d.negative.enabled { d.negative.kind } else { NegativeKind::Color });
                let found: Vec<Option<negative::Analysis>> = if roll {
                    let kind = frames.first().map_or(NegativeKind::Color, |f| kind_of(&f.2));
                    let refs: Vec<&Rgb32f> = frames.iter().map(|f| &*f.1).collect();
                    negative::analyse_roll(&refs, kind)
                } else {
                    frames.iter().map(|(_, src, d)| negative::analyse(src, kind_of(d), None)).collect()
                };
                let roll_kind = frames.first().map(|f| kind_of(&f.2));
                let mut ops = Vec::new();
                for ((id, _, d), a) in frames.iter().zip(found) {
                    let Some(a) = a else {
                        missed += 1;
                        continue;
                    };
                    let kind = if roll { roll_kind.unwrap_or(NegativeKind::Color) } else { kind_of(d) };
                    let mut nd = (**d).clone();
                    nd.negative = a.written(kind);
                    nd.set_section_enabled("negative", true);
                    if let Some(op) = s.develop_op(*id, nd, LABEL) {
                        ops.push(op);
                    }
                }
                let converted = ops.len();
                if converted == 0 {
                    return Err(bad(C, failed.unwrap_or_else(|| "no photo had pixels to read".into())));
                }
                s.commit(LABEL, Op::Batch { ops })?;
                let mut out = json!({"converted": converted});
                if missed > 0 {
                    out["failed"] = json!(missed);
                }
                Ok(out)
            }
        ),
        cmd!(
            "negative.pickBase",
            "Film Base Selector",
            [],
            None,
            "{x, y} normalized coordinates of the oriented, uncropped photo on clear film (the rebate between frames or at the edge) → {base: [r, g, b]}. The active photo's film base becomes the colour there and its clip points are found again from it; the conversion turns on if it was off (as a colour negative)",
            has_active,
            |s, p| {
                const C: &str = "negative.pickBase";
                let (x, y) = (f64_req(p, "x", C)?, f64_req(p, "y", C)?);
                let id = s.active().ok_or_else(|| bad(C, "no active photo"))?;
                let src = s.source_now(id, SourceLevel::Thumb).map_err(|e| bad(C, e))?;
                let d = s.develop_of(id).unwrap_or_default();
                let base = negative::base_at(&src.oriented(d.orientation), x, y).ok_or_else(|| bad(C, "no film there to read"))?;
                let kind = if d.negative.enabled { d.negative.kind } else { NegativeKind::Color };
                let a = negative::analyse(&src, kind, Some(base)).ok_or_else(|| bad(C, "the photo has no pixels to read"))?;
                let mut nd = (*d).clone();
                // (the sliders keep what they were moved to: only the base and what follows from it change)
                let sliders = d.negative;
                nd.negative = lightcraft_develop::Negative {
                    contrast: sliders.contrast,
                    black: sliders.black,
                    white: sliders.white,
                    cyan_red: sliders.cyan_red,
                    magenta_green: sliders.magenta_green,
                    yellow_blue: sliders.yellow_blue,
                    ..a.written(kind)
                };
                nd.set_section_enabled("negative", true);
                s.set_develop(id, nd, "Film Base")?;
                Ok(json!({"base": a.base}))
            }
        ),
        cmd!(
            query "negative.info",
            "Negative Info",
            [],
            None,
            "{id?} → {photo, enabled, kind, base, baseColor (#rrggbb, sRGB), low, high, range}: the conversion's analysed values (the sliders are develop controls)",
            has_active,
            |s, p| {
                let id = target(s, p, "negative.info")?;
                Ok(info(s, id))
            }
        ),
        cmd!(
            query "negative.detect",
            "Looks Like a Negative",
            [],
            None,
            "{id?} → {negative: bool, kind?: \"color\"}: whether the photo looks like an unconverted colour negative (orange nearly all over and from its clearest parts to its densest, as a film's mask makes it, in film's narrow range of light, with the film's clear base in view as a ceiling of light; a lamp-lit positive is not); false for a photo already converted",
            has_active,
            |s, p| {
                const C: &str = "negative.detect";
                let id = target(s, p, C)?;
                if s.develop_of(id).is_some_and(|d| d.negative.enabled) {
                    return Ok(json!({"negative": false}));
                }
                let src = s.source_now(id, SourceLevel::Thumb).map_err(|e| bad(C, e))?;
                Ok(match negative::looks_like(&src) {
                    Some(kind) => json!({"negative": true, "kind": kind}),
                    None => json!({"negative": false}),
                })
            }
        ),
    ]
}
