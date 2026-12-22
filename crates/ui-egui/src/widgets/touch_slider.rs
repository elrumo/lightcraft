//! A develop slider under a finger: the phone layout's row ([`crate::is_compact`]), drawn as iOS draws its own. The
//! desktop's row is the framework's ([`super::slider`]), which hands over to this one on a phone, so every caller of
//! `widgets::slider` and its relatives gets the right one.
//!
//! The whole row is the grab zone (a finger's width is more than the track's); the value follows the finger's
//! movement rather than jumping to it, and a tap doesn't change it (as in Lightroom's mobile app and iOS's own
//! sliders). A drag that sets off mostly up or down scrolls what holds the slider. Double-tap the row to reset it,
//! tap the value to type one (Return or a tap elsewhere applies it, Esc keeps the old one), drag the value sideways
//! to scrub it.

use egui::{Align2, Color32, Rect, Response, Sense, Stroke, Ui, pos2, vec2};
use lightcraft_develop::{ControlSpec, KelvinScale};

use super::slider::{Row, SliderOut};
use super::{lerp, nudged, register, shown_value, side_pad, take_escape, track_stops, typed_value};
use crate::theme::Tokens;

/// A slider row's height on a phone: the label and value, and the track under them.
pub const TOUCH_SLIDER_ROW_H: f32 = 46.0;

/// Pointer travel (points, sideways from the press) that turns a press on a slider's value into a
/// scrub rather than a tap that types a value.
const SCRUB_START: f32 = 3.0;

/// A typed value's draft: its text, the frames its field has been shown for, and whether the press that opened it is
/// still held.
type Draft = (String, u8, bool);

/// Where one row's parts are and what it edits.
struct Geometry<'a> {
    spec: &'a ControlSpec,
    value: f64,
    enabled: bool,
    kelvin: KelvinScale,
    id: egui::Id,
    track: Rect,
    /// The value's text at the end of the caption line.
    readout: Rect,
}

impl Geometry<'_> {
    /// value to track position: linear, except for the Kelvin temperature ([`ControlSpec::position_on`])
    fn to_x(&self, value: f64) -> f32 {
        self.track.left() + self.position(value) as f32 * self.track.width()
    }

    fn position(&self, value: f64) -> f64 {
        self.spec.position_on(value, self.kelvin)
    }

    /// The value at `position` (0..1) of the track, on the control's steps.
    fn value_at(&self, position: f64) -> f64 {
        let step = self.spec.step.max(1e-9);
        ((self.spec.value_at_on(position, self.kelvin) / step).round() * step).clamp(self.spec.min, self.spec.max)
    }

    fn field(&self) -> String {
        format!("sliderField:{}", self.spec.id)
    }

    fn typing_id(&self) -> egui::Id {
        self.id.with("typing")
    }

    fn scrub_id(&self) -> egui::Id {
        self.id.with("scrub-pos")
    }

    /// `next` as a whole change in one go (typed, a key, a nudge): one undo step.
    fn whole(&self, out: &mut SliderOut, next: f64) {
        if (next - self.value).abs() > 1e-12 {
            out.value = Some(next);
            out.drag_started = true;
            out.drag_stopped = true;
        }
    }

    /// Drops the draft and its field's focus.
    fn drop_draft(&self, ui: &Ui) {
        ui.data_mut(|m| m.remove::<Draft>(self.typing_id()));
        ui.memory_mut(|m| m.surrender_focus(crate::text_field::id(&self.field())));
    }
}

