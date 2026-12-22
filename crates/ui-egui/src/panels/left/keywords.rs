use std::collections::{BTreeMap, HashMap, HashSet};

use super::albums::refuse_photos;
use super::dates::browse_all_photos;
use super::rows::{
    MAX_DEPTH, MenuAt, Said, SideEvent, SideRow, SideSpec, entry, host_menu, rule, set_tree_open_with, side_list, tree_inside, tree_open,
};
use super::sections::plain_header;
use super::{KeywordNode, LightcraftApp, json};

/// The id of the open state of the Server Folders row `path`.
fn server_open_key(path: &str) -> egui::Id {
    egui::Id::unique(("server-folder-open", path.to_string()))
}

/// The user's library folders on the sync server, as folders (photos found there in place): a
/// click shows a folder's photos (and those below it), the triangle opens it. Under My Photos'
/// rows, before the sections, while the server has any.
pub(super) fn server_folders_section(app: &mut LightcraftApp, ui: &mut egui::Ui) {
    let folders = app.caches.server_folders(&app.session.catalog);
    if folders.is_empty() {
        return;
    }
    plain_header(ui, "Server Folders");
    let mut rows = Vec::new();
    flatten_server_folders(ui, &folders, "", 0, &mut rows, None);
    let chosen = app.session.filter.server_folder.clone();
    let spec = SideSpec::new("server-folders", crate::i18n::tr("Server Folders"), app.ui.show_counts).selected(chosen.as_deref());
    let out = side_list(ui, spec, rows);
    if let Some(path) = out.focused_key.clone() {
        let target = if has_server_folders_in(&folders, &path) {
            super::FocusedFolder::Branch { kind: "serverFolder", open_id: server_open_key(&path), key: path }
        } else {
            super::FocusedFolder::Leaf
        };
        super::set_focused_folder(ui.ctx(), target);
    }
    let mut request = None;
    for event in out.events {
        match event {
            SideEvent::Open { key, open } => {
                let all = ui.input(|i| i.modifiers.alt);
                set_tree_open_with(ui, server_open_key(&key), open, all);
            }
            SideEvent::Activate(path) => {
                // the whole library, narrowed to the folder (like By Date)
                let sel = chosen.as_deref() == Some(path.as_str());
                browse_all_photos(app, !sel);
                let v = if sel { serde_json::Value::Null } else { json!(path) };
                let _ = app.run("library.filter", json!({"serverFolder": v}));
            }
            SideEvent::Menu { key, at } => request = Some((key, MenuAt::Point(at))),
        }
    }
    host_menu(ui, "server-folders", crate::i18n::tr("Server Folders"), out.response.as_ref(), request, |ui, path| {
        server_folder_menu(app, ui, path);
    });
}

/// The folders directly in `parent` (`""`: the library folders themselves).
fn server_folder_children<'a>(all: &'a BTreeMap<String, usize>, parent: &str) -> Vec<(&'a str, usize)> {
    let prefix = if parent.is_empty() { String::new() } else { format!("{parent}/") };
    all.range(prefix.clone()..)
        .take_while(|(k, _)| k.starts_with(&prefix))
        .filter(|(k, _)| k.get(prefix.len()..).is_some_and(|rest| !rest.is_empty() && !rest.contains('/')))
        .map(|(k, n)| (k.as_str(), *n))
        .collect()
}

/// Whether the server folder `path` has folders inside it.
fn has_server_folders_in(all: &BTreeMap<String, usize>, path: &str) -> bool {
    let prefix = format!("{path}/");
    all.range(prefix.clone()..).next().is_some_and(|(k, _)| k.starts_with(&prefix))
}

