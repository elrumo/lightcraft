use super::albums::refuse_photos;
use super::dates::browse_all_photos;
use super::rows::{INDENT_STEP, Inside, Row, Said, out_of_sight, tree_inside, tree_open, tree_toggle};
use super::sections::header_h;
use super::{Icon, KeywordNode, LibrarySource, LightcraftApp, SECTION_GAP, Sense, Tokens, heading, json, pos2, vec2};

/// The user's library folders on the sync server, as folders (photos found there in place): a
/// click shows a folder's photos (and those below it), the triangle opens it. Under My Photos'
/// rows, before the sections, while the server has any.
pub(super) fn server_folders_section(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let t = Tokens::get(ui.ctx());
    let folders = app.caches.server_folders(&app.session.catalog);
    if folders.is_empty() {
        return;
    }
    ui.add_space(SECTION_GAP);
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), header_h(ui)), Sense::hover());
    heading(ui, pos2(r.left() + 18.0, r.center().y), "Server Folders", t.semibold(13.5), t.text_label);
    server_folder_rows(app, ui, &folders, "", 0.0, None);
}

/// The folders directly in `parent` (`""`: the library folders themselves).
fn server_folder_children<'a>(all: &'a std::collections::BTreeMap<String, usize>, parent: &str) -> Vec<(&'a str, usize)> {
    let prefix = if parent.is_empty() { String::new() } else { format!("{parent}/") };
    all.range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .filter(|(k, _)| k.get(prefix.len()..).is_some_and(|rest| !rest.is_empty() && !rest.contains('/')))
        .map(|(k, n)| (k.as_str(), *n))
        .collect()
}

/// `above`: what holds for these rows from the rows above them ([`tree_inside`]).
fn server_folder_rows(
    app: &mut LightcraftApp,
    ui: &mut egui::Ui,
    all: &std::collections::BTreeMap<String, usize>,
    parent: &str,
    indent: f32,
    above: Option<Said>,
) {
    for (path, count) in server_folder_children(all, parent) {
        let name = path.rsplit('/').next().unwrap_or(path);
        let open_id = egui::Id::unique(("server-folder-open", path.to_string()));
        let mut open = tree_open(ui, open_id, false, above);
        let sel = app.session.filter.server_folder.as_deref() == Some(path);
        let resp = Row::new(&format!("serverFolder:{path}"), Icon::Folder, name).count(Some(count)).selected(sel).indent(indent).show(app, ui);
        let has_children = all.range(format!("{path}/")..).next().is_some_and(|(k, _)| k.starts_with(&format!("{path}/")));
        if has_children {
            tree_toggle(ui, &resp, indent, open_id, &mut open, format!("serverFolderToggle:{path}"), name, Inside::OpensAndFolds);
        }
        let resp = resp.on_hover_text(format!("{path} on the sync server (with the folders in it)"));
        if resp.clicked() {
            // the whole library, narrowed to the folder (like By Date)
            if !sel && !matches!(app.session.source, LibrarySource::All) {
                let _ = app.run("library.source", json!({"kind": "all"}));
            }
            let v = if sel { serde_json::Value::Null } else { json!(path) };
            let _ = app.run("library.filter", json!({"serverFolder": v}));
        }
        resp.context_menu(|ui| {
            let ids = |c: &lightcraft_catalog::Catalog| -> Vec<u64> {
                c.photos()
                    .filter(|p| !p.deleted && p.server_path.as_deref().is_some_and(|sp| lightcraft_catalog::query::in_server_folder(sp, path)))
                    .map(|p| p.id.0)
                    .collect()
            };
            if ui.button(crate::i18n::tr("Create Album from Folder")).clicked() {
                let ids = ids(&app.session.catalog);
                if let Ok(r) = app.run("album.create", json!({"name": name})) {
                    let _ = app.run("album.addPhotos", json!({"id": r["id"], "ids": ids}));
                }
            }
            if app.services.sync_exec.is_some() && app.session.sync_state().is_some() {
                if ui.button(crate::i18n::tr("Make Available Offline")).clicked() {
                    let ids = ids(&app.session.catalog);
                    let _ = app.run("photo.makeAvailableOffline", json!({"ids": ids, "on": true}));
                }
                if ui.button(crate::i18n::tr("Download Originals")).clicked() {
                    let ids = ids(&app.session.catalog);
                    let _ = app.run("sync.downloadOriginals", json!({"ids": ids}));
                }
            }
        });
        let inside = tree_inside(ui, open_id, above);
        crate::motion::fold(ui, open_id, open, |ui| server_folder_rows(app, ui, all, path, indent + 16.0, inside));
    }
}

