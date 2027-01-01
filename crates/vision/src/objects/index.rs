//! What was found in each photo, as an [`super::ObjectEngine`] found it: one record per photo in an append-only file
//! (the same kind of store as the search vectors, the faces and the sensitive scores), for the questions a filter asks:
//! does it show a dog, at least two people, no car?
//!
//! A record keeps no boxes, only each class's count and how sure the detector was of its best one: enough for the
//! filter, small enough (64 bytes a photo) to hold in memory and to send a phone.

use std::collections::HashMap;
use std::path::Path;

use super::{CLASSES, Detection, SCORE_FLOOR, SCORE_MIN};
use crate::index::Import;
use crate::store::{Error, HEADER_LEN, KEY_LEN, Key, RecordFile, Spec};

/// Kinds of things kept for a photo at most: the surest ones.
pub const KINDS_MAX: usize = 16;
/// Bytes of a record: the key, then a slot (class + 1, count, surest score) for each kind; an unused slot is zeros.
pub const REC_LEN: usize = KEY_LEN + KINDS_MAX * SLOT;
const SLOT: usize = 3;

/// One kind of thing in a photo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kind {
    /// Its place in [`CLASSES`].
    pub class: u8,
    /// How many there are that the detector is sure enough of ([`SCORE_MIN`]); 0: it only suspects one.
    pub count: u8,
    /// How sure it is of the surest one, 0 to 255.
    pub best: u8,
}

/// What a photo shows, by kind, surest first.
pub type Kinds = Vec<Kind>;

/// The kinds of things in a photo's `found`.
pub fn kinds_of(found: &[Detection]) -> Kinds {
    let mut kinds: Kinds = Vec::new();
    for d in found {
        if usize::from(d.class) >= CLASSES.len() || d.score.is_nan() || d.score < SCORE_FLOOR {
            continue;
        }
        let best = (d.score.clamp(0.0, 1.0) * 255.0).round() as u8;
        let sure = u8::from(d.score >= SCORE_MIN);
        match kinds.iter_mut().find(|k| k.class == d.class) {
            Some(k) => {
                k.count = k.count.saturating_add(sure);
                k.best = k.best.max(best);
            }
            None => kinds.push(Kind { class: d.class, count: sure, best }),
        }
    }
    kinds.sort_by_key(|k| (std::cmp::Reverse(k.best), k.class));
    kinds.truncate(KINDS_MAX);
    kinds
}

fn spec(engine: &str) -> Spec<'_> {
    Spec { model: engine, dim: KINDS_MAX, rec_len: REC_LEN }
}

fn record(key: &Key, kinds: &[Kind]) -> Vec<u8> {
    let mut rec = Vec::with_capacity(REC_LEN);
    rec.extend_from_slice(&key.0);
    for k in kinds.iter().take(KINDS_MAX) {
        rec.extend_from_slice(&[k.class.saturating_add(1), k.count, k.best]);
    }
    rec.resize(REC_LEN, 0);
    rec
}

/// A record's photo and kinds; `None` when a slot names no class there is or one twice (a damaged or hostile record).
fn read(rec: &[u8]) -> Option<(Key, Kinds)> {
    let key = Key::read(rec)?;
    let mut kinds: Kinds = Vec::new();
    for &[class, count, best] in rec.get(KEY_LEN..REC_LEN)?.as_chunks::<SLOT>().0 {
        let Some(class) = class.checked_sub(1) else { continue };
        if usize::from(class) >= CLASSES.len() || kinds.iter().any(|k| k.class == class) {
            return None;
        }
        kinds.push(Kind { class, count, best });
    }
    Some((key, kinds))
}

/// Everything found in every photo looked at.
#[derive(Debug, Default)]
pub struct ObjectIndex {
    /// `None`: in memory only.
    file: Option<RecordFile>,
    photos: HashMap<Key, Kinds>,
    /// Bumped by every change (callers cache what they derive from it).
    revision: u64,
    engine: String,
}

