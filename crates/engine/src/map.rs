//! The map: where the visible photos were taken, grouped into markers, and a photo's place in words.
//!
//! The UI draws the markers itself (it keeps the viewport); this module is what both it and the
//! `map.*` commands (CLI, MCP, control channel) ask: *which photos have a position*, *how do they
//! group at this zoom*, *where is this photo*, *what route do the photos suggest*.
//!
//! It also holds the raster map below the UI: Web Mercator maths ([`mercator`]), tile sources ([`source`]), the
//! on-disk tile cache ([`cache`]) and the tile fetch queue ([`service`]), plus the map's state in
//! the session ([`MapState`]), with the saved locations ([`crate::locations`]) and the location
//! filter.
//!
//! Nothing touches the network until a map view asks for tiles: the service is created on first
//! use ([`Session::map_tiles`]) and only fetches the tiles of the views it is shown, following the
//! OpenStreetMap tile usage policy (`docs/map.md`). A session has no cache folder and never goes
//! online until the host asks ([`Session::with_default_map_cache`]), so tests stay hermetic. The offline source
//! starts no service at all. Commands: `map.tileSource`, `map.providers`, `map.cacheInfo`,
//! `map.clearCache`, `map.setEsriKey` (`cmd/map.rs`).
//!
//! The tile core (mercator, source validation, cache, service) is ported from PR #797
//! (Jason Baldwin), moved from its own crate into the engine.

pub mod cache;
pub mod cluster;
mod http_date;
pub mod mercator;
pub mod service;
pub mod source;
pub mod track;

#[cfg(test)]
mod tests_cluster;
#[cfg(test)]
mod tests_mercator;
#[cfg(test)]
mod tests_service;
#[cfg(test)]
mod tests_track;

use std::path::PathBuf;

use lightcraft_catalog::{Catalog, Flag, Photo, PhotoId};
use lightcraft_geo::cluster as geo_cluster;
use lightcraft_geo::cluster::Point;
use lightcraft_geo::geodesy::unproject;
use lightcraft_geo::route::{Fix, Routes};
use lightcraft_geo::{Gazetteer, PlaceName};
use lightcraft_meta::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Session;
pub use cache::{CacheInfo, DEFAULT_CACHE_BYTES, TileCache, TileMeta};
pub use cluster::{CLUSTER_CELL, Cluster, MapPoint};
pub use mercator::{Bounds, MAX_LATITUDE, MAX_ZOOM, TILE_SIZE, TileKey, Viewport, VisibleTile, fit_bounds, from_gps};
pub use service::{HttpResponse, ServiceStats, TileEvent, TileImage, TileService, Transport, TransportError};
pub use source::{Crop, OSM_ATTRIBUTION, OSM_TILE_URL, TileSource, USER_AGENT};
pub use track::TrackShape;

/// What went wrong in the map core.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MapError {
    /// A tile source setting that can't be used (template, id, attribution, zoom).
    #[error("tile source: {0}")]
    InvalidSource(String),
    /// A cache file or folder problem (disk full, permissions…).
    #[error("map tile cache: {0}")]
    Io(String),
    /// A tile that isn't a usable image.
    #[error("map tile: {0}")]
    BadTile(String),
}

/// Seconds since the Unix epoch, now (0 if the clock is before 1970).
pub(crate) fn now_secs() -> i64 {
    web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH).map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX)).unwrap_or(0)
}

/// Where to get an ArcGIS API key, for messages.
pub const ESRI_KEY_HELP: &str =
    "the Esri layers need your own ArcGIS Location Platform API key (Settings → Map; a free one is at https://location.arcgis.com)";

/// Longest API key accepted (Esri's keys are a few hundred characters).
const MAX_KEY: usize = 2048;
/// Shortest API key accepted.
const MIN_KEY: usize = 20;
/// The file in the config folder that keeps the key (`docs/map.md`).
pub const KEY_FILE: &str = "map-keys.json";

/// The user's ArcGIS API key: a secret. Its `Debug` hides it, and nothing in the engine prints,
/// logs, caches by or reports it; only the tile service puts it in a request to Esri's host.
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl std::fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiKey(hidden)")
    }
}

