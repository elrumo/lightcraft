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

#[cfg(test)]
mod style_tests;

pub(crate) use albums::drag_auto_scroll;
pub(crate) use albums::forget_hover;
pub(crate) use albums::top_level_drop_target;
pub(crate) use albums::{SIDEBAR_ALBUMS, albums_rows};
pub use albums::{album_drag_feedback, auto_scroll_speed};
pub(crate) use dates::browse_all_photos;
use dates::date_rows;
pub(crate) use folders::folder_moved_message;
#[cfg(test)]
pub(crate) use folders::move_folder_to;
pub(crate) use folders::{created_text, folder_row_of, keep_selection_visible, move_photos, moved_text};
use folders::{folder_rows, reveal_chosen};
use keywords::{keyword_rows, server_folders_section};
pub(crate) use local::{fs_cached, fs_cached_running, local_listing_pending, observe_browse, reset_local_listing_pending};
use local::{local_now, local_rows};
pub(crate) use rows::OPENED_AT;
pub(crate) use rows::disclosure_name;
#[cfg(test)]
pub(crate) use rows::{INDENT_STEP, MIN_INDENT_STEP, indent_step, step_for};
use rows::{SCROLL_TO_ROW, SCROLL_UNTIL, SideEvent, SideRow, SideSpec, ask_scroll, content_width, set_tree_open, settle_layout, side_list};
pub use sections::section_drag_feedback;
pub(crate) use sections::{PlacedSection, adopt_drags, with_visible_right};

/// Where the sidebar's visible part ends this frame (its inner right edge while the sidebar
/// scrolls sideways): the tests read it to say what "at the edge" means.
#[cfg(test)]
pub(crate) fn sidebar_visible_right(ctx: &egui::Context) -> f32 {
    sections::visible_right_of(ctx)
}
#[cfg(test)]
pub(crate) use sections::section_drop_before;
use sections::{SECTION_GAP, header_h, heading, missing_count, pinned_header, section, section_drag, sections_menu, sidebar_title};

/// Draw the My Photos sidebar: title and open-library name, the scrollable sources, albums,
/// folders and sections, with the section visibility menu on the title.
pub fn show(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    // (the dock shows the panel edge to edge: the margin round the lists is the panel's own, inside its border)
    let frame = egui::Frame::NONE
        .fill(t.chrome)
        .stroke(egui::Stroke::new(1.0, t.divider))
        .inner_margin(egui::Margin::same(craft::ui::runtime::env::Env::of(ui).tokens.space.pad.regular as i8));
    frame.show(ui, |ui| body(app, ui));
}

