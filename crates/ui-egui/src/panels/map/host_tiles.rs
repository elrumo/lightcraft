//! The map under the tiles, and the tiles the host fetches.
//!
//! Every map is drawn from the bottom up: ocean and coastlines built into the app ([`draw_base`]: always
//! there, so a map is never blank and works offline), then map tiles as they arrive. Where the engine's tile
//! service can load ([`super::tiles`]), it brings them; where it can't (the browser and iOS never put it
//! online), or with a tile server of one's own set in Settings, the host fetches them off the UI thread
//! ([`crate::Services::tile_exec`]) and this queue draws them, a coarser tile standing in while a sharp one
//! loads.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use egui::epaint::{Mesh, Vertex};
use egui::{Color32, Painter, Rect, TextureHandle, pos2};
use lightcraft_engine::map::{TileSource, Viewport};
use lightcraft_engine::tiles::{TileRequest, TileResult};
use lightcraft_geo::tiles::{MAX_ZOOM, TileId, valid_template};
use lightcraft_geom::LatLon;

use super::tiles::Drawn;
use crate::LightcraftApp;

/// Runs one tile request off the UI thread and sends the answer back (then repaints).
pub type TileExec = Box<dyn Fn(TileRequest, Sender<TileResult>, egui::Context)>;

/// The native transport: a worker thread per request ([`lightcraft_engine::tiles::load`]); the
/// view keeps only a few in flight.
#[cfg(not(target_arch = "wasm32"))]
pub fn native_exec() -> TileExec {
    Box::new(|req, tx, ctx| {
        let id = req.id;
        let failed = tx.clone();
        let spawned = std::thread::Builder::new().name("lc-tile".into()).spawn(move || {
            let _ = tx.send(lightcraft_engine::tiles::load(&req));
            ctx.request_repaint();
        });
        if let Err(e) = spawned {
            let _ = failed.send(TileResult { id, tile: Err(format!("can't start a tile thread: {e}")) });
        }
    })
}

/// Tiles requested and not answered yet, at most (tile servers ask for few connections).
const MAX_IN_FLIGHT: usize = 4;
/// Tile textures kept (256 × 256 × 4 bytes each).
const MAX_TEXTURES: usize = 160;
/// How long a failed tile waits before it is asked for again (seconds).
const RETRY_SECS: f64 = 20.0;
const OCEAN: Color32 = Color32::from_rgb(170, 211, 223);
const LAND: Color32 = Color32::from_rgb(242, 239, 233);

enum Slot {
    Pending,
    /// The texture, and the egui pass it was last drawn in.
    Ready {
        tex: TextureHandle,
        used: u64,
    },
    Failed {
        at: f64,
    },
}

/// The tiles the host was asked for, of one server.
pub struct HostTiles {
    /// The server's URL template: another one starts over.
    template: String,
    tiles: HashMap<TileId, Slot>,
    in_flight: usize,
    chan: (Sender<TileResult>, Receiver<TileResult>),
    /// Consecutive failures since the last tile that arrived.
    failures: u32,
}

impl Default for HostTiles {
    fn default() -> Self {
        HostTiles { template: String::new(), tiles: HashMap::new(), in_flight: 0, chan: channel(), failures: 0 }
    }
}

/// The tile server set in Settings, when there is a usable one.
fn own_server(app: &LightcraftApp) -> Option<String> {
    let own = app.ui.settings.map_tile_url.trim();
    (valid_template(own) && own != lightcraft_engine::tiles::DEFAULT_TILE_URL).then(|| own.to_string())
}

/// Whether the host fetches this app's tiles: the engine's tile service was never put online here, or
/// Settings names a tile server. Not for a map style without tiles, nor for a service Settings only
/// paused (it still draws the tiles it saved).
pub(super) fn used(app: &LightcraftApp) -> bool {
    app.services.tile_exec.is_some()
        && !app.session.map.effective_source().is_offline()
        && (own_server(app).is_some() || !(app.session.map.online || app.map.paused))
}

/// The server asked: its URL template and its credit (the licence of the map shown).
fn server(app: &LightcraftApp) -> (String, String) {
    if let Some(own) = own_server(app) {
        return (own, "Map tiles from the server in Settings".to_string());
    }
    let source = app.session.map.effective_source();
    // (an Esri layer's requests carry its key, which only the engine's service sends)
    let esri = matches!(source, TileSource::EsriStreet | TileSource::EsriTopo);
    match source.url_template().filter(|u| !esri && valid_template(u)) {
        Some(url) => (url.to_string(), source.attribution().to_string()),
        None => (lightcraft_engine::tiles::DEFAULT_TILE_URL.to_string(), lightcraft_engine::tiles::DEFAULT_ATTRIBUTION.to_string()),
    }
}

/// The credit of the server the host asks.
pub(super) fn credit(app: &LightcraftApp) -> String {
    server(app).1
}

