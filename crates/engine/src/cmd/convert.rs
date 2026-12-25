//! Convert to DNG: a raw photo's original is re-encoded as a lossless DNG (its develop settings
//! embedded as XMP) next to it, and the photo is relinked to the DNG. The original stays on
//! disk; undo relinks the photo to it. The DNG says which raw it was made of, as an import's does
//! ([`lightcraft_raw::made_from`]), so the photo goes on looking as it did.

use std::path::{Path, PathBuf};

use lightcraft_catalog::{MediaKind, Op, PhotoId, Source};
use lightcraft_preview::ContentHasher;
use lightcraft_raw::SourceFile;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{CommandSpec, always, bad, cmd, has_active, has_selection};
use crate::{Result, Session};

/// `<stem>.dng`, then `<stem>-2.dng`, `<stem>-3.dng`… next to `path`.
fn dng_names(path: &str) -> impl Iterator<Item = std::path::PathBuf> {
    let p = Path::new(path);
    let dir = p.parent().unwrap_or(Path::new("")).to_path_buf();
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "photo".into());
    (1u64..).map(move |n| if n == 1 { dir.join(format!("{stem}.dng")) } else { dir.join(format!("{stem}-{n}.dng")) })
}

/// The DNGs already next to `path` under a name [`dng_names`] gives, whatever numbers are missing between them, in
/// number order and with the names they have on disk (ASCII case ignored). Empty when the folder can't be listed.
fn existing_dng_names(path: &str) -> Vec<PathBuf> {
    let p = Path::new(path);
    let dir = p.parent().unwrap_or(Path::new(""));
    let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "photo".into());
    let Ok(entries) = std::fs::read_dir(if dir.as_os_str().is_empty() { Path::new(".") } else { dir }) else { return Vec::new() };
    let mut found: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let text = name.to_string_lossy();
            let (base, ext) = text.rsplit_once('.')?;
            if !ext.eq_ignore_ascii_case("dng") || !base.get(..stem.len())?.eq_ignore_ascii_case(&stem) {
                return None;
            }
            let rest = base.get(stem.len()..)?;
            let n = if rest.is_empty() {
                1
            } else {
                let digits = rest.strip_prefix('-')?;
                if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                digits.parse::<u64>().ok().filter(|n| *n >= 2)?
            };
            Some((n, dir.join(&name)))
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, p)| p).collect()
}

#[derive(Debug)]
pub(crate) enum CopyDngError {
    Changed,
    Conversion(String),
}

/// The path of a verified raw copy may have been reused. Only give the resulting DNG the
/// original raw's alias if the bytes supplied to the encoder really have that hash.
/// (It doesn't say which file it is made of, as [`write_or_find_dng_for`]'s does: a raw copied again under another name
/// has to give the same bytes, which is how the import finds the photo it made before.)
pub(crate) fn write_dng_with(
    file_bytes: Option<&crate::merge::ByteReader>,
    path: &str,
    expected: Option<&str>,
) -> std::result::Result<WrittenDng, CopyDngError> {
    let (bytes, hash) = raw_input(file_bytes, path).map_err(CopyDngError::Conversion)?;
    if expected.is_some_and(|h| !hash.is(h)) {
        return Err(CopyDngError::Changed);
    }
    let dng = encode_verified_dng(bytes, path, None, String::new()).map_err(CopyDngError::Conversion)?;
    write_verified_dng(path, &dng).map_err(CopyDngError::Conversion)
}

type WrittenDng = (String, crate::media::ProbeInfo, std::fs::File);

/// A matching DNG whose path is free is preferred. When every match is taken, return the first
/// match for the caller to handle. Probe the actual bytes of a reused file, including its own hash.
fn write_or_find_dng_for(
    s: &Session,
    photo: &lightcraft_catalog::Photo,
    path: &str,
    packet: String,
    taken: &dyn Fn(&str) -> bool,
) -> std::result::Result<(WrittenDng, bool, ContentHasher, DngImage), String> {
    let file_bytes = s.media.file_bytes.as_ref();
    let (bytes, input_hash) = raw_input(file_bytes, path)?;
    // (the library's own hash of the raw while the file still has it; a physical Duplicate's says it is one)
    let known = photo.content_hash.clone().filter(|h| input_hash.is(h) || h.contains(":dup"));
    let from = SourceFile {
        name: Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        size: bytes.len() as u64,
        hash: known.unwrap_or_else(|| input_hash.finish().to_string()),
        format: photo.format.clone(),
    };
    let dng = encode_verified_dng(bytes, path, Some(from), packet)?;
    let decoded = lightcraft_raw::decode(&dng).map_err(|e| format!("{path}: the DNG written for it doesn't decode ({e}); the raw is kept"))?;
    let image = DngImage::of(&decoded);
    if let Some((existing, info)) = find_same_dng(file_bytes, path, &decoded, taken) {
        let file = crate::read_file::open_regular(&existing).map_err(|e| format!("{existing}: {e}"))?;
        return Ok(((existing, info, file), true, input_hash, image));
    }
    drop(decoded);
    write_verified_dng(path, &dng).map(|written| (written, false, input_hash, image))
}

fn write_verified_dng(path: &str, dng: &[u8]) -> std::result::Result<WrittenDng, String> {
    let info = crate::files::probe_bytes("converted.dng", dng)?;
    let (out, file) = lightcraft_catalog::safe_file::write_new_unique_open(&mut dng_names(path), dng)
        .map_err(|e| format!("{path}: could not write its DNG ({e}); the raw is kept"))?;
    Ok((out.to_string_lossy().to_string(), info, file))
}

pub(crate) fn converted_lens(photo: &lightcraft_catalog::Photo, info: &crate::media::ProbeInfo) -> Option<lightcraft_develop::EmbeddedLens> {
    use lightcraft_develop::LensSource;
    let stored = photo.embedded_lens.as_deref().copied();
    stored
        .filter(|lens| lens.source == LensSource::Chosen)
        .or(info.embedded_lens)
        .or_else(|| stored.filter(|lens| lens.source == LensSource::Database))
}

/// Do two decoded rasters hold the same raw data (dimensions, channels and every sample)?
pub(crate) fn same_raw_samples(a: &lightcraft_raw::RawImage, b: &lightcraft_raw::RawImage) -> bool {
    (a.width, a.height, a.cpp) == (b.width, b.height, b.cpp)
        && match (&a.data, &b.data) {
            (lightcraft_raw::RawData::U16(a), lightcraft_raw::RawData::U16(b)) => a == b,
            (lightcraft_raw::RawData::F32(a), lightcraft_raw::RawData::F32(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
            }
            _ => false,
        }
}

/// Keep the same evidence as `same_dng_image` for Redo without retaining the raster
/// or depending on the original raw still being available.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DngImage {
    tags: lightcraft_raw::RawInfo,
    black: lightcraft_raw::BlackLevel,
    white: Vec<f32>,
    linearized: bool,
    samples: lightcraft_preview::Hash128,
}

fn image_tags(raw: &lightcraft_raw::RawImage) -> lightcraft_raw::RawInfo {
    lightcraft_raw::RawInfo { metadata: Default::default(), ..raw.info() }
}

impl DngImage {
    pub(crate) fn of(raw: &lightcraft_raw::RawImage) -> Self {
        let mut hash = lightcraft_preview::Hasher128::new();
        match &raw.data {
            lightcraft_raw::RawData::U16(data) => {
                hash.str("u16");
                for v in data.iter() {
                    hash.update(&v.to_le_bytes());
                }
            }
            lightcraft_raw::RawData::F32(data) => {
                hash.str("f32");
                for v in data.iter() {
                    hash.update(&v.to_le_bytes());
                }
            }
        }
        Self { tags: image_tags(raw), black: raw.black.clone(), white: raw.white.clone(), linearized: raw.linearized, samples: hash.finish() }
    }
}

/// Would two decoded DNGs develop the same: the same raw data, levels and sensor/colour tags? The metadata (and the
/// develop settings in it) is not compared.
pub(crate) fn same_dng_image(a: &lightcraft_raw::RawImage, b: &lightcraft_raw::RawImage) -> bool {
    same_raw_samples(a, b) && a.black == b.black && a.white == b.white && a.linearized == b.linearized && image_tags(a) == image_tags(b)
}

/// A DNG path and its size, read once, so that comparing many paths with one costs one stat each and only paths of
/// the same size are compared as files.
struct DngRef {
    path: String,
    len: Option<u64>,
}

impl DngRef {
    fn new(path: &str) -> Self {
        Self { path: path.to_string(), len: std::fs::metadata(path).ok().map(|m| m.len()) }
    }

    /// Do the two name the same DNG: the same text, or the same file on disk (a case-insensitive volume, a folder
    /// reached through a symlink or `..`, a hard link)? Files that can't be read, or differ in size, are not.
    fn same_file_as(&self, other: &DngRef) -> bool {
        self.path == other.path
            || (self.len.is_some()
                && self.len == other.len
                && lightcraft_catalog::safe_file::same_file(Path::new(&self.path), Path::new(&other.path)))
    }
}

/// A catalog photo that is on a DNG.
struct DngHolder {
    id: lightcraft_catalog::PhotoId,
    copy_of: Option<lightcraft_catalog::PhotoId>,
    local: bool,
    deleted: bool,
    dng: DngRef,
}

/// Every catalog photo on a `.dng` file (ASCII case ignored); only such a file can be a DNG this command picked.
fn dng_holders(catalog: &lightcraft_catalog::Catalog) -> Vec<DngHolder> {
    catalog
        .photos()
        .filter_map(|o| match &o.source {
            Source::File { path } if Path::new(path).extension().is_some_and(|e| e.eq_ignore_ascii_case("dng")) => {
                Some(DngHolder { id: o.id, copy_of: o.copy_of, local: o.local, deleted: o.deleted, dng: DngRef::new(path) })
            }
            _ => None,
        })
        .collect()
}

/// The first DNG next to `path` (not `path` itself) that decodes to the same image as `dng` ([`same_dng_image`]) and
/// is not `taken`; when every match is taken, the first of them.
fn find_same_dng(
    file_bytes: Option<&crate::merge::ByteReader>,
    path: &str,
    dng: &lightcraft_raw::RawImage,
    taken: &dyn Fn(&str) -> bool,
) -> Option<(String, crate::media::ProbeInfo)> {
    let mut first_taken = None;
    for cand in existing_dng_names(path) {
        let cand = cand.to_string_lossy().to_string();
        if Path::new(&cand) == Path::new(path) || !std::fs::symlink_metadata(&cand).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let bytes = match file_bytes {
            Some(r) => r(&cand).ok(),
            None => crate::read_file::read_regular(&cand, crate::read_file::MAX_MEDIA_BYTES).ok(),
        };
        let Some(bytes) = bytes else { continue };
        let Ok(other) = lightcraft_raw::decode(&bytes) else { continue };
        if same_dng_image(&other, dng)
            && let Ok(info) = crate::files::probe_bytes(&cand, &bytes)
        {
            if !taken(&cand) {
                return Some((cand, info));
            }
            first_taken.get_or_insert((cand, info));
        }
    }
    first_taken
}

