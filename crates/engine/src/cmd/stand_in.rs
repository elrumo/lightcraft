//! A raw this build can't decode, developed by another decoder: a native frontend (on Apple platforms, the system's Core Image
//! RAW decoder) hands over the scene-referred linear picture, and the photo becomes a LinearRaw DNG in the
//! library's `Derived` folder, linked like Convert to DNG does (the original stays where it is). From then on
//! it edits, exports and syncs as a raw: white balance, exposure, highlight and shadow latitude that the camera's
//! embedded JPEG (what such a photo shows until then, `Photo::preview_only`) no longer has. See docs/apple-raw9.md.

use std::path::Path;

use lightcraft_catalog::{MediaKind, Op, Source};
use lightcraft_codecs::DecodeOptions;
use serde_json::{Value, json};

use super::{CommandSpec, bad, cmd, has_selection};
use crate::{Result, Session};

/// Most pixels taken from a host's development. A photo of this size is held three times while it is converted
/// (the decoded picture, its working-space copy, the DNG's samples).
const MAX_PIXELS: u64 = 150_000_000;

/// Long edges the look is fitted at, tried in turn (the fit's verdict depends a little on the picture's size; a
/// DNG that carries the curve it fitted here gives the same look at every render size).
const FIT_EDGES: [usize; 3] = [1600, 1000, 600];

/// The tone curve that takes the host's linear picture `rgb` to its own rendering `preview` (a JPEG), fitted the way a
/// DNG with a preview is fitted when it opens, but once, on small copies, and written into the DNG. `None` when no copy
/// fits (then the DNG keeps the preview and the reader fits it when it opens).
fn fitted_tone(
    rgb: &lightcraft_raster::Rgb32f,
    meta: &lightcraft_meta::Metadata,
    white: Option<lightcraft_color::Xy>,
    baseline: f64,
    preview: &[u8],
    xmp: Option<&str>,
) -> Option<lightcraft_raw::profile::ToneCurve> {
    for edge in FIT_EDGES {
        let small = if rgb.width.max(rgb.height) > edge {
            lightcraft_raster::resample::fit(rgb, edge, edge, lightcraft_raster::resample::Filter::Box)
        } else {
            rgb.clone()
        };
        let look = lightcraft_raw::LinearDngLook {
            baseline_exposure: baseline,
            identity_tone: false,
            headroom: true,
            preview: Some(preview),
            compact: false,
            as_shot_white: white,
            tone_curve: None,
        };
        let Ok(bytes) = lightcraft_raw::write_linear_dng(
            small.width,
            small.height,
            small.data.as_flattened(),
            &lightcraft_color::REC2020,
            meta,
            xmp.map(str::to_string),
            look,
        ) else {
            continue;
        };
        let Ok(mut raw) = lightcraft_raw::decode(&bytes) else { continue };
        let (_, _, look, _) = crate::camera_preview::starting_colour(&mut raw, &bytes, None, None);
        if let Some(curve) = look.and_then(|l| crate::camera_preview::dng_tone_curve(&l.tone)) {
            return Some(curve);
        }
    }
    None
}

/// What a photo keeps of the raw at `original` (its `bytes`) once it is shown from a stand-in, whose size and content the catalog has
/// from then on: imported again, or met on a card, that raw is still this photo (card #1105: it came in a second time). Without
/// the raw's format, which would have the DNG developed as that camera's file ([`lightcraft_catalog::Photo::camera_format`]).
fn raw_note(master: &lightcraft_catalog::Photo, original: &str, bytes: &[u8], prefer_old: bool) -> lightcraft_catalog::ConvertedFrom {
    let (size, known) = (bytes.len() as u64, master.content_hash.as_deref());
    // (a Duplicate doesn't stand for its original's file, before or after)
    if known.is_some_and(|h| h.contains(":dup")) {
        return Default::default();
    }
    let hash = lightcraft_preview::KnownHashes::new(known.map(|h| (size, h)), prefer_old).hash(bytes).to_string();
    let name = Path::new(original).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    lightcraft_catalog::ConvertedFrom { hash, size, name, format: String::new() }
}

/// The folder of a library's stand-in DNGs, in the library's own.
pub(crate) const DERIVED: &str = "Derived";

fn derived_dir(library: &Path, id_part: &str) -> std::path::PathBuf {
    library.join(DERIVED).join(id_part)
}

/// The operations that show `family` (`photo` and its virtual copies) from the file at `path` itself, which holds what `info` says:
/// what the photo was developed from before, if anything, goes with its stand-in.
pub(crate) fn back_to_the_file(
    cat: &lightcraft_catalog::Catalog,
    photo: &lightcraft_catalog::Photo,
    family: &[lightcraft_catalog::PhotoId],
    path: &str,
    info: &crate::media::ProbeInfo,
    ops: &mut Vec<Op>,
) {
    if super::convert::file_changed(photo, info) {
        super::convert::reload_ops(cat, photo.id, info, ops, &mut Vec::new(), family.iter().copied(), |target| target == photo.id);
    }
    for p in family.iter().filter_map(|id| cat.photo(*id)) {
        let relink = super::missing::relink_op(p.id, path);
        if p.stand_in_for.is_none() {
            ops.push(relink);
            continue;
        }
        ops.push(Op::SetStandIn { id: p.id, path: None });
        ops.push(match relink {
            // (a format given says what the new file is made of, and so replaces what is noted of the stand-in's raw)
            Op::Relink { id, file_name, source, .. } if !info.format.is_empty() => Op::Relink {
                id,
                file_name,
                source,
                format: Some(info.format.clone()),
                kind: None,
                converted_from: info.converted_from.clone().map(Box::new),
            },
            op => op,
        });
    }
}

/// The content hash of the raw at `path`, which begins with `start` (16 digits). `None` when it can't be read or is another file
/// now.
pub(crate) fn hash_raw(path: &str, start: &str) -> Option<String> {
    let bytes = std::fs::read(path).map_err(|e| log::warn!("{path}: {e}")).ok()?;
    let hash = lightcraft_preview::KnownHashes::new([], false).with_starts([start]).hash(&bytes).to_string();
    hash.starts_with(start).then_some(hash)
}

/// Note the raw at `path` that the stand-in `id` was developed from, `hash` and `size`, as [`attach`] does: for a photo developed by
/// a build that didn't. Journaled, not an undo step.
pub(crate) fn note_raw(s: &mut Session, id: lightcraft_catalog::PhotoId, path: &str, hash: String, size: u64) -> Result<()> {
    let name = Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let from = lightcraft_catalog::ConvertedFrom { hash, size, name, format: String::new() };
    let ops = super::convert::file_family(&s.catalog, id)
        .into_iter()
        .filter_map(|id| s.catalog.photo(id))
        .filter(|p| p.stand_in_for.is_some() && p.converted_from.is_none())
        .map(|p| noted(p, &from))
        .collect();
    s.apply_quiet(Op::Batch { ops })
}

/// `p` on the file it has, developed `from` that raw.
fn noted(p: &lightcraft_catalog::Photo, from: &lightcraft_catalog::ConvertedFrom) -> Op {
    Op::Relink {
        id: p.id,
        file_name: p.file_name.clone(),
        source: p.source.clone(),
        // (a format given says what the file is made of)
        format: Some(p.format.clone()),
        kind: None,
        converted_from: Some(Box::new(from.clone())),
    }
}

/// The file of `p` on this device as the raw another photo could have for its original: the raw itself, for one that is shown from a
/// DNG and says which raw that is.
pub(crate) fn raw_here(p: &lightcraft_catalog::Photo) -> Option<(&str, lightcraft_catalog::ConvertedFrom)> {
    let path = p.kept_path().filter(|f| !f.starts_with(lightcraft_catalog::sync::PATH_PREFIX))?;
    let from = if p.stand_in_for.is_some() {
        p.converted_from.as_deref().filter(|c| !c.hash.is_empty())?.clone()
    } else {
        lightcraft_catalog::ConvertedFrom { hash: p.content_hash.clone()?, size: p.file_size, name: p.file_name.clone(), format: String::new() }
    };
    Some((path, from))
}

/// The operations that make the raw at `path` (`from`: its content, size and name) the original of the photo `id`, which this device
/// has from another one that developed it ([`lightcraft_catalog::Photo::raw_elsewhere`], card #1126): shown from the DNG as before.
pub(crate) fn raw_joins(
    cat: &lightcraft_catalog::Catalog,
    id: lightcraft_catalog::PhotoId,
    path: &str,
    from: &lightcraft_catalog::ConvertedFrom,
) -> Vec<Op> {
    let family = super::convert::file_family(cat, id);
    let photos = family.into_iter().filter_map(|id| cat.photo(id));
    photos.flat_map(|p| [noted(p, from), Op::SetStandIn { id: p.id, path: Some(path.to_string()) }]).collect()
}

/// Tell the library's other devices which raws its stand-ins (`one` of them, or all) were developed from
/// ([`lightcraft_catalog::Photo::developed_mark`]): journaled and synced, not an undo step. From the catalog alone, once for each.
pub(crate) fn tell_raws(s: &mut Session, one: Option<lightcraft_catalog::PhotoId>) {
    let mark = |p: &lightcraft_catalog::Photo| Some(Op::SetDngOrigin { id: p.id, origin: Some(p.developed_mark()?) });
    let ops: Vec<Op> = match one {
        Some(id) => s.catalog.photo(id).and_then(|p| mark(p)).into_iter().collect(),
        None => s.catalog.photos().filter_map(|p| mark(p)).collect(),
    };
    if ops.is_empty() {
        return;
    }
    // (a log that can't take it yet goes without: tried again when the library opens)
    if let Err(e) = s.prepare_dng_save().and_then(|()| s.apply_system(Op::Batch { ops })) {
        log::warn!("stand-ins: can't tell the other devices of their raws: {e}");
    }
}

/// The operations that say where the raw of the stand-in `p` is now, `path`: the photo is shown from its DNG as before, under the
/// raw's name when that is another one.
pub(crate) fn raw_is_at(p: &lightcraft_catalog::Photo, path: &str) -> Vec<Op> {
    let mut ops = vec![Op::SetStandIn { id: p.id, path: Some(path.to_string()) }];
    let dng = Path::new(path).with_extension("dng").file_name().map(|n| n.to_string_lossy().to_string());
    if let Some(file_name) = dng.filter(|n| *n != p.file_name) {
        ops.push(Op::Relink { id: p.id, file_name, source: p.source.clone(), format: None, kind: None, converted_from: None });
    }
    ops
}

/// Whether the file `info` was read from holds the raw that the stand-in `photo` is shown from was developed from: the photo says
/// so, or its DNG is in a folder named after that raw's content ([`attach`]). `false` for a photo that is its own file. (The catalog has the DNG's size
/// and content for such a photo, so they say nothing about the original.)
pub(crate) fn develops(photo: &lightcraft_catalog::Photo, info: &crate::media::ProbeInfo) -> bool {
    let (Some(_), Source::File { path }, Some(hash)) = (&photo.stand_in_for, &photo.source, &info.content_hash) else { return false };
    let folder = Path::new(path).parent().and_then(Path::file_name);
    photo.is_developed_from(hash) || folder.is_some_and(|f| f.to_str() == Some(hash.get(..16).unwrap_or(hash)))
}

/// Where each stand-in's original was kept before the catalog had a field for it (format 24, [`Photo::stand_in_for`]): the
/// DNG's path below the library's `Derived` folder (`<hash>/<name>.dng`) → the original's path. Nothing writes it any more; a
/// library that has it is moved into the catalog when it opens ([`note_stand_ins`]).
///
/// [`Photo::stand_in_for`]: lightcraft_catalog::Photo::stand_in_for
const HOMES_FILE: &str = "stand-ins.json";

