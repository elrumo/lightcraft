//! Find Similar by what the photos show (`library.findSimilar`, `cmd/similar.rs`): the description vectors search by
//! description already worked out, compared with the searched photo's own. No model is loaded and no photo is read, so
//! a device that can't run the search model answers too: from the vectors other devices gave it, or through the
//! library's server, which has them (`GET /api/search/similar`).

use std::sync::Arc;

use lightcraft_catalog::PhotoId;
use lightcraft_vision::{Hit, Key};
use serde_json::Value;

use super::{IndexSpec, Shared, with_index};
use crate::Session;

/// Hits asked of this device's index for each photo wanted: it also holds photos that were deleted or are hidden.
const SPARE: usize = 4;

/// A place that can compare a photo's description vector with the library's others. Found with the session
/// ([`Session::vision_near`]), asked without it ([`Near::ask`]).
pub(crate) struct Near(Place);

enum Place {
    /// This device's index, which has the photo's vector.
    Here { shared: Arc<Shared>, spec: IndexSpec, key: Key, limit: usize },
    /// The library's server.
    #[cfg(not(target_arch = "wasm32"))]
    Server(crate::cloud_sync::Task),
}

/// The photos most like one, best first.
pub(crate) struct Alike {
    hits: Hits,
    /// `local` or `server`.
    pub source: &'static str,
}

enum Hits {
    /// By content: every photo with it is one.
    Contents(Vec<Hit>),
    Photos {
        found: Vec<(PhotoId, f32)>,
        compared: usize,
    },
}

impl Near {
    /// This device's own vectors, which have the photo's: asking them can only fail on a damaged file.
    pub(crate) fn is_here(&self) -> bool {
        matches!(self.0, Place::Here { .. })
    }

    /// The photos most like the one asked for, or why they can't be had here (the server doesn't answer, or has no
    /// vector of the photo). Blocks (a request to the server): for a worker thread.
    pub(crate) fn ask(self) -> Result<Alike, String> {
        match self.0 {
            Place::Here { shared, spec, key, limit } => {
                let hits = with_index(&shared, &spec, |ix| {
                    let vector = ix.vector(&key).ok_or(NOT_DESCRIBED)?;
                    ix.search(&vector, limit.saturating_mul(SPARE)).map_err(|e| e.to_string())
                })??;
                Ok(Alike { hits: Hits::Contents(hits), source: "local" })
            }
            #[cfg(not(target_arch = "wasm32"))]
            Place::Server(task) => {
                let done = crate::cloud_sync::run(&task);
                if !done.ok() {
                    return Err(super::server::why(&done));
                }
                answer(&done.body)
            }
        }
    }
}

const NOT_DESCRIBED: &str = "this photo hasn't been described for search yet";

/// The server's answer: `{described, ids, scores, indexed}`.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
fn answer(body: &str) -> Result<Alike, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("the server's answer isn't what was expected: {e}"))?;
    if v["described"].as_bool() == Some(false) {
        return Err(NOT_DESCRIBED.into());
    }
    let ids = v["ids"].as_array().ok_or("the server's answer has no photos")?;
    let scores = v["scores"].as_array().map(Vec::as_slice).unwrap_or_default();
    let found = ids.iter().zip(scores).filter_map(|(id, score)| Some((PhotoId(id.as_u64()?), score.as_f64()? as f32))).collect();
    let compared = v["indexed"].as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
    Ok(Alike { hits: Hits::Photos { found, compared }, source: "server" })
}

impl Session {
    /// Where the description vectors can say which photos are like `id`, the places to try in order. The rule is
    /// search by description's: this device's own vectors when they cover the library (or the person keeps searches on
    /// the device), else the server's, else this device's when it has described at least half of the library's photos:
    /// with fewer, the answer would leave most of the library out (`any`: then too).
    pub(crate) fn vision_near(&mut self, id: PhotoId, limit: usize, any: bool) -> Vec<Near> {
        let here = self.vision_near_here(id, limit);
        let (covers, half) = here.as_ref().map_or((false, false), |(_, n, total)| (n >= total, n.saturating_mul(2) >= *total));
        let here = here.map(|(near, ..)| near);
        if here.is_some() && (covers || self.vision.local_only) {
            return here.into_iter().collect();
        }
        // (a device set to search on its own never asks the server)
        let server = if self.vision.local_only { None } else { self.vision_near_server(id, limit) };
        server.into_iter().chain(here.filter(|_| half || any)).collect()
    }

