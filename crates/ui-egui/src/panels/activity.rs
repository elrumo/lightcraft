//! The activity stack (issue #345): every long-running task in one place, floating in the top-left corner under the
//! top bar while something runs — a row each with its name, a progress bar, what it is working on, and ✕ for the ones
//! that can be cancelled. The tasks come from the engine's registry ([`lightcraft_engine::activity`]); ✕ runs
//! `activity.stop` like any other frontend would. The device's own work ([`lightcraft_engine::work`]) also has a pause
//! button; paused, it stays in the stack with Resume and ✕, until it is one or the other.

use craft::ui::buttons::{IconButton, Link};
use craft::ui::contract::{Props as _, Show as _};
use craft::ui::primitives::IconSpec;
use egui::{Align, Layout, Margin, RichText, Sense, Stroke, pos2, vec2};
use lightcraft_engine::activity::{TaskInfo, Unit};
use lightcraft_engine::work::{HeldState, HeldWork};
use serde_json::json;

use crate::LightcraftApp;
use crate::i18n::{tr, tr_format};
use crate::icons::{Icon, paint};
use crate::progress::BACKGROUND_REFRESH;
use crate::theme::Tokens;
use crate::widgets::register;
use craft::theme::TypeRole;

/// A task shows once it has run this long, so quick ones don't flash.
pub const SHOW_AFTER_MS: u64 = 500;
/// Rows shown before "+N more".
pub const MAX_ROWS: usize = 3;
/// The stack's width (points).
pub const WIDTH: f32 = 280.0;

/// Inner margin around the activity stack frame (points).
const MARGIN: i8 = 8;
/// Size of the ✕ cancel cross (points).
const CROSS: f32 = 16.0;
/// Height of the grip strip at the top of the stack (points): a drag there always moves the stack, also when the
/// task list overflows and a drag over its rows scrolls it (touch screens).
const HANDLE_H: f32 = 10.0;

fn measuring(ui: &egui::Ui) -> bool {
    ui.is_sizing_pass() || craft::ui::runtime::measure::active(ui.ctx())
}

/// "3 of 25", "12 of 340 MB", "40 %"; empty while the amount of work isn't known.
pub fn count_text(t: &TaskInfo) -> String {
    if t.total == 0 {
        return String::new();
    }
    match t.unit {
        Unit::Count => tr_format!("{done} of {total}", done = t.done, total = t.total),
        Unit::Bytes => tr_format!("{done} of {total} MB", done = megabytes(t.done), total = megabytes(t.total)),
        Unit::Percent => tr_format!("{pct} %", pct = t.done.saturating_mul(100) / t.total),
    }
}

/// Format bytes as a decimal megabyte string ("1.2", "42").
fn megabytes(bytes: u64) -> String {
    let mb = bytes as f64 / 1_048_576.0;
    if mb < 10.0 { format!("{mb:.1}") } else { format!("{:.0}", mb.floor()) }
}

/// The row's second line: "Stopping…" once cancelled, "Waiting to start…" while it waits for its turn, else the count
/// and what is being worked on.
fn detail_line(t: &TaskInfo) -> String {
    if t.cancelling {
        return tr("Stopping…").to_string();
    }
    // (a model download waiting while two others run)
    if t.queued {
        let waiting = tr("Waiting to start…");
        return if t.detail.is_empty() { waiting.to_string() } else { format!("{waiting} · {}", t.detail) };
    }
    let count = count_text(t);
    match (count.is_empty(), t.detail.is_empty()) {
        (false, false) => format!("{count} · {}", t.detail),
        (false, true) => count,
        (true, _) => t.detail.clone(),
    }
}

