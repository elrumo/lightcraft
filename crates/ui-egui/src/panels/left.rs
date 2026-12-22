//! The left "My Photos" panel: library sources, albums tree, and date groups.

use egui::{Align2, Rect, Sense, pos2, vec2};
use lightcraft_catalog::{Album, AlbumId, FolderNode, KeywordNode};
use lightcraft_engine::LibrarySource;
use serde_json::json;

use crate::LightcraftApp;
use crate::icons::{Icon, paint};
use crate::sidebar::SidebarSection;
use crate::theme::Tokens;
use crate::widgets::{icon_button, register};

mod albums;
mod dates;
mod folders;
mod keywords;
mod local;
mod rows;
mod sections;

use albums::albums_rows;
pub(crate) use albums::drag_auto_scroll;
pub(crate) use albums::forget_hover;
pub use albums::{album_drag_feedback, auto_scroll_speed};
pub(crate) use dates::browse_all_photos;
use dates::date_rows;
pub(crate) use folders::{created_text, folder_row_of, move_photos, moved_text};
use folders::{folder_rows, reveal_chosen};
use keywords::{keyword_rows, server_folders_section};
pub(crate) use local::{fs_cached, fs_cached_running};
use local::{local_now, local_rows};
pub(crate) use rows::OPENED_AT;
pub(crate) use rows::disclosure_name;
#[cfg(test)]
pub(crate) use rows::{INDENT_STEP, MIN_INDENT_STEP};
use rows::{LIBFOLDER_REVEALED, Row, SCROLL_TO_ROW, SCROLL_UNTIL, ask_scroll, set_tree_open};
pub(crate) use rows::{content_width, indent_step, step_for};
pub(crate) use sections::PlacedSection;
pub use sections::section_drag_feedback;
#[cfg(test)]
pub(crate) use sections::section_drop_before;
use sections::{SECTION_GAP, heading, missing_count, pinned_header, section, section_drag, sections_menu, visible_right};

/// Draw the My Photos sidebar: title and open-library name, the scrollable sources, albums,
/// folders and sections, with the section visibility menu on the title.
pub fn show(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    let frame = egui::Frame::NONE.fill(t.chrome).stroke(egui::Stroke::new(1.0, t.divider));
    frame.show(ui, |ui| body(app, ui));
}