/// The "My Photos" sidebar content (library sources, albums, folders): the side panel on desktop,
/// a page of its own in the compact layout.
pub fn body(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    if !rows::measuring(ui) {
        clear_focused_folder(ui.ctx());
    }
    // the drags of sections and albums are the framework's: the app's state follows them
    sections::adopt_drags(app, ui);
    crate::file_drop::note_sidebar(ui.ctx(), ui.max_rect());
    let phone = crate::is_compact(ui.ctx());
    // a phone's albums page: under its own title "Albums" the list starts at once
    let page = phone && ui.ctx().content_rect().width() < super::compact::WIDE_PT;
    ui.spacing_mut().item_spacing.y = 0.0;
    // the title offers the sections' menu too: where hidden sections come back from
    if phone {
        phone_title(app, ui, page);
    } else {
        sidebar_title(app, ui);
    }
    let carrying = app.ui.dragging_album.is_some() || app.ui.dragging_section.is_some();
    let mut scroll = egui::ScrollArea::both().id_salt("left-scroll").auto_shrink([false, false]);
    if phone && carrying {
        // (a finger carrying an album moves it, not the list: the list scrolls at its edges, `drag_auto_scroll`)
        scroll = scroll.scroll_source(egui::scroll_area::ScrollSource { drag: egui::scroll_area::DragScroll::Never, ..Default::default() });
    }
    let out = scroll.show_viewport(ui, |ui, viewport| {
        #[cfg(test)]
        ui.data_mut(|d| d.insert_temp(egui::Id::unique("left-scroll-test-clip"), ui.clip_rect()));
        if page {
            page_library_name(app, ui);
        }
        drag_auto_scroll(app, ui);
        // where the visible part of the content starts (screen y), for the pinned header
        let view_top = ui.cursor().top() + viewport.min.y;
        ui.data_mut(|d| d.insert_temp(egui::Id::unique("left-view-top"), view_top));
        // rows are as wide as the deepest one asks (last frame), at least the panel; the sidebar
        // scrolls sideways when that exceeds the panel
        let wide = viewport.width().max(content_width(ui.ctx()));
        ui.set_min_width(wide);
        ui.set_max_width(wide);
        // where the visible part of the content ends (screen x), for what stays at the edge
        ui.data_mut(|d| d.insert_temp(egui::Id::unique("left-visible-right"), ui.cursor().left() + viewport.max.x));
        sources(app, ui, viewport.width());
        let reveal = reveals(app, ui);
        server_folders_section(app, ui);
        let placed = all_sections(app, ui, reveal);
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
        settle_layout(ui.ctx(), viewport.width());
        if let Some(row) = ui.data_mut(|d| d.remove_temp::<Option<Rect>>(egui::Id::unique(rows::REVEAL_RECT)).flatten()) {
            // The caller owns a different clip than its themed list. Use the actual vertical
            // viewport and center the target away from the sticky header and edge margins.
            let bottom = view_top + viewport.height();
            if row.top() < view_top + header_h(ui) || row.bottom() > bottom {
                let delta = (view_top + bottom) / 2.0 - row.center().y;
                ui.scroll_with_delta_animation(vec2(0.0, delta), egui::style::ScrollAnimation::none());
                ui.ctx().request_repaint();
            }
        }
        // a drag the lists started this frame is adopted at once
        sections::adopt_drags(app, ui);
    });
    if page {
        super::mobile::scrolled(ui.ctx(), "albums", &out);
        if carrying {
            super::mobile::hold(ui.ctx());
        }
    }
}

/// A phone's title over the list: My Photos and the open library's name in the wide layout's side
/// panel, and only a little room on the albums page (`page`), which has a title of its own.
fn phone_title(app: &mut LightcraftApp, ui: &mut egui::Ui, page: bool) {
    let t = Tokens::get(ui.ctx());
    let (hr, title) = ui.allocate_exact_size(vec2(ui.available_width(), if page { 6.0 } else { 44.0 }), Sense::click());
    crate::widgets::announce(&title, crate::i18n::tr("My Photos"));
    register(ui, "sidebarTitle", hr);
    let request = title.secondary_clicked().then(|| (String::new(), rows::MenuAt::Point(title.interact_pointer_pos().unwrap_or(hr.center()))));
    rows::host_menu(ui, "sidebar-title", crate::i18n::tr("My Photos"), Some(&title), request, |ui, _| sections_menu(app, ui, None));
    if page {
        return;
    }
    // the open library's name under the title, so nobody edits in the wrong one (issue #902)
    let library = crate::panels::settings::open_library_name(app);
    let title_y = if library.is_some() { hr.center().y - 7.0 } else { hr.center().y };
    heading(ui, pos2(hr.left() + 18.0, title_y), "My Photos");
    if let Some(name) = &library {
        ui.painter().with_clip_rect(hr.shrink2(vec2(18.0, 0.0))).text(
            pos2(hr.left() + 18.0, hr.center().y + 10.0),
            Align2::LEFT_CENTER,
            name,
            t.font(11.0),
            t.text_dim,
        );
        register(ui, "label:libraryName", hr);
    }
}

/// On a phone's albums page, the open library's name first in the list, so nobody edits in the wrong
/// one (issue #902).
fn page_library_name(app: &LightcraftApp, ui: &mut egui::Ui) {
    let Some(name) = crate::panels::settings::open_library_name(app) else { return };
    let t = Tokens::get(ui.ctx());
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
    let at = r.left_center() + vec2(16.0, 0.0);
    ui.painter().with_clip_rect(r.shrink2(vec2(16.0, 0.0))).text(at, Align2::LEFT_CENTER, name, t.font(13.0), t.text_dim);
    register(ui, "label:libraryName", r);
}

