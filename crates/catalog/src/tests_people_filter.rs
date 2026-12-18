//! Several people at once (HB-939): the photos of any of them, all of them together or at least some of them, and the
//! grid's sections for each combination of them when no rule is set.

use std::collections::HashMap;

use lightcraft_meta::{Rect, Region, RegionKind};
use serde_json::json;

use super::*;

fn face(name: &str) -> Region {
    Region { rect: Rect { x0: 0.4, y0: 0.4, x1: 0.6, y1: 0.6 }, kind: RegionKind::Face, name: Some(name.to_string()), description: None }
}

/// A photo with these named faces, captured at `time` (the default sort shows the latest first).
fn add(c: &mut Catalog, name: &str, time: &str, faces: &[&str]) -> PhotoId {
    let id = c.alloc_photo_id();
    let mut p = Photo::new(id, Source::Demo { scene: 1 }, name, "JPEG", 6000, 4000, "2026-09-30T10:00:00");
    p.captured = Some(time.to_string());
    p.meta.regions = faces.iter().map(|n| face(n)).collect();
    c.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    id
}

fn people(names: &[&str], rule: PeopleMatch) -> Filter {
    Filter { people: names.iter().map(|n| n.to_string()).collect(), people_match: rule, ..Default::default() }
}

fn sorted(mut ids: Vec<PhotoId>) -> Vec<PhotoId> {
    ids.sort();
    ids
}

struct Library {
    c: Catalog,
    ana: PhotoId,
    ana_bo: PhotoId,
    bo_cy: PhotoId,
    all3: PhotoId,
    nobody: PhotoId,
    cy_pet: PhotoId,
    ana_lower: PhotoId,
}

fn library() -> Library {
    let mut c = Catalog::new();
    let ana = add(&mut c, "a.jpg", "2026-09-07T10:00:00", &["Ana"]);
    let ana_bo = add(&mut c, "b.jpg", "2026-09-06T10:00:00", &["Ana", "Bo"]);
    let bo_cy = add(&mut c, "c.jpg", "2026-09-05T10:00:00", &["Bo", "Cy"]);
    let all3 = add(&mut c, "d.jpg", "2026-09-04T10:00:00", &["Cy", "Bo", "Ana"]);
    let nobody = add(&mut c, "e.jpg", "2026-09-03T10:00:00", &[]);
    let cy_pet = {
        let id = add(&mut c, "f.jpg", "2026-09-02T10:00:00", &["Cy"]);
        let mut m = c.photo(id).unwrap().meta.clone();
        m.regions.push(Region { kind: RegionKind::Pet, ..face("Rex") });
        c.apply(Op::SetMeta { id, meta: Box::new(m) }).unwrap();
        id
    };
    let ana_lower = add(&mut c, "g.jpg", "2026-09-01T10:00:00", &[" ana "]);
    Library { c, ana, ana_bo, bo_cy, all3, nobody, cy_pet, ana_lower }
}

#[test]
fn photos_of_any_all_or_at_least_some_of_several_people() {
    let l = library();
    let q = |f: &Filter| {
        let ids = l.c.query(f, &Sort::default());
        assert_eq!(l.c.count(f), ids.len(), "count and query agree for {f:?}");
        sorted(ids)
    };
    let three = ["Ana", "Bo", "Cy"];

    // any of them (the default): every photo with one of them, whatever the case of the name on the face
    assert_eq!(q(&people(&three, PeopleMatch::Any)), vec![l.ana, l.ana_bo, l.bo_cy, l.all3, l.cy_pet, l.ana_lower]);
    // all of them together
    assert_eq!(q(&people(&three, PeopleMatch::All)), vec![l.all3]);
    // at least two of them: any pair
    assert_eq!(q(&people(&three, PeopleMatch::AtLeast(2))), vec![l.ana_bo, l.bo_cy, l.all3]);
    // at least none or one is any of them; at least more than are named is all of them
    assert_eq!(q(&people(&three, PeopleMatch::AtLeast(0))), q(&people(&three, PeopleMatch::Any)));
    assert_eq!(q(&people(&three, PeopleMatch::AtLeast(1))), q(&people(&three, PeopleMatch::Any)));
    assert_eq!(q(&people(&three, PeopleMatch::AtLeast(9))), vec![l.all3]);

    // a pair together, names in any case and with spaces at their edge
    assert_eq!(q(&people(&[" ana ", "BO"], PeopleMatch::All)), vec![l.ana_bo, l.all3]);
    // one name twice is one person
    assert_eq!(q(&people(&["Ana", "ana"], PeopleMatch::All)), vec![l.ana, l.ana_bo, l.all3, l.ana_lower]);
    // a pet is not a person; nobody named, no constraint
    assert!(q(&people(&["Rex"], PeopleMatch::Any)).is_empty());
    assert_eq!(q(&people(&["", "  "], PeopleMatch::All)).len(), 7, "blank names are no one");
    assert!(q(&Filter::default()).contains(&l.nobody));

    // `person` still narrows on its own, and the two apply together
    let both = Filter { person: Some("Cy".into()), ..people(&["Ana", "Bo"], PeopleMatch::Any) };
    assert_eq!(q(&both), vec![l.bo_cy, l.all3]);

    // one photo at a time answers the same
    let f = people(&three, PeopleMatch::AtLeast(2));
    for p in l.c.photos() {
        assert_eq!(f.matches(p, &l.c), q(&f).contains(&p.id), "{}", p.file_name);
    }
}