    /// This device's vectors, when they have the photo's; how many of the library's contents they have, and of how many.
    fn vision_near_here(&self, id: PhotoId, limit: usize) -> Option<(Near, usize, usize)> {
        let (model, dim) = self.vision.spec_only().ok()?;
        let spec = IndexSpec { path: self.vision_index_path(&model), model, dim };
        // (looking must not make an empty index where there is none)
        let exists = match &spec.path {
            Some(path) => path.is_file(),
            None => self.vision.shared.opened.load(std::sync::atomic::Ordering::Relaxed),
        };
        if !exists {
            return None;
        }
        let key = Key::of(&crate::media::content_key(self.catalog.photo(id)?));
        let keys = self.vision_keys_shown();
        let described =
            with_index(&self.vision.shared, &spec, |ix| ix.contains(&key).then(|| keys.keys().filter(|k| ix.contains(k)).count())).ok().flatten()?;
        Some((Near(Place::Here { shared: self.vision.shared.clone(), spec, key, limit }), described, keys.len()))
    }

    /// The library's server, when it says it can compare photos and has described some.
    #[cfg(not(target_arch = "wasm32"))]
    fn vision_near_server(&mut self, id: PhotoId, limit: usize) -> Option<Near> {
        if !self.vision_signed_in() || !self.vision.remote.finds_similar() {
            return None;
        }
        let st = self.sync.as_mut()?;
        let path = format!("/api/search/similar?id={}&limit={limit}", id.0);
        Some(Near(Place::Server(st.http("GET", &path, crate::cloud_sync::Body::Empty, None))))
    }

    /// A browser's requests go out with its frames, not from here: it compares the photos itself.
    #[cfg(target_arch = "wasm32")]
    fn vision_near_server(&mut self, _id: PhotoId, _limit: usize) -> Option<Near> {
        None
    }

    /// `alike` as photos of this library (every copy of a content; not the hidden ones, unless they are shown), best
    /// first, and how many contents were compared.
    pub(crate) fn vision_alike(&self, alike: &Alike) -> (Vec<(PhotoId, f32)>, usize) {
        let keys = self.vision_keys_shown();
        match &alike.hits {
            Hits::Contents(hits) => {
                let found = hits.iter().flat_map(|h| keys.get(&h.key).into_iter().flatten().map(|id| (*id, h.score))).collect();
                let compared = self.vision.spec_only().ok().and_then(|(model, dim)| {
                    let spec = IndexSpec { path: self.vision_index_path(&model), model, dim };
                    with_index(&self.vision.shared, &spec, |ix| keys.keys().filter(|k| ix.contains(k)).count()).ok()
                });
                (found, compared.unwrap_or(hits.len()))
            }
            Hits::Photos { found, compared } => {
                let shown: std::collections::HashSet<PhotoId> = keys.into_values().flatten().collect();
                // (a photo another device added that this one hasn't pulled yet isn't shown)
                (found.iter().filter(|(id, _)| shown.contains(id)).copied().collect(), *compared)
            }
        }
    }

    /// An answer of a description search still on its way is out of date: the view shows something else now.
    pub(crate) fn vision_drop_searches(&mut self) {
        self.vision.search_seq += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_servers_answer_is_read_or_refused() {
        let a = answer(r#"{"described": true, "ids": [3, 1, "x"], "scores": [1.0, 0.75, 0.5], "indexed": 9}"#).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(a.source, "server");
        let Hits::Photos { found, compared } = a.hits else { panic!("photos") };
        assert_eq!((found, compared), (vec![(PhotoId(3), 1.0), (PhotoId(1), 0.75)], 9));
        for bad in ["", "[]", r#"{"described": false, "ids": []}"#, r#"{"described": true}"#] {
            assert!(answer(bad).is_err(), "{bad}");
        }
    }
}
