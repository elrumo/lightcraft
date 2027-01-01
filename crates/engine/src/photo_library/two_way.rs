//! A library whose photos live in the system photo library (`library.preferences {photoLibrary: true}`): the person's
//! Apple Photos holds every original, its albums, favourites, ratings, captions and keywords, and this library holds the
//! edits. Nothing is kept twice, and what is done on one side shows on the other.
//!
//! The photo library is only ever read and written by the frontend (PhotoKit); the engine decides what has to move and
//! keeps what the two sides last agreed on, as it does for iCloud records ([`crate::icloud`]):
//!
//! - **Photos added here** (an import, a merge, a tethered shot) are the library's own for a moment, in `Originals/`:
//!   `photoLibrary.outbox` lists them, the frontend makes an asset of each and says so (`photoLibrary.filed`), and the
//!   copy here goes. One the photo library refuses stays, safe, and is listed again.
//! - **Favourite, rating, caption, keywords**: [`Details`] as last agreed, per photo. The frontend says what the photo
//!   library has (`photoLibrary.pull`, or `details` when a photo is opened): what changed there is taken, with no undo
//!   step, and what changed here is answered to be written there, then confirmed (`photoLibrary.pushed`). Changed on both
//!   sides, the photo library's wins (keywords are merged). A favourite is a photo flagged as a pick. A field the
//!   frontend can't read (an older system) is left out and stays this library's own.
//! - **Edits**: `photoLibrary.state` lists the photos whose edit the photo library doesn't have, or still has after a
//!   reset; the frontend renders and writes them, and says which one it wrote (`photoLibrary.wrote`). An edit that came
//!   the other way, in the asset's own adjustment data, is taken with `photoLibrary.adopt`.
//! - **Deleted there**: an asset the photo library's history of changes says is gone takes its record with it. An edited
//!   one goes to Recently Deleted for as long as the photo library keeps the asset in its own ([`GONE_DAYS`]), and is
//!   back, edit and all, when the asset is.
//!
//! What the photo library has no place for (a reject flag, a colour label, a title, copyright…) keeps the photo's record
//! here although nothing is developed ([`Session::keep_own_words`]).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use lightcraft_catalog::{Flag, MediaKind, Meta, Op, OriginKind, Photo, PhotoId, Source};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Entry, MAX_ASSET, asset_param, cloud_param, id_param, is_the_file_of, kept_in_photos, live, still_shows};
use crate::cmd::{CommandSpec, bad, cmd, str_param};
use crate::import::Organize;
use crate::{EngineError, Result, Session};

/// How long a photo library keeps what was deleted in it: an edited photo's record is kept as long.
pub const GONE_DAYS: i64 = 30;
/// Assets in one call at most.
const BATCH_MAX: usize = 2000;
/// Photos listed at once, when the frontend doesn't say.
const LIMIT: usize = 50;
/// A caption is this long at most, in characters.
const CAPTION_MAX: usize = 20_000;
/// Keywords of one photo at most, and the length of one in characters.
const KEYWORDS_MAX: usize = 1000;
const KEYWORD_MAX: usize = 500;
/// The frontend's own state is this large at most.
const TOKEN_MAX: usize = 1 << 20;
/// The History label of an edit found in the photo library.
const LABEL: &str = "From the photo library";

/// What a photo library says about a photo. `None`: this system can't say.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Details {
    pub favorite: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rating: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keywords: Option<Vec<String>>,
}

/// The edit a photo library has of a photo.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Wrote {
    /// The settings it was rendered with ([`look`]).
    look: String,
    /// When they were set ([`Photo::edited`]): a newer build may write the same settings another way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edited: Option<String>,
    /// This device wrote or read it there. Not so for one another device said it wrote, which may not have arrived yet:
    /// what is found there meanwhile is older.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    seen: bool,
}

/// One asset as the frontend reports it; a field left out (or null) is one it can't read.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Said {
    asset: String,
    favorite: Option<bool>,
    rating: Option<u8>,
    caption: Option<String>,
    keywords: Option<Vec<String>>,
}

impl Said {
    /// In bounds: what comes from a file somebody else wrote.
    fn bounded(mut self) -> Said {
        self.rating = self.rating.map(|r| r.min(5));
        self.caption = self.caption.map(|c| c.trim().chars().take(CAPTION_MAX).collect());
        self.keywords = self.keywords.map(|k| k.iter().filter_map(|k| plain_keyword(k)).take(KEYWORDS_MAX).collect());
        self
    }
}

/// A photo library's keyword as one of this library's (`None`: nothing is left of it).
fn plain_keyword(k: &str) -> Option<String> {
    let k: String = k.chars().filter(|c| *c != lightcraft_catalog::keywords::SEP).take(KEYWORD_MAX).collect();
    let k = lightcraft_catalog::keywords::clean(&k);
    lightcraft_catalog::keywords::valid_name(&k).then_some(k)
}

/// The name a keyword has in a photo library, which has no keywords inside keywords: its own, without its parents'.
fn leaf(k: &str) -> &str {
    k.rsplit(lightcraft_catalog::keywords::SEP).next().unwrap_or(k)
}

fn key(k: &str) -> String {
    k.to_lowercase()
}

