//! The Settings dialog (⌘,): General, Import, Performance (incl. where AI masks run), Display,
//! Interface, Slideshow, Map, Faces, AI Denoise, Sync, AI Models, AI Defringe, AI Agents. A filter
//! above the sidebar finds a section on whatever tab it is.
//!
//! Changes apply immediately (no OK/Cancel). Where they are stored:
//! - **app settings** ([`crate::state::AppSettings`]: startup view, delete confirmation, GPU,
//!   preview size, filmstrip/grid badges, last library, monitor profile, whether Import Lightroom
//!   Catalog… asks where a catalog goes) and Auto Advance live in
//!   the UI state,
//!   saved by the host in its config folder (`ui.json`);
//! - **library settings** (import defaults, XMP sidecars, thumbnail cache size, slideshow
//!   playback) go through the `library.preferences` / `library.xmpPreferences` /
//!   `slideshow.playback` commands into the library's `prefs.json`,
//!   so they travel with the library;
//! - **agent settings** (AI Agents) in `agent-settings.json` in the config folder, where
//!   `lightcraft-cli mcp` reads them too (`lightcraft_engine::agent_settings`).

use egui::{Align, Color32, Margin, Rect, RichText, Sense, Stroke, pos2, vec2};
use serde_json::{Value, json};

use crate::LightcraftApp;
use crate::icons::Icon;
use crate::panels::mobile;
use crate::state::{GridBadges, HOT_PIXEL_LIMIT_DEFAULT, HOT_PIXEL_LIMITS, PREVIEW_LIMITS, StartupView};
use crate::sync_ui::SignOutHow;
use crate::theme::Tokens;
use crate::widgets::register;

mod agents;
mod appearance;
mod controls;
mod display;
mod general;
pub(crate) use general::{program_field_focused, program_field_targeted};
mod import;
mod libraries;
mod map;
mod performance;
mod slideshow;
mod widgets;

use agents::agents_tab;
#[allow(unused_imports)]
pub(crate) use appearance::*;
pub use display::display_profile;
pub(super) use display::view_options;
use display::{display_tab, interface_tab};
use general::general_tab;
use import::import_tab;
pub(crate) use libraries::{can_switch_library, check_new_library, free_name};
pub use libraries::{
    forget_library, library_name, new_library, open_library, open_library_name, recent_libraries, recent_library_labels, remember_library,
};
use map::map_tab;
use performance::performance_tab;
use slideshow::slideshow_tab;
pub(crate) use widgets::*;

pub mod slide_layout;
pub mod slide_overlays;
pub mod slide_templates;
pub mod slide_titles;

/// (id, label) of the tabs, in order.
pub const TABS: &[(&str, &str)] = &[
    ("general", "General"),
    ("import", "Import"),
    ("performance", "Performance"),
    ("display", "Display"),
    ("interface", "Interface"),
    ("slideshow", "Slideshow"),
    ("map", "Map"),
    ("faces", "Faces"),
    ("denoise", "AI Denoise"),
    ("sync", "Sync"),
    ("models", "AI Models"),
    ("aidefringe", "AI Defringe"),
    ("agents", "AI Agents"),
];

/// Preview cache sizes offered (MB; 0 = automatic: room for every photo of the library).
const CACHE_SIZES: [u32; 8] = [512, 1024, 2048, 4096, 8192, 51_200, 204_800, 0];

const LABEL_W: f32 = 150.0;

/// The page of `tab`, without its title (the sidebar in [`window`] switches `tab`).
pub fn body(app: &mut LightcraftApp, ui: &mut egui::Ui, tab: &str) {
    let t = Tokens::get(ui.ctx());
    tab_page(app, ui, &t, tab, true);
}