fn raw_input(file_bytes: Option<&crate::merge::ByteReader>, path: &str) -> std::result::Result<(Vec<u8>, ContentHasher), String> {
    let bytes = match file_bytes {
        Some(r) => r(path)?,
        None => crate::read_file::read_regular(path, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?,
    };
    // (a photo's stored hash may be of either hash function)
    let mut input_hash = ContentHasher::both();
    input_hash.update(&bytes);
    Ok((bytes, input_hash))
}

/// The DNG of the raw `bytes` read from `path`, with everything the raw says of itself, checked to hold the same raw data
/// ([`crate::import::dng_of`]). `from`: the raw it says it is made of. `packet`: its develop settings, or empty.
fn encode_verified_dng(bytes: Vec<u8>, path: &str, from: Option<SourceFile>, packet: String) -> std::result::Result<Vec<u8>, String> {
    let raw = lightcraft_raw::decode(&bytes).map_err(|e| format!("{path}: {e}"))?;
    let name = from.as_ref().map(|f| f.name.clone());
    let packet = Some(packet).filter(|p| !p.is_empty());
    crate::import::dng_of(raw, &bytes, name.as_deref(), crate::import::RawTo::Lossless.compression(), packet, from)
        .map_err(|e| format!("{path}: {e}; the raw is kept"))
}

/// Keep the relinks and any Local removals together until the batch's final verification.
struct PlannedConversion {
    id: lightcraft_catalog::PhotoId,
    original: String,
    dng: DngRef,
    reused: bool,
    input_hash: ContentHasher,
    input_stamp: Option<crate::import::RestoreStamp>,
    output_hash: String,
    image: std::sync::Arc<DngImage>,
    output: crate::import::CopyOutput,
    ops: Vec<Op>,
}

fn convert(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "photo.convertToDng";
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<_> = s.targets(p)?.into_iter().filter(|id| seen.insert(*id)).collect();
    let mut prepared = false;
    let mut batch: Vec<PlannedConversion> = Vec::new();
    // the catalog's photos on DNGs, listed (and their sizes read) once, when a DNG is first reused; the catalog does
    // not change until the batch is committed
    let holders = std::cell::OnceCell::new();
    let mut skipped = Vec::new();
    for id in ids {
        let Some(ph) = s.catalog.photo(id).cloned() else { continue };
        let Source::File { path } = &ph.source else {
            skipped.push(json!([id.0, "not a file"]));
            continue;
        };
        if ph.kind != MediaKind::Raw || ph.format.eq_ignore_ascii_case("DNG") || ph.copy_of.is_some() {
            skipped.push(json!([
                id.0,
                if ph.kind != MediaKind::Raw {
                    "not a raw photo"
                } else if ph.copy_of.is_some() {
                    "a virtual copy"
                } else {
                    "already a DNG"
                }
            ]));
            continue;
        }
        if !prepared {
            s.prepare_dng_save()?;
            prepared = true;
        }
        let packet = s.sidecar_packet_of(&ph);
        // A record of any photo in the library, a deleted one too (restoring it must not leave two photos on one
        // file), or a deleted record of only having browsed it in Local (restoring that one would do the same),
        // other than this photo and its virtual copies, that is on the DNG.
        let held_in_library = |dng: &DngRef| {
            holders
                .get_or_init(|| dng_holders(&s.catalog))
                .iter()
                .any(|o| (!o.local || o.deleted) && o.id != id && o.copy_of != Some(id) && o.dng.same_file_as(dng))
        };
        // earlier in this batch (nothing is committed yet)
        let held_in_batch = |dng: &DngRef| batch.iter().any(|b| b.dng.same_file_as(dng));
        let input_stamp = crate::import::restore_stamp(path);
        match write_or_find_dng_for(s, &ph, path, packet, &|dng| {
            let dng = DngRef::new(dng);
            held_in_library(&dng) || held_in_batch(&dng)
        }) {
            Ok(((out, info, file), reused, input_hash, image)) => {
                let mut ops = Vec::new();
                let file_name = Path::new(&out).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                let out_ref = DngRef::new(&out);
                // another photo uses it already
                if reused && held_in_library(&out_ref) {
                    skipped.push(json!([id.0, format!("its DNG {file_name} is already in the library")]));
                    continue;
                }
                if reused && held_in_batch(&out_ref) {
                    skipped.push(json!([id.0, format!("its DNG {file_name} is already taken by another photo in this batch")]));
                    continue;
                }
                // A record of only having browsed the DNG (Local) gives way to the photo that comes to its file, in
                // this batch, so undo brings it back; one that holds something of the person's (a rating, an edit, a
                // place in an album) is kept, and then the DNG is not taken: two records would save to one sidecar.
                if reused {
                    let browsed: std::collections::HashSet<String> = holders
                        .get_or_init(|| dng_holders(&s.catalog))
                        .iter()
                        .filter(|o| o.local && !o.deleted && o.id != id && o.copy_of != Some(id) && o.dng.same_file_as(&out_ref))
                        .map(|o| o.dng.path.clone())
                        .collect();
                    let local = s.catalog.local_records_of(&browsed);
                    if !local.kept.is_empty() {
                        skipped.push(json!([
                            id.0,
                            format!("its DNG {file_name} was rated, edited or put in an album while browsing it in Local: it was not taken")
                        ]));
                        continue;
                    }
                    ops.extend(local.untouched.into_iter().map(|id| Op::RemovePhoto { id }));
                }
                let Some(output_hash) = info.content_hash.clone() else {
                    skipped.push(json!([id.0, format!("its DNG {file_name} could not be verified")]));
                    continue;
                };
                let output = crate::import::CopyOutput::new(file, Some(&output_hash), &out);
                relink_converted_source(&s.catalog, &ph, &out, &file_name, &info, &mut ops);
                // A physical Duplicate deliberately does not claim another import of the original.
                if !input_hash.is(&output_hash) && !ph.content_hash.as_deref().is_some_and(|h| h.contains(":dup")) {
                    ops.push(Op::SetDngOrigin { id, origin: Some(Box::new((input_hash.finish().to_string(), output_hash.clone()))) });
                }
                batch.push(PlannedConversion {
                    id,
                    original: path.clone(),
                    dng: out_ref,
                    reused,
                    input_hash,
                    input_stamp,
                    output_hash,
                    image: std::sync::Arc::new(image),
                    output,
                    ops,
                });
            }
            Err(e) => skipped.push(json!([id.0, e])),
        }
    }
    let mut ops = Vec::new();
    let mut converted = Vec::new();
    let mut verified = std::collections::HashMap::new();
    // A changed stamp can require an expensive read. Finish all such reads
    // before checking the whole batch again with only metadata lookups.
    let stamps: Vec<_> = batch
        .iter()
        .map(|plan| {
            let path = &plan.dng.path;
            crate::import::copy_path_stamp(path).filter(|_| plan.output.is_current(path, Some(&plan.output_hash)))
        })
        .collect();
    for (plan, stamp) in batch.iter_mut().zip(stamps) {
        let Some(output_stamp) = stamp.filter(|stamp| crate::import::copy_path_stamp(&plan.dng.path) == Some(*stamp)) else {
            skipped.push(json!([plan.id.0, format!("{} changed before conversion could be committed", plan.dng.path)]));
            continue;
        };
        for op in &plan.ops {
            if let Op::Relink { id, .. } = op
                && let Some(previous) = s.catalog.photo(*id)
            {
                // A stale RAW hash rules out reusing faces, but Redo still
                // has to check the destination against the verified DNG.
                let input = plan.input_stamp.filter(|_| super::missing::stored_hash(previous).is_none_or(|h| plan.input_hash.is(h)));
                verified.insert(
                    *id,
                    crate::ConversionProof {
                        raw: plan.original.clone(),
                        before: input,
                        after: output_stamp,
                        hash: plan.output_hash.clone(),
                        image: plan.image.clone(),
                    },
                );
            }
        }
        converted.push(json!({"id": plan.id.0, "path": plan.dng.path, "original": plan.original, "reused": plan.reused}));
        ops.append(&mut plan.ops);
    }
    let mut result = json!({});
    if !ops.is_empty() {
        let n = converted.len();
        let before: Vec<_> =
            verified.iter().filter(|(_, proof)| proof.before.is_some()).filter_map(|(id, _)| s.catalog.photo(*id).cloned()).collect();
        s.commit_lossless_conversion(&format!("Convert {n} Photo{} to DNG", if n == 1 { "" } else { "s" }), Op::Batch { ops }, verified)
            .map_err(|e| bad(C, e.to_string()))?;
        let warnings = carry_conversion_caches(s, &before);
        if !warnings.is_empty() {
            result["warnings"] = json!(warnings);
        }
    }
    result["converted"] = Value::Array(converted);
    result["skipped"] = Value::Array(skipped);
    Ok(result)
}

/// The conversion keeps the raw data and gives the photo the DNG's content identity: what was made from the
/// raw under the old one (its Smart Preview, its AI Denoise picture) moves to the new, so the photo keeps editing
/// offline and keeps its denoised picture. A proxy the new identity cannot use (another raw interpretation, an
/// ORF's of unknown decoder) is left alone.
fn carry_conversion_caches(s: &mut Session, before: &[std::sync::Arc<lightcraft_catalog::Photo>]) -> Vec<Value> {
    #[cfg(target_arch = "wasm32")]
    let warnings = Vec::new();
    #[cfg(not(target_arch = "wasm32"))]
    let mut warnings = Vec::new();
    for old in before {
        let Some(new) = s.catalog.photo(old.id).cloned() else { continue };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(dir) = s.media.smart_dir.as_deref() {
            let target = crate::smart::PreviewPath::new(dir, &new);
            match crate::smart::PreviewPath::new(dir, old).carry_to(&target) {
                Ok(true) => s.media.smart_availability.invalidate(&target.candidates()),
                Ok(false) => {}
                Err(e) => warnings.push(json!([
                    old.id.0,
                    format!("DNG converted but Smart Preview could not be copied. Run Build Smart Previews before going offline. {e}")
                ])),
            }
        }
        s.denoise_carry_over(old, &new);
    }
    warnings
}

fn relink_converted_source(
    catalog: &lightcraft_catalog::Catalog,
    photo: &lightcraft_catalog::Photo,
    path: &str,
    file_name: &str,
    info: &crate::media::ProbeInfo,
    ops: &mut Vec<Op>,
) {
    // Independently relinked copies keep their own source.
    let mut relinked = Vec::new();
    for copy in catalog
        .photos()
        .filter(|copy| copy.copy_of == Some(photo.id) && shares_reload_source(copy, photo))
        .map(|copy| copy.as_ref())
        .chain(std::iter::once(photo))
    {
        relinked.push(copy.id);
        ops.push(Op::Relink {
            id: copy.id,
            file_name: file_name.into(),
            source: Source::File { path: path.into() },
            format: Some(info.format.clone()),
            kind: Some(info.kind),
            converted_from: info.converted_from.clone().map(Box::new),
        });
        ops.extend(content_facts_op(copy.id, copy, &info.format, info));
        ops.extend(reload_wb_op(copy, info, &info.meta.camera, false));
        let lens = converted_lens(copy, info);
        if lens.as_ref() != copy.embedded_lens.as_deref() {
            ops.push(Op::SetEmbeddedLens { id: copy.id, lens: lens.map(Box::new) });
        }
    }
    // A lens lookup may obtain different facts from the converted file.
    ops.extend(clear_lens_stamps(catalog, relinked));
}

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        "photo.convertToDng",
        "Convert to DNG",
        ["Photo"],
        None,
        "{ids?} — write each raw photo as a lossless DNG next to it (settings embedded) and relink the photo to it; originals are kept. A DNG next to it that holds the same raw data and sensor/colour tags is reused instead of writing another (`reused`); a reused DNG keeps the settings it was written with, which may be older than the library's, and Local browse records of it that hold nothing of the person's are removed; a photo whose DNG another photo already uses (a deleted one too) is skipped → {converted: [{id, path, original, reused}], skipped, warnings?: [[id, message]]}",
        has_selection,
        convert
    )]
}

/// How Photo ▸ Edit In hands a photo to the editor (`mode` of `photo.editExternal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditMode {
    /// A copy rendered with the photo's edits (any photo): Edit a Copy with LightCraft Adjustments.
    Render,
    /// A copy of the photo's file, without the edits: Edit a Copy.
    Copy,
    /// The photo's own file: Edit Original. Its edits stay on top of what the editor saves.
    Original,
}

impl EditMode {
    fn name(self) -> &'static str {
        match self {
            EditMode::Render => "render",
            EditMode::Copy => "copy",
            EditMode::Original => "original",
        }
    }
}

/// Whether Photo ▸ Edit In can hand over photo `ph`'s own file (Edit Original, Edit a Copy): an
/// image file a pixel editor opens and saves as it is (TIFF, PSD, JPEG, PNG…), not a raw (developed
/// from its sensor data), a video or a generated demo photo.
pub fn can_edit_original(ph: &lightcraft_catalog::Photo) -> bool {
    ph.kind == MediaKind::Image && matches!(ph.source, Source::File { .. })
}

/// Edit in an external editor, the engine half. `mode` render (default): render the photo with its
/// edits as a 16-bit TIFF (or PSD, or 8-bit) next to the original (`<name>-Edit.tif`, never
/// overwriting), add it to the library and stack it on top of the original; copy: the same with a
/// plain copy of the file; original: the photo's own file, nothing made. The host opens the files in
/// the editor and keeps `track`, for `photo.checkExternalEdits` to bring back what the editor saves.
fn edit_external(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "photo.editExternal";
    let mut ids = s.targets(p)?;
    ids.dedup();
    if ids.is_empty() {
        return Err(bad(C, "no active photo"));
    }
    if ids.len() > MAX_EDIT_COPIES {
        return Err(bad(C, format!("{} photos selected: edit at most {MAX_EDIT_COPIES} at a time", ids.len())));
    }
    let mode = match super::str_param(p, "mode").unwrap_or("render") {
        "render" => EditMode::Render,
        "copy" => EditMode::Copy,
        "original" => EditMode::Original,
        m => return Err(bad(C, format!("mode {m:?}: use render, copy or original"))),
    };
    if mode != EditMode::Render
        && let Some(ph) = ids.iter().filter_map(|id| s.catalog.photo(*id)).find(|ph| !can_edit_original(ph))
    {
        return Err(bad(
            C,
            format!(
                "{}: only an image file (TIFF, PSD, JPEG, PNG…) can be edited as it is, not a raw, a video or a generated photo: use mode render",
                ph.file_name
            ),
        ));
    }
    let space = match super::str_param(p, "colorSpace").unwrap_or("adobeRgb") {
        "srgb" => lightcraft_pipeline::OutputSpace::Srgb,
        "displayP3" => lightcraft_pipeline::OutputSpace::DisplayP3,
        "prophoto" | "proPhoto" => lightcraft_pipeline::OutputSpace::ProPhoto,
        _ => lightcraft_pipeline::OutputSpace::AdobeRgb,
    };
    let format = match super::str_param(p, "format").unwrap_or("tiff") {
        "tiff" | "tif" => crate::export::ExportFormat::Tiff,
        "psd" => crate::export::ExportFormat::Psd,
        f => return Err(bad(C, format!("format {f:?}: use tiff or psd"))),
    };
    let bit_depth = match p.get("bitDepth").and_then(Value::as_u64).unwrap_or(16) {
        8 => 8,
        16 => 16,
        d => return Err(bad(C, format!("bitDepth {d}: use 8 or 16"))),
    };
    let opts = crate::export::ExportOptions {
        format,
        bit_depth: Some(bit_depth),
        color_space: space,
        naming: "{name}-Edit".into(),
        conflict: crate::export::Conflict::Unique,
        ..Default::default()
    };
    let mut copies = Vec::new();
    for id in ids {
        copies.push(match mode {
            EditMode::Render => edit_copy(s, p, id, &opts, C)?,
            EditMode::Copy => {
                let (new, path) = copy_file_photo(s, C, id, "-Edit", false, "Edit a Copy")?;
                let _ = s.execute("stack.group", &json!({"ids": [new.0, id.0], "top": new.0, "collapsed": false}));
                json!({"path": path, "id": new.0, "original": id.0})
            }
            EditMode::Original => {
                let ph = s.catalog.photo(id).ok_or_else(|| bad(C, format!("no photo {}", id.0)))?;
                let Source::File { path } = &ph.source else { return Err(bad(C, "a generated demo photo has no file")) };
                json!({"path": path, "id": id.0, "original": id.0})
            }
        });
    }
    if mode != EditMode::Original {
        let new: Vec<PhotoId> = copies.iter().filter_map(|c| c["id"].as_u64()).map(PhotoId).collect();
        s.selection = crate::Selection { active: new.first().copied(), ids: new };
    }
    let now = now_ms();
    let track: Vec<TrackedEdit> = copies.iter().filter_map(|c| c["path"].as_str()).map(|path| TrackedEdit::new(path, now)).collect();
    let first = copies.first().cloned().unwrap_or(Value::Null);
    Ok(json!({"path": first["path"], "id": first["id"], "original": first["original"], "mode": mode.name(), "copies": copies, "track": track}))
}

