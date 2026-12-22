//! Preset groups made by name: they may stay empty, and can be renamed, starred and deleted.

use serde_json::{Value, json};

use super::{CommandSpec, always, bad, bool_or, cmd, str_param};
use crate::presets::MAX_GROUP_NAME;
use crate::{Result, Session};

/// The group name in `key`, trimmed.
fn group_param(p: &Value, key: &str, c: &str) -> Result<String> {
    let name = str_param(p, key).map(str::trim).filter(|n| !n.is_empty()).ok_or_else(|| bad(c, format!("missing {key}")))?;
    if name.chars().count() > MAX_GROUP_NAME {
        return Err(bad(c, format!("a group name is at most {MAX_GROUP_NAME} characters")));
    }
    Ok(name.to_string())
}

/// The name of a group that exists, exactly as stored: an imported group's name can have spaces
/// around it or run long, and trimming it would act on another group.
fn existing_group_param(p: &Value, key: &str, c: &str) -> Result<String> {
    // an empty name is a group too, when a preset was made in it: each command checks the group exists
    str_param(p, key).map(str::to_string).ok_or_else(|| bad(c, format!("missing {key}")))
}

fn create_group(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "preset.createGroup";
    let name = group_param(p, "name", C)?;
    if s.presets.created_groups().contains(&name) || s.presets.iter().any(|x| x.group == name) {
        return Err(bad(C, format!("there is already a group named “{name}”")));
    }
    s.presets.add_created_group(name.clone());
    Ok(json!({"name": name}))
}

/// `{group, name}`: a group already called `name` takes the presets in. `{name, to}`: that is refused.
fn rename_group(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "preset.renameGroup";
    if p.get("group").is_some() {
        let group = existing_group_param(p, "group", C)?;
        let name = str_param(p, "name").map(str::trim).filter(|n| !n.is_empty()).ok_or_else(|| bad(C, "missing name"))?.to_string();
        return rename_to(s, &group, &name);
    }
    let name = existing_group_param(p, "name", C)?;
    // the prompt confirmed as it opened: a name with spaces around it isn't trimmed by that
    let to = if str_param(p, "to") == Some(name.as_str()) { name.clone() } else { group_param(p, "to", C)? };
    // two groups don't merge by a slip of the keyboard: Move to Group does that
    if to != name && group_exists(s, &name) && group_exists(s, &to) {
        return Err(bad(C, format!("there is already a group named “{to}”")));
    }
    rename_to(s, &name, &to)
}

fn rename_to(s: &mut Session, group: &str, to: &str) -> Result<Value> {
    let renamed = if group == to { 0 } else { s.presets.iter().filter(|x| x.group == group).count() };
    let groups = s.rename_preset_group(group, to).map_err(|e| bad("preset.renameGroup", e))?;
    s.save_prefs()?;
    Ok(json!({"groups": groups, "name": to, "renamed": renamed}))
}

fn favorite_group(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "preset.favoriteGroup";
    let name = existing_group_param(p, "name", C)?;
    if !s.presets.created_groups().contains(&name) && !s.presets.iter().any(|x| x.group == name) {
        return Err(bad(C, format!("unknown group “{name}”")));
    }
    let favorite = bool_or(p, "favorite", !s.presets.favorite_groups().contains(&name));
    s.presets.set_favorite_group(&name, favorite);
    Ok(json!({"name": name, "favorite": favorite}))
}

/// Whether a group of exactly this name exists: it holds a preset, or was made by name.
pub(super) fn group_exists(s: &Session, name: &str) -> bool {
    s.presets.created_groups().contains(name) || s.presets.iter().any(|x| x.group == name)
}

/// `{group}`: the user's presets go and built-in ones in the group stay. `{name}`: a group holding built-in ones is refused.
fn delete_group(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "preset.deleteGroup";
    let name = if p.get("group").is_some() {
        existing_group_param(p, "group", C)?
    } else {
        let name = existing_group_param(p, "name", C)?;
        if s.presets.iter().any(|x| x.group == name && x.builtin) {
            return Err(bad(C, "a group holding built-in presets can't be deleted"));
        }
        name
    };
    // what the person was asked about: presets moved in since then aren't deleted unseen
    if let Some(expect) = p.get("expect") {
        let held = s.presets.iter().filter(|x| x.group == name && !x.builtin).count();
        expect_holds(s, &name, held, expect)?;
    }
    let deleted = s.delete_preset_group(&name).map_err(|e| bad(C, e))?;
    s.save_prefs()?;
    Ok(json!({"deleted": deleted}))
}

/// `expect` against what group `name` holds now: the ids of the presets it should hold, or how many. A preset
/// swapped for another leaves the count as it was, so the ids are what the panel sends. One that can't be
/// read refuses rather than turning the check off.
fn expect_holds(s: &Session, name: &str, held: usize, expect: &Value) -> Result<()> {
    const C: &str = "preset.deleteGroup";
    if let Some(ids) = expect.as_array() {
        let mut expected = ids.iter().map(|v| v.as_str().ok_or_else(|| bad(C, "expect must list preset ids"))).collect::<Result<Vec<_>>>()?;
        let mut now: Vec<&str> = s.presets.iter().filter(|x| x.group == name && !x.builtin).map(|x| x.id.as_str()).collect();
        expected.sort_unstable();
        now.sort_unstable();
        if expected != now {
            return Err(bad(C, "the group's presets changed since you were asked"));
        }
        return Ok(());
    }
    let expected = expect.as_u64().ok_or_else(|| bad(C, "expect must be a whole number or a list of preset ids"))?;
    if expected != held as u64 {
        return Err(bad(C, format!("the group now holds {held} presets, not {expected}")));
    }
    Ok(())
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "preset.createGroup",
            "New Preset Group",
            [],
            None,
            "{name (up to 100 characters)} → {name} — a group that stays listed and saved while it holds no preset; refused when a group has that name",
            always,
            create_group
        ),
        cmd!(
            "preset.renameGroup",
            "Rename Preset Group",
            [],
            None,
            "{group, name} (a group already called `name` takes the presets in) or {name, to (up to 100 characters)} (refused when a group is already named `to`) — the group and the user's presets in it, with its place, star and being hidden; refused for a group that doesn't exist or holds built-in or server presets (synced) → {groups, name: what it is called now, renamed: how many presets}",
            always,
            rename_group
        ),
        cmd!(
            "preset.favoriteGroup",
            "Favorite Preset Group",
            [],
            None,
            "{name, favorite?: bool (default: the opposite of now)} → {name, favorite} — a starred group, built-in ones included, is listed before the others; refused for a group that doesn't exist",
            always,
            favorite_group
        ),
        cmd!(
            "preset.deleteGroup",
            "Delete Preset Group",
            [],
            None,
            "{group} (built-in and server presets in it stay) or {name} (refused for a group holding them), expect?: the ids of the user's presets it should hold, or how many → {deleted} — the group and the user's presets in it; refused for a group that doesn't exist, and when `expect` is given and wrong (synced)",
            always,
            delete_group
        ),
    ]
}