#[test]
fn the_people_and_their_rule_read_and_write_as_json() {
    let f: Filter = serde_json::from_value(json!({"people": ["Ana", "Bo"], "peopleMatch": {"atLeast": 2}})).unwrap();
    assert_eq!(f.people, ["Ana", "Bo"]);
    assert_eq!(f.people_match, PeopleMatch::AtLeast(2));
    let f: Filter = serde_json::from_value(json!({"people": ["Ana"], "peopleMatch": "all"})).unwrap();
    assert_eq!(f.people_match, PeopleMatch::All);
    // null clears the list, as for `flags`; a missing rule is any of them
    let f: Filter = serde_json::from_value(json!({"people": null})).unwrap();
    assert!(f.people.is_empty());
    assert_eq!(f.people_match, PeopleMatch::Any);
    assert!(serde_json::from_value::<Filter>(json!({"peopleMatch": "most"})).is_err(), "an unknown rule is an error");
    // a filter without people writes neither (smart albums and presets saved before stay as they were)
    let v = serde_json::to_value(Filter::default()).unwrap();
    assert!(v.get("people").is_none() && v.get("peopleMatch").is_none(), "{v}");
    let v = serde_json::to_value(people(&["Ana", "Bo"], PeopleMatch::AtLeast(2))).unwrap();
    assert_eq!(v["people"], json!(["Ana", "Bo"]));
    assert_eq!(v["peopleMatch"], json!({"atLeast": 2}));
    assert_eq!(serde_json::from_value::<Filter>(v).unwrap(), people(&["Ana", "Bo"], PeopleMatch::AtLeast(2)));
}

#[test]
fn each_combination_of_the_people_is_a_section_most_of_them_first() {
    let l = library();
    let f = people(&["Ana", "Bo", "Cy"], PeopleMatch::Any);
    assert!(f.people_sections());
    let mut ids = l.c.query(&f, &Sort::default());
    // the sort's order: latest first
    assert_eq!(ids, vec![l.ana, l.ana_bo, l.bo_cy, l.all3, l.cy_pet, l.ana_lower]);
    l.c.order_by_people(&f, &mut ids);
    // all three, then the pairs in the order the people were named, then each one alone; the sort's order within each
    assert_eq!(ids, vec![l.all3, l.ana_bo, l.bo_cy, l.ana, l.ana_lower, l.cy_pet]);
    let runs = l.c.people_runs(&f, &ids, &HashMap::new());
    let shape: Vec<(&str, &str, usize, usize)> = runs.iter().map(|r| (r.key.as_str(), r.label.as_str(), r.start, r.count)).collect();
    assert_eq!(
        shape,
        vec![
            ("people:ana+bo+cy", "Ana + Bo + Cy", 0, 1),
            ("people:ana+bo", "Ana + Bo", 1, 1),
            ("people:bo+cy", "Bo + Cy", 2, 1),
            ("people:ana", "Ana", 3, 2),
            ("people:cy", "Cy", 5, 1),
        ]
    );
    assert_eq!(runs.iter().map(|r| r.photos).sum::<usize>(), ids.len());
    // a collapsed stack counts its photos in its section
    let stacked: HashMap<PhotoId, usize> = [(l.ana, 3)].into();
    assert_eq!(l.c.people_runs(&f, &ids, &stacked)[3].photos, 4);

    // a photo held by the view that shows none of them any more goes last, under its own header
    let mut held = vec![l.nobody, l.ana, l.all3];
    l.c.order_by_people(&f, &mut held);
    assert_eq!(held, vec![l.all3, l.ana, l.nobody]);
    assert_eq!(l.c.people_runs(&f, &held, &HashMap::new()).last().map(|r| (r.key.as_str(), r.label.as_str())), Some(("people:", "Others")));
}

#[test]
fn a_rule_or_a_single_person_keeps_the_sort_and_its_date_headers() {
    let l = library();
    for f in [
        people(&["Ana", "Bo", "Cy"], PeopleMatch::All),
        people(&["Ana", "Bo", "Cy"], PeopleMatch::AtLeast(2)),
        people(&["Ana"], PeopleMatch::Any),
        people(&["Ana", "ana"], PeopleMatch::Any),
        Filter::default(),
    ] {
        assert!(!f.people_sections(), "{f:?}");
        let before = l.c.query(&f, &Sort::default());
        let mut ids = before.clone();
        l.c.order_by_people(&f, &mut ids);
        assert_eq!(ids, before, "{f:?}");
        assert!(l.c.people_runs(&f, &ids, &HashMap::new()).is_empty());
    }
}

#[test]
fn the_people_list_offers_everyone_while_people_are_chosen() {
    let l = library();
    let names = |f: &Filter| {
        let mut v: Vec<String> = l.c.people_in(f).into_iter().map(|p| p.name).collect();
        v.sort();
        v
    };
    assert_eq!(names(&people(&["Ana", "Bo"], PeopleMatch::All)), names(&Filter::default()));
    assert_eq!(names(&Filter::default()), ["Ana", "Bo", "Cy"]);
}

#[test]
fn the_filter_says_who_and_how_many_of_them() {
    assert_eq!(people(&["Ana"], PeopleMatch::All).describe(), "person Ana");
    assert_eq!(people(&["Ana", "Bo"], PeopleMatch::Any).describe(), "people Ana or Bo");
    assert_eq!(people(&["Ana", "Bo"], PeopleMatch::All).describe(), "people Ana and Bo");
    assert_eq!(people(&["Ana", "Bo", "Cy"], PeopleMatch::AtLeast(2)).describe(), "at least 2 of Ana, Bo, Cy");
    assert_eq!(people(&["Ana", "Bo", "Cy"], PeopleMatch::AtLeast(3)).describe(), "people Ana and Bo and Cy");
}