/// The Settings window: on the desktop the sidebar ([`sidebar`], which switches `tab`) beside the
/// open section, which scrolls on its own within [`desktop_height`]`(max_height)`; on the phone the
/// list of sections and their pages.
pub fn window(app: &mut LightcraftApp, ui: &mut egui::Ui, tab: &mut String, max_height: f32) {
    if crate::is_compact(ui.ctx()) {
        phone_body(app, ui, tab);
        return;
    }
    let t = Tokens::get(ui.ctx());
    // The page drawn is the one that was open when the frame began: a section clicked now opens on
    // the next frame, so a text box on the page being left is drawn once more and saves what was
    // typed in it (the click took the focus from it).
    let shown = tab.clone();
    // The filter, at the top of the sidebar, finds a section on whatever tab it is. What is typed
    // is kept from one frame of the window to the next only: Settings opened again starts with it
    // empty.
    let filter_id = egui::Id::unique("settings-filter");
    let pass = ui.ctx().cumulative_pass_nr();
    let kept: Option<Filter> = ui.data(|d| d.get_temp(filter_id));
    let mut filter = kept.filter(|k| k.pass == pass || k.pass.checked_add(1) == Some(pass)).unwrap_or_default();
    filter.pass = pass;
    let had_text = !filter.text.is_empty();
    let to_first = controls::live(ui) && ui.is_enabled() && crate::text_field::focused(ui.ctx(), "field:settingsFilter") && {
        use craft::ui::runtime::keys::{self, Intent, MoveMods, NavMove};
        let id = Some(crate::text_field::id("field:settingsFilter"));
        let mut intents = keys::intents_of(ui.ctx(), id, false);
        let down = intents.take_exact(&Intent::Move(NavMove::Down, MoveMods::PLAIN));
        if down {
            keys::settle(ui.ctx(), id, &intents);
        }
        down || ui.input(|i| i.key_pressed(egui::Key::ArrowDown))
    };
    let escape_pressed = ui.input(|i| i.key_pressed(egui::Key::Escape))
        || (controls::live(ui)
            && ui.is_enabled()
            && had_text
            && !crate::dialogs::popup_open(ui.ctx())
            && craft::ui::runtime::keys::with_window_intents(ui.ctx(), false, |intents| intents.take(craft::ui::runtime::keys::Intent::Cancel)));
    let width = (ui.ctx().content_rect().width() - 80.0).clamp(560.0, 860.0);
    let (outer, _) = ui.allocate_exact_size(vec2(width, desktop_height(max_height)), Sense::hover());
    // (the framework measures a dialog's body by running it once more, disabled: the size is known, and the egui rows
    // below would give up the keyboard focus there)
    if !controls::live(ui) {
        return;
    }
    let side = Rect::from_min_size(outer.min, vec2(SIDEBAR_W, outer.height()));
    let typed = ui
        .scope_builder(egui::UiBuilder::new().max_rect(side), |ui| {
            let typed = crate::text_field::TextField::singleline("field:settingsFilter", &mut filter.text)
                .hint(crate::i18n::tr("Filter settings"))
                .width(ui.available_width())
                .show(ui);
            ui.add_space(6.0);
            egui::ScrollArea::vertical().id_salt("settings-sidebar").auto_shrink([false, false]).show(ui, |ui| sidebar(app, ui, &t, tab));
            typed
        })
        .inner;
    // (a section opened from the sidebar is its page asked for: the filter gives way)
    if *tab != shown {
        filter.text.clear();
    }
    // Esc with something typed empties the filter and is used up by that, wherever the focus is
    // (in the box, or on a section that was found); the focus goes back to the box. Not while the
    // dialog is disabled behind a prompt or the library window: that owns the keys (`dialogs::show`).
    let owns_keys = ui.is_enabled();
    let escape = owns_keys && had_text && !crate::widgets::escape_taken(ui.ctx()) && escape_pressed;
    if owns_keys && (typed.cancelled() || escape) {
        filter.text.clear();
        if had_text {
            crate::widgets::take_escape(ui.ctx());
            crate::text_field::focus(ui.ctx(), "field:settingsFilter");
        }
    }
    // (an emptied filter forgets what it read: the pages are read afresh the next time it is
    // used, so what is found is what they show then)
    if filter.text.trim().is_empty() {
        filter.sections = None;
    }
    // ↓ in the box goes to the first section found; Return opens it
    let open_first = typed.ending == Some(crate::text_field::Ending::Return);
    // With something typed, the page gives way to the sections found, of whatever tab.
    let words = filter.text.trim().to_lowercase();
    let now = ui.input(|i| i.time);
    let found = (!words.is_empty()).then(|| filter.found(app, &words, now));
    let mut goto = None;
    let line_x = (side.right() + 12.0).round() + 0.5;
    ui.painter().vline(line_x, outer.y_range(), Stroke::new(1.0, t.divider));
    let page = Rect::from_min_max(pos2(line_x + 1.0, outer.top()), outer.max);
    ui.scope_builder(egui::UiBuilder::new().max_rect(page), |ui| {
        let pinned = found.is_none() && pin_slide_preview(app, ui, &t, shown.as_str(), page.height());
        let salt = if found.is_some() { "found".to_string() } else { shown.clone() };
        // (each section starts at its top)
        let scrolled = egui::ScrollArea::vertical().id_salt(("settings-page", salt)).auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::NONE.inner_margin(Margin { left: 20 + CARD_PAD as i8, right: 10 + CARD_PAD as i8, top: 0, bottom: 12 }).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if let Some(found) = &found {
                    goto = results(ui, found, &words, open_first, to_first);
                    return;
                }
                // (a section chosen that starts its tab, with no heading of its own: the page goes to its top)
                if ui
                    .data(|d| d.get_temp::<(&'static str, String)>(egui::Id::unique(GOTO)))
                    .is_some_and(|(to, section)| to == shown.as_str() && section.is_empty())
                {
                    ui.scroll_to_cursor(Some(Align::TOP));
                }
                if !pinned {
                    page_header(ui, &t, shown.as_str());
                }
                let column = Column { left: ui.max_rect().left(), right: ui.max_rect().right(), top: ui.cursor().top() };
                ui.data_mut(|d| {
                    d.remove::<Card>(card_id());
                    d.insert_temp(column_id(), column);
                });
                ui.spacing_mut().item_spacing.y = 4.0;
                tab_page(app, ui, &t, shown.as_str(), !pinned);
                card_end(ui, &t);
                ui.data_mut(|d| d.remove::<Column>(column_id()));
                // (what the page took: wider than the room for it would mean a control is cut off)
                register(ui, "settings:page", ui.min_rect());
            });
            crate::panels::scroll_focus::reveal_focus(ui, egui::Id::unique("settings-page-focus"));
        });
        register(ui, "settings:pageRoom", scrolled.inner_rect);
    });
    // A section chosen from what was found: its tab opens (on the next frame, as a clicked tab
    // does), the filter is emptied, and the section's heading is scrolled to when it is drawn.
    let goto_id = egui::Id::unique(GOTO);
    if let Some((to, section)) = goto {
        *tab = to.to_string();
        filter.text.clear();
        ui.data_mut(|d| d.insert_temp(goto_id, (to, section)));
        ui.ctx().request_repaint();
    } else if ui.data(|d| d.get_temp::<(&'static str, String)>(goto_id)).is_some_and(|(to, _)| to == shown.as_str()) {
        // (the page it was for has been drawn: its heading has had its chance)
        ui.data_mut(|d| d.remove::<(&'static str, String)>(goto_id));
    }
    ui.data_mut(|d| d.insert_temp(filter_id, filter));
}

/// The settings of `tab` as its page draws them, without its title (`slide_preview`: Slideshow
/// draws its slide preview in the page; off where it is pinned above it).
fn tab_page(app: &mut LightcraftApp, ui: &mut egui::Ui, t: &Tokens, tab: &str, slide_preview: bool) {
    match tab {
        "import" => import_tab(app, ui, t),
        "performance" => performance_tab(app, ui, t),
        "display" => display_tab(app, ui, t),
        "interface" => interface_tab(app, ui, t),
        "slideshow" => slideshow_tab(app, ui, t, slide_preview),
        "map" => {
            display::map_online_rows(app, ui, t);
            map_tab(app, ui, t);
        }
        "faces" => crate::panels::faces::settings_tab(app, ui, t),
        "denoise" => crate::panels::denoise::settings_tab(app, ui, t),
        "aidefringe" => crate::panels::aidefringe::settings_tab(app, ui, t),
        "sync" => sync_tab(app, ui, t),
        "models" => crate::panels::ai_models::tab(app, ui, t),
        "agents" => agents_tab(app, ui, t),
        _ => general_tab(app, ui, t),
    }
}

/// The least room in which the page below the pinned preview still scrolls.
pub(crate) const PAGE_MIN_HEIGHT: f32 = 120.0;

/// On Slideshow, the section's title and the slide preview stay above the page, not in it:
/// hovering a template in the Template Browser previews it there, so it has to stay in view however
/// far down the templates are scrolled to. It takes [`PINNED_PREVIEW_SHARE`] of the `height` of the
/// room (at least the least tall slide); where that leaves less than [`PAGE_MIN_HEIGHT`] for the
/// page, it scrolls with the page instead. Whether it was pinned.
pub(crate) fn pin_slide_preview(app: &mut LightcraftApp, ui: &mut egui::Ui, t: &Tokens, tab: &str, height: f32) -> bool {
    if tab != "slideshow" {
        return false;
    }
    let slide_h = (height * PINNED_PREVIEW_SHARE - PINNED_CHROME).max(crate::panels::slide_layout::PREVIEW_MIN_H);
    if height - (slide_h + PINNED_CHROME) < PAGE_MIN_HEIGHT {
        return false;
    }
    egui::Frame::NONE.inner_margin(Margin { left: 20 + CARD_PAD as i8, right: 10 + CARD_PAD as i8, top: 0, bottom: 0 }).show(ui, |ui| {
        ui.set_width(ui.available_width());
        page_header(ui, t, tab);
        crate::panels::slide_layout::preview(app, ui, t, slide_h);
    });
    ui.add_space(2.0);
    ui.separator();
    true
}

/// The desktop sidebar: a row per section, its icon on a coloured tile (as on the phone's list), the
/// open one highlighted, a line between the groups ([`SIDEBAR`]). A click opens the section
/// (`button:settingsTab-{id}`); Sync says whether it is on.
pub(crate) fn sidebar(app: &LightcraftApp, ui: &mut egui::Ui, t: &Tokens, tab: &mut String) {
    let open = if TABS.iter().any(|(id, _)| id == tab) { tab.clone() } else { "general".to_string() };
    ui.spacing_mut().item_spacing.y = 2.0;
    for (g, group) in SIDEBAR.iter().enumerate() {
        if g > 0 {
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 13.0), Sense::hover());
            ui.painter().hline((r.left() + 8.0)..=(r.right() - 8.0), r.center().y, Stroke::new(1.0, t.divider));
        }
        for &id in group.iter().filter(|id| !(IOS && **id == "display")) {
            let Some(i) = TABS.iter().position(|(tid, _)| *tid == id) else { continue };
            let (Some((_, label)), Some((icon, tile))) = (TABS.get(i), TAB_TILES.get(i)) else { continue };
            let label = crate::i18n::tr(label);
            let on = open == id;
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
            register(ui, format!("button:settingsTab-{id}"), r);
            resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, on, label));
            let radius = f32::from(t.control_radius) + 2.0;
            if on {
                ui.painter().rect_filled(r, radius, t.tool_active);
            } else if resp.hovered() {
                ui.painter().rect_filled(r, radius, t.hover.gamma_multiply(0.6));
            }
            let tile_r = Rect::from_min_size(pos2(r.left() + 8.0, r.center().y - 10.0), vec2(20.0, 20.0));
            ui.painter().rect_filled(tile_r, 5.0, *tile);
            crate::icons::paint(ui.painter(), tile_r.shrink(3.5), *icon, Color32::WHITE);
            let value = if id == "sync" { sync_value(app) } else { "" };
            let value = line(ui, value, 11.5, t.text_dim, 70.0);
            let text_x = tile_r.right() + 10.0;
            let max_w = r.right() - 8.0 - value.size().x - 6.0 - text_x;
            let font = if on { t.semibold(13.0) } else { t.font(13.0) };
            let name = egui::WidgetText::from(RichText::new(label).font(font)).into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                max_w.max(20.0),
                egui::TextStyle::Body,
            );
            ui.painter().galley(pos2(text_x, r.center().y - name.size().y / 2.0), name, if on { t.text } else { t.text_label });
            ui.painter().galley(pos2(r.right() - 8.0 - value.size().x, r.center().y - value.size().y / 2.0), value, t.text_dim);
            if resp.clicked() {
                *tab = id.to_string();
                ui.ctx().request_repaint();
            }
        }
    }
}