impl ApiKey {
    /// The key, checked for shape only (no network call): 20–2048 characters of `A–Z a–z 0–9 . _ -`
    /// after trimming. The error never repeats the key.
    pub fn parse(text: &str) -> Result<ApiKey, String> {
        let k = text.trim();
        let ok_chars = k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if !ok_chars || k.len() < MIN_KEY || k.len() > MAX_KEY {
            return Err(format!(
                "that doesn't look like an ArcGIS API key: it should be {MIN_KEY}–{MAX_KEY} characters of letters, digits, '.', '_' or '-'"
            ));
        }
        Ok(ApiKey(k.to_string()))
    }

    /// The key itself (for the request URL only).
    pub(crate) fn secret(&self) -> &str {
        &self.0
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeyFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    esri_api_key: Option<String>,
}

/// The map's state in the session (see the module docs).
#[derive(Debug)]
pub struct MapState {
    /// The tile source the user chose, saved in prefs.json as it is. An Esri source without a key is
    /// kept here (never overwritten) but not used: see [`MapState::effective_source`].
    source: TileSource,
    /// The user's ArcGIS API key: the Esri layers are offered and fetched only with one.
    esri_key: Option<ApiKey>,
    /// Where the key is kept (`<config>/map-keys.json`); `None`: memory only (tests, the web).
    pub key_file: Option<PathBuf>,
    /// The tile cache folder (`<cache>/maptiles`, one folder per source inside); `None` = tiles
    /// are kept in memory only (tests, the web).
    pub cache_root: Option<PathBuf>,
    /// Size cap of the tile cache, all sources together.
    pub cache_bytes: u64,
    /// Tiles may be fetched from the network. Off until the host asks
    /// ([`Session::with_default_map_cache`]), so tests and sessions without one never go online.
    pub online: bool,
    service: Option<TileService>,
    /// The library's saved locations (`locations.json`, see [`crate::locations`]).
    pub locations: crate::locations::SavedLocations,
    /// The track log loaded into the Map view (session only, see [`crate::tracklog`]).
    pub track: Option<crate::tracklog::LoadedTrack>,
    /// Bumped by every change of [`MapState::track`] (load, active track, offset, clear).
    pub track_generation: u64,
}

impl Default for MapState {
    fn default() -> Self {
        MapState {
            source: TileSource::Osm,
            esri_key: None,
            key_file: None,
            cache_root: None,
            cache_bytes: DEFAULT_CACHE_BYTES,
            online: false,
            service: None,
            locations: Default::default(),
            track: None,
            track_generation: 0,
        }
    }
}

impl MapState {
    /// The tile source the user chose (what prefs.json stores).
    pub fn source(&self) -> &TileSource {
        &self.source
    }

    /// The source the map draws and fetches: the chosen one, or OpenStreetMap while the chosen
    /// one needs a key that isn't set.
    pub fn effective_source(&self) -> TileSource {
        if self.usable(&self.source) { self.source.clone() } else { TileSource::Osm }
    }

    /// An ArcGIS API key is set (the key itself is never reported).
    pub fn esri_key_set(&self) -> bool {
        self.esri_key.is_some()
    }

    /// `source` may be used now (an Esri layer only with a key).
    pub fn usable(&self, source: &TileSource) -> bool {
        !source.requires_key() || self.esri_key.is_some()
    }

    /// The built-in sources a picker offers: those usable now.
    pub fn offered(&self) -> Vec<TileSource> {
        TileSource::BUILT_IN.into_iter().filter(|s| self.usable(s)).collect()
    }

    /// A one-line notice while the chosen source can't be used (the map shows OpenStreetMap).
    pub fn fallback_notice(&self) -> Option<String> {
        (!self.usable(&self.source)).then(|| format!("The map shows OpenStreetMap instead of {}: {ESRI_KEY_HELP}.", self.source.label()))
    }

    /// Use `source` from now on (the next [`Session::map_tiles`] starts a service for it). An Esri
    /// source without a key is refused and nothing changes.
    pub fn choose(&mut self, source: TileSource) -> Result<(), String> {
        if !self.usable(&source) {
            return Err(format!("{}: {ESRI_KEY_HELP}", source.label()));
        }
        if source != self.source {
            self.source = source;
            self.reset_service();
        }
        Ok(())
    }

    /// Put back a choice that couldn't be saved (no checks: it was the choice before).
    pub(crate) fn restore(&mut self, source: TileSource) {
        if source != self.source {
            self.source = source;
            self.reset_service();
        }
    }

