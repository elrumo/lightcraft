//! Photo Grid (justified rows) and Square Grid. Virtualized: only visible cells request thumbnails.

#[cfg(test)]
mod folder_header_boundary_flow_tests;
#[cfg(test)]
mod folder_header_flow_tests;
#[cfg(test)]
mod folder_header_sdk_flow_tests;
#[cfg(test)]
mod header_tests;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use craft::theme::{TypeRole, Variant};
use craft::ui::buttons::Button;
use craft::ui::contract::{Props as _, Show as _};
use craft::ui::display::Divider;
use craft::ui::menu::{Menu, MenuItem};
use egui::{Align2, Color32, Rect, Sense, Stroke, StrokeKind, pos2, vec2};
use lightcraft_catalog::{Catalog, ColorLabel, DateRun, GroupBy, PhotoId, SortKey, StackId};
use serde_json::{Value, json};

use crate::LightcraftApp;
use crate::haptics::{self, Haptic};
use crate::icons::{Icon, paint};
use crate::render::Slot;
use crate::state::ViewMode;
use crate::theme::Tokens;
use crate::widgets::register;

use super::detail::host;

/// Thumbnail render size (pixels, long edge) for a cell of `pts` points.
pub(crate) fn thumb_px(pts: f32, ppp: f32) -> usize {
    let px = (pts * ppp).ceil() as usize;
    if px <= 256 {
        256
    } else if px <= 384 {
        384
    } else {
        512
    }
}

/// Counters of the grid's work, cumulative over frames (benchmarks and tests: an unchanged frame
/// must not rebuild the view, its layout or its indexes, and visits only the cells near the screen).
#[derive(Clone, Debug, Default)]
pub struct GridStats {
    /// Frames the grid was drawn.
    pub frames: u64,
    /// Cells looked at (tested against the viewport or drawn).
    pub cells_visited: u64,
    /// Layouts computed.
    pub layout_builds: u64,
    /// Per-view data (date runs, row index) built.
    pub view_builds: u64,
    /// Photos whose date and shape were read from the catalog (every photo of a list read whole;
    /// only the photos an edit touched of one followed: [`GridCache`]).
    pub photos_read: u64,
    /// Stack indexes built.
    pub stack_index_builds: u64,
    /// Wall-clock time of the last [`show`].
    pub last_show: web_time::Duration,
}

pub fn show(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let t0 = web_time::Instant::now();
    show_inner(app, ui);
    app.caches.grid_stats.frames += 1;
    app.caches.grid_stats.last_show = t0.elapsed();
}

/// Photo → (stack, position in the stack).
type StackIndex = HashMap<PhotoId, (StackId, usize)>;

/// What the date runs depend on: the visible list's generation, the date the grid groups by
/// (`None`: no headers) and the grouping.
type RunsKey = (u64, Option<SortKey>, GroupBy);

/// The most photos an edit may touch for the grid to read only those again (each costs a lookup
/// and a date parse; past this, reading the whole list is as quick).
const MAX_FOLLOWED: usize = 4096;

/// What the grid derives from the visible photos, kept across frames. Everything is keyed by the
/// session's visible-list generation ([`lightcraft_engine::Session::visible_shared`]), which
/// changes whenever the list is recomputed (a library change: dates, stacks, photos; a develop
/// edit when the filter or sort reads it; or another source, filter or sort) — so an unchanged
/// frame neither copies nor hashes the ids. Photo shapes (crop, orientation) are develop state:
/// the justified layout keys on the catalog revision too.
#[derive(Default)]
pub struct GridCache {
    runs: Option<(RunsKey, Arc<Vec<DateRun>>)>,
    /// Layout by (runs key, width, thumbnail size, square, catalog revision for photo shapes).
    layout: Option<((RunsKey, u32, u32, bool, u64), Arc<GridLayout>)>,
    /// Stack index by generation.
    stacks: Option<(u64, Arc<StackIndex>)>,
    /// How many of the photos are browsed (Local) ones, by generation.
    local: Option<(u64, usize)>,
    /// What was read of each photo of the list last shown.
    read: Option<ListRead>,
}

/// What the grid read of each photo of a list, position by position: its own date group (a
/// stack's members take their first photo's when the runs are made) and its cell's shape. A new
/// list that differs from this one by the photos an edit touched (an import's batch, a capture
/// time, a crop) is read again only for those: at 180,000 photos, reading every photo again took
/// most of a 100 ms frame for each batch an import added.
struct ListRead {
    ids: Arc<[PhotoId]>,
    /// The catalog revision it was read at.
    revision: u64,
    /// The date and grouping of the groups (`None`: the list has no date runs, no group is read).
    dates: Option<(SortKey, GroupBy)>,
    /// Each photo's group, an index into `names`.
    groups: Vec<u32>,
    names: Vec<String>,
    named: HashMap<String, u32>,
    /// Each photo's shape; `None` for the square grid, whose cells are all alike.
    shapes: Option<Vec<f32>>,
}

impl ListRead {
    fn new(ids: Arc<[PhotoId]>, revision: u64, dates: Option<(SortKey, GroupBy)>, shaped: bool) -> ListRead {
        let n = ids.len();
        let groups = Vec::with_capacity(if dates.is_some() { n } else { 0 });
        ListRead { ids, revision, dates, groups, names: Vec::new(), named: HashMap::new(), shapes: shaped.then(|| Vec::with_capacity(n)) }
    }

    /// Read photo `id` from the catalog and put it next.
    fn read(&mut self, cat: &Catalog, id: PhotoId) {
        if let Some((key, by)) = self.dates {
            let name = cat.date_group(id, key, by);
            let next = u32::try_from(self.names.len()).unwrap_or(u32::MAX);
            let g = match self.named.get(&name) {
                Some(g) => *g,
                None => {
                    self.named.insert(name.clone(), next);
                    self.names.push(name);
                    next
                }
            };
            self.groups.push(g);
        }
        if let Some(shapes) = self.shapes.as_mut() {
            shapes.push(shape_of(cat, id));
        }
    }

    /// Read every photo of `ids`.
    fn whole(stats: &mut GridStats, cat: &Catalog, ids: &Arc<[PhotoId]>, dates: Option<(SortKey, GroupBy)>, shaped: bool) -> ListRead {
        let mut r = ListRead::new(ids.clone(), cat.revision, dates, shaped);
        if r.dates.is_some() || shaped {
            for id in ids.iter() {
                r.read(cat, *id);
            }
            stats.photos_read += ids.len() as u64;
        }
        r
    }

    /// `ids` from what was read of the list before it: the photos the catalog says changed since
    /// are read again, the others are taken over. `None` when the list is not this one with
    /// those photos changed, added or removed (another view, order or grouping; an edit to more
    /// than photos of its own, such as a stack): read it whole then.
    fn follow(self, stats: &mut GridStats, cat: &Catalog, ids: &Arc<[PhotoId]>, dates: Option<(SortKey, GroupBy)>, shaped: bool) -> Option<ListRead> {
        if self.dates != dates || self.shapes.is_some() != shaped {
            // (a switch between the photo grid and the square grid reads every photo once, on
            // purpose: the other mode's data was never read, so there is nothing to follow)
            return None;
        }
        let touched: HashSet<PhotoId> = cat.touched_since(self.revision)?.into_iter().collect();
        if touched.len() > MAX_FOLLOWED {
            return None;
        }
        let mut r = ListRead::new(ids.clone(), cat.revision, dates, shaped);
        // (the groups' names go on, unpruned: pruning would renumber every photo's group; they are
        // only reset by a whole read, and grow by a short string per day or month an edit puts a
        // photo in that no photo was in before)
        r.names = self.names;
        r.named = self.named;
        let mut was = 0;
        let mut fresh = 0u64;
        for id in ids.iter() {
            if touched.contains(id) {
                r.read(cat, *id);
                fresh += 1;
                continue;
            }
            // (the photos touched are read again wherever they are now)
            while self.ids.get(was).is_some_and(|w| touched.contains(w)) {
                was += 1;
            }
            // an untouched photo is where it was, among the others: else this is another list
            if self.ids.get(was) != Some(id) {
                return None;
            }
            if dates.is_some() {
                r.groups.push(*self.groups.get(was)?);
            }
            if let (Some(to), Some(from)) = (r.shapes.as_mut(), self.shapes.as_ref()) {
                to.push(*from.get(was)?);
            }
            was += 1;
        }
        // no untouched photo left the list
        if self.ids.get(was..).is_some_and(|rest| rest.iter().any(|w| !touched.contains(w))) {
            return None;
        }
        stats.photos_read += fresh;
        Some(r)
    }
}

impl GridCache {
    /// The date runs of `ids`, reading what has to be read of them (`square`: the cells' shapes
    /// are not wanted). `stacked`: how many photos each collapsed stack's shown photo stands for.
    fn runs(
        &mut self,
        stats: &mut GridStats,
        cat: &Catalog,
        stacked: &HashMap<PhotoId, usize>,
        ids: &Arc<[PhotoId]>,
        key: RunsKey,
        square: bool,
    ) -> Arc<Vec<DateRun>> {
        let shaped = !square;
        match &self.runs {
            Some((k, r)) if *k == key && self.read.as_ref().is_some_and(|read| read.shapes.is_some() == shaped) => {
                let r = r.clone();
                // A develop edit (a crop, a rotation) changes a shape without changing the list: the
                // runs stay, the touched photos' shapes are read again (not a view build).
                if let Some(read) = self.read.take_if(|read| shaped && read.revision != cat.revision) {
                    let dates = read.dates;
                    self.read = Some(read.follow(stats, cat, ids, dates, shaped).unwrap_or_else(|| ListRead::whole(stats, cat, ids, dates, shaped)));
                }
                r
            }
            _ => {
                stats.view_builds += 1;
                // (each photo's own group is the same for Automatic and Day, so the read follows the
                // list across the two; only the folding below differs)
                let read_by = if key.2 == GroupBy::Auto { GroupBy::Day } else { key.2 };
                let dates = key.1.map(|sort| (sort, read_by)).filter(|(sort, by)| lightcraft_catalog::dates::groups_by_date(*sort, *by));
                let read = match self.read.take() {
                    // (the same list, read at this revision)
                    Some(r) if Arc::ptr_eq(&r.ids, ids) && r.revision == cat.revision && r.dates == dates && r.shapes.is_some() == shaped => r,
                    Some(r) => r.follow(stats, cat, ids, dates, shaped).unwrap_or_else(|| ListRead::whole(stats, cat, ids, dates, shaped)),
                    None => ListRead::whole(stats, cat, ids, dates, shaped),
                };
                let r = Arc::new(match dates {
                    Some(_) if !ids.is_empty() => {
                        let stacks = self.stacks(stats, cat, key.0);
                        let group = |i: usize, _: PhotoId| read.groups.get(i).and_then(|g| read.names.get(*g as usize)).map_or("", String::as_str);
                        lightcraft_catalog::dates::date_runs_of(ids, stacked, |id| stacks.get(&id).map(|(sid, _)| *sid), key.2, group)
                    }
                    _ => Vec::new(),
                });
                self.read = Some(read);
                self.runs = Some((key, r.clone()));
                r
            }
        }
    }

    /// The shape of each cell of the list last shown (width / height), in list order; empty for
    /// the square grid.
    fn shapes(&self) -> &[f32] {
        self.read.as_ref().and_then(|r| r.shapes.as_deref()).unwrap_or(&[])
    }

    /// The date runs and the cell shapes the grid shows now (tests compare them with a grid made
    /// afresh).
    #[cfg(test)]
    pub(crate) fn runs_and_shapes(&self) -> Option<(Arc<Vec<DateRun>>, Vec<f32>)> {
        Some((self.runs.as_ref()?.1.clone(), self.shapes().to_vec()))
    }

    fn stacks(&mut self, stats: &mut GridStats, cat: &Catalog, generation: u64) -> Arc<StackIndex> {
        match &self.stacks {
            Some((g, s)) if *g == generation => s.clone(),
            _ => {
                stats.stack_index_builds += 1;
                let s = Arc::new(cat.stack_index());
                self.stacks = Some((generation, s.clone()));
                s
            }
        }
    }

    fn local(&mut self, cat: &Catalog, ids: &[PhotoId], generation: u64) -> usize {
        match self.local {
            Some((g, n)) if g == generation => n,
            _ => {
                let n = ids.iter().filter(|id| cat.photo(**id).is_some_and(|p| p.local)).count();
                self.local = Some((generation, n));
                n
            }
        }
    }
}

/// The empty view's way in: the sentence, and Import Photos' shortcut as this platform writes it
/// and as it is bound (the menu bar's own text), `None` when it is unbound.
pub(crate) fn import_way_in(keymap: &crate::shortcuts::Keymap, mac: bool) -> (&'static str, Option<String>) {
    let way = crate::i18n::tr("Import photos with File → Import Photos…, or drop them here");
    (way, crate::shortcuts::shortcut_of(keymap, "file.addPhotos").map(|sc| crate::menubar::shortcut_text(sc, mac)))
}

/// [`photo_aspect`] of photo `id` of the catalog.
pub(crate) fn shape_of(cat: &Catalog, id: PhotoId) -> f32 {
    photo_aspect(cat.photo(id).map(|p| &**p))
}

/// Width / height of a photo's cell: its cropped, oriented shape.
pub(crate) fn photo_aspect(p: Option<&lightcraft_catalog::Photo>) -> f32 {
    let (w, h) = p.map(|p| (p.width.max(1) as f32, p.height.max(1) as f32)).unwrap_or((3.0, 2.0));
    let swap = p.is_some_and(|p| p.develop.orientation.swaps_axes());
    let crop = p.map(|p| p.develop.crop.geometry.rect).unwrap_or(lightcraft_geom::Rect::UNIT);
    let (w, h) = if swap { (h, w) } else { (w, h) };
    (w * crop.width() as f32) / (h * crop.height() as f32).max(1e-3)
}

/// Width / height of each photo's cell ([`shape_of`]) for `ids`.
pub(crate) fn aspects(cat: &Catalog, ids: &[PhotoId]) -> Vec<f32> {
    ids.iter().map(|id| shape_of(cat, *id)).collect()
}

/// The rows (of a layout's `rows`, top to bottom) that meet the y range `top..=bottom`, found by
/// binary search.
pub fn rows_between(rows: &[GridRow], top: f32, bottom: f32) -> &[GridRow] {
    let first = rows.partition_point(|r| r.bottom < top);
    let rest = rows.get(first..).unwrap_or(&[]);
    let n = rest.partition_point(|r| r.top <= bottom);
    rest.get(..n).unwrap_or(&[])
}