/// Whether this library syncs (the Sync section's value in the sidebar and on the phone's list).
pub(crate) fn sync_value(app: &LightcraftApp) -> &'static str {
    if app.session.sync_conflict().is_some() {
        crate::i18n::tr("Choose…")
    } else if app.session.sync_state().is_some_and(|s| s.signed_in()) || app.session.icloud_folder().is_some() {
        crate::i18n::tr("On")
    } else {
        crate::i18n::tr("Off")
    }
}

/// A desktop section's title, and a line saying what it is for.
pub(crate) fn page_header(ui: &mut egui::Ui, t: &Tokens, tab: &str) {
    let title = TABS.iter().find(|(id, _)| *id == tab).map_or("General", |(_, label)| *label);
    ui.add_space(2.0);
    ui.label(RichText::new(crate::i18n::tr(title)).font(t.semibold(20.0)).color(t.text));
    ui.label(RichText::new(crate::i18n::tr(blurb(tab))).size(12.5).color(t.text_dim));
    ui.add_space(10.0);
}

/// What a section is for, under its title on the desktop.
pub(crate) fn blurb(tab: &str) -> &'static str {
    match tab {
        "import" => "How new photos start out: their develop settings, metadata and sidecars, and a folder to watch.",
        "performance" => "Rendering, previews and the caches that keep browsing quick.",
        "display" => "Show colours accurately on your monitor.",
        "interface" => "How LightCraft looks, and what the grid, filmstrip and photo view show.",
        "slideshow" => "Playback, layout, overlays and titles for slideshows, and their export.",
        "faces" => "Find the people in your photos and suggest who they are. It all happens on this computer.",
        "denoise" => "Clean the noise out of raw photos with an AI model that runs on this computer.",
        "aidefringe" => "Take colour fringes off edges with an AI model that runs on this computer.",
        "models" => "Download, turn on and remove the optional AI models.",
        "map" => "Where the map's pictures come from, and what it shows.",
        "agents" => "What AI agents connected to LightCraft may do.",
        "sync" => "Keep this library in step with your other devices through your own LightCraft server.",
        _ => "Language, your library, how LightCraft starts, and the editors it hands photos to.",
    }
}

