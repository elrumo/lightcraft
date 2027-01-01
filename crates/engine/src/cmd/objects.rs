//! The things in photos: turning the search for them on, getting its model, and what the library's photos show. The
//! filter itself is `library.filter {objects: [{thing, min?, max?}]}`.

use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd};
use crate::vision::{OBJECTS_BYTES, OBJECTS_LICENSE_NAME, OBJECTS_LICENSE_URL};

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "vision.setObjects",
            "Find Things in Photos",
            [],
            None,
            "{on: bool} — whether photos are looked at for everyday things (people, animals, vehicles, furniture, food: 80 kinds) when they are indexed (vision.index), so the library can be filtered by what they show and how many of it (library.filter {objects}). Off until turned on (the model is a download of its own, vision.objects.download); what was found stays usable when it is turned off; saved with the library → {enabled}",
            always,
            |s, p| {
                let on = p.get("on").and_then(Value::as_bool).ok_or_else(|| bad("vision.setObjects", "missing `on`"))?;
                s.vision.objects = on;
                s.save_prefs()?;
                Ok(json!({"enabled": on}))
            }
        ),
        cmd!(
            query "vision.objects",
            "Things in Photos",
            [],
            None,
            "{} — what the library's photos show, as the model found it, the most frequent first → {things: [{name, photos, most}], looked, photos, kinds: [name], model}. `most` is the most of it in one photo; `looked` of the library's `photos` have been looked at (hidden ones aren't counted); `kinds` are all the names library.filter {objects} takes; `model` is the model that finds them (vision.model.status → objects)",
            always,
            |s, _| {
                let (things, looked) = s.things();
                let things: Vec<Value> = things.iter().map(|t| json!({"name": t.name, "photos": t.photos, "most": t.most})).collect();
                let photos = s.catalog.photos().filter(|p| p.in_library() && !s.catalog.is_hidden(p)).count();
                Ok(json!({"things": things, "looked": looked, "photos": photos, "kinds": &lightcraft_vision::objects::CLASSES[..], "model": s.objects_status()}))
            }
        ),
        cmd!(
            query "vision.objects.download",
            "Download the Model That Finds Things in Photos",
            [],
            None,
            "{acknowledged: true} — download the model that finds things in photos (Megvii's YOLOX-S, about 36 MB, Apache License 2.0, not LightCraft's) in the background; only after the user agreed to it. Watch vision.model.status → objects.download; vision.objects.cancel stops it (it resumes later) → {started, installed, downloading}",
            always,
            |s, p| {
                let c = "vision.objects.download";
                if p.get("acknowledged").and_then(Value::as_bool) != Some(true) {
                    return Err(bad(
                        c,
                        format!(
                            "the model that finds things in photos is a {:.0} MB download under the {OBJECTS_LICENSE_NAME} ({OBJECTS_LICENSE_URL}): pass `acknowledged: true` once the user has agreed to download it",
                            OBJECTS_BYTES as f64 / 1e6
                        ),
                    ));
                }
                let started = s.vision.start_objects_download(&s.activity).map_err(|e| bad(c, e))?;
                Ok(json!({"started": started, "installed": s.vision.objects_installed(), "downloading": s.vision.objects_download_status()["running"]}))
            }
        ),
        cmd!(
            query "vision.objects.cancel",
            "Cancel the Download of the Model That Finds Things",
            [],
            None,
            "{} — stop the download (what has arrived is kept, and a new download resumes from it) → {cancelled}",
            always,
            |s, _| Ok(json!({"cancelled": s.vision.cancel_objects_download()}))
        ),
    ]
}
