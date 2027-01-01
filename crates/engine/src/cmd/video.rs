//! Video clips: `video.info` (what the file says about itself) and `video.frame` (one picture of it).
//!
//! Both read the clip from its file in place, so they work for any size of clip and only on a computer that holds the
//! file (a photo that lives on a sync server is not a local file).

use lightcraft_color::log::LogProfile;
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd};
#[cfg(not(target_arch = "wasm32"))]
use super::{f64_or, str_param};
use crate::{Result, Session};

/// The clip `p` names (`id`, else the active photo) and the file it is in.
#[cfg(not(target_arch = "wasm32"))]
fn clip_of(s: &Session, c: &str, p: &Value) -> Result<(lightcraft_catalog::PhotoId, lightcraft_video::Clip<std::fs::File>)> {
    use lightcraft_catalog::{MediaKind, PhotoId, Source};
    let id = match p.get("id").filter(|v| !v.is_null()) {
        Some(v) => PhotoId(v.as_u64().ok_or_else(|| bad(c, "`id` must be a photo id"))?),
        None => s.active().ok_or_else(|| bad(c, "no photo selected: pass `id`"))?,
    };
    let photo = s.catalog.photo(id).ok_or_else(|| bad(c, format!("no photo {}", id.0)))?;
    if photo.kind != MediaKind::Video {
        return Err(bad(c, format!("photo {} is not a video", id.0)));
    }
    let Source::File { path } = &photo.source else { return Err(bad(c, "this clip is not a file on this computer")) };
    let clip = lightcraft_video::Clip::open_path(std::path::Path::new(path)).map_err(|e| bad(c, e.to_string()))?;
    Ok((id, clip))
}

#[cfg(not(target_arch = "wasm32"))]
fn info(s: &mut Session, p: &Value) -> Result<Value> {
    let (id, clip) = clip_of(s, "video.info", p)?;
    let v = clip.info();
    let edit = s.develop_of(id).and_then(|d| d.video).unwrap_or_default();
    Ok(json!({
        "photo": id.0,
        "duration": v.duration,
        "width": v.width,
        "height": v.height,
        "rotation": v.rotation,
        "fps": v.fps,
        "codec": v.codec,
        // the format as people write it ("10-bit 4:2:2 HEVC")
        "format": v.format,
        "bitDepth": v.bit_depth,
        "hdr": v.hdr,
        "hasAudio": v.has_audio,
        "frames": v.frames,
        "created": v.created,
        "gps": v.gps,
        "make": v.make,
        "model": v.model,
        // why this version's own decoders can't read the clip's pictures (null: they can; a frontend's may)
        "unsupported": v.unsupported,
        "trimStart": edit.trim_start,
        "trimEnd": edit.trim_end,
        "cover": edit.cover,
        "muted": edit.muted,
        "stabilize": edit.stabilize.unwrap_or(0.0),
        "denoise": edit.denoise.unwrap_or(0.0),
        // the log profile the clip is read with, and the one its file names
        "log": edit.log.map(LogProfile::id),
        "fileLog": v.log.map(LogProfile::id),
        // the clip's edits this engine's `video.export` leaves out (a native frontend's)
        "notApplied": crate::video_export::not_applied(&edit),
    }))
}