/// The phone's Settings: the list of sections, or the one `tab` names, sliding in from the side
/// it comes from (a section from the right, the list back from the left).
pub(crate) fn phone_body(app: &mut LightcraftApp, ui: &mut egui::Ui, tab: &mut String) {
    let t = Tokens::get(ui.ctx());
    let k = mobile::enter(ui.ctx(), egui::Id::unique("settings-page-in"), tab.as_str(), 0.25);
    if k < 1.0 {
        // (a page starts at its top)
        ui.scroll_to_cursor(Some(Align::TOP));
    }
    let dx = (1.0 - k) * 48.0 * if tab.is_empty() { -1.0 } else { 1.0 };
    let r = ui.available_rect_before_wrap().translate(vec2(dx, 0.0));
    ui.scope_builder(egui::UiBuilder::new().max_rect(r), |ui| {
        ui.multiply_opacity(k);
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.data_mut(|d| d.remove::<Card>(card_id()));
        if TABS.iter().any(|(id, _)| *id == tab.as_str()) {
            tab_page(app, ui, &t, tab.as_str(), true);
        } else {
            list(app, ui, &t, tab);
        }
        card_end(ui, &t);
        ui.add_space(12.0);
    });
}

/// The list, as iOS's Settings app opens: the library (tap: its sync) on a card of its own, then a
/// row per section, its icon on a coloured tile.
pub(crate) fn list(app: &LightcraftApp, ui: &mut egui::Ui, t: &Tokens, tab: &mut String) {
    let n = app.session.catalog.len();
    let synced = app.session.sync_state().filter(|s| s.signed_in()).map(|s| s.config.server.clone());
    let (name, sub) = match (&app.session.library, &synced) {
        (Some(l), Some(server)) => (
            l.dir.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default(),
            crate::i18n::tr_format!("{n} photos · synced with {server}", n = n, server = server),
        ),
        (Some(l), None) => (
            l.dir.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default(),
            crate::i18n::tr_format!("{n} photos on this device", n = n),
        ),
        (None, _) => (crate::i18n::tr("Demo Library").to_string(), crate::i18n::tr_format!("{n} photos, not saved", n = n)),
    };
    ui.add_space(6.0);
    if nav_row(ui, t, "settingsLibrary", Icon::Photos, t.accent, &name, Some(sub.as_str()), "") {
        *tab = "sync".into();
    }
    card_end(ui, t);
    ui.add_space(28.0);
    for ((id, label), (icon, tile)) in TABS.iter().zip(TAB_TILES).filter(|((id, _), _)| !(IOS && *id == "display")) {
        let value = match *id {
            "sync" => sync_value(app),
            "general" => app.ui.language.name(),
            _ => "",
        };
        if nav_row(ui, t, &format!("settingsTab-{id}"), icon, tile, crate::i18n::tr(label), None, value) {
            *tab = id.to_string();
        }
    }
}

/// The rows sit on a rounded card: the first row after a heading or (on the phone) a note starts
/// one, whose background [`card_end`] draws behind them once the run is over.
#[derive(Clone, Copy)]
pub(crate) struct Card {
    shape: egui::layers::ShapeIdx,
    top: f32,
    /// Where the last row started (a row asked twice, by a row and the switch on it, is one).
    last: f32,
}

pub(crate) fn card_id() -> egui::Id {
    egui::Id::unique("lc-settings-card")
}

/// Where the open desktop section's rows go, left and right (cards reach [`CARD_PAD`] past them),
/// and where its settings start (under its title). Set only while a desktop section is drawn: the
/// helpers below lay rows out on cards then, as they always did otherwise.
#[derive(Clone, Copy)]
pub(crate) struct Column {
    left: f32,
    right: f32,
    top: f32,
}

pub(crate) fn column_id() -> egui::Id {
    egui::Id::unique("lc-settings-column")
}

pub(crate) fn column(ui: &egui::Ui) -> Option<Column> {
    if crate::is_compact(ui.ctx()) {
        return None;
    }
    ui.data(|d| d.get_temp::<Column>(column_id()))
}

/// Before a row: start a card, or draw the line between this row and the one above (on the phone a
/// hairline from `inset`, where the row's text starts, to the card's edge, as iOS does; on the
/// desktop a gap in the dialog's colour across the card).
pub(crate) fn card_row(ui: &mut egui::Ui, t: &Tokens, inset: f32) {
    let desktop = column(ui);
    // (a desktop row outside a Settings section: no card)
    if desktop.is_none() && !crate::is_compact(ui.ctx()) {
        return;
    }
    let y = ui.cursor().top();
    match ui.data(|d| d.get_temp::<Card>(card_id())) {
        Some(card) if (y - card.last).abs() < 0.5 => {}
        Some(card) => {
            match desktop {
                Some(col) => {
                    ui.painter().hline(col.left..=(col.right + CARD_PAD), y - 2.0, Stroke::new(1.0, t.chrome));
                }
                None => {
                    let r = ui.max_rect();
                    ui.painter().hline((r.left() + inset)..=r.right(), y, Stroke::new(0.5, t.divider));
                }
            }
            ui.data_mut(|d| d.insert_temp(card_id(), Card { last: y, ..card }));
        }
        None => {
            let shape = ui.painter().add(egui::Shape::Noop);
            ui.data_mut(|d| d.insert_temp(card_id(), Card { shape, top: y, last: y }));
        }
    }
}

