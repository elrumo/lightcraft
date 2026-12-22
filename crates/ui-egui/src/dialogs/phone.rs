//! A phone's dialogs: pages that cover the screen, with the dialog's buttons in the page's bar. (The desktop's are the
//! framework's: `super::shell`.) Settings is a list and its sections, a yes-or-no question is an alert, and Export is
//! a flow of its own.

use super::{
    ABOUT_TABS, DIALOG_CHROME_GUESS, DIALOG_MIN_BODY, DIALOG_SCREEN_MARGIN, Dialog, LightcraftApp, SamState, Tokens, can_confirm_now, cancel_label,
    confirmed, dialog_content, dialog_title, escaped_field, is_informational, just_opened, ok_label, popup_open, return_confirms,
};

/// No page is on screen: the next one slides in from the start.
pub(super) fn hidden(ctx: &egui::Context) {
    for id in ["dialog", "dialogOptions", "dialogMore"] {
        crate::panels::mobile::hidden(ctx, id);
    }
    crate::panels::alert::hidden(ctx, "dialog");
}

/// What was tapped in a page's bar, or an alert.
#[derive(Default)]
struct Tapped {
    cancel: bool,
    ok: bool,
}

/// Draw the open dialog. It slides away after it closes, drawn from the dialog as it was. `blocked`: see `super::show`.
pub(super) fn show(app: &mut LightcraftApp, ctx: &egui::Context, blocked: bool) {
    if app.ui.dialog.is_some() {
        app.ui.dialog_leaving = None;
    }
    let leaving = app.ui.dialog.is_none();
    let Some(mut dlg) = app.ui.dialog.clone().or_else(|| app.ui.dialog_leaving.clone()) else {
        hidden(ctx);
        return;
    };
    let at_start = dlg.clone();
    let blocked = blocked || crate::panels::library_problem::blocks_dialog_input(app);
    // Esc with a popup open in the dialog (a dropdown, a date picker's calendar) closes the popup only: claimed before
    // the dialog is drawn, since the popup is gone once it has handled the key
    let popup_was_open = egui::Popup::is_any_open(ctx) || popup_open(ctx);
    if !blocked && popup_was_open && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        crate::widgets::take_escape(ctx);
    }
    // Return confirms a dialog without a text field of its own; a widget that has the keyboard focus takes it itself
    let mut confirm = !blocked
        && !leaving
        && !popup_was_open
        && return_confirms(&dlg)
        && ctx.memory(|m| m.focused().is_none())
        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
    let mut close = false;
    let informational = is_informational(&dlg);
    let Some(tapped) = shown(app, ctx, &mut dlg, leaving, &mut confirm, &mut close) else { return };
    // (recorded once it was presented, and usable: see `settle_dialog`)
    if !blocked && matches!(at_start, Dialog::Welcome { .. } | Dialog::WhatsNew) {
        app.ui.record_startup_dialog_seen();
    }
    if blocked {
        (confirm, close) = (false, false);
    } else {
        close |= tapped.cancel || (tapped.ok && informational);
        confirm |= tapped.ok && !close;
        // (while the shortcuts editor records a key, it takes Esc itself to cancel)
        let escape = escaped_field(ctx) || (ctx.input(|i| i.key_pressed(egui::Key::Escape)) && !crate::widgets::escape_taken(ctx));
        close |= escape && !popup_was_open;
    }
    if confirm {
        close |= confirmed(app, ctx, &mut dlg);
    }
    // a dialog opened from inside this one takes its place
    if app.ui.dialog.as_ref().is_some_and(|now| *now != at_start) {
        return;
    }
    if !close {
        app.ui.dialog = Some(dlg);
        return;
    }
    // a review closed without importing (Cancel, Esc) leaves no listing behind (OK took it already)
    if matches!(dlg, Dialog::Import { .. }) {
        app.renderer.forget_imports();
        app.review_listed = None;
    }
    // (the keyboard goes with it)
    ctx.memory_mut(|m| {
        if let Some(focused) = m.focused() {
            m.surrender_focus(focused);
        }
    });
    app.ui.dialog_leaving = Some(dlg);
    app.ui.dialog = None;
}