impl ObjectIndex {
    /// In memory only, for what `engine` finds.
    pub fn in_memory(engine: &str) -> ObjectIndex {
        ObjectIndex { engine: engine.to_string(), ..ObjectIndex::default() }
    }

    /// Opens (or creates) what `engine` found at `path`. A file of another engine is an error.
    pub fn open(path: &Path, engine: &str) -> Result<ObjectIndex, Error> {
        let mut photos = HashMap::new();
        let file = RecordFile::open(path, &spec(engine), |rec| {
            // (a later record of a photo replaces an earlier one)
            if let Some((key, kinds)) = read(rec) {
                photos.insert(key, kinds);
            }
        })?;
        Ok(ObjectIndex { file: Some(file), photos, revision: 0, engine: engine.to_string() })
    }

    /// The photos looked at, whether or not anything was found in them.
    pub fn len(&self) -> usize {
        self.photos.len()
    }
    pub fn is_empty(&self) -> bool {
        self.photos.is_empty()
    }
    pub fn engine(&self) -> &str {
        &self.engine
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn contains(&self, key: &Key) -> bool {
        self.photos.contains_key(key)
    }
    pub fn keys(&self) -> impl Iterator<Item = Key> + '_ {
        self.photos.keys().copied()
    }
    /// What was found in a photo, surest first; `None`: it hasn't been looked at.
    pub fn kinds(&self, key: &Key) -> Option<&[Kind]> {
        self.photos.get(key).map(Vec::as_slice)
    }

    /// Keep `kinds` for `key` (written to the file first: a failed write keeps nothing).
    pub fn insert(&mut self, key: Key, kinds: Kinds) -> Result<(), Error> {
        let rec = record(&key, &kinds);
        let Some((_, kinds)) = read(&rec) else { return Err(Error::Invalid("the things in a photo")) };
        if let Some(file) = self.file.as_mut() {
            file.append(&rec)?;
        }
        self.photos.insert(key, kinds);
        self.revision += 1;
        Ok(())
    }

    /// A file's worth of records (header first) for the photos `skip` doesn't name, at most `max` of them.
    /// [`ObjectIndex::import`] reads it back.
    pub fn export(&self, skip: impl Fn(&Key) -> bool, max: usize) -> Vec<u8> {
        let mut out = spec(&self.engine).header().to_vec();
        let mut photos: Vec<(&Key, &Kinds)> = self.photos.iter().filter(|(k, _)| !skip(k)).collect();
        photos.sort_by_key(|(k, _)| k.0);
        for (key, kinds) in photos.into_iter().take(max) {
            out.extend_from_slice(&record(key, kinds));
        }
        out
    }

    /// Adds the records of an [`ObjectIndex::export`] for the photos `allow` accepts, skipping those already looked at.
    /// All or nothing: another engine's header, a truncated body or one impossible record rejects the whole thing.
    pub fn import(&mut self, bytes: &[u8], allow: impl Fn(&Key) -> bool) -> Result<Import, Error> {
        spec(&self.engine).check_header(bytes)?;
        let body = bytes.get(HEADER_LEN..).ok_or(Error::Format("short header"))?;
        if !body.len().is_multiple_of(REC_LEN) {
            return Err(Error::Format("truncated record"));
        }
        let mut fresh: HashMap<Key, Kinds> = HashMap::new();
        let mut out = Import::default();
        for rec in body.as_chunks::<REC_LEN>().0 {
            let (key, kinds) = read(rec).ok_or(Error::Format("a thing that isn't one"))?;
            if self.photos.contains_key(&key) || !allow(&key) || fresh.contains_key(&key) {
                out.skipped += 1;
            } else {
                fresh.insert(key, kinds);
            }
        }
        for (key, kinds) in fresh {
            self.insert(key, kinds)?;
            out.added += 1;
        }
        Ok(out)
    }