/// Close the card the rows above are on (if any): its rounded background goes behind them.
pub(crate) fn card_end(ui: &mut egui::Ui, t: &Tokens) {
    let Some(card) = ui.data(|d| d.get_temp::<Card>(card_id())) else { return };
    ui.data_mut(|d| d.remove::<Card>(card_id()));
    if let Some(col) = column(ui) {
        let r = Rect::from_min_max(pos2(col.left - CARD_PAD, card.top - 4.0), pos2(col.right + CARD_PAD, ui.cursor().top()));
        ui.painter().set(card.shape, egui::epaint::RectShape::filled(r, f32::from(t.control_radius) + 4.0, t.inset));
        return;
    }
    let r = Rect::from_min_max(pos2(ui.max_rect().left(), card.top), pos2(ui.max_rect().right(), ui.cursor().top()));
    // (iOS's grouped cards, as round as iOS 26 draws them: the sheet colour in the dark
    // appearance, white on the light page)
    ui.painter().set(card.shape, egui::epaint::RectShape::filled(r, 20.0, t.cell_selected));
}

/// A whole phone row that reacts to a tap (`button:{id}` unless `id` is empty), lit while pressed.
pub(crate) fn tap_row(ui: &mut egui::Ui, t: &Tokens, id: &str, label: &str, h: f32, inset: f32, enabled: bool) -> (Rect, egui::Response) {
    card_row(ui, t, inset);
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), if enabled { Sense::click() } else { Sense::hover() });
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    if !id.is_empty() {
        register(ui, format!("button:{id}"), r);
    }
    if enabled && resp.is_pointer_button_down_on() {
        ui.painter().rect_filled(r, 0.0, t.hover);
    }
    (r, resp)
}

/// `text` as one line of at most `max_w` points (cut with "…").
pub(crate) fn line(ui: &egui::Ui, text: &str, size: f32, color: Color32, max_w: f32) -> std::sync::Arc<egui::Galley> {
    egui::WidgetText::from(RichText::new(text).size(size).color(color)).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_w.max(20.0),
        egui::TextStyle::Body,
    )
}

/// A row of the phone's list that opens a page: `icon` white on a `tile`, the label (and a smaller
/// line under it, on a taller row), a value and a chevron. True when tapped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn nav_row(ui: &mut egui::Ui, t: &Tokens, id: &str, icon: Icon, tile: Color32, label: &str, sub: Option<&str>, value: &str) -> bool {
    let (side, h) = if sub.is_some() { (46.0, 72.0) } else { (29.0, ROW) };
    let text_x = 16.0 + side + 14.0;
    let (r, resp) = tap_row(ui, t, id, label, h, text_x, true);
    let p = ui.painter();
    let tile_r = Rect::from_min_size(pos2(r.left() + 16.0, r.center().y - side / 2.0), vec2(side, side));
    p.rect_filled(tile_r, side * 0.24, tile);
    crate::icons::paint(p, tile_r.shrink(side * 0.19), icon, Color32::WHITE);
    let chevron = Rect::from_center_size(pos2(r.right() - 22.0, r.center().y), vec2(14.0, 14.0));
    crate::icons::paint(p, chevron, Icon::ChevronRight, t.text_disabled);
    let value = line(ui, value, 17.0, t.text_dim, r.width() * 0.4);
    let value_x = chevron.left() - 6.0 - value.size().x;
    let label = line(ui, label, 17.0, t.text, value_x - 8.0 - (r.left() + text_x));
    let p = ui.painter();
    match sub {
        Some(sub) => {
            let sub = line(ui, sub, 13.0, t.text_dim, chevron.left() - 8.0 - (r.left() + text_x));
            let top = r.center().y - (label.size().y + 2.0 + sub.size().y) / 2.0;
            p.galley(pos2(r.left() + text_x, top + label.size().y + 2.0), sub, t.text_dim);
            p.galley(pos2(r.left() + text_x, top), label, t.text);
        }
        None => p.galley(pos2(r.left() + text_x, r.center().y - label.size().y / 2.0), label, t.text),
    }
    p.galley(pos2(value_x, r.center().y - value.size().y / 2.0), value, t.text_dim);
    resp.clicked()
}

/// A phone row showing a choice: `label`, then `value` and ⌃⌄ on the right (`button:{id}`). A tap
/// opens `items` (`option` / `group` rows) as a pull-down menu under the value, scrolling if long.
pub(crate) fn menu_row(ui: &mut egui::Ui, t: &Tokens, id: &str, label: &str, value: &str, items: impl FnOnce(&mut egui::Ui)) {
    let (r, resp) = tap_row(ui, t, id, label, ROW, 16.0, true);
    let c = pos2(r.right() - 22.0, r.center().y);
    for s in [-1.0, 1.0] {
        ui.painter()
            .add(egui::Shape::line(vec![c + vec2(-3.5, s * 1.8), c + vec2(0.0, s * 5.3), c + vec2(3.5, s * 1.8)], Stroke::new(1.6, t.text_dim)));
    }
    // the label keeps its words; the value gives way (as iOS cuts it)
    let label = line(ui, crate::i18n::tr(label), 17.0, t.text, r.width() * 0.62);
    let value = line(ui, value, 17.0, t.text_dim, c.x - 10.0 - (r.left() + 16.0 + label.size().x + 12.0));
    let value_x = c.x - 10.0 - value.size().x;
    ui.painter().galley(pos2(r.left() + 16.0, r.center().y - label.size().y / 2.0), label, t.text);
    ui.painter().galley(pos2(value_x, r.center().y - value.size().y / 2.0), value, t.text_dim);
    let ctx = ui.ctx().clone();
    if resp.clicked() {
        mobile::open_menu(&ctx, id, Rect::from_min_max(pos2(value_x, r.top()), pos2(r.right() - 8.0, r.bottom())));
    }
    let max_h = ctx.content_rect().height() * 0.6;
    mobile::actions(&ctx, id, None, |ui| {
        egui::ScrollArea::vertical().id_salt(id).max_height(max_h).show(ui, items);
    });
}