/// The dialog's alert, flow or page. `None` while it only leaves the screen: nothing in it acts any more.
fn shown(app: &mut LightcraftApp, ctx: &egui::Context, dlg: &mut Dialog, leaving: bool, confirm: &mut bool, close: &mut bool) -> Option<Tapped> {
    if let Dialog::ConfirmDelete { count } = dlg {
        let count = *count;
        if leaving {
            // (an alert has no page to slide away: it is gone with its answer)
            app.ui.dialog_leaving = None;
            crate::panels::alert::hidden(ctx, "dialog");
            return None;
        }
        return Some(delete_alert(app, ctx, dlg, count));
    }
    if matches!(dlg, Dialog::Export { .. }) {
        return export_flow(app, ctx, dlg, leaving);
    }
    let informational = is_informational(dlg);
    let sam = SamState::of(app);
    let ok = crate::i18n::tr(&ok_label(app, dlg, informational, &sam)).to_string();
    let mut action = (!informational && !ok.is_empty()).then(|| (ok, can_confirm_now(app, ctx, dlg, informational)));
    let mut cancel = match cancel_label(app, dlg, &sam) {
        "Cancel" if informational => "Done",
        label => label,
    }
    .to_string();
    let mut title = dialog_title(app, dlg);
    // Settings, as iOS's: the list, or a section with a back button; Done on the right
    if let Dialog::Settings { tab } = dlg {
        let (page, back) = crate::panels::settings::phone_title(tab);
        title = page.to_string();
        cancel = back.map(|b| format!("‹{}", crate::i18n::tr(b))).unwrap_or_default();
        action = Some((crate::i18n::tr("Done").to_string(), true));
    }
    let t = Tokens::get(ctx);
    let body_max = (ctx.content_rect().height() - 2.0 * DIALOG_SCREEN_MARGIN - DIALOG_CHROME_GUESS).max(DIALOG_MIN_BODY);
    let action = action.as_ref().map(|(label, enabled)| (label.as_str(), *enabled));
    let bar = crate::panels::mobile::page(ctx, "dialog", &title, &cancel, action, !leaving, |ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        dialog_content(app, ui, &t, body_max, confirm, close, dlg);
    });
    if leaving {
        if bar.gone {
            app.ui.dialog_leaving = None;
        }
        return None;
    }
    let mut tapped = Tapped { cancel: bar.cancel, ok: bar.ok };
    // (back to the list)
    if let Dialog::Settings { tab } = dlg
        && tapped.cancel
        && !tab.is_empty()
    {
        tab.clear();
        tapped.cancel = false;
    }
    Some(tapped)
}

/// A yes-or-no question on a phone is an alert, not a page.
fn delete_alert(app: &LightcraftApp, ctx: &egui::Context, dlg: &Dialog, count: usize) -> Tapped {
    let what = if count == 1 { crate::i18n::tr("this photo").to_string() } else { crate::i18n::tr_format!("these {count} photos", count = count) };
    let title = crate::i18n::tr_format!("Move {what} to Recently Deleted?", what = what);
    let sam = SamState::of(app);
    let ok = crate::i18n::tr(&ok_label(app, dlg, false, &sam)).to_string();
    let alert = crate::panels::alert::Alert {
        id: "dialog",
        title: &title,
        message: "They can be restored from Recently Deleted until it is emptied.",
        cancel: cancel_label(app, dlg, &sam),
        ok: &ok,
        destructive: true,
    };
    let (cancel, ok) = crate::panels::alert::show(ctx, &alert);
    Tapped { cancel, ok }
}

/// A phone's export: share sheet, options, more options (`panels::export`).
fn export_flow(app: &mut LightcraftApp, ctx: &egui::Context, dlg: &mut Dialog, leaving: bool) -> Option<Tapped> {
    use crate::panels::export::Outcome;
    let (outcome, gone) = crate::panels::export::phone(app, ctx, dlg, !leaving);
    if leaving {
        if gone {
            app.ui.dialog_leaving = None;
        }
        return None;
    }
    Some(match outcome {
        Outcome::Stay => Tapped::default(),
        Outcome::Close => Tapped { cancel: true, ok: false },
        Outcome::Go(to) => {
            if let Dialog::Export { then, .. } = dlg {
                *then = to;
            }
            Tapped { cancel: false, ok: true }
        }
    })
}