/// The "My Photos" sidebar content (library sources, albums, folders): the side panel on desktop,
/// a page of its own in the compact layout.
pub fn body(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    let phone = crate::is_compact(ui.ctx());
    crate::file_drop::note_sidebar(ui.ctx(), ui.max_rect());
    // a phone's albums page: under its own title "Albums" the list starts at once
    let page = phone && ui.ctx().content_rect().width() < super::compact::WIDE_PT;
    {
        ui.spacing_mut().item_spacing.y = 0.0;
        // the title offers the sections' menu too: where hidden sections come back from
        let (hr, title) = ui.allocate_exact_size(vec2(ui.available_width(), if page { 6.0 } else { 44.0 }), Sense::click());
        crate::widgets::announce(&title, crate::i18n::tr("My Photos"));
        register(ui, "sidebarTitle", hr);
        crate::widgets::context_menu(&title, |ui| sections_menu(app, ui, None));
        // the open library's name under the title, so nobody edits in the wrong one (issue #902)
        let library = crate::panels::settings::open_library_name(app);
        let title_y = if library.is_some() { hr.center().y - 7.0 } else { hr.center().y };
        if !page {
            heading(ui, pos2(hr.left() + 18.0, title_y), "My Photos", t.semibold(15.0), t.text);
        }
        if let Some(name) = library.as_ref().filter(|_| !page) {
            ui.painter().with_clip_rect(hr.shrink2(vec2(18.0, 0.0))).text(
                pos2(hr.left() + 18.0, hr.center().y + 10.0),
                Align2::LEFT_CENTER,
                name,
                t.font(11.0),
                t.text_dim,
            );
            crate::widgets::register(ui, "label:libraryName", hr);
            if let Some(l) = app.session.library.as_ref() {
                title.on_hover_text(l.dir.display().to_string());
            }
        }
        let counts = app.caches.counts(&app.session.catalog);
        let (total, picks, deleted) = (counts.total, counts.picks, counts.deleted);
        let carrying = app.ui.dragging_album.is_some() || app.ui.dragging_section.is_some();
        let mut scroll = egui::ScrollArea::both().id_salt("left-scroll").auto_shrink([false, false]);
        if phone && carrying {
            // (a finger carrying an album moves it, not the list: the list scrolls at its edges, `drag_auto_scroll`)
            scroll = scroll.scroll_source(egui::scroll_area::ScrollSource { drag: egui::scroll_area::DragScroll::Never, ..Default::default() });
        }
        let out = scroll.show_viewport(ui, |ui, viewport| {
            if page && let Some(name) = &library {
                // the open library's name, so nobody edits in the wrong one (issue #902)
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
                ui.painter().with_clip_rect(r.shrink2(vec2(16.0, 0.0))).text(
                    r.left_center() + vec2(16.0, 0.0),
                    Align2::LEFT_CENTER,
                    name,
                    t.font(13.0),
                    t.text_dim,
                );
                register(ui, "label:libraryName", r);
            }
            drag_auto_scroll(app, ui);
            // where the visible part of the content starts (screen y), for the pinned header
            let view_top = ui.cursor().top() + viewport.min.y;
            ui.data_mut(|d| d.insert_temp(egui::Id::unique("left-view-top"), view_top));
            // rows are as wide as the widest one needs (last frame), at least the panel
            let wide = viewport.width().max(content_width(ui.ctx()));
            ui.set_min_width(wide);
            ui.set_max_width(wide);
            ui.data_mut(|d| {
                d.insert_temp(egui::Id::unique("left-content-width-next"), 0.0f32);
                d.insert_temp(egui::Id::unique("left-deepest-indent-next"), 0.0f32);
                // where the visible part of the content ends (screen x), for what stays at the edge
                d.insert_temp(egui::Id::unique("left-visible-right"), ui.cursor().left() + viewport.max.x);
            });
            // (while People is shown, it is the row that is chosen)
            let people_shown = app.ui.view == crate::state::ViewMode::People;
            let src = app.session.source;
            for (id, icon, label, count, s) in [
                ("all", Icon::Photos, "All Photos", Some(total), LibrarySource::All),
                ("recentlyAdded", Icon::Clock, "Recently Added", None, LibrarySource::RecentlyAdded),
            ] {
                if Row::new(id, icon, label).count(count).selected(src == s && !people_shown).show(app, ui).clicked() {
                    let _ = app.run("library.source", json!({"kind": id}));
                    leave_people(app);
                }
            }
            // the people named in the photos (the People view; on a phone, a screen of its own)
            let people = app.caches.people(&app.session.catalog, &lightcraft_catalog::Filter::default()).len();
            if Row::new("people", Icon::Person, "People").count(Some(people)).selected(people_shown).show(app, ui).clicked() {
                let _ = app.run("view.people", json!({}));
                if app.compact {
                    app.ui.left_panel = false;
                }
            }
            if Row::new("picks", Icon::FlagPick, "Picks")
                .count(Some(picks))
                .selected(src == LibrarySource::Picks && !people_shown)
                .show(app, ui)
                .clicked()
            {
                let _ = app.run("library.source", json!({"kind": "picks"}));
                leave_people(app);
            }
            // photos whose files can't be found (checked every few seconds, not every frame)
            let missing = missing_count(app, ui);
            if (missing > 0 || src == LibrarySource::Missing)
                && Row::new("missing", Icon::Folder, "Missing Photos")
                    .count(Some(missing))
                    .selected(src == LibrarySource::Missing)
                    .show(app, ui)
                    .clicked()
            {
                let _ = app.run("library.source", json!({"kind": "missing"}));
            }
            if Row::new("recentlyDeleted", Icon::Trash, "Recently Deleted")
                .count(Some(deleted))
                .selected(src == LibrarySource::RecentlyDeleted)
                .show(app, ui)
                .clicked()
            {
                let _ = app.run("library.source", json!({"kind": "recentlyDeleted"}));
            }
            // the photos the sensitive-content model flagged, to look through (once it flagged any)
            let flagged = app.session.sensitive_ids().len();
            if (flagged > 0 || src == LibrarySource::Sensitive)
                && Row::new("sensitive", Icon::EyeOff, "Possibly Sensitive")
                    .count(Some(flagged))
                    .selected(src == LibrarySource::Sensitive && !people_shown)
                    .show(app, ui)
                    .clicked()
            {
                let _ = app.run("library.source", json!({"kind": "sensitive"}));
                leave_people(app);
            }
            // the hidden photos: behind the password, so a padlock and no count while locked
            let unlocked = app.session.hidden.unlocked();
            let (icon, count) = if unlocked { (Icon::EyeOff, Some(counts.hidden)) } else { (Icon::Lock, None) };
            if Row::new("hidden", icon, "Hidden").count(count).selected(src == LibrarySource::Hidden && !people_shown).show(app, ui).clicked()
                && let Err(e) = crate::panels::dialogs::open_hidden(app, false)
            {
                app.toast(ui.ctx(), e);
            }
            // the album just made: the folders down to it open, once (also when the section is shut)
            let reveal = app.ui.reveal_album.take();
            if reveal.is_some() {
                // …and Albums itself is shown and opened, so the new album can be seen
                app.ui.sidebar.reveal(SidebarSection::Albums);
            }
            // the keyword just made from Keywords' header: the section and the keywords above it open
            if let Some(path) = app.ui.reveal_keyword.take() {
                app.ui.sidebar.reveal(SidebarSection::Keywords);
                let mut above = String::new();
                let mut names = path.split('|').peekable();
                while let Some(name) = names.next().filter(|_| names.peek().is_some()) {
                    if !above.is_empty() {
                        above.push('|');
                    }
                    above.push_str(name);
                    set_tree_open(ui, egui::Id::unique(("kw-open", above.to_lowercase())), true);
                }
                // …and the sidebar scrolls to it
                ask_scroll(ui, format!("keyword:{path}"));
            }
            server_folders_section(app, ui);
            // the folder Show in Folders went to: Folders is shown and opened, and so are the
            // folders above it, also when it was already the one shown and one was folded by hand…
            if let Some(path) = app.ui.reveal_folder.take() {
                app.ui.sidebar.reveal(SidebarSection::Folders);
                ui.data_mut(|d| d.remove::<Option<String>>(egui::Id::unique(LIBFOLDER_REVEALED)));
                // …and the sidebar scrolls to it
                ask_scroll(ui, format!("libfolder:{path}"));
            }
            // Local keeps track of the folder being browsed whether or not it is drawn
            let local = local_now(app, ui);
            let shown: Vec<SidebarSection> = app.ui.sidebar.shown().collect();
            let mut placed: Vec<PlacedSection> = Vec::with_capacity(shown.len());
            for s in shown {
                let at = match s {
                    SidebarSection::Albums => {
                        let rows = app.session.catalog.albums().filter(|a| a.parent.is_none()).count();
                        section(app, ui, s, rows, |app, ui| albums_rows(app, ui, reveal))
                    }
                    SidebarSection::Local => {
                        let Some(local) = &local else { continue };
                        section(app, ui, s, local.places.places.len(), |app, ui| local_rows(app, ui, local))
                    }
                    SidebarSection::ByDate => {
                        let rows = app.caches.date_groups(&app.session.catalog).len();
                        section(app, ui, s, rows, date_rows)
                    }
                    SidebarSection::Folders => {
                        let tree = app.caches.folder_tree(&app.session.catalog);
                        section(app, ui, s, tree.len(), |app, ui| {
                            reveal_chosen(app, ui, &tree);
                            folder_rows(app, ui, &tree, 0.0, None);
                        })
                    }
                    SidebarSection::Keywords => {
                        let tree = app.caches.keyword_tree(&app.session.catalog);
                        section(app, ui, s, tree.len(), |app, ui| keyword_rows(app, ui, &tree, 0.0, None))
                    }
                };
                placed.push(at);
            }
            // (asked again while the rows above it unfold)
            if ui.input(|i| i.time) >= ui.data(|d| d.get_temp::<f64>(egui::Id::unique(SCROLL_UNTIL))).unwrap_or(0.0) {
                ui.data_mut(|d| d.remove::<String>(egui::Id::unique(SCROLL_TO_ROW)));
            } else {
                ui.ctx().request_repaint();
            }
            // room below the last section (a section dragged to the end is dropped here; on a phone,
            // the last rows scroll up clear of Create New)
            ui.add_space(if page { CREATE_H + 40.0 } else { SECTION_GAP * 2.0 });
            pinned_header(app, ui, &placed, view_top);
            section_drag(app, ui, &placed);
            if page {
                create_new(ui);
            }
            // what the rows asked for becomes next frame's width
            let next = ui.data(|d| d.get_temp::<f32>(egui::Id::unique("left-content-width-next"))).unwrap_or(0.0);
            if (next - content_width(ui.ctx())).abs() > 0.5 {
                ui.data_mut(|d| d.insert_temp(egui::Id::unique("left-content-width"), next));
                ui.ctx().request_repaint();
            }
            // …and the deepest row drawn (or passed over out of sight) sets next frame's step
            let deepest = ui.data(|d| d.get_temp::<f32>(egui::Id::unique("left-deepest-indent-next"))).unwrap_or(0.0);
            let step = step_for(viewport.width(), deepest);
            if step != indent_step(ui.ctx()) {
                ui.data_mut(|d| d.insert_temp(egui::Id::unique("left-indent-step"), step));
                ui.ctx().request_repaint();
            }
        });
        if page {
            super::mobile::scrolled(ui.ctx(), "albums", &out);
            if carrying {
                super::mobile::hold(ui.ctx());
            }
        }
    }
}

