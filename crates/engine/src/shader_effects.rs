//! A native (non-Rust) frontend's own shader effects: the shared document `shader-effects`, its own file in the library
//! (`shader-effects.json`), synced like the other shared documents ([`crate::cloud_sync`]: a server's
//! `/api/docs/shader-effects`, merged item by item; one record per effect through iCloud and a cloud folder).
//!
//! ```text
//! effect {id, fx}   id: 1 to 64 ASCII letters, digits, `_` or `-`; fx: the effect's source text, at most 64 KiB
//! ```
//!
//! The engine never reads an effect's text: the frontend that draws them checks one that came from another device
//! before it keeps or draws it, and gives each the id of its content, so the same effect added on two devices is one
//! item. A photo's edit names an effect by its id only, so the Rust renderers, which draw no such effects, leave that
//! layer out as before, and so does an older build, which doesn't know the document (a server that doesn't keep it
//! answers `404` and the rest of the sync goes on).
//!
//! What is read is hostile: an item whose id or text isn't one, or that repeats an id, is left out with a log line and
//! the others are kept, at most [`KEEP_MAX`].

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::cmd::{CommandSpec, always, bad, cmd};
use crate::{EngineError, Result, Session};

/// The shared document's name, and where the library keeps it.
pub const DOC: &str = "shader-effects";
pub const FILE: &str = "shader-effects.json";
/// Effects kept at most: twice what a frontend lets a person make (100), so two devices that made effects apart and then
/// meet lose none of them; `shaderEffects.add` refuses past it.
pub const KEEP_MAX: usize = 200;
/// An effect's text at most, in bytes.
pub const FX_MAX: usize = 64 << 10;
/// An id at most, in bytes.
const ID_MAX: usize = 64;

fn id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= ID_MAX && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Effect `v` as kept (`{id, fx}`, anything else it carries left out), or why not.
fn effect_of(v: &Value) -> std::result::Result<(&str, Value), &'static str> {
    let id = v.get("id").and_then(Value::as_str).filter(|i| id_ok(i)).ok_or("no id")?;
    let fx = v.get("fx").and_then(Value::as_str).filter(|f| !f.is_empty() && f.len() <= FX_MAX).ok_or("no text, or too long")?;
    Ok((id, json!({"id": id, "fx": fx})))
}

/// The effects of `items` that can be kept, in order, at most [`KEEP_MAX`], and how many were left out.
pub(crate) fn take(items: &[Value]) -> (Vec<Value>, usize) {
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    let mut dropped = 0;
    for v in items {
        match effect_of(v) {
            Ok((id, effect)) if kept.len() < KEEP_MAX && seen.insert(id.to_string()) => kept.push(effect),
            Ok(_) => dropped += 1,
            Err(why) => {
                log::warn!("shader effects: an item left out ({why})");
                dropped += 1;
            }
        }
    }
    (kept, dropped)
}

impl Session {
    /// Make `items` this library's effects (what can't be kept left out) and write them.
    pub(crate) fn set_shader_effects(&mut self, items: &[Value]) -> Result<()> {
        let (items, dropped) = take(items);
        if dropped > 0 {
            log::warn!("shader effects: {dropped} item(s) from elsewhere left out");
        }
        if items == self.shader_effects {
            return Ok(());
        }
        let json = serde_json::to_vec(&items).map_err(|e| EngineError::Other(format!("{FILE}: {e}")))?;
        if let Some(lib) = self.library.as_mut() {
            lib.write_shared(FILE, &json)?;
        }
        self.shader_effects = items;
        self.shader_effects_gen = self.shader_effects_gen.wrapping_add(1);
        Ok(())
    }

    /// Moves whenever the effects change (added, removed, brought by the sync, another library opened): a frontend reads
    /// them again when it does.
    pub fn shader_effects_generation(&self) -> u64 {
        self.shader_effects_gen
    }
}

fn list(s: &mut Session, _: &Value) -> Result<Value> {
    Ok(json!({"effects": s.shader_effects}))
}

fn add(s: &mut Session, p: &Value) -> Result<Value> {
    let c = "shaderEffects.add";
    let new = p.get("effects").and_then(Value::as_array).ok_or_else(|| bad(c, "missing `effects`: [{id, fx}]"))?;
    let mut items = s.shader_effects.clone();
    let mut added = Vec::new();
    for v in new {
        let (id, effect) = effect_of(v).map_err(|why| bad(c, format!("an effect that isn't one ({why})")))?;
        if items.iter().any(|e| e["id"] == id) {
            continue;
        }
        if items.len() >= KEEP_MAX {
            return Err(EngineError::Other(format!("limit: at most {KEEP_MAX} effects are kept")));
        }
        added.push(id.to_string());
        items.push(effect);
    }
    if !added.is_empty() {
        s.set_shader_effects(&items)?;
    }
    Ok(json!({"added": added, "count": s.shader_effects.len()}))
}

fn remove(s: &mut Session, p: &Value) -> Result<Value> {
    let c = "shaderEffects.remove";
    let ids: HashSet<&str> =
        p.get("ids").and_then(Value::as_array).ok_or_else(|| bad(c, "missing `ids`"))?.iter().filter_map(Value::as_str).collect();
    let items: Vec<Value> = s.shader_effects.iter().filter(|e| !e["id"].as_str().is_some_and(|i| ids.contains(i))).cloned().collect();
    let removed = s.shader_effects.len().saturating_sub(items.len());
    if removed > 0 {
        s.set_shader_effects(&items)?;
    }
    Ok(json!({"removed": removed, "count": s.shader_effects.len()}))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(query "shaderEffects.list", "Shader Effects", [], None,
            "{} → {effects: [{id, fx}]}: a native frontend's own shader effects, the shared document `shader-effects` (synced with the library), oldest first. Text from another device is unchecked: check it before drawing it",
            always, list),
        cmd!(query "shaderEffects.add", "Add Shader Effects", [], None,
            "{effects: [{id: 1-64 of A-Z a-z 0-9 _ -, fx: text up to 64 KiB}]} → {added: [id], count}: those whose id isn't there yet join the document, on this device and, through the sync, the others. Refused with `limit: …` past 200. Not an undo step",
            always, add),
        cmd!(query "shaderEffects.remove", "Remove Shader Effects", [], None,
            "{ids: [id]} → {removed, count}: on this device and, through the sync, the others. Not an undo step",
            always, remove),
    ]
}
