//! `faces.place` / `faces.setPlace`: whether the people in the photos are found on this device or on the sync server
//! (see [`crate::people_place`]).

use serde_json::Value;

use super::{CommandSpec, always, bad, cmd};
use crate::people_place::PeoplePlace;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            query "faces.place",
            "Where People Are Found",
            [],
            None,
            "{} → {place: server|device, chosen: server|device|null, signedIn, serverFinds: bool|null, serverAnswers: bool|null} — which of the two looks for people in the photos. `chosen` null: nobody chose, so it is the server while it finds this user's people (or never answered yet), else this device. serverFinds is what the server said last, kept while it doesn't answer; serverAnswers is whether it answered when last asked (null: not asked yet)",
            always,
            |s, _| Ok(s.people_place_json())
        ),
        cmd!(
            "faces.setPlace",
            "Choose Where People Are Found",
            [],
            None,
            "{place: server|device|auto} → faces.place — `server`: this device never looks for people in the library's photos by itself, also while the server doesn't answer; it waits for it. `device`: this device looks (once recognition is on, faces.enable), whatever the server does. `auto`: as the server has it. Saved with the library; what was found so far is kept",
            always,
            |s, p| {
                const C: &str = "faces.setPlace";
                let place = match p.get("place").and_then(Value::as_str) {
                    Some("auto") => None,
                    Some(key) => Some(PeoplePlace::from_key(key).ok_or_else(|| bad(C, format!("`{key}` is not a place (server|device|auto)")))?),
                    None => return Err(bad(C, "missing `place`")),
                };
                s.set_people_place(place)?;
                Ok(s.people_place_json())
            }
        ),
    ]
}
