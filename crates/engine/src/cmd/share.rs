//! Sharing edits and presets by link or QR code (`docs/sharing.md`, `crate::share`). The commands only make and read
//! the payload; sending it to a server and fetching it back are the frontend's, so nothing leaves the device from here.

use lightcraft_develop::{Preset, SettingsGroup, extract_groups};
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd, str_param};
use crate::Result;
use crate::share::{self, Kind};

fn group_json(g: SettingsGroup) -> Value {
    json!({"id": g, "label": g.label()})
}

/// `groups` in a command's params, each one that can be shared; an unknown name is an error.
fn groups_param(p: &Value, c: &str) -> Result<Option<Vec<SettingsGroup>>> {
    let Some(v) = p.get("groups").filter(|v| !v.is_null()) else { return Ok(None) };
    serde_json::from_value::<Vec<SettingsGroup>>(v.clone()).map(Some).map_err(|e| bad(c, format!("`groups` must be a list of settings groups: {e}")))
}

fn payload_param<'a>(p: &'a Value, c: &str) -> Result<&'a str> {
    str_param(p, "payload").ok_or_else(|| bad(c, "missing `payload` (the shared text)"))
}

fn review_json(shared: &share::Shared) -> Value {
    json!({
        "kind": shared.kind,
        "author": shared.author,
        "bytes": shared.bytes,
        "groups": shared.groups.iter().map(|g| group_json(*g)).collect::<Vec<_>>(),
        "dropped": shared.dropped,
        "presets": shared.presets.iter().map(|p| json!({"id": p.id, "name": p.name, "group": p.group, "settings": p.settings})).collect::<Vec<_>>(),
    })
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            query "share.groups",
            "Share Edit Groups",
            [],
            None,
            "{} → [{id, label, defaultOn, inUse}] the groups an edit can share (crop, local masks, Remove spots, red eye, depth, Lens Blur and Perspective Correction are never shared); `defaultOn` is what the checklist ticks at first; `inUse` is whether the active photo has edited that group",
            always,
            |s, _| {
                let default = share::default_groups();
                let current = s.active().and_then(|id| s.develop_of(id));
                let base = lightcraft_develop::DevelopSettings::default();
                Ok(Value::Array(
                    share::shareable_groups()
                        .into_iter()
                        .map(|g| {
                            let in_use = current.as_ref().is_some_and(|d| extract_groups(d, &[g]) != extract_groups(&base, &[g]));
                            json!({"id": g, "label": g.label(), "defaultOn": default.contains(&g), "inUse": in_use})
                        })
                        .collect(),
                ))
            }
        ),
        cmd!(
            query "share.encode",
            "Make a Share",
            [],
            None,
            "{kind: \"edit\", name, groups?: [settingsGroup], author?} (the active photo's edits) or {kind: \"preset\", presetIds: [id], author?} → {payload, bytes, kind, groups, name}: the text to upload for a link or a QR code (at most 64 KB; no photo, file name, place or private group in it). Nothing is sent from here",
            always,
            |s, p| {
                const C: &str = "share.encode";
                let author = str_param(p, "author");
                let text = match str_param(p, "kind") {
                    Some("edit") => {
                        let id = s.active().ok_or_else(|| bad(C, "no photo is open"))?;
                        let d = s.develop_of(id).ok_or_else(|| bad(C, "no photo is open"))?;
                        let groups = groups_param(p, C)?.unwrap_or_else(share::default_groups);
                        share::encode_edit(&d, &groups, str_param(p, "name").unwrap_or_default(), author).map_err(|e| bad(C, e))?
                    }
                    Some("preset") => {
                        let ids: Vec<&str> = p.get("presetIds").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
                        let chosen: Vec<Preset> = ids.iter().filter_map(|id| s.presets.iter().find(|x| x.id == *id).cloned()).collect();
                        if chosen.len() != ids.len() {
                            return Err(bad(C, "a preset to share is not in the library"));
                        }
                        share::encode_presets(&chosen, author).map_err(|e| bad(C, e))?
                    }
                    _ => return Err(bad(C, "`kind` must be \"edit\" or \"preset\"")),
                };
                let shared = share::decode(text.as_bytes()).map_err(|e| bad(C, e))?;
                let name = shared.presets.first().map(|x| x.name.clone()).unwrap_or_default();
                Ok(json!({"payload": text, "bytes": text.len(), "kind": shared.kind, "name": name, "groups": shared.groups.iter().map(|g| group_json(*g)).collect::<Vec<_>>()}))
            }
        ),
        cmd!(
            query "share.review",
            "Review a Share",
            [],
            None,
            "{payload: text from a link or QR code} → {kind, author, bytes, groups: [{id, label}], dropped: [key], presets: [{id, name, group, settings}]}: what the share would bring, cleaned (only shareable groups, every value in range, bounded); an invalid or oversized share is an error with a sentence for the person. Apply a preset's `settings` to the open photo with `develop.merge {settings, label}`; keep them with `share.save`",
            always,
            |_, p| {
                const C: &str = "share.review";
                let shared = share::decode(payload_param(p, C)?.as_bytes()).map_err(|e| bad(C, e))?;
                Ok(review_json(&shared))
            }
        ),
        cmd!(
            "share.save",
            "Save a Share as Presets",
            [],
            None,
            "{payload, only?: [preset index], group?} → {ids: [presetId], skipped} adds the share's presets to the user's presets (group `Shared` unless given or named by the share); one already there is skipped",
            always,
            |s, p| {
                const C: &str = "share.save";
                let shared = share::decode(payload_param(p, C)?.as_bytes()).map_err(|e| bad(C, e))?;
                let only: Option<Vec<usize>> = p
                    .get("only")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_u64).filter_map(|i| usize::try_from(i).ok()).collect());
                let group = str_param(p, "group").map(|g| share::clean_text(g, share::MAX_NAME)).filter(|g| !g.is_empty());
                let list: Vec<Preset> = shared
                    .presets
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| only.as_ref().is_none_or(|o| o.contains(i)))
                    .map(|(_, mut x)| {
                        if let Some(g) = &group {
                            x.group = g.clone();
                        }
                        x
                    })
                    .collect();
                if list.is_empty() {
                    return Err(bad(C, "no preset chosen"));
                }
                let total = list.len();
                let ids = s.add_presets(list);
                if !ids.is_empty() {
                    s.save_prefs()?;
                }
                Ok(json!({"ids": ids, "skipped": total - ids.len()}))
            }
        ),
        cmd!(
            query "share.kinds",
            "Share Kinds",
            [],
            None,
            "{} → [\"edit\", \"preset\"]",
            always,
            |_, _| Ok(json!([Kind::Edit, Kind::Preset]))
        ),
    ]
}