/// About on a phone (the desktop's is the framework's About dialog, `super::show_root`).
pub(super) fn about_body(app: &mut LightcraftApp, ui: &mut egui::Ui, t: &Tokens) {
    let tab_id = egui::Id::unique("about_tab");
    let mut tab = ui.data_mut(|d| d.get_temp::<usize>(tab_id)).unwrap_or(0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (i, (id, label)) in ABOUT_TABS.iter().enumerate() {
            if crate::widgets::text_button(ui, &format!("aboutTab-{id}"), label, tab == i).clicked() {
                tab = i;
            }
        }
    });
    ui.data_mut(|d| d.insert_temp(tab_id, tab));
    ui.separator();
    match tab {
        1 => return crate::credits::contributors_ui(app, ui),
        2 => return crate::credits::models_ui(ui),
        _ => {}
    }
    ui.label(egui::RichText::new(crate::channel::name()).font(t.semibold(20.0)).color(t.text));
    ui.label(crate::i18n::tr_format!("Version {} — a clean-room, pure-Rust photo library and raw developer.", crate::channel::display_version()));
    // Nightly only: the exact source commit, so a report can name the build (plain text, as the catalogs carry no
    // translated sentence for a build identity).
    if let Some(commit) = crate::channel::commit() {
        ui.label(format!("Nightly build {}", commit.get(..12).unwrap_or(commit)));
    }
    ui.label(crate::i18n::tr_format!("MIT OR Apache-2.0. Fonts: {} (OFL). Icons: original.", crate::theme::font_credits(app.chinese_font.is_some())));
    ui.add_space(10.0);
    let discord = crate::button::Button::new("Join the ArtCraft Discord")
        .primary()
        .large()
        .min_width(260.0)
        .widget("button:aboutDiscord")
        .tooltip(crate::links::DISCORD)
        .show(ui);
    if discord.clicked() {
        let _ = crate::links::open(app, crate::links::DISCORD);
    }
    ui.add_space(6.0);
    for (label, url) in [
        ("LightCraft website", crate::links::APP_PAGE),
        ("Source code on GitHub", crate::links::GITHUB),
        ("ArtCraft — more creative apps", crate::links::WEBSITE),
    ] {
        if ui.link(crate::i18n::tr(label)).on_hover_text(url).clicked() {
            let _ = crate::links::open(app, url);
        }
    }
}

/// Edit Keyword Set on a phone (the desktop's owns its framework dialog, `super::keyword_set`). True when Return in a
/// field saves the set.
pub(super) fn keyword_set_body(ui: &mut egui::Ui, t: &Tokens, dlg: &mut Dialog) -> bool {
    use crate::text_field::{Ending, TextField};
    let Dialog::KeywordSet { replaces, name, slots, as_new } = dlg else { return false };
    ui.label(egui::RichText::new(crate::i18n::tr("Set name")).color(t.text_dim));
    let r = TextField::singleline("field:keywordSetName", name)
        .hint(crate::i18n::tr("Set name"))
        .label(crate::i18n::tr("Set name"))
        .width(f32::INFINITY)
        .select_on_focus(true)
        .show(ui);
    if ui.is_enabled() && just_opened(ui, "keyword-set") {
        crate::text_field::focus_id(ui.ctx(), r.response.id);
    }
    let mut returned = r.ending == Some(Ending::Return);
    ui.add_space(6.0);
    let mac = ui.ctx().os() == egui::os::OperatingSystem::Mac;
    let key = |slot: usize| crate::shortcuts::keyword_set_key(slot, mac);
    ui.label(egui::RichText::new(crate::i18n::tr_format!("Keywords ({first}–{last})", first = key(1), last = key(9))).color(t.text_dim));
    slots.resize(9, String::new());
    // three equal columns across the page
    let gap = 6.0;
    let w = ((ui.available_width() - 2.0 * gap) / 3.0).max(1.0);
    egui::Grid::new("keyword-set-slots").num_columns(3).min_col_width(w).spacing([gap, 4.0]).show(ui, |ui| {
        for (i, slot) in slots.iter_mut().enumerate() {
            let r = TextField::singleline(&format!("field:keywordSetSlot:{}", i + 1), slot).hint(key(i + 1)).width(w).show(ui);
            returned |= r.ending == Some(Ending::Return);
            if i % 3 == 2 {
                ui.end_row();
            }
        }
    });
    if replaces.is_some() {
        ui.add_space(6.0);
        let r = crate::widgets::check(ui, as_new, crate::i18n::tr("Save as a new set"));
        crate::widgets::register(ui, "check:keywordSetAsNew", r.rect);
    }
    returned
}
