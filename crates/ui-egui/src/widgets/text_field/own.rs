//! The app's own drawing of a [`TextField`], on egui's text edit: for the looks the framework's field has no setting
//! for (a font, colour, alignment or padding of its own, no box, a password's dots). The keys, the menu and how an edit
//! ends are the framework field's.

use egui::Ui;

use super::{Ending, TextField, TextFieldResponse, id};

/// How a field with a look of its own is drawn.
pub(super) struct Look {
    pub frame: bool,
    pub font: Option<egui::FontId>,
    pub color: Option<egui::Color32>,
    pub align: Option<egui::Align>,
    pub margin: Option<egui::Margin>,
    pub password: bool,
}

impl Default for Look {
    fn default() -> Self {
        Look { frame: true, font: None, color: None, align: None, margin: None, password: false }
    }
}

fn state_id(id: egui::Id) -> egui::Id {
    id.with("own")
}

/// Whether the field `id` is one of these: drawn here in this pass or the one before.
pub(super) fn drawn(ctx: &egui::Context, id: egui::Id) -> bool {
    let pass = ctx.cumulative_pass_nr();
    ctx.data(|d| d.get_temp::<State>(state_id(id)).is_some_and(|state| state.pass.saturating_add(1) >= pass))
}

fn edit<'t>(
    text: &'t mut String,
    multiline: bool,
    hint: Option<String>,
    width: Option<f32>,
    rows: Option<usize>,
    look: Look,
    ui: &Ui,
) -> egui::TextEdit<'t> {
    let mut edit = if multiline { egui::TextEdit::multiline(text) } else { egui::TextEdit::singleline(text) };
    if let Some(hint) = hint {
        edit = edit.hint_text(hint);
    }
    if let Some(w) = width {
        edit = edit.desired_width(w);
    }
    if !look.frame {
        edit = edit.frame(egui::Frame::NONE);
    }
    if let Some(font) = look.font {
        edit = edit.font(font);
    }
    if let Some(color) = look.color {
        edit = edit.text_color(color);
    }
    if let Some(align) = look.align {
        edit = edit.align(egui::Align2([align, egui::Align::Min]));
    }
    // (a framed desktop field is padded as the other text boxes are, `widgets::text_box`)
    let margin = look.margin.or((look.frame && !crate::is_compact(ui.ctx())).then_some(crate::widgets::FIELD_MARGIN));
    if let Some(margin) = margin {
        edit = edit.margin(margin);
    }
    if let Some(rows) = rows {
        edit = edit.desired_rows(rows);
    }
    edit.password(look.password)
}

/// The field's remembered state at the start of a pass: a field not drawn on the previous pass starts afresh,
/// a begun edit or a choice made from the menu last frame is carried out, and a field focused by the previous
/// pass selects its text when it asks to.
fn prepare(field: &TextField<'_>, ui: &mut Ui, id: egui::Id) -> State {
    let mut memo: State = ui.data_mut(|d| d.get_temp(state_id(id))).unwrap_or_default();
    // a field not drawn last frame (its dialog or panel closed) starts afresh: an edit, a menu
    // or a choice from it that was under way is gone with it
    let pass = ui.ctx().cumulative_pass_nr();
    if memo.pass.checked_add(1) != Some(pass) {
        memo = State::default();
    }
    memo.pass = pass;
    if field.begin_edit {
        memo.before = Some(field.text.clone());
        memo.select_on_release = false;
        ui.memory_mut(|m| m.request_focus(id));
        select_all(ui.ctx(), id, field.text);
    }
    // a choice from the menu last frame: the field takes the focus back and does it, with
    // egui's own handling of the clipboard events (a password is never copied)
    if let Some(action) = memo.action.take() {
        ui.memory_mut(|m| m.request_focus(id));
        match action {
            Action::Cut => ui.input_mut(|i| i.events.push(egui::Event::Cut)),
            Action::Copy => ui.input_mut(|i| i.events.push(egui::Event::Copy)),
            // only the host can read the clipboard: it answers with a paste event
            Action::Paste => ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste),
            Action::SelectAll => select_all(ui.ctx(), id, field.text),
            Action::Refocus => {}
        }
    }
    // A field focused by the previous pass (a dialog asks after drawing it) must already
    // select its text on the pass that carries the first keystroke: egui processes text
    // inside `ui.add`, before the after-add branch below could select, leaving the new text
    // inserted into the old. A press may go on to drag a selection, so it keeps the
    // after-add path; an edit already under way keeps its pre-edit text for Esc.
    let focused_at_start = ui.memory(|m| m.has_focus(id));
    if focused_at_start && memo.before.is_none() && field.select_on_focus && !ui.input(|i| i.pointer.any_down()) {
        memo.before = Some(field.text.clone());
        select_all(ui.ctx(), id, field.text);
    }
    memo
}