#[cfg(not(target_arch = "wasm32"))]
fn frame(s: &mut Session, p: &Value) -> Result<Value> {
    use base64::Engine as _;
    const C: &str = "video.frame";
    let (id, clip) = clip_of(s, C, p)?;
    let edge = f64_or(p, "maxEdge", 1024.0);
    if !(16.0..=4096.0).contains(&edge) {
        return Err(bad(C, "`maxEdge` must be between 16 and 4096"));
    }
    let edge = edge as usize;
    let asked = p.get("time").filter(|v| !v.is_null());
    let edit = s.develop_of(id).and_then(|d| d.video).unwrap_or_default();
    let cover = edit.cover;
    // (with `edits`, the picture as an export shows it: the develop settings applied and the crop, a log clip read with its profile)
    let edits = p.get("edits").and_then(Value::as_bool).unwrap_or(false);
    let clip = clip.with_log(edit.log.filter(|_| edits));
    let (img, time) = match (asked, cover) {
        (Some(t), _) => {
            let t = t.as_f64().filter(|t| t.is_finite()).ok_or_else(|| bad(C, "`time` must be a number of seconds"))?;
            clip.frame_at(t, edge).map(|img| (img, t))
        }
        // (the poster frame the clip was given, else the library's pick, and its time: a frontend that draws a paused clip
        // itself draws the same picture)
        (None, Some(c)) => clip.frame_at(c, edge).map(|img| (img, c)),
        (None, None) => clip.poster_timed(edge),
    }
    .map_err(|e| bad(C, e.to_string()))?;
    let img = if img.width.max(img.height) > edge {
        lightcraft_raster::resample::fit(&img, edge, edge, lightcraft_raster::resample::Filter::Mitchell)
    } else {
        img
    };
    let photo = s.catalog.photo(id).ok_or_else(|| bad(C, "no photo"))?;
    let out = crate::video_export::finish_picture(
        img,
        &crate::media::source_info(photo),
        &photo.develop,
        &lightcraft_pipeline::RenderRequest::fit(edge, edge),
        edits,
        time,
    );
    let path = str_param(p, "path");
    let jpeg = path.is_some_and(|f| f.to_lowercase().ends_with(".jpg") || f.to_lowercase().ends_with(".jpeg"));
    let format = if jpeg { crate::export::ExportFormat::Jpeg } else { crate::export::ExportFormat::Png };
    let bytes =
        crate::export::encode_image(&out, &crate::export::ExportOptions { format, ..Default::default() }).map_err(|e| bad(C, e.to_string()))?;
    let mut r = json!({"photo": id.0, "time": time, "width": out.width, "height": out.height});
    match path {
        Some(f) => {
            lightcraft_catalog::safe_file::write_atomic(std::path::Path::new(f), &bytes).map_err(|e| bad(C, format!("{f}: {e}")))?;
            r["path"] = json!(f);
        }
        None => r["png"] = json!(base64::engine::general_purpose::STANDARD.encode(&bytes)),
    }
    Ok(r)
}

#[cfg(target_arch = "wasm32")]
fn info(_: &mut Session, _: &Value) -> Result<Value> {
    Err(bad("video.info", "reading a clip needs its file on disk"))
}

#[cfg(target_arch = "wasm32")]
fn frame(_: &mut Session, _: &Value) -> Result<Value> {
    Err(bad("video.frame", "reading a clip needs its file on disk"))
}

/// The clip `p` names (`id`, else the active photo), which must be a video: its id and length.
fn clip_target(s: &Session, c: &str, p: &Value) -> Result<(lightcraft_catalog::PhotoId, f64)> {
    use lightcraft_catalog::{MediaKind, PhotoId};
    let id = match p.get("id").filter(|v| !v.is_null()) {
        Some(v) => PhotoId(v.as_u64().ok_or_else(|| bad(c, "`id` must be a photo id"))?),
        None => s.active().ok_or_else(|| bad(c, "no photo selected: pass `id`"))?,
    };
    let photo = s.catalog.photo(id).ok_or_else(|| bad(c, format!("no photo {}", id.0)))?;
    if photo.kind != MediaKind::Video {
        return Err(bad(c, format!("photo {} is not a video", id.0)));
    }
    let length = photo.duration.filter(|d| d.is_finite() && *d > 0.0).ok_or_else(|| bad(c, "the length of this clip is not known"))?;
    Ok((id, length))
}

/// A time in the clip from `p[key]`: `Ok(None)` for `null`, an error for anything but a number of seconds in `0..=length`.
fn seconds(p: &Value, key: &str, c: &str, length: f64) -> Result<Option<f64>> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let t = v.as_f64().filter(|t| t.is_finite()).ok_or_else(|| bad(c, format!("`{key}` must be a number of seconds")))?;
            if !(0.0..=length).contains(&t) {
                return Err(bad(c, format!("`{key}` {t} is outside the clip (0 to {length:.2} seconds)")));
            }
            Ok(Some(t))
        }
    }
}

/// The shortest part of a clip a trim may keep.
const MIN_KEPT: f64 = 0.1;