/// The library's own collections, above the sections: All Photos, Recently Added, People, Picks,
/// Missing Photos, Recently Deleted, Possibly Sensitive and Hidden. `width`: the visible width.
fn sources(app: &mut LightcraftApp, ui: &mut egui::Ui, width: f32) {
    let counts = app.caches.counts(&app.session.catalog);
    let src = app.session.source;
    // photos whose files can't be found (checked every few seconds, not every frame)
    let (missing, kde_mount) = missing_count(app, ui);
    // the people named in the photos (the People view; on a phone, a screen of its own)
    let people = app.caches.everyone(&app.session.catalog).len();
    let mut sources = vec![
        SideRow::new("all", "image", crate::i18n::tr("All Photos")).count(Some(counts.total)),
        SideRow::new("recentlyAdded", "clock", crate::i18n::tr("Recently Added")),
        SideRow::new("people", "person", crate::i18n::tr("People")).count(Some(people)),
        SideRow::new("picks", "flag", crate::i18n::tr("Picks")).count(Some(counts.picks)),
    ];
    if missing > 0 || src == LibrarySource::Missing {
        sources.push(SideRow::new("missing", "folder", crate::i18n::tr("Missing Photos")).count(Some(missing)));
    }
    sources.push(SideRow::new("recentlyDeleted", "trash", crate::i18n::tr("Recently Deleted")).count(Some(counts.deleted)));
    // the photos the sensitive-content model flagged, to look through (once it flagged any)
    let flagged = app.session.sensitive_ids().len();
    if flagged > 0 || src == LibrarySource::Sensitive {
        sources.push(SideRow::new("sensitive", "eye-off", crate::i18n::tr("Possibly Sensitive")).count(Some(flagged)));
    }
    // the hidden photos: behind the password, so a padlock and no count while locked
    let (icon, count) = if app.session.hidden.unlocked() { ("eye-off", Some(counts.hidden)) } else { ("lock", None) };
    sources.push(SideRow::new("hidden", icon, crate::i18n::tr("Hidden")).count(count));
    let chosen = match src {
        // (while People is shown, it is the row that is chosen)
        _ if app.ui.view == crate::state::ViewMode::People => Some("people"),
        LibrarySource::All => Some("all"),
        LibrarySource::RecentlyAdded => Some("recentlyAdded"),
        LibrarySource::Picks => Some("picks"),
        LibrarySource::Missing => Some("missing"),
        LibrarySource::RecentlyDeleted => Some("recentlyDeleted"),
        LibrarySource::Sensitive => Some("sensitive"),
        LibrarySource::Hidden => Some("hidden"),
        _ => None,
    };
    let spec = SideSpec::new("sources", crate::i18n::tr("Library"), app.ui.show_counts).flat().selected(chosen);
    let out = side_list(ui, spec, sources);
    if out.focused_key.is_some() {
        set_focused_folder(ui.ctx(), FocusedFolder::Leaf);
    }
    for event in out.events {
        if let SideEvent::Activate(kind) = event {
            choose_source(app, ui, &kind);
        }
    }
    if src == LibrarySource::Missing && missing > 0 && kde_mount {
        ui.scope(|ui| {
            ui.set_max_width(width);
            ui.add(egui::Label::new(crate::i18n::tr(
                "Some missing originals were on a temporary KDE mount. Open File → Find Missing Photos… and select the matching folder on a permanent mount of the same share.",
            )).wrap());
        });
    }
}

/// A click on one of the library's own collections ([`sources`]).
fn choose_source(app: &mut LightcraftApp, ui: &egui::Ui, kind: &str) {
    match kind {
        "people" => {
            let _ = app.run("view.people", json!({}));
            if app.compact {
                app.ui.left_panel = false;
            }
        }
        "hidden" => {
            if let Err(e) = crate::panels::dialogs::open_hidden(app, false) {
                app.toast(ui.ctx(), e);
            }
        }
        _ => {
            let _ = app.run("library.source", json!({"kind": kind}));
            leave_people(app);
        }
    }
}