/// "Keywords": the library's keyword tree with photo counts (`a|b|c` keywords nest). A click
/// filters the grid by the keyword (children included), the triangle opens a level, and the
/// context menu renames, merges or deletes the keyword across the library.
pub(super) fn keyword_rows(app: &mut LightcraftApp, ui: &mut egui::Ui, nodes: &[KeywordNode], indent: f32, above: Option<Said>) {
    for n in nodes {
        // leaves (most keywords) have no open state to look up
        let open_id = (!n.children.is_empty()).then(|| egui::Id::unique(("kw-open", n.path.to_lowercase())));
        let mut open = open_id.is_some_and(|k| tree_open(ui, k, false, above));
        let id = format!("keyword:{}", n.path);
        if !out_of_sight(app, ui, &id, &n.name, Some(n.count), indent, false) {
            keyword_row(app, ui, n, &id, indent, open_id, &mut open);
        }
        if let Some(open_id) = open_id {
            let inside = tree_inside(ui, open_id, above);
            crate::motion::fold(ui, open_id, open, |ui| keyword_rows(app, ui, &n.children, indent + INDENT_STEP, inside));
        }
    }
}

/// One drawn row of [`keyword_rows`]; `open_id` and `open` are its triangle's when it has rows inside it.
fn keyword_row(app: &mut LightcraftApp, ui: &mut egui::Ui, n: &KeywordNode, id: &str, indent: f32, open_id: Option<egui::Id>, open: &mut bool) {
    let sel = app.session.filter.keyword.as_deref().is_some_and(|k| k.eq_ignore_ascii_case(&n.path));
    let resp = Row::new(id, Icon::Tag, &n.name).count(Some(n.count)).selected(sel).indent(indent).show(app, ui);
    refuse_photos(
        app,
        ui,
        &resp,
        crate::i18n::tr("Add keywords in the Keyword List"),
        crate::i18n::tr("Give photos a keyword in the Keyword List (Window → Keywords, K): drop them on it there"),
    );
    if let Some(k) = open_id {
        // (no keyword inside it has keywords of its own: there is nothing inside it to say of)
        let inside = if n.children.iter().any(|c| !c.children.is_empty()) { Inside::OpensAndFolds } else { Inside::Alone };
        tree_toggle(ui, &resp, indent, k, open, format!("keywordToggle:{}", n.path), &n.name, inside);
    }
    let resp = resp.on_hover_text(keyword_tip(&n.path, !n.children.is_empty()));
    if resp.clicked() {
        let v = if sel { serde_json::Value::Null } else { json!(n.path) };
        browse_all_photos(app, !sel);
        let _ = app.run("library.filter", json!({"keyword": v}));
    }
    crate::widgets::context_menu(&resp, |ui| {
        let has_sel = app.session.active().is_some();
        if ui.add_enabled(has_sel, egui::Button::new(crate::i18n::tr("Add to Selected Photos"))).clicked() {
            let _ = app.run("photo.setMeta", json!({"addKeywords": [n.path]}));
        }
        if ui.add_enabled(has_sel, egui::Button::new(crate::i18n::tr("Remove from Selected Photos"))).clicked() {
            let _ = app.run("photo.setMeta", json!({"removeKeywords": [n.path]}));
        }
        ui.separator();
        if ui.button(crate::i18n::tr("Rename Keyword…")).clicked() {
            app.ui.dialog = Some(crate::state::Dialog::RenameKeyword { from: n.path.clone(), to: n.path.clone() });
        }
        if ui.button(crate::i18n::tr("Merge into…")).clicked() {
            app.ui.dialog = Some(crate::state::Dialog::MergeKeywords { from: vec![n.path.clone()], into: String::new() });
        }
        if ui.button(crate::i18n::tr("Delete Keyword")).clicked() {
            let _ = app.run("keyword.delete", json!({"keyword": n.path}));
        }
    });
}

/// A keyword row's hover text, on one line like the row's name (a path holding line breaks must not
/// spill into a tall tooltip).
fn keyword_tip(path: &str, has_children: bool) -> String {
    let path = lightcraft_catalog::keywords::one_line(path);
    if has_children { format!("{path} (includes the keywords below it)") } else { path.into_owned() }
}

#[cfg(test)]
mod tests {
    /// A sidebar keyword's hover text is on one line, as its name is painted (CodeRabbit on #2922).
    #[test]
    fn a_keyword_path_with_line_breaks_is_hovered_on_one_line() {
        let path = "Wedding|Bride\r\nGroom\u{2028}Guests\u{2029}Cake";
        for children in [false, true] {
            let tip = super::keyword_tip(path, children);
            assert!(!tip.contains(['\r', '\n', '\u{2028}', '\u{2029}']), "{tip:?}");
        }
    }
}