#[derive(Default, serde::Deserialize)]
struct Homes {
    #[serde(default)]
    homes: std::collections::BTreeMap<String, String>,
}

/// The key of a stand-in DNG in [`Homes`]: its path below the library's `Derived` folder, with `/` for every separator.
fn home_key(derived: &Path, dng: &Path) -> Option<String> {
    let rest = dng.strip_prefix(derived).ok()?;
    Some(rest.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"))
}

fn read_homes(s: &mut Session) -> Homes {
    s.read_library_file(HOMES_FILE).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Called when a library opens: the photos linked to a stand-in DNG that [`Homes`] (the file of a build before catalog format
/// 24) knows, and that don't say yet whose stand-in they are, are given their originals ([`Op::SetStandIn`], journaled, not an
/// undo step). A photo since linked elsewhere is not in the file's list (it has another DNG, or none), and so is left as it is.
/// Once moved, nothing more is done: the file is read again at each opening, and finds nothing missing.
pub(crate) fn note_stand_ins(s: &mut Session) {
    let Some(derived) = s.library.as_ref().filter(|l| l.on_disk).map(|l| l.dir.join(DERIVED)) else { return };
    let homes = read_homes(s).homes;
    if homes.is_empty() {
        return;
    }
    let ops: Vec<Op> = s
        .catalog
        .photos()
        .filter(|p| p.stand_in_for.is_none())
        .filter_map(|p| match &p.source {
            Source::File { path } => {
                let original = homes.get(&home_key(&derived, Path::new(path))?)?;
                Some(Op::SetStandIn { id: p.id, path: Some(original.clone()) })
            }
            Source::Demo { .. } => None,
        })
        .collect();
    let n = ops.len();
    if n > 0
        && let Err(e) = s.apply_system(Op::Batch { ops })
    {
        log::warn!("stand-ins: can't move {n} from {HOMES_FILE} into the catalog: {e}");
    }
}

/// Called when a library opens: a stand-in's raw that is recorded in the `Originals` of another folder, and isn't there, is looked up
/// at the same place in this library's. A build before card #1135 followed the photos' own files when the library had moved, and not
/// their raws. Taken with the size on record, or without one from a library folder of the same name. Journaled, not an undo step.
pub(crate) fn find_moved_raws(s: &mut Session) {
    let Some(lib) = s.library.as_ref() else { return };
    let (originals, name) = (lib.originals_dir(), lib.dir.file_name());
    let here = |p: &lightcraft_catalog::Photo| -> Option<String> {
        let raw = Path::new(p.stand_in_for.as_deref()?);
        if raw.starts_with(&originals) {
            return None;
        }
        let theirs = raw.ancestors().find(|a| a.file_name() == originals.file_name())?;
        let to = originals.join(raw.strip_prefix(theirs).ok()?);
        let size = to.metadata().ok().filter(|m| m.is_file())?.len();
        let same = match p.converted_from.as_deref().map_or(0, |c| c.size) {
            0 => name.is_some() && theirs.parent().and_then(Path::file_name) == name,
            noted => noted == size,
        };
        (same && !raw.exists()).then(|| to.to_string_lossy().to_string())
    };
    let ops: Vec<Op> = s.catalog.photos().filter_map(|p| Some(Op::SetStandIn { id: p.id, path: Some(here(p)?) })).collect();
    let n = ops.len();
    if n > 0
        && let Err(e) = s.apply_system(Op::Batch { ops })
    {
        log::warn!("stand-ins: can't note where {n} raw(s) are since the library moved: {e}");
    }
}

/// Whether a folder of the library's `Derived` is one [`attach`] made: 16 digits of the raw's hash, or `photo-<id>`.
fn is_stand_in_folder(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())) || name.strip_prefix("photo-").is_some_and(digits)
}

/// Called when a library opens: the DNGs [`attach`] wrote for photos that are gone for good are removed (card #1131). A folder of
/// `Derived` is looked at as a whole, and by its name alone (the library may have another path in the catalog): its DNGs stay while any
/// photo is shown from one of them, one in Recently Deleted or only browsed included. So do those a safety copy of the catalog may
/// name ([`SAFETY_COPY`]): it opens as the library that was. The caller knows that the catalog has all of its photos.
///
/// [`SAFETY_COPY`]: crate::cloud_sync::SAFETY_COPY
pub(crate) fn tidy_stand_ins(s: &Session) {
    let Some(library) = s.library.as_ref().map(|l| l.dir.clone()) else { return };
    let derived = library.join(DERIVED);
    // (a linked folder is not the library's own)
    let folders = std::fs::read_dir(&derived).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir()));
    let mut unused: std::collections::HashMap<String, std::path::PathBuf> =
        folders.filter_map(|e| Some((e.file_name().to_str().filter(|n| is_stand_in_folder(n))?.to_ascii_lowercase(), e.path()))).collect();
    for p in s.catalog.photos() {
        if unused.is_empty() {
            return;
        }
        // (a path of another system has its own separators)
        if let Source::File { path } = &p.source
            && let Some(folder) = path.rsplit(['/', '\\']).nth(1)
        {
            unused.remove(&folder.to_ascii_lowercase());
        }
    }
    let modified = |path: &Path| path.symlink_metadata().ok().filter(|m| m.is_file()).and_then(|m| Some((m.modified().ok()?, m.len())));
    let entries = std::fs::read_dir(&library).into_iter().flatten().flatten();
    let copies = entries.filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with(crate::cloud_sync::SAFETY_COPY)));
    // (one whose time can't be read may name them all)
    let Some(copies) = copies.map(|e| Some(modified(&e.path())?.0)).collect::<Option<Vec<_>>>() else { return };
    let copied = copies.into_iter().max();
    let (mut files, mut bytes) = (0u64, 0u64);
    for folder in unused.values() {
        for dng in std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path()) {
            let is_dng = dng.extension().is_some_and(|x| x.eq_ignore_ascii_case("dng"));
            let Some((_, size)) = modified(&dng).filter(|(made, _)| is_dng && copied.is_none_or(|at| *made > at)) else { continue };
            crate::photo_library::remove_with_sidecars(&dng, &derived, |_| false);
            if !dng.exists() {
                (files, bytes) = (files + 1, bytes.saturating_add(size));
            }
        }
    }
    if files > 0 {
        log::info!("library: removed {files} DNG(s) of photos deleted for good ({} MB)", bytes / 1_000_000);
    }
}

/// `photo.attachDecoded {id, path, previewPath?, whiteXY?, baselineExposure?, force?}`: `path` is the host's linear development of
/// the photo's original (a float TIFF in linear light of any primaries, white = 1, values above it are highlights);
/// `previewPath` the same picture rendered the host's default way (a JPEG, any size, sRGB), which gives the raw its
/// starting look: the engine fits its default tone to it, as it does for a DNG with a preview. The host deletes
/// both afterwards. `whiteXY` is the scene white `[x, y]` the host balanced the picture for (its as-shot white): the
/// DNG then holds the picture as the raw it came from, so white balance edits work as on any raw (true Kelvin and tint,
/// As Shot, Auto). `lensCorrected`: the host's decoder corrected the lens (Core Image does, for a camera whose file says how):
/// the DNG says so (`lc:LensCorrected`), and no lens profile corrects that lens again. Photos with edits are refused unless
/// `force` (their settings were made on the camera's JPEG, a display-referred picture, and mean something else on a linear one).
fn attach(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "photo.attachDecoded";
    let src = super::str_param(p, "path").ok_or_else(|| bad(C, "`path`: the linear picture the host developed (a float TIFF)"))?;
    let ids = s.targets(p)?;
    let [id] = ids.as_slice() else { return Err(bad(C, "name one photo (`id`)")) };
    let photo = s.catalog.photo(*id).cloned().ok_or_else(|| bad(C, format!("no photo {}", id.0)))?;
    let master_id = photo.copy_of.unwrap_or(photo.id);
    let master = s.catalog.photo(master_id).cloned().ok_or_else(|| bad(C, format!("no photo {}", master_id.0)))?;
    let Source::File { path: original } = &master.source else { return Err(bad(C, "a generated demo photo has no file")) };
    if master.kind != MediaKind::Raw || master.preview_only.is_none() {
        return Err(bad(C, format!("{}: only a raw shown from its embedded preview takes a stand-in development", master.file_name)));
    }
    let group: Vec<_> = s.catalog.photos().filter(|g| g.id == master_id || g.copy_of == Some(master_id)).cloned().collect();
    let force = p.get("force").and_then(Value::as_bool).unwrap_or(false);
    if !force && group.iter().any(|g| g.is_edited()) {
        return Err(bad(C, format!("{}: it has edits made on the camera's JPEG; `force` keeps them on the raw development", master.file_name)));
    }
    let library = s
        .library
        .as_ref()
        .filter(|l| l.on_disk)
        .map(|l| l.dir.clone())
        .ok_or_else(|| bad(C, "the stand-in DNG is kept in the library's folder: this library isn't on disk"))?;
    let preview = match super::str_param(p, "previewPath") {
        Some(path) => Some(std::fs::read(path).map_err(|e| bad(C, format!("{path}: {e}")))?),
        None => None,
    };
    let white = match p.get("whiteXY") {
        None | Some(Value::Null) => None,
        Some(Value::Array(xy)) => match xy.as_slice() {
            [x, y] => match (x.as_f64(), y.as_f64()) {
                (Some(x), Some(y)) if (0.05..0.8).contains(&x) && (0.05..0.8).contains(&y) => Some(lightcraft_color::Xy::new(x, y)),
                _ => return Err(bad(C, "`whiteXY`: two chromaticity coordinates between 0.05 and 0.8")),
            },
            _ => return Err(bad(C, "`whiteXY`: [x, y]")),
        },
        Some(_) => return Err(bad(C, "`whiteXY`: [x, y]")),
    };
    let baseline = p.get("baselineExposure").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(0.0).clamp(-8.0, 8.0);

    let _task = s.activity.start("develop", "Developing a raw", crate::activity::Cancel::No);
    // the camera facts the original carries (camera, lens, exposure, time) travel into the DNG; its orientation does
    // not: the host's picture is upright already
    let original_bytes = match s.media.file_bytes.as_ref() {
        Some(read) => read(original),
        None => std::fs::read(original).map_err(|e| format!("{original}: {e}")),
    }
    .map_err(|e| bad(C, e))?;
    let mut meta = lightcraft_meta::extract(&original_bytes);
    let from = Box::new(raw_note(&master, original, &original_bytes, s.new_files_get_old_hash()));
    drop(original_bytes);
    meta.orientation = None;

    let tiff = std::fs::read(src).map_err(|e| bad(C, format!("{src}: {e}")))?;
    let decoded = lightcraft_codecs::decode(&tiff, DecodeOptions { max_size: None, max_pixels: MAX_PIXELS, half: false })
        .map_err(|e| bad(C, format!("{src}: {e}")))?;
    drop(tiff);
    let rgb = decoded.into_working();
    if rgb.width == 0 || rgb.height == 0 {
        return Err(bad(C, format!("{src}: an empty picture")));
    }
    // (the packet the DNG would get anyway, and the mark: card #538, Core Image had corrected an OM-5's lens and the lens
    // database's profile corrected it again, 3 % enlarged)
    let lens_corrected = p.get("lensCorrected").and_then(Value::as_bool).unwrap_or(false);
    let xmp = lens_corrected.then(|| lightcraft_meta::write_xmp_lc(&meta, &[("LensCorrected", "True")]));
    let curve = preview.as_deref().and_then(|jpeg| fitted_tone(&rgb, &meta, white, baseline, jpeg, xmp.as_deref()));
    // (16-bit integers under lossless JPEG, or half floats under deflate: which is smaller depends on the picture)
    let compact = p.get("compact").and_then(Value::as_bool).unwrap_or(true);
    let look = lightcraft_raw::LinearDngLook {
        baseline_exposure: baseline,
        identity_tone: false,
        headroom: true,
        preview: preview.as_deref(),
        compact,
        as_shot_white: white,
        tone_curve: curve.as_ref(),
    };
    let dng = lightcraft_raw::write_linear_dng(rgb.width, rgb.height, rgb.data.as_flattened(), &lightcraft_color::REC2020, &meta, xmp, look)
        .map_err(|e| bad(C, e.to_string()))?;
    let (width, height) = (rgb.width, rgb.height);
    drop(rgb);
    // checked before anyone relies on it, like Convert to DNG: the file must read back as the picture that went in
    let back = lightcraft_raw::decode(&dng)
        .map_err(|e| bad(C, format!("the DNG written for {} doesn't decode ({e}); the photo is unchanged", master.file_name)))?;
    if (back.width, back.height, back.cpp) != (width, height, 3) {
        return Err(bad(C, format!("the DNG written for {} has another size than the picture; the photo is unchanged", master.file_name)));
    }
    drop(back);

    let hash = master.content_hash.clone().unwrap_or_else(|| format!("photo-{}", master.id.0));
    let folder = derived_dir(&library, hash.get(..16).unwrap_or(&hash));
    std::fs::create_dir_all(&folder).map_err(|e| bad(C, format!("{}: {e}", folder.display())))?;
    let stem =
        Path::new(&master.file_name).file_stem().map(|n| n.to_string_lossy().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| "photo".into());
    let mut names = (1u64..).map(|n| folder.join(if n == 1 { format!("{stem}.dng") } else { format!("{stem}-{n}.dng") }));
    let out = lightcraft_catalog::safe_file::write_new_unique(&mut names, &dng)
        .map_err(|e| bad(C, format!("could not write the DNG ({e}); the photo is unchanged")))?;
    drop(dng);
    let out_path = out.to_string_lossy().to_string();
    let file_name = out.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();

    // like Convert to DNG (the photo and its virtual copies follow the file), but not an undo step: the user did nothing
    // (the photos stay in the folder the original is in, and their sidecar beside it: card #556, a Local folder showed "No Photos"
    // once its raw was exported; card #573)
    let ops: Vec<Op> = group
        .iter()
        .flat_map(|g| {
            [
                Op::Relink {
                    id: g.id,
                    file_name: file_name.clone(),
                    source: Source::File { path: out_path.clone() },
                    format: Some("DNG".into()),
                    kind: None,
                    converted_from: Some(from.clone()),
                },
                Op::SetStandIn { id: g.id, path: Some(original.clone()) },
            ]
        })
        .collect();
    s.apply_quiet(Op::Batch { ops }).map_err(|e| bad(C, e.to_string()))?;
    // size, hash and "Preview only" now come from the DNG; an unedited photo gets the raw defaults; renders from the JPEG go
    super::convert::heal_preview_only(s, master_id);
    tell_raws(s, Some(master_id));
    for g in &group {
        if let Some(fresh) = s.catalog.photo(g.id) {
            s.forget_renders(fresh);
        }
    }
    Ok(json!({"id": id.0, "path": out_path, "original": original, "width": width, "height": height}))
}