/// Most photos one Edit In renders (each becomes a full-size file on disk and a library photo).
const MAX_EDIT_COPIES: usize = 50;

/// One photo's edit copy for [`edit_external`]: rendered with `opts` next to its original (a demo
/// photo into `dir`), added to the library and stacked on top of the original, expanded.
fn edit_copy(s: &mut Session, p: &Value, id: PhotoId, opts: &crate::export::ExportOptions, cmd: &'static str) -> Result<Value> {
    let ph = s.catalog.photo(id).cloned().ok_or_else(|| bad(cmd, format!("no photo {}", id.0)))?;
    let dir = match &ph.source {
        Source::File { path } => Path::new(path).parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default(),
        Source::Demo { .. } => match super::str_param(p, "dir") {
            Some(d) => d.to_string(),
            None => return Err(bad(cmd, "a generated demo photo has no folder: give `dir`")),
        },
    };
    let mut written = Vec::new();
    let mut write = |path: &str, bytes: &[u8]| -> std::result::Result<(), String> {
        // durable: the TIFF becomes a library photo the external editor then changes
        crate::export::write_file_durable(path, bytes)?;
        written.push(path.to_string());
        Ok(())
    };
    let to = crate::export::Destination { dir: dir.clone(), exact: None };
    crate::export::export_batch(s, &[id], opts, &to, &mut write, crate::export::Disk::native()).map_err(|e| bad(cmd, e))?;
    let ext = format!(".{}", opts.format.extension());
    let out = written.into_iter().find(|w| w.ends_with(&ext)).ok_or_else(|| bad(cmd, "nothing was written"))?;
    let r = s.execute("library.import", &json!({"paths": [out]}))?;
    let Some(new) = r["imported"].get(0).and_then(Value::as_u64) else {
        // the render is the same bytes as a copy the library already has (the last one was never changed): that copy
        // is the one to open, and the file just written is an orphan nobody would ever see (#3617), unless import
        // restored a trashed copy by relinking it to this very file
        let existing = r["restored"]
            .get(0)
            .and_then(Value::as_u64)
            .or_else(|| r["duplicates"].get(0).and_then(|d| d["existing"].as_u64()))
            .and_then(|i| s.catalog.photo(lightcraft_catalog::PhotoId(i)))
            .filter(|p| !p.deleted)
            .and_then(|p| match &p.source {
                // only a copy this command could have made (next to the original, named `<name>-Edit…`: same bytes
                // alone don't make another photo this one's copy) and whose file is still there
                Source::File { path } if is_edit_copy_name(&ph.file_name, &dir, path) && Path::new(path).is_file() => Some((p.id.0, path.clone())),
                _ => None,
            });
        if existing.as_ref().is_none_or(|(_, path)| *path != out) {
            let _ = std::fs::remove_file(&out);
        }
        return match existing {
            Some((copy, path)) => {
                // as for a new copy, it ends on top of the original's stack and the stack is open, so both show: a restored
                // copy left its stack when it was deleted, and one still in it may be under the original or collapsed
                let shown = s
                    .catalog
                    .stack_of(lightcraft_catalog::PhotoId(copy))
                    .is_some_and(|st| st.photos.contains(&id) && st.top().0 == copy && !st.collapsed);
                if !shown {
                    stack_on_top(s, copy, id.0);
                }
                Ok(json!({"path": path, "id": copy, "original": id.0}))
            }
            None => Err(bad(cmd, "the edit copy could not be added")),
        };
    };
    stack_on_top(s, new, id.0);
    Ok(json!({"path": out, "id": new, "original": id.0}))
}

/// A file handed to an external editor (Photo ▸ Edit In), watched for what the editor saves
/// ([`check_external`]). The host keeps the list (the app, in its settings file, so the watch
/// outlives a restart); `photo.editExternal` gives the entries and `photo.checkExternalEdits`
/// returns the list brought up to date.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackedEdit {
    pub path: String,
    /// A file the editor saves beside it under its name after this (ms since the Unix epoch) is its
    /// Save As: when it was handed over, then each time it was checked. `None`: now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
    /// When it was handed over, or last seen changed: watched for [`TRACK_FOR_MS`] after. `None`: now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub touched: Option<u64>,
    /// Its size and modification time (ms) when last read: only a change is read again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<u64>,
}

impl TrackedEdit {
    /// `path`, handed over at `now` (ms), as it is on disk now.
    fn new(path: &str, now: u64) -> TrackedEdit {
        let (size, modified) = stamp(path).unzip();
        TrackedEdit { path: path.to_string(), since: Some(now), touched: Some(now), size, modified }
    }

    /// The host's watch list `list` with `new` (the `track` of `photo.editExternal`) on its end: a file
    /// already watched is replaced, and at most [`MAX_TRACKED`] stay (the oldest are dropped first).
    pub fn merge(list: &mut Vec<TrackedEdit>, new: Vec<TrackedEdit>) {
        list.retain(|t| !new.iter().any(|n| n.path == t.path));
        list.extend(new);
        let extra = list.len().saturating_sub(MAX_TRACKED);
        list.drain(..extra);
    }
}

/// How long a file handed to an external editor is watched after it was handed over or last
/// seen changed: two weeks.
const TRACK_FOR_MS: u64 = 14 * 24 * 3600 * 1000;
/// Most files watched at once ([`TrackedEdit`]): the oldest are dropped first.
pub const MAX_TRACKED: usize = 200;
/// Slack when comparing a file's time with the clock (FAT keeps times to 2 s).
const CLOCK_SLACK_MS: u64 = 2000;
/// What an editor's Save As writes that the library takes in: rendered image formats.
const SAVE_AS_EXTENSIONS: &[&str] = &["tif", "tiff", "psd", "png", "jpg", "jpeg", "webp", "jxl", "heic", "heif", "gif", "bmp"];

/// Wall-clock milliseconds since the Unix epoch.
fn now_ms() -> u64 {
    web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A file's time in ms since the Unix epoch (0 before it).
fn millis(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// (size, modified ms) of the file at `path`, `None` when there is no such file.
fn stamp(path: &str) -> Option<(u64, u64)> {
    let m = std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file)?;
    Some((m.len(), m.modified().map_or(0, millis)))
}

/// Whether a library photo shows the file at `path` (one in Recently Deleted included: importing
/// it would bring that photo back).
fn in_library(s: &Session, path: &str) -> bool {
    s.catalog.photos().any(|p| matches!(&p.source, Source::File { path: q } if q == path))
}

/// A folder's files, listed once per check: (name, path, modified ms).
type Listing = Vec<(std::ffi::OsString, String, u64)>;

/// What the editor saved beside `path` under its name with another extension at or after `since`
/// (Save As: `pier-Edit.psd` beside `pier-Edit.tif`), and the library doesn't have.
fn saved_as(s: &Session, path: &str, since: u64, listings: &mut std::collections::HashMap<std::path::PathBuf, Listing>) -> Vec<String> {
    let p = Path::new(path);
    let (Some(dir), Some(stem), Some(name)) = (p.parent(), p.file_stem(), p.file_name()) else { return Vec::new() };
    let listing = listings.entry(dir.to_path_buf()).or_insert_with(|| {
        let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
        entries
            .flatten()
            .filter_map(|e| {
                let m = e.metadata().ok().filter(std::fs::Metadata::is_file)?;
                Some((e.file_name(), e.path().to_string_lossy().to_string(), m.modified().map_or(0, millis)))
            })
            .collect()
    });
    let mut found: Vec<String> = listing
        .iter()
        .filter(|(n, q, modified)| {
            let q = Path::new(q);
            n.as_os_str() != name
                && q.file_stem() == Some(stem)
                && q.extension().is_some_and(|e| SAVE_AS_EXTENSIONS.contains(&e.to_string_lossy().to_lowercase().as_str()))
                && modified.saturating_add(CLOCK_SLACK_MS) >= since
        })
        .map(|(_, q, _)| q.clone())
        .filter(|q| !in_library(s, q))
        .collect();
    found.sort();
    found
}

/// What the external editor saved (Photo ▸ Edit In), for the files handed to it: a changed file
/// is read again (`photo.reload`; only those whose size or time changed are read), and a file
/// saved beside one under its name with another extension (Save As) is imported and stacked on
/// top of its photo. Files that are gone, or not watched any more, drop off the list; files that
/// aren't photos of this library are left as they are (another library may have them).
fn check_external(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "photo.checkExternalEdits";
    let files: Vec<TrackedEdit> = match p.get("files") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| bad(C, format!("files: {e}")))?,
    };
    let now = now_ms();
    let selection = s.selection.clone();
    let mut listings = std::collections::HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<TrackedEdit> = Vec::new();
    // (index in `out`, its photos, the stamp read now) for the files that changed
    let mut changed: Vec<(usize, Vec<PhotoId>, (u64, u64))> = Vec::new();
    let mut added = Vec::new();
    let files = files.get(files.len().saturating_sub(MAX_TRACKED)..).unwrap_or_default().to_vec();
    // the library photos showing each file (one pass over the library)
    let wanted: std::collections::HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
    let mut by_path: std::collections::HashMap<String, Vec<PhotoId>> = std::collections::HashMap::new();
    for ph in s.catalog.photos().filter(|p| p.copy_of.is_none() && !p.deleted) {
        if let Source::File { path } = &ph.source
            && wanted.contains(path.as_str())
        {
            by_path.entry(path.clone()).or_default().push(ph.id);
        }
    }
    for f in files {
        let touched = f.touched.unwrap_or(now);
        if f.path.is_empty() || now.saturating_sub(touched) > TRACK_FOR_MS || !seen.insert(f.path.clone()) {
            continue;
        }
        let Some(now_stamp) = stamp(&f.path) else { continue };
        let photos = by_path.remove(&f.path).unwrap_or_default();
        let Some(&base) = photos.first() else {
            out.push(TrackedEdit { since: Some(f.since.unwrap_or(now)), touched: Some(touched), ..f });
            continue;
        };
        let (path, since) = (f.path.clone(), f.since.unwrap_or(now));
        if (f.size, f.modified) != (Some(now_stamp.0), Some(now_stamp.1)) {
            changed.push((out.len(), photos, now_stamp));
        }
        out.push(TrackedEdit { since: Some(now), touched: Some(touched), ..f });
        // the editor's Save As: on top of the photo's stack
        for path in saved_as(s, &path, since, &mut listings) {
            let imported = match s.execute("library.import", &json!({"paths": [path]})) {
                Ok(r) => r["imported"].get(0).and_then(Value::as_u64),
                Err(e) => {
                    log::warn!("{path}: {e}");
                    None
                }
            };
            let Some(new) = imported else { continue };
            let _ = s.execute("stack.group", &json!({"ids": [new, base.0], "top": new, "collapsed": false}));
            added.push(json!({"path": path, "id": new, "original": base.0}));
            seen.insert(path.clone());
            out.push(TrackedEdit::new(&path, now));
        }
    }
    let ids: Vec<PhotoId> = changed.iter().flat_map(|(_, photos, _)| photos.iter().copied()).collect();
    let (reloaded, failed) = if ids.is_empty() { (Vec::new(), Vec::new()) } else { reload_ids(s, &ids)? };
    for (i, photos, (size, modified)) in changed {
        // a file that couldn't be read (still being written) is read again next time
        let Some(t) = out.get_mut(i).filter(|_| !photos.iter().all(|id| failed.iter().any(|f| f.id == *id))) else { continue };
        (t.size, t.modified, t.touched) = (Some(size), Some(modified), Some(now));
    }
    s.selection = selection;
    let start = out.len().saturating_sub(MAX_TRACKED);
    Ok(json!({
        "reloaded": reloaded.iter().map(|i| i.0).collect::<Vec<_>>(),
        "failed": failed,
        "added": added,
        "files": out.get(start..).unwrap_or_default(),
    }))
}