    /// Take the source a settings file stored, re-checked (it is hostile input): an unusable one
    /// falls back to OpenStreetMap, with a log line. An Esri source without a key is kept as the
    /// choice (prefs.json keeps it) but the map shows OpenStreetMap; the returned notice says so.
    pub(crate) fn load_source(&mut self, stored: Option<TileSource>) -> Option<String> {
        let source = match stored.map(|s| s.checked()) {
            None => TileSource::Osm,
            Some(Ok(s)) => s,
            Some(Err(e)) => {
                log::warn!("map: the saved tile source can't be used ({e}); using OpenStreetMap");
                TileSource::Osm
            }
        };
        self.restore(source);
        let notice = self.fallback_notice();
        if let Some(n) = &notice {
            log::warn!("map: {n}");
        }
        notice
    }

    /// Set the ArcGIS API key (`None` clears it), keeping it in [`MapState::key_file`] when there
    /// is one. Shape-checked only; nothing is sent anywhere. A key that can't be saved is not set.
    pub fn set_esri_key(&mut self, key: Option<ApiKey>) -> Result<(), String> {
        if let Some(path) = &self.key_file {
            let file = KeyFile { esri_api_key: key.as_ref().map(|k| k.secret().to_string()) };
            write_key_file(path, &file).map_err(|e| format!("can't save the API key in {}: {e}", path.display()))?;
        }
        if key != self.esri_key {
            self.esri_key = key;
            self.reset_service();
        }
        Ok(())
    }

    /// Read the key kept in `path` (a missing file: no key). A damaged file or a key of the wrong
    /// shape is ignored with a log line that never shows it.
    pub(crate) fn load_esri_key(&mut self, path: Option<PathBuf>) {
        self.key_file = path;
        let Some(path) = &self.key_file else { return };
        let bytes = match crate::read_file::read_regular(path, 64 * 1024) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => {
                log::warn!("map: can't read {}: {e}", path.display());
                return;
            }
        };
        let key = match serde_json::from_slice::<KeyFile>(&bytes) {
            Ok(f) => {
                f.esri_api_key.and_then(|k| ApiKey::parse(&k).map_err(|e| log::warn!("map: {}: the Esri key is ignored: {e}", path.display())).ok())
            }
            Err(_) => {
                log::warn!("map: {} isn't a key file; ignored", path.display());
                None
            }
        };
        self.esri_key = key;
        self.reset_service();
    }

    /// Stop the tile service (its threads end; the next use starts a fresh one).
    pub fn reset_service(&mut self) {
        self.service = None;
    }

    /// Load tiles with `service` from now on (tests with a fake transport, hosts with their own).
    /// It is used while its source is [`MapState::effective_source`]; a change of source replaces it.
    pub fn set_service(&mut self, service: TileService) {
        self.service = Some(service);
    }

    /// The service if one is running (no side effects).
    pub fn service(&self) -> Option<&TileService> {
        self.service.as_ref()
    }

    /// The credit to paint for the effective source: the running service's (an Esri layer's own
    /// metadata once fetched), else the source's fixed one.
    pub fn attribution(&self) -> String {
        let source = self.effective_source();
        match self.service.as_ref().filter(|s| *s.source() == source) {
            Some(s) => s.attribution(),
            None => source.attribution().to_string(),
        }
    }
}

/// Write the key file atomically, readable by its owner only where the system has such modes.
fn write_key_file(path: &std::path::Path, file: &KeyFile) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let data = serde_json::to_vec_pretty(file).map_err(std::io::Error::other)?;
    // owner-only from its creation, not after the key is on disk
    lightcraft_catalog::safe_file::write_atomic_private(path, &data)
}

impl Session {
    /// The tile service for the effective source, started on first use; `None` for the offline
    /// source (no tiles, no network, no threads). The map view hands it the tiles it draws
    /// ([`TileService::want`]), draws [`TileService::get`] and polls [`TileService::poll`] for
    /// arrivals; nothing here blocks on disk or network.
    pub fn map_tiles(&mut self) -> Option<&TileService> {
        let source = self.map.effective_source();
        if source.is_offline() {
            self.map.service = None;
            return None;
        }
        let activity = self.activity.clone();
        let m = &mut self.map;
        if m.service.as_ref().is_some_and(|s| *s.source() != source) {
            m.service = None;
        }
        let token = if source.requires_key() { m.esri_key.clone() } else { None };
        Some(
            m.service
                .get_or_insert_with(|| TileService::new(source, m.cache_root.clone(), m.cache_bytes, Some(activity), m.online).with_token(token)),
        )
    }
}

/// The filter state for the Map Location Filter bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LocationFilter {
    #[default]
    None,
    VisibleOnMap,
    Tagged,
    Untagged,
}