/// A photo's keywords as a photo library has them, each once.
fn leaves(keywords: &[String]) -> BTreeMap<String, String> {
    keywords.iter().map(|k| leaf(k)).filter(|k| !k.is_empty()).map(|k| (key(k), k.to_string())).collect()
}

fn same_keywords(a: &[String], b: &[String]) -> bool {
    leaves(a).into_keys().eq(leaves(b).into_keys())
}

/// What this library says of `p`, in the fields `as_in` has.
fn ours(p: &Photo, as_in: &Details) -> Details {
    Details {
        favorite: p.flag == Flag::Pick,
        rating: as_in.rating.map(|_| p.rating),
        caption: as_in.caption.as_ref().map(|_| p.meta.caption.trim().to_string()),
        keywords: as_in.keywords.as_ref().map(|_| leaves(&p.meta.keywords).into_values().collect()),
    }
}

/// One value, three ways. Never agreed on before, a photo only looked at is what the photo library says it is; one of this
/// library's keeps what it says where the photo library says nothing.
fn merged<T: PartialEq + Clone + Default>(base: Option<&T>, ours: &T, theirs: &T, looked_at: bool) -> T {
    let take_ours = match base {
        Some(b) => theirs == b,
        None => !looked_at && *theirs == T::default(),
    };
    if take_ours { ours.clone() } else { theirs.clone() }
}

/// [`merged`] for keywords, each on its own: added or removed here stays so.
fn merged_keywords(base: Option<&[String]>, ours: &[String], theirs: &[String], looked_at: bool) -> Vec<String> {
    let (ours, mut out) = (leaves(ours), leaves(theirs));
    let base = base.map(leaves);
    for (k, name) in &ours {
        // (never agreed on: this library's photos keep theirs, one only looked at has the photo library's)
        if base.as_ref().map_or(!looked_at, |b| !b.contains_key(k)) {
            out.entry(k.clone()).or_insert_with(|| name.clone());
        }
    }
    for k in base.iter().flat_map(|b| b.keys()).filter(|k| !ours.contains_key(*k)) {
        out.remove(k);
    }
    out.into_values().collect()
}

/// The ops that make photo `p` say `want` (`want` has the fields the photo library has).
fn ops_for(p: &Photo, want: &Details) -> Vec<Op> {
    let mut ops = Vec::new();
    if want.favorite != (p.flag == Flag::Pick) {
        ops.push(Op::SetFlag { id: p.id, flag: if want.favorite { Flag::Pick } else { Flag::None } });
    }
    if let Some(rating) = want.rating.filter(|r| *r != p.rating) {
        ops.push(Op::SetRating { id: p.id, rating });
    }
    let mut meta = p.meta.clone();
    if let Some(c) = want.caption.as_ref().filter(|c| c.as_str() != p.meta.caption.trim()) {
        meta.caption.clone_from(c);
    }
    if let Some(k) = want.keywords.as_ref().filter(|k| !same_keywords(k, &p.meta.keywords)) {
        // (a keyword inside another keeps its place in the list)
        let (had, want) = (leaves(&p.meta.keywords), leaves(k));
        meta.keywords.retain(|k| want.contains_key(&key(leaf(k))));
        meta.keywords.extend(want.into_iter().filter(|(k, _)| !had.contains_key(k)).map(|(_, name)| name));
    }
    if meta != p.meta {
        ops.push(Op::SetMeta { id: p.id, meta: Box::new(meta) });
    }
    ops
}

/// What a photo library has no place for, of what a [`Meta`] says (`agreed`: the fields it has).
fn own_words(meta: &Meta, agreed: &Details) -> Meta {
    let mut m = meta.clone();
    if agreed.caption.is_some() {
        m.caption.clear();
    }
    if agreed.keywords.is_some() {
        m.keywords.clear();
    }
    m
}

/// The settings a photo is developed with, as a short name for them.
fn look(p: &Photo) -> String {
    format!("{:016x}", p.develop.hash64())
}

/// Whether the person edited `p`. A raw that the host's decoder developed has had a raw's default settings since then, which the
/// catalog can't note as the ones it started from ([`crate::cmd::convert::heal_preview_only`]): they look like an edit, but one
/// nobody made at any time. (Masks are always somebody's.) Only for what is shown and written: nothing is removed on its word.
fn edited_by_hand(p: &Photo) -> bool {
    p.is_edited() && !(p.stand_in_for.is_some() && p.edited.is_none() && p.develop.masks.is_empty())
}

/// What `e`'s photo `p` needs written to the photo library: an edit it doesn't have (`Some(false)`), or the original back
/// (`Some(true)`). Clips are left out: a photo library takes an edited clip only as a re-encoded one.
fn edit_due(p: &Photo, e: &Entry) -> Option<bool> {
    if p.kind == MediaKind::Video {
        return None;
    }
    let edited = edited_by_hand(p);
    match &e.wrote {
        None => edited.then_some(false),
        Some(_) if !edited => Some(true),
        Some(w) => (w.look != look(p) && (w.edited.is_none() || w.edited != p.edited)).then_some(false),
    }
}