/// One choice of a [`select`] (`button:{id}-{i}`); true when chosen.
pub(crate) fn option(ui: &mut egui::Ui, id: &str, i: usize, selected: bool, label: &str) -> bool {
    if crate::is_compact(ui.ctx()) {
        return mobile::row_checked(ui, &format!("{id}-{i}"), None, label, true, Some(selected));
    }
    crate::widgets::menu_row(ui, ("settings-option", id, i), Some(&format!("button:{id}-{i}")), label, None, selected, true)
}

/// A choice from a list (`option`s, `group`s): a closed box beside the label on the desktop
/// (`combo:{id}`) that opens a menu, a pull-down menu on the phone.
pub(crate) fn select(ui: &mut egui::Ui, t: &Tokens, id: &str, label: &str, value: String, items: impl FnMut(&mut egui::Ui)) {
    if crate::is_compact(ui.ctx()) {
        menu_row(ui, t, id, label, &value, items);
        return;
    }
    row(ui, t, label, |ui| {
        crate::widgets::dropdown_menu(ui, &format!("combo:{id}"), crate::i18n::tr(label), &value, Some(220.0), items);
    });
}

/// A labelled choice among a few `options`: mutually exclusive buttons on the desktop
/// (`button:{id}-{i}`; a closed list `combo:{id}` when there are more than [`PICK_BUTTONS`]), a
/// pull-down menu on the phone. True when it changed.
pub(crate) fn pick<V: PartialEq + Copy>(ui: &mut egui::Ui, t: &Tokens, id: &str, label: &str, options: &[(V, &str)], value: &mut V) -> bool {
    if !crate::is_compact(ui.ctx()) && options.len() <= PICK_BUTTONS {
        return row(ui, t, label, |ui| choices(ui, id, options, value));
    }
    let current = options.iter().find(|(v, _)| *v == *value).map(|(_, l)| crate::i18n::tr(l)).unwrap_or_default();
    let mut chosen = None;
    let items = |ui: &mut egui::Ui| {
        for (i, (v, l)) in options.iter().enumerate() {
            if option(ui, id, i, *v == *value, crate::i18n::tr(l)) {
                chosen = Some(*v);
            }
        }
    };
    if crate::is_compact(ui.ctx()) {
        menu_row(ui, t, id, label, current, items);
    } else {
        select(ui, t, id, label, current.to_string(), items);
    }
    match chosen {
        Some(v) if v != *value => {
            *value = v;
            true
        }
        _ => false,
    }
}

/// A label and its value: beside each other on the desktop, the value on the right on the phone.
/// Nothing is ever cut off: a value that doesn't fit in the rest of the row wraps (on the phone it
/// moves to lines of its own under the label, as iOS's long values do).
pub(crate) fn info(ui: &mut egui::Ui, t: &Tokens, label: &str, value: &str, color: Color32) -> Rect {
    if !crate::is_compact(ui.ctx()) {
        return row(ui, t, label, |ui| ui.add(egui::Label::new(RichText::new(value).color(color)).wrap()).rect);
    }
    let value_color = if color == t.text { t.text_dim } else { color };
    let label_text = crate::i18n::tr(label);
    let width = ui.available_width();
    let label_galley = ui.painter().layout_no_wrap(label_text.to_string(), t.font(17.0), t.text);
    let one_line = ui.painter().layout_no_wrap(value.to_string(), t.font(17.0), value_color);
    // beside the label when it all fits on one line (with room for the margins and a gap)
    if label_galley.size().x + 12.0 + one_line.size().x + 32.0 <= width {
        let (r, _) = tap_row(ui, t, "", label_text, ROW, 16.0, false);
        ui.painter().galley(pos2(r.left() + 16.0, r.center().y - label_galley.size().y / 2.0), label_galley, t.text);
        let vr = Rect::from_min_size(pos2(r.right() - 16.0 - one_line.size().x, r.center().y - one_line.size().y / 2.0), one_line.size());
        ui.painter().galley(vr.min, one_line, value_color);
        return vr;
    }
    // otherwise the label, then the value wrapped over the whole width under it
    const PAD: f32 = 10.0;
    let wrapped = ui.painter().layout(value.to_string(), t.font(15.0), value_color, (width - 32.0).max(40.0));
    let h = (PAD + label_galley.size().y + 4.0 + wrapped.size().y + PAD).max(ROW);
    let (r, _) = tap_row(ui, t, "", label_text, h, 16.0, false);
    ui.painter().galley(pos2(r.left() + 16.0, r.top() + PAD), label_galley.clone(), t.text);
    let vr = Rect::from_min_size(pos2(r.left() + 16.0, r.top() + PAD + label_galley.size().y + 4.0), wrapped.size());
    ui.painter().galley(vr.min, wrapped, value_color);
    vr
}

/// A button (`button:{id}`): beside the others on the desktop, a row of its own on the phone (blue,
/// or red when it `destroys` something). True when tapped.
pub(crate) fn action(ui: &mut egui::Ui, t: &Tokens, id: &str, label: &str, enabled: bool, destroys: bool) -> bool {
    if !crate::is_compact(ui.ctx()) {
        return controls::button(ui, id, label, enabled);
    }
    let label = crate::i18n::tr(label);
    let (r, resp) = tap_row(ui, t, id, label, ROW, 16.0, enabled);
    let color = match (enabled, destroys) {
        (false, _) => t.text_disabled,
        (true, true) => t.reject,
        (true, false) => t.accent,
    };
    let g = line(ui, label, 17.0, color, r.width() - 32.0);
    ui.painter().galley(pos2(r.left() + 16.0, r.center().y - g.size().y / 2.0), g, color);
    resp.clicked()
}