/// Draw the stack (called every frame, after the panels and dialogs).
pub fn show(app: &mut LightcraftApp, ctx: &egui::Context) {
    if craft::ui::runtime::measure::active(ctx) {
        return;
    }
    // Waiting tasks have no visible progress yet; automation still sees them in activity.list.
    let all: Vec<TaskInfo> = app.session.activity.list().into_iter().filter(|t| !t.waiting).collect();
    // a scan that finished in the background and waits to be looked at
    let ready = app.sync_ready.clone();
    // (stopped work leaves the stack: it is started again where it is set up)
    let paused: Vec<HeldWork> = app.session.held_work().into_iter().filter(|h| h.state == HeldState::Paused).collect();
    if all.is_empty() {
        app.activity_expanded = false;
        if ready.is_none() && paused.is_empty() {
            return;
        }
    } else {
        // look again soon: a young task becomes due, bars move
        ctx.request_repaint_after(BACKGROUND_REFRESH);
    }
    let tasks: Vec<&TaskInfo> = all.iter().filter(|t| t.age_ms >= SHOW_AFTER_MS).collect();
    if tasks.is_empty() && ready.is_none() && paused.is_empty() {
        return;
    }
    let t = Tokens::get(ctx);
    let shown = if app.activity_expanded { tasks.len() } else { tasks.len().min(MAX_ROWS) };
    let hidden = tasks.len().saturating_sub(shown);
    let mut action = None;
    let mut toggle = false;
    let mut notice = None;
    let frame = egui::Frame::NONE.fill(t.chrome).stroke(Stroke::new(1.0, t.field_border)).corner_radius(6).inner_margin(Margin::same(MARGIN));
    let area_resp = egui::Area::new(egui::Id::unique("activity-stack"))
        .order(egui::Order::Middle)
        .default_pos(pos2(8.0, t.top_bar_h + 8.0))
        .movable(true)
        .constrain(true)
        .show(ctx, |ui| {
            // An area lays out in the size it had last frame, and the scroll area would take that as all the room there
            // is: the stack would never grow when rows are added. Give it the whole height below its position instead
            // (the scroll area keeps to `max_scroll_h`).
            let has_footer = hidden > 0 || (app.activity_expanded && tasks.len() > MAX_ROWS);
            // the footer (or the frame's margins alone) and the grip strip with its spacing
            let gap = craft::ui::runtime::env::Env::of(ui).tokens.space.gap;
            let footer_reserve = if has_footer { 44.0 } else { 20.0 } + HANDLE_H + gap.tight;
            let space_below = (ctx.content_rect().bottom() - ui.cursor().top() - 16.0).max(0.0);
            // Cap at the true viewport capacity so the stack never claims more height
            // than the viewport can provide, even when it is shorter than `footer_reserve`.
            let max_stack_h = (ctx.content_rect().height() - 16.0).max(0.0);
            let available_h = space_below.clamp(max_stack_h.min(footer_reserve), max_stack_h);
            ui.set_max_height(available_h);
            let frame_resp = frame.show(ui, |ui| {
                let inner = WIDTH - 2.0 * (f32::from(MARGIN) + 1.0);
                ui.set_width(inner);
                ui.spacing_mut().item_spacing.y = gap.tight;
                let mut interactive_hovered = false;
                // the grip: not a widget, so a drag on it is the area's (moves the stack), never the list's
                let (grip, _) = ui.allocate_exact_size(vec2(inner, HANDLE_H), Sense::hover());
                register(ui, "activity:handle", grip);
                for dy in [-1.5, 1.5] {
                    let y = grip.center().y + dy;
                    ui.painter().line_segment([pos2(grip.center().x - 12.0, y), pos2(grip.center().x + 12.0, y)], Stroke::new(1.0, t.text_dim));
                }
                let max_scroll_h = (available_h - footer_reserve).max(0.0);
                egui::ScrollArea::vertical().max_height(max_scroll_h).min_scrolled_height(0.0).auto_shrink([false, true]).show(ui, |ui| {
                    if let Some(ready) = &ready {
                        notice = scan_notice(ui, &t, ready, inner);
                        if !tasks.is_empty() || !paused.is_empty() {
                            ui.add_space(gap.stack);
                        }
                    }
                    for (i, task) in tasks.iter().take(shown).enumerate() {
                        if i > 0 {
                            ui.add_space(gap.stack);
                        }
                        let (clicked, hovered) = row_with_hover(ui, &t, task, inner);
                        action = clicked.or(action.take());
                        interactive_hovered |= hovered;
                    }
                    for (i, held) in paused.iter().enumerate() {
                        if i > 0 || shown > 0 {
                            ui.add_space(gap.stack);
                        }
                        let (clicked, hovered) = paused_row(ui, &t, held, inner);
                        action = clicked.or(action.take());
                        interactive_hovered |= hovered;
                    }
                });
                if has_footer {
                    ui.add_space(gap.row);
                    let text = if hidden > 0 { tr_format!("+{n} more", n = hidden) } else { tr("Show less").to_string() };
                    let (clicked, hovered) = more_control_with_hover(ui, &t, &text);
                    toggle = clicked;
                    interactive_hovered |= hovered;
                }
                interactive_hovered
            });
            frame_resp.inner
        });
    let interactive_hovered = area_resp.inner;
    if area_resp.response.dragged() {
        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
    } else if interactive_hovered {
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
    } else if area_resp.response.hovered() {
        ctx.set_cursor_icon(egui::CursorIcon::Grab);
    }
    match action {
        Some(Action::Stop(id)) => self::cancel(app, id),
        Some(Action::Pause(id)) => run(app, "activity.pause", json!({"id": id})),
        Some(Action::Resume(work)) => run(app, "activity.resume", json!({"work": work})),
        Some(Action::StopPaused(work)) => run(app, "activity.stop", json!({"work": work})),
        None => {}
    }
    match notice {
        Some(Notice::Review) => crate::sync::review(app),
        Some(Notice::Dismiss) => crate::sync::dismiss(app),
        None => {}
    }
    if toggle {
        app.activity_expanded = !app.activity_expanded;
    }
}