impl LocationFilter {
    pub fn id(self) -> &'static str {
        match self {
            LocationFilter::None => "none",
            LocationFilter::VisibleOnMap => "visible",
            LocationFilter::Tagged => "tagged",
            LocationFilter::Untagged => "untagged",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Some(LocationFilter::None),
            "visible" | "visibleonmap" => Some(LocationFilter::VisibleOnMap),
            "tagged" => Some(LocationFilter::Tagged),
            "untagged" => Some(LocationFilter::Untagged),
            _ => None,
        }
    }
}

/// Which photo stands for a group of photos on one marker: the best rated, picks first.
pub fn weight(p: &Photo) -> i32 {
    i32::from(p.rating) * 2
        + match p.flag {
            Flag::Pick => 1,
            Flag::Reject => -20,
            Flag::None => 0,
        }
}

/// The positions of those of `ids` that have one. The point's `id` is the photo's id.
pub fn points(cat: &Catalog, ids: &[PhotoId]) -> Vec<Point> {
    ids.iter()
        .filter_map(|id| {
            let p = cat.photo(*id)?;
            let (lat, lon) = p.meta.gps?;
            Some(Point { id: id.0, lat, lon, weight: weight(p) })
        })
        .collect()
}

/// The box around `points`: `((south, west), (north, east))`, `None` for no points.
pub fn bounds(points: &[Point]) -> Option<((f64, f64), (f64, f64))> {
    points.iter().filter(|p| lightcraft_geo::geodesy::valid(p.lat, p.lon)).fold(None, |b, p| {
        Some(match b {
            None => ((p.lat, p.lon), (p.lat, p.lon)),
            Some(((s, w), (n, e))) => ((s.min(p.lat), w.min(p.lon)), (n.max(p.lat), e.max(p.lon))),
        })
    })
}

/// Where a photo was taken, in words.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaceInfo {
    /// "Madrid, Spain".
    pub display: String,
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>,
    /// Worked out from the GPS position (rather than read from the photo's place fields).
    pub from_gps: bool,
}

/// A photo's place: its GPS position looked up in the gazetteer, else the place fields written in
/// the file or by hand (city, state, country), `None` when it has neither.
pub fn place_of(p: &Photo) -> Option<PlaceInfo> {
    if let Some((lat, lon)) = p.meta.gps
        && let Some(n) = Gazetteer::global().name_of(lat, lon)
    {
        return Some(from_name(&n));
    }
    let m = &p.meta;
    let given: Vec<&str> = [&m.location, &m.city, &m.state, &m.country].into_iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
    if given.is_empty() {
        return None;
    }
    let opt = |s: &str| (!s.trim().is_empty()).then(|| s.trim().to_string());
    Some(PlaceInfo { display: given.join(", "), city: opt(&m.city), region: opt(&m.state), country: opt(&m.country), from_gps: false })
}

fn from_name(n: &PlaceName<'_>) -> PlaceInfo {
    PlaceInfo {
        display: n.display(),
        city: n.city.map(str::to_string),
        region: n.region.map(str::to_string),
        country: n.country.map(str::to_string),
        from_gps: true,
    }
}

/// A marker as JSON for `map.points`.
pub fn cluster_json(c: &geo_cluster::Cluster, pts: &[Point], with_ids: usize) -> Value {
    let (lat, lon) = unproject(c.at);
    let front = pts.get(c.front as usize).map(|p| p.id);
    // up to four of its photos, for a marker that pictures them
    let mut v = json!({"lat": lat, "lon": lon, "count": c.count(), "front": front, "pictured": c.pictured(pts, 4)});
    if c.count() <= with_ids {
        v["ids"] = json!(c.members.iter().filter_map(|i| pts.get(*i as usize).map(|p| p.id)).collect::<Vec<_>>());
    }
    let (a, b) = (unproject(c.bounds.0), unproject(c.bounds.1));
    v["bounds"] = json!({"south": a.0.min(b.0), "west": a.1.min(b.1), "north": a.0.max(b.0), "east": a.1.max(b.1)});
    v
}

/// Group `points` for a map at `zoom` with markers about `cell_px` pixels wide.
pub fn markers(points: &[Point], zoom: f64, cell_px: f64) -> Vec<geo_cluster::Cluster> {
    geo_cluster::cluster(points, zoom, cell_px)
}