#[allow(clippy::cognitive_complexity)] // fork code that predates the lint; split it when it is next reworked
fn show_inner(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    if matches!(app.ui.view, ViewMode::PhotoGrid | ViewMode::SquareGrid) {
        app.ui.grid_mode = app.ui.view;
    }
    let (generation, ids) = app.session.visible_shared();
    // header: source title + count
    let sel_n = app.session.selection.ids.len();
    let chips = lightcraft_engine::filter_chips(&app.session.filter, &app.session.catalog);
    let total = app.session.source_total();
    let counted = super::chips::count_text(app.session.visible_photos(), total, !chips.is_empty());
    let cnt = if sel_n > 0 { crate::i18n::tr_format!("{sel_n} selected · {counted}", counted = counted, sel_n = sel_n) } else { counted };
    match app.session.browse.clone().filter(|_| app.session.source == lightcraft_engine::LibrarySource::Folder) {
        Some(b) => {
            let local = app.caches.grid.local(&app.session.catalog, &ids, generation);
            folder_header(app, ui, &b, &ids, local, &cnt);
        }
        None if app.compact => {
            let (hr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 56.0), Sense::hover());
            ui.painter().rect_filled(hr, 0.0, t.canvas);
            super::compact::grid_header(app, ui, hr, &cnt);
        }
        None => {
            library_header(app, ui, &cnt);
        }
    }
    let chips = super::chips::with_understanding(app, chips);
    super::chips::show(app, ui, &chips);
    if app.ui.filter_bar {
        super::filterbar::show(app, ui);
        if let Some(by) = app.ui.timeline {
            super::filterbar::timeline::show(app, ui, by);
        }
    }
    if app.session.source == lightcraft_engine::LibrarySource::Sensitive {
        sensitive_bar(app, ui, ids.len());
    }
    let pages = ui.ctx().data_mut(|d| d.remove_temp::<Vec<f32>>(egui::Id::unique("grid-page-scroll"))).unwrap_or_default();
    app.canvas_rect = Some(ui.max_rect());
    // photos dropped on the window: a tile for each until it is in the catalog (after the last row)
    let dropped = crate::file_drop::pending(app);
    if ids.is_empty()
        && let Some(pend) = &dropped
        && chips.is_empty()
        && app.session.filter == Default::default()
    {
        crate::file_drop::show_alone(app, ui, pend);
        return;
    }
    if ids.is_empty() {
        // an album on a loop is empty because of the loop, whatever filters are on
        let loop_note = match app.session.source {
            lightcraft_engine::LibrarySource::Album(id) => crate::i18n::album_loop_note(&app.session.catalog, id),
            _ => None,
        };
        if let Some((title, body)) = loop_note {
            super::empty_message(ui, ui.max_rect(), &title, &body);
        } else if !chips.is_empty() {
            let body = match total {
                Some(n) if n > 0 => {
                    crate::i18n::tr_format!("{n} photos in {} are hidden by the filters above", crate::i18n::source_title(&app.session), n = n)
                }
                _ => "Remove a filter above, or choose Clear all".to_string(),
            };
            super::empty_message(ui, ui.max_rect(), "No photos match the active filters", &body);
        } else if app.session.filter != Default::default() {
            let how = if app.compact {
                "A filter is hiding this view's photos: change it, or clear it with the filter button"
            } else {
                "A filter is hiding this view's photos: change it, or clear it (View → Clear Filters)"
            };
            super::empty_message(ui, ui.max_rect(), "No matching photos", how);
        } else if app.session.source == lightcraft_engine::LibrarySource::Folder {
            super::empty_message(ui, ui.max_rect(), "No photos in this folder", empty_folder_hint(app.session.browse.as_ref()));
        } else if super::empty_library::shown(&app.session) {
            super::empty_library::show(app, ui, ui.max_rect());
        } else {
            // (a phone has no File menu, shortcuts or dropping: its + button, or the … menu)
            if !app.compact {
                let mac = ui.ctx().os() == egui::os::OperatingSystem::Mac;
                // wrapped to the grid's width, the shortcut on its own line under it
                let (way, key) = import_way_in(&app.ui.settings.keymap, mac);
                super::empty_state(ui, ui.max_rect(), "No photos", way, &[], key.as_deref());
            } else {
                let how = if app.services.host_pick.is_some() {
                    "Tap + to add photos from Photos or Files"
                } else {
                    "Import photos with … → Import Photos…"
                };
                super::empty_message(ui, ui.max_rect(), "No photos", how);
            }
        }
        return;
    }
    let ppp = ui.ctx().pixels_per_point();
    let square = app.ui.view == ViewMode::SquareGrid;
    // a phone's Months and Years (`grid_dates`), faded in when the span changes
    let span = if app.compact { app.ui.grid_span } else { crate::state::GridSpan::All };
    if app.compact {
        ui.multiply_opacity(super::mobile::enter(ui.ctx(), egui::Id::unique("grid-span-in"), span, 0.25));
    }
    if span != crate::state::GridSpan::All {
        super::grid_zoom::forget(ui.ctx());
        super::grid_dates::show(app, ui, &ids, generation, span);
        return;
    }
    // a phone: a pinch changes how many photos a row holds, the photos gliding to their new places
    let zoom = if app.compact {
        let area = ui.available_rect_before_wrap();
        super::grid_zoom::update(app, ui, area, generation)
    } else if let (Some(prev), Some(scroll)) = (app.caches.grid.layout.as_ref().map(|(_, l)| Arc::clone(l)), app.grid_scroll) {
        // a desktop: a trackpad pinch sizes the thumbnails
        super::grid_zoom::pinch_thumbs(app, ui, ui.available_rect_before_wrap(), &prev.cells, scroll)
    } else {
        super::grid_zoom::Zoom::none()
    };
    // phone squares (Lightroom's mobile grid): edge to edge, three across by default, 2 pt apart
    let tiles = square && app.compact;
    let cols = f32::from(app.ui.grid_columns.max(1));
    let avail_w = if tiles { ui.available_width() } else { ui.available_width() - 8.0 };
    // phone: about `grid_columns` photos across (and, through `resolve_group`, month headers rather
    // than one per day at three)
    let target = if tiles {
        ((avail_w - (cols - 1.0) * TILE_GAP) / cols).floor().max(8.0)
    } else if app.compact {
        (avail_w / cols).max(24.0)
    } else {
        app.ui.thumb_size
    };
    // ranked results (search by description) are in relevance order, not date order: no date headers
    let by = if app.session.filter.semantic.is_some() { GroupBy::None } else { resolve_group(app.session.sort.group, target) };
    // (a phone heads its months, not its days: a day's few photos would leave most rows half empty)
    let by = if app.compact && by == GroupBy::Auto { GroupBy::Month } else { by };
    // (a Custom Order left over from an album groups as the capture date it sorts by elsewhere)
    let group_key = app.session.source.group_key(app.session.view_sort().key);
    let runs_key = (generation, group_key, by);
    let stats = &mut app.caches.grid_stats;
    let runs = app.caches.grid.runs(stats, &app.session.catalog, app.session.visible_stacked(), &ids, runs_key, square);
    // the layout only changes with the photos (and their shapes), the grouping, the width and
    // the thumbnail size; a develop edit (crop, rotation) changes a shape without changing the
    // list, so justified rows also key on the catalog revision
    // (phone tiles have their own width and size, so they key apart from desktop squares)
    let shapes = if square { 0 } else { app.session.catalog.revision };
    let lay_key = (runs_key, avail_w.to_bits(), target.to_bits(), square, shapes);
    let lay = match &app.caches.grid.layout {
        Some((k, l)) if *k == lay_key => l.clone(),
        _ => {
            stats.layout_builds += 1;
            let ones;
            let shapes = if square {
                ones = vec![1.0; ids.len()];
                &ones[..]
            } else {
                app.caches.grid.shapes()
            };
            let spans: Vec<(usize, usize)> = runs.iter().map(|r| (r.start, r.count)).collect();
            let l = Arc::new(layout(shapes, &spans, avail_w, target, square, tiles));
            app.caches.grid.layout = Some((lay_key, l.clone()));
            l
        }
    };
    let stacks = app.caches.grid.stacks(stats, &app.session.catalog, generation);
    // (a phone leaves room under the last row for the Years / Months / All capsule)
    let tiles_h = dropped.as_ref().map_or(0.0, |p| crate::file_drop::height(p.len(), avail_w, crate::file_drop::side(app)));
    let total_h = lay.height + tiles_h + if app.compact { super::grid_dates::bottom_room(ui) } else { 12.0 };
    let active = app.session.selection.active;
    // where the grid has to go this frame: the photo under the fingers stays under them when the
    // columns change; a month or photo picked in Months
    let top = ui.available_rect_before_wrap().top();
    let mut forced: Option<f32> = None;
    if zoom.changed
        && let Some((i, u)) = zoom.anchor
        && let Some(c) = lay.cells.get(i)
    {
        forced = Some(super::grid_zoom::offset_for(*c, u, zoom.focal, top));
    }
    if let Some(jump) = app.ui.grid_jump.take() {
        forced = jump_offset(app, &ids, &lay, &runs, &jump).or(forced);
    }
    // bring the active photo into view when it changes (keyboard, click, command) or the grid
    // comes back on screen; a new order (sort, reshuffle, grouping) keeps it in view if it was, else
    // starts at the top; otherwise the scroll position is the user's
    let seen_key = egui::Id::unique("grid-active-seen");
    let (was_seen, settle_until) = ui.ctx().data(|d| d.get_temp::<(bool, f64)>(seen_key)).unwrap_or((false, 0.0));
    let was_in_view = was_seen || ui.ctx().input(|i| i.time) < settle_until;
    // (a pinch or a jump has said where to go already)
    let follow = match follow_active(ui.ctx(), egui::Id::unique("grid-follow-active"), Seen::grid(app)) {
        _ if forced.is_some() => Follow::Stay,
        follow => follow,
    };
    let active_cell = match follow {
        Follow::Stay => None,
        Follow::Active | Follow::NewOrder => active.and_then(|a| ids.iter().position(|x| *x == a)).and_then(|i| lay.cells.get(i).copied()),
    };
    let scroll_to: Option<Rect> = match follow {
        Follow::Active => active_cell,
        Follow::NewOrder if was_in_view => active_cell,
        Follow::NewOrder | Follow::Stay => None,
    };
    let to_top = follow == Follow::NewOrder && scroll_to.is_none();
    let mut active_seen = false;
    let mut visible_ids = HashSet::new();
    let mut visited = 0u64;
    // a wheel notch scrolls a third of the grid's height
    let scroll_rect = ui.available_rect_before_wrap();
    crate::widgets::register(ui, "grid:scroll", scroll_rect);
    let wheel = wheel_step(ui, egui::Id::unique("grid-wheel"), scroll_rect, scroll_rect.height(), false);
    // a phone: a finger's drag scrolls the grid (its cells take only taps), except while a
    // sideways drag is choosing photos (`drag_choose`)
    let source = if !app.compact {
        WHEEL_OFF
    } else if zoom.pinching || ui.data(|d| d.get_temp::<DragChoose>(egui::Id::unique(DRAG_CHOOSE))).is_some() {
        egui::scroll_area::ScrollSource { drag: egui::scroll_area::DragScroll::Never, ..WHEEL_OFF }
    } else {
        egui::scroll_area::ScrollSource { mouse_wheel: false, ..egui::scroll_area::ScrollSource::ALL }
    };
    // (a phone has its own handle to drag: `scrubber`)
    let bars =
        if app.compact { egui::scroll_area::ScrollBarVisibility::AlwaysHidden } else { egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded };
    let mut scroll =
        egui::ScrollArea::vertical().id_salt("grid-scroll").scroll_source(source).scroll_bar_visibility(bars).auto_shrink([false, false]);
    if let Some(o) = forced {
        scroll = scroll.vertical_scroll_offset(o);
    }
    scroll.show_viewport(ui, |ui, viewport| {
        let limit = (total_h - viewport.height()).max(0.0);
        let target = pages.iter().fold(viewport.top(), |y, step| (y + step * viewport.height()).clamp(0.0, limit));
        let delta = wheel + vec2(0.0, viewport.top() - target);
        if delta != egui::Vec2::ZERO {
            ui.scroll_with_delta_animation(delta, egui::style::ScrollAnimation::none());
        }
        let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), total_h), Sense::hover());
        let origin = area.min;
        app.grid_scroll = Some(viewport.top());
        if let Some(r) = scroll_to {
            ui.scroll_to_rect(r.translate(origin.to_vec2()), None);
        } else if to_top {
            ui.scroll_to_rect(Rect::from_min_size(origin, vec2(1.0, 1.0)), Some(egui::Align::Min));
        }
        // only the rows on screen and a screen above and below it (their thumbnails are prefetched);
        // more of them while a pinch draws the grid smaller
        let seen = zoom.visible(viewport, origin);
        let prefetch = seen.expand2(vec2(0.0, viewport.height()));
        let clip = ui.clip_rect();
        let mut drawn: Vec<(usize, Rect)> = Vec::new();
        // (a photo flying back from the loupe lands in its cell: `homing`)
        let flying = super::detail::homing(ui.ctx()).is_some();
        for row in rows_between(&lay.rows, prefetch.top(), prefetch.bottom()) {
            for i in row.start..row.end {
                let (Some(&id), Some(&rect)) = (ids.get(i), lay.cells.get(i)) else { continue };
                visited += 1;
                if !rect.intersects(prefetch) {
                    continue;
                }
                visible_ids.insert(id);
                let r = zoom.place(i, rect.translate(origin.to_vec2()));
                let onscreen = r.intersects(clip);
                active_seen |= onscreen && Some(id) == active;
                cell(app, ui, id, r, CellView { square, onscreen, ppp, stack: stacks.get(&id).copied() });
                if (app.compact || flying) && onscreen {
                    drawn.push((i, r));
                }
            }
        }
        if let Some(pend) = &dropped {
            let block = Rect::from_min_size(origin + vec2(0.0, lay.height), vec2(avail_w, tiles_h));
            crate::file_drop::reveal_now(ui, block);
            crate::file_drop::paint_block(ui, pend, block, viewport.translate(origin.to_vec2()), crate::file_drop::side(app));
        }
        homing(app, ui, &ids, &drawn, square);
        if app.compact {
            // photos gliding off the screen to places further up or down
            let gone: Vec<usize> = zoom.gliding().filter(|i| !drawn.iter().any(|(d, _)| d == i)).collect();
            for i in gone {
                let (Some(&id), Some(&rect)) = (ids.get(i), lay.cells.get(i)) else { continue };
                let r = zoom.place(i, rect.translate(origin.to_vec2()));
                if r.intersects(clip) {
                    visible_ids.insert(id);
                    cell(app, ui, id, r, CellView { square, onscreen: true, ppp, stack: stacks.get(&id).copied() });
                }
            }
            super::grid_zoom::remember(ui.ctx(), generation, app.ui.grid_columns, drawn);
            if super::detail::pulled(ui.ctx()) <= 0.0 {
                long_press(app, ui, &ids, &lay, origin);
            }
        }
        // back to the top (a tap on the top bar or the status bar), sliding there
        if std::mem::take(&mut app.ui.scroll_top) {
            ui.scroll_to_rect(Rect::from_min_size(origin, vec2(1.0, 1.0)), Some(egui::Align::TOP));
        }
        if app.compact && app.ui.select_mode {
            drag_choose(app, ui, &ids, &lay, origin);
        }
        // date headers (top to bottom); the current group's header sticks to the top while its
        // photos scroll by (not while a pinch moves the photos about)
        let headers: &[Rect] = if zoom.moving() { &[] } else { &lay.headers };
        let first = headers.partition_point(|h| h.bottom() < viewport.top());
        for (g, hr) in headers.iter().enumerate().skip(first) {
            if hr.top() > viewport.bottom() {
                break;
            }
            if let Some(run) = runs.get(g) {
                group_header(app, ui, run, &ids, hr.translate(origin.to_vec2()), false);
            }
        }
        let sticky = headers.partition_point(|h| h.top() <= viewport.top()).checked_sub(1);
        if let Some(g) = sticky
            && let Some(head) = headers.get(g)
            && head.top() < viewport.top()
            && let Some(run) = runs.get(g)
        {
            // pushed up by the next header as it arrives
            let next_top = headers.get(g + 1).map(|h| h.top()).unwrap_or(f32::INFINITY);
            let y = viewport.top().min(next_top - HEADER_H);
            let hr = Rect::from_min_size(pos2(0.0, y), vec2(area.width(), HEADER_H)).translate(origin.to_vec2());
            group_header(app, ui, run, &ids, hr, true);
        }
        if app.compact {
            scrubber(app, ui, viewport, total_h, &ids, &lay);
        }
    });
    // remembered for a new order next pass: the active photo is on screen, or a scroll to it was just asked
    // for and may still be gliding (`SCROLL_SETTLE`)
    let now = ui.ctx().input(|i| i.time);
    let settled = if scroll_to.is_some() {
        (true, now + SCROLL_SETTLE)
    } else if to_top {
        (false, 0.0)
    } else {
        (active_seen || now < settle_until, settle_until)
    };
    ui.ctx().data_mut(|d| d.insert_temp(seen_key, settled));
    app.caches.grid_stats.cells_visited += visited;
    app.renderer.evict_thumbs(&visible_ids);
    let _ = (Color32::BLACK, StrokeKind::Inside, Stroke::NONE);
}

/// The photo let go on its way back from the loupe (`detail::homing`): it flies from where it was
/// to its place in the grid, growing into its square's crop, over the cell (which waits for it).
fn homing(app: &LightcraftApp, ui: &egui::Ui, ids: &[PhotoId], drawn: &[(usize, Rect)], square: bool) {
    let Some(h) = super::detail::homing(ui.ctx()) else { return };
    let Some(&(_, to)) = drawn.iter().find(|(i, _)| ids.get(*i).is_some_and(|id| id.0 == h.photo)) else { return };
    let id = PhotoId(h.photo);
    let tex = app.renderer.textures.get(&Slot::Main).filter(|t| t.photo == id).or_else(|| app.renderer.thumb(id));
    let Some(tex) = tex else { return };
    let now = ui.input(|i| i.time);
    let k = egui::emath::easing::cubic_out((((now - h.since) / super::detail::HOMING_S) as f32).clamp(0.0, 1.0));
    let [tw, th] = tex.size;
    // (a desktop's square cell has the photo inset under its name, fitted as `cell` draws it)
    let to = if square && !app.compact { Rect::from_min_max(to.min + vec2(10.0, 24.0), to.max - vec2(10.0, 10.0)) } else { to };
    let to = if square && app.compact { to } else { super::detail::fit_texture_rect(to, [tw, th]) };
    // (into a phone square the photo's middle, as the cell shows it)
    let full = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    let end = if square && app.compact { cover_uv(tw as f32, th as f32) } else { full };
    let uv = Rect::from_min_max(full.min.lerp(end.min, k), full.max.lerp(end.max, k));
    let r = Rect::from_min_max(h.from.min.lerp(to.min, k), h.from.max.lerp(to.max, k));
    let p = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("grid-homing"))).with_clip_rect(ui.clip_rect());
    p.image(tex.id(), r, uv, Color32::WHITE);
    ui.ctx().request_repaint();
}

/// The photo lifted out of the grid (growing out of it into the loupe, pulled down from the loupe,
/// or flying back into place): its cell leaves the space empty for it.
fn lifted(app: &LightcraftApp, ctx: &egui::Context) -> Option<PhotoId> {
    if let Some(h) = super::detail::homing(ctx) {
        return Some(PhotoId(h.photo));
    }
    if let Some((id, _)) = super::detail::growing(ctx) {
        return Some(id);
    }
    (super::detail::pulled(ctx) > 0.0).then(|| app.session.active()).flatten()
}

/// The scroll offset that shows `jump` (a photo, or the first of a month or year) near the top.
fn jump_offset(app: &LightcraftApp, ids: &[PhotoId], lay: &GridLayout, runs: &[DateRun], jump: &crate::state::GridJump) -> Option<f32> {
    match jump {
        crate::state::GridJump::Photo(id) => {
            let i = ids.iter().position(|x| x.0 == *id)?;
            // (a little below the top, with its date header above it)
            lay.cells.get(i).map(|c| (c.top() - HEADER_H - 8.0).max(0.0))
        }
        crate::state::GridJump::Date(d) => {
            if let Some(g) = runs.iter().position(|r| r.key.starts_with(d.as_str()))
                && let Some(h) = lay.headers.get(g)
            {
                return Some(h.top().max(0.0));
            }
            let i = ids
                .iter()
                .position(|id| app.session.catalog.photo(*id).and_then(|p| p.captured.as_deref()).is_some_and(|c| c.starts_with(d.as_str())))?;
            lay.cells.get(i).map(|c| (c.top() - HEADER_H - 8.0).max(0.0))
        }
    }
}