/// The phone's row for `row`, heard as `spoken` (already translated) when given.
pub(super) fn show(ui: &mut Ui, row: &Row<'_>, spoken: Option<&str>, kelvin: KelvinScale) -> SliderOut {
    let t = Tokens::get(ui.ctx());
    let (spec, value) = (row.spec, row.value);
    let enabled = row.enabled && ui.is_enabled();
    let (_, area) = ui.allocate_space(vec2(ui.available_width(), TOUCH_SLIDER_ROW_H));
    if super::measuring(ui) {
        return SliderOut::default();
    }
    let (pad_l, pad_r) = side_pad(ui.ctx());
    let caption = Rect::from_min_size(pos2(area.left() + pad_l, area.top() + 4.0), vec2(area.width() - pad_l - pad_r, 18.0));
    let g = Geometry {
        spec,
        value,
        enabled,
        kelvin,
        id: ui.scope_id().with(("lc-touch-slider", spec.id, row.salt)),
        track: Rect::from_min_max(pos2(area.left() + pad_l, area.top() + 25.0), pos2(area.right() - pad_r, area.top() + 43.0)),
        readout: Rect::from_min_max(pos2(caption.right() - 64.0, caption.top()), caption.max),
    };
    let sense = |on: Sense| if enabled { on } else { Sense::hover() };
    let resp = ui.interact(area, g.id, sense(Sense::click_and_drag()));
    // screen readers: a slider named after its control, with its value
    let label = crate::i18n::tr(row.label.unwrap_or(spec.label));
    let name = spoken.unwrap_or(label);
    describe(&g, &resp, name);
    register(ui, format!("sliderLabel:{}", spec.id), caption);
    register(ui, format!("slider:{}", spec.id), g.track);
    // the value: tap it to type an exact one, drag it sideways to scrub (over the row, so it takes the tap)
    let value_resp = ui.interact(g.readout, g.id.with("value"), sense(Sense::click_and_drag()));
    super::announce(&value_resp, crate::i18n::tr_format!("{name} value", name = name));
    register(ui, format!("sliderValue:{}", spec.id), g.readout);

    // Keep the short focus-acquisition guard, but let an explicit Return/Escape end the edit.
    let mut typing: Option<Draft> = ui.data(|m| m.get_temp(g.typing_id()));
    // A scrub: the unrounded track position (0..1) it has reached, so a slow drag adds up instead
    // of rounding back to the same step every frame.
    let mut scrub: Option<f64> = if value_resp.dragged() || value_resp.drag_stopped() { ui.data(|m| m.get_temp(g.scrub_id())) } else { None };
    let scrub_started = begin_scrub(ui, &g, &value_resp, &mut scrub, &mut typing);
    if scrub.is_none() {
        ui.data_mut(|m| m.remove::<f64>(g.scrub_id()));
    }
    open_typing(ui, &g, &value_resp, &mut typing);

    let mut out = SliderOut::default();
    if let Some(position) = scrub {
        scrub_value(ui, &g, &value_resp, position, scrub_started, &mut out);
    } else if let Some(draft) = typing.take() {
        typing = edit_value(ui, &t, &g, draft, &mut out);
    } else if resp.double_clicked() {
        out.reset = true;
        out.value = Some(spec.default);
        crate::haptics::tap(ui.ctx(), crate::haptics::Haptic::Light);
    } else {
        slide(ui, &g, &resp, &mut out);
        nudge(ui, &g, &resp, area, &mut out);
        side_scroll(ui, &g, area, &mut out);
    }

    let shown = out.value.unwrap_or(value);
    let ink = if enabled { t.text_label } else { t.text_disabled };
    let font = t.font(15.0);
    ui.painter().text(caption.left_center(), Align2::LEFT_CENTER, label, font.clone(), ink);
    if typing.is_none() {
        ui.painter().text(caption.right_center(), Align2::RIGHT_CENTER, shown_value(spec, shown), font, ink);
    }
    // (the thumb turns into a lens of glass while the finger slides it)
    let held = resp.dragged() && ui.data(|d| d.get_temp::<TouchDrag>(g.id.with("touch-drag"))) == Some(TouchDrag::Slide);
    let lens = crate::glass::spring(ui.ctx(), g.id.with("lens"), if held { 1.0 } else { 0.0 }, 0.3, 0.7).max(0.0);
    paint(ui, &g, &t, shown, lens);
    out
}

/// The slider's name, range, step and value as shown ("+0.50", "5600") for a screen reader.
fn describe(g: &Geometry<'_>, resp: &Response, name: &str) {
    resp.widget_info(|| egui::WidgetInfo::slider(g.enabled, g.value, name));
    let (spec, shown) = (g.spec, shown_value(g.spec, g.value));
    resp.ctx.accesskit_node_builder(resp.id, |node| {
        node.set_min_numeric_value(spec.min);
        node.set_max_numeric_value(spec.max);
        node.set_numeric_value_step(spec.step);
        node.set_value(shown);
        if g.enabled {
            node.add_action(egui::accesskit::Action::Increment);
            node.add_action(egui::accesskit::Action::Decrement);
        }
    });
}