/// Height of the phone's Create New capsule.
const CREATE_H: f32 = 52.0;

/// A phone's "+ Create New" (`button:createNew`): an outlined capsule floating over the bottom of the
/// albums list, as Lightroom's mobile app has it. It offers what Albums' + does (the `newAlbum` sheet,
/// [`new_album_rows`]). Call last in the list's scroll area.
fn create_new(ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    let view = ui.clip_rect();
    let label = crate::i18n::tr("Create New");
    let galley = ui.painter().layout_no_wrap(label.to_string(), t.semibold(17.0), t.text);
    let w = galley.size().x + 18.0 + 10.0 + 2.0 * 24.0;
    let r = Rect::from_center_size(pos2(view.center().x, view.bottom() - 16.0 - CREATE_H / 2.0), vec2(w, CREATE_H));
    let resp = ui.interact(r, egui::Id::unique("left-create-new"), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    register(ui, "button:createNew", r);
    let k = crate::glass::press(ui.ctx(), &resp);
    let r = r.expand(2.0 * k);
    let p = ui.painter();
    p.rect_filled(r, CREATE_H / 2.0, t.chrome);
    p.rect_stroke(r, CREATE_H / 2.0, egui::Stroke::new(2.0, t.text.gamma_multiply(0.85)), egui::StrokeKind::Inside);
    let left = r.center().x - (galley.size().x + 28.0) / 2.0;
    paint(p, Rect::from_min_size(pos2(left, r.center().y - 9.0), vec2(18.0, 18.0)), Icon::Plus, t.text);
    p.galley(pos2(left + 28.0, r.center().y - galley.size().y / 2.0), galley, t.text);
    if resp.clicked() {
        super::mobile::open_actions(ui.ctx(), "newAlbum");
    }
}

/// The phone's Create New sheet: what Albums' + offers ([`new_album_menu`]) as finger-sized rows.
pub(crate) fn new_album_rows(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    for (id, icon, label, command) in [
        ("newAlbum", Icon::Album, "Album", "dialog.newAlbum"),
        ("newSmartAlbum", Icon::SmartAlbum, "Smart Album", "dialog.smartAlbum"),
        ("newSmartAlbumFromFilter", Icon::Filter, "Smart Album from Filter", "dialog.newSmartAlbum"),
        ("newFolder", Icon::Folder, "Folder", "dialog.newFolder"),
    ] {
        if super::mobile::row(ui, id, Some(icon), crate::i18n::tr(label), true)
            && let Err(e) = app.run(command, json!({}))
        {
            app.toast(ui.ctx(), e);
        }
    }
    if app.session.catalog.album_children_are_ordered(None) {
        super::mobile::row_gap(ui);
        if super::mobile::row(ui, "sortAlbums", Some(Icon::Sort), crate::i18n::tr("Sort Albums A–Z"), true) {
            let _ = app.run("album.sort", json!({}));
        }
    }
}

/// A collection picked while People is shown: its photos, in the grid People was opened from.
pub(crate) fn leave_people(app: &mut LightcraftApp) {
    if app.ui.view == crate::state::ViewMode::People {
        app.ui.person_page = None;
        app.ui.view = if app.ui.grid_mode == crate::state::ViewMode::SquareGrid {
            crate::state::ViewMode::SquareGrid
        } else {
            crate::state::ViewMode::PhotoGrid
        };
    }
}