fn set_trim(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "video.setTrim";
    let (id, length) = clip_target(s, C, p)?;
    if p.get("start").is_none() && p.get("end").is_none() {
        return Err(bad(C, "pass `start` and / or `end` (seconds; null puts that end back)"));
    }
    let mut d = (*s.develop_of(id).ok_or_else(|| bad(C, "no photo"))?).clone();
    let mut v = d.video.unwrap_or_default();
    if p.get("start").is_some() {
        v.trim_start = seconds(p, "start", C, length)?.filter(|t| *t > 0.0);
    }
    if p.get("end").is_some() {
        v.trim_end = seconds(p, "end", C, length)?.filter(|t| *t < length);
    }
    if v.trim_end.unwrap_or(length) - v.trim_start.unwrap_or(0.0) < MIN_KEPT {
        return Err(bad(C, format!("the kept part must be at least {MIN_KEPT} seconds long")));
    }
    d.video = Some(v).filter(|v| !v.is_empty());
    // (trims of one clip in a row are one undo step: a frontend's trim bar sends one per drag)
    let before = (s.commits(), s.undo_depth());
    s.set_develop(id, d, "Trim Video")?;
    s.join_repeated(id, "Trim Video", before);
    Ok(json!({"photo": id.0, "start": v.trim_start, "end": v.trim_end, "length": v.trim_end.unwrap_or(length) - v.trim_start.unwrap_or(0.0)}))
}

fn set_cover(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "video.setCover";
    let (id, length) = clip_target(s, C, p)?;
    if p.get("time").is_none() {
        return Err(bad(C, "pass `time` (seconds; null puts the library's own pick back)"));
    }
    let time = seconds(p, "time", C, length)?;
    let mut d = (*s.develop_of(id).ok_or_else(|| bad(C, "no photo"))?).clone();
    let mut v = d.video.unwrap_or_default();
    v.cover = time;
    d.video = Some(v).filter(|v| !v.is_empty());
    s.set_develop(id, d, "Set Poster Frame")?;
    // (the pictures decoded for the old frame are of no use)
    s.media.forget(id);
    Ok(json!({"photo": id.0, "cover": time}))
}

fn set_muted(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "video.setMuted";
    let (id, _) = clip_target(s, C, p)?;
    let muted = p.get("muted").and_then(Value::as_bool).ok_or_else(|| bad(C, "pass `muted`: true or false"))?;
    let mut d = (*s.develop_of(id).ok_or_else(|| bad(C, "no photo"))?).clone();
    let mut v = d.video.unwrap_or_default();
    if v.muted == muted {
        return Ok(json!({"photo": id.0, "muted": muted, "changed": false}));
    }
    v.muted = muted;
    d.video = Some(v).filter(|v| !v.is_empty());
    s.set_develop(id, d, if muted { "Mute Video" } else { "Unmute Video" })?;
    Ok(json!({"photo": id.0, "muted": muted, "changed": true}))
}

/// Change clip `id`'s own edits with `change`, as one undo step named `label` (`join`: steps of one clip in a row, with nothing else between,
/// are one, as a slider's drag sends them). The edits as they are now, and whether they changed.
fn change_video(
    s: &mut Session,
    c: &str,
    id: lightcraft_catalog::PhotoId,
    label: &'static str,
    join: bool,
    change: impl FnOnce(&mut lightcraft_develop::VideoEdit),
) -> Result<(lightcraft_develop::VideoEdit, bool)> {
    let mut d = (*s.develop_of(id).ok_or_else(|| bad(c, "no photo"))?).clone();
    let was = d.video.unwrap_or_default();
    let mut v = was;
    change(&mut v);
    if v == was {
        return Ok((v, false));
    }
    d.video = Some(v).filter(|v| !v.is_empty());
    let before = (s.commits(), s.undo_depth());
    s.set_develop(id, d, label)?;
    if join {
        s.join_repeated(id, label, before);
    }
    Ok((v, true))
}

/// `p[key]` as a number in `range`, `Ok(None)` for `null` (and for `plain`, the value that means "as recorded"), an error for anything else.
fn level(p: &Value, key: &str, c: &str, range: std::ops::RangeInclusive<f64>, plain: Option<f64>) -> Result<Option<f64>> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let x = v
                .as_f64()
                .filter(|x| x.is_finite() && range.contains(x))
                .ok_or_else(|| bad(c, format!("`{key}` must be a number from {} to {} (null: as recorded)", range.start(), range.end())))?;
            Ok(Some(x).filter(|x| plain.is_none_or(|plain| (x - plain).abs() > 1e-6)))
        }
    }
}

/// `p[key]` as true or false when it is there.
fn flag(p: &Value, key: &str, c: &str) -> Result<Option<bool>> {
    match p.get(key) {
        None => Ok(None),
        Some(v) => v.as_bool().map(Some).ok_or_else(|| bad(c, format!("`{key}` must be true or false"))),
    }
}