/// What was asked to be shown in the sidebar: its section and the rows above it open, and the
/// sidebar scrolls to it. Returns the album just made, for [`albums_rows`].
fn reveals(app: &mut LightcraftApp, ui: &egui::Ui) -> Option<u64> {
    // the album just made: the folders down to it open, once (also when the section is shut)
    let reveal = app.ui.reveal_album.take();
    if reveal.is_some() {
        // …and Albums itself is shown and opened, so the new album can be seen
        app.ui.sidebar.reveal(SidebarSection::Albums);
    }
    // The keyword just made from the header opens its section and ancestors. A sizing pass
    // can run first while the dialog closes, but cannot scroll; do not consume its reveal.
    if rows::measuring(ui) || !ui.is_enabled() {
        return reveal;
    }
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
        ask_scroll(ui, &format!("keyword:{path}"));
    }
    // the folder Show in Folders went to: Folders is shown and opened, and so are the
    // folders above it, also when it was already the one shown and one was folded by hand…
    if let Some(path) = app.ui.reveal_folder.take() {
        app.ui.sidebar.reveal(SidebarSection::Folders);
        let tree = app.caches.folder_tree(&app.session.catalog);
        folders::reveal_folder_path(ui.ctx(), &tree, &path);
        // …and the sidebar scrolls to it
        ask_scroll(ui, &format!("libfolder:{path}"));
    }
    reveal
}

/// Every shown section with its rows, and where each was drawn.
fn all_sections(app: &mut LightcraftApp, ui: &mut egui::Ui, reveal: Option<u64>) -> Vec<PlacedSection> {
    // Local keeps track of the folder being browsed whether or not it is drawn
    let local = local_now(app, ui);
    let shown: Vec<SidebarSection> = app.ui.sidebar.shown().collect();
    let mut placed: Vec<PlacedSection> = Vec::with_capacity(shown.len());
    for s in shown {
        let at = match s {
            SidebarSection::Albums => {
                let rows = app.session.catalog.albums().filter(|a| a.parent.is_none()).count();
                section(app, ui, s, rows, |app, ui| albums_rows(app, ui, reveal, SIDEBAR_ALBUMS))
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
                    reveal_chosen(app, ui.ctx(), &tree);
                    folder_rows(app, ui, &tree);
                })
            }
            SidebarSection::Keywords => {
                let tree = app.caches.keyword_tree(&app.session.catalog);
                section(app, ui, s, tree.len(), |app, ui| keyword_rows(app, ui, &tree))
            }
        };
        placed.push(at);
    }
    placed
}

/// The row that held keyboard focus in the Library sidebar on the last live pass.
#[derive(Clone, Debug)]
pub(super) enum FocusedFolder {
    Library(String),
    Local { place: String, path: String },
    Branch { kind: &'static str, key: String, open_id: egui::Id },
    Header(SidebarSection),
    Pending(String),
    Failure(String),
    SectionLeaf(SidebarSection),
    Leaf,
}

#[derive(Clone)]
struct FocusedFolderRecord {
    target: FocusedFolder,
    owner: Option<egui::Id>,
}

fn focused_folder_id() -> egui::Id {
    egui::Id::unique("left-focused-folder")
}

fn clear_focused_folder(ctx: &egui::Context) {
    ctx.data_mut(|d| d.remove::<FocusedFolderRecord>(focused_folder_id()));
}

pub(super) fn set_focused_folder(ctx: &egui::Context, target: FocusedFolder) {
    let owner = ctx.memory(|m| m.focused());
    ctx.data_mut(|d| d.insert_temp(focused_folder_id(), FocusedFolderRecord { target, owner }));
}

fn focused_folder(ctx: &egui::Context) -> Option<FocusedFolder> {
    let record = ctx.data(|d| d.get_temp::<FocusedFolderRecord>(focused_folder_id()))?;
    (record.owner == ctx.memory(|m| m.focused())).then_some(record.target)
}

/// A parameter that is text when given: absent, `null` and `""` are not given, anything else is refused.
fn text_param<'a>(p: &'a serde_json::Value, key: &str) -> Result<Option<&'a str>, String> {
    match p.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s.as_str()).filter(|s| !s.is_empty())),
        Some(other) => Err(format!("`{key}` must be text, not {other}")),
    }
}

/// The Folders row that stands for `path`, if there is one.
fn library_target(app: &mut LightcraftApp, path: &str) -> Option<FocusedFolder> {
    let tree = app.caches.folder_tree(&app.session.catalog);
    folder_row_of(&tree, path).map(folders::focused_target)
}