/// A press on the value that moves sideways scrubs: the edit the press opened is dropped. True on the frame it starts.
fn begin_scrub(ui: &Ui, g: &Geometry<'_>, value_resp: &Response, scrub: &mut Option<f64>, typing: &mut Option<Draft>) -> bool {
    if !g.enabled || scrub.is_some() || !value_resp.dragged() {
        return false;
    }
    let (Some(origin), Some(p)) = ui.input(|i| (i.pointer.press_origin(), i.pointer.interact_pos())) else { return false };
    if (p.x - origin.x).abs() < SCRUB_START {
        return false;
    }
    *typing = None;
    g.drop_draft(ui);
    // the travel so far counts, so the value doesn't lag the finger by the start distance
    *scrub = Some((g.position(g.value) + f64::from((p.x - origin.x) / g.track.width()) * pace(ui)).clamp(0.0, 1.0));
    true
}

/// A tenth of the movement with Shift held, else all of it.
fn pace(ui: &Ui) -> f64 {
    if ui.input(|i| i.modifiers.shift) { 0.1 } else { 1.0 }
}

/// Opens the value's field on the primary press before fast typing; keeps the readout's tap as an activation. A
/// release over the value keeps the field the press opened, however long it was held; one elsewhere cancels it.
fn open_typing(ui: &Ui, g: &Geometry<'_>, value_resp: &Response, typing: &mut Option<Draft>) {
    let pressed = value_resp.is_pointer_button_down_on() && ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary));
    if g.enabled && typing.is_none() && (value_resp.clicked() || pressed) {
        *typing = Some((shown_value(g.spec, g.value).trim_start_matches('+').to_string(), 0, pressed));
    }
    let released = ui.input(|i| i.pointer.button_released(egui::PointerButton::Primary));
    let over = ui.input(|i| i.pointer.interact_pos()).is_some_and(|p| g.readout.contains(p));
    if released && !over && typing.as_ref().is_some_and(|(_, _, held)| *held) && !value_resp.clicked() {
        *typing = None;
        g.drop_draft(ui);
    }
}

/// Scrubbing the value moves it as sliding the thumb would: the finger's sideways travel over the
/// track's width (a tenth with Shift), on the control's steps.
fn scrub_value(ui: &Ui, g: &Geometry<'_>, value_resp: &Response, mut position: f64, started: bool, out: &mut SliderOut) {
    if !started && value_resp.dragged() {
        let dx = ui.input(|i| i.pointer.delta().x);
        position = (position + f64::from(dx / g.track.width()) * pace(ui)).clamp(0.0, 1.0);
    }
    let next = g.value_at(position);
    if (next - g.value).abs() > 1e-12 {
        out.value = Some(next);
    }
    out.drag_started = started;
    if value_resp.drag_stopped() {
        out.drag_stopped = true;
        ui.data_mut(|m| m.remove::<f64>(g.scrub_id()));
    } else {
        ui.data_mut(|m| m.insert_temp(g.scrub_id(), position));
    }
}