fn set_speed(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "video.setSpeed";
    let (id, _) = clip_target(s, C, p)?;
    if p.get("speed").is_none() && p.get("smooth").is_none() {
        return Err(bad(C, "pass `speed` (0.25 to 4; null or 1: as recorded) and / or `smooth`"));
    }
    let speed = p.get("speed").map(|_| level(p, "speed", C, lightcraft_develop::VideoEdit::SPEEDS, Some(1.0))).transpose()?;
    let smooth = flag(p, "smooth", C)?;
    let (v, changed) = change_video(s, C, id, "Video Speed", false, |v| {
        if let Some(speed) = speed {
            v.speed = speed;
        }
        if let Some(smooth) = smooth {
            v.smooth = smooth;
        }
    })?;
    Ok(json!({"photo": id.0, "speed": v.rate(), "smooth": v.smooth, "changed": changed}))
}

fn set_volume(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "video.setVolume";
    let (id, _) = clip_target(s, C, p)?;
    if p.get("volume").is_none() {
        return Err(bad(C, "pass `volume`: 0 to 1 (null or 1: as recorded)"));
    }
    let volume = level(p, "volume", C, 0.0..=1.0, Some(1.0))?;
    // (a slider sends a step per move: the steps of one drag are one undo step)
    let (v, changed) = change_video(s, C, id, "Video Volume", true, |v| v.volume = volume)?;
    Ok(json!({"photo": id.0, "volume": v.volume.unwrap_or(1.0), "muted": v.muted, "changed": changed}))
}

fn set_frame_rate(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "video.setFrameRate";
    let (id, _) = clip_target(s, C, p)?;
    if p.get("fps").is_none() && p.get("motionBlur").is_none() {
        return Err(bad(C, "pass `fps` (1 to 120; null: the clip's own) and / or `motionBlur`"));
    }
    let fps = p.get("fps").map(|_| level(p, "fps", C, lightcraft_develop::VideoEdit::FPS, None)).transpose()?;
    let blur = flag(p, "motionBlur", C)?;
    let (v, changed) = change_video(s, C, id, "Video Frame Rate", false, |v| {
        if let Some(fps) = fps {
            v.fps = fps;
        }
        if let Some(blur) = blur {
            v.motion_blur = blur;
        }
    })?;
    Ok(json!({"photo": id.0, "fps": v.fps, "motionBlur": v.motion_blur, "changed": changed}))
}

fn set_stabilize(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "video.setStabilize";
    let (id, _) = clip_target(s, C, p)?;
    if p.get("strength").is_none() {
        return Err(bad(C, "pass `strength`: 0 to 100 (null or 0: not steadied)"));
    }
    let strength = level(p, "strength", C, lightcraft_develop::VideoEdit::STRENGTH, Some(0.0))?;
    // (a slider sends a step per move: the steps of one drag are one undo step)
    let (v, changed) = change_video(s, C, id, "Stabilize Video", true, |v| v.stabilize = strength)?;
    Ok(json!({"photo": id.0, "strength": v.stabilize.unwrap_or(0.0), "changed": changed}))
}

fn set_denoise(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "video.setDenoise";
    let (id, _) = clip_target(s, C, p)?;
    if p.get("strength").is_none() {
        return Err(bad(C, "pass `strength`: 0 to 100 (null or 0: none)"));
    }
    let strength = level(p, "strength", C, lightcraft_develop::VideoEdit::STRENGTH, Some(0.0))?;
    let (v, changed) = change_video(s, C, id, "Video Noise Reduction", true, |v| v.denoise = strength)?;
    Ok(json!({"photo": id.0, "strength": v.denoise.unwrap_or(0.0), "changed": changed}))
}