/// A one-line text field (`field:{id}`): beside its label on the desktop; on the phone the label
/// on the left and the text right-aligned and frameless in the rest of the row, as iOS forms have it.
/// It is the project's [`crate::text_field::TextField`]: Esc gives the text back and stays in
/// Settings, and a right-click offers Cut / Copy / Paste / Select All.
#[allow(clippy::too_many_arguments)]
pub(crate) fn text_row(
    ui: &mut egui::Ui,
    t: &Tokens,
    id: &str,
    label: &str,
    value: &mut String,
    hint_text: &str,
    password: bool,
    width: f32,
) -> crate::text_field::TextFieldResponse {
    let widget = format!("field:{id}");
    row(ui, t, label, |ui| {
        let field = crate::text_field::TextField::singleline(&widget, value).hint(crate::i18n::tr(hint_text)).password(password);
        let field = row_field(ui, field, width);
        widgets::field(ui, field)
    })
}

/// `field` as a row's own: `width` wide on the desktop; on the phone frameless and right-aligned over
/// the rest of the row.
pub(crate) fn row_field<'a>(ui: &egui::Ui, field: crate::text_field::TextField<'a>, width: f32) -> crate::text_field::TextField<'a> {
    if crate::is_compact(ui.ctx()) {
        field.frame(false).font(egui::FontId::proportional(17.0)).horizontal_align(egui::Align::Max).width(ui.available_width())
    } else {
        field.width(width.min(ui.available_width()))
    }
}

/// The share of the page's room the pinned slide preview of the Slideshow section takes.
pub(crate) const PINNED_PREVIEW_SHARE: f32 = 0.4;

/// What the section's title and blurb, the preview's heading, the hint under the slide, its Photo /
/// Intro / Ending choice and the rule under it take around the slide.
pub(crate) const PINNED_CHROME: f32 = 146.0;

/// Where the section to scroll to is kept between the click on a result and its page being drawn.
const GOTO: &str = "settings-goto";

/// A section of Settings as the filter knows it: the tab it is on, its heading's English name
/// (empty for what a tab draws above its first heading) and every piece of text it draws.
#[derive(Clone)]
struct Section {
    tab: &'static str,
    name: String,
    texts: Vec<String>,
}

/// The filter's state between frames: what is typed, and the sections of every tab with their
/// text, read once for the language, library and display profile they were read in. (What is
/// typed is kept only from one pass to the next: a pass in which Settings is not drawn loses it.)
#[derive(Clone, Default)]
struct Filter {
    pass: u64,
    text: String,
    sections: Option<(String, std::sync::Arc<Vec<Section>>)>,
}

impl Filter {
    /// The sections that have every word of `words` (lower case), in the order of the tabs.
    fn found(&mut self, app: &mut LightcraftApp, words: &str, now: f64) -> Vec<Section> {
        let of = format!(
            "{}|{}|{:?}",
            app.ui.language.code(),
            app.session.library.as_ref().map(|l| l.dir.display().to_string()).unwrap_or_default(),
            // (the Display page says which profile is in use)
            app.renderer.display_id()
        );
        let sections = match &self.sections {
            Some((read_for, sections)) if *read_for == of => sections.clone(),
            _ => {
                let sections = std::sync::Arc::new(sections(app, now));
                self.sections = Some((of, sections.clone()));
                sections
            }
        };
        sections.iter().filter(|section| section.has(words)).cloned().collect()
    }
}

impl Section {
    /// The name of the section's tab, in the language shown.
    fn tab_name(&self) -> &'static str {
        TABS.iter().find(|(id, _)| *id == self.tab).map_or("", |(_, label)| crate::i18n::tr(label))
    }

    /// Whether the section, with the name of its tab, has every word of `words` (lower case).
    fn has(&self, words: &str) -> bool {
        let all = format!("{} {}", self.tab_name(), self.texts.join(" ")).to_lowercase();
        words.split_whitespace().all(|word| all.contains(word))
    }

    /// What the section is called in the list of what was found: its tab, then its heading.
    fn title(&self) -> String {
        let tab = self.tab_name();
        if self.name.is_empty() { tab.to_string() } else { format!("{tab} › {}", crate::i18n::tr(&self.name)) }
    }
}

/// The key [`sections`] sets in the context it reads the pages in.
const READING_FOR_FILTER: &str = "settingsReadingForFilter";

/// Whether `ctx` is the context the filter reads the pages in ([`sections`]): a page draws as usual but starts no work
/// (a render, say) for text nobody sees.
pub(crate) fn reading_for_filter(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(egui::Id::unique(READING_FOR_FILTER))).unwrap_or(false)
}

/// Every section of every tab with the text it draws, read by drawing each tab's page once in a
/// context of its own: nothing of it reaches the screen, the list of widgets or the window's own
/// memory, and whatever a tab draws is found without a list kept by hand. Drawing a page asks
/// what opening its tab asks (the smart previews folder, the installed models): the answers the
/// app keeps (the installed denoise models) are filled as opening the tab fills them, and those a
/// page keeps in its own context (the smart previews folder, the face models) are asked again.
/// The pages know they are only being read ([`reading_for_filter`]): the slide preview of
/// Slideshow is not asked to render, as nothing of it is shown. No setting is
/// changed by it, as nothing is clicked. What a page does not draw is not found: the choices of
/// a closed list, tooltips, and rows scrolled out of a list inside a page.
/// How wide the filter reads a page (about a desktop section's width).
const FILTER_PAGE_W: f32 = 560.0;

