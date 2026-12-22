//! The photos' markers on the map: a picture of what each one holds. One photo fills its marker, a group
//! shows up to four of its photos (the best rated first) and how many there are; a ring says whether some of
//! them are selected.

use std::collections::{HashMap, HashSet};

use egui::{Color32, CornerRadius, Painter, Pos2, Rect, Stroke, StrokeKind, pos2, vec2};
use lightcraft_catalog::PhotoId;
use lightcraft_geom::LatLon;

use crate::LightcraftApp;
use crate::theme::Tokens;

/// Edge of a photo marker (points), centred on the photos' place.
pub(crate) const MARKER: f32 = 46.0;
/// Photos a marker pictures at most (its front one and up to three more).
const PICTURED: usize = 4;
/// Gap between the photos of a marker (points).
const GAP: f32 = 1.5;

/// The marker drawn at `at`.
pub(super) fn rect(at: Pos2) -> Rect {
    Rect::from_center_size(at, vec2(MARKER, MARKER))
}

/// "1 234" photos in a marker: 999, then 1.2k.
pub fn count_label(n: usize) -> String {
    match n {
        0..=999 => n.to_string(),
        1000..=9999 => format!("{:.1}k", n as f64 / 1000.0),
        _ => format!("{}k", n / 1000),
    }
}

/// The photos of the group `ids` its marker pictures: the front one (the heaviest of `weights`, where a photo
/// not listed weighs 0; the first of equals), then others spread evenly over the group.
fn pictured(ids: &[u64], weights: &HashMap<u64, i32>) -> Vec<PhotoId> {
    let weight = |id: &u64| weights.get(id).copied().unwrap_or(0);
    // (`max_by_key` keeps the last of equals: looked through backwards, that is the first)
    let Some(front) = ids.iter().rev().max_by_key(|id| weight(id)) else { return Vec::new() };
    let (n, others) = (ids.len(), ids.len().min(PICTURED) - 1);
    let mut out = vec![PhotoId(*front)];
    for j in 0..others {
        // the middle of the j-th of `others` equal parts of the group, or the next photo on from there
        // that isn't pictured yet
        let start = (2 * j + 1).saturating_mul(n) / (2 * others);
        out.extend(ids.iter().cycle().skip(start).take(n).map(|id| PhotoId(*id)).find(|id| !out.contains(id)));
    }
    out
}

/// Where the `k` pictures of a marker go inside `r`: one fills it, two stand side by side, three
/// are a tall one beside two small ones, four make a square.
fn preview_tiles(r: Rect, k: usize) -> Vec<Rect> {
    let (w, h) = ((r.width() - GAP) / 2.0, (r.height() - GAP) / 2.0);
    let (right, below) = (r.min.x + w + GAP, r.min.y + h + GAP);
    let (tall, small) = (vec2(w, r.height()), vec2(w, h));
    let left_half = Rect::from_min_size(r.min, tall);
    let right_half = Rect::from_min_size(pos2(right, r.min.y), tall);
    let top_right = Rect::from_min_size(pos2(right, r.min.y), small);
    let bottom_right = Rect::from_min_size(pos2(right, below), small);
    match k {
        0 | 1 => vec![r],
        2 => vec![left_half, right_half],
        3 => vec![left_half, top_right, bottom_right],
        _ => vec![Rect::from_min_size(r.min, small), top_right, Rect::from_min_size(pos2(r.min.x, below), small), bottom_right],
    }
}

/// The part of a texture of `size` that fills `dest` without stretching (its middle).
fn cover_uv_in(size: [usize; 2], dest: Rect) -> Rect {
    let (tw, th) = (size[0].max(1) as f32, size[1].max(1) as f32);
    let (dw, dh) = (dest.width().max(1.0), dest.height().max(1.0));
    // the share of the texture's width and height that has the shape of `dest`
    let (kx, ky) = if tw / th > dw / dh { (th * dw / dh / tw, 1.0) } else { (1.0, tw * dh / dw / th) };
    Rect::from_min_max(pos2((1.0 - kx) / 2.0, (1.0 - ky) / 2.0), pos2((1.0 + kx) / 2.0, (1.0 + ky) / 2.0))
}