/// Memory key of a [`DragChoose`] in progress.
const DRAG_CHOOSE: &str = "grid-drag-choose";

/// A sideways drag over the phone's grid while choosing photos.
#[derive(Clone, Debug)]
struct DragChoose {
    /// Where the drag began (index into the grid's photos).
    start: usize,
    /// Choosing (the first photo wasn't chosen) or unchoosing.
    adding: bool,
    /// What was chosen before the drag.
    base: Vec<u64>,
    /// The photo under the finger last frame.
    last: Option<usize>,
}

/// Choosing photos by touch, as iOS Photos does: a drag that sets off sideways from a photo
/// chooses the run of photos from it to the one under the finger (or unchooses them when the
/// first was chosen); an up or down drag scrolls instead.
fn drag_choose(app: &mut LightcraftApp, ui: &egui::Ui, ids: &[PhotoId], lay: &GridLayout, origin: egui::Pos2) {
    let key = egui::Id::unique(DRAG_CHOOSE);
    let (down, press, pos) = ui.input(|i| (i.pointer.primary_down(), i.pointer.press_origin(), i.pointer.interact_pos()));
    let at = |p: egui::Pos2| cell_at(lay, origin, p);
    let mut state: Option<DragChoose> = ui.data(|d| d.get_temp(key));
    if !down {
        if state.is_some() {
            ui.data_mut(|d| d.remove::<DragChoose>(key));
        }
        return;
    }
    if state.is_none()
        && let (Some(o), Some(p)) = (press, pos)
    {
        let d = p - o;
        if d.x.abs() >= 12.0
            && d.x.abs() >= 2.0 * d.y.abs()
            && let Some(start) = at(o)
            && let Some(first) = ids.get(start)
        {
            let adding = !app.session.selection.contains(*first);
            state = Some(DragChoose { start, adding, base: app.session.selection.ids.iter().map(|i| i.0).collect(), last: None });
        }
    }
    let Some(mut s) = state else { return };
    if let Some(cur) = pos.and_then(at)
        && s.last != Some(cur)
    {
        s.last = Some(cur);
        haptics::tap(ui.ctx(), Haptic::Selection);
        // (the run on top of what was chosen before is the engine's, shared with native frontends)
        let _ = app.run("library.chooseRun", json!({"base": s.base, "from": s.start, "to": cur, "adding": s.adding}));
    }
    ui.data_mut(|d| d.insert_temp(key, s));
}

/// The photo (index into the grid's photos) whose cell holds screen point `p`; `origin` is where the
/// grid's content starts on screen.
fn cell_at(lay: &GridLayout, origin: egui::Pos2, p: egui::Pos2) -> Option<usize> {
    let local = p - origin.to_vec2();
    rows_between(&lay.rows, local.y, local.y).iter().flat_map(|r| r.start..r.end).find(|i| lay.cells.get(*i).is_some_and(|c| c.contains(local)))
}

/// Memory key: a long press was answered during the press in progress (its release is not a tap).
const LONG_PRESS: &str = "grid-long-press";
/// How long a finger rests on a photo before choosing starts: iOS's long press.
pub const LONG_PRESS_SECS: f64 = 0.5;
/// How far (points) a finger may wander and still be holding still.
const LONG_PRESS_SLOP: f32 = 10.0;

/// Whether the press in progress (or the one just released) was a long press: its tap is not one.
fn long_pressed(ui: &egui::Ui) -> bool {
    ui.data(|d| d.get_temp::<bool>(egui::Id::unique(LONG_PRESS))).unwrap_or(false)
}

/// A long press on a phone's photo, answered while the finger is still down, as iOS Photos does:
/// it starts choosing photos with that one (while choosing, it chooses or unchooses it), and a drag
/// that follows, in any direction, chooses the run to the photo under the finger (`drag_choose`).
/// egui's own long touch waits 0.8 s, needs a touch screen, and fires only if a frame happens to
/// run then; this one asks for that frame, and a mouse held down works the same.
fn long_press(app: &mut LightcraftApp, ui: &egui::Ui, ids: &[PhotoId], lay: &GridLayout, origin: egui::Pos2) {
    let key = egui::Id::unique(LONG_PRESS);
    let (pressed, down, press, start, pos, now, touches) = ui.input(|i| {
        (
            i.pointer.any_pressed(),
            i.pointer.primary_down(),
            i.pointer.press_origin(),
            i.pointer.press_start_time(),
            i.pointer.interact_pos(),
            i.time,
            i.multi_touch().is_some(),
        )
    });
    if pressed {
        ui.data_mut(|d| d.remove::<bool>(key));
    }
    if !down || touches || long_pressed(ui) {
        return;
    }
    let (Some(o), Some(start), Some(p)) = (press, start, pos) else { return };
    // (a finger held on the scroll handle is scrubbing, not pressing the photo under it)
    if (p - o).length() > LONG_PRESS_SLOP || scrubber_hit(ui).is_some_and(|r| r.contains(o)) {
        return;
    }
    let Some(i) = cell_at(lay, origin, o) else { return };
    let Some(&id) = ids.get(i) else { return };
    let held = now - start;
    if held < LONG_PRESS_SECS {
        // nothing else may come in while the finger rests: wake up when the time is up
        ui.ctx().request_repaint_after(std::time::Duration::try_from_secs_f64(LONG_PRESS_SECS - held).unwrap_or_default());
        return;
    }
    ui.data_mut(|d| d.insert_temp(key, true));
    haptics::tap(ui.ctx(), Haptic::Medium);
    let base: Vec<u64> = if app.ui.select_mode { app.session.selection.ids.iter().map(|p| p.0).collect() } else { Vec::new() };
    let adding = !(app.ui.select_mode && app.session.selection.contains(id));
    if app.ui.select_mode {
        let _ = app.run("library.select", json!({"ids": [id.0], "mode": "toggle"}));
    } else {
        let _ = app.run("view.selectMode", json!({"on": true, "id": id.0}));
    }
    ui.data_mut(|d| d.insert_temp(egui::Id::unique(DRAG_CHOOSE), DragChoose { start: i, adding, base, last: Some(i) }));
}

/// The scroll handle's size (points): a capsule at the grid's right edge, as Lightroom's mobile app
/// and iOS's long lists have it.
const SCRUB_W: f32 = 6.0;
const SCRUB_H: f32 = 48.0;
/// How long the handle stays after the grid stops moving (s).
const SCRUB_LINGER: f64 = 1.4;

/// The scroll handle between frames: the offset last seen, when the grid last moved, and where on
/// the handle the finger holds it (while dragged).
#[derive(Clone, Copy, Debug)]
struct Scrub {
    offset: f32,
    moved_at: f64,
    grab: Option<f32>,
}

impl Default for Scrub {
    fn default() -> Self {
        // (a grid that hasn't moved since it was first drawn shows no handle)
        Scrub { offset: 0.0, moved_at: f64::NEG_INFINITY, grab: None }
    }
}

fn scrub_id() -> egui::Id {
    egui::Id::unique("grid-scrubber")
}

/// Where the scroll handle can be taken hold of (last frame), while it shows.
fn scrubber_hit(ui: &egui::Ui) -> Option<Rect> {
    ui.data(|d| d.get_temp::<Option<Rect>>(scrub_id().with("hit"))).flatten()
}

/// The phone grid's scroll handle (widget `grid:scrubber`): it shows while the grid moves and for a
/// moment after, and dragging it runs through the whole library at once, the month of the photos
/// at the top of the screen in a bubble beside it, as iOS's Photos and Lightroom's mobile app do.
/// It drives egui's own scroll state (`scroll_with_delta_animation`, which also stops a fling), so
/// a tap on the top bar or the status bar still slides back to the top. It only takes a finger on
/// the handle itself, never on the photos at the grid's edge.
fn scrubber(app: &LightcraftApp, ui: &mut egui::Ui, viewport: Rect, content_h: f32, ids: &[PhotoId], lay: &GridLayout) {
    let t = Tokens::get(ui.ctx());
    let key = scrub_id();
    let clip = ui.clip_rect();
    let max = content_h - viewport.height();
    let mut st: Scrub = ui.data(|d| d.get_temp(key)).unwrap_or_default();
    let now = ui.input(|i| i.time);
    // nothing to run through: a screen or two of photos scroll well enough by hand
    if max < viewport.height() || !max.is_finite() {
        ui.data_mut(|d| {
            d.insert_temp(key, Scrub::default());
            d.insert_temp(key.with("hit"), None::<Rect>);
        });
        return;
    }
    if (viewport.top() - st.offset).abs() > 0.5 {
        (st.offset, st.moved_at) = (viewport.top(), now);
    }
    // (it stops above the home indicator, which the grid runs on under)
    let bottom = clip.bottom().min(ui.ctx().content_rect().bottom());
    let travel = (clip.top() + 8.0)..=(bottom - 8.0 - SCRUB_H).max(clip.top() + 8.0);
    let span = (travel.end() - travel.start()).max(1.0);
    let y = travel.start() + (viewport.top() / max).clamp(0.0, 1.0) * span;
    let lingering = now - st.moved_at < SCRUB_LINGER;
    let shown = ui.ctx().animate_bool_with_time(key.with("shown"), lingering || st.grab.is_some(), 0.2);
    if lingering {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
    }
    let hit = Rect::from_min_max(pos2(clip.right() - 44.0, y - 12.0), pos2(clip.right(), y + SCRUB_H + 12.0));
    let live = shown > 0.3 || st.grab.is_some();
    if live {
        let resp = ui.interact(hit, key.with("drag"), Sense::drag());
        register(ui, "grid:scrubber", hit);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::ScrollBar, true, crate::i18n::tr("Scroll")));
        let pointer = ui.input(|i| i.pointer.interact_pos());
        if resp.drag_started()
            && let Some(p) = pointer
        {
            st.grab = Some(p.y - y);
            haptics::tap(ui.ctx(), Haptic::Selection);
        }
        if resp.dragged()
            && let (Some(p), Some(g)) = (pointer, st.grab)
        {
            let top = (p.y - g).clamp(*travel.start(), *travel.end());
            let want = (top - travel.start()) / span * max;
            // (an instant scroll by the difference: egui keeps the offset, and a fling still under
            // way is stopped)
            ui.scroll_with_delta_animation(vec2(0.0, viewport.top() - want), egui::style::ScrollAnimation::none());
            st.moved_at = now;
        }
        if resp.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
            st.grab = None;
        }
    } else {
        st.grab = None;
    }
    ui.data_mut(|d| {
        d.insert_temp(key, st);
        d.insert_temp(key.with("hit"), live.then_some(hit));
    });
    if shown <= 0.0 {
        return;
    }
    // the handle: a capsule that widens while held
    let held = ui.ctx().animate_bool_with_time(key.with("held"), st.grab.is_some(), 0.15);
    let w = SCRUB_W + 3.0 * held;
    let handle = Rect::from_min_size(pos2(clip.right() - 5.0 - w, y), vec2(w, SCRUB_H));
    let p = ui.painter();
    let ink = if Tokens::is_dark(ui.ctx()) { Color32::WHITE } else { Color32::from_gray(30) };
    p.rect_filled(handle.expand(1.0), w / 2.0 + 1.0, Color32::from_black_alpha((60.0 * shown) as u8));
    p.rect_filled(handle, w / 2.0, ink.gamma_multiply(0.85 * shown));
    // while held: the month at the top of the screen beside it
    if held > 0.0
        && let Some(row) = rows_between(&lay.rows, viewport.top(), viewport.top() + 1.0).first()
        && let Some(captured) = ids.get(row.start).and_then(|id| app.session.catalog.photo(*id)).and_then(|p| p.captured.clone())
        && let Some(month) = captured.get(..7)
    {
        let label = crate::i18n::date_group_label(month, false);
        let g = p.layout_no_wrap(label, t.semibold(15.0), t.text);
        let bubble = Rect::from_min_size(pos2(handle.left() - 14.0 - g.size().x - 28.0, handle.center().y - 18.0), vec2(g.size().x + 28.0, 36.0));
        let mut p = p.clone().with_layer_id(egui::LayerId::new(egui::Order::Foreground, key.with("bubble")));
        p.set_opacity(held);
        crate::glass::paint(&p, bubble, 18.0, None, 0.0);
        p.galley(bubble.center() - g.size() / 2.0, g, t.text);
    }
}

/// How long a scroll to the active photo may glide (egui's scroll animation lasts a fraction of a second):
/// until then the photo counts as being on screen for the next new order.
const SCROLL_SETTLE: f64 = 0.5;

/// What a scrolling photo strip (the grid, the filmstrip) showed last pass, to tell what changed.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Seen {
    pub active: Option<PhotoId>,
    pub source: lightcraft_engine::LibrarySource,
    /// Which order the photos were in (key, direction, shuffle seed): see [`arrangement`].
    pub order: (SortKey, bool, u64),
    /// The date grouping chosen, and what it comes to at the thumbnail size (`Auto` is days, months or years).
    pub group: GroupBy,
    pub shown: GroupBy,
}

impl Seen {
    /// What the grid shows: the order and the date headers that lay it out.
    pub(crate) fn grid(app: &LightcraftApp) -> Self {
        Self::of(&app.session.sort, app.session.source, app.session.selection.active, Some(app.ui.thumb_size))
    }

    /// What the filmstrip shows: the order (it has no date headers).
    pub(crate) fn strip(app: &LightcraftApp) -> Self {
        Self::of(&app.session.sort, app.session.source, app.session.selection.active, None)
    }

    /// `thumb_size` is the grid's thumbnail size, which resolves its date grouping; `None` is the filmstrip.
    fn of(sort: &lightcraft_catalog::Sort, source: lightcraft_engine::LibrarySource, active: Option<PhotoId>, thumb_size: Option<f32>) -> Self {
        let (order, group) = arrangement(sort, source, thumb_size.is_some());
        let shown = thumb_size.map_or(group, |size| resolve_group(group, size));
        Seen { active, source, order, group, shown }
    }
}

/// What the person chose that moves the photos in this source: the key, the direction and (only for a
/// shuffle) its seed; and, in the grid, the date grouping of a source that shows date headers (a date
/// key, Recently Added; not Recently Deleted), which moves photos around the layout though not in the
/// order. Recently Added is always newest import first, so its sort does not matter. A seed or grouping
/// the view ignores changes nothing the person can see. (`Auto` is compared as `Auto`, not as the day,
/// month or year it comes to at this thumbnail size, so dragging the size slider never counts.)
fn arrangement(sort: &lightcraft_catalog::Sort, source: lightcraft_engine::LibrarySource, grid: bool) -> ((SortKey, bool, u64), GroupBy) {
    use lightcraft_engine::LibrarySource;
    let order = match source {
        LibrarySource::RecentlyAdded => (SortKey::ImportDate, false, 0),
        _ => (sort.key, sort.ascending, if sort.key == SortKey::Random { sort.seed } else { 0 }),
    };
    let dated = match source {
        LibrarySource::RecentlyDeleted => false,
        LibrarySource::RecentlyAdded => true,
        _ => matches!(sort.key, SortKey::CaptureDate | SortKey::ImportDate | SortKey::EditDate),
    };
    (order, if grid && dated { sort.group } else { GroupBy::Auto })
}

/// What a scrolling photo strip does on this pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Follow {
    /// The scroll position is the user's.
    Stay,
    /// Bring the active photo into view.
    Active,
    /// The person asked for another arrangement (a sort, a reshuffle, a date grouping) and nothing
    /// else changed: the photos moved. The grid brings the active photo into view if it was on screen
    /// before, else it starts over at the top. The filmstrip has no start-over: it centres the active
    /// photo when it is outside the strip's view, and does nothing without an active photo.
    NewOrder,
}

/// Should a scrolling photo strip (`key`: the grid, the filmstrip) bring the active photo into
/// view on this pass? Yes when the active photo changed since the strip was last drawn, or when
/// the strip was not drawn on the previous pass (view switch, panel shown again), or when the
/// person asked for another arrangement (sort key, direction, shuffle or date grouping; the grid
/// then brings the photo into view only if it was on screen, else starts at the top, see
/// [`Follow::NewOrder`]). Otherwise the scroll position
/// is the user's: time passing, finished renders, edits to the photo (even one that moves it in
/// the order, a rating under a rating sort) or a released scroll bar never move it (issue #11).
pub(crate) fn follow_active(ctx: &egui::Context, key: egui::Id, now: Seen) -> Follow {
    let pass = ctx.cumulative_pass_nr();
    let last: Option<(Seen, u64)> = ctx.data(|d| d.get_temp(key));
    ctx.data_mut(|d| d.insert_temp(key, (now, pass)));
    match last {
        Some((was, drawn)) => follow_changed(was, drawn, now, pass),
        None => Follow::Active,
    }
}