/// Stand-ins made before their DNG said whether the host's decoder had corrected the lens (`lc:LensCorrected`) may hold
/// the lens database's profile in the catalog (a lens refresh or a Reload gave it). A frontend that draws the photo itself
/// applies it on top of the decoder's correction: such a photo exported about 3 % enlarged (card #538). Called when a
/// library opens: the profile goes from each stand-in whose camera's lens the decoder corrects
/// ([`crate::lens_profiles::decoder_corrects`]), journaled and synced, not an undo step. Only the catalog is read, and
/// the lens database only when a stand-in holds a profile.
pub(crate) fn drop_second_lens_corrections(s: &mut Session) {
    if stand_ins_with_a_profile(s).is_empty() {
        return;
    }
    if let Some(db) = crate::lens_profiles::database() {
        drop_second_lens_corrections_with(s, &db);
    }
}

fn drop_second_lens_corrections_with(s: &mut Session, db: &lightcraft_lensdb::LensDb) {
    let ops: Vec<Op> = stand_ins_with_a_profile(s)
        .into_iter()
        .filter(|(_, make, model)| crate::lens_profiles::decoder_corrects(db, make, model))
        .map(|(id, ..)| Op::SetEmbeddedLens { id, lens: None })
        .collect();
    let n = ops.len();
    if n > 0
        && let Err(e) = s.apply_system(Op::Batch { ops })
    {
        log::warn!("stand-ins: can't drop the second lens correction of {n} photos: {e}");
    }
}

/// The stand-ins (photos whose file is in the library's Derived folder, where only `photo.attachDecoded` writes) that
/// hold a lens database profile: id, camera make and model (the catalog keeps them joined, make first, as the file named
/// them: the lens lookup takes them apart, and a model that starts with the maker's own word, "OM-5", reads wrong joined).
fn stand_ins_with_a_profile(s: &Session) -> Vec<(lightcraft_catalog::PhotoId, String, String)> {
    let Some(derived) = s.library.as_ref().filter(|l| l.on_disk).map(|l| l.dir.join(DERIVED)) else { return Vec::new() };
    s.catalog
        .photos()
        .filter(|p| p.embedded_lens.as_ref().is_some_and(|l| matches!(l.origin, lightcraft_develop::LensOrigin::Database { .. })))
        .filter(|p| matches!(&p.source, Source::File { path } if Path::new(path).starts_with(&derived)))
        .map(|p| {
            let make = p.meta.details().make.clone();
            let model = p.meta.camera.strip_prefix(make.as_str()).unwrap_or(&p.meta.camera).trim().to_string();
            (p.id, make, model)
        })
        .collect()
}

pub fn specs() -> Vec<CommandSpec> {
    // (`explicit_targets`: a call that names its photo is not refused for an empty selection, and `attach` checks that photo itself. A native
    // frontend's export develops the preview-only raws it names before drawing them, whatever is selected: refused, a compressed ORF exported
    // from a script, the control channel or a sheet given its photos went out at its embedded preview's 3200 x 2400, not its 5184 x 3888)
    vec![CommandSpec {
        explicit_targets: true,
        ..cmd!(
            "photo.attachDecoded",
            "Develop with System Decoder",
            [],
            None,
            "{id, path, previewPath?, whiteXY?, baselineExposure?, compact?, lensCorrected?, force?} — a raw shown from its embedded preview (no decoder here) becomes a raw again: `path` is a float TIFF of its linear development by the host's own decoder (on Apple platforms: Core Image's), `previewPath` a JPEG of the same picture as the host renders it (the starting look), `whiteXY` the scene white it balanced for (the as-shot white), `lensCorrected` that its decoder corrected the lens (then no lens profile corrects it again), written as a LinearRaw DNG in the library's Derived folder and linked like Convert to DNG (the original stays). Refused for a photo with edits unless `force` → {id, path, original, width, height}",
            has_selection,
            attach
        )
    }]
}

#[cfg(test)]
pub(crate) mod tests {
    use lightcraft_catalog::{Op, PhotoId, Source};
    use lightcraft_codecs::{EncodeImage, EncodeMeta, Samples, TiffCompression, encode_tiff};
    use serde_json::{Value, json};

    use crate::files::tests::cr3_with_preview;

    /// A linear float TIFF (what a host's decoder hands over): a left-to-right ramp that runs to `peak`.
    fn linear_tiff(w: u32, h: u32, peak: f32) -> Vec<u8> {
        let px: Vec<f32> = (0..w * h).flat_map(|i| [(i % w) as f32 / w as f32 * peak; 3]).collect();
        encode_tiff(&EncodeImage::new(w, h, 3, Samples::F32(&px)), TiffCompression::None, &EncodeMeta::default()).unwrap()
    }