/// The value's field while one is typed. Returns the draft while the edit goes on.
fn edit_value(ui: &mut Ui, t: &Tokens, g: &Geometry<'_>, draft: Draft, out: &mut SliderOut) -> Option<Draft> {
    let (mut text, frames, pressed) = draft;
    let released = ui.input(|i| i.pointer.button_released(egui::PointerButton::Primary));
    // Keep the owned opening release focused without restarting its draft or selection.
    // egui gives that release's click to the readout, so the field under it gives up the focus
    // whatever frame it lands on (issue #1362): the field takes it back after drawing too.
    let opening_release = pressed && released;
    let name = g.field();
    if opening_release {
        ui.memory_mut(|m| m.request_focus(crate::text_field::id(&name)));
    }
    let pressed = pressed && !released;
    // a child over the value, so the field never moves the rows around it
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(g.readout).layout(egui::Layout::right_to_left(egui::Align::Center)));
    // the old value is selected when the field takes the focus, so typing replaces it
    let field = crate::text_field::TextField::singleline(&name, &mut text)
        .font(t.font(12.5))
        .horizontal_align(egui::Align::RIGHT)
        .width(g.readout.width())
        .margin(egui::Margin::ZERO)
        .select_on_focus(true)
        .begin_edit(frames == 0)
        .show(&mut child);
    let keep = |frames: u8, text: String| {
        let draft = (text, frames, pressed);
        ui.data_mut(|m| m.insert_temp(g.typing_id(), draft.clone()));
        Some(draft)
    };
    let ended = matches!(field.ending, Some(crate::text_field::Ending::Return | crate::text_field::Ending::Escape));
    if (frames < 2 || opening_release) && !ended {
        field.response.request_focus();
        return keep(frames.saturating_add(1), text);
    }
    if field.ending.is_none() && field.editing && g.enabled {
        return keep(frames, text);
    }
    // Esc (or the slider turning off) keeps the old value; Return or a tap elsewhere applies
    // (that Esc is the field's: the dialog around the slider stays open)
    if field.cancelled() {
        take_escape(ui.ctx());
    } else if g.enabled
        && let Some(next) = typed_value(g.spec, &text)
    {
        g.whole(out, next);
    }
    ui.data_mut(|m| m.remove::<Draft>(g.typing_id()));
    None
}

/// The finger's drag along the row.
fn slide(ui: &mut Ui, g: &Geometry<'_>, resp: &Response, out: &mut SliderOut) {
    let Some((mode, was)) = touch_drag(ui, resp, g.id) else { return };
    if mode == TouchDrag::Slide && was != Some(TouchDrag::Slide) {
        out.drag_started = true;
    }
    if mode == TouchDrag::Scroll && resp.dragged() {
        ui.scroll_with_delta(vec2(0.0, ui.input(|i| i.pointer.delta().y)));
    }
    if resp.drag_stopped() && was == Some(TouchDrag::Slide) {
        out.drag_stopped = true;
    }
    if mode != TouchDrag::Slide || !(resp.dragged() || resp.drag_started()) {
        return;
    }
    // the finger moves the thumb from where it is, by all of its movement (Shift: a tenth); the unrounded
    // position is kept, so a slow drag adds up instead of rounding back to the same step every frame
    let kept_id = g.id.with("fine-pos");
    let dx = ui.input(|i| i.pointer.delta().x);
    let half_step = g.spec.step.max(1e-9) / 2.0;
    let kept = ui.data(|m| m.get_temp::<f64>(kept_id)).filter(|&p| (g.value_at(p) - g.value).abs() < half_step);
    let position = (kept.unwrap_or_else(|| g.position(g.value)) + f64::from(dx / g.track.width()) * pace(ui)).clamp(0.0, 1.0);
    ui.data_mut(|m| m.insert_temp(kept_id, position));
    let next = g.value_at(position);
    if (next - g.value).abs() > 1e-12 {
        out.value = Some(next);
        detent_haptic(ui.ctx(), g.spec, g.value, next);
    }
}

/// The arrow keys on the hovered or focused row, and a screen reader's increment / decrement.
fn nudge(ui: &mut Ui, g: &Geometry<'_>, resp: &Response, area: Rect, out: &mut SliderOut) {
    let (inc, dec) = accessibility_nudge(ui, resp);
    if !g.enabled || out.value.is_some() || !(ui.rect_contains_pointer(area) || resp.has_focus() || inc || dec) {
        return;
    }
    let (up, down, shift) = ui.input_mut(|i| {
        let shift = i.modifiers.shift;
        let m = if shift { egui::Modifiers::SHIFT } else { egui::Modifiers::NONE };
        (i.consume_key(m, egui::Key::ArrowUp), i.consume_key(m, egui::Key::ArrowDown), shift)
    });
    let (up, down) = (up || inc, down || dec);
    if up || down {
        g.whole(out, nudged(g.spec, g.value, if up { 1.0 } else { -1.0 } * if shift { 5.0 } else { 1.0 }));
    }
}

