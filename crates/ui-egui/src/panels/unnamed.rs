//! The unnamed faces in the People view: each person nobody has named as one cropped picture of their best face, with
//! how many faces they have on it (once recognition, or the face finder here or on the sync server, has grouped them).
//! Click people to select them (Shift-click selects a range), type a name in the bar above, press Enter: all their faces
//! are named at once, in one undo step. A person the named ones recognise carries the name they suggest; clicking that
//! name accepts it for all their faces.
//!
//! The engine does the looking (`faces.unnamed`) and the naming (`faces.nameFaces`); this draws and selects.

use std::sync::Arc;

use craft::ui::buttons::Button;
use craft::ui::contract::{Props, Show};

use egui::{Align2, Color32, Rect, RichText, Stroke, StrokeKind, pos2, vec2};
use serde_json::{Value, json};

use crate::LightcraftApp;
use crate::theme::Tokens;
use craft::theme::TypeRole;

/// One unnamed face: which photo and region, the box to show it by, and a suggested name.
#[derive(Clone, Debug, PartialEq)]
pub struct UnnamedFace {
    pub photo: u64,
    pub index: usize,
    pub view: lightcraft_geom::Rect,
    pub suggestion: Option<String>,
    /// The faces of one person share it (`None`: a person of their own).
    pub group: Option<u64>,
}

/// What `faces.unnamed` said.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Unnamed {
    /// Unnamed faces in the photos the view shows (more than are listed when the list was cut).
    pub total: usize,
    pub faces: Vec<UnnamedFace>,
    /// Each person's faces in `faces`, best first: what one picture stands for.
    pub people: Vec<std::ops::Range<usize>>,
    /// Some faces are grouped into people.
    pub ordered: bool,
    /// Recognition is running.
    pub ready: bool,
    /// The faces are being put in order; until that is done they are in the last finished order.
    pub ordering: bool,
}

impl Unnamed {
    /// The faces are being put in order for the first time: shown now, every one of them would move when that is done.
    pub fn is_waiting(&self) -> bool {
        self.ordering && !self.ordered && !self.faces.is_empty()
    }
}

fn rect_of(v: &Value) -> Option<lightcraft_geom::Rect> {
    Some(lightcraft_geom::Rect { x0: v["x0"].as_f64()?, y0: v["y0"].as_f64()?, x1: v["x1"].as_f64()?, y1: v["y1"].as_f64()? })
}

fn face_of(v: &Value) -> Option<UnnamedFace> {
    Some(UnnamedFace {
        photo: v["photo"].as_u64()?,
        index: usize::try_from(v["index"].as_u64()?).ok()?,
        view: rect_of(&v["view"]).or_else(|| rect_of(&v["rect"]))?,
        suggestion: v["suggestion"]["name"].as_str().map(str::to_string),
        group: v["group"].as_u64(),
    })
}