/// Whether the host's server can't be reached: nothing but failures lately.
pub(super) fn unreachable(app: &LightcraftApp) -> bool {
    used(app) && app.map.host.failures >= 3
}

/// The part of a tile (as a fraction of it) that the ancestor `levels` up covers: where `id`'s
/// pixels are inside the ancestor's texture.
fn ancestor_uv(id: TileId, levels: u8) -> (TileId, Rect) {
    let anc = TileId { z: id.z.saturating_sub(levels), x: id.x >> levels, y: id.y >> levels };
    let n = (1u32 << levels) as f32;
    let (fx, fy) = ((id.x - (anc.x << levels)) as f32, (id.y - (anc.y << levels)) as f32);
    (anc, Rect::from_min_max(pos2(fx / n, fy / n), pos2((fx + 1.0) / n, (fy + 1.0) / n)))
}

/// Draw the map centred on `center` at `zoom` into `rect` (clipped by `painter`) with the host's
/// tiles, and ask the host for the ones missing.
pub(super) fn draw(app: &mut LightcraftApp, painter: &Painter, rect: Rect, center: LatLon, zoom: f64) -> Drawn {
    let ctx = painter.ctx().clone();
    let (now, pass) = (ctx.input(|i| i.time), ctx.cumulative_pass_nr());
    let view = Viewport::new(center, zoom, f64::from(rect.width()), f64::from(rect.height()));
    draw_base(painter, rect, &view);
    let (template, _) = server(app);
    if app.map.host.template != template {
        // (answers still on their way go to the old channel, which nobody reads any more)
        app.map.host = HostTiles { template, ..Default::default() };
    }
    poll(app, &ctx, now);

    let mut drawn = Drawn::default();
    let mut want: Vec<(f32, TileId)> = Vec::new();
    let whole = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    let max_zoom = app.session.map.effective_source().max_zoom().min(MAX_ZOOM);
    let slots = &mut app.map.host.tiles;
    for tile in view.tiles(max_zoom) {
        let id = TileId { z: tile.key.z, x: tile.key.x, y: tile.key.y };
        // a hair of overlap hides seams between tiles
        let r = Rect::from_min_max(
            pos2(rect.left() + tile.rect.x0 as f32, rect.top() + tile.rect.y0 as f32),
            pos2(rect.left() + tile.rect.x1 as f32, rect.top() + tile.rect.y1 as f32),
        )
        .expand(0.25);
        if !r.intersects(rect) {
            continue;
        }
        // (a tile drawn in this pass is never evicted)
        let mut ready = |id: &TileId| match slots.get_mut(id) {
            Some(Slot::Ready { tex, used }) => {
                *used = pass;
                Some(tex.id())
            }
            _ => None,
        };
        if let Some(tex) = ready(&id) {
            painter.image(tex, r, whole, Color32::WHITE);
            drawn.tiles += 1;
            continue;
        }
        // a coarser tile that is loaded stands in (blurry, but never a hole)
        let coarser = (1..=4u8.min(id.z)).find_map(|up| {
            let (anc, uv) = ancestor_uv(id, up);
            ready(&anc).map(|tex| (tex, uv))
        });
        match coarser {
            Some((tex, uv)) => {
                painter.image(tex, r, uv, Color32::WHITE);
                drawn.from_parent += 1;
            }
            None => drawn.missing += 1,
        }
        let waits = match slots.get(&id) {
            Some(Slot::Pending) => true,
            Some(Slot::Failed { at }) => now - at <= RETRY_SECS,
            _ => false,
        };
        if !waits {
            want.push(((r.center() - rect.center()).length_sq(), id));
        }
    }
    // while the view is flying somewhere nothing is asked for: the in-between views are never looked at
    if app.map.flight.is_none() {
        // the nearest to the centre first
        want.sort_by(|a, b| a.0.total_cmp(&b.0));
        request(app, &ctx, want.into_iter().map(|(_, id)| id));
    }
    evict(app, pass);
    if app.map.host.in_flight > 0 {
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }
    drawn
}

/// Take in the answers that arrived.
fn poll(app: &mut LightcraftApp, ctx: &egui::Context, now: f64) {
    let (host, stats) = (&mut app.map.host, &mut app.map.stats);
    while let Ok(r) = host.chan.1.try_recv() {
        host.in_flight = host.in_flight.saturating_sub(1);
        let slot = match r.tile {
            Ok(tile) => {
                host.failures = 0;
                stats.tiles_loaded += 1;
                let image = egui::ColorImage::from_rgba_unmultiplied([tile.width as usize, tile.height as usize], &tile.rgba);
                let name = format!("map-tile-{}-{}-{}", r.id.z, r.id.x, r.id.y);
                Slot::Ready { tex: ctx.load_texture(name, Arc::new(image), egui::TextureOptions::LINEAR), used: 0 }
            }
            Err(e) => {
                log::debug!("map tile {:?}: {e}", r.id);
                host.failures = host.failures.saturating_add(1);
                stats.tiles_failed += 1;
                Slot::Failed { at: now }
            }
        };
        host.tiles.insert(r.id, slot);
    }
}