/// The rows of the server folders in `parent` and, for the open ones, of the folders inside them.
/// `above`: what holds for these rows from the rows above them ([`tree_inside`]).
fn flatten_server_folders(ui: &egui::Ui, all: &BTreeMap<String, usize>, parent: &str, depth: usize, rows: &mut Vec<SideRow>, above: Option<Said>) {
    for (path, count) in server_folder_children(all, parent) {
        let name = path.rsplit('/').next().unwrap_or(path);
        let group = has_server_folders_in(all, path);
        let open = group && tree_open(ui, server_open_key(path), false, above);
        let mut row = SideRow::new(format!("serverFolder:{path}"), "folder", name)
            .key(path)
            .count(Some(count))
            .depth(depth)
            .tip(format!("{path} on the sync server (with the folders in it)"));
        if group {
            row = row.group(open, format!("serverFolderToggle:{path}"));
        }
        rows.push(row);
        if open && depth < MAX_DEPTH {
            flatten_server_folders(ui, all, path, depth + 1, rows, tree_inside(ui, server_open_key(path), above));
        }
    }
}

/// A server folder's context menu: its photos as an album, kept offline, or their originals fetched.
fn server_folder_menu(app: &mut LightcraftApp, ui: &mut egui::Ui, path: &str) {
    let ids = |c: &lightcraft_catalog::Catalog| -> Vec<u64> {
        c.photos()
            .filter(|p| !p.deleted && p.server_path.as_deref().is_some_and(|sp| lightcraft_catalog::query::in_server_folder(sp, path)))
            .map(|p| p.id.0)
            .collect()
    };
    if entry("server-folder", crate::i18n::tr("Create Album from Folder")).show(ui) {
        let ids = ids(&app.session.catalog);
        if let Ok(r) = app.run("album.create", json!({"name": path.rsplit('/').next().unwrap_or(path)})) {
            let _ = app.run("album.addPhotos", json!({"id": r["id"], "ids": ids}));
        }
    }
    if app.services.sync_exec.is_some() && app.session.sync_state().is_some() {
        if entry("server-folder", crate::i18n::tr("Make Available Offline")).show(ui) {
            let ids = ids(&app.session.catalog);
            let _ = app.run("photo.makeAvailableOffline", json!({"ids": ids, "on": true}));
        }
        if entry("server-folder", crate::i18n::tr("Download Originals")).show(ui) {
            let ids = ids(&app.session.catalog);
            let _ = app.run("sync.downloadOriginals", json!({"ids": ids}));
        }
    }
}

/// The widget id of a keyword's row: `keyword:<path>`.
fn row_id(path: &str) -> String {
    format!("keyword:{path}")
}

/// Whether the keyword `path` is open: what the user last chose this session (leaves have no
/// open state to look up).
fn open_key(path: &str) -> egui::Id {
    egui::Id::unique(("kw-open", path.to_lowercase()))
}

/// The rows of `nodes` and, for the open ones, of the keywords inside them; `paths` maps each
/// row's key back to its keyword, and `branches` tracks which rows actually have children.
fn flatten(
    ui: &egui::Ui,
    nodes: &[KeywordNode],
    depth: usize,
    rows: &mut Vec<SideRow>,
    paths: &mut HashMap<String, String>,
    branches: &mut HashSet<String>,
    above: Option<Said>,
) {
    for n in nodes {
        let id = row_id(&n.path);
        let has_children = !n.children.is_empty();
        let open = has_children && tree_open(ui, open_key(&n.path), false, above);
        let inside = if has_children { tree_inside(ui, open_key(&n.path), above) } else { None };
        let tip = keyword_tip(&n.path, has_children);
        let mut row = SideRow::new(id.clone(), "pin", n.name.clone()).count(Some(n.count)).depth(depth).tip(tip);
        if has_children {
            row = row.group(open, format!("keywordToggle:{}", n.path));
            branches.insert(id.clone());
        }
        paths.insert(id, n.path.clone());
        rows.push(row);
        if open && depth < MAX_DEPTH {
            flatten(ui, &n.children, depth + 1, rows, paths, branches, inside);
        }
    }
}