/// The runs of `faces` that are one person (listed together, as the engine lists them).
fn people_of(faces: &[UnnamedFace]) -> Vec<std::ops::Range<usize>> {
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    for (i, f) in faces.iter().enumerate() {
        match out.last_mut() {
            Some(run) if f.group.is_some() && faces.get(run.start).and_then(|g| g.group) == f.group => run.end = i + 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

/// The engine's answer as a list (anything that does not make sense is left out).
pub fn parse(v: &Value) -> Unnamed {
    let faces: Vec<UnnamedFace> = v["faces"].as_array().map(|a| a.iter().filter_map(face_of).collect()).unwrap_or_default();
    Unnamed {
        total: v["total"].as_u64().map_or(0, |n| usize::try_from(n).unwrap_or(0)),
        people: people_of(&faces),
        faces,
        ordered: v["ordered"] == true,
        ready: v["ready"] == true,
        ordering: v["ordering"] == true,
    }
}

/// While the scan runs, the list is asked for again at most this often (seconds): every answer starts putting the faces in
/// order again.
const SCAN_REFRESH: f64 = 10.0;
/// The same for what the face finder or the sync server found, since grouping compares many faces.
const VISION_REFRESH: f64 = 3.0;

/// What there was to know when the list was asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Asked {
    /// The catalog's revision, and the part of it that was not the scan adding the faces it found.
    revision: u64,
    edits: u64,
    /// How many faces the scan has learned, and whether it is still at it.
    indexed: u64,
    scanning: bool,
    /// What the face finder and the sync server know: the server's people, and the faces found here.
    vision: (u64, usize),
    /// What the view shows ([`crate::Caches::people_scope`], hashed): another one is another list.
    scope: u64,
    /// How many times the engine finished putting the faces in order.
    orders_done: u64,
    /// How many of the orders that come in next are shown at once, even while the scan holds the list back: two after an
    /// edit (or when there was no list yet), since the first may be a run that was going before the edit and the next
    /// the one that includes it; one less for each that came in.
    after_edit: u8,
    at: f64,
}

impl Asked {
    pub fn now(app: &mut LightcraftApp, at: f64) -> Asked {
        use std::hash::{Hash, Hasher};
        let revision = app.session.catalog.revision;
        let mut scope = std::collections::hash_map::DefaultHasher::new();
        app.caches.people_scope(&app.session).hash(&mut scope);
        Asked {
            revision,
            edits: revision.wrapping_sub(app.caches.faces_scan_revisions),
            indexed: app.caches.faces_indexed,
            scanning: app.caches.faces_pending > 0,
            vision: (app.session.vision.people_rev(), app.session.vision.faces_found()),
            scope: scope.finish(),
            orders_done: app.caches.faces_orders_done,
            after_edit: 0,
            at,
        }
    }

    /// What [`Asked::after_edit`] is for this ask (made `self`), given the one before it and whether an order is on its way.
    fn shown_at_once(&self, before: Option<&Asked>, ordering: bool) -> u8 {
        match before {
            _ if !ordering => 0,
            Some(then) if then.edits == self.edits && then.scope == self.scope => {
                if then.orders_done != self.orders_done {
                    then.after_edit.saturating_sub(1)
                } else {
                    0
                }
            }
            _ => 2,
        }
    }

    /// Whether `list`, asked for then, is to be asked for again `now`: at once after an edit, and when the order came in.
    /// What the scan finds waits for [`SCAN_REFRESH`], unless there are no faces on screen yet; an order that comes in
    /// meanwhile waits with it, since asking would start the next one and the scan would have one going all the time.
    /// What the face finder or the server found waits for [`VISION_REFRESH`].
    fn is_out_of_date(&self, list: &Unnamed, now: &Asked) -> bool {
        let scan_found = self.revision != now.revision || self.indexed != now.indexed;
        if self.edits != now.edits || self.scope != now.scope || (self.after_edit > 0 && self.orders_done != now.orders_done) {
            true
        } else if scan_found && now.scanning && !list.faces.is_empty() && !list.is_waiting() {
            now.at - self.at >= SCAN_REFRESH
        } else {
            scan_found || self.orders_done != now.orders_done || (self.vision != now.vision && now.at - self.at >= VISION_REFRESH)
        }
    }
}

/// The unnamed faces in the photos the view shows (its source and filter bar), asked for again only when something changed
/// ([`Asked::is_out_of_date`]). The question never waits for the faces to be put in order: the last finished order is shown
/// until the next one comes in.
pub fn faces(app: &mut LightcraftApp, now: f64) -> Arc<Unnamed> {
    let mut asked = Asked::now(&mut *app, now);
    if let Some((then, list)) = &app.caches.unnamed
        && !then.is_out_of_date(list, &asked)
    {
        return list.clone();
    }
    let v = app.session.execute("faces.unnamed", &json!({"scope": "view", "wait": false})).unwrap_or(Value::Null);
    let list = Arc::new(parse(&v));
    // only while an order is on its way is there one to be shown at once
    asked.after_edit = asked.shown_at_once(app.caches.unnamed.as_ref().map(|(then, _)| then), list.ordering);
    if list.ordering {
        // look for the result from the next frame on, not when the scan would next look for work
        app.caches.faces_ordering = true;
        app.caches.faces_next_pump = 0.0;
    }
    // what was selected and has since been named (or removed) is no longer selected
    let present: std::collections::HashSet<(u64, usize)> = list.faces.iter().map(|f| (f.photo, f.index)).collect();
    app.ui.unnamed_selected.retain(|k| present.contains(k));
    app.caches.unnamed = Some((asked, list.clone()));
    list
}

/// The faces of person number `i` of `list`, as (photo, region).
fn faces_of(list: &Unnamed, i: usize) -> Vec<(u64, usize)> {
    list.people.get(i).and_then(|run| list.faces.get(run.clone())).unwrap_or_default().iter().map(|f| (f.photo, f.index)).collect()
}

/// A click on person number `i` of `list`: select their faces (or deselect them), or with Shift every person from the
/// last one clicked.
fn click(app: &mut LightcraftApp, list: &Unnamed, i: usize, shift: bool) {
    match app.ui.unnamed_anchor.filter(|_| shift) {
        Some(a) => {
            for k in a.min(i)..=a.max(i) {
                app.ui.unnamed_selected.extend(faces_of(list, k));
            }
        }
        None => {
            let faces = faces_of(list, i);
            if faces.iter().all(|k| app.ui.unnamed_selected.contains(k)) {
                for k in &faces {
                    app.ui.unnamed_selected.remove(k);
                }
            } else {
                app.ui.unnamed_selected.extend(faces);
            }
            app.ui.unnamed_anchor = Some(i);
        }
    }
    // typing goes to the name box at once
    app.ui.unnamed_focus = !app.ui.unnamed_selected.is_empty();
}

/// Name `faces` (photo, region) `name`, as one undo step.
fn name(app: &mut LightcraftApp, faces: &[(u64, usize)], name: &str) {
    let list: Vec<Value> = faces.iter().map(|(photo, index)| json!({"photo": photo, "index": index})).collect();
    let _ = app.run("faces.nameFaces", json!({"faces": list, "name": name}));
}

/// The bar above the faces while some are selected: how many, a box to name them all, and the people already named.
pub fn naming_bar(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    if app.ui.unnamed_selected.is_empty() {
        app.ui.unnamed_name.clear();
        return;
    }
    let t = Tokens::get(ui.ctx());
    let selected: Vec<(u64, usize)> = {
        let mut v: Vec<_> = app.ui.unnamed_selected.iter().copied().collect();
        v.sort_unstable();
        v
    };
    // the name the named faces suggest, when every selected face has the same one
    let suggested: Option<String> = {
        let list = app.caches.unnamed.as_ref().map(|c| c.1.clone());
        list.and_then(|l| {
            let names: std::collections::BTreeSet<Option<&str>> =
                l.faces.iter().filter(|f| app.ui.unnamed_selected.contains(&(f.photo, f.index))).map(|f| f.suggestion.as_deref()).collect();
            (names.len() == 1).then(|| names.into_iter().next().flatten().map(str::to_string)).flatten()
        })
    };
    let mut submit: Option<String> = None;
    let mut clear = false;
    // Measuring must not publish targets or apply an action before the real pass.
    let real = !ui.is_sizing_pass() && !craft::ui::runtime::measure::active(ui.ctx());
    ui.horizontal(|ui| {
        ui.add_space(super::people::PAD - 4.0);
        let n = selected.len();
        ui.label(RichText::new(if n == 1 { "1 face selected".to_string() } else { format!("{n} faces selected") }).color(t.text));
        let hint = suggested.clone().unwrap_or_else(|| "Name…".to_string());
        let field = crate::text_field::TextField::singleline("field:unnamedName", &mut app.ui.unnamed_name).hint(hint).width(240.0).show(ui);
        let edit = &field.response;
        if std::mem::take(&mut app.ui.unnamed_focus) {
            crate::text_field::focus_id(ui.ctx(), edit.id);
        }
        let typed = app.ui.unnamed_name.trim().to_string();
        let chosen = if typed.is_empty() { suggested.clone().unwrap_or_default() } else { typed.clone() };
        if field.ending == Some(crate::text_field::Ending::Return) && !chosen.is_empty() {
            submit = Some(chosen.clone());
        }
        let label = if n == 1 { "Name face".to_string() } else { format!("Name {n} faces") };
        let b = Button::new(label).id_salt("unnamed:name").enabled(!chosen.is_empty()).show(ui);
        if real {
            crate::widgets::register_response("unnamed:name", b.response.rect, &b.response);
        }
        if real && b.clicked() {
            submit = Some(chosen);
        }
        let c = Button::new(crate::i18n::tr("Clear")).id_salt("unnamed:clear").variant(craft::theme::Variant::GHOST).show(ui);
        if real {
            crate::widgets::register_response("unnamed:clear", c.response.rect, &c.response);
        }
        clear = real && (c.clicked() || field.cancelled());
    });
    // the people already named, matching what is typed (a click names the faces)
    let typed = app.ui.unnamed_name.trim().to_lowercase();
    if !typed.is_empty() {
        let people = app.caches.person_names(&app.session.catalog);
        let matching: Vec<&String> = people.iter().filter(|p| p.to_lowercase().starts_with(&typed) && p.to_lowercase() != typed).take(6).collect();
        if !matching.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(super::people::PAD - 4.0);
                for p in matching {
                    let b = Button::new(p.clone()).id_salt(("unnamed-pick", p)).variant(craft::theme::Variant::GHOST).show(ui);
                    if real {
                        crate::widgets::register_response(format!("unnamed:pick:{p}"), b.response.rect, &b.response);
                    }
                    if real && b.clicked() {
                        submit = Some(p.clone());
                    }
                }
            });
        }
    }
    if let Some(who) = submit {
        name(app, &selected, &who);
        app.ui.unnamed_selected.clear();
        app.ui.unnamed_name.clear();
        app.ui.unnamed_anchor = None;
    } else if clear {
        app.ui.unnamed_selected.clear();
        app.ui.unnamed_name.clear();
        app.ui.unnamed_anchor = None;
    }
}