/// Draw the field and return its response, any ending this frame, and whether an edit is
/// under way. Per-frame state keeps the pre-edit text for Esc, the selection across the
/// context menu, and select-on-focus; single-line Enter ends the edit, and focus loss ends it
/// except when the focus went to the field's own menu (a choice from the menu resumes the
/// edit). The menu offers cut/copy/paste/select-all (paste is omitted on the web; egui also
/// handles their keyboard shortcuts), and a field not drawn on the previous pass starts clean.
pub(super) fn show(field: TextField<'_>, look: Look, ui: &mut Ui) -> TextFieldResponse {
    if crate::widgets::measuring(ui) {
        // (only the room it takes: no focus, menu or ending)
        let response = ui.add(edit(field.text, field.multiline, field.hint, field.width, field.rows, look, ui).interactive(false));
        return TextFieldResponse { response, ending: None, editing: false, left_by_tab: false, save: None };
    }
    let id = id(field.widget);
    let pass = ui.ctx().cumulative_pass_nr();
    let mut memo = prepare(&field, ui, id);
    let name = field.label.clone().or_else(|| field.hint.clone());
    let edit = edit(&mut *field.text, field.multiline, field.hint, field.width, field.rows, look, ui).id(id);
    let (escape, enter, tab) = ui.input(|i| (i.key_pressed(egui::Key::Escape), i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Tab)));
    // a right-click places the cursor as a left one does: the selection the menu acts on
    // would be gone
    let right = ui.input(|i| i.pointer.button_down(egui::PointerButton::Secondary) || i.pointer.button_released(egui::PointerButton::Secondary));
    let selection = egui::text_edit::TextEditState::load(ui.ctx(), id).and_then(|s| s.cursor.char_range());
    let mut response = ui.add(edit);
    // screen readers: the field by its caption, even once it holds text (egui names it by
    // nothing but its contents)
    if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
        ui.ctx().accesskit_node_builder(response.id, |node| node.set_label(name));
    }
    // The menu may take focus on a primary-button release. egui collapses a
    // TextEdit selection when focus leaves; retain the range our own menu acts on.
    if right && response.contains_pointer() || memo.menu_open && !ui.memory(|m| m.has_focus(id)) {
        let mut state = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
        state.cursor.set_char_range(selection);
        state.store(ui.ctx(), id);
    }
    crate::widgets::register(ui, field.widget, response.rect);
    // egui's own focus: `Response::has_focus` is also false while the window is in the
    // background (another app in front), which neither ends nor restarts an edit
    let focused = ui.memory(|m| m.has_focus(id));
    // The opening press may place a cursor; keep the original selected, never replacement text.
    if field.begin_edit && focused && !response.changed() {
        select_all(ui.ctx(), id, field.text);
    }

    // an edit not under way (none, or one cut short when the field went away) is forgotten
    let in_menu = memo.away || memo.menu_open || memo.action.is_some();
    if !focused && !response.lost_focus() && !in_menu {
        memo.before = None;
    }
    // the start of an edit (not the focus coming back from the menu)
    let pressing = ui.input(|i| i.pointer.any_down());
    if focused && memo.before.is_none() {
        memo.before = Some(field.text.clone());
        if field.select_on_focus {
            // a press that took the focus may go on to drag a selection: wait for its release
            if pressing {
                memo.select_on_release = true;
            } else {
                select_all(ui.ctx(), id, field.text);
            }
        }
    }
    if memo.select_on_release && !pressing {
        memo.select_on_release = false;
        // a plain click selects everything; a drag keeps what it selected
        if focused && !has_selection(ui.ctx(), id) {
            select_all(ui.ctx(), id, field.text);
        }
    }
    let menu_was_open = memo.menu_open;
    // a click on a greyed-out item does nothing, as in a native menu: only a choice or a click
    // outside closes it (not the right-click that moves the menu within the field, #1877)
    // (while photos are carried a right-click opens no menu: that is not what the person is doing)
    memo.menu_open = !(response.secondary_clicked() && crate::widgets::carrying(ui.ctx()))
        && egui::Popup::context_menu(&response)
            .close_behavior(crate::widgets::context_menu_close(&response, egui::PopupCloseBehavior::CloseOnClickOutside))
            .show(|ui| menu(ui, field.widget, id, field.text, &mut memo.action))
            .is_some();

    let mut ending = None;
    let close_menu = |ui: &Ui| egui::Popup::close_id(ui.ctx(), egui::Popup::default_response_id(&response));
    // egui reports a lost focus on two frames: only an edit under way ends
    if response.lost_focus() && memo.before.is_some() {
        if escape && menu_was_open {
            // Esc closes only the menu, as in native menus: the field takes the focus back
            memo.action = Some(Action::Refocus);
        } else if escape {
            if let Some(before) = memo.before.take()
                && *field.text != before
            {
                *field.text = before;
                response.mark_changed();
            }
            ending = Some(Ending::Escape);
        } else if enter && !field.multiline {
            ending = Some(Ending::Return);
            close_menu(ui);
        } else if menu_was_open || memo.menu_open || memo.action.is_some() {
            // the click went to the menu: the edit goes on once the menu is done with
            memo.away = true;
        } else {
            ending = Some(Ending::Away);
        }
    } else if memo.away && escape && memo.action.is_none() {
        // Esc with the focus in the menu (Tab took it there) closes only the menu
        memo.action = Some(Action::Refocus);
        memo.away = false;
    } else if memo.away && !memo.menu_open && memo.action.is_none() && !focused {
        // the menu closed without a choice: the click outside it left the field
        ending = Some(Ending::Away);
    }
    if focused {
        memo.away = false;
    }
    if ending.is_some() {
        memo = State { pass, ..State::default() };
    }
    let editing = ending.is_none() && (focused || memo.away || memo.menu_open || memo.action.is_some());
    ui.data_mut(|d| {
        d.insert_temp(state_id(id), memo);
        // (`was_editing` reads the same record for every field)
        d.insert_temp(id.with("memo"), super::Memo { editing, pass });
    });
    let left_by_tab = ending == Some(Ending::Away) && tab;
    let save = super::declared_save(ui, id, field.text, field.saves, editing, ending);
    TextFieldResponse { response, ending, editing, left_by_tab, save }
}

