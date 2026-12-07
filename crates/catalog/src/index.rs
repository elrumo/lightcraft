//! Lookups derived from the catalog's own data, so questions asked once per photo of a big library
//! don't scan a list each time: which stack a photo is in, whether a regular album holds it.
//!
//! They are never saved (the on-disk format is unchanged). Each is built on first use from what
//! the catalog holds, so a catalog read from a snapshot, replayed from the journal or cloned starts
//! without them and builds them when asked. Once built, [`crate::Catalog::apply`] keeps them up to
//! date: the ops that change stacks or album photos (`AddStack`, `RemoveStack`, `SetStack`,
//! `AddAlbum`, `RemoveAlbum`, `SetAlbumPhotos`) update them as they apply, inverses and the
//! rollback of a failed batch included, as those are ops too.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::OnceLock;

use crate::{AlbumId, Catalog, PhotoId, StackId};

/// A hasher for ids: one multiply (the default one is built to resist attackers, which ids are not, and
/// hashing every photo of a big library twice over was a tenth of a second).
#[derive(Default)]
pub(crate) struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.write_u64(u64::from(*b));
        }
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

pub(crate) type ById<V> = HashMap<PhotoId, V, BuildHasherDefault<IdHasher>>;

#[derive(Default)]
pub(crate) struct Indexes {
    /// Photo → the stack it is in; `None` when the catalog was read with a photo in two stacks
    /// (only a hand-edited file can hold that: ops refuse it), where a scan says which one counts.
    stacks: OnceLock<Option<ById<StackId>>>,
    /// Album → its photos (regular albums; a smart album's list is empty).
    albums: OnceLock<HashMap<AlbumId, HashSet<PhotoId>>>,
    /// What hidden and left-out albums keep out of sight; forgotten by every op that adds, removes, moves, fills,
    /// hides or leaves out an album, and built again when next asked.
    veils: OnceLock<Veils>,
}

/// What hidden albums and albums left out of All Photos ([`crate::Album::hidden`], [`crate::Album::left_out`])
/// keep out of sight, worked out from the albums alone (no photo is looked at).
#[derive(Debug, Default)]
pub(crate) struct Veils {
    /// The albums and folders under Hidden: hidden themselves or inside a hidden folder.
    pub(crate) hidden_albums: HashSet<AlbumId>,
    /// The photos of the regular albums among them.
    pub(crate) hidden: HashSet<PhotoId, BuildHasherDefault<IdHasher>>,
    /// The photos of regular albums left out of All Photos, themselves or by a folder above them.
    pub(crate) left_out: HashSet<PhotoId, BuildHasherDefault<IdHasher>>,
}

/// A copy builds its own when asked (copies are made to be saved, not queried).
impl Clone for Indexes {
    fn clone(&self) -> Self {
        Indexes::default()
    }
}

/// Derived from the rest of the catalog: two catalogs with the same data are equal whatever was
/// built.
impl PartialEq for Indexes {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for Indexes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let stacks = self.stacks.get().map(|m| m.as_ref().map(|m| m.len()));
        f.debug_struct("Indexes")
            .field("stacks", &stacks)
            .field("albums", &self.albums.get().map(HashMap::len))
            .field("veils", &self.veils.get())
            .finish()
    }
}

impl Indexes {
    /// Stack `id` held `old` and holds `new` now (empty: it was added, or is gone).
    pub(crate) fn stack_changed(&mut self, id: StackId, old: &[PhotoId], new: &[PhotoId]) {
        let Some(Some(m)) = self.stacks.get_mut() else { return };
        for p in old {
            if m.get(p) == Some(&id) {
                m.remove(p);
            }
        }
        for p in new {
            m.insert(*p, id);
        }
    }

    /// An album was added, removed, moved, filled, hidden or left out: what albums veil is worked out again when asked.
    pub(crate) fn forget_veils(&mut self) {
        self.veils = OnceLock::new();
    }

    /// Album `id` holds `photos` now (`None`: it is gone).
    pub(crate) fn album_changed(&mut self, id: AlbumId, photos: Option<&[PhotoId]>) {
        let Some(m) = self.albums.get_mut() else { return };
        match photos {
            Some(photos) => {
                m.insert(id, photos.iter().copied().collect());
            }
            None => {
                m.remove(&id);
            }
        }
    }
}

impl Catalog {
    /// The stack photo `photo` is in, by the index (built on first use).
    pub(crate) fn stack_id_of(&self, photo: PhotoId) -> Option<StackId> {
        let m = self.index.stacks.get_or_init(|| {
            let mut m = ById::default();
            for s in self.stacks.values() {
                for p in &s.photos {
                    if m.insert(*p, s.id).is_some_and(|other| other != s.id) {
                        return None;
                    }
                }
            }
            Some(m)
        });
        match m {
            Some(m) => m.get(&photo).copied(),
            // in id order, the first stack listing the photo has it
            None => self.stacks.values().find(|s| s.photos.contains(&photo)).map(|s| s.id),
        }
    }

    /// What hidden and left-out albums keep out of sight, by the index (built on first use: a walk up from each album
    /// to the top of its folders, and the photos of the albums veiled; nothing at all when no album is).
    pub(crate) fn veils(&self) -> &Veils {
        self.index.veils.get_or_init(|| {
            let mut v = Veils::default();
            if !self.albums.values().any(|a| a.hidden || a.left_out) {
                return v;
            }
            for a in self.albums.values() {
                // itself and the folders above it (bounded: a loop in a damaged catalog ends)
                let (mut hidden, mut left_out) = (false, false);
                let mut cur = Some(a);
                let mut steps = 0usize;
                while let Some(c) = cur {
                    hidden |= c.hidden;
                    left_out |= c.left_out;
                    steps += 1;
                    if (hidden && left_out) || steps > self.albums.len() {
                        break;
                    }
                    cur = c.parent.and_then(|p| self.albums.get(&p));
                }
                if hidden {
                    v.hidden_albums.insert(a.id);
                }
                // (a folder holds no photos, and a smart album's follow its rules: neither veils any)
                if a.folder || a.smart.is_some() {
                    continue;
                }
                if hidden {
                    v.hidden.extend(a.photos.iter().copied());
                }
                if left_out {
                    v.left_out.extend(a.photos.iter().copied());
                }
            }
            v
        })
    }

    /// Whether album `album`'s own list holds `photo`, by the index (built on first use).
    pub(crate) fn album_lists(&self, album: AlbumId, photo: PhotoId) -> bool {
        let m = self.index.albums.get_or_init(|| self.albums.values().map(|a| (a.id, a.photos.iter().copied().collect())).collect());
        m.get(&album).is_some_and(|s| s.contains(&photo))
    }
}
