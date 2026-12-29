//! What was found in the photos that travel ([`super::photos`], the Photos library's): their faces, the words in
//! them, their description vectors and sensitive-content scores, one `analysis` record per photo (by its content key,
//! beside its `edit` record). The parts themselves, and how a device keeps another's, are the vision module's
//! (`crate::vision::portable`); here is how the records move.
//!
//! - **Only filling in.** A device sends a photo's record when it has a part the cloud's record lacks (the cloud has
//!   none, or fewer parts), and takes the parts it lacks from one that comes. What it found itself always stays, so
//!   two devices that both worked a photo out never send it back and forth.
//! - **Never deleted for a photo that still travels**: a device that has nothing of a photo yet leaves the cloud's
//!   record for the others. It goes with the photo's `edit` record.
//! - **A raw shown from a DNG developed here** travels by the raw, as its `edit` record does, while the indexes here have
//!   what was found in the DNG: the key is translated both ways ([`index_key`]).
//! - **Rechecked** when the search indexes grow (a photo worked out here) and for photos that start to travel.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::{EDIT, ICloud, Mine, record_name};
use crate::Session;

/// What was found in a photo.
pub const ANALYSIS: &str = "analysis";

/// The key under which this device's indexes have what was found in the picture whose records go by `key`.
pub(super) fn index_key(s: &Session, ic: &ICloud, key: &str) -> String {
    let photo = ic.photo_of.get(&record_name(EDIT, key)).and_then(|id| s.catalog.photo(*id)).filter(|p| p.stand_in_for.is_some());
    photo.and_then(|p| lightcraft_catalog::sync::content_key(p)).unwrap_or_else(|| key.to_string())
}

/// What this device found in the pictures whose records go by `keys`, by those keys ([`Session::analysis_data`]).
pub(super) fn data(s: &Session, ic: &ICloud, keys: &[String]) -> HashMap<String, Value> {
    let here: Vec<String> = keys.iter().map(|k| index_key(s, ic, k)).collect();
    let found = s.analysis_data(&here);
    keys.iter().zip(here).filter_map(|(key, here)| Some((key.clone(), found.get(&here)?.clone()))).collect()
}

/// Bring this device's analysis records up to date with the photos that travel (`ic` is out of the session).
pub(super) fn refresh(s: &Session, ic: &mut ICloud) {
    let keys: Vec<String> = ic.ours.values().filter(|m| m.kind == EDIT).map(|m| m.key.clone()).collect();
    let names: HashSet<String> = keys.iter().map(|k| record_name(ANALYSIS, k)).collect();
    ic.ours.retain(|n, m| m.kind != ANALYSIS || names.contains(n));
    let sizes = s.analysis_sizes();
    let all = ic.analysis_seen != Some(sizes);
    // (a photo with nothing found yet is looked at again each time: a few lookups in each index)
    let check: Vec<String> = keys.into_iter().filter(|k| all || !ic.ours.contains_key(&record_name(ANALYSIS, k))).collect();
    if !check.is_empty() {
        let here: Vec<String> = check.iter().map(|k| index_key(s, ic, k)).collect();
        let found = s.analysis_parts(&here);
        for (key, here) in check.into_iter().zip(here) {
            let parts = found.get(&here).copied().unwrap_or(0);
            let name = record_name(ANALYSIS, &key);
            if parts == 0 {
                ic.ours.remove(&name);
            } else {
                ic.ours.insert(name, Mine { kind: ANALYSIS.to_string(), key, hash: format!("parts:{parts}"), parts });
            }
        }
    }
    ic.analysis_seen = Some(sizes);
}