/// What a field remembers between frames.
#[derive(Clone, Default)]
struct State {
    /// The text when the edit started, for Esc.
    before: Option<String>,
    /// The context menu was open at the end of the frame.
    menu_open: bool,
    /// The menu's choice, done next frame.
    action: Option<Action>,
    /// The focus left for the menu: the edit ends if the menu closes without a choice.
    away: bool,
    /// The field took the focus with select-on-focus under a press: select all on its release,
    /// unless it dragged a selection.
    select_on_release: bool,
    /// The frame (egui pass) the field was last drawn in.
    pass: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Cut,
    Copy,
    Paste,
    SelectAll,
    /// Only take the focus back (Esc closed the menu).
    Refocus,
}

fn select_all(ctx: &egui::Context, id: egui::Id, text: &str) {
    let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    let end = egui::text::CCursor::new(text.chars().count());
    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), end)));
    state.store(ctx, id);
}

/// Some text is selected in the field.
fn has_selection(ctx: &egui::Context, id: egui::Id) -> bool {
    egui::text_edit::TextEditState::load(ctx, id).and_then(|s| s.cursor.char_range()).is_some_and(|r| !r.is_empty())
}

/// The field's context menu: Cut, Copy, Paste, Select All, with the keyboard's shortcuts beside them.
fn menu(ui: &mut Ui, widget: &str, id: egui::Id, text: &str, action: &mut Option<Action>) {
    let mac = ui.ctx().os() == egui::os::OperatingSystem::Mac;
    let selected = has_selection(ui.ctx(), id);
    let items = [
        (Action::Cut, "cut", "Cut", "Cmd+X", selected),
        (Action::Copy, "copy", "Copy", "Cmd+C", selected),
        // a browser only pastes from its own paste event, never on request
        (Action::Paste, "paste", "Paste", "Cmd+V", !cfg!(target_arch = "wasm32")),
        (Action::SelectAll, "selectAll", "Select All", "Cmd+A", !text.is_empty()),
    ];
    for (a, key, label, shortcut, enabled) in items {
        if a == Action::Paste && cfg!(target_arch = "wasm32") {
            continue;
        }
        if a == Action::SelectAll {
            ui.separator();
        }
        let button = egui::Button::new(crate::i18n::tr(label)).shortcut_text(crate::menubar::shortcut_text(shortcut, mac));
        let r = ui.add_enabled(enabled, button);
        crate::widgets::register(ui, format!("{widget}:{key}"), r.rect);
        if r.clicked() {
            *action = Some(a);
            ui.close();
        }
    }
}