/// The photos of a route estimate: where and when, and what was left out.
#[derive(Debug, Default)]
pub struct RouteFixes {
    pub fixes: Vec<Fix>,
    /// Ids that are no photo of this library.
    pub unknown: usize,
    /// Photos without a GPS position.
    pub no_gps: usize,
    /// Photos with a position and no capture time, or only a date.
    pub no_time: usize,
    /// Fixes whose capture time had no zone, so one was taken from the longitude.
    pub zone_estimated: usize,
}

/// The position and the moment of each of `ids` (a photo listed twice counts once). A capture time
/// is the camera's clock: with a recorded offset it is exact, without one the zone of the
/// photo's longitude (to the hour) stands in, which orders and paces photos across zones well
/// enough for a route that is an estimate anyway.
pub fn route_fixes(cat: &Catalog, ids: &[PhotoId]) -> RouteFixes {
    let mut out = RouteFixes::default();
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !seen.insert(id.0) {
            continue;
        }
        let Some(p) = cat.photo(*id) else {
            out.unknown += 1;
            continue;
        };
        let Some((lat, lon)) = p.meta.gps else {
            out.no_gps += 1;
            continue;
        };
        // a date alone is too coarse to place a photo between two others
        let Some(dt) = p.captured.as_deref().filter(|c| c.contains('T')).and_then(DateTime::parse_iso) else {
            out.no_time += 1;
            continue;
        };
        let mut time = dt.unix_seconds() as f64 + f64::from(dt.millis) / 1000.0;
        if dt.offset_minutes.is_none() {
            time -= (lon / 15.0).round().clamp(-12.0, 14.0) * 3600.0;
            out.zone_estimated += 1;
        }
        out.fixes.push(Fix { id: id.0, time, lat, lon });
    }
    out
}

/// A moment as the `…Z` text the other commands use.
pub(crate) fn iso(t: f64) -> String {
    format!("{}Z", lightcraft_catalog::dates::civil(t.floor() as i64))
}