    /// Forget everything found.
    pub fn clear(&mut self) -> Result<(), Error> {
        if let Some(file) = self.file.as_mut() {
            file.truncate()?;
        }
        self.photos.clear();
        self.revision += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> Key {
        Key([n; KEY_LEN])
    }
    fn found(things: &[(u8, f32)]) -> Kinds {
        kinds_of(&things.iter().map(|&(class, score)| Detection { class, score, rect: [0.0, 0.0, 1.0, 1.0] }).collect::<Vec<_>>())
    }

    #[test]
    fn things_are_counted_by_kind_surest_first() {
        let kinds = found(&[(0, 0.5), (16, 0.9), (0, 0.8), (0, 0.2), (2, 0.2), (7, 0.1), (200, 0.9), (1, f32::NAN)]);
        let seen: Vec<(u8, u8)> = kinds.iter().map(|k| (k.class, k.count)).collect();
        // (a third person it isn't sure of is not counted; a car it only suspects is kept as none for sure)
        assert_eq!(seen, [(16, 1), (0, 2), (2, 0)]);
        // more of a kind than a byte holds, and more kinds than are kept
        assert_eq!(found(&vec![(0, 0.9); 300])[0].count, 255);
        let many: Vec<(u8, f32)> = (0..40u8).map(|c| (c, 0.4 + f32::from(c) / 100.0)).collect();
        let kinds = found(&many);
        assert_eq!((kinds.len(), kinds[0].class, kinds[KINDS_MAX - 1].class), (KINDS_MAX, 39, 24));
    }

    #[test]
    fn what_was_found_comes_back_from_the_file_and_from_another_device() {
        let dir = std::env::temp_dir().join(format!("lc-object-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("objects.bin");
        let mut ix = ObjectIndex::open(&path, "e").unwrap();
        ix.insert(key(1), found(&[(16, 0.9)])).unwrap();
        ix.insert(key(2), found(&[])).unwrap();
        ix.insert(key(1), found(&[(16, 0.9), (16, 0.8)])).unwrap();
        drop(ix);
        let ix = ObjectIndex::open(&path, "e").unwrap();
        assert_eq!((ix.len(), ix.kinds(&key(1)).unwrap()[0].count, ix.kinds(&key(2)), ix.kinds(&key(3))), (2, 2, Some(&[][..]), None));
        assert!(matches!(ObjectIndex::open(&path, "another"), Err(Error::Mismatch { .. })));

        let bytes = ix.export(|_| false, 10);
        let mut there = ObjectIndex::in_memory("e");
        there.insert(key(2), found(&[(0, 0.9)])).unwrap();
        let r = there.import(&bytes, |_| true).unwrap();
        assert_eq!((r.added, r.skipped, there.kinds(&key(2)).unwrap().len()), (1, 1, 1), "what it knows itself stays");
        assert_eq!(ix.export(|k| *k == key(1), 10).len(), HEADER_LEN + REC_LEN);
        drop(ix);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_or_foreign_export_adds_nothing() {
        let mut ix = ObjectIndex::in_memory("e");
        ix.insert(key(1), found(&[(16, 0.9)])).unwrap();
        ix.insert(key(2), found(&[(3, 0.9), (4, 0.8)])).unwrap();
        let good = ix.export(|_| false, 10);
        let mut there = ObjectIndex::in_memory("e");
        let second = HEADER_LEN + REC_LEN + KEY_LEN;
        let with = |at: usize, v: u8| {
            let mut b = good.clone();
            b[at] = v;
            b
        };
        // (a class there is none of, and one named twice)
        for bad in [&good[..good.len() - 1], &good[..3], &[], &with(second, 250), &with(second + SLOT, 4)] {
            assert!(there.import(bad, |_| true).is_err());
        }
        assert!(there.is_empty());
        assert!(ObjectIndex::in_memory("another").import(&good, |_| true).is_err());
        assert_eq!(there.import(&good, |k| *k == key(1)).unwrap().added, 1);
    }
}