/// "Keywords": the library's keyword tree with photo counts (`a|b|c` keywords nest). A click
/// filters the grid by the keyword (children included), the triangle opens a level, and the
/// context menu renames, merges or deletes the keyword across the library.
pub(super) fn keyword_rows(app: &mut LightcraftApp, ui: &mut egui::Ui, nodes: &[KeywordNode]) {
    let chosen = app.session.filter.keyword.clone();
    let mut rows = Vec::new();
    let mut paths = HashMap::new();
    let mut branches = HashSet::new();
    flatten(ui, nodes, 0, &mut rows, &mut paths, &mut branches, None);
    // the chosen keyword's row, however its path is cased
    let selected = rows
        .iter()
        .find(|row| paths.get(&row.key).zip(chosen.as_deref()).is_some_and(|(path, k)| k.eq_ignore_ascii_case(path)))
        .map(|row| row.key.clone());
    let spec = SideSpec::new("keywords", crate::i18n::tr("Keywords"), app.ui.show_counts).selected(selected.as_deref());
    let out = side_list(ui, spec, rows);
    if let Some(key) = out.focused_key.as_deref() {
        let target = paths
            .get(key)
            .filter(|_| branches.contains(key))
            .map(|path| super::FocusedFolder::Branch { kind: "keyword", key: path.clone(), open_id: open_key(path) })
            .unwrap_or(super::FocusedFolder::SectionLeaf(super::SidebarSection::Keywords));
        super::set_focused_folder(ui.ctx(), target);
    }
    let mut request = None;
    for event in &out.events {
        match event {
            SideEvent::Open { key, open } => {
                if let Some(path) = paths.get(key) {
                    // Alt-click opens or folds every keyword inside this one, and says so once for all of them
                    let all = ui.input(|i| i.modifiers.alt);
                    set_tree_open_with(ui, open_key(path), *open, all);
                }
            }
            SideEvent::Activate(key) => {
                let Some(path) = paths.get(key) else { continue };
                let sel = selected.as_deref() == Some(key.as_str());
                let v = if sel { serde_json::Value::Null } else { json!(path) };
                browse_all_photos(app, !sel);
                let _ = app.run("library.filter", json!({"keyword": v}));
            }
            SideEvent::Menu { key, at } => request = Some((key.clone(), MenuAt::Point(*at))),
        }
    }
    for row in &out.shown {
        refuse_photos(
            app,
            ui,
            row.rect,
            crate::i18n::tr("Add keywords in the Keyword List"),
            crate::i18n::tr("Give photos a keyword in the Keyword List (Window → Keywords, K): drop them on it there"),
        );
    }
    host_menu(ui, "keywords", crate::i18n::tr("Keyword"), out.response.as_ref(), request, |ui, key| {
        let Some(path) = paths.get(key) else { return };
        keyword_menu(app, ui, path);
    });
}

/// A keyword's context menu: give or take the keyword on the selected photos, and rename, merge or
/// delete it across the library.
fn keyword_menu(app: &mut LightcraftApp, ui: &mut egui::Ui, path: &str) {
    let has_sel = app.session.active().is_some();
    if entry("keyword", crate::i18n::tr("Add to Selected Photos")).enabled(has_sel).show(ui) {
        let _ = app.run("photo.setMeta", json!({"addKeywords": [path]}));
    }
    if entry("keyword", crate::i18n::tr("Remove from Selected Photos")).enabled(has_sel).show(ui) {
        let _ = app.run("photo.setMeta", json!({"removeKeywords": [path]}));
    }
    rule(ui);
    if entry("keyword", crate::i18n::tr("Rename Keyword…")).show(ui) {
        app.ui.dialog = Some(crate::state::Dialog::RenameKeyword { from: path.to_string(), to: path.to_string() });
    }
    if entry("keyword", crate::i18n::tr("Merge into…")).show(ui) {
        app.ui.dialog = Some(crate::state::Dialog::MergeKeywords { from: vec![path.to_string()], into: String::new() });
    }
    if entry("keyword", crate::i18n::tr("Delete Keyword")).show(ui) {
        let _ = app.run("keyword.delete", json!({"keyword": path}));
    }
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