/// What a marker says about its photos.
#[derive(Clone, Copy)]
pub(super) struct Look {
    /// How many of its photos are selected, and whether the active one is among them.
    pub selected: usize,
    pub active: bool,
    pub hovered: bool,
}

/// Draw the marker of the photos `ids` at `at`, asking for the thumbnails it pictures (they go into `keep`,
/// so the map holds on to them). Counts it in [`super::MapStats::markers_drawn`] and registers it as
/// `marker:<front photo>`.
pub(super) fn draw(app: &mut LightcraftApp, ui: &egui::Ui, p: &Painter, (ids, at): (&[u64], Pos2), look: Look, keep: &mut HashSet<PhotoId>) {
    let shown = pictured(ids, &app.map_points.weights);
    let Some(front) = shown.first().copied() else { return };
    let t = Tokens::get(ui.ctx());
    let r = rect(at);
    app.map.stats.markers_drawn += 1;
    crate::widgets::register(ui, format!("marker:{}", front.0), r);

    p.rect_filled(r.translate(vec2(0.0, 2.0)).expand(1.0), 6.0, Color32::from_black_alpha(70));
    // white shows between the photos
    p.rect_filled(r, 5.0, Color32::WHITE);
    let size = crate::panels::grid::thumb_px(MARKER, ui.ctx().pixels_per_point());
    for (id, tile) in shown.iter().zip(preview_tiles(r.shrink(1.5), shown.len())) {
        crate::panels::grid::request_thumb(app, *id, size, if *id == front { 8 } else { 7 });
        let blur = crate::panels::grid::obscured(app, *id);
        match app.renderer.thumb(*id) {
            Some(tex) if blur => crate::panels::grid::paint_obscured(p, tex.id(), tile, cover_uv_in(tex.size, tile), 1.0),
            Some(tex) => {
                p.image(tex.id(), tile, cover_uv_in(tex.size, tile), Color32::WHITE);
            }
            None => {
                p.rect_filled(tile, 0.0, t.cell);
            }
        }
    }
    keep.extend(shown);

    let colour = if look.selected > 0 { t.accent } else { Color32::WHITE };
    p.rect_stroke(r, 5.0, Stroke::new(if look.active || look.hovered { 3.0 } else { 2.0 }, colour), StrokeKind::Inside);
    if ids.len() > 1 {
        badge(p, &t, r.right_top() + vec2(-2.0, 2.0), &count_label(ids.len()), t.accent);
        // (all of them selected: the ring and the count say it already)
        if look.selected > 0 && look.selected < ids.len() {
            badge(p, &t, r.left_top() + vec2(2.0, 2.0), &count_label(look.selected), t.map_selected_bubble);
        }
    }
}

/// A count in a pill centred on `at`.
pub(super) fn badge(p: &Painter, t: &Tokens, at: Pos2, text: &str, fill: Color32) {
    let g = p.layout_no_wrap(text.to_string(), t.semibold(11.0), Color32::WHITE);
    let b = Rect::from_center_size(at, vec2((g.size().x + 10.0).max(20.0), 18.0));
    p.rect(b, CornerRadius::same(9), fill, Stroke::new(1.5, Color32::WHITE), StrokeKind::Inside);
    p.galley(b.center() - g.size() / 2.0, g, Color32::WHITE);
}