/// Whether `copy` is where and as `edit_copy` names the copy of the photo called `original_name` in `dir`: in `dir`, with a
/// file name that starts with the original's name and `-Edit` (a `-2` for a taken name follows it).
fn is_edit_copy_name(original_name: &str, dir: &str, copy: &str) -> bool {
    let same = |a: &str, b: &str| a.replace('\\', "/").trim_end_matches('/') == b.replace('\\', "/").trim_end_matches('/');
    let copy = Path::new(copy);
    let stem = Path::new(original_name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let copy_stem = copy.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    !stem.is_empty() && copy.parent().is_some_and(|p| same(&p.to_string_lossy(), dir)) && copy_stem.starts_with(&format!("{stem}-Edit"))
}

/// Stack an edit copy on top of its original, expanded so both show.
fn stack_on_top(s: &mut Session, copy: u64, original: u64) {
    if let Err(e) = s.execute("stack.group", &json!({"ids": [copy, original], "top": copy, "collapsed": false})) {
        log::warn!("the edit copy was added but not stacked with its original: {e}");
    }
}

/// The op that brings a photo up to date with what its file is now (`info`, a fresh probe), or
/// `None` when nothing changed. Covers a raw that became decodable (or stopped being: a different
/// file relinked), i.e. a change of [`lightcraft_catalog::Photo::preview_only`], and a
/// preview-only photo this version hasn't checked yet: its stamp is refreshed so it isn't probed
/// again (see [`lightcraft_catalog::Photo::preview_checked`]).
pub(crate) fn content_op(id: lightcraft_catalog::PhotoId, ph: &lightcraft_catalog::Photo, info: &crate::media::ProbeInfo) -> Option<Op> {
    // A partial probe must not erase the catalog's classification when it has no format.
    let known_type = !info.format.is_empty();
    let format = if known_type { &info.format } else { &ph.format };
    let classification = (known_type && (ph.kind != info.kind || ph.format != info.format)).then(|| Op::Relink {
        id,
        file_name: ph.file_name.clone(),
        source: ph.source.clone(),
        format: Some(info.format.clone()),
        kind: Some(info.kind),
        converted_from: info.converted_from.clone().map(Box::new),
    });
    match (classification, content_facts_op(id, ph, format, info)) {
        (Some(classification), Some(content)) => Some(Op::Batch { ops: vec![classification, content] }),
        (Some(op), None) | (None, Some(op)) => Some(op),
        (None, None) => None,
    }
}

/// The size a fresh probe gives `ph`: a raw its camera crops, imported whole ([`crate::media::CameraCrop`]), is probed at
/// the camera's frame and keeps the whole area it was catalogued with (its import crop is the frame).
fn size_as_catalogued(ph: &lightcraft_catalog::Photo, info: &crate::media::ProbeInfo) -> (u32, u32) {
    info.camera_crop.as_ref().filter(|c| c.whole == (ph.width, ph.height)).map_or((info.width, info.height), |c| c.whole)
}

/// Content facts after a caller's classification change, stamped for its effective format.
pub(crate) fn content_facts_op(
    id: lightcraft_catalog::PhotoId,
    ph: &lightcraft_catalog::Photo,
    format: &str,
    info: &crate::media::ProbeInfo,
) -> Option<Op> {
    let preview_checked = lightcraft_catalog::preview_stamp_for(format, &info.preview_only);
    let (width, height) = size_as_catalogued(ph, info);
    let same = info.content_hash == ph.content_hash
        && info.file_size == ph.file_size
        && (width, height) == (ph.width, ph.height)
        && info.preview_only == ph.preview_only
        && preview_checked == ph.preview_checked;
    (!same).then(|| Op::SetContent {
        id,
        width,
        height,
        file_size: info.file_size,
        content_hash: info.content_hash.clone(),
        preview_only: info.preview_only.clone(),
        preview_checked,
    })
}

/// A raw catalogued as shown from its embedded preview (by a LightCraft that couldn't decode it yet)
/// whose sensor data has just been developed: it and its virtual copies catch up with the file —
/// its size, no more "Preview only" ([`content_op`]); one still as imported gets the raw defaults
/// (as-shot white balance, sharpening, the file's lens correction) — and the thumbnails and views
/// rendered from the embedded JPEG are dropped. Not an undo step: the user did nothing.
pub(crate) fn heal_preview_only(s: &mut Session, id: lightcraft_catalog::PhotoId) {
    let Some(master) = s.catalog.photo(id).map(|p| p.copy_of.unwrap_or(id)) else { return };
    let Some(Source::File { path }) = s.catalog.photo(master).map(|p| p.source.clone()) else { return };
    if s.media.file_probe.is_none() {
        return;
    }
    let Some(Ok(info)) = crate::import::probe_paths(s, std::slice::from_ref(&path)).pop() else { return };
    if info.preview_only.is_some() {
        return;
    }
    let photos: Vec<std::sync::Arc<lightcraft_catalog::Photo>> =
        s.catalog.photos().filter(|p| (p.id == master || p.copy_of == Some(master)) && p.preview_only.is_some()).cloned().collect();
    let mut ops = Vec::new();
    for p in &photos {
        ops.extend(content_op(p.id, p, &info));
        if p.develop_is(p.import_defaults()) {
            let mut fresh = (**p).clone();
            (fresh.preview_only, fresh.as_shot_wb, fresh.embedded_lens) = (None, info.as_shot_wb, info.embedded_lens.map(Box::new));
            crate::import::apply_import_defaults(s, &mut fresh);
            crate::import::apply_default_crop(&mut fresh, info.default_crop);
            // ponytail: the catalog keeps no as-shot white balance / lens facts for a healed raw (no op sets them
            // without a catalog format bump), so Reset goes back to the rendered-file defaults; the UI reads the
            // decoder's lens facts instead (`Session::embedded_lens`)
            if fresh.develop != p.develop {
                ops.push(Op::SetDevelop { id: p.id, settings: fresh.develop, label: "Raw Defaults".into(), edited: p.edited.clone() });
            }
        }
    }
    if ops.is_empty() {
        return;
    }
    if let Err(e) = s.apply_quiet(Op::Batch { ops }) {
        log::warn!("can't mark {path} as decodable: {e}");
        return;
    }
    for p in &photos {
        s.forget_renders(p);
    }
}

/// The reverse of [`heal_preview_only`]: a raw catalogued as developed from its sensor data whose file just
/// gave only its embedded JPEG (damaged raw data, such as a copy cut short, or a catalog written by a build or
/// a device that never decoded it). It and its virtual copies get "Preview only" with the decoder's reason and
/// the file's size ([`content_op`]), so every view says the photo is the camera's JPEG, not the raw. Their
/// edits stay. Not an undo step: the user did nothing.
pub(crate) fn flag_preview_only(s: &mut Session, id: lightcraft_catalog::PhotoId) {
    let Some(master) = s.catalog.photo(id).map(|p| p.copy_of.unwrap_or(id)) else { return };
    let Some(Source::File { path }) = s.catalog.photo(master).map(|p| p.source.clone()) else { return };
    if s.media.file_probe.is_none() {
        return;
    }
    let Some(Ok(info)) = crate::import::probe_paths(s, std::slice::from_ref(&path)).pop() else { return };
    if info.preview_only.is_none() {
        return;
    }
    let ops: Vec<Op> = s
        .catalog
        .photos()
        .filter(|p| (p.id == master || p.copy_of == Some(master)) && p.develops_raw())
        .filter_map(|p| content_op(p.id, p, &info))
        .collect();
    if ops.is_empty() {
        return;
    }
    if let Err(e) = s.apply_quiet(Op::Batch { ops }) {
        log::warn!("can't mark {path} as preview only: {e}");
    }
}

/// Ops that fill a photo's empty camera fields (camera, lens, exposure, GPS, capture time) from a fresh probe.
pub(crate) fn fill_missing_meta(id: lightcraft_catalog::PhotoId, ph: &lightcraft_catalog::Photo, info: &crate::media::ProbeInfo) -> Vec<Op> {
    let (mut m, src) = (ph.meta.clone(), &info.meta);
    let before = m.clone();
    if m.camera.is_empty() {
        m.camera = src.camera.clone();
    }
    if m.lens.is_empty() {
        m.lens = src.lens.clone();
    }
    let shutter_empty = m.shutter.is_empty();
    if shutter_empty {
        m.shutter = src.shutter.clone();
    } else {
        repair_legacy_shutter(&mut m, src);
    }
    let from = src.details();
    m.edit_details(|d| {
        if d.make.is_empty() {
            d.make = from.make.clone();
        }
        if d.lens_make.is_empty() {
            d.lens_make = from.lens_make.clone();
        }
        if shutter_empty {
            d.exposure_time = from.exposure_time;
        }
        d.flash = d.flash.or(from.flash);
        d.exposure_bias = d.exposure_bias.or(from.exposure_bias);
        if d.serial_number.is_empty() {
            d.serial_number = from.serial_number.clone();
        }
    });
    m.focal_mm = m.focal_mm.or(src.focal_mm);
    m.aperture = m.aperture.or(src.aperture);
    m.iso = m.iso.or(src.iso);
    m.gps = m.gps.or(src.gps);
    // the camera's focus point: photos imported before it was read get it here
    if m.focus.is_none() {
        m.focus = src.focus.clone();
    }
    let mut ops = Vec::new();
    if m != before {
        ops.push(Op::SetMeta { id, meta: Box::new(m) });
    }
    if ph.captured.is_none() && info.captured.is_some() {
        ops.push(Op::SetCaptured { id, captured: info.captured.clone() });
    }
    ops
}

/// A change to a metadata field the decode of the file may read (what the cached decode of a photo was made with).
pub(crate) fn decoded_metadata_changed(old: &lightcraft_catalog::Meta, new: &lightcraft_catalog::Meta) -> bool {
    let (was, now) = (old.details(), new.details());
    old.camera != new.camera
        || was.make != now.make
        || old.lens != new.lens
        || was.lens_make != now.lens_make
        || old.shutter != new.shutter
        || was.exposure_time != now.exposure_time
        || old.focal_mm != new.focal_mm
}

/// A change to any metadata field a pending file probe could write back.
pub(crate) fn render_metadata_changed(old: &lightcraft_catalog::Meta, new: &lightcraft_catalog::Meta) -> bool {
    let (was, now) = (old.details(), new.details());
    old.camera != new.camera
        || was.make != now.make
        || old.lens != new.lens
        || was.lens_make != now.lens_make
        || old.shutter != new.shutter
        || was.exposure_time != now.exposure_time
        || old.focal_mm != new.focal_mm
        || old.aperture != new.aperture
        || old.iso != new.iso
        || was.flash != now.flash
        || was.exposure_bias != now.exposure_bias
        || was.serial_number != now.serial_number
        || old.focus != new.focus
}

/// Repair only the shutter data an old import wrote, keeping independently edited metadata.
fn repair_legacy_shutter(m: &mut lightcraft_catalog::Meta, src: &lightcraft_catalog::Meta) -> bool {
    if m.details().exposure_time.is_none()
        && let Some(t) = src.details().exposure_time
        && (m.shutter.trim() == src.shutter || legacy_shutter_text(t).is_some_and(|old| m.shutter.trim() == old))
    {
        m.shutter = src.shutter.clone();
        m.edit_details(|d| d.exposure_time = Some(t));
        true
    } else {
        false
    }
}

/// The shutter text an import wrote before the exact exposure time was kept (#1619): whole seconds at
/// one second and over, otherwise `1/n` with `n` rounded. Only for recognising such a text again.
fn legacy_shutter_text(t: f64) -> Option<String> {
    (t.is_finite() && t > 0.0).then(|| if t >= 1.0 { format!("{t:.0}") } else { format!("1/{:.0}", 1.0 / t) })
}

/// Ops that give a photo the lens data its file carries now (`lens`: a fresh probe's, or what a decode found), or
/// none when it already has them. A catalog from before the lens data was read at import has none, so such a
/// photo's correction stayed off. When the photo gains lens data and its develop settings are still
/// what import gave it, the lens correction is turned on as import would; an edited photo keeps
/// its settings. A vignette alone that a probe doesn't see is kept: it was measured from the pixels when the photo
/// was decoded (a CR3's, `camera_preview::jpeg_vignetting`), and a probe reads headers only. So is a lens database
/// profile a device without the database (or with an older one) doesn't find, or finds an older version of: synced
/// devices would otherwise take it away from each other.
pub(crate) fn lens_ops(id: lightcraft_catalog::PhotoId, ph: &lightcraft_catalog::Photo, lens: Option<lightcraft_develop::EmbeddedLens>) -> Vec<Op> {
    use lightcraft_develop::LensOrigin;
    let kept = |have: &lightcraft_develop::EmbeddedLens| match &lens {
        None => have.measured() || matches!(have.origin, LensOrigin::Database { .. }),
        Some(new) => {
            matches!(new.origin, LensOrigin::Database { .. }) && matches!(have.origin, LensOrigin::Database { .. }) && !have.superseded_by(new)
        }
    };
    // a profile the user chose stays whatever the file says (issue #1049)
    let chosen = |have: &lightcraft_develop::EmbeddedLens| have.source == lightcraft_develop::LensSource::Chosen;
    if lens.as_ref() == ph.embedded_lens.as_deref() || ph.embedded_lens.as_deref().is_some_and(|have| chosen(have) || kept(have)) {
        return Vec::new();
    }
    let mut ops = vec![Op::SetEmbeddedLens { id, lens: lens.map(Box::new) }];
    // (a photo with a default-preset look keeps it: that look is its import state)
    if ph.embedded_lens.is_none() && lens.is_some() && ph.import_look.is_none() && !ph.is_edited() && !ph.develop.optics.lens_profile {
        let mut d = (*ph.develop).clone();
        d.optics.lens_profile = true;
        ops.push(Op::SetDevelop { id, settings: std::sync::Arc::new(d), label: "Lens Corrections".into(), edited: ph.edited.clone() });
    }
    ops
}

/// Evaluate white balance using the source classification the same batch will apply.
pub(crate) fn reload_wb_op(ph: &lightcraft_catalog::Photo, info: &crate::media::ProbeInfo, camera: &str, same_path: bool) -> Option<Op> {
    let (kind, format) = if info.format.is_empty() { (ph.kind, ph.camera_format()) } else { (info.kind, info.camera_format()) };
    let (wb, mode) = if kind == lightcraft_catalog::MediaKind::Raw && info.preview_only.is_none() {
        let same_source = match (super::missing::stored_hash(ph), info.content_hash.as_deref()) {
            (Some(old), Some(new)) => old == new,
            _ => same_path && (info.file_size == 0 || ph.file_size == 0 || ph.file_size == info.file_size),
        };
        let inferred = lightcraft_catalog::relative_wb_camera(format, camera);
        let relative = if !info.meta.camera.is_empty() {
            lightcraft_catalog::relative_wb_camera(format, &info.meta.camera)
        } else if same_source && format.eq_ignore_ascii_case(ph.camera_format()) {
            ph.source_relative_wb.unwrap_or(inferred)
        } else {
            inferred
        };
        let previous = ph.as_shot_wb.filter(|_| same_source && ph.relative_wb() == relative);
        let measured = info.as_shot_wb.filter(|(t, tint)| !relative && t.is_finite() && tint.is_finite());
        (measured.or(previous), (relative != inferred).then_some(relative))
    } else if info.format.is_empty() {
        return None;
    } else {
        (None, None)
    };
    if mode != ph.source_relative_wb {
        Some(Op::SetSourceWb { id: ph.id, wb, relative: mode })
    } else {
        (wb != ph.as_shot_wb).then_some(Op::SetAsShotWb { id: ph.id, wb })
    }
}

/// The ops that bring photo `id` and its same-file family up to date with what their file is now
/// (`info`, a fresh probe), appended to `ops`; the photos they change are appended to `changed`.
/// Reload and the preview-only recheck (`library.recheckPreviewOnly`) share it.
pub(crate) fn reload_ops(
    cat: &lightcraft_catalog::Catalog,
    id: lightcraft_catalog::PhotoId,
    info: &crate::media::ProbeInfo,
    ops: &mut Vec<Op>,
    changed: &mut Vec<lightcraft_catalog::PhotoId>,
    targets: impl IntoIterator<Item = lightcraft_catalog::PhotoId>,
    metadata_target: impl Fn(lightcraft_catalog::PhotoId) -> bool,
) {
    let Some(ph) = cat.photo(id) else { return };
    let mut lookup_changed = false;
    let mut clear_misses = Vec::new();
    // Only current same-file family members share a probe.
    for c in targets.into_iter().filter_map(|id| cat.photo(id)).filter(|c| shares_reload_source(c, ph)) {
        let metadata = if metadata_target(c.id) {
            fill_missing_meta(c.id, c, info)
        } else {
            // Repair recognizable legacy shutter values without filling a copy's independent metadata.
            let mut meta = c.meta.clone();
            repair_legacy_shutter(&mut meta, &info.meta).then(|| Op::SetMeta { id: c.id, meta: Box::new(meta) }).into_iter().collect()
        };
        let camera = metadata
            .iter()
            .rev()
            .find_map(|op| match op {
                Op::SetMeta { meta, .. } => Some(meta.camera.as_str()),
                _ => None,
            })
            .unwrap_or(&c.meta.camera);
        let wb = reload_wb_op(c, info, camera, true);
        let lens = lens_ops(c.id, c, info.embedded_lens);
        lookup_changed |= file_changed(c, info) || !lens.is_empty() || lookup_meta_changed(c, &metadata);
        clear_misses.extend(clear_lens_miss(c));
        let before = ops.len();
        ops.extend(content_op(c.id, c, info).into_iter().chain(metadata).chain(lens).chain(wb));
        if ops.len() != before {
            changed.push(c.id);
        }
    }
    // A changed lookup input makes every remembered miss for this read's file stale.
    // Clearing the stamp alone does not count as reloading a photo.
    if lookup_changed {
        ops.extend(clear_misses);
    }
}

/// Photo `id` and the photos of its virtual-copy family (its original when it is a copy, and that original's copies)
/// that refer to the same file as `id` does now. A copy relinked to a file of its own, or an original whose copy
/// was, is not in it: that is another file.
pub(crate) fn file_family(cat: &lightcraft_catalog::Catalog, id: lightcraft_catalog::PhotoId) -> Vec<lightcraft_catalog::PhotoId> {
    let Some(ph) = cat.photo(id) else { return Vec::new() };
    let root = ph.copy_of.unwrap_or(id);
    std::iter::once(id)
        .chain(
            std::iter::once(root)
                .chain(cat.photos().filter(|c| c.copy_of == Some(root)).map(|c| c.id))
                .filter(|m| *m != id && cat.photo(*m).is_some_and(|m| m.source == ph.source)),
        )
        .collect()
}

/// Whether `metadata`'s ops give `ph` another camera, lens or focal length: what a lens lookup reads of its metadata.
pub(crate) fn lookup_meta_changed(ph: &lightcraft_catalog::Photo, metadata: &[Op]) -> bool {
    metadata
        .iter()
        .any(|op| matches!(op, Op::SetMeta { meta, .. } if meta.camera != ph.meta.camera || meta.lens != ph.meta.lens || meta.focal_mm != ph.meta.focal_mm))
}

/// Whether a fresh probe of a photo's file (`info`) shows another file than the catalog has for `ph`, in what a
/// lens lookup reads: its content, size, dimensions, or whether its raw data decodes. Unlike [`content_op`] it
/// leaves out [`lightcraft_catalog::Photo::preview_checked`] and the wording of a preview-only reason: those follow
/// the app version that read the file (an update rechecks ORFs and undecodable raws), not the file.
pub(crate) fn file_changed(ph: &lightcraft_catalog::Photo, info: &crate::media::ProbeInfo) -> bool {
    info.content_hash != ph.content_hash
        || info.file_size != ph.file_size
        || size_as_catalogued(ph, info) != (ph.width, ph.height)
        || info.preview_only.is_some() != ph.preview_only.is_some()
}

/// The ops that drop the remembered lens miss ([`lightcraft_catalog::Photo::lens_checked`]) of each photo of `ids`
/// and of the photos that refer to the same file ([`file_family`]), for a step that points them at a file not
/// confirmed to have the same content. Each photo once; pending database replacements stay queued.
pub(crate) fn clear_lens_stamps(cat: &lightcraft_catalog::Catalog, ids: impl IntoIterator<Item = lightcraft_catalog::PhotoId>) -> Vec<Op> {
    let mut seen = std::collections::HashSet::new();
    ids.into_iter().flat_map(|id| file_family(cat, id)).filter(|m| seen.insert(*m)).filter_map(|id| clear_lens_miss(cat.photo(id)?)).collect()
}

fn clear_lens_miss(p: &lightcraft_catalog::Photo) -> Option<Op> {
    let checked = super::lens_refresh::without_lens_miss(&p.lens_checked)?;
    Some(Op::SetLensChecked { id: p.id, checked })
}

/// Copies share probe results only while both the family and the actual file agree.
pub(crate) fn shares_reload_source(a: &lightcraft_catalog::Photo, b: &lightcraft_catalog::Photo) -> bool {
    a.copy_of.unwrap_or(a.id) == b.copy_of.unwrap_or(b.id)
        && matches!((&a.source, &b.source), (Source::File { path: a }, Source::File { path: b }) if a == b)
}

/// Re-read photos whose files changed on disk (an external editor saved them): new size,
/// dimensions and content hash, cached sources dropped. The app runs the same steps
/// ([`crate::cmd::reload`]) with the files read on a worker thread. → {reloaded: [ids], failed?: [{id, path, error}]}
fn reload(s: &mut Session, p: &Value) -> Result<Value> {
    use crate::cmd::reload as r;
    let items = r::plan(s, p)?;
    if items.is_empty() {
        return Ok(r::Reloaded::default().to_json());
    }
    let probe = r::file_probe(s).ok_or_else(|| bad("photo.reload", "this session has no file access"))?;
    let results = r::probe(Some(&probe), &items, &std::sync::atomic::AtomicBool::new(false), &|_| {});
    Ok(r::apply(s, items, results)?.to_json())
}

/// [`reload`] for `ids`, through the same steps ([`crate::cmd::reload`], so a newer background
/// Reload is not overwritten): (the photos brought up to date, those whose file couldn't be read).
fn reload_ids(s: &mut Session, ids: &[PhotoId]) -> Result<(Vec<PhotoId>, Vec<crate::cmd::reload::ReadFailure>)> {
    use crate::cmd::reload as r;
    let items = r::plan(s, &json!({"ids": ids.iter().map(|i| i.0).collect::<Vec<_>>()}))?;
    let probe = r::file_probe(s);
    let results = r::probe(probe.as_ref(), &items, &std::sync::atomic::AtomicBool::new(false), &|_| {});
    let read = r::apply(s, items, results)?;
    Ok((read.reloaded, read.failed))
}

/// Duplicate: copy the file next to itself (`<name>-copy`, never overwriting) and add it with the
/// same settings, metadata, rating, flag, label and albums. → {ids}
fn duplicate(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "photo.duplicate";
    let mut made = Vec::new();
    for id in s.targets(p)? {
        if s.catalog.photo(id).is_none() {
            continue;
        }
        let (new, _) = copy_file_photo(s, C, id, "-copy", true, "Duplicate")?;
        made.push(new);
    }
    s.merge_undo(made.len(), "Duplicate");
    if let Some(last) = made.last() {
        s.selection = crate::Selection { ids: made.clone(), active: Some(*last) };
    }
    Ok(json!({"ids": made.iter().map(|i| i.0).collect::<Vec<_>>()}))
}

/// Copy photo `id`'s file next to it as `<name><suffix>` (then `<name><suffix>-2`…, never
/// overwriting) and add the copy as a photo of its own, one undo step named `label`, with the same
/// metadata, rating, flag, label and albums, and the photo's develop settings (`keep_edits`) or
/// those import gave it. → (the new photo, its file)
fn copy_file_photo(s: &mut Session, cmd: &str, id: PhotoId, suffix: &str, keep_edits: bool, label: &str) -> Result<(PhotoId, String)> {
    let ph = s.catalog.photo(id).map(|p| (**p).clone()).ok_or_else(|| bad(cmd, format!("no photo {}", id.0)))?;
    let Source::File { path } = &ph.source else { return Err(bad(cmd, "a generated demo photo has no file to copy")) };
    let src = Path::new(path);
    let stem = src.file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| "photo".into());
    let ext = src.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let dir = src.parent().unwrap_or(Path::new(""));
    let mut dst = dir.join(format!("{stem}{suffix}{ext}"));
    let mut n = 2;
    while dst.exists() {
        dst = dir.join(format!("{stem}{suffix}-{n}{ext}"));
        n += 1;
    }
    std::fs::copy(src, &dst).map_err(|e| bad(cmd, format!("{path}: {e}")))?;
    let new = s.catalog.alloc_photo_id();
    let mut q = ph.clone();
    q.id = new;
    q.source = Source::File { path: dst.to_string_lossy().to_string() };
    q.file_name = dst.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
    // the same bytes, but its own photo: no duplicate-content clash, no shared history
    q.content_hash = q.content_hash.map(|h| format!("{h}:dup{}", new.0));
    q.copy_of = None;
    q.copy_name = None;
    q.history.clear();
    if keep_edits {
        q.versions.retain(|v| !v.auto);
    } else {
        q.develop = std::sync::Arc::new(ph.import_defaults());
        q.edited = None;
        q.versions.clear();
    }
    let mut ops = vec![Op::AddPhoto { photo: Box::new(q) }];
    for a in s.catalog.albums().filter(|a| !a.is_smart() && !a.folder && a.photos.contains(&id)) {
        let mut photos = a.photos.clone();
        photos.push(new);
        ops.push(Op::SetAlbumPhotos { id: a.id, photos });
    }
    s.commit(label, Op::Batch { ops })?;
    Ok((new, dst.to_string_lossy().to_string()))
}