fn set_log(s: &mut Session, p: &Value) -> Result<Value> {
    use lightcraft_catalog::{MediaKind, Op};
    const C: &str = "video.setLog";
    let log = match p.get("log") {
        None => return Err(bad(C, "pass `log`: a profile's id (`video.logProfiles` lists them), or null for a clip that isn't log")),
        Some(Value::Null) => None,
        Some(v) => {
            Some(v.as_str().and_then(LogProfile::from_id).ok_or_else(|| bad(C, format!("no log profile {v}: `video.logProfiles` lists them")))?)
        }
    };
    let ids = match super::photo_ids(p, C)? {
        Some(ids) => ids,
        None => vec![clip_target(s, C, p)?.0],
    };
    let mut ops = Vec::new();
    let mut clips = Vec::new();
    for id in ids {
        let photo = s.catalog.photo(id).ok_or_else(|| bad(C, format!("no photo {}", id.0)))?;
        let was = photo.develop.video.unwrap_or_default();
        if photo.kind != MediaKind::Video || was.log == log || clips.contains(&id) {
            continue;
        }
        let mut d = (*photo.develop).clone();
        d.video = Some(lightcraft_develop::VideoEdit { log, ..was }).filter(|v| !v.is_empty());
        ops.push(Op::SetDevelop { id, settings: std::sync::Arc::new(d), label: "Log Profile".into(), edited: Some((s.clock)()) });
        clips.push(id);
    }
    if !ops.is_empty() {
        s.commit("Log Profile", Op::Batch { ops })?;
        // (the pictures decoded with the old profile are of no use)
        clips.iter().for_each(|id| s.media.forget(*id));
    }
    Ok(json!({"log": log.map(LogProfile::id), "changed": clips.iter().map(|id| id.0).collect::<Vec<_>>()}))
}

/// Whether a clip that is shown as it was recorded looks like log footage, and the profile to offer for it: the one most clips of the same
/// camera here are read with, else the one its maker's cameras usually record.
fn detect_log(s: &mut Session, p: &Value) -> Result<Value> {
    use lightcraft_color::{SRGB, WORKING, transfer::linear_to_srgb};
    const C: &str = "video.detectLog";
    let (id, _) = clip_target(s, C, p)?;
    let Some(photo) = s.catalog.photo(id) else { return Err(bad(C, "no photo")) };
    let log = crate::media::clip_log(photo);
    let (make, model) = photo.meta.make_and_model();
    let (make, model, file) = (make.to_string(), model.to_string(), photo.file_name.clone());
    if let Some(log) = log {
        return Ok(json!({"photo": id.0, "looksLog": false, "log": log.id(), "suggested": null}));
    }
    let src = s.source_now(id, crate::media::SourceLevel::Thumb).map_err(|e| bad(C, e))?;
    let to_srgb = WORKING.to_space(&SRGB);
    let step = (src.data.len() / 20_000).max(1);
    let shown: Vec<[f32; 3]> = src.data.iter().step_by(step).map(|c| to_srgb.apply_f32(*c).map(|v| linear_to_srgb(v.clamp(0.0, 1.0)))).collect();
    if !lightcraft_color::log::looks_like_log(&shown) {
        return Ok(json!({"photo": id.0, "looksLog": false, "log": null, "suggested": null}));
    }
    let used = s
        .catalog
        .photos()
        .filter(|o| o.is_video() && o.meta.make_and_model() == (make.as_str(), model.as_str()))
        .filter_map(|o| crate::media::clip_log(o));
    let suggested = most_common(used).or_else(|| LogProfile::usual(&make)).or_else(|| {
        // (a clip whose camera isn't in its file, which editors and apps leave out: that of the photos it was shot among)
        let prefix = camera_prefix(&file).filter(|_| make.is_empty())?;
        let makers =
            s.catalog.photos().filter(|o| camera_prefix(&o.file_name) == Some(prefix)).map(|o| o.meta.make_and_model().0).filter(|m| !m.is_empty());
        most_common(makers).and_then(LogProfile::usual)
    });
    Ok(json!({"photo": id.0, "looksLog": true, "log": null, "suggested": suggested.map(LogProfile::id)}))
}

/// What there is most of in `items`, the first of several.
fn most_common<T: PartialEq>(items: impl Iterator<Item = T>) -> Option<T> {
    let mut counted: Vec<(T, usize)> = Vec::new();
    for item in items {
        match counted.iter_mut().find(|(i, _)| *i == item) {
            Some((_, n)) => *n += 1,
            None => counted.push((item, 1)),
        }
    }
    let most = counted.iter().map(|(_, n)| *n).max()?;
    counted.into_iter().find(|(_, n)| *n == most).map(|(item, _)| item)
}

/// The four characters a camera begins its files' names with (`2V2A` of `2V2A0001.CR3`; the rest is the picture's number), when they say anything: every phone
/// and many cameras write `IMG_`.
fn camera_prefix(file: &str) -> Option<&str> {
    let (prefix, number) = file.split_at_checked(4)?;
    (number.len() > 4 && number.bytes().take(4).all(|b| b.is_ascii_digit()) && !prefix.eq_ignore_ascii_case("IMG_")).then_some(prefix)
}