/// ✕ on task `id`'s row. The task may have just finished or stopped being cancellable: nothing to tell the user then,
/// so the command goes to the engine directly (`LightcraftApp::run` would put its error in the status bar). The device's
/// own work (a [`TaskInfo::work`]) stops for good, any other task is cancelled.
pub(crate) fn cancel(app: &mut LightcraftApp, id: u64) {
    run(app, "activity.stop", json!({"id": id}));
}

fn run(app: &mut LightcraftApp, command: &str, params: serde_json::Value) {
    if let Err(e) = app.session.execute(command, &params) {
        log::debug!("{command}: {e}");
    }
}

/// What a row's buttons ask for.
enum Action {
    Stop(u64),
    Pause(u64),
    Resume(String),
    StopPaused(String),
}

/// What was done with a notice.
enum Notice {
    Review,
    Dismiss,
}

/// The notice of a Synchronize Folder scan that finished in the background (widgets
/// `activity:scanReady`, its `:review` and `:dismiss`): what it found and in which folder. A
/// click on it opens the dialog with the result; ✕ lets go of it. It stays until one of
/// the two: the person looks when ready.
fn scan_notice(ui: &mut egui::Ui, t: &Tokens, ready: &crate::sync::SyncReady, width: f32) -> Option<Notice> {
    let mut dismissed = false;
    let title = if ready.counts.offline { tr("Folder not found").to_string() } else { tr_format!("Changes found: {n}", n = ready.changes()) };
    let mut reviewed = false;
    let r = ui
        .vertical(|ui| {
            ui.set_width(width);
            ui.horizontal(|ui| {
                let label_w = width - CROSS - 6.0;
                ui.allocate_ui_with_layout(vec2(label_w, 18.0), Layout::left_to_right(Align::Center), |ui| {
                    ui.set_width(label_w);
                    ui.add(egui::Label::new(RichText::new(title).font(Tokens::role(ui, TypeRole::Body)).color(t.text)).truncate());
                });
                let (rect, resp) = ui.allocate_exact_size(vec2(CROSS, CROSS), Sense::click());
                crate::widgets::announce(&resp, tr("Dismiss"));
                paint(ui.painter(), rect.shrink(2.0), Icon::Close, if resp.hovered() { t.text } else { t.icon });
                register(ui, "activity:scanReady:dismiss", rect);
                dismissed = resp.on_hover_text(tr("Dismiss")).clicked();
            });
            // (the part below the ✕'s line takes the click, so the two never overlap)
            let body = ui
                .vertical(|ui| {
                    ui.set_width(width);
                    ui.add(
                        egui::Label::new(RichText::new(ready.name.as_str()).font(Tokens::role(ui, TypeRole::Caption)).color(t.text_dim)).truncate(),
                    );
                    ui.add(egui::Label::new(RichText::new(tr("Review…")).font(Tokens::role(ui, TypeRole::Caption)).color(t.accent)));
                })
                .response;
            let click =
                ui.interact(body.rect, egui::Id::unique("activity-scan-ready"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            register(ui, "activity:scanReady:review", body.rect);
            reviewed = click.on_hover_text(tr("Open Synchronize Folder with what the scan found")).clicked();
        })
        .response;
    register(ui, "activity:scanReady", r.rect);
    if dismissed {
        return Some(Notice::Dismiss);
    }
    reviewed.then_some(Notice::Review)
}

/// A row's button: the icon, its words and its widget id.
type RowButton = (&'static str, &'static str, String);

/// A row's first line: its name, then its buttons at the right edge. The one that was clicked, and whether the pointer is
/// over one.
fn head(ui: &mut egui::Ui, t: &Tokens, label: &str, width: f32, buttons: &[RowButton]) -> (Option<usize>, bool) {
    let (mut clicked, mut over) = (None, false);
    ui.horizontal(|ui| {
        let label_w = width - buttons.len() as f32 * (CROSS + 6.0);
        ui.allocate_ui_with_layout(vec2(label_w, 18.0), Layout::left_to_right(Align::Center), |ui| {
            // the whole width, so the buttons land at the right edge however short the name
            ui.set_width(label_w);
            ui.add(egui::Label::new(RichText::new(tr(label)).font(Tokens::role(ui, TypeRole::Body)).color(t.text)).truncate());
        });
        for (i, (icon, words, id)) in buttons.iter().enumerate() {
            let (hit, hovered) = row_button(ui, icon, tr(words), id);
            if hit {
                clicked = Some(i);
            }
            over |= hovered;
        }
    });
    (clicked, over)
}

/// Paused work: its name with Resume and ✕, and how far it was. What was clicked, and whether the pointer is over a button.
fn paused_row(ui: &mut egui::Ui, t: &Tokens, held: &HeldWork, width: f32) -> (Option<Action>, bool) {
    let mut out = (None, false);
    let r = ui.vertical(|ui| {
        ui.set_width(width);
        let buttons = [("play", "Resume", format!("activity:resume:{}", held.work)), ("close", "Stop", format!("activity:stop:{}", held.work))];
        out = head(ui, t, held.label, width, &buttons);
        let mut line = tr("Paused").to_string();
        if held.total > 0 {
            line = format!("{line} · {}", tr_format!("{done} of {total}", done = held.done, total = held.total));
        }
        ui.add(egui::Label::new(RichText::new(line).font(Tokens::role(ui, TypeRole::Caption)).color(t.text_dim)).truncate());
    });
    register(ui, format!("activity:held:{}", held.work), r.response.rect);
    let (clicked, over) = out;
    (clicked.map(|i| if i == 0 { Action::Resume(held.work.clone()) } else { Action::StopPaused(held.work.clone()) }), over)
}

/// One task: name, pause (the device's own work) and ✕, the bar, the detail line. What was clicked, and whether the
/// pointer is over a button.
fn row_with_hover(ui: &mut egui::Ui, t: &Tokens, task: &TaskInfo, width: f32) -> (Option<Action>, bool) {
    let mut out = (None, false);
    let r = ui.vertical(|ui| {
        ui.set_width(width);
        let mut buttons: Vec<RowButton> = Vec::new();
        if task.work.is_some() && !task.cancelling {
            buttons.push(("pause", "Pause", format!("activity:pause:{}", task.id)));
            buttons.push(("close", "Stop", format!("activity:cancel:{}", task.id)));
        } else if task.cancellable && !task.cancelling {
            buttons.push(("close", "Cancel", format!("activity:cancel:{}", task.id)));
        }
        let (clicked, over) = head(ui, t, &task.label, width, &buttons);
        out = (clicked.map(|i| if i + 1 < buttons.len() { Action::Pause(task.id) } else { Action::Stop(task.id) }), over);
        bar(ui, task, width);
        let line = detail_line(task);
        if !line.is_empty() {
            ui.add(egui::Label::new(RichText::new(line).font(Tokens::role(ui, TypeRole::Caption)).color(t.text_dim)).truncate());
        }
    });
    if !measuring(ui) {
        register(ui, format!("activity:row:{}", task.id), r.response.rect);
    }
    out
}

/// A small button at a row's right edge: whether it was clicked, and whether the pointer is over it.
fn row_button(ui: &mut egui::Ui, icon: &'static str, words: &'static str, widget: &str) -> (bool, bool) {
    let measuring = measuring(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(CROSS, CROSS), Sense::hover());
    let shown = IconButton::new(IconSpec::svg(craft::behavior::IconId::new(icon)))
        .label(words)
        .tooltip(words)
        .id(egui::Id::unique(("activity-button", widget)))
        .enabled(ui.is_enabled() && !measuring)
        .show_at(ui, rect);
    if !measuring {
        crate::widgets::register_response(widget.to_owned(), rect, &shown.response);
    }
    (!measuring && shown.clicked(), !measuring && shown.response.hovered())
}

/// Keep the compact label-sized target; the SDK Link adds natural Tab/Space/Enter activation.
fn more_control_with_hover(ui: &mut egui::Ui, t: &Tokens, text: &str) -> (bool, bool) {
    let measuring = measuring(ui);
    // show_at does not allocate: reserve the same text-sized row as the native label,
    // rather than importing a push button's larger padded minimum into the activity stack.
    let size = ui.painter().layout_no_wrap(text.to_owned(), Tokens::role(ui, TypeRole::Caption), t.accent).size();
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let shown = Link::new(text.to_owned())
        .role(craft::theme::TypeRole::Caption)
        .id(egui::Id::unique("activity-more"))
        .enabled(ui.is_enabled() && !measuring)
        .show_at(ui, rect);
    if !measuring {
        crate::widgets::register_response("activity:more", rect, &shown.response);
    }
    (!measuring && shown.clicked(), !measuring && shown.response.hovered())
}

#[cfg(test)]
fn row(ui: &mut egui::Ui, t: &Tokens, task: &TaskInfo, width: f32) -> bool {
    row_with_hover(ui, t, task, width).0.is_some()
}

#[cfg(test)]
fn more_control(ui: &mut egui::Ui, t: &Tokens, text: &str) -> bool {
    more_control_with_hover(ui, t, text).0
}

/// The progress bar, named after its task for screen readers; while the amount of work isn't
/// known, a segment sweeps across (it stands still with Reduce motion on).
pub(crate) fn bar(ui: &mut egui::Ui, task: &TaskInfo, width: f32) -> egui::Response {
    let fraction = (task.total > 0).then_some((task.done as f64 / task.total as f64) as f32);
    let response = crate::progress::Progress::new(fraction).width(width).dimmed(task.cancelling).show_with_refresh(ui, BACKGROUND_REFRESH);
    crate::widgets::screen_reader_name(ui.ctx(), response.id, tr(&task.label));
    response
}

#[cfg(test)]
#[path = "activity_controls_port_tests.rs"]
mod activity_controls_port_tests;