/// What changed here and isn't in the photo library yet: `{id, asset, …}` with the fields to write.
fn details_due(p: &Photo, asset: &str, e: &Entry) -> Option<Value> {
    let agreed = e.agreed.as_ref()?;
    let ours = ours(p, agreed);
    let mut out = serde_json::Map::new();
    if ours.favorite != agreed.favorite {
        out.insert("favorite".into(), json!(ours.favorite));
    }
    if ours.rating != agreed.rating {
        out.insert("rating".into(), json!(ours.rating));
    }
    if ours.caption != agreed.caption {
        out.insert("caption".into(), json!(ours.caption));
    }
    if let (Some(a), Some(b)) = (&ours.keywords, &agreed.keywords)
        && !same_keywords(a, b)
    {
        out.insert("keywords".into(), json!(a));
    }
    if out.is_empty() {
        return None;
    }
    out.insert("id".into(), json!(p.id.0));
    out.insert("asset".into(), json!(asset));
    Some(Value::Object(out))
}

/// The photos an op gives words of their own (a label, a title, a reject flag, a date…).
fn words_given(op: &Op, out: &mut Vec<PhotoId>, depth: usize) {
    match op {
        Op::SetLabel { id, label: Some(_) }
        | Op::SetFlag { id, flag: Flag::Reject }
        | Op::SetCaptured { id, .. }
        | Op::SetVersions { id, .. }
        | Op::SetRating { id, .. }
        | Op::SetMeta { id, .. } => out.push(*id),
        Op::Batch { ops } if depth < 32 => ops.iter().for_each(|o| words_given(o, out, depth + 1)),
        _ => {}
    }
}

/// What photo `id` was before the step `inv` takes back: its metadata, if the step changed it.
fn meta_before(inv: &Op, id: PhotoId, depth: usize) -> Option<&Meta> {
    match inv {
        Op::SetMeta { id: of, meta } if *of == id => Some(meta),
        // (the last one applied is what was there first)
        Op::Batch { ops } if depth < 32 => ops.iter().rev().find_map(|o| meta_before(o, id, depth + 1)),
        _ => None,
    }
}

impl Session {
    /// Part of [`Session::adopt_changed`]: the photos only looked at that the step `fwd` (taken back by `inv`) says
    /// something about that the photo library has no place for. They join the library, and stay.
    pub(super) fn keep_own_words(&mut self, fwd: &Op, inv: &Op) -> Vec<PhotoId> {
        if !self.photo_library_home {
            return Vec::new();
        }
        let mut ids = Vec::new();
        words_given(fwd, &mut ids, 0);
        ids.sort();
        ids.dedup();
        ids.retain(|id| {
            let Some(p) = self.catalog.photo(*id).filter(|p| p.local) else { return false };
            let Some((_, e)) = self.photo_library.by_photo(*id) else { return false };
            let agreed = e.agreed.clone().unwrap_or_default();
            let said = meta_before(inv, *id, 0).is_some_and(|before| own_words(before, &agreed) != own_words(&p.meta, &agreed));
            said || p.label.is_some()
                || p.flag == Flag::Reject
                || (p.rating > 0 && agreed.rating.is_none())
                || !p.versions.is_empty()
                || p.captured != meta_captured_before(inv, *id, 0).unwrap_or_else(|| p.captured.clone())
        });
        for id in &ids {
            if let Some((asset, e)) = self.photo_library.by_photo(*id).map(|(a, e)| (a.clone(), e.clone())) {
                self.photo_library.insert(&asset, Entry { keep: true, ..e });
            }
        }
        self.save_photo_library();
        ids
    }

    /// Nothing about `e`'s photo waits to be written to the photo library: it may be forgotten.
    pub(super) fn photo_library_settled(&self, e: &Entry) -> bool {
        if !self.photo_library_home {
            return true;
        }
        let Some(p) = live(self, e) else { return true };
        e.wrote.is_none() && details_due(p, "", e).is_none()
    }

    /// `e`'s photo was deleted in the photo library not long ago: what this library knows of it is kept in case it is
    /// taken back out of Recently Deleted there.
    pub(super) fn photo_library_keeps_gone(&mut self, e: &Entry) -> bool {
        let Some(gone) = e.gone.as_deref() else { return false };
        let id = PhotoId(e.id);
        if !self.catalog.photo(id).is_some_and(|p| is_the_file_of(p, e.hash.as_deref())) {
            return false;
        }
        let until = lightcraft_catalog::dates::shift_iso(gone, GONE_DAYS * 86_400);
        if until.is_some_and(|until| until > (self.clock)()) || !self.forgettable(id) {
            return true;
        }
        // (its time is up: the record and what is left of the copy go for good)
        if let Some(asset) = self.photo_library.by_photo(id).map(|(a, _)| a.clone()) {
            self.forget_opened(&asset, &Entry { placed: true, ..e.clone() });
        }
        false
    }

    /// Asset `asset` is in the photo library: a photo whose record went with it is back. So is one in Recently Deleted for
    /// another reason once the person `opened` it there (deleted on another device whose photo library is ahead of this one's:
    /// only reported, it stays deleted until this photo library says so too).
    pub(super) fn photo_library_back(&mut self, asset: &str, opened: bool) -> Result<()> {
        let back = |e: &&Entry| e.gone.is_some() || (opened && self.photo_library_home);
        let Some(e) = self.photo_library.assets.get(asset).filter(back).cloned() else { return Ok(()) };
        let id = PhotoId(e.id);
        let Some(deleted) = self.catalog.photo(id).filter(|p| still_shows(p, e.hash.as_deref())).map(|p| p.deleted) else { return Ok(()) };
        if deleted {
            self.apply_system(Op::SetDeleted { id, deleted: false })?;
        }
        if e.gone.is_some() {
            self.photo_library.insert(asset, Entry { gone: None, ..e });
            self.save_photo_library();
        }
        Ok(())
    }

