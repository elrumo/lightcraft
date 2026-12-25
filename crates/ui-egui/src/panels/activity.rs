//! The activity stack (issue #345): every long-running task in one place, floating in the top-left corner under the
//! top bar while something runs — a row each with its name, a progress bar, what it is working on, and ✕ for the ones
//! that can be cancelled. The tasks come from the engine's registry ([`lightcraft_engine::activity`]); ✕ runs
//! `activity.stop` like any other frontend would. The device's own work ([`lightcraft_engine::work`]) also has a pause
//! button; paused, it stays in the stack with Resume and ✕, until it is one or the other.

use egui::{Align, Layout, Margin, RichText, Sense, Stroke, pos2, vec2};
use lightcraft_engine::activity::{TaskInfo, Unit};
use lightcraft_engine::work::{HeldState, HeldWork};
use serde_json::json;

use crate::LightcraftApp;
use crate::i18n::{tr, tr_format};
use crate::icons::{Icon, paint};
use crate::theme::Tokens;
use crate::widgets::register;

/// A task shows once it has run this long, so quick ones don't flash.
pub const SHOW_AFTER_MS: u64 = 500;
/// Rows shown before "+N more".
pub const MAX_ROWS: usize = 3;
/// The stack's width (points).
pub const WIDTH: f32 = 280.0;