/// The Local row that stands for `path`, in `place` or else in the most specific place holding it.
fn local_target(
    app: &LightcraftApp,
    ctx: &egui::Context,
    path: &str,
    place: Option<&str>,
    open: bool,
    lookup: local::Lookup,
) -> Result<FocusedFolder, local::RowLookupError> {
    let requested = (!open).then(|| local::requested_collapse_target(app, ctx, path, place)).flatten();
    let (place, path) = match local::row_for(app, ctx, path, place, lookup) {
        Ok(row) => row,
        Err(error) => requested.clone().ok_or(error)?,
    };
    if local::at_disclosure_limit(&place, &path) {
        return Err(local::RowLookupError::Failure(local::disclosure_limit_message(&path)));
    }
    let saved_here = requested.as_ref().is_some_and(|(root, branch)| local::same_folder(root, &place) && local::same_folder(branch, &path));
    if open || (!saved_here && !local::branch_is_open(ctx, &place, &path)) {
        local::require_listing(ctx, &path, lookup)?;
    }
    Ok(FocusedFolder::Local { place, path })
}

/// Prefer Folders for untyped paths, unless its match is an alias for a different native Unix path.
fn untyped_folder_target(app: &mut LightcraftApp, ctx: &egui::Context, path: &str, open: bool) -> Result<FocusedFolder, String> {
    let tree = app.caches.folder_tree(&app.session.catalog);
    let library = folder_row_of(&tree, path);
    let alias = library.is_some_and(|node| cfg!(unix) && path.starts_with('/') && path.contains('\\') && !local::same_folder(path, &node.path));
    if let Some(node) = library
        && !alias
    {
        let target = folders::focused_target(node);
        // A Folders row only has children for subfolders with imported photos, so a childless one
        // may still be a disk folder that Local can expand.
        if matches!(target, FocusedFolder::Leaf) {
            match local_target(app, ctx, path, None, open, local::Lookup::Named) {
                // Only a Local row with subfolders (or one still being listed) is worth acting on.
                Ok(FocusedFolder::Local { place, path }) => match local::focused_target(ctx, place, path, open, local::Lookup::Named) {
                    FocusedFolder::Leaf => {}
                    expandable => return Ok(expandable),
                },
                Ok(_) => {}
                Err(local::RowLookupError::Pending(e) | local::RowLookupError::Failure(e)) => return Err(e),
                Err(local::RowLookupError::Refused(_)) => {}
            }
        }
        return Ok(target);
    }

    match local_target(app, ctx, path, None, open, local::Lookup::Named) {
        Ok(target) => Ok(target),
        Err(local::RowLookupError::Pending(e) | local::RowLookupError::Failure(e)) => Err(e),
        Err(local::RowLookupError::Refused(_)) => {
            library.filter(|_| !alias).map(folders::focused_target).ok_or_else(|| format!("`{path}` is not a folder in Folders or Local"))
        }
    }
}

pub(crate) fn library_visible(app: &LightcraftApp) -> bool {
    !app.ui.fullscreen
        && app.ui.left_panel
        && app.ui.docking.as_ref().is_none_or(|workspace| crate::docking::exposed_in(workspace, crate::docking::Panel::Library))
}

pub(crate) fn local_expansion_status(app: &LightcraftApp, ctx: &egui::Context) -> serde_json::Value {
    if library_visible(app) && section_open(app, SidebarSection::Local) { local::listing_status(ctx) } else { serde_json::Value::Null }
}

fn section_open(app: &LightcraftApp, s: SidebarSection) -> bool {
    s.available() && !app.ui.sidebar.is_hidden(s) && !app.ui.sidebar.is_collapsed(s)
}

fn find_keyword<'a>(nodes: &'a [KeywordNode], key: &str) -> Option<&'a KeywordNode> {
    for n in nodes {
        if n.path == key {
            return Some(n);
        }
        if let Some(found) = find_keyword(&n.children, key) {
            return Some(found);
        }
    }
    None
}