fn log_profiles(_: &mut Session, _: &Value) -> Result<Value> {
    Ok(json!({"profiles": LogProfile::ALL.iter().map(|p| json!({"id": p.id(), "name": p.name(), "maker": p.maker()})).collect::<Vec<_>>()}))
}

fn export(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "video.export";
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (s, p);
        Err(bad(C, "video export needs the desktop app, a phone or lightcraft-cli"))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let wait = p.get("wait").and_then(Value::as_bool).unwrap_or(false);
        crate::video_export::start(s, p, wait).map_err(|e| bad(C, e))
    }
}

fn export_status(s: &mut Session, _: &Value) -> Result<Value> {
    Ok(s.video_export.as_ref().map_or_else(|| json!({"running": false}), |r| r.json()))
}

/// Where a clip can be played from: its file on this computer, or (for a synced clip whose original has not come yet)
/// nothing until `sync.downloadOriginals` brings it. A frontend with a system player plays `path`.
fn source(s: &mut Session, p: &Value) -> Result<Value> {
    use lightcraft_catalog::{MediaKind, PhotoId, Source};
    const C: &str = "video.source";
    let id = match p.get("id").filter(|v| !v.is_null()) {
        Some(v) => PhotoId(v.as_u64().ok_or_else(|| bad(C, "`id` must be a photo id"))?),
        None => s.active().ok_or_else(|| bad(C, "no photo selected: pass `id`"))?,
    };
    let photo = s.catalog.photo(id).ok_or_else(|| bad(C, format!("no photo {}", id.0)))?;
    if photo.kind != MediaKind::Video {
        return Err(bad(C, format!("photo {} is not a video", id.0)));
    }
    let Source::File { path } = &photo.source else { return Err(bad(C, "this clip is not a file")) };
    // (a synced photo's path names its place on the server until its original is downloaded)
    let remote = path.starts_with(lightcraft_catalog::sync::PATH_PREFIX);
    let here = !remote && std::path::Path::new(path).is_file();
    let edit = photo.develop.video.unwrap_or_default();
    Ok(json!({
        "photo": id.0,
        "path": here.then_some(path),
        "available": here,
        "remote": remote,
        "duration": photo.duration,
        "trimStart": edit.trim_start,
        "trimEnd": edit.trim_end,
        "cover": edit.cover,
        "muted": edit.muted,
        "speed": edit.rate(),
        "smooth": edit.smooth,
        "volume": edit.volume.unwrap_or(1.0),
        "fps": edit.fps,
        "motionBlur": edit.motion_blur,
        "stabilize": edit.stabilize.unwrap_or(0.0),
        "denoise": edit.denoise.unwrap_or(0.0),
        "log": edit.log.map(LogProfile::id),
    }))
}