    fn jpeg(w: u32, h: u32) -> Vec<u8> {
        let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % w * 8) as u8, 120, 200]).collect();
        lightcraft_codecs::encode_jpeg(
            &EncodeImage::new(w, h, 3, Samples::U8(&px)),
            90,
            lightcraft_codecs::ChromaSubsampling::S444,
            &EncodeMeta::default(),
        )
        .unwrap()
    }

    fn library(name: &str) -> (crate::Session, std::path::PathBuf, std::path::PathBuf) {
        let dir = crate::tests_xmp::temp_dir(name);
        let files = dir.join("files");
        std::fs::create_dir_all(&files).unwrap();
        let mut s = crate::Session::new().with_fs();
        s.open_library(dir.join("lib"), false).unwrap();
        (s, dir, files)
    }

    /// A raw this build shows from its JPEG, with content of its own for each `name` (names of one length: files of one size).
    pub(crate) fn raw_bytes(name: &str) -> Vec<u8> {
        let mut raw = cr3_with_preview(96, 64);
        raw.extend_from_slice(&(8 + name.len() as u32).to_be_bytes());
        raw.extend_from_slice(b"free");
        raw.extend_from_slice(name.as_bytes());
        raw
    }

    fn import_preview_only(s: &mut crate::Session, files: &std::path::Path, name: &str) -> PhotoId {
        let path = files.join(name);
        std::fs::write(&path, raw_bytes(name)).unwrap();
        let r = s.execute("library.import", &json!({"paths": [path.to_string_lossy()]})).unwrap();
        PhotoId(r["imported"][0].as_u64().unwrap())
    }

    /// Import `file`: copied into the scratch folder's `Photos`, unless `with` says otherwise.
    fn import(s: &mut crate::Session, dir: &std::path::Path, file: &std::path::Path, with: Value) -> Value {
        let mut p =
            json!({"paths": [file.to_string_lossy()], "mode": "copy", "destination": dir.join("Photos").to_string_lossy(), "organize": "flat"});
        if let (Value::Object(p), Value::Object(with)) = (&mut p, with) {
            p.extend(with);
        }
        s.execute("library.import", &p).unwrap()
    }

    /// What the host does for the photo: its own decoder's picture becomes its stand-in.
    pub(crate) fn develop(s: &mut crate::Session, dir: &std::path::Path, id: PhotoId) {
        let tiff = dir.join("host.tif");
        std::fs::write(&tiff, linear_tiff(64, 48, 1.0 + id.0 as f32 / 16.0)).unwrap();
        s.execute("photo.attachDecoded", &json!({"id": id.0, "path": tiff.to_string_lossy(), "force": true})).unwrap();
    }

    /// The files below `dir`.
    pub(crate) fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.path().is_dir() { out.extend(walk(&e.path())) } else { out.push(e.path()) }
        }
        out
    }

    /// The photo as a build before the raw's note left it.
    pub(crate) fn forget_note(s: &mut crate::Session, id: PhotoId) {
        let p = s.catalog.photo(id).unwrap().clone();
        let (file_name, source, format) = (p.file_name.clone(), p.source.clone(), Some(p.format.clone()));
        s.apply_quiet(Op::Relink { id, file_name, source, format, kind: None, converted_from: None }).unwrap();
    }

    /// A raw shown from its JPEG becomes a raw again from the host's linear development: a DNG in the library's Derived
    /// folder, the photo and its virtual copies linked to it, "Preview only" gone, highlights above white kept, the
    /// original untouched, and no undo step.
    #[test]
    fn a_host_development_turns_a_preview_only_raw_into_a_raw() {
        let (mut s, dir, files) = library("stand-in");
        let id = import_preview_only(&mut s, &files, "DSC_0001.cr3");
        let copy = PhotoId(s.execute("photo.virtualCopy", &json!({"ids": [id.0]})).unwrap()["ids"][0].as_u64().unwrap());
        assert!(s.catalog.photo(id).unwrap().preview_only.is_some() && !s.catalog.photo(id).unwrap().develops_raw());
        let original = std::fs::read(files.join("DSC_0001.cr3")).unwrap();
        let tiff = dir.join("linear.tif");
        std::fs::write(&tiff, linear_tiff(64, 48, 3.0)).unwrap();
        let preview = dir.join("preview.jpg");
        std::fs::write(&preview, jpeg(32, 24)).unwrap();
        let undo = s.undo.len();

        let r = s
            .execute(
                "photo.attachDecoded",
                &json!({"id": id.0, "path": tiff.to_string_lossy(), "previewPath": preview.to_string_lossy(), "whiteXY": [0.40, 0.38]}),
            )
            .unwrap();
        assert_eq!((r["width"].as_u64(), r["height"].as_u64()), (Some(64), Some(48)), "{r}");
        let out = r["path"].as_str().unwrap().to_string();
        assert!(out.contains("Derived") && std::path::Path::new(&out).is_file(), "{out}");
        for p in [id, copy] {
            let p = s.catalog.photo(p).unwrap();
            assert_eq!((p.preview_only.as_deref(), p.format.as_str(), p.file_name.as_str()), (None, "DNG", "DSC_0001.dng"), "{:?}", p.source);
            assert!(p.develops_raw());
            assert_eq!((p.width, p.height), (64, 48));
            assert_eq!(p.develop.detail.sharpen_amount, 40.0, "an untouched photo gets the raw defaults");
        }
        assert_eq!(s.undo.len(), undo, "not an undo step");
        assert_eq!(std::fs::read(files.join("DSC_0001.cr3")).unwrap(), original, "the original is left alone");
        // the DNG keeps what was above white and says how to read it: peak 3 is stored under 4 with two stops added
        let raw = lightcraft_raw::decode(&std::fs::read(&out).unwrap()).unwrap();
        assert!((raw.color.baseline_exposure - 2.0).abs() < 1e-9, "{}", raw.color.baseline_exposure);
        // the white the host balanced for is the as-shot white, so white balance edits start from the camera's own
        let white = lightcraft_raw::color::as_shot_white_xy(&raw);
        assert!((white.x - 0.40).abs() < 2e-3 && (white.y - 0.38).abs() < 2e-3, "{white:?}");
        // the preview travels in it, for the engine's tone fit
        let embedded = lightcraft_raw::embedded_preview(&std::fs::read(&out).unwrap()).expect("the DNG carries the host's preview");
        assert_eq!(lightcraft_codecs::read_header(&embedded).map(|h| (h.width, h.height)).unwrap(), (32, 24));
        assert!(crate::media::source_info(s.catalog.photo(id).unwrap()).raw);
        assert!(s.render_job(id, 48, 48, false, true).unwrap().run().rendered.is_ok());
        // it survives a reopen
        s.persist().unwrap();
        drop(s);
        let mut s = crate::Session::new().with_fs();
        s.open_library(dir.join("lib"), false).unwrap();
        assert!(s.catalog.photo(id).unwrap().develops_raw());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Export to the original's folder (card #1089): that of the raw the person keeps, not the library's own Derived folder its DNG
    /// is in, with and without a subfolder. A raw whose folder is gone is an error, never a file written somewhere else.
    #[test]
    fn a_stand_in_is_exported_beside_its_raw() {
        use crate::export::{Destination, DestinationMode, Disk, ExportOptions, export_batch, write_file};
        let (mut s, dir, files) = library("stand-in-export");
        let raw = import_preview_only(&mut s, &files, "DSC_0008.cr3");
        develop(&mut s, &dir, raw);
        let to = Destination { dir: String::new(), exact: None };
        for (subfolder, at) in [("", files.clone()), ("Exports", files.join("Exports"))] {
            let o = ExportOptions { destination_mode: DestinationMode::SameAsOriginal, subfolder: subfolder.into(), ..Default::default() };
            export_batch(&mut s, &[raw], &o, &to, &mut write_file, Disk::native()).unwrap();
            assert!(at.join("DSC_0008.jpg").is_file(), "{subfolder:?}: beside the raw");
        }
        let derived = dir.join("lib/Derived");
        let exported = |d: &std::path::Path| walk(d).into_iter().filter(|p| p.extension().is_some_and(|e| e == "jpg")).count();
        assert_eq!(exported(&derived), 0, "nothing in the library's own folder");
        std::fs::rename(&files, dir.join("elsewhere")).unwrap();
        let o = ExportOptions { destination_mode: DestinationMode::SameAsOriginal, ..Default::default() };
        let e = export_batch(&mut s, &[raw], &o, &to, &mut write_file, Disk::native()).unwrap_err();
        assert!(e.contains("the original's folder is missing"), "{e}");
        assert_eq!(exported(&derived), 0);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host whose decoder corrected the lens says so (`lensCorrected`): the DNG carries it (`lc:LensCorrected`), which keeps a lens
    /// profile from correcting that lens again (card #538). A host that doesn't say: no mark.
    #[test]
    fn a_lens_the_host_corrected_is_marked_in_the_dng() {
        let (mut s, dir, files) = library("stand-in-lens");
        let tiff = dir.join("linear.tif");
        std::fs::write(&tiff, linear_tiff(32, 32, 1.0)).unwrap();
        let preview = dir.join("preview.jpg");
        std::fs::write(&preview, jpeg(32, 32)).unwrap();
        for (name, corrected) in [("DSC_0005.cr3", Some(true)), ("DSC_0006.cr3", None), ("DSC_0007.cr3", Some(false))] {
            let id = import_preview_only(&mut s, &files, name);
            let mut p = json!({"id": id.0, "path": tiff.to_string_lossy(), "previewPath": preview.to_string_lossy()});
            if let Some(c) = corrected {
                p["lensCorrected"] = json!(c);
            }
            let r = s.execute("photo.attachDecoded", &p).unwrap();
            let dng = std::fs::read(r["path"].as_str().unwrap()).unwrap();
            let read = lightcraft_meta::extract(&dng);
            assert_eq!(read.lens_corrected, corrected == Some(true), "{name}");
        }
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stand-in made before the mark that a lens refresh gave the lens database's profile loses it when the library opens,
    /// when its camera's lens the decoder corrects (an OM-5's): it exported about 3 % enlarged (card #538). A Four Thirds
    /// DSLR's stand-in and a photo that is not a stand-in keep theirs; nothing is an undo step, and it lasts.
    #[test]
    fn a_stand_in_s_second_lens_correction_goes_when_the_library_opens() {
        use lightcraft_develop::{EmbeddedLens, LensOrigin};
        let (mut s, dir, files) = library("stand-in-old-lens");
        let tiff = dir.join("linear.tif");
        std::fs::write(&tiff, linear_tiff(32, 32, 1.0)).unwrap();
        let db = lightcraft_lensdb::LensDb::parse(
            r#"<lensdatabase>
              <camera><maker>OM Digital Solutions</maker><model>OM-5</model><mount>Micro 4/3 System</mount><cropfactor>2</cropfactor></camera>
              <camera><maker>Olympus</maker><model>E-510</model><mount>4/3 System</mount><cropfactor>2</cropfactor></camera>
            </lensdatabase>"#,
        )
        .unwrap();
        let profile = EmbeddedLens { warp: Some(Default::default()), origin: LensOrigin::Database { serial: 3 }, ..Default::default() };
        let give = |s: &mut crate::Session, id: PhotoId, make: &str, model: &str| {
            let mut meta = s.catalog.photo(id).unwrap().meta.clone();
            meta.camera = format!("{make} {model}");
            meta.edit_details(|d| d.make = make.into());
            s.apply_quiet(Op::SetMeta { id, meta: Box::new(meta) }).unwrap();
            s.apply_quiet(Op::SetEmbeddedLens { id, lens: Some(Box::new(profile)) }).unwrap();
        };
        let stand_in = |s: &mut crate::Session, name: &str| {
            let id = import_preview_only(s, &files, name);
            s.execute("photo.attachDecoded", &json!({"id": id.0, "path": tiff.to_string_lossy()})).unwrap();
            id
        };
        let om5 = stand_in(&mut s, "P5010001.cr3");
        let e510 = stand_in(&mut s, "P5010002.cr3");
        let not_a_stand_in = import_preview_only(&mut s, &files, "P5010003.cr3");
        give(&mut s, om5, "OM Digital Solutions", "OM-5");
        give(&mut s, e510, "Olympus", "E-510");
        give(&mut s, not_a_stand_in, "OM Digital Solutions", "OM-5");
        let undo = s.undo.len();

        super::drop_second_lens_corrections_with(&mut s, &db);
        let lens = |s: &crate::Session, id: PhotoId| s.catalog.photo(id).unwrap().embedded_lens.as_deref().copied();
        assert_eq!(lens(&s, om5), None, "the decoder corrected the OM-5's lens: no second correction");
        assert_eq!(lens(&s, e510), Some(profile), "the decoder did not correct a Four Thirds DSLR's lens");
        assert_eq!(lens(&s, not_a_stand_in), Some(profile), "a photo not in the Derived folder is not a stand-in");
        assert_eq!(s.undo.len(), undo, "not an undo step");
        // journaled: still gone after a reopen, and nothing more to do
        s.persist().unwrap();
        drop(s);
        let mut s = crate::Session::new().with_fs();
        s.open_library(dir.join("lib"), false).unwrap();
        assert_eq!(lens(&s, om5), None);
        assert!(super::stand_ins_with_a_profile(&s).iter().all(|(id, ..)| *id == e510));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A raw shown from a Local folder keeps its place in that folder once the host developed it (card #556: after an export
    /// the folder showed "No Photos", the photo being linked to its DNG in the library's Derived folder): the folder lists it and
    /// its sibling, browsing the folder again finds it and adds nothing, and so does a reopened library.
    #[test]
    fn a_local_raw_stays_in_its_folder_after_its_stand_in() {
        let (mut s, dir, files) = library("stand-in-folder");
        let trip = files.join("trip");
        std::fs::create_dir_all(&trip).unwrap();
        std::fs::write(trip.join("DSC_0001.cr3"), cr3_with_preview(96, 64)).unwrap();
        std::fs::write(trip.join("DSC_0002.cr3"), cr3_with_preview(80, 60)).unwrap();
        let tiff = dir.join("linear.tif");
        std::fs::write(&tiff, linear_tiff(64, 48, 1.0)).unwrap();
        let browse = |s: &mut crate::Session| s.execute("library.browse", &json!({"path": trip.to_string_lossy()})).unwrap();
        let named = |s: &mut crate::Session| {
            let mut v: Vec<String> = s.visible().to_vec().iter().filter_map(|id| s.catalog.photo(*id)).map(|p| p.file_name.clone()).collect();
            v.sort();
            v
        };

        let r = browse(&mut s);
        assert_eq!((r["photos"].as_u64(), r["new"].as_u64()), (Some(2), Some(2)), "{r}");
        let first = s.catalog.photos().find(|p| p.file_name == "DSC_0001.cr3").map(|p| p.id).unwrap();
        assert!(s.catalog.photo(first).unwrap().local);
        s.execute("photo.attachDecoded", &json!({"id": first.0, "path": tiff.to_string_lossy()})).unwrap();

        let p = s.catalog.photo(first).unwrap();
        assert_eq!(p.format, "DNG", "the photo is linked to the stand-in");
        assert!(p.local, "and is still a record of the folder");
        // (the DNG is named after the raw, the other photo is as it was)
        assert_eq!(named(&mut s), ["DSC_0001.dng", "DSC_0002.cr3"], "the folder shows both photos");
        // browsing the folder again finds the photo by its original: no second record of the file
        let again = browse(&mut s);
        assert_eq!((again["photos"].as_u64(), again["new"].as_u64()), (Some(2), Some(0)), "{again}");
        assert_eq!(s.catalog.photos().count(), 2);

        // it lasts: the library opens with the photo in its folder still
        s.persist().unwrap();
        drop(s);
        let mut s = crate::Session::new().with_fs();
        s.open_library(dir.join("lib"), false).unwrap();
        let r = browse(&mut s);
        assert_eq!((r["photos"].as_u64(), r["new"].as_u64()), (Some(2), Some(0)), "{r}");
        assert_eq!(named(&mut s), ["DSC_0001.dng", "DSC_0002.cr3"]);
        assert_eq!(s.catalog.photos().count(), 2);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A folder `card` with one raw this build can't decode, browsed, marked and developed by the host, which keeps the DNG of it
    /// in the library's Derived folder: (session, scratch folder, the raw's path, the photo, the DNG's path).
    fn browsed_stand_in(tag: &str) -> (crate::Session, std::path::PathBuf, std::path::PathBuf, PhotoId, Source) {
        let (mut s, dir, files) = library(tag);
        let raw = files.join("card").join("DSC_0001.cr3");
        std::fs::create_dir_all(raw.parent().unwrap()).unwrap();
        std::fs::write(&raw, cr3_with_preview(96, 64)).unwrap();
        let tiff = dir.join("linear.tif");
        std::fs::write(&tiff, linear_tiff(64, 48, 1.0)).unwrap();
        s.execute("library.browse", &json!({"path": raw.parent().unwrap().to_string_lossy()})).unwrap();
        let id = s.catalog.photos().next().unwrap().id;
        s.execute("photo.attachDecoded", &json!({"id": id.0, "path": tiff.to_string_lossy()})).unwrap();
        s.execute("photo.flag", &json!({"ids": [id.0], "flag": "pick"})).unwrap();
        let dng = s.catalog.photo(id).unwrap().source.clone();
        (s, dir, raw, id, dng)
    }

    /// Copied or moved into the library with its record (`copyBrowsed`), such a photo keeps the DNG it is shown and edited
    /// from: the file the person keeps is the one that is copied, and the photo goes by that one from then on, named after it.
    #[test]
    fn a_browsed_stand_in_is_copied_by_its_original() {
        for mode in ["copy", "move"] {
            let (mut s, dir, raw, id, dng) = browsed_stand_in(&format!("stand-in-browsed-{mode}"));
            let bytes = std::fs::read(&raw).unwrap();
            let before = s.catalog.photo(id).unwrap().clone();
            let r = s
                .execute(
                    "library.import",
                    &json!({"paths": [raw.to_string_lossy()], "mode": mode, "copyBrowsed": true, "destination": dir.join("Photos").to_string_lossy(),
                        "organize": "flat", "rename": "Trip-{name}"}),
                )
                .unwrap();
            assert_eq!(r["imported"], json!([id.0]), "{mode}: {r}");
            let copy = dir.join("Photos").join("Trip-DSC_0001.cr3");
            assert_eq!(std::fs::read(&copy).unwrap(), bytes, "{mode}: the raw itself is what is copied");
            assert_eq!(raw.exists(), mode == "copy");
            let p = s.catalog.photo(id).unwrap().clone();
            assert!(!p.local);
            assert_eq!(p.kept_path(), Some(&*copy.to_string_lossy()), "{mode}: it goes by the library's file");
            assert_eq!(p.source, dng, "{mode}: and is still shown from its DNG");
            assert_eq!((&p.content_hash, &p.format, &p.preview_only, p.width), (&before.content_hash, &before.format, &None, before.width), "{mode}");
            assert_eq!((p.flag, p.file_name.as_str()), (lightcraft_catalog::Flag::Pick, "Trip-DSC_0001.dng"), "{mode}");

            s.execute("edit.undo", &json!({})).unwrap();
            let p = s.catalog.photo(id).unwrap();
            assert!(p.local, "{mode}");
            assert_eq!(p.source, dng, "{mode}");
            let at = if mode == "copy" { &raw } else { &copy };
            assert_eq!(p.kept_path(), Some(&*at.to_string_lossy()), "{mode}: undone, it goes by the file that is still there");
            drop(s);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Another raw under the same name since (a card formatted and used again): the DNG is not of that one, so the photo is what
    /// its file shows, until the host develops it.
    #[test]
    fn a_browsed_stand_in_of_another_raw_is_left_behind() {
        let (mut s, dir, raw, id, _) = browsed_stand_in("stand-in-browsed-other");
        std::fs::write(&raw, cr3_with_preview(80, 60)).unwrap();
        s.execute(
            "library.import",
            &json!({"paths": [raw.to_string_lossy()], "mode": "copy", "copyBrowsed": true, "destination": dir.join("Photos").to_string_lossy(), "organize": "flat"}),
        )
        .unwrap();
        let copy = dir.join("Photos").join("DSC_0001.cr3").to_string_lossy().to_string();
        let p = s.catalog.photo(id).unwrap();
        assert_eq!((&p.source, &p.stand_in_for), (&Source::File { path: copy }, &None));
        assert_eq!(p.converted_from, None, "nor is it known by the raw the DNG was of");
        assert_eq!((p.format.as_str(), p.file_name.as_str(), p.preview_only.is_some()), ("CR3", "DSC_0001.cr3", true));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Added where it is, such a photo keeps what it is shown from too: the raw is not what the catalog has the size and the
    /// content of, and that doesn't make it a changed file.
    #[test]
    fn a_browsed_stand_in_added_in_place_keeps_its_dng() {
        let (mut s, dir, raw, id, dng) = browsed_stand_in("stand-in-browsed-add");
        let before = s.catalog.photo(id).unwrap().clone();
        let r = s.execute("library.import", &json!({"paths": [raw.to_string_lossy()], "mode": "add"})).unwrap();
        assert_eq!(r["imported"], json!([id.0]), "{r}");
        let p = s.catalog.photo(id).unwrap();
        assert!(!p.local);
        assert_eq!((&p.source, p.kept_path()), (&dng, before.kept_path()));
        assert_eq!((&p.content_hash, &p.format, &p.preview_only, p.width), (&before.content_hash, &before.format, &None, before.width));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The photo of the raw `name` as another device of the library developed it: here without that raw. `old`: by a build that
    /// noted only how the raw's hash begins.
    pub(crate) fn elsewhere(s: &mut crate::Session, name: &str, old: bool) -> PhotoId {
        // (a folder of its own: tests run side by side)
        static DEVICES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let device = DEVICES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (mut a, dir, files) = library(&format!("stand-in-elsewhere-{device}"));
        let on_a = import_preview_only(&mut a, &files, name);
        develop(&mut a, &dir, on_a);
        if old {
            forget_note(&mut a, on_a);
            a.apply_quiet(Op::SetDngOrigin { id: on_a, origin: None }).unwrap();
            super::tell_raws(&mut a, None);
        }
        let mut p = lightcraft_catalog::sync::portable(a.catalog.photo(on_a).unwrap());
        p.id = s.catalog.alloc_photo_id();
        assert_eq!((p.stand_in_for.as_deref(), p.converted_from.as_deref(), p.raw_hash()), (None, None, None));
        assert_eq!(p.raw_elsewhere().map(str::len), Some(if old { 16 } else { 32 }));
        // (a build from before card #1126 has only this to go by: it takes that raw for a new photo)
        assert_eq!(p.imported_raw_hash(), None);
        let id = p.id;
        s.apply_quiet(Op::AddPhoto { photo: Box::new(p) }).unwrap();
        drop(a);
        let _ = std::fs::remove_dir_all(&dir);
        id
    }

    /// Run `command` on the photo, selected (a photo command is enabled for a selection).
    fn mark(s: &mut crate::Session, id: PhotoId, command: &str, with: Value) {
        s.selection = crate::Selection::single(id);
        s.execute(command, &with).unwrap();
    }

    fn on_card(files: &std::path::Path, name: &str) -> std::path::PathBuf {
        let path = files.join(name);
        std::fs::write(&path, raw_bytes(name)).unwrap();
        path
    }

    /// The raw of a photo that another device developed is that photo's original here, however it is imported (card #1126: it was
    /// a second photo): what the photo is shown from, its edits, rating and albums stay as they are. Undone, the photo is as it was.
    #[test]
    fn a_raw_another_device_developed_joins_that_photo() {
        for (mode, old) in [("copy", false), ("move", false), ("add", false), ("copy", true)] {
            let (mut s, dir, files) = library(&format!("stand-in-joins-{mode}-{old}"));
            let id = elsewhere(&mut s, "DSC_0001.cr3", old);
            let album = s.execute("album.create", &json!({"name": "Trip"})).unwrap()["id"].as_u64().unwrap();
            s.execute("album.addPhotos", &json!({"id": album, "ids": [id.0]})).unwrap();
            mark(&mut s, id, "photo.rate", json!({"rating": 4}));
            mark(&mut s, id, "develop.set", json!({"control": "light.exposure", "value": 0.5}));
            // (a recorded track covers its time: an import with `tracks` places the photos it adds, which this one isn't)
            s.commit("t", Op::SetCaptured { id, captured: Some("2026-05-01T10:00:30+00:00".into()) }).unwrap();
            let t0 = 1_777_629_600_000i64; // 2026-05-01T10:00:00Z
            s.execute("track.create", &json!({"points": [[t0, 40.4168, -3.7038], [t0 + 60_000, 40.4188, -3.7038]]})).unwrap();
            let before = s.catalog.photo(id).unwrap().clone();
            assert_eq!(before.meta.gps, None);
            let raw = on_card(&files, "DSC_0001.cr3");
            let case = format!("{mode}, old {old}");

            let seen = s.execute("library.importPreview", &json!({"paths": [raw.to_string_lossy()]})).unwrap();
            assert_eq!(seen["candidates"][0]["duplicate"], Value::Null, "{case}: not on this device yet: {seen}");
            let r = import(&mut s, &dir, &raw, json!({"mode": mode, "tracks": {"near": 3600}}));
            assert_eq!((&r["imported"], &r["joined"]), (&json!([id.0]), &json!([id.0])), "{case}: {r}");
            assert!(r["tracks"].is_null(), "{case}: {r}");
            assert_eq!(s.catalog.photos().count(), 1, "{case}");
            let at = if mode == "add" { raw.clone() } else { dir.join("Photos/DSC_0001.cr3") };
            assert_eq!(std::fs::read(&at).unwrap(), raw_bytes("DSC_0001.cr3"), "{case}");
            assert_eq!(raw.exists(), mode != "move", "{case}");
            let p = s.catalog.photo(id).unwrap().clone();
            assert_eq!(p.kept_path(), Some(&*at.to_string_lossy()), "{case}");
            let size = raw_bytes("DSC_0001.cr3").len() as u64;
            assert_eq!(p.converted_from.as_deref().map(|c| (c.name.as_str(), c.size, c.hash.len())), Some(("DSC_0001.cr3", size, 32)), "{case}");
            let as_before = lightcraft_catalog::Photo { stand_in_for: None, converted_from: None, ..(*p).clone() };
            assert_eq!(json!(as_before), json!(*before), "{case}: all else as it was");
            assert_eq!(s.catalog.album(lightcraft_catalog::AlbumId(album)).unwrap().photos, [id], "{case}");

            // the raw again is the photo; undone, it is waiting for its raw as before
            if mode != "move" {
                let again = import(&mut s, &dir, &raw, json!({"mode": mode}));
                assert_eq!((&again["imported"], &again["duplicates"][0]["existing"]), (&json!([]), &json!(id.0)), "{case}: {again}");
                assert!(again["joined"].is_null(), "{case}: {again}");
            }
            s.execute("edit.undo", &json!({})).unwrap();
            assert_eq!(json!(**s.catalog.photo(id).unwrap()), json!(*before), "{case}: undone");
            s.execute("edit.redo", &json!({})).unwrap();
            assert_eq!(s.catalog.photo(id).unwrap().kept_path(), Some(&*at.to_string_lossy()), "{case}: redone");
            drop(s);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// What doesn't join: another raw of the same size, one whose photo is in Recently Deleted or that is only browsed, and a second
    /// copy of a raw in the same import, which is a duplicate. Two photos that wait for one raw: the first has it.
    #[test]
    fn only_the_raw_itself_joins_and_once() {
        let (mut s, dir, files) = library("stand-in-joins-once");
        let id = elsewhere(&mut s, "DSC_0001.cr3", false);
        let second = elsewhere(&mut s, "DSC_0001.cr3", false);
        let trashed = elsewhere(&mut s, "DSC_0002.cr3", false);
        mark(&mut s, trashed, "photo.delete", json!({}));
        let (raw, deleted, other) = (on_card(&files, "DSC_0001.cr3"), on_card(&files, "DSC_0002.cr3"), on_card(&files, "DSC_0003.cr3"));
        let twin = files.join("twin.cr3");
        std::fs::copy(&raw, &twin).unwrap();

        let looked = import(&mut s, &dir, &other, json!({"mode": "add", "local": true}));
        assert!(looked["joined"].is_null(), "{looked}");
        let paths = [&raw, &twin, &deleted, &other].map(|p| json!(p.to_string_lossy()));
        let r = import(&mut s, &dir, &raw, json!({"paths": paths}));
        assert_eq!(r["joined"], json!([id.0]), "{r}");
        assert_eq!(r["imported"].as_array().map(Vec::len), Some(3), "the photo that joined, and two new ones: {r}");
        assert_eq!((&r["duplicates"][0]["existing"], r["duplicates"].as_array().map(Vec::len)), (&json!(id.0), Some(1)), "{r}");
        let p = s.catalog.photo(second).unwrap();
        assert!(p.stand_in_for.is_none() && p.raw_elsewhere().is_some());
        let p = s.catalog.photo(trashed).unwrap();
        assert!(p.deleted && p.stand_in_for.is_none(), "left in Recently Deleted");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Marked where it is and then brought in, such a raw joins with its marks, where the photo has none; its browsed record goes.
    /// With edits of its own it stays a photo of its own.
    #[test]
    fn a_browsed_raw_joins_with_its_marks_unless_it_was_edited() {
        for mode in ["add", "copy", "move"] {
            for edited in [false, true] {
                let case = format!("{mode}, edited {edited}");
                let (mut s, dir, files) = library(&format!("stand-in-joins-browsed-{mode}-{edited}"));
                let id = elsewhere(&mut s, "DSC_0001.cr3", false);
                mark(&mut s, id, "photo.rate", json!({"rating": 2}));
                let raw = on_card(&files, "DSC_0001.cr3");
                let r = import(&mut s, &dir, &raw, json!({"mode": "add", "local": true}));
                let browsed = PhotoId(r["imported"][0].as_u64().unwrap_or_else(|| panic!("{case}: {r}")));
                assert_ne!(browsed, id, "{case}: browsing only looks");
                mark(&mut s, browsed, "photo.rate", json!({"rating": 5}));
                mark(&mut s, browsed, "photo.flag", json!({"flag": "pick"}));
                if edited {
                    mark(&mut s, browsed, "develop.set", json!({"control": "light.exposure", "value": 0.5}));
                }
                let marked = s.catalog.photo(browsed).unwrap().clone();

                let r = import(&mut s, &dir, &raw, json!({"mode": mode, "copyBrowsed": mode != "add"}));
                let at = if mode == "add" { raw.clone() } else { dir.join("Photos/DSC_0001.cr3") };
                if edited {
                    assert_eq!((&r["imported"], &r["joined"]), (&json!([browsed.0]), &Value::Null), "{case}: {r}");
                    assert_eq!(s.catalog.photo(browsed).unwrap().develop.light.exposure, 0.5, "{case}");
                    assert!(s.catalog.photo(id).unwrap().stand_in_for.is_none(), "{case}");
                } else {
                    assert_eq!((&r["imported"], &r["joined"]), (&json!([id.0]), &json!([id.0])), "{case}: {r}");
                    assert_eq!(s.catalog.photos().count(), 1, "{case}: the browsed record is gone");
                    let p = s.catalog.photo(id).unwrap();
                    assert_eq!((p.rating, p.flag, p.kept_path()), (2, lightcraft_catalog::Flag::Pick, Some(&*at.to_string_lossy())), "{case}");
                    s.execute("edit.undo", &json!({})).unwrap();
                    let p = s.catalog.photo(id).unwrap();
                    assert_eq!(
                        (p.rating, p.flag, p.kept_path() == Some(&*at.to_string_lossy())),
                        (2, lightcraft_catalog::Flag::None, false),
                        "{case}"
                    );
                    // (a moved file is no longer where it was browsed)
                    let back = s.catalog.photo(browsed).map(|p| (p.local, p.rating, p.flag));
                    assert_eq!(back, (mode != "move").then_some((true, marked.rating, marked.flag)), "{case}: undone");
                }
                drop(s);
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    /// A second photo of a raw that another device developed (made before card #1126) is a duplicate of that photo (card #1127), and
    /// merged into it leaves it the raw. The other way round, the raw's own photo stays as it is.
    #[test]
    fn a_second_photo_of_a_developed_raw_is_a_duplicate_of_it() {
        for old in [false, true] {
            let (mut s, dir, files) = library(&format!("stand-in-duplicates-{old}"));
            let raw = on_card(&files, "DSC_0001.cr3");
            let r = import(&mut s, &dir, &raw, json!({}));
            let second = PhotoId(r["imported"][0].as_u64().unwrap_or_else(|| panic!("{r}")));
            let r = import(&mut s, &dir, &on_card(&files, "DSC_0002.cr3"), json!({}));
            let other = PhotoId(r["imported"][0].as_u64().unwrap_or_else(|| panic!("{r}")));
            let id = elsewhere(&mut s, "DSC_0001.cr3", old);
            mark(&mut s, id, "photo.rate", json!({"rating": 3}));
            let r = s.execute("library.findDuplicates", &json!({})).unwrap();
            let group = &r["groups"][0];
            assert_eq!((&r["groupCount"], &group["keep"], group["photos"].as_array().map(Vec::len)), (&json!(1), &json!(id.0), Some(2)), "{r}");
            assert_eq!(group["hash"], json!(s.catalog.photo(second).unwrap().content_hash), "the raw's");

            assert!(s.execute("library.mergeDuplicates", &json!({"id": id.0, "ids": [other.0]})).is_err(), "another raw");
            s.execute("library.mergeDuplicates", &json!({"id": id.0, "ids": [second.0]})).unwrap();
            let at = dir.join("Photos/DSC_0001.cr3").to_string_lossy().to_string();
            let p = s.catalog.photo(id).unwrap();
            assert_eq!((p.kept_path(), p.raw_hash().map(str::len)), (Some(at.as_str()), Some(32)), "it has the raw now");
            assert!(s.catalog.photo(second).unwrap().deleted);
            let r = import(&mut s, &dir, &raw, json!({}));
            assert_eq!((&r["imported"], &r["duplicates"][0]["existing"]), (&json!([]), &json!(id.0)), "{r}");
            // one undo step
            s.execute("edit.undo", &json!({})).unwrap();
            assert!(s.catalog.photo(id).unwrap().stand_in_for.is_none() && !s.catalog.photo(second).unwrap().deleted);

            let before = s.catalog.photo(second).unwrap().clone();
            s.execute("library.mergeDuplicates", &json!({"id": second.0, "ids": [id.0]})).unwrap();
            let p = s.catalog.photo(second).unwrap();
            assert_eq!((&p.source, &p.stand_in_for, p.rating), (&before.source, &None, 3));
            drop(s);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A camera's file whose raw was developed by a build that noted only how it begins is known by its name and the second it was
    /// taken (card #1127), never by its name alone.
    #[test]
    fn a_cameras_file_developed_before_is_known_by_its_name_and_time() {
        let (mut s, dir, files) = library("stand-in-camera");
        let id = import_preview_only(&mut s, &files, "DSC_0001.cr3");
        develop(&mut s, &dir, id);
        forget_note(&mut s, id);
        let taken = |s: &mut crate::Session, at: Option<&str>| s.apply_quiet(Op::SetCaptured { id, captured: at.map(str::to_string) }).unwrap();
        let on_camera = |s: &crate::Session, name: &str, at: Option<&str>| {
            let captured = at.map(str::to_string);
            let file =
                crate::devices::CameraFile { id: name.into(), name: name.into(), size: 7, exif_dated: at.is_some(), captured, ..Default::default() };
            crate::devices::review(&s.catalog, vec![file])[0].existing
        };
        let at = "2026-12-01T10:00:00";
        taken(&mut s, Some(at));
        assert_eq!(on_camera(&s, "DSC_0001.CR3", Some(at)), Some(id.0));
        assert_eq!(on_camera(&s, "DSC_0001.CR3", Some("2026-12-01T10:00:01")), None, "another one of that name");
        assert_eq!(on_camera(&s, "DSC_0002.CR3", Some(at)), None);
        assert_eq!(on_camera(&s, "DSC_0001.CR3", None), None, "the camera doesn't say when");
        taken(&mut s, None);
        assert_eq!(on_camera(&s, "DSC_0001.CR3", Some(at)), None);
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A trip's cover and a note's photo are still that photo after it was developed, here and on a device that gets the DNG
    /// through a server, and the album made of the trip has the cover (card #1127).
    #[test]
    fn a_trip_keeps_a_photo_that_was_developed() {
        let (mut s, dir, files) = library("stand-in-trip");
        let first = import_preview_only(&mut s, &files, "DSC_0002.cr3");
        let id = import_preview_only(&mut s, &files, "DSC_0001.cr3");
        let trip = s.execute("trip.create", &json!({"name": "Alps", "photos": [first.0, id.0], "cover": id.0})).unwrap()["trip"]["id"].clone();
        s.execute("trip.note.add", &json!({"trip": trip, "text": "Summit", "photo": id.0})).unwrap();
        let shows = |s: &mut crate::Session, id: PhotoId, when: &str| {
            let t = s.execute("trip.get", &json!({"id": trip})).unwrap();
            assert_eq!((&t["coverPhoto"], &t["photos"]), (&json!(id.0), &json!(2)), "{when}: {t}");
            let notes = s.execute("trip.notes", &json!({"trip": trip})).unwrap();
            assert_eq!(notes["notes"][0]["photoId"], json!(id.0), "{when}: {notes}");
            let album = s.execute("trip.toAlbum", &json!({"id": trip})).unwrap()["album"].as_u64().unwrap();
            assert_eq!(s.catalog.album(lightcraft_catalog::AlbumId(album)).unwrap().cover, Some(id), "{when}");
        };
        shows(&mut s, id, "before");
        develop(&mut s, &dir, id);
        shows(&mut s, id, "developed");
        // chosen after it was developed, it is named by the raw: a device without a server's DNG has that
        let t = s.execute("trip.update", &json!({"id": trip, "cover": id.0})).unwrap();
        let raw = s.catalog.photo(id).unwrap().raw_hash().map(str::to_string);
        assert_eq!(t["trip"]["cover"]["key"], json!(raw), "{t}");
        // added again it is there once, and taken out it is out, whatever the trip knows it by
        let r = s.execute("trip.addPhotos", &json!({"id": trip, "photos": [id.0]})).unwrap();
        assert_eq!(r["photos"], json!(2), "{r}");
        let r = s.execute("trip.removePhotos", &json!({"id": trip, "photos": [id.0]})).unwrap();
        assert_eq!(r["photos"], json!(1), "{r}");
        s.execute("trip.addPhotos", &json!({"id": trip, "photos": [id.0]})).unwrap();
        // the photo as another device has it
        let there = elsewhere(&mut s, "DSC_0001.cr3", false);
        s.apply_quiet(Op::RemovePhoto { id }).unwrap();
        shows(&mut s, there, "on another device");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The raw a stand-in was developed from is that photo again, as it was before (card #1105: put the card in once more, and it
    /// came in a second time): copied or added, from another folder and under another name, in the import review and in the list of
    /// a camera's files, and after the library is opened again. Another raw of the same size, or of the same name, is new.
    #[test]
    fn the_raw_of_a_stand_in_imported_again_is_that_photo() {
        let (mut s, dir, files) = library("stand-in-again");
        let card = files.join("DSC_0001.cr3");
        std::fs::write(&card, raw_bytes("DSC_0001.cr3")).unwrap();
        let r = import(&mut s, &dir, &card, json!({}));
        let id = PhotoId(r["imported"][0].as_u64().unwrap_or_else(|| panic!("{r}")));
        let before = import(&mut s, &dir, &card, json!({}));
        assert_eq!((&before["imported"], &before["duplicates"][0]["reason"]), (&json!([]), &json!("content")), "before: {before}");
        develop(&mut s, &dir, id);

        let elsewhere = files.join("other").join("renamed.cr3");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::copy(&card, &elsewhere).unwrap();
        let size = std::fs::metadata(&card).unwrap().len();
        let on_camera = |s: &crate::Session, name: &str, size: u64| {
            let file = crate::devices::CameraFile { id: name.into(), name: name.into(), size, ..Default::default() };
            crate::devices::review(&s.catalog, vec![file])[0].existing
        };
        let check = |s: &mut crate::Session, when: &str| {
            for (file, mode) in [(&card, "copy"), (&card, "add"), (&elsewhere, "copy"), (&elsewhere, "add")] {
                let r = import(s, &dir, file, json!({"mode": mode}));
                assert_eq!(r["imported"], json!([]), "{when}, {mode} {file:?}: {r}");
                let d = &r["duplicates"][0];
                assert_eq!((&d["existing"], &d["reason"]), (&json!(id.0), &json!("content")), "{when}, {mode} {file:?}: {r}");
                let r = s.execute("library.importPreview", &json!({"paths": [file.to_string_lossy()]})).unwrap();
                let c = &r["candidates"][0];
                assert_eq!((&c["duplicate"], &c["existing"]), (&json!("content"), &json!(id.0)), "{when}, reviewed: {r}");
            }
            assert_eq!(s.catalog.photos().count(), 1, "{when}");
            assert_eq!(on_camera(s, "DSC_0001.cr3", size), Some(id.0), "{when}: on the camera");
            assert_eq!(on_camera(s, "DSC_0002.cr3", size), None, "{when}: another file of the camera");
        };
        check(&mut s, "developed");
        // its size and content are its DNG's, and it is developed as that DNG: nothing of how it looks comes from the raw's note
        let p = s.catalog.photo(id).unwrap().clone();
        let from = p.converted_from.as_deref().unwrap();
        assert_eq!((from.name.as_str(), from.size, from.format.as_str()), ("DSC_0001.cr3", size, ""));
        let bare = lightcraft_catalog::Photo { converted_from: None, ..(*p).clone() };
        assert_eq!((p.camera_format(), p.relative_wb(), p.fitted_look()), (bare.camera_format(), bare.relative_wb(), bare.fitted_look()));
        assert_eq!((p.camera_format(), p.camera_defaults()), ("DNG", bare.camera_defaults()));
        // reading its file again leaves the note
        s.execute("photo.reload", &json!({"ids": [id.0]})).unwrap();
        check(&mut s, "reloaded");
        s.persist().unwrap();
        drop(s);
        let mut s = crate::Session::new().with_fs();
        s.open_library(dir.join("lib"), false).unwrap();
        check(&mut s, "opened again");

        // the same size, and the same name, but another raw
        let same_size = files.join("DSC_0002.cr3");
        std::fs::write(&same_size, raw_bytes("DSC_0002.cr3")).unwrap();
        assert_eq!(std::fs::metadata(&same_size).unwrap().len(), size);
        assert_eq!(import(&mut s, &dir, &same_size, json!({}))["imported"].as_array().map(Vec::len), Some(1));
        std::fs::write(&elsewhere, raw_bytes("another raw.cr3")).unwrap();
        let same_name = elsewhere.with_file_name("DSC_0001.cr3");
        std::fs::rename(&elsewhere, &same_name).unwrap();
        assert_eq!(import(&mut s, &dir, &same_name, json!({}))["imported"].as_array().map(Vec::len), Some(1));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stand-in of a build that didn't note the raw has the beginning of the raw's hash in its DNG's folder, by either hash function
    /// (a library keeps the older one for the files it had then): that raw is a duplicate too, and no other file is.
    #[test]
    fn a_stand_in_without_the_note_knows_its_raw_by_its_folder() {
        for old_hash in [false, true] {
            let (mut s, dir, files) = library(&format!("stand-in-unnoted-{old_hash}"));
            let card = files.join("DSC_0001.cr3");
            let bytes = raw_bytes("DSC_0001.cr3");
            std::fs::write(&card, &bytes).unwrap();
            let id = PhotoId(import(&mut s, &dir, &card, json!({}))["imported"][0].as_u64().unwrap());
            let hash = if old_hash { lightcraft_preview::hash_bytes(&bytes) } else { lightcraft_preview::content_hash(&bytes) }.to_string();
            let p = s.catalog.photo(id).unwrap().clone();
            s.apply_quiet(Op::SetContent {
                id,
                width: p.width,
                height: p.height,
                file_size: p.file_size,
                content_hash: Some(hash.clone()),
                preview_only: p.preview_only.clone(),
                preview_checked: p.preview_checked.clone(),
            })
            .unwrap();
            develop(&mut s, &dir, id);
            assert_eq!(s.catalog.photo(id).unwrap().converted_from.as_deref().map(|c| c.hash.clone()), Some(hash), "the hash the library had");
            forget_note(&mut s, id);

            for mode in ["copy", "add"] {
                let r = import(&mut s, &dir, &card, json!({"mode": mode}));
                let d = &r["duplicates"][0];
                assert_eq!((&r["imported"], &d["existing"], &d["reason"]), (&json!([]), &json!(id.0), &json!("content")), "{old_hash} {mode}: {r}");
            }
            let r = s.execute("library.importPreview", &json!({"paths": [card.to_string_lossy()]})).unwrap();
            assert_eq!((&r["candidates"][0]["duplicate"], &r["candidates"][0]["existing"]), (&json!("content"), &json!(id.0)), "{old_hash}: {r}");
            let other = files.join("DSC_0002.cr3");
            std::fs::write(&other, raw_bytes("DSC_0002.cr3")).unwrap();
            assert_eq!(import(&mut s, &dir, &other, json!({}))["imported"].as_array().map(Vec::len), Some(1), "{old_hash}: another raw");
            // in Recently Deleted it is not taken for the raw: too little is known to pass over what may be the only copy
            s.execute("photo.delete", &json!({"ids": [id.0]})).unwrap();
            assert_eq!(import(&mut s, &dir, &card, json!({}))["imported"].as_array().map(Vec::len), Some(1), "{old_hash}: deleted");
            drop(s);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// In Recently Deleted, a stand-in's photo is what the import was asked to do with deleted photos: left there, brought back as it
    /// was, or replaced by a new one, which leaves the raw it kept alone. Once that raw is gone, the one imported is a new photo.
    #[test]
    fn a_deleted_stand_in_met_again_by_its_raw() {
        for (on_deleted, kept) in [("skip", true), ("restore", true), ("fresh", true), ("skip", false), ("restore", false), ("fresh", false)] {
            let (mut s, dir, files) = library(&format!("stand-in-deleted-{on_deleted}-{kept}"));
            let card = files.join("DSC_0001.cr3");
            let bytes = raw_bytes("DSC_0001.cr3");
            std::fs::write(&card, &bytes).unwrap();
            let id = PhotoId(import(&mut s, &dir, &card, json!({}))["imported"][0].as_u64().unwrap());
            develop(&mut s, &dir, id);
            let photo = s.catalog.photo(id).unwrap().clone();
            let own = std::path::PathBuf::from(photo.kept_path().unwrap());
            s.execute("photo.delete", &json!({"ids": [id.0]})).unwrap();
            if !kept {
                std::fs::remove_file(&own).unwrap();
            }
            let r = import(&mut s, &dir, &card, json!({"onDeleted": on_deleted}));
            let case = format!("{on_deleted}, its raw {}: {r}", if kept { "there" } else { "gone" });
            let old = s.catalog.photo(id).cloned();
            let new = r["imported"][0].as_u64().map(PhotoId);
            match (on_deleted, kept) {
                ("skip", true) => {
                    assert_eq!((new, &r["duplicates"][0]["existingDeleted"]), (None, &json!(true)), "{case}");
                    assert!(old.unwrap().deleted, "{case}");
                }
                ("restore", true) => {
                    let old = old.unwrap();
                    assert_eq!((new, &r["restored"]), (None, &json!([id.0])), "{case}");
                    assert_eq!((old.deleted, &old.source, old.kept_path()), (false, &photo.source, photo.kept_path()), "{case}");
                }
                _ => {
                    let new = s.catalog.photo(new.unwrap_or_else(|| panic!("{case}"))).unwrap();
                    assert!(!new.deleted && new.stand_in_for.is_none(), "{case}");
                    assert_eq!(std::fs::read(new.kept_path().unwrap()).unwrap(), bytes, "{case}");
                    assert_eq!(old.is_none(), on_deleted == "fresh", "{case}");
                }
            }
            assert_eq!(own.exists(), kept || new.is_some_and(|n| s.catalog.photo(n).unwrap().kept_path() == photo.kept_path()), "{case}");
            assert_eq!(std::fs::read(&card).unwrap(), bytes, "{case}");
            drop(s);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A card browsed again, its raw developed by the host there too: imported, it is the photo the library has.
    #[test]
    fn a_browsed_stand_in_the_library_has_is_a_duplicate() {
        for (mode, copy_browsed) in [("add", false), ("copy", false), ("copy", true)] {
            let (mut s, dir, raw, browsed, _) = browsed_stand_in(&format!("stand-in-browsed-again-{mode}-{copy_browsed}"));
            // (the library's own came in from elsewhere, and was developed too)
            let own = dir.join("own.cr3");
            std::fs::copy(&raw, &own).unwrap();
            let id = PhotoId(import(&mut s, &dir, &own, json!({}))["imported"][0].as_u64().unwrap());
            develop(&mut s, &dir, id);
            let r = s.execute("library.importPreview", &json!({"paths": [raw.to_string_lossy()]})).unwrap();
            assert_eq!((&r["candidates"][0]["duplicate"], &r["candidates"][0]["existing"]), (&json!("content"), &json!(id.0)), "{mode}: {r}");
            let r = import(&mut s, &dir, &raw, json!({"mode": mode, "copyBrowsed": copy_browsed}));
            assert_eq!((&r["imported"], &r["duplicates"][0]["existing"]), (&json!([]), &json!(id.0)), "{mode} {copy_browsed}: {r}");
            assert!(s.catalog.photo(browsed).unwrap().local, "{mode} {copy_browsed}");
            drop(s);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A physical Duplicate has a file of its own, and doesn't stand for the raw it was copied from: developed by the host, it
    /// doesn't either, and with its original gone from the library that raw is new.
    #[test]
    fn the_stand_in_of_a_duplicate_does_not_claim_the_raw() {
        let (mut s, dir, files) = library("stand-in-of-a-duplicate");
        let card = files.join("DSC_0001.cr3");
        std::fs::write(&card, raw_bytes("DSC_0001.cr3")).unwrap();
        let id = PhotoId(import(&mut s, &dir, &card, json!({}))["imported"][0].as_u64().unwrap());
        s.execute("photo.duplicate", &json!({"ids": [id.0]})).unwrap();
        let twin = s.catalog.photos().map(|p| p.id).find(|p| *p != id).unwrap();
        assert!(s.catalog.photo(twin).unwrap().content_hash.as_deref().unwrap().contains(":dup"));
        develop(&mut s, &dir, twin);
        assert_eq!(s.catalog.photo(twin).unwrap().imported_raw_hash(), None);
        let r = import(&mut s, &dir, &card, json!({}));
        assert_eq!(r["duplicates"][0]["existing"], json!(id.0), "{r}");
        let gone = s.catalog.delete_photos_permanently_ops(&[id]);
        s.apply_quiet(gone).unwrap();
        assert_eq!(import(&mut s, &dir, &card, json!({}))["imported"].as_array().map(Vec::len), Some(1));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stand-in's photo goes by its original (card #573): its XMP sidecar is written beside the original, not beside the DNG in
    /// the library's Derived folder, and read again from there once another app changed it; renaming the folder, or locating it
    /// where it went, takes the photo along (undo brings it back), and all of it lasts through a reopen.
    #[test]
    fn a_stand_in_follows_its_original_s_sidecar_and_folder() {
        let (mut s, dir, files) = library("stand-in-follows");
        let trip = files.join("trip");
        std::fs::create_dir_all(&trip).unwrap();
        std::fs::write(trip.join("DSC_0001.cr3"), cr3_with_preview(96, 64)).unwrap();
        std::fs::write(trip.join("DSC_0002.cr3"), cr3_with_preview(80, 60)).unwrap();
        let tiff = dir.join("linear.tif");
        std::fs::write(&tiff, linear_tiff(64, 48, 1.0)).unwrap();
        let browse =
            |s: &mut crate::Session, folder: &std::path::Path| s.execute("library.browse", &json!({"path": folder.to_string_lossy()})).unwrap();
        browse(&mut s, &trip);
        let id = s.catalog.photos().find(|p| p.file_name == "DSC_0001.cr3").map(|p| p.id).unwrap();
        let r = s.execute("photo.attachDecoded", &json!({"id": id.0, "path": tiff.to_string_lossy()})).unwrap();
        let derived = std::path::PathBuf::from(r["path"].as_str().unwrap()).parent().unwrap().to_path_buf();
        let kept = |s: &crate::Session| s.catalog.photo(id).unwrap().kept_path().unwrap().to_string();
        let in_folder = |folder: &std::path::Path| folder.join("DSC_0001.cr3").to_string_lossy().to_string();
        assert_eq!(kept(&s), in_folder(&trip));

        // the sidecar: written beside the original by an edit (a Local photo writes it always), none in Derived
        s.execute("develop.set", &json!({"ids": [id.0], "control": "light.exposure", "value": 0.5})).unwrap();
        let sidecar = crate::sidecar::sidecar_path(&kept(&s), s.sidecar_naming(id));
        assert_eq!(sidecar.parent(), Some(trip.as_path()), "{}", sidecar.display());
        assert!(sidecar.is_file(), "the sidecar is beside the original");
        let stray: Vec<_> =
            std::fs::read_dir(&derived).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("xmp"))).collect();
        assert!(stray.is_empty(), "no sidecar beside the stand-in: {stray:?}");
        // another app rates it in that sidecar: browsing the folder again reads it
        std::fs::write(
            &sidecar,
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
              <rdf:Description rdf:about="" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="5"/></rdf:RDF></x:xmpmeta>"#,
        )
        .unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&sidecar).unwrap().set_modified(later).unwrap();
        browse(&mut s, &trip);
        assert_eq!(s.catalog.photo(id).unwrap().rating, 5, "the original's sidecar was read again");

        // the folder renamed: the photo goes along, and comes back with undo
        let holiday = files.join("holiday");
        s.execute("folder.rename", &json!({"path": trip.to_string_lossy(), "name": "holiday"})).unwrap();
        assert_eq!(kept(&s), in_folder(&holiday));
        assert_eq!(s.visible().len(), 2, "the renamed folder shows both photos");
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(kept(&s), in_folder(&trip));
        s.execute("edit.redo", &json!({})).unwrap();
        assert_eq!(kept(&s), in_folder(&holiday));

        // the folder moved behind the library's back (a drive mounted elsewhere, a bookmark that leads elsewhere), then located
        let away = files.join("away");
        std::fs::rename(&holiday, &away).unwrap();
        let r = s.execute("folder.updateLocation", &json!({"from": holiday.to_string_lossy(), "to": away.to_string_lossy()})).unwrap();
        assert_eq!(r["relinked"].as_u64(), Some(1), "{r}");
        assert_eq!(kept(&s), in_folder(&away));
        let sidecar = crate::sidecar::sidecar_path(&kept(&s), s.sidecar_naming(id));
        std::fs::remove_file(&sidecar).unwrap();
        s.execute("develop.set", &json!({"ids": [id.0], "control": "light.exposure", "value": 0.25})).unwrap();
        assert!(sidecar.is_file(), "the next edit writes it beside the original, where it went");

        // the catalog keeps it
        s.persist().unwrap();
        drop(s);
        let mut s = crate::Session::new().with_fs();
        s.open_library(dir.join("lib"), false).unwrap();
        assert_eq!(kept(&s), in_folder(&away));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A library of a build before the catalog kept a stand-in's original (format 23 and older: the library's `stand-ins.json`)
    /// has it moved into the catalog when it opens, journaled, with nothing to undo; a photo that already says, or that is not
    /// linked to a DNG the file names, is left as it is.
    #[test]
    fn stand_ins_json_moves_into_the_catalog() {
        use lightcraft_catalog::Op;
        let (mut s, dir, files) = library("stand-in-json");
        let id = import_preview_only(&mut s, &files, "DSC_0008.cr3");
        // (another photo, not the same file: an import of the same content finds it already there)
        let other_path = files.join("DSC_0009.cr3");
        std::fs::write(&other_path, cr3_with_preview(80, 60)).unwrap();
        let other = PhotoId(s.execute("library.import", &json!({"paths": [other_path.to_string_lossy()]})).unwrap()["imported"][0].as_u64().unwrap());
        let tiff = dir.join("linear.tif");
        std::fs::write(&tiff, linear_tiff(32, 32, 1.0)).unwrap();
        let r = s.execute("photo.attachDecoded", &json!({"id": id.0, "path": tiff.to_string_lossy()})).unwrap();
        let original = files.join("DSC_0008.cr3").to_string_lossy().to_string();
        assert_eq!(r["original"].as_str(), Some(original.as_str()));
        // as an older build left it: no field, the file
        s.apply_quiet(Op::SetStandIn { id, path: None }).unwrap();
        let derived = dir.join("lib").join("Derived");
        let key = std::path::Path::new(r["path"].as_str().unwrap()).strip_prefix(&derived).unwrap().to_string_lossy().replace('\\', "/");
        let homes = json!({"homes": {key: original, "gone/x.dng": "/nowhere/x.cr3"}});
        std::fs::write(dir.join("lib").join(super::HOMES_FILE), homes.to_string()).unwrap();
        s.persist().unwrap();
        drop(s);

        let mut s = crate::Session::new().with_fs();
        s.open_library(dir.join("lib"), false).unwrap();
        assert_eq!(s.catalog.photo(id).unwrap().kept_path(), Some(original.as_str()));
        assert_eq!(s.catalog.photo(other).unwrap().stand_in_for, None);
        assert!(s.undo.is_empty(), "not an undo step");
        s.persist().unwrap();
        drop(s);
        // journaled: it holds without the file
        std::fs::remove_file(dir.join("lib").join(super::HOMES_FILE)).unwrap();
        let mut s = crate::Session::new().with_fs();
        s.open_library(dir.join("lib"), false).unwrap();
        assert_eq!(s.catalog.photo(id).unwrap().kept_path(), Some(original.as_str()));
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A call that names its photo is taken with nothing selected (an export from a script or the control channel names its photos and
    /// selects none); one that names none still needs a selection.
    #[test]
    fn a_photo_named_by_id_takes_a_stand_in_with_nothing_selected() {
        let (mut s, dir, files) = library("stand-in-unselected");
        let id = import_preview_only(&mut s, &files, "DSC_0004.cr3");
        let tiff = dir.join("linear.tif");
        std::fs::write(&tiff, linear_tiff(32, 32, 1.0)).unwrap();
        s.selection.ids.clear();
        s.selection.active = None;
        let e = s.execute("photo.attachDecoded", &json!({"path": tiff.to_string_lossy()})).unwrap_err().to_string();
        assert!(e.contains("no photos selected"), "{e}");
        let r = s.execute("photo.attachDecoded", &json!({"id": id.0, "path": tiff.to_string_lossy()})).unwrap();
        assert_eq!((r["width"].as_u64(), r["height"].as_u64()), (Some(32), Some(32)), "{r}");
        assert!(s.catalog.photo(id).unwrap().preview_only.is_none());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What can't take a stand-in is refused with a reason and left as it was: an edited photo (its settings mean
    /// something else on a linear picture) unless `force`, a photo that decodes, a missing or hostile file.
    #[test]
    fn a_stand_in_is_refused_where_it_does_not_fit() {
        let (mut s, dir, files) = library("stand-in-refused");
        let id = import_preview_only(&mut s, &files, "DSC_0002.cr3");
        let tiff = dir.join("linear.tif");
        std::fs::write(&tiff, linear_tiff(32, 32, 1.0)).unwrap();
        let p = json!({"id": id.0, "path": tiff.to_string_lossy()});

        s.execute("develop.set", &json!({"ids": [id.0], "control": "light.exposure", "value": 0.8})).unwrap();
        let e = s.execute("photo.attachDecoded", &p).unwrap_err().to_string();
        assert!(e.contains("edits") && e.contains("force"), "{e}");
        assert!(s.catalog.photo(id).unwrap().preview_only.is_some());
        let forced = json!({"id": id.0, "path": tiff.to_string_lossy(), "force": true});
        assert!(s.execute("photo.attachDecoded", &forced).is_ok());
        assert_eq!(s.catalog.photo(id).unwrap().develop.light.exposure, 0.8, "forced: the edits stay");
        // now a raw: nothing more to stand in for
        let e = s.execute("photo.attachDecoded", &forced).unwrap_err().to_string();
        assert!(e.contains("embedded preview"), "{e}");

        let other = import_preview_only(&mut s, &files, "DSC_0003.cr3");
        let missing = json!({"id": other.0, "path": dir.join("nothing.tif").to_string_lossy()});
        assert!(s.execute("photo.attachDecoded", &missing).is_err());
        let junk = dir.join("junk.tif");
        std::fs::write(&junk, b"II*\0not a tiff at all").unwrap();
        assert!(s.execute("photo.attachDecoded", &json!({"id": other.0, "path": junk.to_string_lossy()})).is_err());
        assert!(s.execute("photo.attachDecoded", &json!({"id": other.0})).is_err(), "no path");
        for white in [json!([0.3]), json!([2.0, 2.0]), json!("warm"), json!([null, 0.3])] {
            let p = json!({"id": other.0, "path": tiff.to_string_lossy(), "whiteXY": white});
            assert!(s.execute("photo.attachDecoded", &p).is_err(), "{white}");
        }
        let not_jpeg = dir.join("preview.jpg");
        std::fs::write(&not_jpeg, b"definitely not a jpeg").unwrap();
        let bad_preview = json!({"id": other.0, "path": tiff.to_string_lossy(), "previewPath": not_jpeg.to_string_lossy()});
        assert!(s.execute("photo.attachDecoded", &bad_preview).is_err(), "a preview that isn't a JPEG");
        assert!(s.execute("photo.attachDecoded", &json!({"id": 99999, "path": tiff.to_string_lossy()})).is_err(), "no such photo");
        assert!(s.catalog.photo(other).unwrap().preview_only.is_some(), "every refusal left the photo as it was");
        assert!(!dir.join("lib").join("Derived").join("junk").exists());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