fn revalidate_focused(app: &mut LightcraftApp, ctx: &egui::Context, focused: FocusedFolder, open: bool) -> Option<FocusedFolder> {
    let valid = match focused {
        FocusedFolder::Library(ref path) => {
            if !section_open(app, SidebarSection::Folders) {
                return None;
            }
            let tree = app.caches.folder_tree(&app.session.catalog);
            return folder_row_of(&tree, path).map(folders::focused_target);
        }
        FocusedFolder::Local { ref place, ref path } => {
            if !section_open(app, SidebarSection::Local) {
                return None;
            }
            return match local::row_for(app, ctx, path, Some(place), local::Lookup::Interactive) {
                Ok((place, path)) => Some(local::focused_target(ctx, place, path, open, local::Lookup::Interactive)),
                Err(local::RowLookupError::Pending(e)) => Some(FocusedFolder::Pending(e)),
                Err(local::RowLookupError::Failure(e)) => Some(FocusedFolder::Failure(e)),
                Err(local::RowLookupError::Refused(_)) => None,
            };
        }
        FocusedFolder::Branch { kind, ref key, .. } => match kind {
            "albumFolder" => {
                if !section_open(app, SidebarSection::Albums) {
                    return None;
                }
                let album = app.session.catalog.album(AlbumId(key.parse().ok()?))?;
                return if album.folder && !app.session.catalog.album_children(Some(album.id)).is_empty() {
                    Some(focused)
                } else {
                    Some(FocusedFolder::SectionLeaf(SidebarSection::Albums))
                };
            }
            "date" => {
                section_open(app, SidebarSection::ByDate)
                    && app.caches.date_groups(&app.session.catalog).iter().any(|g| g.year == *key || g.months.iter().any(|(m, _)| m == key))
            }
            "serverFolder" => app.caches.server_folders(&app.session.catalog).contains_key(key),
            "keyword" => {
                if !section_open(app, SidebarSection::Keywords) {
                    return None;
                }
                return match find_keyword(&app.caches.keyword_tree(&app.session.catalog), key) {
                    Some(n) if !n.children.is_empty() => Some(focused),
                    Some(_) => Some(FocusedFolder::SectionLeaf(SidebarSection::Keywords)),
                    None => None,
                };
            }
            _ => false,
        },
        FocusedFolder::Header(section) => section.available() && !app.ui.sidebar.is_hidden(section),
        FocusedFolder::SectionLeaf(section) => section_open(app, section),
        FocusedFolder::Leaf | FocusedFolder::Pending(_) | FocusedFolder::Failure(_) => true,
    };
    valid.then_some(focused)
}

fn collapsed_descendant(target: &FocusedFolder, focused: &FocusedFolder) -> bool {
    match (target, focused) {
        (FocusedFolder::Library(parent), FocusedFolder::Library(child)) => {
            !folders::same_folder(parent, child) && lightcraft_catalog::query::folder_within(child, parent)
        }
        (FocusedFolder::Local { place, path }, FocusedFolder::Local { place: other_place, path: child }) => {
            local::same_folder(place, other_place) && local::is_descendant(child, path)
        }
        (FocusedFolder::Branch { kind: "date", key: parent, .. }, FocusedFolder::Branch { kind: "date", key: child, .. }) => {
            child.strip_prefix(parent).is_some_and(|tail| tail.starts_with('-'))
        }
        _ => false,
    }
}