/// The heading of the section, at `at`, and what it says about where the faces come from.
pub fn section_header(app: &mut LightcraftApp, ui: &mut egui::Ui, list: &Unnamed, at: egui::Pos2, right: f32) {
    let t = Tokens::get(ui.ctx());
    let real = !ui.is_sizing_pass() && !craft::ui::runtime::measure::active(ui.ctx());
    let waiting = list.is_waiting();
    let count = if list.total > list.faces.len() && !waiting { format!("{} of {}", list.faces.len(), list.total) } else { list.total.to_string() };
    let p = ui.painter();
    p.text(at, Align2::LEFT_CENTER, "Unnamed faces", Tokens::role(ui, TypeRole::Heading), t.text);
    p.text(pos2(right, at.y), Align2::RIGHT_CENTER, count, Tokens::role(ui, TypeRole::Body), t.text_dim);
    let sub = if !list.ready && list.faces.is_empty() {
        "Turn on face recognition in Settings to find the faces in your photos.".to_string()
    } else if list.faces.is_empty() && app.caches.faces_pending > 0 {
        format!("Looking through your photos… {} left", app.caches.faces_pending)
    } else if list.faces.is_empty() {
        "No unnamed faces. Faces found in your photos appear here until you name them.".to_string()
    } else if waiting {
        crate::i18n::tr("Putting the faces in order…").to_string()
    } else if list.ordered {
        "Each person's faces are shown as one picture. Click to select, Shift-click for a range, then type a name.".to_string()
    } else {
        "Click faces to select them, Shift-click for a range, then type a name.".to_string()
    };
    let select_all = (!list.faces.is_empty() && !waiting).then(|| Rect::from_min_size(pos2(right - 130.0, at.y + 12.0), vec2(130.0, 22.0)));
    let font = Tokens::role(ui, TypeRole::Body);
    let status_right = select_all.map_or(right, |r| r.left() - craft::ui::runtime::env::Env::of(ui).tokens.space.gap.inline).max(at.x);
    let status = super::people::fit(p, &sub, font.clone(), status_right - at.x);
    let clip = Rect::from_min_max(pos2(at.x, p.clip_rect().top()), pos2(status_right, p.clip_rect().bottom()));
    let line = p.with_clip_rect(clip).text(pos2(at.x, at.y + 24.0), Align2::LEFT_CENTER, &status, font, t.text_dim);
    if real {
        // the line is painted: this puts what it says in the accessibility tree
        let response = ui.interact(line.intersect(clip), ui.scope_id().with("unnamed-status"), egui::Sense::hover());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, &sub));
        if status != sub {
            response.on_hover_text(&sub);
        }
    }
    if !list.ready && list.faces.is_empty() {
        let r = Rect::from_min_size(pos2(at.x, at.y + 38.0), vec2(120.0, 22.0));
        let b = Button::new(crate::i18n::tr("Open Settings")).id_salt("unnamed:openSettings").show_at(ui, r);
        if real {
            crate::widgets::register_response("unnamed:openSettings", b.response.rect, &b.response);
        }
        if real && b.clicked() {
            let _ = app.run("app.settings", json!({"tab": "faces"}));
        }
    } else if let Some(r) = select_all {
        let all = app.ui.unnamed_selected.len() == list.faces.len();
        let b = Button::new(crate::i18n::tr(if all { "Select none" } else { "Select all" }))
            .id_salt("unnamed:selectAll")
            .variant(craft::theme::Variant::GHOST)
            .show_at(ui, r);
        if real {
            crate::widgets::register_response("unnamed:selectAll", b.response.rect, &b.response);
        }
        if real && b.clicked() {
            app.ui.unnamed_selected.clear();
            if !all {
                app.ui.unnamed_selected.extend(list.faces.iter().map(|f| (f.photo, f.index)));
                app.ui.unnamed_focus = true;
            }
        }
    }
}