/// Where a system player can stream a synced clip from while its original is still on the server (the server answers byte ranges).
fn stream(s: &mut Session, p: &Value) -> Result<Value> {
    use lightcraft_catalog::{MediaKind, PhotoId};
    const C: &str = "video.stream";
    let id = match p.get("id").filter(|v| !v.is_null()) {
        Some(v) => PhotoId(v.as_u64().ok_or_else(|| bad(C, "`id` must be a photo id"))?),
        None => s.active().ok_or_else(|| bad(C, "no photo selected: pass `id`"))?,
    };
    let photo = s.catalog.photo(id).ok_or_else(|| bad(C, format!("no photo {}", id.0)))?;
    if photo.kind != MediaKind::Video {
        return Err(bad(C, format!("photo {} is not a video", id.0)));
    }
    if !crate::cloud_sync::is_remote(photo) {
        return Err(bad(C, "this clip's file is on this computer: play it from `video.source`'s `path`"));
    }
    let t = s.sync_stream_target(photo).ok_or_else(|| bad(C, "this device isn't signed in to the sync server"))?;
    Ok(json!({"photo": id.0, "url": t.url, "authorization": format!("Bearer {}", t.token)}))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "video.setTrim",
            "Trim Video",
            [],
            None,
            "{id?, start?: seconds | null, end?: seconds | null} → {photo, start, end, length} — keep only the part of a video clip between `start` and `end` (a missing key is left as it is, null puts that end back); at least 0.1 s must stay. Trims of one clip in a row, with nothing else between, are one undo step; the file is not touched, playback and export honour it",
            always,
            set_trim
        ),
        cmd!(
            "video.setCover",
            "Set Poster Frame",
            [],
            None,
            "{id?, time: seconds | null} → {photo, cover} — the picture that stands for a video clip in the grid and the loupe, as the clip shows at `time`; null puts the library's own pick back. One undo step",
            always,
            set_cover
        ),
        cmd!(
            "video.setMuted",
            "Mute Video",
            [],
            None,
            "{id?, muted: bool} → {photo, muted, changed} — the clip plays and is exported without its sound (true) or with it (false); the file is not touched. One undo step",
            always,
            set_muted
        ),
        cmd!(
            "video.setSpeed",
            "Video Speed",
            [],
            None,
            "{id?, speed?: 0.25–4 | null, smooth?: bool} → {photo, speed, smooth, changed} — how fast a video clip plays and is exported (null or 1: as recorded); the trim stays in the clip's own seconds. `smooth`: a frontend that can make pictures between the clip's own (frame interpolation) does so for a slowed clip; elsewhere each picture is held. A missing key is left as it is. One undo step",
            always,
            set_speed
        ),
        cmd!(
            "video.setVolume",
            "Video Volume",
            [],
            None,
            "{id?, volume: 0–1 | null} → {photo, volume, muted, changed} — the level of a video clip's sound as it plays and is exported (null or 1: as recorded); mute (`video.setMuted`) is apart from it and keeps it. Steps of one clip in a row, with nothing else between, are one undo step (a slider's drag)",
            always,
            set_volume
        ),
        cmd!(
            "video.setFrameRate",
            "Video Frame Rate",
            [],
            None,
            "{id?, fps?: 1–120 | null, motionBlur?: bool} → {photo, fps, motionBlur, changed} — the pictures a second a video clip plays and is exported at (null: the clip's own): a lower rate holds each picture longer, a film's cadence (24, 18, 12). `motionBlur`: a frontend that can blur each picture along its motion does so; elsewhere it has no effect. A missing key is left as it is. One undo step",
            always,
            set_frame_rate
        ),
        cmd!(
            "video.setStabilize",
            "Stabilize Video",
            [],
            None,
            "{id?, strength: 0–100 | null} → {photo, strength, changed} — how much a frontend steadies a video clip's camera as it plays and is exported (null or 0: not at all): it measures how the camera moved, smooths that path and moves each picture onto it, zoomed in to hide the edges that uncovers (more strength, a steadier picture and a tighter one). This engine's own `video.export` doesn't steady a clip (its answer and `video.info` name it in `notApplied`). Steps of one clip in a row, with nothing else between, are one undo step (a slider's drag)",
            always,
            set_stabilize
        ),
        cmd!(
            "video.setDenoise",
            "Video Noise Reduction",
            [],
            None,
            "{id?, strength: 0–100 | null} → {photo, strength, changed} — how much noise a frontend takes out of a video clip's pictures with the pictures around each one (temporal noise reduction; null or 0: none), as it plays and is exported; apart from the develop settings' noise reduction, which works within each picture. This engine's own `video.export` doesn't do it (its answer and `video.info` name it in `notApplied`). Steps of one clip in a row, with nothing else between, are one undo step (a slider's drag)",
            always,
            set_denoise
        ),
        cmd!(
            "video.setLog",
            "Log Profile",
            [],
            None,
            "{id? | ids?: [photo id], log: profile id | null} → {log, changed: [photo id]} — the log profile a video clip was recorded with (`video.logProfiles`), or null for an ordinary picture. With one, the clip is read back to the light its camera saw and developed as a raw is: exposure, white balance and highlights work on that light, and the picture gets the normal contrast and colour of a raw instead of the flat, grey one in the file. Poster, grid, `video.frame` with `edits` and `video.export` follow it. A clip whose file names its profile is imported with it. `ids` sets several clips at once (photos among them are left alone). One undo step",
            always,
            set_log
        ),
        cmd!(
            query "video.logProfiles",
            "Log Profiles",
            [],
            None,
            "{} → {profiles: [{id, name, maker}]} — the cameras' log profiles this version reads, for `video.setLog`, maker by maker",
            always,
            log_profiles
        ),
        cmd!(
            query "video.detectLog",
            "Looks Like Log Footage",
            [],
            None,
            "{id?} → {photo, looksLog, log, suggested} — whether a clip shown as it was recorded looks like log footage (flat, grey, no black or white in it: a guess to ask a person about, never to act on), the log profile it is read with already, and the one to offer: what most clips of the same camera in the library are read with, else the one its maker's cameras usually record, the maker of a clip that doesn't name its camera being that of the photos whose file names begin alike (null: not known)",
            always,
            detect_log
        ),
        cmd!(
            "video.export",
            "Export Video",
            [],
            None,
            "{id?, path: \"….mp4\", maxEdge?: 64–8192 (the long edge; default the clip's own), quality?: \"smaller\"|\"balanced\"|\"better\", fps?: 1–120 (this file's pictures a second, held or dropped; default the clip's), sound?: true (false: no sound in the file), edits?: true (apply the develop settings to every picture), trim?: true (keep only the trimmed part), wait?: false} → {taskId, background, path, frames, width, height, notApplied} (with `wait`: {path, frames, width, height, seconds, bytes, audio, fps, notApplied}) — write a video clip again as an H.264 MP4 with its edits, the part kept at its speed and frame rate (`video.setSpeed`, `video.setFrameRate`: pictures held, none made between), and its sound as recorded (none when it is muted or at volume 0, or at another speed: this encoder copies the sound and can't retime or level it). `notApplied` names the clip's edits it leaves out: `stabilize` and `denoise`, which only a frontend that measures the camera's motion applies, and `motionBlur` and `smooth` (a slowed clip's only), a frontend's frame interpolation (empty with `edits: false`). In the background with a row in the activity stack (`activity.cancel {id}` stops it, leaving no file); `video.exportStatus` reads how it goes. Never overwrites an original",
            always,
            export
        ),
        cmd!(
            query "video.exportStatus",
            "Video Export Status",
            [],
            None,
            "{} → {running, taskId, path, done, total, cancelled, result?, error?} — the video export running or the last one",
            always,
            export_status
        ),
        cmd!(
            query "video.source",
            "Video Source",
            [],
            None,
            "{id?} → {photo, path, available, remote, duration, trimStart, trimEnd, cover, muted, speed, smooth, volume, fps, motionBlur, stabilize, denoise, log} — where a video clip can be played from (and, from the library alone, how it is trimmed): `path` is its file on this computer (null when it is not here: `remote` says it is a synced clip whose original is still on the server, which `sync.downloadOriginals` brings)",
            always,
            source
        ),
        cmd!(
            query "video.stream",
            "Video Stream",
            [],
            None,
            "{id?} → {photo, url, authorization} — where a frontend's system player can play a synced clip from while its original is still on the sync server, with no wait for the download: GET `url` with the header `Authorization: <authorization>` (byte ranges are answered, so playback starts at once and seeks). Fails for a clip whose file is on this computer and when this device isn't signed in. The authorization is this device's own sign-in: keep it out of logs",
            always,
            stream
        ),
        cmd!(
            query "video.info",
            "Video Info",
            [],
            None,
            "{id?} → {photo, duration, width, height, rotation, fps, codec, format, bitDepth, hdr, hasAudio, frames, created, gps, make, model, unsupported, trimStart, trimEnd, cover, muted, stabilize, denoise, log, fileLog, notApplied} — what a video clip's file says about itself, read in place (the active photo when `id` is left out). `format` is the picture's format as people write it (`10-bit 4:2:2 HEVC`). `unsupported` says why this version's own decoders can't read its pictures (a codec that isn't built in), else null: a frontend that brings the system's decoder still shows, plays and exports the clip where that reads it; `log` is the log profile the clip is read with (`video.setLog`) and `fileLog` the one its file names, when its camera wrote it (most don't); `notApplied` names the clip's edits this engine's `video.export` leaves out (`stabilize`, `denoise`: a frontend that measures the camera's motion applies them; `motionBlur`, `smooth` while the clip is slowed: a frontend's frame interpolation)",
            always,
            info
        ),
        cmd!(
            query "video.frame",
            "Video Frame",
            [],
            None,
            "{id?, time?: seconds, maxEdge?: 1024 (16-4096), edits?: false, path?} → {photo, time, width, height, png: base64 | path} — one picture of a video clip: the one at `time`, else the poster frame (the one the clip was given, else a key frame about a tenth of the way in, skipping black ones), and its `time` in seconds. As recorded, or with `edits` as an export shows it (its log profile, develop settings and crop applied). With `path` the picture is written there (PNG, or JPEG for .jpg) instead of returned",
            always,
            frame
        ),
    ]
}