fn request(app: &mut LightcraftApp, ctx: &egui::Context, want: impl Iterator<Item = TileId>) {
    let Some(exec) = app.services.tile_exec.as_ref() else { return };
    let host = &mut app.map.host;
    let dir = app.session.library.as_ref().filter(|l| l.on_disk).map(|l| l.tiles_dir());
    // (a folder per server: one server's tiles must not show as another's)
    let dir = dir.map(|d| match host.template.as_str() {
        lightcraft_engine::tiles::DEFAULT_TILE_URL => d,
        other => d.join(format!("{:016x}", crate::caches::key_of(other))),
    });
    let online = app.ui.settings.map_online;
    for id in want {
        if host.in_flight >= MAX_IN_FLIGHT {
            break;
        }
        // (a world repeated at low zoom shows the same tile twice)
        if matches!(host.tiles.insert(id, Slot::Pending), Some(Slot::Pending)) {
            continue;
        }
        host.in_flight += 1;
        app.map.stats.tiles_requested += 1;
        let cache = dir.as_deref().map(|d| lightcraft_engine::tiles::cache_path(d, id));
        exec(TileRequest { id, url: id.url(&host.template), cache, online }, host.chan.0.clone(), ctx.clone());
    }
}

/// Drop the tiles drawn longest ago past the cap (never one drawn in pass `pass`).
fn evict(app: &mut LightcraftApp, pass: u64) {
    let tiles = &mut app.map.host.tiles;
    let ready = tiles.values().filter(|s| matches!(s, Slot::Ready { .. })).count();
    if ready <= MAX_TEXTURES {
        return;
    }
    let mut old: Vec<(u64, TileId)> = tiles
        .iter()
        .filter_map(|(id, s)| match s {
            Slot::Ready { used, .. } if *used != pass => Some((*used, *id)),
            _ => None,
        })
        .collect();
    old.sort();
    for (_, id) in old.into_iter().take(ready - MAX_TEXTURES) {
        tiles.remove(&id);
    }
}

/// The map built into the app, under the tiles: the ocean, and the land of every copy of the world `v` shows
/// (it repeats at low zoom).
pub(super) fn draw_base(painter: &Painter, rect: Rect, v: &Viewport) {
    use lightcraft_engine::map::mercator::{to_world, world_size};
    painter.rect_filled(rect, 0.0, OCEAN);
    let land = lightcraft_geo::land::Land::global();
    let size = world_size(v.zoom);
    let c = to_world(v.center, v.zoom);
    // the north-west corner of the world the centre is on
    let (left, top) = (f64::from(rect.center().x) - c.x, f64::from(rect.center().y) - c.y);
    // (its own projection: a vertex at 180° east must not wrap to the west edge)
    let at: Vec<(f64, f64)> = land
        .vertices
        .iter()
        .map(|&(lat, lon)| {
            let w = lightcraft_geo::geodesy::project(f64::from(lat), f64::from(lon));
            (left + w.x * size, top + w.y * size)
        })
        .collect();
    let copies = |x: f32| ((f64::from(x) - left) / size).floor();
    let (first, last) = (copies(rect.left()), copies(rect.right()));
    let mut copy = first;
    while copy <= last {
        let dx = copy * size;
        let vertices = at.iter().map(|&(x, y)| Vertex { pos: pos2((x + dx) as f32, y as f32), uv: egui::epaint::WHITE_UV, color: LAND });
        painter.add(Mesh { vertices: vertices.collect(), indices: land.indices.iter().map(|i| u32::from(*i)).collect(), ..Default::default() });
        copy += 1.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_coarser_tile_stands_in_for_a_missing_one() {
        let id = TileId { z: 10, x: 503, y: 387 };
        let (anc, uv) = ancestor_uv(id, 1);
        assert_eq!(anc, TileId { z: 9, x: 251, y: 193 });
        assert_eq!((uv.min.x, uv.min.y, uv.max.x, uv.max.y), (0.5, 0.5, 1.0, 1.0));
        let (anc, uv) = ancestor_uv(id, 3);
        assert_eq!(anc, TileId { z: 7, x: 62, y: 48 });
        assert!((uv.width() - 0.125).abs() < 1e-6 && (uv.min.x - 7.0 / 8.0).abs() < 1e-6 && (uv.min.y - 3.0 / 8.0).abs() < 1e-6, "{uv:?}");
        // the parent of the zoom-0 tile never asked for: z - levels can't go below 0
        let (anc, _) = ancestor_uv(TileId { z: 1, x: 1, y: 1 }, 1);
        assert_eq!(anc, TileId { z: 0, x: 0, y: 0 });
    }
}