/// One person's tile, number `i` of `list`: their best face, and how many faces they have.
pub fn tile(app: &mut LightcraftApp, ui: &mut egui::Ui, list: &Unnamed, i: usize, r: Rect, ppp: f32) {
    let t = Tokens::get(ui.ctx());
    let run = list.people.get(i).and_then(|run| list.faces.get(run.clone())).unwrap_or_default();
    let Some(f) = run.first() else { return };
    let faces = faces_of(list, i);
    let selected = faces.iter().all(|k| app.ui.unnamed_selected.contains(k));
    // the name the person's faces suggest (the best one that has one)
    let suggestion = run.iter().find_map(|f| f.suggestion.clone());
    let host = super::detail::host::target(
        ui,
        ("unnamed-face", f.photo, f.index),
        r,
        super::detail::host::Target::new(crate::i18n::tr("Unnamed face")).selected(selected),
    );
    let real = super::detail::host::live(ui);
    if real {
        crate::widgets::register_response(format!("unnamed-face:{}:{}", f.photo, f.index), r, &host);
    }
    // a suggested name along the bottom: a click accepts it for all their faces (added after the tile, so it wins there)
    let strip = Rect::from_min_max(pos2(r.left(), r.bottom() - 20.0), r.right_bottom());
    let accept = suggestion.as_ref().map(|who| {
        let says = if faces.len() == 1 { format!("Name this face {who}") } else { format!("Name these {} faces {who}", faces.len()) };
        super::detail::host::target(ui, ("unnamed-accept", f.photo, f.index), strip, super::detail::host::Target::new(says.clone()).tooltip(says))
    });
    if real && let Some(a) = &accept {
        crate::widgets::register_response(format!("unnamed-accept:{}:{}", f.photo, f.index), strip, a);
    }
    let hovered = host.hovered() || accept.as_ref().is_some_and(|a| a.hovered());
    let p = ui.painter();
    p.rect_filled(r, 3.0, t.canvas);
    if let Some(job) = app.session.face_job(lightcraft_catalog::PhotoId(f.photo), f.view, (r.width() * ppp).ceil() as usize)
        && let Some(tex) = app.renderer.variant(job)
    {
        p.image(tex.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
    }
    if selected {
        p.rect_filled(r, 3.0, Color32::from_rgba_unmultiplied(70, 130, 255, 55));
        p.rect_stroke(r, 3.0, Stroke::new(2.0, Color32::from_rgb(110, 160, 255)), StrokeKind::Inside);
        // a check at the top left
        let c = pos2(r.left() + 13.0, r.top() + 13.0);
        p.circle_filled(c, 9.0, Color32::from_rgb(70, 130, 255));
        p.line_segment([pos2(c.x - 4.0, c.y), pos2(c.x - 1.0, c.y + 3.5)], Stroke::new(1.8, Color32::WHITE));
        p.line_segment([pos2(c.x - 1.0, c.y + 3.5), pos2(c.x + 4.5, c.y - 3.5)], Stroke::new(1.8, Color32::WHITE));
    } else if hovered {
        p.rect_stroke(r, 3.0, Stroke::new(1.0, Color32::WHITE), StrokeKind::Inside);
    }
    // how many faces stand behind the picture, at the top right
    if run.len() > 1 {
        let g = p.layout_no_wrap(run.len().to_string(), Tokens::role(ui, TypeRole::Caption), Color32::WHITE);
        let pill = Rect::from_min_size(pos2(r.right() - g.size().x - 14.0, r.top() + 5.0), g.size() + vec2(10.0, 6.0));
        p.rect_filled(pill, 4.0, Color32::from_black_alpha(175));
        p.galley(pill.min + vec2(5.0, 3.0), g, Color32::WHITE);
    }
    if let Some(name) = &suggestion {
        p.rect_filled(strip, 0.0, Color32::from_black_alpha(165));
        let label = super::people::fit(p, name, Tokens::role(ui, TypeRole::Caption), r.width() - 18.0);
        p.text(
            pos2(r.left() + 5.0, strip.center().y),
            Align2::LEFT_CENTER,
            format!("{label}?"),
            Tokens::role(ui, TypeRole::Caption),
            Color32::from_gray(225),
        );
    }
    if let (Some(a), Some(who)) = (&accept, &suggestion)
        && a.clicked()
    {
        name(app, &faces, who);
        return;
    }
    // a double click opens the photo, as in the grid; its second click must not undo the first one's selection
    if host.double_clicked() {
        let _ = app.run("library.select", json!({"ids": [f.photo], "active": f.photo}));
        let _ = app.run("view.detail", json!({}));
        // Escape comes back to the faces
        app.ui.person_from = Some((None, f.photo));
    } else if host.clicked() {
        let shift = ui.input(|i| i.modifiers.shift);
        click(app, list, i, shift);
    }
}

#[cfg(test)]
#[path = "unnamed_faces_port_tests.rs"]
mod unnamed_faces_port_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::single_range_in_vec_init)] // one person, whose faces are the first one alone
    fn the_list_is_asked_for_again_at_once_after_an_edit_and_now_and_then_while_the_scan_finds_faces() {
        let face =
            UnnamedFace { photo: 1, index: 0, view: lightcraft_geom::Rect { x0: 0.1, y0: 0.1, x1: 0.3, y1: 0.4 }, suggestion: None, group: None };
        let list = Unnamed { total: 1, faces: vec![face], people: vec![0..1], ordered: true, ready: true, ordering: true };
        let then = Asked { revision: 5, edits: 5, indexed: 10, scanning: true, vision: (1, 4), scope: 7, orders_done: 1, after_edit: 0, at: 100.0 };
        let soon = Asked { at: 100.1, ..then };
        assert!(!then.is_out_of_date(&list, &soon), "nothing changed");
        assert!(then.is_out_of_date(&list, &Asked { orders_done: 2, ..soon }), "the order came in");
        // the scan added a face to the catalog and learned it
        let found = Asked { revision: 6, indexed: 11, ..soon };
        assert!(!then.is_out_of_date(&list, &found));
        assert!(!then.is_out_of_date(&list, &Asked { orders_done: 2, ..found }), "an order that came in meanwhile waits too");
        assert!(then.is_out_of_date(&list, &Asked { at: then.at + SCAN_REFRESH, ..found }));
        assert!(then.is_out_of_date(&list, &Asked { scanning: false, ..found }), "the scan is done");
        // the face finder or the server found people: looked at every few seconds, and with the scan while that runs
        let idle = Asked { scanning: false, ..then };
        let grouped = Asked { vision: (2, 5), ..idle };
        assert!(!idle.is_out_of_date(&list, &Asked { at: then.at + 0.1, ..grouped }));
        assert!(idle.is_out_of_date(&list, &Asked { at: then.at + VISION_REFRESH, ..grouped }));
        assert!(!then.is_out_of_date(&list, &Asked { at: then.at + VISION_REFRESH, vision: (2, 5), ..found }));
        // someone named a face meanwhile
        let edited = Asked { revision: 7, edits: 6, ..found };
        assert_eq!(edited.shown_at_once(Some(&then), true), 2);
        assert_eq!(edited.shown_at_once(Some(&then), false), 0, "no order is on its way");
        let named = Asked { after_edit: 2, ..edited };
        let scanned = Asked { revision: 8, indexed: 12, ..edited };
        assert!(!named.is_out_of_date(&list, &scanned), "the scan alone still waits");
        // a run was going when the face was named: its order comes in, and the ask for it starts the run that has the name
        let later = Asked { orders_done: 2, ..scanned };
        assert!(named.is_out_of_date(&list, &later), "the order that came in is shown at once");
        let again = Asked { at: 100.5, ..later };
        let second = Asked { after_edit: again.shown_at_once(Some(&named), true), ..again };
        assert_eq!(second.after_edit, 1);
        let last = Asked { revision: 9, indexed: 13, orders_done: 3, ..scanned };
        assert!(second.is_out_of_date(&list, &last), "so is the one that has the name");
        assert_eq!(last.shown_at_once(Some(&second), true), 0, "and then the scan waits again");
        assert!(!then.is_out_of_date(&list, &Asked { orders_done: 2, ..found }), "an ask that was not an edit waits");
        assert!(then.is_out_of_date(&list, &Asked { revision: 7, edits: 6, ..found }));
        // the view shows other photos now
        assert!(then.is_out_of_date(&list, &Asked { scope: 8, ..soon }));
        assert_eq!(Asked { scope: 8, ..soon }.shown_at_once(Some(&then), true), 2, "and its order is shown when it is ready");
        // with no faces on screen, what the scan finds is shown as it comes
        let first = Unnamed { ordered: false, ..list };
        assert!(first.is_waiting() && then.is_out_of_date(&first, &found));
        assert!(then.is_out_of_date(&Unnamed::default(), &found));
    }

    #[test]
    fn the_engines_answer_becomes_a_list_and_odd_entries_are_left_out() {
        let v = json!({
            "total": 9, "ordered": true, "ready": true,
            "faces": [
                {"photo": 3, "index": 1, "rect": {"x0": 0.1, "y0": 0.1, "x1": 0.3, "y1": 0.4}, "view": {"x0": 0.12, "y0": 0.12, "x1": 0.28, "y1": 0.38}, "suggestion": {"name": "Jane Doe", "score": 0.7}},
                {"photo": 4, "index": 0, "rect": {"x0": 0.1, "y0": 0.1, "x1": 0.3, "y1": 0.4}, "suggestion": null},
                {"photo": 5, "index": 0},
                {"index": 0, "rect": {"x0": 0.1, "y0": 0.1, "x1": 0.3, "y1": 0.4}},
            ],
        });
        let list = parse(&v);
        assert_eq!((list.total, list.ordered, list.ready, list.faces.len()), (9, true, true, 2));
        assert_eq!(list.faces[0].suggestion.as_deref(), Some("Jane Doe"));
        assert_eq!(list.faces[0].view.x0, 0.12, "the view box is used when there is one");
        assert_eq!((list.faces[1].view.x0, list.faces[1].suggestion.clone()), (0.1, None), "else the face's own box");
        assert_eq!(list.people, [0..1, 1..2], "without groups, a face is a person");
        // a person's faces are one picture; a face with no group is a person of its own
        let face =
            |photo: u64, group: Value| json!({"photo": photo, "index": 0, "rect": {"x0": 0.1, "y0": 0.1, "x1": 0.3, "y1": 0.4}, "group": group});
        let v = json!({"faces": [face(1, json!(0)), face(2, json!(0)), face(3, json!(0)), face(4, json!(1)), face(5, Value::Null), face(6, Value::Null), face(7, json!(4)), face(8, json!(4))]});
        assert_eq!(parse(&v).people, [0..3, 3..4, 4..5, 5..6, 6..8]);
        for bad in [Value::Null, json!([]), json!({"faces": 5, "total": -1})] {
            assert_eq!(parse(&bad), Unnamed::default(), "{bad}");
        }
    }
}