    /// What the photo library says of `asset` (an object with the fields of `photoLibrary.pull`): see [`Session::photo_library_take`].
    pub(super) fn photo_library_said(&mut self, asset: &str, details: &Value) -> Result<()> {
        let mut said: Said = serde_json::from_value(details.clone()).map_err(|e| bad("photoLibrary.open", format!("`details`: {e}")))?;
        said.asset = asset.to_string();
        self.photo_library_take(vec![said])?;
        self.save_photo_library();
        Ok(())
    }

    /// Take what the photo library says of some assets: what changed there since the two last agreed is set here (no undo
    /// step). The photos that changed.
    fn photo_library_take(&mut self, photos: Vec<Said>) -> Result<Vec<PhotoId>> {
        let (mut ops, mut agreed, mut changed) = (Vec::new(), Vec::new(), Vec::new());
        for said in photos.into_iter().map(Said::bounded) {
            self.photo_library_back(&said.asset, false)?;
            let Some(e) = self.photo_library.assets.get(&said.asset) else { continue };
            let Some(p) = live(self, e) else { continue };
            let base = e.agreed.as_ref();
            let theirs = Details {
                favorite: said.favorite.unwrap_or_else(|| base.is_some_and(|b| b.favorite)),
                rating: said.rating,
                caption: said.caption,
                keywords: said.keywords,
            };
            let mine = ours(p, &theirs);
            let want = Details {
                favorite: merged(base.map(|b| &b.favorite), &mine.favorite, &theirs.favorite, p.local),
                rating: theirs.rating.map(|t| merged(base.and_then(|b| b.rating.as_ref()), &p.rating, &t, p.local)),
                caption: theirs
                    .caption
                    .as_ref()
                    .map(|t| merged(base.and_then(|b| b.caption.as_ref()), &p.meta.caption.trim().to_string(), t, p.local)),
                keywords: theirs.keywords.as_ref().map(|t| merged_keywords(base.and_then(|b| b.keywords.as_deref()), &p.meta.keywords, t, p.local)),
            };
            let set = ops_for(p, &want);
            if !set.is_empty() {
                changed.push(p.id);
                ops.extend(set);
            }
            // (what is still different here is what the photo library gets: `details_due`)
            if base != Some(&theirs) {
                agreed.push((said.asset, theirs));
            }
        }
        if !ops.is_empty() {
            self.apply_system(Op::Batch { ops })?;
        }
        for (asset, theirs) in agreed {
            if let Some(e) = self.photo_library.assets.get(&asset).cloned() {
                self.photo_library.insert(&asset, Entry { agreed: Some(theirs), ..e });
            }
        }
        Ok(changed)
    }

    /// The photo library's history says `asset` was deleted there. Whether this library knew it.
    fn photo_library_deleted(&mut self, asset: &str) -> Result<bool> {
        let Some(e) = self.photo_library.assets.get(asset).filter(|e| e.gone.is_none()).cloned() else { return Ok(false) };
        let id = PhotoId(e.id);
        // (a DNG the person converted it to, or one another device developed, was never there: it stays, as a photo of its own)
        if live(self, &e).is_some_and(|p| !is_the_file_of(p, e.hash.as_deref())) {
            self.photo_library.remove(asset);
            return Ok(false);
        }
        let Some(p) = live(self, &e) else {
            // (deleted here already, by another device's record: its 30 days start now)
            if self.catalog.photo(id).is_none_or(|p| !is_the_file_of(p, e.hash.as_deref())) {
                return Ok(false);
            }
            self.photo_library.insert(asset, Entry { gone: Some((self.clock)()), ..e });
            return Ok(true);
        };
        let shown = self.photo_library_return.is_some() && self.selection.active == Some(id);
        if !p.is_edited() && !e.keep && !shown && self.forgettable(id) {
            self.forget_opened(asset, &Entry { placed: true, ..e });
            self.selection.ids.retain(|s| *s != id);
            self.selection.active = self.selection.active.filter(|a| *a != id);
            return Ok(true);
        }
        let mut ops: Vec<Op> =
            self.catalog.photos().filter(|p| p.copy_of == Some(id) && !p.deleted).map(|p| Op::SetDeleted { id: p.id, deleted: true }).collect();
        ops.push(Op::SetDeleted { id, deleted: true });
        self.apply_system(Op::Batch { ops })?;
        self.photo_library.insert(asset, Entry { gone: Some((self.clock)()), ..e });
        Ok(true)
    }

    /// The library's photos the photo library doesn't have: every one of a file on this device that no asset is known for
    /// and that isn't a copy of an asset's original. Each with the file the person keeps.
    fn photo_library_outbox(&self) -> Vec<(PhotoId, PathBuf)> {
        let cache = self.photos_cache_dir();
        let known: HashSet<PhotoId> = self.photo_library.photo_ids().collect();
        self.catalog
            .photos()
            .filter(|p| !p.local && !p.deleted && p.copy_of.is_none() && !known.contains(&p.id))
            .filter(|p| p.origin.as_ref().is_none_or(|o| o.cloud.is_none()))
            .filter_map(|p| Some((p.id, PathBuf::from(p.kept_path()?))))
            .filter(|(_, path)| !path.starts_with(lightcraft_catalog::sync::PATH_PREFIX) && cache.as_ref().is_none_or(|c| !path.starts_with(c)))
            .filter(|(_, path)| path.is_file())
            .collect()
    }

