use super::{AlbumId, LibrarySource, PhotoId, Result, Session, Value, bad, json};

/// `patch` merged onto `base`, refused when the rule set it sets has problems (`RuleSet::check_for`;
/// `owner` is the smart album the rules are for, so testing an album that leads back to it is a
/// problem too).
pub(super) fn merge_rules(
    base: &lightcraft_catalog::Filter,
    patch: &Value,
    c: &str,
    cat: &lightcraft_catalog::Catalog,
    owner: Option<AlbumId>,
) -> Result<lightcraft_catalog::Filter> {
    let f = crate::cmd::filters::command_filter(c, patch, Some(base))?;
    // only rules this change sets are checked: one that stopped checking since (its album was
    // deleted) doesn't block editing the album's other settings
    let sets_rules = patch.get("ruleSet").is_some_and(|r| !r.is_null());
    let mut problems = f.rule_set.as_ref().filter(|_| sets_rules).map(|r| r.check_for(cat, owner)).unwrap_or_default();
    // and a loop through the album field the change sets
    if patch.get("album").is_some_and(|a| !a.is_null()) {
        problems.extend(cat.album_filter_problem(&f, owner));
    }
    album_can_hold(&f, c)?;
    if !problems.is_empty() {
        return Err(bad(c, problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ")));
    }
    Ok(f)
}

/// Refuses, as a smart album's rules, a filter that goes by what photos show: an album's rules are the catalog's to
/// answer, on every device and the server, and they don't all know what photos show. Saved without that part, the album
/// would hold photos the view it was made from leaves out.
pub(super) fn album_can_hold(rules: &lightcraft_catalog::Filter, c: &str) -> Result<()> {
    if rules.objects.is_empty() {
        return Ok(());
    }
    Err(bad(c, "a smart album can't go by what photos show: take those out of the filter first, or save it as a filter preset"))
}

/// Whether `path` lies above a disk: some of its `ids` photos are on a disk (not the startup
/// disk) that the folder does not lie in. Such a folder (`/Volumes`, `/mnt`…) is not a folder of
/// one disk but a way to reach several.
pub(crate) fn covers_other_disks(s: &Session, path: &str, ids: &[PhotoId]) -> bool {
    ids.iter()
        .filter_map(|id| s.catalog.photo(*id))
        .filter_map(|p| lightcraft_catalog::folders::volume_of(p))
        .any(|v| v != "/" && !lightcraft_catalog::query::folder_within(path, &v))
}

/// The current view (source + filter) as smart-album rules. Viewing a smart album starts from
/// its rules with the filter bar's settings on top.
pub(super) fn view_rules(s: &Session) -> lightcraft_catalog::Filter {
    use lightcraft_catalog::Filter;
    let smart = match s.source {
        LibrarySource::Album(a) => s.catalog.album(a).and_then(|a| a.smart.as_deref().cloned()),
        _ => None,
    };
    let mut rules = match smart {
        Some(base) => {
            // Exactly or at most zero selects only zero. Keep the album's saved rating
            // and represent an impossible intersection explicitly instead of widening the view.
            let no_match =
                s.filter.rating == 0 && s.filter.rating_filters() && base.rating > 0 && base.rating_op != lightcraft_catalog::RatingOp::AtMost;
            // overlay the fields the filter bar changed
            let cur = serde_json::to_value(&s.filter).unwrap_or_default();
            let def = serde_json::to_value(Filter::default()).unwrap_or_default();
            let mut patch = serde_json::Map::new();
            if let (Some(c), Some(d)) = (cur.as_object(), def.as_object()) {
                for (k, v) in c {
                    if no_match && matches!(k.as_str(), "rating" | "ratingOp") {
                        continue;
                    }
                    if d.get(k) != Some(v) {
                        patch.insert(k.clone(), v.clone());
                    }
                }
            }
            // the rating rule is its stars and operator together: "= no stars" (the unrated
            // photos) has the default stars, which alone would leave the album's own with "="
            if !no_match && s.filter.rating_filters() {
                patch.insert("rating".into(), cur["rating"].clone());
                patch.insert("ratingOp".into(), cur["ratingOp"].clone());
            }
            // the view as it is: a rule that no longer checks (its album was deleted) just matches
            // nothing there, and mustn't cost the filter bar's settings
            let album_missing = base.missing.clone();
            // Both filters are stored state. Either can contain a missing field
            // that a new command in this version wouldn't accept.
            let value = crate::cmd::filters::merged_filter_value(&base, &Value::Object(patch));
            let mut saved: Filter = serde_json::from_value(value).unwrap_or(base);
            if let Some(rules) = saved.rule_set.as_mut() {
                rules.upgrade();
            }
            saved.only_none |= no_match;
            // `missing` holds one value: when the bar chose another, the album's own condition
            // stays as a Missing Value rule that must match too, as it does in the view
            if let Some(own) = album_missing
                && saved.missing.as_deref() != Some(own.as_str())
                && saved.missing.is_some()
            {
                use lightcraft_catalog::rules::{Match, Rule, RuleSet};
                let mut rules = Vec::new();
                if let Some(existing) = saved.rule_set.take() {
                    rules.push(Rule::Group { group: existing });
                }
                rules.push(Rule::Field { field: "missing".into(), op: "is".into(), value: Value::String(own) });
                saved.rule_set = Some(RuleSet { mode: Match::All, rules });
            }
            saved
        }
        None => {
            let mut f = s.source.to_filter(&s.filter, &s.catalog);
            f.deleted = false;
            if s.source == LibrarySource::LibraryFolder {
                f.library_folder = s.library_folder.clone();
            }
            if let LibrarySource::AlbumFolder(folder) = s.source {
                f.rule_set = Some(in_album_folder(s, folder, f.rule_set.take()));
            }
            f
        }
    };
    // a view of a smart album limited to an album that is gone is saved without that limit
    if rules.album.is_some_and(|a| s.catalog.album(a).is_none()) {
        rules.album = None;
    }
    // (only the session's own view sets these two, and neither is written to the catalog: an album that kept them would
    // match other photos until the library is opened again)
    rules.hidden = Default::default();
    rules.all_photos = false;
    rules
}

/// A folder of albums as rules: in any of the albums in it now, and the filter bar's own rules (`own`) as well. An
/// empty folder names the folder itself, which holds no photos, so the album matches none (a rule set with no rules
/// would match every photo).
fn in_album_folder(s: &Session, folder: AlbumId, own: Option<lightcraft_catalog::RuleSet>) -> lightcraft_catalog::RuleSet {
    use lightcraft_catalog::{Match, Rule, RuleSet};
    let album = |a: AlbumId| Rule::Field { field: "album".into(), op: "is".into(), value: json!(a.0) };
    let albums = s.catalog.albums_in_folder(folder);
    let rules = if albums.is_empty() { vec![album(folder)] } else { albums.into_iter().map(album).collect() };
    let in_folder = RuleSet { mode: Match::Any, rules };
    match own {
        Some(own) if !own.rules.is_empty() => RuleSet { mode: Match::All, rules: vec![Rule::Group { group: own }, Rule::Group { group: in_folder }] },
        _ => in_folder,
    }
}

impl Session {
    /// The current view (source + filter) as smart-album rules (see `album.createSmart`).
    pub fn view_rules(&self) -> lightcraft_catalog::Filter {
        view_rules(self)
    }
}