/// Scroll when the active photo changes, the strip was not drawn last pass, or the same photo
/// sits in a different library source (another album) (#1142); a new order alone is [`Follow::NewOrder`].
pub(crate) fn follow_changed(was: Seen, drawn: u64, now: Seen, pass: u64) -> Follow {
    // another grouping counts when the choice changed and what it comes to at this size did too
    // (`Month` picked while `Auto` already comes to months lays out nothing again; `Day` is not `Auto`
    // at day size, which folds sparse neighbouring days into one header)
    let regrouped = was.group != now.group && was.shown != now.shown;
    if was.active != now.active || was.source != now.source || drawn + 1 < pass {
        Follow::Active
    } else if was.order != now.order || regrouped {
        Follow::NewOrder
    } else {
        Follow::Stay
    }
}

/// How far a mouse wheel scrolls a photo strip this frame (`area`: its rect on screen; `span`: its visible height, or
/// width when `sideways`), for `Ui::scroll_with_delta_animation` inside its `ScrollArea`, which reads no wheel itself
/// ([`WHEEL_OFF`]). A notch scrolls [`crate::theme::WHEEL_STRIP_SHARE`] (a third) of `span`, as in Lightroom (about two
/// rows of a six-row grid), instead of the [`crate::theme::WHEEL_LINE_POINTS`] a side panel scrolls. Not whole rows:
/// the photos land somewhere else after each notch, so the move shows. It jumps at once instead of gliding, so the
/// photos stay sharp while scrolling. Trackpads report points and scroll those points. A vertical wheel scrolls a
/// `sideways` strip. A wheel with Cmd, Ctrl or Alt held is no scroll here (it zooms, or is someone else's).
pub(crate) fn wheel_step(ui: &egui::Ui, _key: egui::Id, area: Rect, span: f32, sideways: bool) -> egui::Vec2 {
    if !ui.rect_contains_pointer(area) || !span.is_finite() {
        return egui::Vec2::ZERO;
    }
    let step = span * crate::theme::WHEEL_STRIP_SHARE;
    let delta = ui.input(|i| {
        i.events.iter().fold(egui::Vec2::ZERO, |sum, e| match e {
            egui::Event::MouseWheel { unit, delta, modifiers, .. }
                if delta.is_finite() && !modifiers.command && !modifiers.ctrl && !modifiers.alt && !modifiers.mac_cmd =>
            {
                match unit {
                    egui::MouseWheelUnit::Line if *modifiers == egui::Modifiers::NONE => sum + *delta * step,
                    egui::MouseWheelUnit::Line => sum,
                    egui::MouseWheelUnit::Point => sum + *delta,
                    egui::MouseWheelUnit::Page => sum + *delta * span,
                }
            }
            _ => sum,
        })
    });
    if sideways { egui::vec2(delta.x + delta.y, 0.0) } else { egui::vec2(0.0, delta.y) }
}

/// Have the grid and the filmstrip bring the active photo into view on their next pass, as if it
/// had just changed (Show in Folders, when the photo was already active in a folder already shown).
pub(crate) fn follow_active_again(ctx: &egui::Context) {
    ctx.data_mut(|d| {
        d.remove::<(Seen, u64)>(egui::Id::unique("grid-follow-active"));
        d.remove::<(Seen, u64)>(egui::Id::unique("film-follow-active"));
    });
}

/// The scroll sources of the photo strips' `ScrollArea`s: the bar and touch drags, but not the wheel, which
/// [`wheel_step`] reads (egui's own glide of a notch would add to the notch's third).
pub(crate) const WHEEL_OFF: egui::scroll_area::ScrollSource =
    egui::scroll_area::ScrollSource { scroll_bar: true, drag: egui::scroll_area::DragScroll::OnTouch, mouse_wheel: false };

/// Height of a date header row (points).
pub const HEADER_H: f32 = 40.0;

/// Space between the phone's square tiles (points).
pub const TILE_GAP: f32 = 2.0;

/// Cell rectangles (one per photo, in order), date-header rectangles (one per group, top to
/// bottom), the rows of cells (top to bottom, for finding the visible ones by binary search) and
/// the total height of the grid content.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GridLayout {
    pub cells: Vec<Rect>,
    pub headers: Vec<Rect>,
    pub rows: Vec<GridRow>,
    pub height: f32,
}

/// The cell straight above (`down` false) or below cell `i`: in the adjacent row, the one whose
/// centre is nearest horizontally (justified rows don't line up in columns). None in the first /
/// last row or for an index outside the layout.
pub fn vertical_neighbor(lay: &GridLayout, i: usize, down: bool) -> Option<usize> {
    let row = lay.rows.iter().position(|r| (r.start..r.end).contains(&i))?;
    let next = if down { row.checked_add(1)? } else { row.checked_sub(1)? };
    let target = lay.rows.get(next)?;
    let x = lay.cells.get(i)?.center().x;
    (target.start..target.end).filter_map(|k| Some((k, (lay.cells.get(k)?.center().x - x).abs()))).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(k, _)| k)
}

/// Up / Down in the grids: how many photos `library.up` / `library.down` move to reach the cell
/// above / below the active one in the grid as last laid out; None when the grid isn't laid out
/// for the current photos (the filmstrip then steps one photo).
pub fn row_distance(app: &mut LightcraftApp, down: bool) -> Option<u64> {
    if !matches!(app.ui.view, ViewMode::PhotoGrid | ViewMode::SquareGrid) {
        return None;
    }
    let active = app.session.selection.active?;
    let (generation, ids) = app.session.visible_shared();
    let i = ids.iter().position(|x| *x == active)?;
    let (key, lay) = app.caches.grid.layout.as_ref()?;
    if key.0.0 != generation {
        return None;
    }
    // at the top / bottom row there's no cell to go to: stay put rather than step sideways
    let j = vertical_neighbor(lay, i, down).unwrap_or(i);
    Some(j.abs_diff(i) as u64)
}

/// One row of cells: `cells[start..end]`, between `top` and `bottom`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridRow {
    pub top: f32,
    pub bottom: f32,
    pub start: usize,
    pub end: usize,
}

/// The grouping actually shown: `Auto` is days with large thumbnails (`GroupBy::Auto` itself, which
/// folds neighbouring sparse days of a month under one header), months with medium ones and years
/// when zoomed far out. An explicit day, month or year is never folded.
pub fn resolve_group(by: GroupBy, thumb_size: f32) -> GroupBy {
    match by {
        GroupBy::Auto if thumb_size >= 150.0 => GroupBy::Auto,
        GroupBy::Auto if thumb_size >= 110.0 => GroupBy::Month,
        GroupBy::Auto => GroupBy::Year,
        other => other,
    }
}

/// Lay out the grid: `aspects` (width / height per photo; ignored for the square grid) in
/// `groups` (`(start, count)` runs; empty = one group without a header), `avail_w` wide, rows
/// about `target` high (square cells about `target` wide). Every group starts on a new row
/// below its header. Justified rows fill the width exactly except a group's last row, which keeps
/// the target height.
pub fn layout(aspects: &[f32], groups: &[(usize, usize)], avail_w: f32, target: f32, square: bool, tiles: bool) -> GridLayout {
    let n = aspects.len();
    let whole = [(0, n)];
    let (groups, headed) = if groups.is_empty() { (&whole[..], false) } else { (groups, true) };
    let gap = if tiles {
        TILE_GAP
    } else if square {
        1.0
    } else {
        6.0
    };
    // phone tiles run to the screen's edges
    let left = if tiles { 0.0 } else { 4.0 };
    let mut out = GridLayout { cells: vec![Rect::NOTHING; n], headers: Vec::with_capacity(groups.len()), rows: Vec::new(), height: 0.0 };
    let mut y = 4.0f32;
    for &(start, count) in groups {
        let end = (start + count).min(n);
        if headed {
            out.headers.push(Rect::from_min_size(pos2(0.0, y), vec2(avail_w + 8.0, HEADER_H)));
            y += HEADER_H;
        }
        if start >= end {
            continue;
        }
        if square {
            let cols = ((avail_w + gap) / (target + gap)).floor().max(1.0);
            let cw = (avail_w - gap * (cols - 1.0)) / cols;
            for i in start..end {
                let k = (i - start) as f32;
                let (c, r) = (k % cols, (k / cols).floor());
                out.cells[i] = Rect::from_min_size(pos2(left + c * (cw + gap), y + r * (cw + gap)), vec2(cw, cw));
            }
            let per_row = (cols as usize).max(1);
            for (r, row_start) in (start..end).step_by(per_row).enumerate() {
                let top = y + r as f32 * (cw + gap);
                out.rows.push(GridRow { top, bottom: top + cw, start: row_start, end: (row_start + per_row).min(end) });
            }
            let rows = ((end - start) as f32 / cols).ceil();
            y += rows * (cw + gap);
        } else {
            // justified rows: accumulate aspect ratios until the row is full
            let mut i = start;
            while i < end {
                let mut sum = 0.0;
                let mut j = i;
                while j < end {
                    sum += aspects[j].max(0.05);
                    let h = (avail_w - gap * (j - i) as f32) / sum;
                    j += 1;
                    if h <= target {
                        break;
                    }
                }
                let row_h = (avail_w - gap * (j - i - 1) as f32) / sum;
                let h = if j < end || row_h <= target { row_h } else { target };
                let mut x = 4.0;
                for k in i..j {
                    let w = aspects[k].max(0.05) * h;
                    out.cells[k] = Rect::from_min_size(pos2(x, y), vec2(w, h));
                    x += w + gap;
                }
                out.rows.push(GridRow { top: y, bottom: y + h, start: i, end: j });
                y += h + gap;
                i = j;
            }
        }
        if headed {
            y += 8.0;
        }
    }
    out.height = y;
    out
}

/// The ring round a selected photo, drawn outside `photo`. The active one is 3 pt in
/// [`Tokens::ring_active`] with a 1 pt line in [`Tokens::ring_inner`] over its inner edge, against
/// the photo (so the ring reads on a white photo and on a black one). The others are a single 1.5 pt line in
/// [`Tokens::ring_selected`]; the two are told apart by weight, not by lightness alone.
pub(crate) fn selection_ring(p: &egui::Painter, t: &Tokens, photo: Rect, state: lightcraft_engine::SelectionState) {
    use lightcraft_engine::SelectionState;
    match state {
        SelectionState::Active => {
            // both on the same rect, so no seam opens between them at a fractional scale
            p.rect_stroke(photo, 0.0, Stroke::new(3.0, t.ring_active), StrokeKind::Outside);
            p.rect_stroke(photo, 0.0, Stroke::new(1.0, t.ring_inner), StrokeKind::Outside);
        }
        SelectionState::Selected => {
            p.rect_stroke(photo, 0.0, Stroke::new(1.5, t.ring_selected), StrokeKind::Outside);
        }
        SelectionState::NotSelected => {}
    }
}

/// A date header: "Wednesday, 30 September 2026 · 12 photos" (a fold of sparse days reads
/// "September 2026, 1–18 · 5 photos"). Clicking it selects the group (Cmd/Shift: adds to the
/// selection).
fn group_header(app: &mut LightcraftApp, ui: &mut egui::Ui, run: &DateRun, ids: &[PhotoId], r: Rect, pinned: bool) {
    let t = Tokens::get(ui.ctx());
    // the header's name is the text it shows (date, then count), so Voice Control's "click Sunday" finds it
    let label = crate::i18n::date_group_label(&run.key, false);
    // (a run of stacks counts the photos in them)
    let n = run.photos.max(run.count);
    let count = crate::i18n::tr_format!("· {n} photo{}", if n == 1 { "" } else { "s" }, n = n);
    // sizing and SDK measuring passes only paint: they sense, publish and act on nothing
    let resp = host::live(ui).then(|| host::target(ui, ("group-header", run.start, pinned), r, host::Target::new(format!("{label} {count}"))));
    if !pinned && let Some(resp) = &resp {
        crate::widgets::register_response(format!("group:{}", if run.key.is_empty() { "unknown" } else { &run.key }), r, resp);
    }
    let hovered = resp.as_ref().is_some_and(|resp| resp.hovered());
    let p = ui.painter();
    if pinned {
        p.rect_filled(r, 0.0, t.canvas);
        p.hline(r.x_range(), r.bottom(), Stroke::new(1.0, t.divider));
    }
    let g = p.layout_no_wrap(label, Tokens::role(ui, TypeRole::Title), if hovered { t.text } else { t.text_label });
    let x = r.left() + 8.0;
    let gw = g.size().x;
    p.galley(pos2(x, r.center().y - g.size().y / 2.0), g, t.text);
    p.text(pos2(x + gw + 10.0, r.center().y), Align2::LEFT_CENTER, count, Tokens::role(ui, TypeRole::Label), t.text_dim);
    if resp.is_some_and(|resp| resp.clicked()) {
        let group: Vec<u64> = ids[run.start..(run.start + run.count).min(ids.len())].iter().map(|p| p.0).collect();
        let m = ui.input(|i| i.modifiers);
        let mode = if m.command || m.shift { "add" } else { "replace" };
        let _ = app.run("library.select", json!({"ids": group, "mode": mode}));
    }
}

/// Request a grid/filmstrip thumbnail at `priority` (the shared rules:
/// [`lightcraft_apphost::render::Scheduler::request_thumb`]).
pub fn request_thumb(app: &mut LightcraftApp, id: PhotoId, size: usize, priority: u32) {
    // (the grid's trim keeps what any view asked for in this frame or the last, see `evict_thumbs`)
    app.renderer.thumb_asked(id);
    let built = app.renderer.request_thumb(&mut app.session, id, size, priority);
    #[cfg(test)]
    if built {
        app.renderer.thumb_jobs_built += 1;
    }
    #[cfg(not(test))]
    let _ = built;
}

#[cfg(test)]
pub(crate) use lightcraft_apphost::render::skips_the_real_render;
/// Rendered thumbnails replacing embedded previews: after everything on screen.
pub const BACKGROUND_THUMB_PRIORITY: u32 = lightcraft_apphost::render::BACKGROUND_THUMB_PRIORITY;
/// A thumbnail in the grid's reach above and below the screen (everything above this is on screen or wanted now).
pub const PREFETCH_THUMB_PRIORITY: u32 = lightcraft_apphost::render::PREFETCH_THUMB_PRIORITY;

/// A photo that might be sensitive, obscured (Blur Sensitive Photos): a coarse mosaic of its own colours
/// under a dark veil, and an eye with a slash. Opening it shows it as it is.
// ponytail: a mosaic, not a gaussian blur (egui has no blur); a GPU blur pass if it should look softer.
/// Above the Possibly Sensitive photos: what they are, Hide All, and the blur switch.
fn sensitive_bar(app: &mut LightcraftApp, ui: &mut egui::Ui, n: usize) {
    let t = Tokens::get(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        ui.add_space(20.0);
        let text = if n == 0 {
            crate::i18n::tr("Nothing here looks sensitive.").to_string()
        } else {
            crate::i18n::tr_format!("{n} photos might be sensitive. Nothing is hidden until you choose.", n = n)
        };
        ui.label(egui::RichText::new(text).color(t.text_dim));
        if n > 0 {
            let r = ui.button(crate::i18n::tr("Hide All"));
            register(ui, "button:hideSensitive", r.rect);
            if r.clicked()
                && let Err(e) = app.run("library.hideSensitive", json!({}))
            {
                app.toast(ui.ctx(), e);
            }
        }
        let mut blur = app.session.blur_sensitive;
        let r = ui.checkbox(&mut blur, crate::i18n::tr("Blur Sensitive Photos"));
        register(ui, "check:blurSensitive", r.rect);
        if r.changed()
            && let Err(e) = app.run("library.setBlurSensitive", json!({"on": blur}))
        {
            app.toast(ui.ctx(), e);
        }
    });
    ui.add_space(6.0);
}

/// Whether `id` is drawn obscured: Blur Sensitive Photos is on and the model flagged it.
pub(crate) fn obscured(app: &mut LightcraftApp, id: PhotoId) -> bool {
    app.session.blur_sensitive && app.session.sensitive_ids().contains(&id)
}

pub(crate) fn paint_obscured(p: &egui::Painter, tex: egui::TextureId, r: Rect, uv: Rect, fade: f32) {
    const N: usize = 8;
    let mut mesh = egui::Mesh::with_texture(tex);
    let tint = Color32::WHITE.gamma_multiply(fade);
    for j in 0..N {
        for i in 0..N {
            let at = |a: usize, b: usize| vec2(a as f32 / N as f32, b as f32 / N as f32);
            let tile = Rect::from_min_max(r.lerp_inside(at(i, j)), r.lerp_inside(at(i + 1, j + 1)));
            // (each tile one colour: the one at its middle)
            let c = uv.lerp_inside((at(i, j) + at(i + 1, j + 1)) / 2.0);
            mesh.add_rect_with_uv(tile, Rect::from_min_max(c, c), tint);
        }
    }
    p.add(mesh);
    p.rect_filled(r, 0.0, Color32::from_black_alpha((110.0 * fade) as u8));
    let s = (r.width().min(r.height()) * 0.28).clamp(12.0, 36.0);
    paint(p, Rect::from_center_size(r.center(), vec2(s, s)), Icon::EyeOff, Color32::WHITE.gamma_multiply(fade));
}