    /// Photo `id` has its asset: its copy in this library is not needed any more. Removed when nothing here is made from it
    /// and the photo library says it holds as many bytes (`stored`; its motion too, when it says it has that); else it is one of the copies kept for a while
    /// ([`super::CACHE_DIR`]).
    fn photo_library_hand_over(&mut self, id: PhotoId, stored: Option<u64>, motion: bool) -> Result<()> {
        let Some(p) = self.catalog.photo(id).cloned() else { return Ok(()) };
        // (a photo developed through a stand-in goes on being developed from that)
        let (Source::File { path }, None) = (&p.source, &p.stand_in_for) else { return Ok(()) };
        let Some(originals) = self.library.as_ref().filter(|l| l.on_disk).map(|l| l.originals_dir()) else { return Ok(()) };
        // (a file of the person's own, referenced where it is, is theirs)
        if !super::inside(Path::new(path), &originals) {
            return Ok(());
        }
        let sharing: Vec<PhotoId> =
            self.catalog.photos().filter(|o| matches!(&o.source, Source::File { path: other } if other == path)).map(|o| o.id).collect();
        // (nor one that another photo goes on being developed from)
        if self.catalog.photos().any(|o| o.stand_in_for.as_deref().is_some_and(|raw| raw == path)) {
            return Ok(());
        }
        let whole = stored.is_some() && std::fs::metadata(path).ok().map(|m| m.len()) == stored;
        // (only a photo that counts as the photo library's is fetched again once its copy is gone)
        if whole && !p.is_edited() && sharing.len() == 1 && kept_in_photos(&p) {
            self.remove_own_file(Path::new(path), &self.copies_dirs(), id);
            if motion {
                self.detach_motion(id);
            }
            self.media.forget(id);
            return Ok(());
        }
        let root = self.photos_cache_dir().ok_or_else(|| EngineError::Other("needs a library saved on disk".into()))?;
        let dir = Organize::ByDay.folders(&p).into_iter().fold(root, |d, f| d.join(f));
        std::fs::create_dir_all(&dir).map_err(|e| EngineError::Other(format!("{}: {e}", dir.display())))?;
        let Some(to) = free_name(&dir, &p.file_name) else { return Ok(()) };
        let to_s = to.to_string_lossy().to_string();
        if let Err(e) = crate::rename::move_file(path, &to_s) {
            log::warn!("photo library: {}: {}", p.file_name, e.message);
            if !e.moved {
                return Ok(());
            }
        }
        let ops = sharing
            .iter()
            .filter_map(|id| self.catalog.photo(*id))
            .map(|o| Op::Relink {
                id: o.id,
                file_name: o.file_name.clone(),
                source: Source::File { path: to_s.clone() },
                format: None,
                kind: None,
                converted_from: None,
            })
            .collect();
        self.apply_system(Op::Batch { ops })?;
        sharing.iter().for_each(|id| self.media.forget(*id));
        self.keep_smart_preview(id);
        Ok(())
    }

    /// Another device's changes to a photo (`ops`), without what the photo library itself carries to this device: two
    /// roads for one favourite would have an older one overtake a newer.
    pub(crate) fn photo_library_carries(&self, id: PhotoId, ops: Vec<Op>) -> Vec<Op> {
        let (Some(p), Some((_, e))) = (self.catalog.photo(id).filter(|_| self.photo_library_home), self.photo_library.by_photo(id)) else {
            return ops;
        };
        let Some(agreed) = e.agreed.as_ref() else { return ops };
        ops.into_iter()
            .filter_map(|op| match op {
                Op::SetFlag { flag, .. } if flag != Flag::Reject && p.flag != Flag::Reject => None,
                Op::SetRating { .. } if agreed.rating.is_some() => None,
                Op::SetMeta { id, mut meta } => {
                    if agreed.caption.is_some() {
                        meta.caption.clone_from(&p.meta.caption);
                    }
                    if agreed.keywords.is_some() {
                        meta.keywords.clone_from(&p.meta.keywords);
                    }
                    (*meta != p.meta).then_some(Op::SetMeta { id, meta })
                }
                op => Some(op),
            })
            .collect()
    }

    /// Photo `id`'s edit came from another device, which keeps the photo library's up to date: it isn't written again.
    // ponytail: that device may have been told not to write it; this one then shows it as written
    pub(crate) fn photo_library_edit_came(&mut self, id: PhotoId) {
        if !self.photo_library_home {
            return;
        }
        self.note_wrote(id, None, false);
    }

    /// The photo library has photo `id`'s edit as it is now (`written`: only if it is still that one; `seen`:
    /// [`Wrote::seen`]).
    fn note_wrote(&mut self, id: PhotoId, written: Option<&str>, seen: bool) {
        let Some(p) = self.catalog.photo(id) else { return };
        let now = look(p);
        let wrote = match written {
            Some(w) if w != now => Some(Wrote { look: w.to_string(), edited: None, seen }),
            _ => p.is_edited().then(|| Wrote { look: now, edited: p.edited.clone(), seen }),
        };
        if let Some((asset, e)) = self.photo_library.by_photo(id).map(|(a, e)| (a.clone(), e.clone()))
            && e.wrote != wrote
        {
            self.photo_library.insert(&asset, Entry { wrote, ..e });
        }
    }