fn sections(app: &mut LightcraftApp, now: f64) -> Vec<Section> {
    fn texts(shape: &egui::Shape, out: &mut Vec<(f32, String)>) {
        match shape {
            egui::Shape::Text(text) => out.push((text.pos.y, text.galley.job.text.clone())),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| texts(shape, out)),
            _ => {}
        }
    }
    let scratch = egui::Context::default();
    if let Err(error) = app.try_install_framework(&scratch) {
        log::warn!("Settings filter: {error}");
        return Vec::new();
    }
    scratch.data_mut(|d| d.insert_temp(egui::Id::unique(READING_FOR_FILTER), true));
    crate::theme::install_fonts(&scratch);
    // (tall enough that no page is cut off: what is outside the screen is not drawn)
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(FILTER_PAGE_W + 32.0, 20_000.0));
    let mut all = Vec::new();
    for (tab, _) in TABS {
        // (on the window's clock: what a page remembers with the time it asked is not left stamped
        // with another)
        let input = egui::RawInput { screen_rect: Some(screen), time: Some(now), ..Default::default() };
        let mut output = scratch.run_ui(input, |ui| {
            ui.set_width(FILTER_PAGE_W);
            tab_page(app, ui, &Tokens::get(ui.ctx()), tab, true);
        });
        // (the font atlas this context made is for no screen: said so, or dropping it is an error)
        output.textures_delta.clear();
        // the page's headings, top to bottom, and each text under the last heading above it
        let mut headings: Vec<(f32, String)> = crate::widgets::take_registry(&scratch)
            .into_iter()
            .filter_map(|(id, r)| Some((r.top(), id.strip_prefix("heading:")?.to_string())))
            .collect();
        headings.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut drawn = Vec::new();
        output.shapes.iter().for_each(|clipped| texts(&clipped.shape, &mut drawn));
        drawn.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut of_tab: Vec<Section> = std::iter::once(String::new())
            .chain(headings.iter().map(|(_, name)| name.clone()))
            .map(|name| Section { tab, name, texts: Vec::new() })
            .collect();
        for (y, text) in drawn {
            // (a text counts as under a heading from a little above the heading's own top)
            let under = headings.iter().take_while(|(top, _)| *top <= y + 1.0).count();
            if let Some(section) = of_tab.get_mut(under)
                && !text.trim().is_empty()
            {
                section.texts.push(text);
            }
        }
        all.extend(of_tab.into_iter().filter(|section| !section.texts.is_empty()));
    }
    all
}

/// The sections found, each a row to choose (`settingsFound:{tab}:{section}`): its tab and
/// heading, and under them the first texts of it that have a word of `words`. Gives the section
/// chosen, by a click, by Return or Space with the focus on it, or (`open_first`) by Return in
/// the filter, which chooses the first. `focus_first` gives the first row the keyboard focus.
fn results(ui: &mut egui::Ui, found: &[Section], words: &str, open_first: bool, focus_first: bool) -> Option<(&'static str, String)> {
    let t = Tokens::get(ui.ctx());
    if found.is_empty() {
        let gap = craft::ui::runtime::env::Env::of(ui).tokens.space.gap;
        ui.add_space(gap.item);
        ui.label(RichText::new(crate::i18n::tr("No setting matches what is typed.")).color(t.text_label));
        hint(ui, &t, "Try one word, or part of one: the names of tabs and sections, labels and explanations are all looked through.");
        return None;
    }
    use craft::ui::buttons::Button;
    use craft::ui::contract::{Props as _, Show as _, Sizing};
    use craft::ui::runtime::focus::{self, FocusTarget};

    let real = controls::live(ui);
    let mut chosen = (real && ui.is_enabled() && open_first).then(|| found.first().map(|first| (first.tab, first.name.clone()))).flatten();
    for (place, section) in found.iter().enumerate() {
        let heading = crate::i18n::tr(&section.name);
        let detail = section
            .texts
            .iter()
            .map(String::as_str)
            .filter(|text| *text != heading && words.split_whitespace().any(|word| text.to_lowercase().contains(word)))
            .take(2)
            .collect::<Vec<_>>()
            .join("\n");
        let id = egui::Id::unique(("settings-result", section.tab, &section.name));
        if real && ui.is_enabled() && focus_first && place == 0 {
            focus::request(ui.ctx(), FocusTarget::Id(id));
        }
        let row = Button::new(section.title()).id(id).detail(detail).align(craft::ui::primitives::HAlign::Start).sizing(Sizing::FillWidth).show(ui);
        if real {
            crate::widgets::register_response(format!("settingsFound:{}:{}", section.tab, section.name), row.response.rect, &row.response);
            if ui.is_enabled() && row.clicked() {
                chosen = Some((section.tab, section.name.clone()));
            }
        }
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Services;

    /// One pass of the Settings window with the filter holding `text` and Escape pressed, in a ui
    /// that is disabled (`dialogs::show` does that while a prompt or the library window owns input)
    /// or not; what the filter holds afterwards.
    fn text_after_escape(enabled: bool) -> String {
        let mut app = LightcraftApp::new(lightcraft_engine::Session::with_demo(), Services { png: None, ..Default::default() });
        let ctx = egui::Context::default();
        crate::app::install_runtime(&ctx).expect("fresh filter test runtime");
        crate::theme::install_fonts(&ctx);
        let mut tab = "general".to_string();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 900.0));
        let mut pass = |app: &mut LightcraftApp, events: Vec<egui::Event>, enabled: bool| {
            let input = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let mut output = ctx.run_ui(input, |ui| {
                if !enabled {
                    ui.disable();
                }
                window(app, ui, &mut tab, 800.0);
            });
            output.textures_delta.clear();
        };
        let filter_id = egui::Id::unique("settings-filter");
        // (a pass draws the window, which keeps its filter for the pass after it)
        pass(&mut app, Vec::new(), true);
        ctx.data_mut(|d| {
            let mut kept: Filter = d.get_temp(filter_id).expect("the window keeps its filter");
            kept.text = "sidecar".into();
            d.insert_temp(filter_id, kept);
        });
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        pass(&mut app, vec![escape], enabled);
        let kept: Filter = ctx.data(|d| d.get_temp(filter_id)).expect("the filter is kept");
        kept.text
    }

    #[test]
    fn escape_empties_the_filter_only_while_the_dialog_owns_the_keys() {
        assert_eq!(text_after_escape(true), "", "Escape empties what was typed");
        assert_eq!(text_after_escape(false), "sidecar", "behind a prompt or the library window it is not the dialog's");
    }
}