fn cell(app: &mut LightcraftApp, ui: &mut egui::Ui, id: PhotoId, r: Rect, view: CellView) {
    let CellView { square, onscreen, ppp, stack } = view;
    let t = Tokens::get(ui.ctx());
    let Some(photo) = app.session.catalog.photo(id).cloned() else { return };
    // (the photo is out of its place: in the loupe being pulled down, or flying back)
    if lifted(app, ui.ctx()) == Some(id) {
        register(ui, format!("thumb:{}", id.0), r);
        return;
    }
    let state = app.session.selection.state_of(id);
    let selected = state != lightcraft_engine::SelectionState::NotSelected;
    let tiles = square && app.compact;
    let p = ui.painter();
    let img_rect = if tiles {
        r
    } else if square {
        let base = if selected { t.cell_selected } else { t.cell };
        p.rect_filled(r, 0.0, crate::theme::label_background(base, photo.label, selected));
        Rect::from_min_max(r.min + vec2(10.0, 24.0), r.max - vec2(10.0, 10.0))
    } else {
        r
    };
    let flags = ThumbFlags { state, onscreen, ppp, aspect: photo_aspect(Some(&*photo)) };
    let (photo_rect, failure) = paint_cell_thumbnail(app, p, &t, id, img_rect, flags);
    if state == lightcraft_engine::SelectionState::Active
        && let Some(tex) = app.renderer.thumb(id)
    {
        super::detail::note_tile(ui.ctx(), id, photo_rect, tile_uv(tex.size, tiles));
    }
    let mut spoken = photo_spoken(&app.session.catalog, &photo);
    if thumb_loading(app, id) {
        spoken.push_str(&format!(", {}", crate::i18n::tr("Thumbnail loading")));
    }
    // sizing and SDK measuring passes only paint: they sense, publish and act on nothing. A selectable list item, as
    // the filmstrip's thumbnail (`widgets::announce_cell`)
    let resp = host::live(ui).then(|| {
        if app.compact {
            // (a phone's cells take only taps and long presses: a drag scrolls the grid)
            let resp = ui.interact(r, egui::Id::unique(("cell", id.0)), Sense::click());
            crate::widgets::announce_cell(&resp, spoken, selected);
            resp
        } else {
            host::target(ui, ("cell", id.0), r, host::Target::new(spoken).drag().selected(selected).list_item()).response
        }
    });
    if let Some(resp) = &resp {
        crate::widgets::register_response(format!("thumb:{}", id.0), r, resp);
        super::second::thumbnail(app, id, resp);
    }
    let hovered = resp.as_ref().is_some_and(|resp| resp.hovered());
    let p = ui.painter();
    // labels and badges
    paint_cell_caption(app, p, &t, &photo, r, square && !tiles);
    // Stars on hover: the decision marks (flag, colour label) always show; the stars and the edited
    // mark only while the photo is hovered or selected, so a mostly rated library stays clean.
    let engaged = hovered || selected;
    let (show_marks, show_extras) = match app.ui.settings.grid_badges {
        crate::state::GridBadges::Auto => (true, engaged),
        crate::state::GridBadges::Always => (true, true),
        crate::state::GridBadges::Never => (false, false),
    };
    let overlay = crate::thumb::Thumb {
        marks_scale: 1.0,
        surface: crate::thumb::Surface::Grid,
        photo: &photo,
        rect: photo_rect,
        stack,
        marks: show_marks,
        extras: show_extras,
        hot: engaged,
        failure,
        surround: square && !tiles,
    };
    let badge = crate::thumb::overlay(app, ui, &overlay);
    if app.compact && app.ui.select_mode && app.ui.keyword_painter.is_none() {
        check_badge(ui, img_rect, selected, &t, egui::Id::unique(("check", id.0)));
    }
    if let Some(resp) = &resp {
        cell_interaction(app, ui, resp, id, badge);
    }
}

/// What a screen reader says for a photo's thumbnail, in the grid and in the filmstrip: the file,
/// then rating / flag / label.
pub(crate) fn photo_spoken(catalog: &lightcraft_catalog::Catalog, photo: &lightcraft_catalog::Photo) -> String {
    let mut spoken = photo.file_name.clone();
    if photo.rating > 0 {
        spoken.push_str(&crate::thumb::spoken_rating(photo.rating));
    }
    match photo.flag {
        lightcraft_catalog::Flag::Pick => spoken.push_str(crate::i18n::tr(", picked")),
        lightcraft_catalog::Flag::Reject => spoken.push_str(crate::i18n::tr(", rejected")),
        lightcraft_catalog::Flag::None => {}
    }
    if let Some(l) = photo.label {
        spoken.push_str(&crate::i18n::tr_format!(", {} label", crate::i18n::color_label(catalog, l)));
    }
    spoken
}

/// The part of a `size` thumbnail its cell shows: all of it, or (`tiles`: a phone's squares) its middle.
fn tile_uv([w, h]: [usize; 2], tiles: bool) -> Rect {
    if tiles { cover_uv(w as f32, h as f32) } else { Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)) }
}

/// Paint photo `id`'s thumbnail in `img_rect` (or its placeholder), with its selection ring, and ask for it. Returns
/// where the photo is, and why there is no picture when there will be none.
pub(super) fn paint_cell_thumbnail(
    app: &mut LightcraftApp,
    p: &egui::Painter,
    t: &Tokens,
    id: PhotoId,
    img_rect: Rect,
    flags: ThumbFlags,
) -> (Rect, Option<String>) {
    let ThumbFlags { state, onscreen, ppp, aspect } = flags;
    let tiles = app.compact && app.ui.view == ViewMode::SquareGrid;
    let size = thumb_px(img_rect.width().max(img_rect.height()), ppp);
    request_thumb(app, id, size, if onscreen { 10 } else { PREFETCH_THUMB_PRIORITY });
    // (choosing by touch draws its own frame: `check_badge`)
    let choosing = app.compact && app.ui.select_mode;
    // (a phone's tiles touch: their rings are inside them, in the page's text colour, white on the
    // dark pages and black on the light ones; elsewhere the theme's selection rings, outside)
    let rings = if Tokens::is_dark(p.ctx()) { (Color32::WHITE, Color32::from_gray(170)) } else { (t.text, t.text_dim) };
    let blur = obscured(app, id);
    let fade_id = egui::Id::unique(("thumb-in", id.0));
    if let Some(tex) = app.renderer.thumb(id) {
        // Preserve the decoded preview's ratio when it differs from the catalog dimensions
        // (phone tiles: the photo fills its square, the long side cropped).
        let fit = if tiles { img_rect } else { super::detail::fit_texture_rect(img_rect, tex.size) };
        let uv = tile_uv(tex.size, tiles);
        // a thumbnail that was not there yet fades in (one that was, shows at once: it has no stored 0)
        let fade = if app.compact { p.ctx().animate_bool_with_time(fade_id, true, 0.2) } else { 1.0 };
        // (Blur Sensitive Photos: a photo the sensitive-content model flagged)
        if blur {
            paint_obscured(p, tex.id(), fit, uv, fade);
            crate::widgets::register_geometry(p.ctx(), format!("blurred:{}", id.0), fit);
        } else {
            p.image(tex.id(), fit, uv, Color32::WHITE.gamma_multiply(fade));
        }
        // a hidden photo shown with the rest (Show Hidden)
        if app.session.catalog.photo(id).is_some_and(|photo| photo.hidden) {
            let s = (fit.width().min(fit.height()) * 0.16).clamp(12.0, 20.0);
            let at = Rect::from_min_size(fit.left_top() + vec2(5.0, 5.0), vec2(s, s));
            p.rect_filled(at.expand(3.0), 4.0, Color32::from_black_alpha(140));
            paint(p, at, Icon::EyeOff, Color32::WHITE);
        }
        tile_ring(p, t, fit, state, (tiles, choosing), rings);
        return (fit, None);
    }
    // (a phone's tiles are filled by their photo, whatever its shape)
    let ph = if tiles { img_rect } else { crate::thumb::placeholder_rect(img_rect, aspect) };
    crate::thumb::paint_placeholder(p, ph, t);
    if app.compact {
        let _ = p.ctx().animate_bool_with_time(fade_id, false, 0.0);
    }
    // not drawn yet (or unreadable): the selection is still visible
    tile_ring(p, t, ph, state, (tiles, choosing), rings);
    // (unreadable / missing file: the overlay marks it and says why)
    let failure = app.renderer.thumb_failure(id).map(str::to_owned);
    if failure.is_none() && thumb_may_arrive(app, id) {
        paint_loading_cue(p, t, img_rect, ph, "badge:loading:", id.0);
    }
    (ph, failure)
}

/// Whether a thumbnail of `id` can still arrive, so its placeholder says so with the loading cue: no
/// thumbnail job is ever asked for a video (`Session::thumb_job`: the image decoders can't read one), and
/// its placeholder stays plain; nor for a photo the catalog no longer has.
pub(crate) fn thumb_may_arrive(app: &LightcraftApp, id: PhotoId) -> bool {
    app.session.catalog.photo(id).is_some_and(|p| !p.is_video())
}

/// Whether `id`'s cell is waiting for its thumbnail: none is drawn, none failed, and one can still arrive (what the
/// loading cue shows, and what the cell's and the filmstrip tile's accessible names say).
pub(crate) fn thumb_loading(app: &LightcraftApp, id: PhotoId) -> bool {
    app.renderer.thumb(id).is_none() && app.renderer.thumb_failure(id).is_none() && thumb_may_arrive(app, id)
}

/// A quiet cue on a thumbnail's placeholder while the picture is still on its way (an unreadable one
/// shows the failure mark instead): three small dots in the middle, in the icon color (3:1 on every theme's placeholder). It stands still, so
/// Reduce motion has nothing to stop. It is left off tiles too small to hold it: judged by the
/// `tile` (the placeholder's cell, smaller than 32 pt either way) and by the `rect` (the
/// placeholder, which must have room for the dots). Registered as `{prefix}{id}` (the grid's
/// `badge:loading:{id}`, the filmstrip's `film:badge:loading:{id}`).
pub(crate) fn paint_loading_cue(p: &egui::Painter, t: &Tokens, tile: Rect, rect: Rect, prefix: &str, id: u64) {
    const RADIUS: f32 = 1.75;
    const GAP: f32 = 7.0;
    const CUE_W: f32 = 2.0 * (GAP + RADIUS);
    const CUE_H: f32 = 2.0 * RADIUS;
    if tile.width().min(tile.height()) < 32.0 || rect.width() < CUE_W || rect.height() < CUE_H {
        return;
    }
    let middle = rect.center();
    for dx in [-GAP, 0.0, GAP] {
        p.circle_filled(middle + vec2(dx, 0.0), RADIUS, t.icon);
    }
    crate::widgets::register_geometry(p.ctx(), format!("{prefix}{id}"), Rect::from_center_size(middle, vec2(CUE_W, CUE_H)));
}

/// The name (or exposure, or date) and the file format over a square cell's photo.
fn paint_cell_caption(app: &LightcraftApp, p: &egui::Painter, t: &Tokens, photo: &lightcraft_catalog::Photo, r: Rect, square: bool) {
    if square && app.ui.show_filenames {
        let m = &photo.meta;
        let name = match app.ui.grid_info.as_str() {
            "exposure" => {
                let parts: Vec<String> = [
                    // whole seconds read "8 s"; fractions as written ("1/250")
                    (!m.shutter.is_empty())
                        .then(|| if m.shutter.contains('/') || m.shutter.ends_with('s') { m.shutter.clone() } else { format!("{} s", m.shutter) }),
                    m.aperture.map(|a| format!("f/{a:.1}").replace(".0", "")),
                    m.iso.map(|i| format!("ISO {i}")),
                    m.focal_mm.map(|f| format!("{f:.0} mm")),
                ]
                .into_iter()
                .flatten()
                .collect();
                if parts.is_empty() { "—".to_string() } else { parts.join(" · ") }
            }
            "date" => photo.captured.as_deref().map(crate::i18n::display_time).unwrap_or_else(|| crate::i18n::tr("No date").into()),
            _ => photo.file_name.rsplit_once('.').map(|(n, _)| n.to_string()).unwrap_or(photo.file_name.clone()),
        };
        p.text(pos2(r.left() + 8.0, r.top() + 12.0), Align2::LEFT_CENTER, name, Tokens::role_ctx(p.ctx(), TypeRole::Caption), t.text_dim);
        let fmt = photo.format.clone();
        let g = p.layout_no_wrap(fmt, Tokens::role_ctx(p.ctx(), TypeRole::Caption), t.text_label);
        let br = Rect::from_min_size(pos2(r.right() - g.size().x - 14.0, r.top() + 5.0), g.size() + vec2(8.0, 3.0));
        p.rect_filled(br, 2.0, if Tokens::is_dark(p.ctx()) { Color32::from_gray(26) } else { t.inset });
        p.galley(br.min + vec2(4.0, 1.5), g, t.text_label);
    }
}

/// What a click, tap, drag or right-click on a photo's cell does (`badge`: its stack badge, which covers part of it).
fn cell_interaction(app: &mut LightcraftApp, ui: &mut egui::Ui, resp: &egui::Response, id: PhotoId, badge: Option<egui::Response>) {
    if let Some(k) = app.ui.keyword_painter.clone() {
        // painting: a click toggles the keyword on this photo
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        if resp.clicked() {
            let _ = app.run("keyword.toggle", json!({"ids": [id.0], "keyword": k}));
        }
        return;
    }
    if app.compact {
        phone_cell_tap(app, ui, resp, id);
        return;
    }
    if resp.clicked() {
        let m = ui.input(|i| i.modifiers);
        let mode = if m.shift {
            "range"
        } else if m.command {
            "toggle"
        } else {
            "replace"
        };
        let _ = app.run("library.select", json!({"ids": [id.0], "mode": mode}));
    }
    if resp.double_clicked() {
        let _ = app.run("library.select", json!({"ids": [id.0]}));
        let _ = app.run("view.detail", json!({}));
    }
    // only the primary button drags, so a right-button drag leaves the selection alone
    if resp.drag_started_by(egui::PointerButton::Primary) {
        begin_photo_drag(app, id);
    } else if ui.input(|i| i.pointer.latest_pos()).is_some_and(|p| resp.rect.contains(p) && ui.clip_rect().contains(p))
        && let Some(dragged) = app.ui.dragging_photos.clone()
    {
        // only the cell under the pointer copies the dragged ids
        reorder_drop(app, ui, id, resp.rect, &dragged);
    }
    // a right-click on a photo outside the selection selects it first; the menu then acts on the selection
    if resp.secondary_clicked() && !crate::widgets::carrying(ui.ctx()) && !app.session.selection.contains(id) {
        let _ = app.run("library.select", json!({"ids": [id.0]}));
    }
    host::context_menu(ui, resp, crate::i18n::tr("Photo"), |ui| context_menu(app, ui, id));
    // (the stack badge covers part of the cell: it opens the same menu)
    if let Some(badge) = badge {
        host::context_menu(ui, &badge, crate::i18n::tr("Photo"), |ui| context_menu(app, ui, id));
    }
}

/// Touch: a tap opens the photo (no double-tap, no modifiers); choosing photos, it adds or
/// removes it; a long press starts choosing (there is no right click: the action bar and
/// Menu have what the context menu would).
fn phone_cell_tap(app: &mut LightcraftApp, ui: &egui::Ui, resp: &egui::Response, id: PhotoId) {
    // (a long press is answered while the finger is down, `long_press`: its release is no tap)
    let tapped = resp.clicked() && !long_pressed(ui);
    if app.ui.select_mode {
        if tapped {
            let _ = app.run("library.select", json!({"ids": [id.0], "mode": "toggle"}));
            haptics::tap(ui.ctx(), Haptic::Selection);
        }
    } else if tapped {
        let _ = app.run("library.select", json!({"ids": [id.0]}));
        let _ = app.run("view.detail", json!({}));
    } else if resp.clicked_by(egui::PointerButton::Secondary) {
        // a right click (a mouse on a narrow window) starts choosing too
        let _ = app.run("view.selectMode", json!({"on": true, "id": id.0}));
        haptics::tap(ui.ctx(), Haptic::Medium);
    }
}

/// A cell's selection ring: none while choosing by touch (`check_badge` frames it), inside a phone's
/// tiles in `rings` (active, selected), else the theme's [`selection_ring`].
fn tile_ring(
    p: &egui::Painter,
    t: &Tokens,
    photo: Rect,
    state: lightcraft_engine::SelectionState,
    (tiles, choosing): (bool, bool),
    rings: (Color32, Color32),
) {
    use lightcraft_engine::SelectionState;
    match state {
        _ if choosing => {}
        SelectionState::Active if tiles => {
            p.rect_stroke(photo, 0.0, Stroke::new(2.0, rings.0), StrokeKind::Inside);
        }
        SelectionState::Selected if tiles => {
            p.rect_stroke(photo, 0.0, Stroke::new(2.0, rings.1), StrokeKind::Inside);
        }
        _ => selection_ring(p, t, photo, state),
    }
}

/// How [`paint_cell_thumbnail`] paints a photo: its selection, whether it is on screen, the pixel scale and its shape
/// (width / height).
pub(super) struct ThumbFlags {
    pub state: lightcraft_engine::SelectionState,
    pub onscreen: bool,
    pub ppp: f32,
    pub aspect: f32,
}

/// How `cell` is drawn: the layout, whether it is on screen, the pixel scale, and the photo's stack position.
struct CellView {
    square: bool,
    onscreen: bool,
    ppp: f32,
    stack: Option<(lightcraft_catalog::StackId, usize)>,
}

/// The regular album the library shows: the one whose photos can be put in Custom Order.
pub fn custom_order_album(app: &LightcraftApp) -> Option<lightcraft_catalog::AlbumId> {
    app.session.custom_order_album()
}