    /// A photo only looked at that had something to write, which is written now: forgotten, unless it is the one shown.
    fn photo_library_forget_settled(&mut self, asset: &str) {
        let Some(e) = self.photo_library.assets.get(asset).cloned() else { return };
        let id = PhotoId(e.id);
        if live(self, &e).is_some_and(|p| p.local)
            && self.selection.active != Some(id)
            && !self.selection.ids.contains(&id)
            && self.forgettable(id)
            && self.photo_library_settled(&e)
        {
            self.forget_opened(asset, &e);
        }
    }
}

/// The capture time photo `id` had before the step `inv` takes back, if the step changed it.
fn meta_captured_before(inv: &Op, id: PhotoId, depth: usize) -> Option<Option<String>> {
    match inv {
        Op::SetCaptured { id: of, captured } if *of == id => Some(captured.clone()),
        Op::Batch { ops } if depth < 32 => ops.iter().rev().find_map(|o| meta_captured_before(o, id, depth + 1)),
        _ => None,
    }
}

/// A name in `dir` no file has: `name`, else `IMG_1-1.JPG`, `IMG_1-2.JPG`…
fn free_name(dir: &Path, name: &str) -> Option<PathBuf> {
    let name = Path::new(name).file_name()?;
    let to = dir.join(name);
    if !to.exists() {
        return Some(to);
    }
    let stem = to.file_stem()?.to_string_lossy().to_string();
    let ext = to.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (1..10_000).map(|n| dir.join(format!("{stem}-{n}{ext}"))).find(|p| !p.exists())
}

// ---------------------------------------------------------------- commands

fn home(s: &Session) -> std::result::Result<(), String> {
    if s.photo_library_home { Ok(()) } else { Err("this library keeps its photos itself".into()) }
}

/// At home there, and no slider drag in progress (what comes waits until it ends, as a server's changes do).
fn home_and_idle(s: &Session) -> std::result::Result<(), String> {
    home(s)?;
    if s.interaction.is_some() { Err("a slider drag is in progress: try again when it ends".into()) } else { Ok(()) }
}

fn limit(p: &Value) -> usize {
    p.get("limit").and_then(Value::as_u64).map_or(LIMIT, |n| usize::try_from(n).unwrap_or(BATCH_MAX)).min(BATCH_MAX)
}

fn said(p: &Value, c: &str) -> Result<Vec<Said>> {
    let photos = p.get("photos").cloned().unwrap_or_else(|| json!([]));
    let photos: Vec<Said> = serde_json::from_value(photos).map_err(|e| bad(c, format!("`photos`: {e}")))?;
    if photos.len() > BATCH_MAX {
        return Err(bad(c, format!("at most {BATCH_MAX} photos at once")));
    }
    if photos.iter().any(|p| p.asset.is_empty() || p.asset.len() > MAX_ASSET) {
        return Err(bad(c, "each of `photos` needs its `asset`"));
    }
    Ok(photos)
}

fn state(s: &mut Session, p: &Value) -> Result<Value> {
    let limit = limit(p);
    let busy = s.interaction.as_ref().map(|i| i.photo);
    let (mut photos, mut edited, mut details, mut edits, mut unread) = (0usize, 0usize, Vec::new(), Vec::new(), Vec::new());
    for (asset, e) in s.photo_library.assets.iter().filter(|(_, e)| e.gone.is_none()) {
        let Some(p) = live(s, e) else { continue };
        photos += usize::from(!p.local);
        edited += usize::from(!p.local && edited_by_hand(p));
        if e.agreed.is_none() {
            unread.push(json!(asset));
        }
        // (mid-drag the catalog holds a preview)
        if busy == Some(p.id) {
            continue;
        }
        details.extend(details_due(p, asset, e));
        if let Some(revert) = edit_due(p, e) {
            edits.push(json!({"id": p.id.0, "asset": asset, "name": p.file_name, "look": look(p), "revert": revert}));
        }
    }
    let waiting = s.photo_library_outbox();
    let bytes: u64 = waiting.iter().filter_map(|(_, path)| std::fs::metadata(path).ok()).fold(0, |n, m| n.saturating_add(m.len()));
    let listed = |v: Vec<Value>| json!({"total": v.len(), "photos": v.into_iter().take(limit).collect::<Vec<_>>()});
    Ok(json!({
        "token": s.photo_library.token,
        "photos": photos,
        "edited": edited,
        "adding": {"total": waiting.len(), "bytes": bytes},
        "details": listed(details),
        "edits": listed(edits),
        "unread": listed(unread),
    }))
}