/// A screen reader's increment / decrement (VoiceOver: Ctrl-Option-Up / Down) as `(increment, decrement)`.
fn accessibility_nudge(ui: &Ui, resp: &Response) -> (bool, bool) {
    ui.input(|i| {
        i.events.iter().fold((false, false), |(inc, dec), e| match e {
            egui::Event::AccessKitActionRequest(r) if r.target_node == resp.id.accesskit_id() => {
                (inc || r.action == egui::accesskit::Action::Increment, dec || r.action == egui::accesskit::Action::Decrement)
            }
            _ => (inc, dec),
        })
    })
}

/// Sideways scrolling (a trackpad swipe on an iPad or in a narrow window) adjusts the slider under the pointer: the
/// panel only scrolls vertically, so nothing else wants it. Only a mostly sideways movement counts, so a slightly
/// diagonal swipe that scrolls the panel leaves the sliders it passes alone. Right raises the value.
fn side_scroll(ui: &mut Ui, g: &Geometry<'_>, area: Rect, out: &mut SliderOut) {
    let side_id = g.id.with("side-rem");
    let (dx, dy) = ui.input(|i| (i.smooth_scroll_delta.x, i.smooth_scroll_delta.y));
    if !g.enabled || out.value.is_some() || !ui.rect_contains_pointer(area) || dx.abs() <= dy.abs() {
        ui.data_mut(|m| m.remove::<f32>(side_id));
        return;
    }
    // the vertical part would scroll the panel and move the slider out from under the pointer
    ui.input_mut(|i| i.smooth_scroll_delta = egui::Vec2::ZERO);
    let mut remainder = ui.data(|m| m.get_temp::<f32>(side_id)).unwrap_or(0.0);
    let steps = wheel_nudges(&mut remainder, dx);
    ui.data_mut(|m| m.insert_temp(side_id, remainder));
    if steps != 0.0 {
        g.whole(out, nudged(g.spec, g.value, steps));
    }
}

/// Convert wheel movement to bounded slider steps, keeping sub-notch trackpad movement between
/// frames without amplifying a single large event. One mouse-wheel notch
/// ([`crate::theme::WHEEL_LINE_POINTS`]) is one step.
fn wheel_nudges(remainder: &mut f32, delta: f32) -> f64 {
    const POINTS_PER_STEP: f32 = crate::theme::WHEEL_LINE_POINTS;
    let total = (*remainder + delta).clamp(-10.0 * POINTS_PER_STEP, 10.0 * POINTS_PER_STEP);
    let steps = (total / POINTS_PER_STEP).trunc();
    *remainder = total - steps * POINTS_PER_STEP;
    f64::from(steps)
}