/// How many photos the hovered marker at `at` holds and the place it is at, by the built-in place names:
/// under the marker, or over it when the hover card is under.
pub(super) fn tip(p: &Painter, t: &Tokens, at: Pos2, (n, pos): (usize, LatLon), below: bool) {
    let mut text = crate::panels::chips::count_text(n, None, false);
    let place = lightcraft_geo::Gazetteer::global().name_of(pos.lat, pos.lon).map(|p| p.display()).filter(|s| !s.is_empty());
    if let Some(place) = place {
        text.push_str(&format!(" · {place}"));
    }
    let g = p.layout_no_wrap(text, t.font(12.0), t.text);
    let y = if below { at.y + MARKER / 2.0 + 18.0 } else { at.y - MARKER / 2.0 - 18.0 };
    let b = Rect::from_center_size(pos2(at.x, y), vec2(g.size().x + 16.0, 22.0));
    p.rect(b, 4.0, t.chrome, Stroke::new(1.0, t.button_border), StrokeKind::Inside);
    p.galley(b.center() - g.size() / 2.0, g, t.text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_fit_a_badge() {
        assert_eq!(count_label(1), "1");
        assert_eq!(count_label(999), "999");
        assert_eq!(count_label(1000), "1.0k");
        assert_eq!(count_label(1234), "1.2k");
        assert_eq!(count_label(48_000), "48k");
    }

    #[test]
    fn the_pictures_of_a_marker_tile_it_without_overlapping() {
        let r = Rect::from_min_size(pos2(10.0, 20.0), vec2(43.0, 43.0));
        assert_eq!(preview_tiles(r, 1), vec![r]);
        for k in 0..=5 {
            let tiles = preview_tiles(r, k);
            assert_eq!(tiles.len(), k.clamp(1, 4), "{k} pictures");
            for (i, a) in tiles.iter().enumerate() {
                assert!(r.expand(1e-3).contains_rect(*a) && a.width() > 10.0 && a.height() > 10.0, "{a:?} in {r:?}");
                assert!(tiles[i + 1..].iter().all(|b| !a.intersects(*b)), "{k} pictures overlap: {tiles:?}");
            }
        }
        // four make a square of four equal pictures
        let four = preview_tiles(r, 4);
        assert!(four.iter().all(|t| (t.width() - four[0].width()).abs() < 1e-4 && (t.height() - four[0].height()).abs() < 1e-4));
    }

    #[test]
    fn a_picture_fills_its_tile_from_the_middle_without_stretching() {
        let tile = |w: f32, h: f32| Rect::from_min_size(pos2(0.0, 0.0), vec2(w, h));
        // a wide photo in a square tile: its middle third
        let uv = cover_uv_in([300, 100], tile(20.0, 20.0));
        assert!((uv.width() - 1.0 / 3.0).abs() < 1e-5 && uv.height() == 1.0 && (uv.center().x - 0.5).abs() < 1e-6, "{uv:?}");
        // the same photo in a tall half of the marker: a narrower slice
        assert!((cover_uv_in([300, 100], tile(10.0, 20.0)).width() - 1.0 / 6.0).abs() < 1e-5);
        // a tall photo in a wide tile: a band across its middle
        let uv = cover_uv_in([100, 300], tile(30.0, 10.0));
        assert!(uv.width() == 1.0 && (uv.height() - 1.0 / 9.0).abs() < 1e-5, "{uv:?}");
        // an empty texture or tile divides nothing by zero
        assert!(cover_uv_in([0, 0], tile(0.0, 0.0)).width().is_finite());
    }

    #[test]
    fn a_marker_pictures_its_best_photo_first_and_others_once_each() {
        let photo = |ids: &[u64]| ids.iter().map(|id| PhotoId(*id)).collect::<Vec<_>>();
        let rated = HashMap::from([(5, 10), (2, -20)]);
        assert_eq!(pictured(&[], &rated), vec![]);
        assert_eq!(pictured(&[7], &rated), photo(&[7]));
        // the best rated leads, and nobody is pictured twice
        assert_eq!(pictured(&[4, 5], &rated), photo(&[5, 4]));
        let many: Vec<u64> = (1..=9).collect();
        let four = pictured(&many, &rated);
        assert_eq!((four.len(), four[0]), (4, PhotoId(5)));
        assert_eq!(four.iter().collect::<HashSet<_>>().len(), 4, "{four:?}");
        // unrated: the first one, not a rejected one
        assert_eq!(pictured(&[2, 3, 4], &rated)[0], PhotoId(3));
    }
}