const MARGIN: i8 = 8;
const CROSS: f32 = 16.0;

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
    let all = app.session.activity.list();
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
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
    let tasks: Vec<&TaskInfo> = all.iter().filter(|t| t.age_ms >= SHOW_AFTER_MS).collect();
    if tasks.is_empty() && ready.is_none() && paused.is_empty() {
        return;
    }
    let t = Tokens::get(ctx);
    let shown = if app.activity_expanded { tasks.len() } else { tasks.len().min(MAX_ROWS) };
    let hidden = tasks.len().saturating_sub(shown);
    let max_height = (ctx.content_rect().height() - t.top_bar_h - 60.0).max(80.0);
    let mut action = None;
    let mut toggle = false;
    let mut notice = None;
    let frame = egui::Frame::NONE.fill(t.chrome).stroke(Stroke::new(1.0, t.field_border)).corner_radius(6).inner_margin(Margin::same(MARGIN));
    egui::Area::new(egui::Id::unique("activity-stack")).order(egui::Order::Middle).fixed_pos(pos2(8.0, t.top_bar_h + 8.0)).show(ctx, |ui| {
        // An area lays out in the size it had last frame, and the scroll area would take that as all the room there
        // is: the stack would never grow when rows are added. Give it the whole height below the top bar instead
        // (the scroll area keeps to `max_height`).
        ui.set_max_height((ctx.content_rect().height() - t.top_bar_h - 16.0).max(80.0));
        frame.show(ui, |ui| {
            let inner = WIDTH - 2.0 * (f32::from(MARGIN) + 1.0);
            ui.set_width(inner);
            ui.spacing_mut().item_spacing.y = 3.0;
            egui::ScrollArea::vertical().max_height(max_height).auto_shrink([false, true]).show(ui, |ui| {
                if let Some(ready) = &ready {
                    notice = scan_notice(ui, &t, ready, inner);
                    if !tasks.is_empty() || !paused.is_empty() {
                        ui.add_space(6.0);
                    }
                }
                for (i, task) in tasks.iter().take(shown).enumerate() {
                    if i > 0 {
                        ui.add_space(6.0);
                    }
                    action = row(ui, &t, task, inner).or(action.take());
                }
                for (i, held) in paused.iter().enumerate() {
                    if i > 0 || shown > 0 {
                        ui.add_space(6.0);
                    }
                    action = paused_row(ui, &t, held, inner).or(action.take());
                }
            });
            if hidden > 0 || (app.activity_expanded && tasks.len() > MAX_ROWS) {
                ui.add_space(4.0);
                let text = if hidden > 0 { tr_format!("+{n} more", n = hidden) } else { tr("Show less").to_string() };
                let r = ui.add(egui::Label::new(RichText::new(text).font(t.font(11.0)).color(t.accent)).sense(Sense::click()));
                register(ui, "activity:more", r.rect);
                toggle = r.clicked();
            }
        });
    });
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
                    ui.add(egui::Label::new(RichText::new(title).font(t.font(12.5)).color(t.text)).truncate());
                });
                let (rect, resp) = ui.allocate_exact_size(vec2(CROSS, CROSS), Sense::click());
                paint(ui.painter(), rect.shrink(2.0), Icon::Close, if resp.hovered() { t.text } else { t.icon });
                register(ui, "activity:scanReady:dismiss", rect);
                dismissed = resp.on_hover_text(tr("Dismiss")).clicked();
            });
            // (the part below the ✕'s line takes the click, so the two never overlap)
            let body = ui
                .vertical(|ui| {
                    ui.set_width(width);
                    ui.add(egui::Label::new(RichText::new(ready.name.as_str()).font(t.font(11.0)).color(t.text_dim)).truncate());
                    ui.add(egui::Label::new(RichText::new(tr("Review…")).font(t.font(11.0)).color(t.accent)));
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

/// A row's first line: its name, then its buttons (icon, words, widget id) at the right edge. The one that was clicked.
fn head(ui: &mut egui::Ui, t: &Tokens, label: &str, width: f32, buttons: &[(Icon, &str, String)]) -> Option<usize> {
    let mut clicked = None;
    ui.horizontal(|ui| {
        let gap = ui.spacing().item_spacing.x.max(6.0);
        let label_w = width - buttons.len() as f32 * (CROSS + gap);
        ui.allocate_ui_with_layout(vec2(label_w, 18.0), Layout::left_to_right(Align::Center), |ui| {
            // the whole width, so the buttons land at the right edge however short the name
            ui.set_width(label_w);
            ui.add(egui::Label::new(RichText::new(tr(label)).font(t.font(12.5)).color(t.text)).truncate());
        });
        for (i, (icon, words, id)) in buttons.iter().enumerate() {
            let (rect, resp) = ui.allocate_exact_size(vec2(CROSS, CROSS), Sense::click());
            crate::widgets::announce(&resp, tr(words));
            paint(ui.painter(), rect.shrink(2.0), *icon, if resp.hovered() { t.text } else { t.icon });
            register(ui, id.as_str(), rect);
            if resp.on_hover_text(tr(words)).clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

/// Paused work: its name with Resume and ✕, and how far it was.
fn paused_row(ui: &mut egui::Ui, t: &Tokens, held: &HeldWork, width: f32) -> Option<Action> {
    let mut clicked = None;
    let r = ui.vertical(|ui| {
        ui.set_width(width);
        let buttons =
            [(Icon::Play, "Resume", format!("activity:resume:{}", held.work)), (Icon::Close, "Stop", format!("activity:stop:{}", held.work))];
        clicked = head(ui, t, held.label, width, &buttons);
        let mut line = tr("Paused").to_string();
        if held.total > 0 {
            line = format!("{line} · {}", tr_format!("{done} of {total}", done = held.done, total = held.total));
        }
        ui.add(egui::Label::new(RichText::new(line).font(t.font(11.0)).color(t.text_dim)).truncate());
    });
    register(ui, format!("activity:held:{}", held.work), r.response.rect);
    match clicked? {
        0 => Some(Action::Resume(held.work.clone())),
        _ => Some(Action::StopPaused(held.work.clone())),
    }
}

/// One task: name, pause (the device's own work) and ✕, the bar, the detail line.
fn row(ui: &mut egui::Ui, t: &Tokens, task: &TaskInfo, width: f32) -> Option<Action> {
    let mut clicked = None;
    let r = ui.vertical(|ui| {
        ui.set_width(width);
        let mut buttons = Vec::new();
        if task.work.is_some() && !task.cancelling {
            buttons.push((Icon::Pause, "Pause", format!("activity:pause:{}", task.id)));
            buttons.push((Icon::Close, "Stop", format!("activity:cancel:{}", task.id)));
        } else if task.cancellable && !task.cancelling {
            buttons.push((Icon::Close, "Cancel", format!("activity:cancel:{}", task.id)));
        }
        clicked =
            head(ui, t, &task.label, width, &buttons).map(|i| if i + 1 < buttons.len() { Action::Pause(task.id) } else { Action::Stop(task.id) });
        bar(ui, task, width);
        let line = detail_line(task);
        if !line.is_empty() {
            ui.add(egui::Label::new(RichText::new(line).font(t.font(11.0)).color(t.text_dim)).truncate());
        }
    });
    register(ui, format!("activity:row:{}", task.id), r.response.rect);
    clicked
}

/// The progress bar, named after its task for screen readers; while the amount of work isn't
/// known, a segment sweeps across.
pub(crate) fn bar(ui: &mut egui::Ui, task: &TaskInfo, width: f32) -> egui::Response {
    let fraction = (task.total > 0).then_some((task.done as f64 / task.total as f64) as f32);
    let response = crate::progress::Progress::new(fraction).width(width).dimmed(task.cancelling).show(ui);
    crate::widgets::screen_reader_name(ui.ctx(), response.id, tr(&task.label));
    response
}