fn outbox(s: &mut Session, p: &Value) -> Result<Value> {
    let waiting = s.photo_library_outbox();
    let after = p.get("after").and_then(Value::as_u64).unwrap_or(0);
    let photos: Vec<Value> = waiting
        .iter()
        .filter(|(id, _)| id.0 > after)
        .take(limit(p))
        .filter_map(|(id, path)| {
            let p = s.catalog.photo(*id)?;
            let albums: Vec<&str> =
                s.catalog.albums().filter(|a| !a.folder && a.smart.is_none() && a.photos.contains(id)).map(|a| a.name.as_str()).collect();
            Some(json!({
                "id": id.0,
                "path": path.to_string_lossy(),
                "name": p.file_name,
                "video": p.kind == MediaKind::Video,
                "motion": s.motion_json(*id),
                "favorite": p.flag == Flag::Pick,
                "rating": p.rating,
                "caption": p.meta.caption.trim(),
                "keywords": leaves(&p.meta.keywords).into_values().collect::<Vec<_>>(),
                "hidden": p.hidden,
                "albums": albums,
                "bytes": std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            }))
        })
        .collect();
    Ok(json!({"total": waiting.len(), "photos": photos}))
}

fn filed(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "photoLibrary.filed";
    let id = id_param(p, C)?;
    let asset = asset_param(p, C)?.to_string();
    let photo = s.catalog.photo(id).ok_or(lightcraft_catalog::CatalogError::NoPhoto(id))?;
    if photo.local {
        return Err(bad(C, "this photo isn't in the library"));
    }
    // (said twice: the answer to the first time was lost)
    if s.photo_library.by_photo(id).is_some_and(|(a, _)| *a == asset) {
        return Ok(json!({"filed": true}));
    }
    if s.photo_library.has(id) || s.photo_library.assets.get(&asset).is_some_and(|e| live(s, e).is_some()) {
        return Err(bad(C, "the photo or the asset is known as another"));
    }
    let agreed = match p.get("details").filter(|d| d.is_object()) {
        Some(d) => {
            let said: Said = serde_json::from_value(d.clone()).map_err(|e| bad(C, format!("`details`: {e}")))?;
            let said = said.bounded();
            Some(Details { favorite: said.favorite.unwrap_or(false), rating: said.rating, caption: said.caption, keywords: said.keywords })
        }
        None => None,
    };
    // (of a photo the host's decoder developed, what the asset holds is its raw: the DNG may be made again)
    let raw = photo.converted_from.as_deref().filter(|c| photo.stand_in_for.is_some() && !c.hash.is_empty()).map(|c| c.hash.clone());
    let hash = raw.or_else(|| photo.content_hash.clone());
    let entry = Entry { id: id.0, hash, placed: true, cloud: cloud_param(p), filed: true, agreed, ..Default::default() };
    // (known before its copy is touched: nothing adds it to the photo library a second time)
    s.photo_library.insert(&asset, entry);
    s.save_photo_library();
    s.photo_library_hand_over(id, p.get("bytes").and_then(Value::as_u64), p.get("motion").and_then(Value::as_bool) == Some(true))?;
    Ok(json!({"filed": true}))
}

fn pull(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "photoLibrary.pull";
    let photos = said(p, C)?;
    let gone: Vec<String> =
        serde_json::from_value(p.get("gone").cloned().unwrap_or_else(|| json!([]))).map_err(|e| bad(C, format!("`gone`: {e}")))?;
    let token = str_param(p, "token").map(str::to_string);
    if token.as_ref().is_some_and(|t| t.len() > TOKEN_MAX) {
        return Err(bad(C, "`token` is too large"));
    }
    let assets: Vec<String> = photos.iter().map(|p| p.asset.clone()).collect();
    let changed: Vec<u64> = s.photo_library_take(photos)?.iter().map(|id| id.0).collect();
    let mut deleted = 0usize;
    for asset in &gone {
        deleted += usize::from(s.photo_library_deleted(asset)?);
    }
    if token.is_some() && token != s.photo_library.token {
        s.photo_library.token = token;
        s.photo_library.dirty = true;
    }
    let push: Vec<Value> = assets
        .iter()
        .filter_map(|a| {
            let e = s.photo_library.assets.get(a)?;
            details_due(live(s, e)?, a, e)
        })
        .collect();
    s.save_photo_library();
    Ok(json!({"changed": changed, "gone": deleted, "push": push}))
}

fn pushed(s: &mut Session, p: &Value) -> Result<Value> {
    for said in said(p, "photoLibrary.pushed")?.into_iter().map(Said::bounded) {
        let Some(e) = s.photo_library.assets.get(&said.asset).cloned() else { continue };
        let mut agreed = e.agreed.clone().unwrap_or_default();
        agreed.favorite = said.favorite.unwrap_or(agreed.favorite);
        agreed.rating = said.rating.or(agreed.rating);
        agreed.caption = said.caption.or(agreed.caption);
        agreed.keywords = said.keywords.or(agreed.keywords);
        s.photo_library.insert(&said.asset, Entry { agreed: Some(agreed), ..e });
        s.photo_library_forget_settled(&said.asset);
    }
    s.save_photo_library();
    Ok(json!({}))
}

fn wrote(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "photoLibrary.wrote";
    let id = id_param(p, C)?;
    let Some((asset, e)) = s.photo_library.by_photo(id).map(|(a, e)| (a.clone(), e.clone())) else {
        return Err(bad(C, "this photo has no asset"));
    };
    match str_param(p, "look").filter(|l| !l.is_empty() && l.len() <= 64) {
        Some(look) => s.note_wrote(id, Some(look), true),
        // (the original is back)
        None => s.photo_library.insert(&asset, Entry { wrote: None, ..e }),
    }
    s.photo_library_forget_settled(&asset);
    s.save_photo_library();
    Ok(json!({}))
}