/// Photos dragged over a thumbnail of a regular album: a line on the side they would land
/// (before this photo, or after it), and on release they move there in Custom Order (switching the
/// sort to it, as Lightroom Classic does).
fn reorder_drop(app: &mut LightcraftApp, ui: &mut egui::Ui, id: PhotoId, r: Rect, dragged: &[u64]) {
    let Some(album) = custom_order_album(app).filter(|_| !dragged.contains(&id.0)) else { return };
    // the primary button carries the drag (`drag_feedback` ends it on that button's release)
    let (pos, released) = ui.input(|i| (i.pointer.latest_pos(), i.pointer.primary_released()));
    let Some(pos) = pos.filter(|p| r.contains(*p) && ui.clip_rect().contains(*p)) else { return };
    let t = Tokens::get(ui.ctx());
    let left = pos.x < r.center().x;
    let x = if left { r.left() - 2.0 } else { r.right() + 2.0 };
    ui.painter().line_segment([egui::pos2(x, r.top()), egui::pos2(x, r.bottom())], Stroke::new(3.0, t.accent));
    if !released {
        return;
    }
    let before = if left {
        Some(id)
    } else {
        let vis = app.session.visible_cloned();
        vis.iter().position(|v| *v == id).and_then(|i| vis.get(i + 1).copied())
    };
    app.ui.dragging_photos = None;
    // a stale selection can hold photos that are not in the album; they are left out here, as the command would refuse them
    let members: Vec<u64> =
        app.session.catalog.album(album).map(|a| dragged.iter().copied().filter(|d| a.photos.contains(&PhotoId(*d))).collect()).unwrap_or_default();
    if members.is_empty() {
        return;
    }
    if let Err(e) = app.run("album.orderPhotos", json!({"album": album.0, "ids": members, "before": before.map(|b| b.0)})) {
        app.toast(ui.ctx(), e);
    }
}

/// The header of a library view (All Photos, an album, a library folder…): the source's title and
/// the photo count.
fn library_header(app: &LightcraftApp, ui: &mut egui::Ui, cnt: &str) -> Rect {
    let t = Tokens::get(ui.ctx());
    let (hr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
    ui.painter().rect_filled(hr, 0.0, t.canvas);
    let full = crate::i18n::source_title(&app.session);
    // the title gives way to the count: a long album or folder name is trimmed, in full on hover;
    // a count wider than all but the title's ellipsis (a narrow centre pane) is cut, as a Local
    // folder's is, and reads in full on hover
    let count_w = ui
        .painter()
        .layout_no_wrap(cnt.to_owned(), Tokens::role(ui, TypeRole::Label), t.text_dim)
        .size()
        .x
        .ceil()
        .min((hr.width() - 96.0).max(0.0).floor());
    let room = (hr.width() - 20.0 - count_w - 36.0).max(0.0);
    let font = Tokens::role(ui, TypeRole::Heading);
    let title = crate::widgets::elide_head(&full, room, |s| ui.painter().layout_no_wrap(s.to_string(), font.clone(), t.text).size().x);
    let title_rect = ui.painter().text(pos2(hr.left() + 20.0, hr.center().y), Align2::LEFT_CENTER, &title, font, t.text);
    let count_box = Rect::from_min_max(pos2(hr.right() - 20.0 - count_w, hr.top()), pos2(hr.right() - 20.0, hr.bottom()));
    let label = egui::Label::new(egui::RichText::new(cnt).font(Tokens::role(ui, TypeRole::Label)).color(t.text_dim))
        .truncate()
        .show_tooltip_when_elided(false);
    let count = ui
        .scope_builder(egui::UiBuilder::new().max_rect(count_box).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| ui.add(label))
        .inner;
    // the title reads in full on hover only where it was trimmed
    crate::widgets::register_with_tooltip(ui, "grid:title", title_rect, (title != full).then_some(full.as_str()));
    crate::widgets::register(ui, "grid:count", count.rect);
    craft::ui::contract::tooltip::attach(&count, &cnt.to_owned().into());
    hr
}

/// The part of a `w` × `h` texture that fills a square (the middle of its long side).
pub fn cover_uv(w: f32, h: f32) -> Rect {
    let (w, h) = (w.max(1.0), h.max(1.0));
    if w > h {
        let k = h / w;
        Rect::from_min_max(pos2((1.0 - k) / 2.0, 0.0), pos2((1.0 + k) / 2.0, 1.0))
    } else {
        let k = w / h;
        Rect::from_min_max(pos2(0.0, (1.0 - k) / 2.0), pos2(1.0, (1.0 + k) / 2.0))
    }
}

/// Choosing photos by touch: a circle at the cell's top right, filled with a check when chosen.
fn check_badge(ui: &egui::Ui, img: Rect, selected: bool, t: &Tokens, id: egui::Id) {
    let p = ui.painter();
    let c = pos2(img.right() - 15.0, img.top() + 15.0);
    // the circle fills and the tick pops in (and back out) as the photo is chosen
    let k = ui.ctx().animate_bool_with_time(id, selected, 0.18);
    p.circle(c, 10.0, Color32::from_black_alpha(70).lerp_to_gamma(t.accent, k), Stroke::new(1.5, Color32::WHITE));
    if k > 0.0 {
        p.rect_stroke(img, 0.0, Stroke::new(3.0 * k, t.accent.gamma_multiply(k)), StrokeKind::Inside);
        let s = k * (1.0 + 0.25 * (k * std::f32::consts::PI).sin());
        let tick = [c + vec2(-4.5, 0.0) * s, c + vec2(-1.5, 3.5) * s, c + vec2(4.5, -3.5) * s];
        let stroke = Stroke::new(2.0, Color32::WHITE.gamma_multiply(k));
        p.line_segment([tick[0], tick[1]], stroke);
        p.line_segment([tick[1], tick[2]], stroke);
    }
}

/// The line under "No photos in this folder". It names Include subfolders only while the
/// folder header shows that option turned off.
fn empty_folder_hint(browse: Option<&lightcraft_engine::Browse>) -> &'static str {
    match browse {
        Some(b) if !b.subfolders => "Turn on Include subfolders, or pick another folder under Local",
        _ => "Pick another folder under Local",
    }
}

/// The header of a Local folder view: the path as a breadcrumb (each part opens that folder),
/// Include subfolders, Add to My Photos.
fn folder_header(app: &mut LightcraftApp, ui: &mut egui::Ui, b: &lightcraft_engine::Browse, ids: &[PhotoId], local_n: usize, cnt: &str) -> Rect {
    let t = Tokens::get(ui.ctx());
    let space = craft::ui::runtime::env::Env::of(ui).tokens.space;
    let (gap, pad) = (space.gap, space.pad);
    // The path/count and actions need independent rows. The frame reserves the actual height,
    // including any wrapped actions, so the grid below never paints under the header.
    let header = egui::Frame::NONE.fill(t.canvas).inner_margin(egui::Margin::symmetric(craft::theme::Space::S16.px() as i8, pad.control as i8)).show(
        ui,
        |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap.item;
                let count_w = ui
                    .painter()
                    .layout_no_wrap(cnt.to_owned(), Tokens::role(ui, TypeRole::Label), t.text_dim)
                    .size()
                    .x
                    .ceil()
                    .min((ui.available_width() * 0.45).floor());
                let path_w = (ui.available_width() - count_w - gap.item).max(0.0).floor();
                ui.allocate_ui_with_layout(vec2(path_w, 24.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    folder_breadcrumbs(app, ui, &b.path);
                });
                let count = ui.add_sized(
                    vec2(count_w, 24.0),
                    egui::Label::new(egui::RichText::new(cnt).font(Tokens::role(ui, TypeRole::Label)).color(t.text_dim)).truncate(),
                );
                register(ui, "grid:count", count.rect);
                craft::ui::contract::tooltip::attach(&count, &cnt.to_owned().into());
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = gap.section;
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                use craft::behavior::Proposal;
                use craft::ui::contract::Bind;
                let real = !ui.is_sizing_pass() && !craft::ui::runtime::measure::active(ui.ctx());
                let interactive = real && ui.is_enabled();
                let sub = {
                    let checkbox = || {
                        craft::ui::choice::Checkbox::new(Bind::given(b.subfolders))
                            .id_salt(("folder-header-subfolders", &b.path))
                            .label(crate::i18n::tr("Include subfolders").to_owned())
                            .enabled(interactive)
                    };
                    if !real {
                        // Sizing and SDK measurement allocate only, with no capture, live alias or edit.
                        let child = ui.new_child(egui::UiBuilder::new().max_rect(ui.available_rect_before_wrap()).sizing_pass().invisible());
                        let size = checkbox().measure_in(&child, Proposal::Width(ui.available_width()));
                        ui.allocate_exact_size(size, Sense::hover());
                        None
                    } else {
                        let shown = checkbox().show(ui);
                        crate::widgets::register_response("check:includeSubfolders", shown.response.interact_rect, &shown.response);
                        shown.events.committed().copied().filter(|sub| ui.is_enabled() && *sub != b.subfolders)
                    }
                };
                if let Some(sub) = sub {
                    let _ = app.run("library.browse", json!({"path": b.path, "subfolders": sub}));
                }
                // Counted once per view (cached); the ids are only gathered on a click.
                if local_n > 0 {
                    let label = crate::i18n::tr_format!("Add {local_n} to My Photos", local_n = local_n);
                    let clicked = {
                        // A release belongs to this folder/view, never a replacement visible set. The
                        // cached generation is constant-time; do not hash every visible photo each frame.
                        let generation = app.session.visible_shared().0;
                        let button = || {
                            craft::ui::buttons::Button::new(label.clone()).id_salt(("folder-header-add", &b.path, generation)).enabled(interactive)
                        };
                        if !real {
                            let child = ui.new_child(egui::UiBuilder::new().max_rect(ui.available_rect_before_wrap()).sizing_pass().invisible());
                            let size = button().measure_in(&child, Proposal::Width(ui.available_width()));
                            ui.allocate_exact_size(size, Sense::hover());
                            false
                        } else {
                            let shown = button().show(ui);
                            crate::widgets::register_response("button:addToLibrary", shown.response.interact_rect, &shown.response);
                            ui.is_enabled() && shown.clicked()
                        }
                    };
                    if clicked {
                        let local: Vec<u64> =
                            ids.iter().filter(|id| app.session.catalog.photo(**id).is_some_and(|p| p.local)).map(|id| id.0).collect();
                        let n = local.len();
                        match app.run("photo.addToLibrary", json!({"ids": local})) {
                            Ok(_) => {
                                app.toast(ui.ctx(), crate::i18n::tr_format!("Added {n} photo{} to My Photos", if n == 1 { "" } else { "s" }, n = n))
                            }
                            Err(e) => app.toast(ui.ctx(), e),
                        }
                    }
                }
            });
        },
    );
    register(ui, "grid:folderHeader", header.response.rect);
    header.response.rect
}

/// The folders a breadcrumb shows for `path`: each name with the path that opens it, spelled as
/// in `path` (its separators, a leading `/` or a UNC `\\server\share`; issue #538). A bare drive
/// (`C:`) gets its separator back: on its own it means the current folder on that drive.
pub(crate) fn crumbs(path: &str) -> Vec<(&str, String)> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, c) in path.char_indices().chain(std::iter::once((path.len(), '/'))) {
        if c != '/' && c != '\\' {
            continue;
        }
        if let Some(part) = path.get(start..i).filter(|p| !p.is_empty()) {
            let mut to = path.get(..i).unwrap_or(path).to_string();
            if out.is_empty() && part.ends_with(':') && to == part {
                to.push(if path.contains('\\') { '\\' } else { '/' });
            }
            out.push((part, to));
        }
        start = i + c.len_utf8();
    }
    out
}

fn folder_breadcrumbs(app: &mut LightcraftApp, ui: &mut egui::Ui, path: &str) {
    let t = Tokens::get(ui.ctx());
    ui.spacing_mut().item_spacing.x = craft::ui::runtime::env::Env::of(ui).tokens.space.gap.inline;
    let crumbs = crumbs(path);
    let parts: Vec<&str> = crumbs.iter().map(|(name, _)| *name).collect();
    // With all sidebars open even four ellipses and their separators can exceed the row.
    // Prefer the current folder, showing more ancestors as space permits.
    let visible = ((ui.available_width() / 80.0) as usize).clamp(1, 4);
    let skip = parts.len().saturating_sub(visible);
    let separator = |ui: &mut egui::Ui| {
        let (r, _) = ui.allocate_exact_size(vec2(16.0, 24.0), Sense::hover());
        paint(ui.painter(), Rect::from_center_size(r.center(), vec2(16.0, 16.0)), Icon::ChevronRight, t.text_dim);
    };
    if skip > 0 {
        let more = ui.label(egui::RichText::new("…").color(t.text_dim));
        craft::ui::contract::tooltip::attach(&more, &path.to_owned().into());
        separator(ui);
    }
    let separator_w = 16.0 + 2.0 * ui.spacing().item_spacing.x;
    for (i, part) in parts.iter().enumerate().skip(skip) {
        let remaining = parts.len() - i;
        let last = remaining == 1;
        // Share the bounded row among the remaining crumbs, leaving room for every separator.
        let width = ((ui.available_width() - separator_w * (remaining - 1) as f32) / remaining as f32).max(0.0).floor();
        let (rect, _) = ui.allocate_exact_size(vec2(width, 24.0), Sense::hover());
        if !host::live(ui) {
            // sizing and SDK measurement only reserve the room
            if !last {
                separator(ui);
            }
            continue;
        }
        if last {
            // the folder being shown: its name, with the whole path on hover
            let text = egui::RichText::new(*part).font(Tokens::role(ui, TypeRole::BodyStrong)).color(t.text);
            let label = ui.put(rect, egui::Label::new(text).truncate());
            craft::ui::contract::tooltip::attach(&label, &path.to_owned().into());
            crate::widgets::register_response(format!("crumb:{i}"), rect, &label);
        } else {
            // an ancestor: a flat button that opens that folder
            let shown = Button::new((*part).to_owned())
                .id(egui::Id::unique(("folder-crumb", i, path)))
                .variant(Variant::GHOST)
                .tooltip(path.to_owned())
                .show_at(ui, rect);
            crate::widgets::register_response(format!("crumb:{i}"), rect, &shown.response);
            if shown.clicked()
                && let Some((_, to)) = crumbs.get(i)
            {
                let _ = app.run("library.browse", json!({"path": to}));
            }
            separator(ui);
        }
    }
}

/// A drag of photo `id` began (grid cell or filmstrip cell): the photos it carries are the selection,
/// which this photo joins, or replaces when it wasn't part of it.
pub(crate) fn begin_photo_drag(app: &mut LightcraftApp, id: PhotoId) {
    if !app.session.selection.contains(id) {
        let _ = app.run("library.select", json!({"ids": [id.0]}));
    }
    app.ui.dragging_photos = Some(app.session.selection.ids.iter().map(|p| p.0).collect());
}

/// While photos are dragged: a badge at the pointer; the drag ends when the button is up
/// (drop targets act on the release frame, before this runs).
/// What the label following dragged photos says this frame instead of how many there are: where a
/// drop would put them (set by the drop target under the pointer, read by [`drag_feedback`]).
pub fn drag_hint(ctx: &egui::Context, text: String) {
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique("drag-photos-hint"), (frame, text)));
}

/// What a drop target that refuses the dragged photos does: the label says so, the cursor shows
/// it, and a release there toasts `why` and ends the drag, changing nothing.
pub fn refuse_drop(app: &mut LightcraftApp, ctx: &egui::Context, hint: String, why: &str, released: bool) {
    drag_hint(ctx, hint);
    ctx.set_cursor_icon(egui::CursorIcon::NotAllowed);
    if released {
        app.toast(ctx, why);
        app.ui.dragging_photos = None;
    }
}

pub fn drag_feedback(app: &mut LightcraftApp, ctx: &egui::Context) {
    let Some(ids) = &app.ui.dragging_photos else { return };
    let (released, down, pos) = ctx.input(|i| (i.pointer.primary_released(), i.pointer.primary_down(), i.pointer.latest_pos()));
    if released || !down {
        app.ui.dragging_photos = None;
        return;
    }
    let Some(pos) = pos else { return };
    let t = Tokens::get(ctx);
    let n = ids.len();
    // (a row that refuses them has set the not-allowed cursor this frame: it stays)
    if ctx.output(|o| o.cursor_icon) != egui::CursorIcon::NotAllowed {
        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
    }
    // a drop target under the pointer says where they would go (only this frame's)
    let frame = ctx.cumulative_frame_nr();
    let hint = ctx.data(|d| d.get_temp::<(u64, String)>(egui::Id::unique("drag-photos-hint"))).filter(|(f, _)| *f == frame).map(|(_, text)| text);
    let text = hint.unwrap_or_else(|| crate::i18n::tr_format!("{n} photo{}", if n == 1 { "" } else { "s" }, n = n));
    egui::Area::new(egui::Id::unique("drag-photos")).order(egui::Order::Tooltip).interactable(false).fixed_pos(pos + vec2(14.0, 10.0)).show(
        ctx,
        |ui| {
            // Drag ghost: the same fixed pill shape as every drag ghost, not a layout gap.
            egui::Frame::NONE.fill(t.accent).corner_radius(10.0).inner_margin(egui::Margin::symmetric(9, 3)).show(ui, |ui| {
                let label =
                    ui.add(egui::Label::new(egui::RichText::new(text).color(Color32::WHITE).font(Tokens::role(ui, TypeRole::BodyStrong))).extend());
                crate::widgets::register(ui, "dragPhotos", label.rect);
            });
        },
    );
}