/// The answer of `map.route`: the routes with their stops, legs and lines.
pub fn route_json(found: &RouteFixes, routes: &Routes) -> Value {
    let routes_json: Vec<Value> = routes
        .routes
        .iter()
        .map(|r| {
            let stops: Vec<Value> = r
                .stops
                .iter()
                .map(|s| json!({"lat": s.lat, "lon": s.lon, "arrive": s.arrive, "leave": s.leave, "count": s.photos.len(), "photos": s.photos}))
                .collect();
            let legs: Vec<Value> = r
                .legs
                .iter()
                .map(|l| {
                    json!({
                        "from": l.from, "to": l.to,
                        "distanceKm": l.distance_km, "durationS": l.duration_s, "speedKmh": l.speed_kmh,
                        "mode": l.mode.as_str(), "arc": l.arc,
                        "lines": l.lines.iter().map(|line| line.iter().map(|(la, lo)| json!([la, lo])).collect::<Vec<_>>()).collect::<Vec<_>>(),
                    })
                })
                .collect();
            json!({
                "start": r.start(), "end": r.end(), "startIso": iso(r.start()), "endIso": iso(r.end()),
                "distanceKm": r.distance_km(), "stops": stops, "legs": legs,
            })
        })
        .collect();
    json!({
        "estimated": true,
        "photos": found.fixes.len().saturating_sub(routes.skipped),
        "zoneEstimated": found.zone_estimated,
        "skipped": {"noGps": found.no_gps, "noTime": found.no_time, "unknown": found.unknown, "invalid": routes.skipped},
        "routes": routes_json,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ApiKey {
        ApiKey::parse("AAPK0123456789abcdef_TEST-key.x").unwrap()
    }

    #[test]
    fn esri_is_neither_offered_nor_used_without_a_key() {
        let mut m = MapState::default();
        assert!(!m.esri_key_set());
        assert!(m.offered().iter().all(|s| !s.requires_key()), "{:?}", m.offered());
        let e = m.choose(TileSource::EsriStreet).unwrap_err();
        assert!(e.contains("API key") && e.contains("location.arcgis.com"), "{e}");
        assert_eq!(*m.source(), TileSource::Osm, "a refusal changes nothing");
        // a saved Esri choice is kept but not used, with a notice
        let notice = m.load_source(Some(TileSource::EsriTopo)).unwrap();
        assert!(notice.contains("OpenStreetMap") && notice.contains("API key"), "{notice}");
        assert_eq!(*m.source(), TileSource::EsriTopo);
        assert_eq!(m.effective_source(), TileSource::Osm);
        // with a key the same choices are offered, accepted and used
        m.set_esri_key(Some(key())).unwrap();
        assert_eq!(m.effective_source(), TileSource::EsriTopo);
        assert!(m.offered().contains(&TileSource::EsriStreet));
        m.choose(TileSource::EsriStreet).unwrap();
        assert_eq!(m.fallback_notice(), None);
        m.set_esri_key(None).unwrap();
        assert_eq!(m.effective_source(), TileSource::Osm);
    }

    #[test]
    fn keys_are_shape_checked_and_never_printed() {
        let k = key();
        assert_eq!(format!("{k:?}"), "ApiKey(hidden)");
        let mut m = MapState::default();
        m.set_esri_key(Some(k.clone())).unwrap();
        assert!(!format!("{m:?}").contains(k.secret()), "Debug of the state hides the key");
        for bad in ["", "short", "has spaces in it 0123456789", "AAPK0123456789abcdef\nX", "ключ0123456789abcdefghij", &"a".repeat(3000)] {
            let e = ApiKey::parse(bad).unwrap_err();
            assert!(bad.len() < 5 || !e.contains(bad), "the error doesn't repeat the key");
        }
        assert_eq!(ApiKey::parse("  AAPK0123456789abcdef_TEST-key.x \n").unwrap(), k, "trimmed");
    }

    #[test]
    fn the_key_file_round_trips_and_a_damaged_one_is_ignored() {
        let dir = std::env::temp_dir().join(format!("lightcraft-map-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(KEY_FILE);
        let mut m = MapState::default();
        m.load_esri_key(Some(path.clone()));
        assert!(!m.esri_key_set(), "no file: no key");
        m.set_esri_key(Some(key())).unwrap();
        let mut back = MapState::default();
        back.load_esri_key(Some(path.clone()));
        assert!(back.esri_key_set());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        m.set_esri_key(None).unwrap();
        back.load_esri_key(Some(path.clone()));
        assert!(!back.esri_key_set(), "cleared in the file too");
        for junk in [&b"not json"[..], br#"{"esriApiKey": "bad key"}"#, br#"{"esriApiKey": 5}"#] {
            std::fs::write(&path, junk).unwrap();
            back.load_esri_key(Some(path.clone()));
            assert!(!back.esri_key_set());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn photo(id: u64, gps: Option<(f64, f64)>) -> Photo {
        let mut p = Photo::new(PhotoId(id), lightcraft_catalog::Source::Demo { scene: 0 }, "a.jpg", "JPEG", 100, 100, "2026-01-01T00:00:00");
        p.meta.gps = gps;
        p
    }

    #[test]
    fn a_photos_place_comes_from_its_gps_or_its_fields() {
        let p = photo(1, Some((40.4169, -3.7035)));
        let place = place_of(&p).unwrap();
        assert!(place.from_gps && place.display.ends_with("Spain") && place.city.as_deref() == Some("Madrid"), "{place:?}");
        let mut q = photo(2, None);
        assert!(place_of(&q).is_none());
        q.meta.city = "Lisboa".into();
        q.meta.country = "Portugal".into();
        let place = place_of(&q).unwrap();
        assert_eq!((place.display.as_str(), place.from_gps), ("Lisboa, Portugal", false));
        // open sea: the position is known, the place is not; fall back to what the file says
        let mut sea = photo(3, Some((0.0, -140.0)));
        assert!(place_of(&sea).is_none());
        sea.meta.country = "Pacific".into();
        assert_eq!(place_of(&sea).unwrap().display, "Pacific");
    }

    #[test]
    fn heavier_photos_front_markers() {
        let mut a = photo(1, None);
        let mut b = photo(2, None);
        a.rating = 5;
        b.flag = Flag::Pick;
        b.rating = 2;
        assert!(weight(&a) > weight(&b));
        b.flag = Flag::Reject;
        assert!(weight(&b) < weight(&photo(3, None)));
    }

    #[test]
    fn bounds_of_points() {
        assert_eq!(bounds(&[]), None);
        let pts = [
            Point { id: 1, lat: 10.0, lon: 20.0, weight: 0 },
            Point { id: 2, lat: -5.0, lon: 30.0, weight: 0 },
            Point { id: 3, lat: f64::NAN, lon: 0.0, weight: 0 },
        ];
        assert_eq!(bounds(&pts), Some(((-5.0, 20.0), (10.0, 30.0))));
    }
}