/// `folder.expandAll` / `folder.collapseAll {path?, kind?, place?}`: expand or collapse the
/// focused sidebar branch (falling back to the active folder when focus is outside the sidebar)
/// and all of its nested subfolders in the Library pane (#3629).
///
/// For Local folders, `place` selects which top-level place occurrence to change when a folder
/// appears under overlapping places (for example, `Pictures` at top level vs. inside `Home`); when
/// omitted, the most specific containing place is used. The chosen `place` is returned in the result.
pub(crate) fn folder_branch_command(
    app: &mut LightcraftApp,
    ctx: &egui::Context,
    open: bool,
    p: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    if !p.is_object() && !p.is_null() {
        return Err("parameters must be a JSON object".into());
    }
    let explicit_place = text_param(p, "place")?;
    let kind = text_param(p, "kind")?;
    let named = text_param(p, "path")?;
    let selected_folder = |target| match target {
        FocusedFolder::Leaf => Err(crate::i18n::tr("The selected folder has no subfolders").to_string()),
        target => Ok(target),
    };
    let target = if let Some(path) = named {
        match kind {
            Some("local") => local_target(app, ctx, path, explicit_place, open, local::Lookup::Named)?,
            Some("libraryFolder") => {
                if explicit_place.is_some() {
                    return Err("`place` is only valid for local folders".into());
                }
                library_target(app, path).ok_or_else(|| format!("`{path}` is not a folder in Folders"))?
            }
            Some(other) => return Err(format!("unknown folder kind `{other}` (expected libraryFolder or local)")),
            None if explicit_place.is_some() => local_target(app, ctx, path, explicit_place, open, local::Lookup::Named)?,
            None => untyped_folder_target(app, ctx, path, open)?,
        }
    } else if explicit_place.is_some() {
        return Err("`place` requires `path`".into());
    } else if kind.is_some() {
        return Err("`kind` requires `path`".into());
    } else if let Some(focused) = focused_folder(ctx)
        // a panel that is not drawn keeps the row that was focused when it last was
        .filter(|_| library_visible(app))
        .and_then(|f| {
            let valid = revalidate_focused(app, ctx, f, open);
            if valid.is_none() {
                clear_focused_folder(ctx);
            }
            valid
        })
    {
        focused
    } else if app.session.source == LibrarySource::LibraryFolder
        && let Some(path) = app.session.library_folder.clone()
    {
        selected_folder(library_target(app, &path).ok_or_else(|| crate::i18n::tr("The selected folder is not listed in Folders").to_string())?)?
    } else if app.session.source == LibrarySource::Folder
        && let Some(path) = app.session.browse.as_ref().map(|b| b.path.clone())
    {
        let (place, path) = local::row_for(app, ctx, &path, None, local::Lookup::Interactive).map_err(|e| match e {
            local::RowLookupError::Pending(e) | local::RowLookupError::Failure(e) => e,
            local::RowLookupError::Refused(_) => crate::i18n::tr("The selected folder is not listed in Local").to_string(),
        })?;
        selected_folder(local::focused_target(ctx, place, path, open, local::Lookup::Interactive))?
    } else {
        return Err(crate::i18n::tr("no folder selected").to_string());
    };

    if !open && focused_folder(ctx).is_some_and(|focused| collapsed_descendant(&target, &focused)) {
        let section = match target {
            FocusedFolder::Library(_) => SidebarSection::Folders,
            FocusedFolder::Local { .. } => SidebarSection::Local,
            _ => SidebarSection::ByDate,
        };
        set_focused_folder(ctx, FocusedFolder::SectionLeaf(section));
    }

    match target {
        FocusedFolder::Library(path) => {
            if !open {
                // Apply the pending selection reveal first, so the explicit collapse wins.
                let tree = app.caches.folder_tree(&app.session.catalog);
                reveal_chosen(app, ctx, &tree);
                // A Show in Folders request inside the collapsed branch would reopen it.
                if app.ui.reveal_folder.as_deref().is_some_and(|p| lightcraft_catalog::query::folder_within(p, &path)) {
                    app.ui.reveal_folder = None;
                }
            }
            rows::set_tree_open_at(ctx, folders::open_id_for(&path), open, true);
            ctx.request_repaint();
            Ok(json!({"kind": "libraryFolder", "path": path, "open": open}))
        }
        FocusedFolder::Local { place, path } => {
            let reachable = local::set_branch_open(app, ctx, &place, &path, open);
            ctx.request_repaint();
            let mut result = json!({"kind": "local", "place": place, "path": path, "open": open});
            if open {
                result["descendantLimit"] = json!(local::MAX_LOCAL_EXPAND_DIRS);
                if named.is_some() && (!reachable || !library_visible(app) || !section_open(app, SidebarSection::Local)) {
                    result["deferred"] = json!(true);
                }
            }
            Ok(result)
        }
        FocusedFolder::Branch { kind, key, open_id } => {
            rows::set_tree_open_at(ctx, open_id, open, true);
            ctx.request_repaint();
            Ok(json!({"kind": kind, "path": key, "open": open}))
        }
        FocusedFolder::Pending(e) | FocusedFolder::Failure(e) => Err(e),
        FocusedFolder::Leaf | FocusedFolder::SectionLeaf(_) | FocusedFolder::Header(_) => Err(match named {
            Some(path) => format!("`{path}` has no subfolders"),
            None => crate::i18n::tr("focused item has no subfolders").to_string(),
        }),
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

/// The phone's Create New sheet: what Albums' + offers (`sections::new_album_menu`) as finger-sized rows.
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