/// Render to DNG (Lightroom Classic 15.5): see [`crate::render_dng`]. Here all in one go; more
/// than one photo shows in the activity stack and can be cancelled between photos (the copies made
/// until then stay). The desktop app runs the renders on a worker instead.
fn render_to_dng(s: &mut Session, p: &Value) -> Result<Value> {
    let job = crate::render_dng::prepare(s, p)?;
    let n = job.len();
    let task = (n > 1).then(|| s.activity.start("renderDng", "Rendering to DNG", crate::activity::Cancel::Yes));
    let (done, cancelled) = job.run(&mut |path, bytes| crate::export::write_file_durable(path, bytes), &mut |i| {
        let Some(t) = &task else { return true };
        t.progress(i as u64, n as u64);
        !t.is_cancelled()
    });
    drop(task);
    crate::render_dng::finish(s, done, cancelled)
}

pub fn edit_specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "photo.duplicate",
            "Duplicate",
            ["Photo"],
            None,
            "{ids?} — copy each photo's file next to it (`-copy`) and add it with the same settings, metadata and albums (a real file, unlike a virtual copy) → {ids}",
            has_selection,
            duplicate
        ),
        CommandSpec {
            explicit_targets: true,
            ..cmd!(
                "photo.reload",
                "Reload from Disk",
                ["Photo"],
                None,
                "{ids?} — re-read photos whose files changed on disk (e.g. saved by an external editor), or raws shown from their embedded preview that can be decoded now; camera fields the catalog lacks are filled in, and so is the lens data the file carries (an untouched photo then gets its lens correction turned on as import would; an edited one keeps its settings); in the app the files are read in the background (activity row `reload`, cancellable), and the reply is {background: true, count} unless `wait: true`; a session without file access rejects file targets → {reloaded, failed?: [{id, path, error}]}",
                has_selection,
                reload
            )
        },
        cmd!(
            "photo.editExternal",
            "Edit Copy for External Editor",
            [],
            None,
            "{ids?, mode?: render (default) | copy | original, colorSpace?: adobeRgb (default) | proPhoto | displayP3 | srgb, format?: tiff (default) | psd, bitDepth?: 16 (default) | 8, dir?} — the files the external editor opens for each selected photo (or `ids`, at most 50). render: the photo with its edits as `<name>-Edit.tif` (or `.psd`, flat, which PhotoCraft saves back to in place) next to it; copy: a plain copy of its file, `<name>-Edit.<ext>`, without the edits; either is added stacked on its original and the copies are selected. original: the photo's own file (its edits stay on top of what the editor saves). copy and original take image files only (TIFF, PSD, JPEG, PNG…), not raws → {path, id, original (the first file), mode, copies: [{path, id, original}], track: [{path, since, touched, size, modified}] (the files to watch with photo.checkExternalEdits)} (the app then opens them in the external editor)",
            has_active,
            edit_external
        ),
        cmd!(
            "photo.checkExternalEdits",
            "Check External Edits",
            [],
            None,
            "{files: [{path, since?, touched?, size?, modified?}]} — bring back what the external editor saved to the files photo.editExternal handed it (`track`; times in ms since the Unix epoch): a file whose size or time changed is read again (as photo.reload), and a file it saved beside one under its name with another extension (Save As: `pier-Edit.psd` beside `pier-Edit.tif`) since `since` is imported and stacked on top of that photo. Files are watched for two weeks after they were handed over or last changed, at most 200; a file that is gone drops off, one that isn't a photo of this library is left as it is; one that can't be read is read again at the next check → {reloaded: [photoId], failed: [{id, path, error}], added: [{path, id, original}], files: (the list to keep)}",
            always,
            check_external
        ),
        cmd!(
            "photo.renderToDng",
            "Render to DNG",
            ["Photo", "Enhance"],
            None,
            "{ids?, colorSpace?: proPhoto (default) | rec2020 | adobeRgb | displayP3 | srgb, dir?} — render each selected photo (or `ids`, at most 500) with its edits as a linear 16-bit float DNG `<name>-Rendered.dng` next to it (a demo photo into `dir`), add each stacked on its original and select them; a batch shows in the activity stack and can be cancelled between photos → {copies: [{path, id, original}], failed: [{id, error}], cancelled}",
            has_selection,
            render_to_dng
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_catalog::{Photo, PhotoId, Source};

    /// Reload (and relinking) reads a Panasonic raw's size as the camera's frame; a photo imported whole keeps the whole area
    /// it was catalogued with, and one imported in the camera's frame keeps that.
    #[test]
    fn reload_keeps_the_size_of_a_raw_catalogued_whole() {
        let crop = crate::media::CameraCrop { whole: (5776, 4336), framed: (5776, 3248), frame: [0.0, 0.125, 1.0, 0.875], lens: None };
        let probed = crate::media::ProbeInfo { width: 5776, height: 3248, camera_crop: Some(crop), file_size: 1000, ..Default::default() };
        let photo = |w, h| {
            let mut ph = Photo::new(PhotoId(1), Source::File { path: "/x.rw2".into() }, "x.rw2", "RW2", w, h, "2026-10-06T00:00:00");
            ph.file_size = 1000;
            ph
        };
        assert!(content_op(PhotoId(1), &photo(5776, 4336), &probed).is_none(), "whole: nothing changed");
        assert!(content_op(PhotoId(1), &photo(5776, 3248), &probed).is_none(), "the camera's frame: nothing changed");
        // a file that changed is read again at the size the photo has
        let grown = crate::media::ProbeInfo { file_size: 2000, ..probed.clone() };
        let Some(Op::SetContent { width, height, .. }) = content_op(PhotoId(1), &photo(5776, 4336), &grown) else { panic!("changed") };
        assert_eq!((width, height), (5776, 4336));
        let Some(Op::SetContent { width, height, .. }) = content_op(PhotoId(1), &photo(5776, 3248), &grown) else { panic!("changed") };
        assert_eq!((width, height), (5776, 3248));
        // a file whose frame changed under the photo (another aspect-ratio setting, a different file relinked) is the new size
        let Some(Op::SetContent { width, height, .. }) = content_op(PhotoId(1), &photo(4000, 3000), &probed) else { panic!("changed") };
        assert_eq!((width, height), (5776, 3248));
    }

    fn write_compatible_proxy(dir: &Path, photo: &Photo) {
        let proxy = crate::smart::PreviewPath::new(dir, photo);
        let path = proxy.write_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let image = lightcraft_raster::Rgb32f::new(8, 8);
        let source = crate::media::source_info(photo);
        std::fs::write(path, crate::smart::encode(&image, Some(&source)).unwrap()).unwrap();
    }

    #[test]
    fn review_reload_reads_white_balance_after_classification_and_camera() {
        use lightcraft_catalog::MediaKind;
        for selected_copy in [false, true] {
            let mut s = Session::new();
            let mut photo = Photo::new(PhotoId(1), Source::File { path: "/source.arw".into() }, "source.arw", "PNG", 8, 8, "");
            s.catalog.apply(Op::AddPhoto { photo: Box::new(photo.clone()) }).unwrap();
            for id in [PhotoId(2), PhotoId(3)] {
                photo.id = id;
                photo.copy_of = Some(PhotoId(1));
                photo.kind = MediaKind::Raw;
                photo.format = "ARW".into();
                photo.preview_only = Some("old unsupported raw".into());
                photo.meta.camera = if id.0 == 2 { "SONY ILCE-7M2".into() } else { String::new() };
                s.catalog.apply(Op::AddPhoto { photo: Box::new(photo.clone()) }).unwrap();
            }
            let mut info =
                crate::media::ProbeInfo { kind: MediaKind::Raw, format: "ARW".into(), as_shot_wb: Some((4300.0, 7.0)), ..Default::default() };
            info.meta.camera = "SONY ILCA-99M2".into();
            let ids = if selected_copy { vec![1, 3] } else { vec![1] };
            let items = crate::cmd::reload::plan(&mut s, &json!({"ids": ids})).unwrap();
            crate::cmd::reload::apply(&mut s, items, vec![Ok(info)]).unwrap();
            for id in [PhotoId(1), PhotoId(2)] {
                let photo = s.catalog.photo(id).unwrap();
                assert_eq!(photo.as_shot_wb, Some((4300.0, 7.0)), "{id:?}");
                assert!(!photo.relative_wb(), "{id:?}");
            }
            assert_eq!(s.catalog.photo(PhotoId(2)).unwrap().meta.camera, "SONY ILCE-7M2");
            let copy = s.catalog.photo(PhotoId(3)).unwrap();
            assert_eq!(copy.as_shot_wb, Some((4300.0, 7.0)));
            assert!(!copy.relative_wb());
            assert_eq!(copy.meta.camera, if selected_copy { "SONY ILCA-99M2" } else { "" });
        }
    }

    #[test]
    fn reload_changes_the_offline_render_key_when_white_balance_mode_changes_without_a_measurement() {
        const OLD_CAMERA: &str = "Unprofiled test camera";
        let id = PhotoId(1);
        let mut s = Session::new();
        let dir = crate::tests::TestDir::new("reload-offline-wb");
        s.media.smart_dir = Some(dir.to_path_buf());
        s.media.availability.set_probe(std::sync::Arc::new(|path| path != "/source.arw"));
        let mut photo = Photo::new(id, Source::File { path: "/source.arw".into() }, "source.arw", "ARW", 8, 8, "");
        photo.kind = lightcraft_catalog::MediaKind::Raw;
        photo.meta.camera = OLD_CAMERA.into();
        assert!(photo.relative_wb(), "the original catalog record must begin in relative mode");
        write_compatible_proxy(&dir, &photo);
        s.catalog.apply(Op::AddPhoto { photo: Box::new(photo) }).unwrap();
        let old = s.render_job(id, 32, 32, false, true).unwrap();
        let mut info =
            crate::media::ProbeInfo { kind: lightcraft_catalog::MediaKind::Raw, format: "ARW".into(), width: 8, height: 8, ..Default::default() };
        info.meta.camera = "SONY ILCA-99M2".into();
        let items = crate::cmd::reload::plan(&mut s, &json!({"id": id.0})).unwrap();
        crate::cmd::reload::apply(&mut s, items, vec![Ok(info)]).unwrap();
        let p = s.catalog.photo(id).unwrap();
        assert_eq!(p.meta.camera, OLD_CAMERA);
        assert!(p.as_shot_wb.is_none() && !p.relative_wb());
        let updated = s.render_job(id, 32, 32, false, true).unwrap();
        assert_eq!(old.source_key, updated.source_key, "the original decode supplies its own white balance");
        assert_ne!(old.key, updated.key);
        s.execute("edit.undo", &json!({})).unwrap();
        assert!(s.catalog.photo(id).unwrap().relative_wb());
        assert_eq!(old.key, s.render_job(id, 32, 32, false, true).unwrap().key);
    }

    #[test]
    fn reclassification_changes_the_offline_render_identity_for_legacy_white_balance() {
        let id = PhotoId(1);
        let mut s = Session::new();
        let dir = crate::tests::TestDir::new("reclassify-offline-wb");
        s.media.smart_dir = Some(dir.to_path_buf());
        s.media.availability.set_probe(std::sync::Arc::new(|path| path != "/source.dng"));
        let source = Source::File { path: "/source.dng".into() };
        let mut photo = Photo::new(id, source.clone(), "source.dng", "ARW", 8, 8, "");
        photo.kind = lightcraft_catalog::MediaKind::Raw;
        photo.meta.camera = "SONY ILCA-99M2".into();
        photo.as_shot_wb = Some((4300.0, 7.0));
        photo.content_hash = Some("same bytes".into());
        write_compatible_proxy(&dir, &photo);
        s.catalog.apply(Op::AddPhoto { photo: Box::new(photo) }).unwrap();
        let before = s.render_job(id, 32, 32, false, true).unwrap();
        assert!(crate::media::source_info(s.catalog.photo(id).unwrap()).legacy_relative_wb);
        s.catalog
            .apply(Op::Relink { id, file_name: "source.dng".into(), source, format: Some("DNG".into()), kind: None, converted_from: None })
            .unwrap();
        let after = s.render_job(id, 32, 32, false, true).unwrap();
        assert!(!crate::media::source_info(s.catalog.photo(id).unwrap()).legacy_relative_wb);
        assert_eq!(before.source_key, after.source_key, "the original decode supplies its own white balance");
        assert_ne!(before.key, after.key);
    }

    /// Reload fills camera fields a photo lacks (a CR3 imported before CR3 metadata was read) and keeps
    /// everything already set.
    #[test]
    fn reload_fills_only_missing_camera_fields() {
        let mut ph = Photo::new(PhotoId(1), Source::File { path: "/x.cr3".into() }, "x.cr3", "CR3", 1620, 1080, "2026-10-06T00:00:00");
        ph.meta.title = "Mine".into();
        ph.meta.iso = Some(800);
        let mut info = crate::media::ProbeInfo { captured: Some("2026-10-04T08:16:11".into()), ..Default::default() };
        info.meta.camera = "Canon EOS R6 Mark III".into();
        info.meta.lens = "RF24-105mm".into();
        info.meta.iso = Some(400);
        info.meta.aperture = Some(6.3);
        let ops = fill_missing_meta(PhotoId(1), &ph, &info);
        let Some(Op::SetMeta { meta, .. }) = ops.first() else { panic!("{ops:?}") };
        assert_eq!((meta.camera.as_str(), meta.lens.as_str(), meta.aperture), ("Canon EOS R6 Mark III", "RF24-105mm", Some(6.3)));
        assert_eq!((meta.title.as_str(), meta.iso), ("Mine", Some(800)), "set fields are kept");
        assert!(matches!(ops.get(1), Some(Op::SetCaptured { captured: Some(_), .. })));
        // nothing missing → nothing to do
        ph.meta = (**meta).clone();
        ph.captured = Some("2026-10-04T08:16:11".into());
        assert!(fill_missing_meta(PhotoId(1), &ph, &info).is_empty());
    }

    /// Reload from Disk repairs a shutter speed an older import rounded (0.4 s stored as `1/2`, with no
    /// exact time): the photo takes the file's exact time and today's text. A shutter speed set by hand
    /// that is not what an import wrote, and one that already has its exact time, are kept.
    #[test]
    fn reload_repairs_a_shutter_speed_an_older_import_rounded() {
        let mut ph = Photo::new(PhotoId(1), Source::File { path: "/x.nef".into() }, "x.nef", "NEF", 6000, 4000, "2026-10-06T00:00:00");
        ph.captured = Some("2026-10-04T08:16:11".into());
        let mut info = crate::media::ProbeInfo { captured: ph.captured.clone(), ..Default::default() };
        for (t, legacy, shown) in [(0.4, "1/2", "0.4"), (2.5, "2", "2.5"), (1.0 / 2.8, "1/3", "0.3571"), (1.0 / 250.0, "1/250", "1/250")] {
            info.meta.edit_details(|d| d.exposure_time = Some(t));
            info.meta.shutter = lightcraft_meta::format_exposure_time(t).unwrap();
            ph.meta.shutter = legacy.into();
            ph.meta.edit_details(|d| d.exposure_time = None);
            let ops = fill_missing_meta(PhotoId(1), &ph, &info);
            let Some(Op::SetMeta { meta, .. }) = ops.first() else { panic!("{t}: {ops:?}") };
            assert_eq!((meta.shutter.as_str(), meta.details().exposure_time), (shown, Some(t)), "{t}");
            assert_eq!(meta.shutter_seconds(), Some(t), "{t}");
            // repaired → nothing more to do
            ph.meta = (**meta).clone();
            assert!(fill_missing_meta(PhotoId(1), &ph, &info).is_empty(), "{t}");
        }
        // typed by hand, not what any import wrote for this file
        info.meta.edit_details(|d| d.exposure_time = Some(0.4));
        info.meta.shutter = "0.4".into();
        ph.meta.shutter = "1/8".into();
        ph.meta.edit_details(|d| d.exposure_time = None);
        assert!(fill_missing_meta(PhotoId(1), &ph, &info).is_empty(), "a hand-set shutter speed is kept");
        // already has an exact time (the text was edited afterwards): kept
        ph.meta.shutter = "1/2".into();
        ph.meta.edit_details(|d| d.exposure_time = Some(0.4));
        assert!(fill_missing_meta(PhotoId(1), &ph, &info).is_empty(), "a photo with an exact time is left alone");
    }

    #[test]
    fn reload_repairs_legacy_shutter_on_copies_without_replacing_edits() {
        let mut cat = lightcraft_catalog::Catalog::new();
        let mut source = Photo::new(PhotoId(1), Source::File { path: "/x.nef".into() }, "x.nef", "NEF", 6000, 4000, "");
        source.meta.shutter = "1/2".into();
        cat.apply(Op::AddPhoto { photo: Box::new(source.clone()) }).unwrap();
        for (id, text, exact) in [(2, "1/2", None), (3, "0.4", None), (4, "1/8", None), (5, "1/2", Some(0.4))] {
            let mut copy = source.clone();
            copy.id = PhotoId(id);
            copy.copy_of = Some(source.id);
            copy.meta.shutter = text.into();
            copy.meta.edit_details(|d| d.exposure_time = exact);
            copy.meta.title = "My copy".into();
            cat.apply(Op::AddPhoto { photo: Box::new(copy) }).unwrap();
        }
        let mut info = crate::media::ProbeInfo::default();
        info.meta.shutter = "0.4".into();
        info.meta.edit_details(|d| d.exposure_time = Some(0.4));
        info.meta.title = "File title".into();
        let mut ops = Vec::new();
        let mut changed = Vec::new();
        reload_ops(&cat, source.id, &info, &mut ops, &mut changed, cat.photos().map(|p| p.id), |id| id == source.id);
        for op in ops {
            cat.apply(op).unwrap();
        }
        for id in [1, 2, 3] {
            let m = &cat.photo(PhotoId(id)).unwrap().meta;
            assert_eq!((m.shutter.as_str(), m.details().exposure_time), ("0.4", Some(0.4)));
            assert_eq!(m.shutter_seconds(), Some(0.4));
        }
        for (id, text, exact) in [(4, "1/8", None), (5, "1/2", Some(0.4))] {
            let m = &cat.photo(PhotoId(id)).unwrap().meta;
            assert_eq!((m.shutter.as_str(), m.details().exposure_time), (text, exact));
        }
        for id in [2, 3, 4, 5] {
            assert_eq!(cat.photo(PhotoId(id)).unwrap().meta.title, "My copy");
        }
    }

    /// Reload from Disk gives a photo imported before focus points were read its camera focus point,
    /// and never replaces one it has.
    #[test]
    fn reload_fills_a_missing_focus_point() {
        let fp = |x: f64| lightcraft_meta::FocusPoint {
            rect: lightcraft_meta::Rect { x0: x, y0: 0.4, x1: x + 0.02, y1: 0.42 },
            mode: Some("AF-C".into()),
            area: None,
            tracking: None,
        };
        let mut ph = Photo::new(PhotoId(1), Source::File { path: "/x.arw".into() }, "x.arw", "ARW", 8640, 5760, "2026-10-06T00:00:00");
        ph.captured = Some("2026-10-04T08:16:11".into());
        let mut info = crate::media::ProbeInfo { captured: ph.captured.clone(), ..Default::default() };
        info.meta.focus = Some(Box::new(fp(0.3)));
        let ops = fill_missing_meta(PhotoId(1), &ph, &info);
        let Some(Op::SetMeta { meta, .. }) = ops.first() else { panic!("{ops:?}") };
        assert_eq!(meta.focus.as_deref(), Some(&fp(0.3)));
        ph.meta.focus = Some(Box::new(fp(0.1)));
        assert!(fill_missing_meta(PhotoId(1), &ph, &info).is_empty(), "a known focus point is kept");
    }

    fn lens() -> lightcraft_develop::EmbeddedLens {
        lightcraft_develop::EmbeddedLens {
            warp: Some(lightcraft_develop::EmbeddedWarp { planes: [[1.0, -0.1, 0.03, 0.0, 0.0, 0.0]; 3], ..Default::default() }),
            vignette: None,
            ..Default::default()
        }
    }
    fn old_rw2() -> lightcraft_catalog::Photo {
        // as an older build catalogued it: no lens data, correction off
        lightcraft_catalog::Photo::new(
            lightcraft_catalog::PhotoId(1),
            Source::File { path: "/x.rw2".into() },
            "x.rw2",
            "RW2",
            4592,
            3448,
            "2026-10-06T00:00:00",
        )
    }

    #[test]
    fn reload_adds_lens_data_and_turns_the_correction_on_for_an_untouched_photo() {
        let ph = old_rw2();
        let info = crate::media::ProbeInfo { embedded_lens: Some(lens()), ..Default::default() };
        let ops = lens_ops(ph.id, &ph, info.embedded_lens);
        assert!(matches!(ops.first(), Some(Op::SetEmbeddedLens { lens: Some(_), .. })), "{ops:?}");
        let Some(Op::SetDevelop { settings, .. }) = ops.get(1) else { panic!("{ops:?}") };
        assert!(settings.optics.lens_profile);
        // once applied, the photo is still "unedited" and has what import would have given it
        let mut c = lightcraft_catalog::Catalog::default();
        c.apply(Op::AddPhoto { photo: Box::new(ph) }).unwrap();
        for op in ops {
            c.apply(op).unwrap();
        }
        let after = c.photo(lightcraft_catalog::PhotoId(1)).unwrap();
        assert_eq!(after.embedded_lens.as_deref().copied(), Some(lens()));
        assert!(!after.is_edited());
        assert_eq!(*after.develop, after.camera_defaults());
        assert!(lens_ops(after.id, after, info.embedded_lens).is_empty(), "nothing more to do the second time");
    }

    #[test]
    fn reload_adds_lens_data_but_keeps_an_edited_photos_settings() {
        let mut ph = old_rw2();
        let mut d = (*ph.develop).clone();
        d.light.exposure = 0.7;
        ph.develop = std::sync::Arc::new(d);
        assert!(ph.is_edited());
        let info = crate::media::ProbeInfo { embedded_lens: Some(lens()), ..Default::default() };
        let ops = lens_ops(ph.id, &ph, info.embedded_lens);
        assert!(matches!(ops.as_slice(), [Op::SetEmbeddedLens { lens: Some(_), .. }]), "{ops:?}");
    }

    /// A vignette measured from the pixels when the photo was decoded (a CR3's camera correction) is not in a probe:
    /// Reload keeps it, while a probe that does read lens data still replaces what the catalog has.
    #[test]
    fn reload_keeps_a_vignette_measured_at_decode() {
        let mut ph = old_rw2();
        let measured = lightcraft_develop::EmbeddedLens { vignette: Some(Default::default()), ..Default::default() };
        ph.embedded_lens = Some(Box::new(measured));
        assert!(lens_ops(ph.id, &ph, None).is_empty());
        assert!(matches!(lens_ops(ph.id, &ph, Some(lens())).as_slice(), [Op::SetEmbeddedLens { lens: Some(_), .. }]));
        // a file's own warp that a probe no longer finds is dropped as before
        ph.embedded_lens = Some(Box::new(lens()));
        assert!(matches!(lens_ops(ph.id, &ph, None).as_slice(), [Op::SetEmbeddedLens { lens: None, .. }]));
    }

    /// Lens database profiles: one replaces a measured vignette and an older database's profile; a device without the
    /// database, or with an older one, leaves a newer profile alone (synced devices would take it from each other).
    #[test]
    fn reload_takes_newer_lens_database_profiles_only() {
        use lightcraft_develop::{EmbeddedLens, LensOrigin};
        let from_db = |serial| EmbeddedLens { origin: LensOrigin::Database { serial }, ..lens() };
        let set = |ops: Vec<Op>| match ops.as_slice() {
            [Op::SetEmbeddedLens { lens, .. }, ..] => Some(lens.as_deref().copied()),
            _ => None,
        };
        let mut ph = old_rw2();
        ph.embedded_lens = Some(Box::new(EmbeddedLens { vignette: Some(Default::default()), origin: LensOrigin::Measured, ..Default::default() }));
        assert_eq!(set(lens_ops(ph.id, &ph, Some(from_db(3)))), Some(Some(from_db(3))), "a profile replaces a measured vignette");
        ph.embedded_lens = Some(Box::new(from_db(3)));
        assert_eq!(set(lens_ops(ph.id, &ph, None)), None, "a device without the database keeps it");
        assert_eq!(set(lens_ops(ph.id, &ph, Some(from_db(2)))), None, "and one with an older database");
        assert_eq!(set(lens_ops(ph.id, &ph, Some(from_db(3)))), None);
        assert_eq!(set(lens_ops(ph.id, &ph, Some(from_db(4)))), Some(Some(from_db(4))), "a newer database's profile replaces it");
        assert_eq!(set(lens_ops(ph.id, &ph, Some(lens()))), Some(Some(lens())), "the file's own correction always wins");
        // a measured vignette doesn't replace a profile; the file's own correction is never replaced
        let measured = EmbeddedLens { vignette: Some(Default::default()), origin: LensOrigin::Measured, ..Default::default() };
        assert!(!from_db(3).superseded_by(&measured) && !lens().superseded_by(&from_db(9)) && !lens().superseded_by(&measured));
        assert!(measured.superseded_by(&from_db(0)) && from_db(1).superseded_by(&from_db(2)));
        // a vignette recorded before origins were counts as measured
        let legacy = EmbeddedLens { vignette: Some(Default::default()), ..Default::default() };
        assert!(legacy.measured() && legacy.superseded_by(&from_db(1)));
        // and the origin survives the catalog's JSON, left out for the file's own
        let json = serde_json::to_value(from_db(7)).unwrap();
        assert_eq!(json["origin"], json!({"database": {"serial": 7}}));
        assert_eq!(serde_json::from_value::<EmbeddedLens>(json).unwrap(), from_db(7));
        assert!(serde_json::to_value(lens()).unwrap().get("origin").is_none());
    }

    #[test]
    fn reload_leaves_a_photo_whose_user_switched_the_correction_off_alone() {
        let mut ph = old_rw2();
        ph.embedded_lens = Some(Box::new(lens()));
        let mut d = ph.camera_defaults();
        d.optics.lens_profile = false;
        ph.develop = std::sync::Arc::new(d);
        let info = crate::media::ProbeInfo { embedded_lens: Some(lens()), ..Default::default() };
        assert!(lens_ops(ph.id, &ph, info.embedded_lens).is_empty());
    }

    /// A Kelvin-edited raw at `/x.arw` whose Smart Preview belongs in `smart_dir`; the switches say
    /// whether the original and the Smart Preview are there.
    fn kelvin_raw(
        smart_dir: &Path,
    ) -> (Session, PhotoId, std::sync::Arc<std::sync::atomic::AtomicBool>, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut s = Session::new();
        let id = PhotoId(1);
        let mut ph = Photo::new(id, Source::File { path: "/x.arw".into() }, "x.arw", "ARW", 64, 64, "2026-10-06T00:00:00");
        ph.kind = lightcraft_catalog::MediaKind::Raw;
        ph.meta.camera = "SONY ILCE-7M3".into();
        ph.as_shot_wb = Some((6500.0, 0.0));
        assert!(!ph.relative_wb());
        s.catalog.apply(Op::AddPhoto { photo: Box::new(ph) }).unwrap();
        s.selection.ids = vec![id];
        s.selection.active = Some(id);
        s.media.smart_dir = Some(smart_dir.to_path_buf());
        let online = Arc::new(AtomicBool::new(true));
        let source_online = online.clone();
        let proxy_present = Arc::new(AtomicBool::new(false));
        let proxy_online = proxy_present.clone();
        s.media.availability.set_probe(Arc::new(move |path| {
            if path == "/x.arw" { source_online.load(Ordering::Relaxed) } else { proxy_online.load(Ordering::Relaxed) }
        }));
        (s, id, online, proxy_present)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_offline_smart_preview_reads_the_originals_cached_renders_first() {
        use crate::media::{OriginalKeys, QuickSource, THUMB_SIZES};
        use lightcraft_raster::Rgba8;
        use std::sync::Arc;
        use std::sync::atomic::Ordering;

        let dir = crate::tests::TestDir::new("offline-original-keys");
        let (mut s, id, online, proxy) = kelvin_raw(&dir);
        write_compatible_proxy(&dir, s.catalog.photo(id).unwrap());

        let marker = crate::prep::prepared_marker(&s, 1, &[id.0]);
        let thumb = s.thumb_job(id, THUMB_SIZES[0]).unwrap();
        assert_eq!(thumb.original_keys, OriginalKeys::default());
        let (cache, thumb_key) = thumb.cache.clone().unwrap();
        let view_key = s.loupe_job(id, 64, 64, true).unwrap().view_cache.unwrap().1;
        let thumb_image = Rgba8::from_fn(64, 64, |_, _| [7, 19, 31, 255]);
        let view_image = Rgba8::from_fn(64, 64, |_, _| [200, 90, 10, 255]);
        cache.put(thumb_key, Arc::new(thumb_image.clone()));
        cache.put(view_key, Arc::new(view_image.clone()));

        online.store(false, Ordering::Relaxed);
        proxy.store(true, Ordering::Relaxed);
        assert_eq!(crate::prep::prepared_marker(&s, 1, &[id.0]), marker, "going offline doesn't re-plan");
        let job = s.thumb_job(id, THUMB_SIZES[0]).unwrap();
        assert_eq!(job.original_keys.cache, Some(thumb_key));
        assert_ne!(job.cache.as_ref().unwrap().1, thumb_key);
        assert_eq!(job.run().rendered.unwrap().image.data, thumb_image.data);
        assert_eq!(s.loupe_job(id, 64, 64, true).unwrap().cached_view().unwrap().data, view_image.data);
        let quick = s.quick_view_job(id, 64, true).unwrap().run();
        assert_eq!(quick.quick, Some(QuickSource::Cached));
        assert_eq!(quick.rendered.unwrap().image.data, view_image.data);

        // a size the original never had renders from the Smart Preview, under the salted key only
        let other = s.thumb_job(id, THUMB_SIZES[1]).unwrap();
        let (own, original) = (other.cache.as_ref().unwrap().1, other.original_keys.cache.unwrap());
        // The synchronous job already validated and decoded the proxy. Its pixels remain
        // usable if the file disappears or availability is invalidated before rendering.
        let path = crate::smart::PreviewPath::new(&dir, s.catalog.photo(id).unwrap());
        std::fs::remove_file(path.write_path()).unwrap();
        let result = other.run();
        assert!(result.rendered.is_ok());
        assert!(cache.get(own).is_some());
        assert!(cache.get(original).is_none());
        s.accept(&result);
        let held = s.thumb_job(id, THUMB_SIZES[1]).unwrap();
        assert_eq!(held.cache.as_ref().unwrap().1, own);
        assert_eq!(held.original_keys.cache, Some(original));
    }

    #[test]
    fn reload_refreshes_offline_wb_without_changing_online_cache_keys() {
        use crate::SourceLevel;
        use std::sync::Arc;
        use std::sync::atomic::Ordering;

        // The keys hash the process-wide lens database generation, which other tests bump by reloading it, so
        // the comparisons run alone in a child process.
        const CHILD: &str = "LIGHTCRAFT_TEST_RELOAD_WB_KEYS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cmd::convert::tests::reload_refreshes_offline_wb_without_changing_online_cache_keys", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        let dir = crate::tests::TestDir::new("smart-preview-key-test");
        let (mut s, id, online, proxy_present) = kelvin_raw(&dir);
        let keys = |s: &mut Session| {
            let ph = s.catalog.photo(id).unwrap().clone();
            (
                s.loupe_job(id, 64, 64, true).unwrap().key,
                s.quick_view_job(id, 64, true).unwrap().key,
                s.thumb_job(id, 64).unwrap().cache.unwrap().1,
                s.variant_job(id, &ph.develop, 64).unwrap().key,
                s.view_key(&ph, true),
            )
        };
        let original_keys = keys(&mut s);
        online.store(false, Ordering::Relaxed);
        assert_eq!(keys(&mut s), original_keys, "an offline photo without a Smart Preview can use its existing cached renders");
        let p = s.catalog.photo(id).unwrap();
        let proxy = crate::smart::PreviewPath::new(&dir, p);
        let path = proxy.write_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let image = lightcraft_raster::Rgb32f::new(8, 8);
        std::fs::write(path, crate::smart::encode(&image, None).unwrap()).unwrap();
        assert_eq!(keys(&mut s), original_keys, "an incompatible Smart Preview cannot claim the render cache slot");
        write_compatible_proxy(&dir, s.catalog.photo(id).unwrap());
        proxy_present.store(true, Ordering::Relaxed);
        let proxy_keys = keys(&mut s);
        online.store(true, Ordering::Relaxed);
        s.media.insert(id, SourceLevel::Thumb, Arc::new(lightcraft_raster::Rgb32f::new(64, 64)));

        let info = crate::media::ProbeInfo { width: 64, height: 64, as_shot_wb: Some((4986.0, -2.0)), ..Default::default() };
        s.media.file_probe = Some(Arc::new(move |_, _| Ok(info.clone())));
        assert_eq!(s.execute("photo.reload", &json!({"ids": [id.0]})).unwrap()["reloaded"], json!([id.0]));
        assert_eq!(s.catalog.photo(id).unwrap().as_shot_wb, Some((4986.0, -2.0)));
        assert_eq!(keys(&mut s), original_keys);
        assert!(s.media.has_source(id, SourceLevel::Thumb), "learning WB does not change the decoded source");

        online.store(false, Ordering::Relaxed);
        let updated = keys(&mut s);
        assert_ne!(updated.0, proxy_keys.0);
        assert_ne!(updated.1, proxy_keys.1);
        assert_ne!(updated.2, proxy_keys.2);
        assert_ne!(updated.3, proxy_keys.3);
        assert_ne!(updated.4, proxy_keys.4);
        s.execute("edit.undo", &json!({})).unwrap();
        assert_eq!(keys(&mut s), proxy_keys);
    }

    /// End to end on a public Panasonic raw (skipped without the corpus): a catalog from before the lens data was read
    /// gets it on Reload, the render changes to the corrected one, and Undo takes it all back.
    #[test]
    fn corpus_reload_corrects_an_rw2_catalogued_without_lens_data() {
        let root = std::env::var_os("LIGHTCRAFT_CORPUS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| lightcraft_testkit::manifest_dir(env!("CARGO_MANIFEST_DIR")).join("../../corpus"));
        let f = root.join("raw/rw2-panasonic-gx80.rw2");
        if !f.exists() {
            lightcraft_testkit::skip!(Corpus, "{} absent", f.display());
            return;
        }
        let mut s = Session::new().with_fs();
        s.execute("library.import", &json!({"paths": [f.to_string_lossy()]})).unwrap();
        let id = s.active().unwrap();
        let ph = s.catalog.photo(id).unwrap().clone();
        assert!(ph.embedded_lens.is_some() && ph.develop.optics.lens_profile, "import reads it");
        // back to how 0.4.0 catalogued it
        let mut old = (*ph.develop).clone();
        old.optics.lens_profile = false;
        s.catalog.apply(Op::SetEmbeddedLens { id, lens: None }).unwrap();
        s.catalog.apply(Op::SetDevelop { id, settings: std::sync::Arc::new(old), label: "x".into(), edited: None }).unwrap();
        s.media.forget(id);
        let before = s.render_now(id, 160, 120).unwrap().image.data;
        let r = s.execute("photo.reload", &json!({"ids": [id.0]})).unwrap();
        assert_eq!(r["reloaded"], json!([id.0]));
        let now = s.catalog.photo(id).unwrap().clone();
        assert_eq!(now.embedded_lens, ph.embedded_lens);
        assert!(now.develop.optics.lens_profile && !now.is_edited());
        assert_ne!(s.render_now(id, 160, 120).unwrap().image.data, before, "the corrected render differs");
        s.execute("edit.undo", &json!({})).unwrap();
        let undone = s.catalog.photo(id).unwrap();
        assert!(undone.embedded_lens.is_none() && !undone.develop.optics.lens_profile, "one undo step");
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("lc-render-dng-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn render_to_dng_adds_stacked_linear_dngs() {
        let dir = scratch("stack");
        let mut s = Session::with_demo();
        let ids: Vec<_> = s.visible().iter().copied().take(2).collect();
        let r = s.execute("photo.renderToDng", &json!({"ids": [ids[0].0, ids[1].0], "dir": dir.to_string_lossy()})).unwrap();
        assert_eq!(r["cancelled"], false);
        let copies = r["copies"].as_array().unwrap();
        assert_eq!(copies.len(), 2, "{r}");
        for (c, orig) in copies.iter().zip(&ids) {
            let path = c["path"].as_str().unwrap();
            assert!(path.ends_with("-Rendered.dng"), "{path}");
            let raw = lightcraft_raw::decode(&std::fs::read(path).unwrap()).unwrap();
            assert_eq!((raw.cpp, raw.cfa.is_none()), (3, true));
            let new = PhotoId(c["id"].as_u64().unwrap());
            assert_eq!(c["original"].as_u64(), Some(orig.0));
            let st = s.catalog.stack_of(new).unwrap();
            assert_eq!((st.photos.first(), st.photos.contains(orig)), (Some(&new), true), "stacked on top of its original");
        }
        assert_eq!(s.selection.ids.len(), 2, "the new DNGs are selected");
        assert!(s.activity.list().is_empty(), "the activity row ends with the command");
        // a second run never overwrites
        let again = s.execute("photo.renderToDng", &json!({"ids": [ids[0].0], "dir": dir.to_string_lossy()})).unwrap();
        assert_ne!(again["copies"][0]["path"], copies[0]["path"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_to_dng_rejects_bad_params_and_cancels_between_photos() {
        let mut s = Session::with_demo();
        let id = s.visible()[0];
        assert!(s.execute("photo.renderToDng", &json!({"ids": [id.0]})).is_err(), "a demo photo needs `dir`");
        assert!(s.execute("photo.renderToDng", &json!({"ids": [id.0], "dir": "/x", "colorSpace": "cmyk"})).is_err());
        let dir = scratch("cancel");
        let ids: Vec<u64> = s.visible().iter().take(6).map(|i| i.0).collect();
        let activity = s.activity.clone();
        let stop = std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            while t0.elapsed().as_secs() < 30 {
                if let Some(t) = activity.list().into_iter().find(|t| t.kind == "renderDng" && t.cancellable) {
                    activity.cancel(t.id).unwrap();
                    return true;
                }
                std::thread::yield_now();
            }
            false
        });
        let r = s.execute("photo.renderToDng", &json!({"ids": ids, "dir": dir.to_string_lossy()})).unwrap();
        assert!(stop.join().unwrap(), "the batch showed a cancellable activity row");
        assert_eq!(r["cancelled"], true, "{r}");
        assert!(r["copies"].as_array().unwrap().len() < 6);
        assert!(s.activity.list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End to end on a public CR3 (skipped without the corpus; EOS M50, EF-M 15-45 mm at 15 mm f/4, its camera JPEG
    /// with Peripheral Illumination Correction): it opens with lens corrections on and no lens data; its first decode
    /// measures the vignetting the camera corrected and records it on the photo, which Reload keeps; the corners
    /// render brighter than with the correction off while the centre stays; and a DNG of it carries the vignette.
    #[test]
    fn corpus_cr3_records_the_vignetting_its_camera_corrected() {
        let root = std::env::var_os("LIGHTCRAFT_CORPUS")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus"));
        let f = root.join("raw/cr3-canon-m50-craw.cr3");
        if !f.exists() {
            lightcraft_testkit::skip!(Corpus, "{} absent", f.display());
            return;
        }
        let mut s = Session::new().with_fs();
        s.execute("library.import", &json!({"paths": [f.to_string_lossy()]})).unwrap();
        let id = s.active().unwrap();
        let ph = s.catalog.photo(id).unwrap().clone();
        assert!(ph.embedded_lens.is_none(), "import: nothing measured yet: {:?}", ph.embedded_lens);
        assert!(ph.develop.optics.lens_profile && !ph.is_edited(), "import: corrections on, not edited: {:?}", ph.develop.optics);
        let (w, h) = (192, 128);
        let on = s.render_now(id, w, h).unwrap().image;
        let learnt = s.catalog.photo(id).unwrap().embedded_lens.as_deref().copied();
        let v = learnt.and_then(|l| l.vignette).expect("measured when decoded");
        assert!(learnt.is_some_and(|l| l.warp.is_none() && !l.has_stages()));
        s.execute("photo.reload", &json!({"ids": [id.0]})).unwrap();
        assert_eq!(s.catalog.photo(id).unwrap().embedded_lens.as_deref().copied(), learnt, "Reload keeps it");
        let mut off = (*ph.develop).clone();
        off.optics.lens_profile = false;
        s.catalog.apply(Op::SetDevelop { id, settings: std::sync::Arc::new(off), label: "x".into(), edited: None }).unwrap();
        let off = s.render_now(id, w, h).unwrap().image;
        let mean = |img: &lightcraft_raster::Rgba8, x0: usize, y0: usize| {
            let mut sum = 0.0;
            for y in y0..y0 + 8 {
                for x in x0..x0 + 8 {
                    sum += f64::from(img.get(x, y)[1]);
                }
            }
            sum / 64.0
        };
        let (iw, ih) = (on.width, on.height);
        let centre = mean(&on, iw / 2 - 4, ih / 2 - 4) / mean(&off, iw / 2 - 4, ih / 2 - 4);
        assert!((centre - 1.0).abs() < 0.03, "centre {centre:.3}");
        for (x, y) in [(0, 0), (iw - 8, 0), (0, ih - 8), (iw - 8, ih - 8)] {
            let corner = mean(&on, x, y) / mean(&off, x, y);
            assert!(corner > 1.08, "corner ({x}, {y}) {corner:.3}");
        }
        // the DNG opens with the same vignette (its own `FixVignetteRadial`)
        let bytes = std::fs::read(&f).unwrap();
        let mut raw = lightcraft_raw::decode(&bytes).unwrap();
        crate::camera_preview::with_starting_colour(&mut raw, &bytes);
        let dng = lightcraft_raw::write_dng(&raw, &Default::default()).unwrap();
        let in_dng = crate::files::probe_bytes("x.dng", &dng).unwrap().embedded_lens.and_then(|l| l.vignette).expect("in the DNG");
        let (fw, fh) = (f64::from(ph.width), f64::from(ph.height));
        for p in [lightcraft_geom::Point::new(0.0, 0.0), lightcraft_geom::Point::new(fw * 0.7, fh * 0.3)] {
            let gain = |v: &lightcraft_develop::EmbeddedVignette| lightcraft_pipeline::optics::embedded_vignette_gain(v, p, fw, fh);
            let (a, b) = (gain(&v), gain(&in_dng));
            assert!((a / b - 1.0).abs() < 0.02, "at {p:?}: photo {a:.3}, DNG {b:.3}");
        }
    }

    #[test]
    fn reload_classifies_only_copies_using_the_probed_file() {
        let mut cat = lightcraft_catalog::Catalog::new();
        let mut original = Photo::new(PhotoId(1), Source::File { path: "/original.dng".into() }, "original.dng", "DNG", 8, 8, "");
        original.kind = lightcraft_catalog::MediaKind::Raw;
        cat.apply(Op::AddPhoto { photo: Box::new(original.clone()) }).unwrap();
        for (id, path) in [(2, "/original.dng"), (3, "/other.dng")] {
            let mut copy = original.clone();
            copy.id = PhotoId(id);
            copy.copy_of = Some(original.id);
            copy.source = Source::File { path: path.into() };
            cat.apply(Op::AddPhoto { photo: Box::new(copy) }).unwrap();
        }
        let info =
            crate::media::ProbeInfo { width: 8, height: 8, format: "PNG".into(), kind: lightcraft_catalog::MediaKind::Image, ..Default::default() };
        let mut ops = Vec::new();
        let mut changed = Vec::new();
        reload_ops(&cat, original.id, &info, &mut ops, &mut changed, cat.photos().map(|p| p.id), |id| id == original.id);
        cat.apply(Op::Batch { ops }).unwrap();
        for id in [1, 2] {
            let p = cat.photo(PhotoId(id)).unwrap();
            assert_eq!((p.kind, p.format.as_str()), (lightcraft_catalog::MediaKind::Image, "PNG"));
        }
        let other = cat.photo(PhotoId(3)).unwrap();
        assert_eq!((other.kind, other.format.as_str()), (lightcraft_catalog::MediaKind::Raw, "DNG"));
    }
}