pub use super::filterbar::label_color;

/// Albums hold library photos (issue #684): true when `ids` are photos and all of them are
/// browsed (Local) ones, which album views never show.
pub fn local_only(app: &LightcraftApp, ids: &[PhotoId]) -> bool {
    !ids.is_empty() && ids.iter().all(|id| app.session.catalog.photo(*id).is_some_and(|p| p.local))
}

/// Why an album action is off for Local photos.
pub fn albums_hint() -> String {
    crate::i18n::tr("Albums hold library photos: Add to My Photos first").to_string()
}

/// Tell the user when an album command skipped Local photos of the selection (`skipped` in its
/// result).
pub fn toast_skipped(app: &mut LightcraftApp, ctx: &egui::Context, r: &serde_json::Value) {
    if let Some(n) = r.get("skipped").and_then(serde_json::Value::as_u64).filter(|n| *n > 0) {
        app.toast(
            ctx,
            crate::i18n::tr_format!(
                "{n} Local photo{} skipped: albums hold library photos (Add to My Photos first)",
                if n == 1 { "" } else { "s" },
                n = n
            ),
        );
    }
}

/// "Set Color Label" items of photo `id`'s menu. Choosing one runs the command and the framework closes the menu.
/// Like the rating and flag rows it runs as the Photo menu's rows do (`menubar::run_item`): in Compare and Survey on
/// the right-clicked photo only, made active first (`compare::activate_for_menu`), then Auto Advance.
fn label_menu(app: &mut LightcraftApp, ui: &mut egui::Ui, id: PhotoId) {
    let judged = crate::panels::compare::menu_photo(app, id);
    let current = judged.and_then(|id| app.session.catalog.photo(id)).and_then(|p| p.label);
    if let Some(l) = label_items(app, ui, current, "photoLabel")
        && crate::panels::compare::activate_for_menu(app, ui.ctx(), id)
    {
        let _ = crate::menubar::run_item(app, "photo.label", json!({"label": label_param(l)}));
    }
}

/// The colour label items of a menu (each on its label's colour, then None and Edit Label Names…),
/// `current` checked; each colour is widget `<widget>:<colour>` (`<widget>:none`) for the control
/// channel. Returns the choice (`Some(None)`: None).
pub fn label_items(app: &mut LightcraftApp, ui: &mut egui::Ui, current: Option<ColorLabel>, widget: &str) -> Option<Option<ColorLabel>> {
    let mut chosen = None;
    for l in ColorLabel::ALL {
        let name = crate::i18n::color_label(&app.session.catalog, l);
        let row = Row::new(name).check(current == Some(l)).tint(label_color(l)).named(format!("{widget}:{}", label_param(Some(l))));
        if row.show(ui) {
            chosen = Some(Some(l));
        }
    }
    if Row::new(crate::i18n::tr("None")).check(current.is_none()).named(format!("{widget}:none")).show(ui) {
        chosen = Some(None);
    }
    divider(ui);
    if Row::new(crate::i18n::tr("Edit Label Names…")).show(ui) {
        let _ = app.run("dialog.labelNames", json!({}));
    }
    chosen
}

/// A label as the `label` parameter of `photo.label` / `folder.label` names it.
pub fn label_param(l: Option<ColorLabel>) -> String {
    l.map_or_else(|| "none".to_string(), |l| format!("{l:?}").to_lowercase())
}

/// A click on a stack badge (grid or filmstrip): expand / collapse that photo's stack, selected or
/// not. The selection stays as it is (Compare keeps its pair).
pub fn toggle_stack(app: &mut LightcraftApp, ctx: &egui::Context, id: PhotoId) {
    if let Err(e) = app.run("stack.toggle", json!({"ids": [id.0]})) {
        app.toast(ctx, e);
    }
}

/// Whether `ui` only measures (a sizing pass or an SDK measuring run): its rows are shown for their size, and
/// run and publish nothing.
fn measuring(ui: &egui::Ui) -> bool {
    ui.is_sizing_pass() || craft::ui::runtime::measure::active(ui.ctx())
}

/// Whether the menu layer `ui` draws in is a live one: not a measuring run, and not a body still fading out after
/// its menu closed (it publishes nothing and changes nothing).
fn menu_current(ui: &egui::Ui) -> bool {
    !measuring(ui) && egui::AreaState::load(ui.ctx(), ui.layer_id().id).is_none_or(|state| state.interactable)
}

/// Whether the live menu layer `ui` draws in shows its body for the first time in a run of passes: it did not show it
/// in the pass before. Its closing pass after a chosen row follows a pass that showed it.
fn menu_opens_now(ui: &egui::Ui) -> bool {
    let key = ui.layer_id().id.with("lc-photo-menu-pass");
    let now = ui.ctx().cumulative_pass_nr();
    let last: Option<u64> = ui.ctx().data_mut(|d| {
        let last = d.get_temp(key);
        d.insert_temp(key, now);
        last
    });
    // the same pass again (a discard pass repeating the frame) is not a new opening either
    last.is_none_or(|l| l.saturating_add(1) < now)
}

/// A divider between rows of the photo menu.
fn divider(ui: &mut egui::Ui) {
    Divider::horizontal().show(ui);
}

/// Publish a menu row's automation name for this pass, from a live menu only.
fn publish(ui: &egui::Ui, name: &str, response: &egui::Response) {
    if menu_current(ui) {
        crate::widgets::register_response(name, response.rect, response);
    }
}

/// One row of the photo menu, on the framework's `MenuItem`.
struct Row {
    label: String,
    enabled: bool,
    name: Option<String>,
    tooltip: Option<String>,
    tint: Option<Color32>,
    check: Option<bool>,
}

impl Row {
    fn new(label: impl Into<String>) -> Self {
        Row { label: label.into(), enabled: true, name: None, tooltip: None, tint: None, check: None }
    }

    fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// The row's automation name (`ui.clickWidget`).
    fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    fn tooltip(mut self, tooltip: impl Into<String>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    /// A user label colour behind the row.
    fn tint(mut self, color: Color32) -> Self {
        self.tint = Some(color);
        self
    }

    fn check(mut self, on: bool) -> Self {
        self.check = Some(on);
        self
    }

    /// Show the row; true when it ran this pass (the framework then closes the menu).
    fn show(self, ui: &mut egui::Ui) -> bool {
        let salt = self.name.clone().unwrap_or_else(|| self.label.clone());
        // `&` marks a mnemonic in a row's label: names of albums, presets and keywords may hold one
        let mut item = MenuItem::new(self.label.replace('&', "&&")).id_salt(("photo-menu", salt)).enabled(self.enabled && ui.is_enabled());
        if let Some(tooltip) = self.tooltip {
            item = item.tooltip(tooltip);
        }
        if let Some(color) = self.tint {
            item = item.tint(craft::theme::Rgba::from(color));
        }
        if let Some(on) = self.check {
            item = item.check(on);
        }
        let shown = item.show(ui);
        if !menu_current(ui) {
            return false;
        }
        if let Some(name) = &self.name {
            crate::widgets::register_response(name.clone(), shown.response.rect, &shown.response);
        }
        shown.ran && self.enabled && ui.is_enabled()
    }
}

/// The photo menu on photo `id`: Open and Edit, rating and labels, albums, files, stacks and edits, locate and
/// export, delete. It shows framework `MenuItem` rows, submenu rows and dividers, so it belongs in an SDK menu
/// body (see `detail::host::context_menu`).
pub fn context_menu(app: &mut LightcraftApp, ui: &mut egui::Ui, id: PhotoId) {
    context_menu_open_and_edit(app, ui, id);
    context_menu_rate(app, ui, id);
    context_menu_albums(app, ui, id);
    context_menu_file_actions(app, ui);
    context_menu_stack_and_edits(app, ui, id);
    context_menu_locate_and_export(app, ui, id);
    context_menu_delete(app, ui);
}

fn context_menu_open_and_edit(app: &mut LightcraftApp, ui: &mut egui::Ui, id: PhotoId) {
    // the menu acts on the selection, which holds the photo it was opened on; only in the pass it opens: a row that
    // moves the selection on (Auto Advance) must not have the menu's closing pass select the photo again
    if menu_current(ui) && menu_opens_now(ui) && !app.session.selection.contains(id) {
        let _ = app.run("library.select", json!({"ids": [id.0]}));
    }
    if Row::new(crate::i18n::tr("Open in Detail")).show(ui) {
        let _ = app.run("view.detail", json!({}));
    }
    // Photo ▸ Edit In: a copy with this photo's edits, opened in PhotoCraft or another editor
    // (desktop only: the web can't start programs)
    let can_edit_in = crate::menus::ui_enabled(app, "photo.editInPhotoCraft");
    Menu::submenu_row_enabled(ui, crate::i18n::tr("Edit In"), can_edit_in, |ui, _| {
        if Row::new(crate::i18n::tr("Edit in PhotoCraft")).show(ui) {
            let _ = app.run("photo.editInPhotoCraft", json!({}));
        }
        if Row::new(crate::i18n::tr("Edit in Other Editor")).show(ui) {
            let _ = app.run("photo.editInExternal", json!({}));
        }
        // the raw itself, unrendered: for a raw developer set as the other editor
        let original = crate::menus::ui_enabled(app, "photo.openOriginalInExternal");
        if Row::new(crate::i18n::tr("Open Original in Other Editor (RAW, no copy)")).enabled(original).show(ui) {
            let _ = app.run("photo.openOriginalInExternal", json!({}));
        }
    });
    let can_search = lightcraft_engine::cmd::similar::no_search_running(&app.session).is_ok();
    if Row::new(crate::i18n::tr("Find Similar Photos")).enabled(can_search).show(ui)
        && let Err(e) = app.run("library.findSimilar", json!({"id": id.0}))
    {
        app.toast(ui.ctx(), e);
    }
    let live = super::compare::live(app, id);
    let mut reference = Row::new(crate::i18n::tr("Set as Reference Photo")).enabled(live);
    if !live {
        reference = reference.tooltip(crate::i18n::tr("Restore the photo to use it as the reference"));
    }
    if reference.show(ui)
        && let Err(e) = app.run("photo.setReference", json!({"id": id.0}))
    {
        app.toast(ui.ctx(), e);
    }
    divider(ui);
}

fn context_menu_rate(app: &mut LightcraftApp, ui: &mut egui::Ui, id: PhotoId) {
    let rating = Menu::submenu_row(ui, crate::i18n::tr("Set Rating"), |ui, _| {
        for r in 0..=5 {
            let row = Row::new(if r == 0 { crate::i18n::tr("No Stars").to_string() } else { "★".repeat(r) });
            if row.named(format!("button:contextRate:{r}")).show(ui) && crate::panels::compare::activate_for_menu(app, ui.ctx(), id) {
                let _ = crate::menubar::run_item(app, "photo.rate", json!({"rating": r}));
            }
        }
    });
    publish(ui, "button:contextSetRating", &rating.response);
    let flag = Menu::submenu_row(ui, crate::i18n::tr("Set Flag"), |ui, _| {
        for (l, f) in [("Pick", "pick"), ("Reject", "reject"), ("Unflagged", "none")] {
            if Row::new(crate::i18n::tr(l)).named(format!("button:contextFlag:{f}")).show(ui)
                && crate::panels::compare::activate_for_menu(app, ui.ctx(), id)
            {
                let _ = crate::menubar::run_item(app, "photo.flag", json!({"flag": f}));
            }
        }
    });
    publish(ui, "button:contextSetFlag", &flag.response);
    let label = Menu::submenu_row(ui, crate::i18n::tr("Set Color Label"), |ui, _| label_menu(app, ui, id));
    publish(ui, "button:contextSetLabel", &label.response);
    // the keyword shortcut (Set Keyword Shortcut…), given to the selected photos
    let keywords = app.session.catalog.keyword_shortcut();
    if !keywords.is_empty() {
        let names = keywords.iter().map(|k| k.replace('|', " › ")).collect::<Vec<_>>().join(", ");
        let add = Row::new(crate::i18n::tr_format!("Add Keyword “{keywords}”", keywords = names)).named("button:contextAddKeywordShortcut");
        if add.show(ui) {
            let _ = app.run("photo.setMeta", json!({"addKeywords": keywords}));
        }
    }
}

/// Show shared album destinations for library photos, then the actions specific to the open
/// album. Local-only selections keep their disabled Add to Album hint.
fn context_menu_albums(app: &mut LightcraftApp, ui: &mut egui::Ui, id: PhotoId) {
    if local_only(app, &app.session.selected_with_stacks()) {
        // albums hold library photos (issue #684): nothing here to add until they join My Photos
        Row::new(crate::i18n::tr("Add to Album")).enabled(false).tooltip(albums_hint()).named("button:contextAddToAlbum").show(ui);
    } else {
        let add = Menu::submenu_row(ui, crate::i18n::tr("Add to Album"), |ui, _| {
            if let Some((command, params)) = crate::menubar::album_destinations_menu(app, ui) {
                match app.run(&command, params) {
                    Ok(r) if command == "album.addPhotos" => toast_skipped(app, ui.ctx(), &r),
                    Ok(_) => {}
                    Err(e) => app.toast(ui.ctx(), e),
                }
            }
        });
        publish(ui, "button:contextAddToAlbum", &add.response);
    }
    // in a (non-smart) album: make this photo its cover (taking photos out of it is by Delete Photo)
    if let Some(aid) = crate::menus::removable_album(app)
        && Row::new(crate::i18n::tr("Set as Album Cover")).show(ui)
    {
        let _ = app.run("album.setCover", json!({"id": aid.0, "photo": id.0}));
    }
}

fn context_menu_file_actions(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    if Row::new(crate::i18n::tr("Rename…")).show(ui) {
        let _ = app.run("dialog.rename", json!({}));
    }
    let can_pick = app.services.pick_folder.is_some() || app.services.picker.is_some();
    if can_pick && Row::new(crate::i18n::tr("Move to Folder…")).named("button:contextMoveToFolder").show(ui) {
        // the folder dialog goes through the shared picker (off the UI thread where the host has
        // one: then photo.moveToFolder runs when it closes, on the photos selected now)
        let ids: Vec<u64> = app.session.selected().iter().map(|id| id.0).collect();
        let req = crate::pick::PickRequest::folder(crate::i18n::tr("Move to Folder…"));
        let picked = crate::pick::ask(app, "photo.moveToFolder", &json!({"ids": ids}), "folder", req, |s| {
            s.pick_folder.as_mut().and_then(|f| f()).map(|x| vec![x])
        });
        if let crate::pick::Picked::Now(v) = picked
            && let Some(into) = v.into_iter().next()
        {
            // as a drop on a Folders row: the photos that leave the view leave the selection
            match crate::panels::left::move_photos(app, Some(&ids), &into) {
                Ok(n) => app.toast(ui.ctx(), crate::panels::left::moved_text(n, &crate::pick::folder_name(&into))),
                Err(e) => app.toast(ui.ctx(), e),
            }
        }
    }
    if Row::new(crate::i18n::tr("Reload from Disk")).show(ui) {
        // the files are read in the background (activity row `reload`)
        if let Err(e) = app.run("photo.reload", json!({})) {
            app.toast_error(ui.ctx(), e);
        }
    }
    if Row::new(crate::i18n::tr("Create Virtual Copy")).show(ui) {
        let _ = app.run("photo.virtualCopy", json!({}));
    }
    if Row::new(crate::i18n::tr("Create Version")).show(ui) {
        let _ = app.run("version.create", json!({}));
    }
}

fn context_menu_stack_and_edits(app: &mut LightcraftApp, ui: &mut egui::Ui, id: PhotoId) {
    Menu::submenu_row(ui, crate::i18n::tr("Stack"), |ui, _| {
        let stacked = app.session.catalog.stack_of(id).is_some();
        let several = app.session.selection.ids.len() > 1;
        for (label, cmd, on) in [
            ("Group into Stack", "stack.group", several),
            ("Ungroup Stack", "stack.ungroup", stacked),
            ("Remove from Stack", "stack.remove", stacked),
            ("Set as Top of Stack", "stack.setTop", stacked),
            ("Move Up in Stack", "stack.moveUp", stacked),
            ("Move Down in Stack", "stack.moveDown", stacked),
            ("Split Stack", "stack.split", stacked),
            ("Expand/Collapse Stack", "stack.toggle", stacked),
        ] {
            if Row::new(crate::i18n::tr(label)).enabled(on).show(ui) {
                let _ = app.run(cmd, json!({}));
            }
        }
        divider(ui);
        if Row::new(crate::i18n::tr("Auto-Stack by Capture Time…")).show(ui) {
            let _ = app.run("dialog.autoStack", json!({}));
        }
    });
    divider(ui);
    if Row::new(crate::i18n::tr("Copy Edit Settings")).show(ui) {
        let _ = app.run("develop.copy", json!({}));
    }
    let pasteable = app.session.clipboard.is_some();
    if Row::new(crate::i18n::tr("Paste Edit Settings")).enabled(pasteable).show(ui) {
        let _ = app.run("develop.paste", json!({}));
    }
    if Row::new(crate::i18n::tr("Paste Selected Settings…")).enabled(pasteable).show(ui) {
        let _ = app.run("dialog.pasteSettings", json!({}));
    }
    if Row::new(crate::i18n::tr("Auto Fix")).show(ui) {
        // (a second one while the first runs is refused: say so, as the Edit panel's button does)
        if let Err(e) = app.run("develop.autoFix", json!({})) {
            app.toast(ui.ctx(), e);
        }
    }
    if Row::new(crate::i18n::tr("Reset Edits")).show(ui) {
        let _ = app.run("develop.reset", json!({}));
    }
    Menu::submenu_row(ui, crate::i18n::tr("Photo Merge"), |ui, _| {
        let n = app.session.selected().len();
        for (id, label) in [("dialog.mergeHdr", "HDR…"), ("dialog.mergePanorama", "Panorama…"), ("dialog.mergeHdrPanorama", "HDR Panorama…")] {
            if Row::new(crate::i18n::tr(label)).enabled(n >= 2).show(ui) {
                let _ = app.run(id, json!({}));
            }
        }
    });
    divider(ui);
    if Row::new(crate::i18n::tr("Rotate Left")).show(ui) {
        let _ = app.run("photo.rotateLeft", json!({}));
    }
    if Row::new(crate::i18n::tr("Rotate Right")).show(ui) {
        let _ = app.run("photo.rotateRight", json!({}));
    }
    divider(ui);
}

fn context_menu_locate_and_export(app: &mut LightcraftApp, ui: &mut egui::Ui, id: PhotoId) {
    // the original moved or its drive is gone: point the photo at the file again
    // (a cached answer, checked off the UI thread)
    // (a synced photo whose original is on the server isn't missing)
    let missing = matches!(&app.session.catalog.photo(id).map(|p| p.source.clone()), Some(lightcraft_catalog::Source::File { path })
        if !path.starts_with(lightcraft_engine::catalog::sync::PATH_PREFIX) && app.session.media.availability.is_offline(path));
    if missing && Row::new(crate::i18n::tr("Locate Missing File…")).show(ui) {
        let _ = app.run("photo.locate", json!({}));
    }
    let reveal = crate::menus::ui_enabled(app, "app.showInFinder");
    if Row::new(crate::i18n::tr(crate::menus::reveal_label())).enabled(reveal).show(ui) {
        let _ = app.run("app.showInFinder", json!({}));
    }
    // the photo's folder in the sidebar's Folders section, as Lightroom's Go to Folder in Library
    // (the photo right-clicked, which a multi-selection may leave other than the active one)
    let in_folders = crate::menus::show_in_folders_enabled(app, Some(id));
    // (a photo the filter hides in its folder is refused with a toast, which the command shows itself)
    if Row::new(crate::i18n::tr("Show in Folders")).enabled(in_folders).named("button:contextShowInFolders").show(ui) {
        let _ = app.run("app.showInFolders", json!({"id": id.0}));
    }
    if Row::new(crate::i18n::tr("Show in Map")).show(ui) {
        let _ = app.run("photo.showInMap", json!({"id": id.0}));
    }
    if Row::new(crate::i18n::tr("Export…")).show(ui) {
        let _ = app.run("dialog.export", json!({}));
    }
    Menu::submenu_row(ui, crate::i18n::tr("Export with Preset"), |ui, _| {
        for (p, _) in app.session.all_export_presets() {
            let mut row = Row::new(p.name.clone());
            if let Some(note) = crate::dialogs::preset_lzw_note(&p.params) {
                row = row.tooltip(crate::i18n::tr(note));
            }
            if row.show(ui) {
                let o = lightcraft_engine::export::ExportOptions::from_json(&p.params);
                let r = app.run("app.export", json!({"preset": p.name, "background": true}));
                preset_export_done(app, ui.ctx(), r, o.limit_kb.map(|_| o.quality));
            }
        }
    });
    divider(ui);
}

/// What Export with Preset says once `app.export` returns. A background export says it when it finishes; one that
/// ran here (no background writer) says it now, with its `warning`, which this toast would otherwise replace, and
/// the quality a size limit settled on. `limit_from` is the preset's quality when it sets a size limit.
pub(crate) fn preset_export_done(app: &mut LightcraftApp, ctx: &egui::Context, r: Result<Value, String>, limit_from: Option<u8>) {
    match r {
        Ok(r) if r.get("background").is_some() => {}
        Ok(r) => {
            let files = r["files"].as_array().map(Vec::as_slice).unwrap_or_default();
            let n = files.len();
            let mut m = crate::i18n::tr_format!("Exported {n} photo{}", if n == 1 { "" } else { "s" }, n = n);
            if let Some(note) = limit_from.and_then(|q| crate::export_task::limit_quality_note(files, q)) {
                m += " · ";
                m += &note;
            }
            if let Some(w) = r["warning"].as_str() {
                m += " · ";
                m += crate::i18n::tr(w);
                app.toast_for(ctx, m, 15.0);
            } else {
                app.toast(ctx, m);
            }
        }
        Err(e) => app.toast(ctx, e),
    }
}

fn context_menu_delete(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    // into the Hidden album, or back out of it
    let (hide, label) = if crate::menubar::selection_hidden(app) { ("photo.unhide", "Unhide Photo") } else { ("photo.hide", "Hide Photo") };
    if Row::new(crate::i18n::tr(label)).named("button:contextHide").show(ui)
        && let Err(e) = app.run(hide, json!({}))
    {
        app.toast(ui.ctx(), e);
    }
    if crate::menubar::selection_deleted(app) {
        if Row::new(crate::i18n::tr("Restore")).show(ui) {
            let _ = app.run("photo.restore", json!({}));
        }
        if Row::new(crate::i18n::tr("Delete Permanently")).show(ui) {
            let _ = app.run("photo.deletePermanently", json!({}));
        }
    } else {
        // in a (non-smart) album: out of the album (⌫), or out of the library (⌘⌫, after asking)
        if let Some(aid) = crate::menus::removable_album(app)
            && Row::new(crate::i18n::tr("Remove from Album")).named("button:contextRemoveFromAlbum").show(ui)
        {
            let _ = app.run("album.removePhotos", json!({"id": aid.0}));
        }
        if Row::new(crate::i18n::tr("Delete Photo")).named("button:contextDeletePhoto").show(ui) {
            let _ = crate::menubar::run_item(app, "photo.delete", json!({}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_photo_in_another_source_scrolls_into_view() {
        let id = PhotoId(3);
        let all = lightcraft_engine::LibrarySource::All;
        let album = lightcraft_engine::LibrarySource::Album(lightcraft_catalog::AlbumId(9));
        let seen = |source| Seen::of(&lightcraft_catalog::Sort::default(), source, Some(id), Some(220.0));
        assert_eq!(follow_changed(seen(all), 4, seen(all), 5), Follow::Stay);
        assert_eq!(follow_changed(seen(all), 4, seen(album), 5), Follow::Active);
    }

    #[test]
    fn only_a_new_arrangement_is_a_new_order() {
        use lightcraft_catalog::Sort;
        use lightcraft_engine::LibrarySource;
        // 220 points is the default thumbnail size: `Auto` comes to days there
        let at = |sort: Sort, source: LibrarySource, grid: bool| Seen::of(&sort, source, None, grid.then_some(220.0));
        let all = LibrarySource::All;
        let sort = Sort::default();
        let flipped = Sort { ascending: !sort.ascending, ..sort };
        let regrouped = Sort { group: GroupBy::None, ..sort };
        let named = Sort { key: SortKey::FileName, ..sort };
        let named_regrouped = Sort { group: GroupBy::None, ..named };
        let seeded = Sort { seed: 9, ..sort };
        let new_order = |a: Seen, b: Seen| follow_changed(a, 4, b, 5);
        assert_eq!(new_order(at(sort, all, true), at(flipped, all, true)), Follow::NewOrder);
        assert_eq!(new_order(at(sort, all, true), at(regrouped, all, true)), Follow::NewOrder, "another grouping lays the photos out again");
        let days = Sort { group: GroupBy::Day, ..sort };
        // `Auto` at day size folds sparse neighbouring days into one header and `Day` does not
        assert_eq!(new_order(at(sort, all, true), at(days, all, true)), Follow::NewOrder, "Day lays out differently from Auto at day size");
        assert_eq!(new_order(at(days, all, true), at(sort, all, true)), Follow::NewOrder, "and back");
        assert_eq!(new_order(at(sort, all, true), at(Sort { group: GroupBy::Month, ..sort }, all, true)), Follow::NewOrder);
        // at 120 points `Auto` comes to months: picking Month then lays out nothing again
        let months = Sort { group: GroupBy::Month, ..sort };
        let small = |sort: Sort| Seen::of(&sort, all, None, Some(120.0));
        assert_eq!(new_order(small(sort), small(months)), Follow::Stay, "Month while Auto already shows months changes nothing");
        assert_eq!(new_order(small(months), small(sort)), Follow::Stay, "and back");
        // dragging the thumbnail-size slider moves what `Auto` comes to (days, then months) without choosing
        // anything else: the same choice is not another grouping
        let resized = |size: f32| Seen::of(&sort, all, None, Some(size));
        assert_ne!(resized(220.0).shown, resized(120.0).shown, "the slider changes what Auto comes to");
        assert_eq!(new_order(resized(220.0), resized(120.0)), Follow::Stay, "the thumbnail size alone is no new order");
        assert_eq!(new_order(at(sort, all, false), at(regrouped, all, false)), Follow::Stay, "the filmstrip has no date headers");
        assert_eq!(new_order(at(named, all, true), at(named_regrouped, all, true)), Follow::Stay, "a name sort has no date headers");
        assert_eq!(new_order(at(sort, all, true), at(seeded, all, true)), Follow::Stay, "only a shuffle has a seed");
        let shuffle = Sort { key: SortKey::Random, ..sort };
        assert_eq!(new_order(at(shuffle, all, true), at(Sort { seed: 9, ..shuffle }, all, true)), Follow::NewOrder);
        // Recently Added is always newest import first, grouped by import day: only the grouping counts
        let added = LibrarySource::RecentlyAdded;
        assert_eq!(new_order(at(sort, added, true), at(flipped, added, true)), Follow::Stay);
        assert_eq!(new_order(at(sort, added, true), at(Sort { key: SortKey::Random, seed: 3, ..sort }, added, true)), Follow::Stay);
        assert_eq!(new_order(at(named, added, true), at(named_regrouped, added, true)), Follow::NewOrder);
        // Recently Deleted has no date headers
        let deleted = LibrarySource::RecentlyDeleted;
        assert_eq!(new_order(at(sort, deleted, true), at(regrouped, deleted, true)), Follow::Stay);
        assert_eq!(new_order(at(sort, deleted, true), at(flipped, deleted, true)), Follow::NewOrder);
    }

    #[test]
    fn an_empty_folder_suggests_include_subfolders_only_while_it_is_off() {
        let off = lightcraft_engine::Browse { path: "/photos".into(), subfolders: false };
        let on = lightcraft_engine::Browse { path: "/photos".into(), subfolders: true };
        assert_eq!(empty_folder_hint(Some(&off)), "Turn on Include subfolders, or pick another folder under Local");
        assert_eq!(empty_folder_hint(Some(&on)), "Pick another folder under Local");
        assert_eq!(empty_folder_hint(None), "Pick another folder under Local");
    }

    #[test]
    fn ungrouped_justified_rows_fill_the_width() {
        let aspects = [1.5f32, 1.5, 0.66, 1.0, 1.5, 1.5, 1.5];
        let l = layout(&aspects, &[], 600.0, 150.0, false, false);
        assert!(l.headers.is_empty());
        assert_eq!(l.cells.len(), aspects.len());
        // full rows end at the right edge; rows are at most the target height
        let first_row: Vec<&Rect> = l.cells.iter().filter(|c| (c.top() - l.cells[0].top()).abs() < 0.01).collect();
        assert!(first_row.len() >= 2);
        assert!((first_row.last().unwrap().right() - 604.0).abs() < 0.5, "{first_row:?}");
        assert!(first_row.iter().all(|c| c.height() <= 150.0 + 0.01));
        let last = l.cells.last().unwrap();
        assert!(last.right() <= 604.0 + 0.5);
        assert!((l.height - (last.bottom() + 6.0)).abs() < 0.01);
    }

    #[test]
    fn groups_start_new_rows_below_their_headers() {
        let aspects = [1.5f32; 7];
        let l = layout(&aspects, &[(0, 2), (2, 5)], 1000.0, 200.0, false, false);
        assert_eq!(l.headers.len(), 2);
        assert_eq!(l.headers[0].top(), 4.0);
        assert_eq!(l.headers[0].height(), HEADER_H);
        // group 1: two photos in a short row below its header (not stretched)
        assert_eq!(l.cells[0].top(), l.headers[0].bottom());
        assert!((l.cells[0].height() - 200.0).abs() < 0.01);
        assert_eq!(l.cells[1].top(), l.cells[0].top());
        // group 2 starts on a new row below its own header, after group 1's photos
        assert!(l.headers[1].top() >= l.cells[1].bottom());
        assert_eq!(l.cells[2].top(), l.headers[1].bottom());
        assert!((l.cells[2].left() - 4.0).abs() < 0.01, "a group's first photo starts the row");
        for c in &l.cells[2..] {
            assert!(c.top() >= l.headers[1].bottom());
        }
        // every photo has a cell; nothing overlaps
        for (i, a) in l.cells.iter().enumerate() {
            assert!(a.width() > 0.0);
            for b in &l.cells[i + 1..] {
                assert!(!a.shrink(0.5).intersects(b.shrink(0.5)), "{a:?} {b:?}");
            }
            for h in &l.headers {
                assert!(!a.shrink(0.5).intersects(*h));
            }
        }
    }

    /// The row index covers every cell once, in order and top to bottom, so the visible cells
    /// are found by binary search.
    #[test]
    fn rows_index_every_cell_top_to_bottom() {
        let aspects: Vec<f32> = (0..500).map(|i| [1.5f32, 0.66, 1.0, 1.78][i % 4]).collect();
        let groups = [(0, 7), (7, 200), (207, 1), (208, 292)];
        for square in [false, true] {
            let l = layout(&aspects, &groups, 900.0, 140.0, square, false);
            let mut next = 0;
            for (k, row) in l.rows.iter().enumerate() {
                assert_eq!(row.start, next, "rows are contiguous");
                assert!(row.end > row.start);
                for c in &l.cells[row.start..row.end] {
                    assert!((c.top() - row.top).abs() < 0.01 && (c.bottom() - row.bottom).abs() < 0.01, "{c:?} {row:?}");
                }
                if let Some(prev) = k.checked_sub(1).map(|p| l.rows[p]) {
                    assert!(row.top > prev.bottom, "{prev:?} {row:?}");
                }
                next = row.end;
            }
            assert_eq!(next, aspects.len());
            // the binary search finds exactly the cells a linear scan does
            for (top, bottom) in [(0.0, 300.0), (1234.0, 2100.0), (l.height - 50.0, l.height + 900.0), (-500.0, -1.0)] {
                let band = Rect::from_min_max(pos2(0.0, top), pos2(2000.0, bottom));
                let want: Vec<usize> = (0..aspects.len()).filter(|i| l.cells[*i].intersects(band)).collect();
                let got: Vec<usize> = rows_between(&l.rows, top, bottom).iter().flat_map(|r| r.start..r.end).collect();
                assert_eq!(got, want, "square {square} {top}..{bottom}");
            }
        }
    }

    /// The phone's squares: three across, edge to edge, 2 pt apart; a photo fills its square from
    /// the middle of its long side.
    #[test]
    fn phone_tiles_run_edge_to_edge_three_across() {
        let w = 390.0;
        let l = layout(&[1.5; 7], &[], w, ((w - 2.0 * TILE_GAP) / 3.0).floor(), true, true);
        assert_eq!(l.cells[0].left(), 0.0);
        assert_eq!(l.cells[0].top(), l.cells[2].top());
        assert!((w - l.cells[2].right()).abs() < 3.0, "{:?}", l.cells[2]);
        assert_eq!(l.cells[3].left(), 0.0);
        assert!((l.cells[3].top() - l.cells[0].bottom() - TILE_GAP).abs() < 0.01);
        assert!((l.cells[1].left() - l.cells[0].right() - TILE_GAP).abs() < 0.01);
        let wide = cover_uv(300.0, 200.0);
        assert!((wide.width() - 2.0 / 3.0).abs() < 1e-6 && wide.height() == 1.0 && (wide.center().x - 0.5).abs() < 1e-6);
        let tall = cover_uv(200.0, 400.0);
        assert!(tall.width() == 1.0 && (tall.height() - 0.5).abs() < 1e-6 && (tall.min.y - 0.25).abs() < 1e-6);
    }

    #[test]
    fn square_grid_groups_and_auto_levels() {
        let l = layout(&[1.0; 5], &[(0, 3), (3, 2)], 400.0, 100.0, true, false);
        // 4 columns: group 1 fills 3 cells of a row, group 2 starts a new row
        assert_eq!(l.cells[0].top(), l.cells[2].top());
        assert_eq!(l.cells[3].left(), 4.0);
        assert!(l.cells[3].top() > l.cells[0].bottom() + HEADER_H - 1.0);
        assert!((l.cells[0].width() - l.cells[0].height()).abs() < 0.01);
        assert_eq!(resolve_group(GroupBy::Auto, 220.0), GroupBy::Auto);
        assert_eq!(resolve_group(GroupBy::Day, 90.0), GroupBy::Day);
        assert_eq!(resolve_group(GroupBy::Auto, 120.0), GroupBy::Month);
        assert_eq!(resolve_group(GroupBy::Auto, 90.0), GroupBy::Year);
        assert_eq!(resolve_group(GroupBy::None, 220.0), GroupBy::None);
        assert_eq!(resolve_group(GroupBy::Year, 400.0), GroupBy::Year);
    }
}