/// A touch slider drawn as iOS 26 draws its own: a 6 pt track, filled with the accent colour from
/// where the control's default is to the thumb (so an edited slider shows how far it went, and a
/// centred one fills outward from its middle), and a white capsule thumb with a soft shadow that
/// swells into a lens of glass while it is held (`lens`, 0–1). Gradient tracks (temperature,
/// hue…) keep their colours.
fn paint(ui: &Ui, g: &Geometry<'_>, t: &Tokens, value: f64, lens: f32) {
    let (rect, enabled) = (g.track, g.enabled);
    let (thumb_x, from_x) = (g.to_x(value), g.to_x(g.spec.default));
    let p = ui.painter();
    let y = rect.center().y;
    const HALF: f32 = 3.0;
    if let Some(stops) = track_stops(&g.spec.track) {
        let n = stops.len().max(2) - 1;
        let steps = 48;
        for i in 0..steps {
            let (a, b) = (i as f32 / steps as f32, (i + 1) as f32 / steps as f32);
            let seg = (a * n as f32).floor() as usize;
            let local = a * n as f32 - seg as f32;
            let c = lerp(stops[seg.min(n)], stops[(seg + 1).min(n)], local);
            let (x0, x1) = (rect.left() + rect.width() * a, rect.left() + rect.width() * b);
            let r = egui::CornerRadius {
                nw: if i == 0 { 3 } else { 0 },
                sw: if i == 0 { 3 } else { 0 },
                ne: if i + 1 == steps { 3 } else { 0 },
                se: if i + 1 == steps { 3 } else { 0 },
            };
            p.rect_filled(Rect::from_min_max(pos2(x0, y - HALF), pos2(x1 + 0.5, y + HALF)), r, c);
        }
    } else {
        p.rect_filled(Rect::from_min_max(pos2(rect.left(), y - HALF), pos2(rect.right(), y + HALF)), HALF, t.track);
        let (a, b) = (from_x.min(thumb_x), from_x.max(thumb_x));
        if enabled && b - a > 0.5 {
            p.rect_filled(Rect::from_min_max(pos2(a, y - HALF), pos2(b, y + HALF)), HALF, t.accent);
        }
    }
    // (a capsule wider than it is tall; at the ends of the track it stays clear of the panel's edge)
    let size = vec2(38.0, 24.0) * (1.0 + 0.35 * lens);
    let c = pos2(thumb_x.min(rect.right() - 8.0).max(rect.left() + 8.0).min(rect.right()), y);
    let thumb = Rect::from_center_size(c, size);
    let dark = Tokens::is_dark(ui.ctx());
    if lens > 0.01 {
        crate::glass::paint(p, thumb, size.y / 2.0, None, 0.4 * lens);
        // (the glass clears as it swells: what's left of the white thumb fades)
        p.rect_filled(thumb, size.y / 2.0, Color32::from_white_alpha((255.0 * (1.0 - lens).max(0.0)) as u8));
        return;
    }
    p.add(
        egui::epaint::Shadow { offset: [0, 2], blur: 8, spread: 0, color: Color32::from_black_alpha(if dark { 90 } else { 45 }) }
            .as_shape(thumb, size.y / 2.0),
    );
    p.rect_filled(thumb, size.y / 2.0, if enabled { Color32::WHITE } else { t.track });
    if !dark {
        p.rect_stroke(thumb, size.y / 2.0, Stroke::new(0.5, Color32::from_black_alpha(30)), egui::StrokeKind::Outside);
    }
}

/// A tick when a finger's slide lands on the control's default or crosses it (the zero of most
/// sliders, as Lightroom's mobile app does), a light tap on reaching either end of its range.
fn detent_haptic(ctx: &egui::Context, spec: &ControlSpec, from: f64, to: f64) {
    use crate::haptics::{Haptic, tap};
    let half_step = spec.step.max(1e-9) / 2.0;
    let (was_on, on) = ((from - spec.default).abs() < half_step, (to - spec.default).abs() < half_step);
    if on || (!was_on && (from - spec.default).signum() != (to - spec.default).signum()) {
        tap(ctx, Haptic::Selection);
    } else if to <= spec.min || to >= spec.max {
        tap(ctx, Haptic::Light);
    }
}

/// How a finger's drag on a touch slider is taken: undecided for its first few points, then a
/// slide when it went mostly sideways, else a scroll of what holds the slider, as iOS tells them
/// apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TouchDrag {
    Pending,
    Slide,
    Scroll,
}

/// This frame's [`TouchDrag`] for the slider `id` and what it was on the previous frame; `None`
/// when no drag is going on or ending.
fn touch_drag(ui: &Ui, resp: &Response, id: egui::Id) -> Option<(TouchDrag, Option<TouchDrag>)> {
    let key = id.with("touch-drag");
    let was = ui.data(|d| d.get_temp::<TouchDrag>(key));
    if resp.dragged() || resp.drag_started() {
        let mode = match was {
            Some(m) if m != TouchDrag::Pending => m,
            _ => {
                let moved = match (ui.input(|i| i.pointer.press_origin()), resp.interact_pointer_pos()) {
                    (Some(o), Some(p)) => p - o,
                    _ => egui::Vec2::ZERO,
                };
                if moved.length() < 8.0 {
                    TouchDrag::Pending
                } else if moved.x.abs() >= moved.y.abs() {
                    TouchDrag::Slide
                } else {
                    TouchDrag::Scroll
                }
            }
        };
        ui.data_mut(|d| d.insert_temp(key, mode));
        return Some((mode, was));
    }
    if resp.drag_stopped() {
        ui.data_mut(|d| d.remove::<TouchDrag>(key));
        return was.map(|m| (m, was));
    }
    None
}