fn adopt(s: &mut Session, p: &Value) -> Result<Value> {
    const C: &str = "photoLibrary.adopt";
    let id = id_param(p, C)?;
    let settings = p.get("settings").filter(|v| v.is_object()).ok_or_else(|| bad(C, "missing `settings`"))?;
    let photo = s.catalog.photo(id).ok_or(lightcraft_catalog::CatalogError::NoPhoto(id))?;
    let Some((_, e)) = s.photo_library.by_photo(id).filter(|_| !photo.deleted) else { return Ok(json!({"adopted": false})) };
    // (whole settings, which leave out what is at its default)
    let settings = lightcraft_develop::DevelopSettings::default().merged(settings).map_err(|e| bad(C, format!("`settings`: {e}")))?;
    let same = settings == *photo.develop;
    // (an edit of this library's own is never written over, only one the photo library had: that was changed there since)
    let agreed = !photo.is_edited() || (e.wrote.as_ref().is_some_and(|w| w.seen) && edit_due(photo, e).is_none());
    if same || !agreed {
        if same && e.wrote.is_some() {
            s.note_wrote(id, None, true);
            s.save_photo_library();
        }
        return Ok(json!({"adopted": false}));
    }
    let local = photo.local;
    let mut ops = Vec::new();
    if local {
        ops.push(Op::SetLocal { id, local: false });
    }
    ops.push(Op::SetDevelop { id, settings: std::sync::Arc::new(settings), label: LABEL.into(), edited: Some((s.clock)()) });
    s.apply_system(crate::sidecar::with_history(ops))?;
    s.note_wrote(id, None, true);
    s.save_photo_library();
    Ok(json!({"adopted": true}))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            read "photoLibrary.state",
            "Photo Library Status",
            [],
            None,
            "{limit?}: for a library whose photos live in the photo library (library.preferences {photoLibrary}), what it and the photo library have yet to tell each other: {token, photos, edited, adding: {total, bytes} (photoLibrary.outbox), details: {total, photos: [{id, asset, favorite?, rating?, caption?, keywords?}]} to write there (then photoLibrary.pushed), edits: {total, photos: [{id, asset, name, look, revert}]} to render there, or to revert (then photoLibrary.wrote), unread: {total, photos: [asset]} whose details were never pulled}",
            home,
            state
        ),
        cmd!(
            query "photoLibrary.outbox",
            "Photos to Add to the Photo Library",
            [],
            None,
            "{limit?, after?: id}: the library's photos the photo library doesn't have yet, by id: {total, photos: [{id, path, name, video, motion, favorite, rating, caption, keywords, hidden, albums, bytes}]}; the frontend makes an asset of each and answers photoLibrary.filed",
            home,
            outbox
        ),
        cmd!(
            query "photoLibrary.filed",
            "Added to the Photo Library",
            [],
            None,
            "{id, asset, cloud?, bytes?, motion?: bool, details?}: photo `id` is asset `asset` now, holding `bytes` bytes of original (and a Live Photo's `motion`) and saying `details` ({favorite, rating?, caption?, keywords?}); the library's own copy goes",
            home_and_idle,
            filed
        ),
        cmd!(
            query "photoLibrary.pull",
            "Take the Photo Library's Changes",
            [],
            None,
            "{photos?: [{asset, favorite, rating?, caption?, keywords?}] (a field left out can't be read there), gone?: [asset] deleted there, token?: text kept for the frontend}: what changed there since the two last agreed is taken, with no undo step; {changed: [id], gone: n, push: [{id, asset, …}] changed here and to write there}",
            home_and_idle,
            pull
        ),
        cmd!(
            query "photoLibrary.pushed",
            "Photo Library Has the Changes",
            [],
            None,
            "{photos: [{asset, favorite?, rating?, caption?, keywords?}]}: these were written to the photo library",
            home,
            pushed
        ),
        cmd!(
            query "photoLibrary.wrote",
            "Photo Library Has the Edit",
            [],
            None,
            "{id, look?}: the photo library has photo `id`'s edit, rendered with the settings photoLibrary.state named `look`; without one, its original is back there",
            home,
            wrote
        ),
        cmd!(
            query "photoLibrary.adopt",
            "Take the Photo Library's Edit",
            [],
            None,
            "{id, settings}: the develop settings found with the asset of photo `id` (as develop.get gave them, written there by another device or another program of the person's) are taken when the photo has no edit here, or the one the photo library had before; no undo step; {adopted}",
            home_and_idle,
            adopt
        ),
    ]
}

/// Why a library can't have its photos live in the photo library now.
pub(crate) fn refusal(s: &Session) -> Option<&'static str> {
    if s.library.as_ref().is_none_or(|l| !l.on_disk) {
        return Some("this needs a library saved on disk");
    }
    if s.server_linked() {
        return Some("this library syncs its photos with your server");
    }
    s.icloud_keeps_photos().then_some("this library keeps its photos in iCloud Drive: turn that off first")
}

/// The origin an imported photo gets in such a library: the photo library's, before it is even there, so that nothing
/// uploads it or puts it in iCloud Drive meanwhile.
pub(crate) fn origin(s: &Session) -> Option<lightcraft_catalog::Origin> {
    s.photo_library_home.then(|| s.new_origin(OriginKind::Photos, None)).flatten()
}
