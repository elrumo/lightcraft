//! Several people at once in the grid (HB-939): `library.filter {people, peopleMatch}`, the grid in sections for
//! each combination of them (`library.groups`), and a chip for each person and for the rule.
use lightcraft_catalog::{Op, Photo, PhotoId, Source};
use lightcraft_meta::{Rect, Region, RegionKind};
use serde_json::{Value, json};

use crate::Session;

/// Photos 1..=5: Ana; Ana and Bo; Bo and Cy; all three; nobody. Captured one day apart, the first latest.
fn session() -> Session {
    let mut s = Session::new();
    let faces: [&[&str]; 5] = [&["Ana"], &["Ana", "Bo"], &["Bo", "Cy"], &["Cy", "Bo", "Ana"], &[]];
    for (i, names) in faces.iter().enumerate() {
        let id = PhotoId(i as u64 + 1);
        let mut p = Photo::new(id, Source::Demo { scene: 1 }, &format!("{}.jpg", id.0), "JPEG", 60, 40, "2026-09-30T10:00:00");
        p.captured = Some(format!("2026-09-{:02}T10:00:00", 9 - i));
        p.meta.regions = names
            .iter()
            .map(|n| Region {
                rect: Rect { x0: 0.4, y0: 0.4, x1: 0.6, y1: 0.6 },
                kind: RegionKind::Face,
                name: Some(n.to_string()),
                description: None,
            })
            .collect();
        s.catalog.apply(Op::AddPhoto { photo: Box::new(p) }).unwrap();
    }
    s
}

fn shown(s: &mut Session) -> Vec<u64> {
    s.visible().iter().map(|id| id.0).collect()
}

fn groups(s: &mut Session) -> Vec<(String, String, u64, u64)> {
    let v = s.execute("library.groups", &json!({})).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["key"].as_str().unwrap().to_string(),
                g["label"].as_str().unwrap().to_string(),
                g["start"].as_u64().unwrap(),
                g["count"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn chips(s: &mut Session) -> Vec<(String, Value)> {
    let v = s.execute("library.filterChips", &json!({})).unwrap();
    v["chips"].as_array().unwrap().iter().map(|c| (c["label"].as_str().unwrap().to_string(), c["clear"].clone())).collect()
}

#[test]
fn several_people_show_each_combination_as_a_section_most_of_them_first() {
    let mut s = session();
    s.execute("library.filter", &json!({"people": ["ana", "Bo", "Cy"]})).unwrap();
    // the latest first within a combination; photos showing none of them aren't shown
    assert_eq!(shown(&mut s), [4, 2, 3, 1]);
    let g = groups(&mut s);
    assert_eq!(
        g,
        [
            ("people:ana+bo+cy".into(), "ana + Bo + Cy".into(), 0, 1),
            ("people:ana+bo".into(), "ana + Bo".into(), 1, 1),
            ("people:bo+cy".into(), "Bo + Cy".into(), 2, 1),
            ("people:ana".into(), "ana".into(), 3, 1),
        ]
    );
    // a `by` doesn't change them
    let by_year = s.execute("library.groups", &json!({"by": "year"})).unwrap();
    assert_eq!(by_year.as_array().unwrap().len(), 4);
}

#[test]
fn a_rule_narrows_to_the_photos_with_enough_of_them_under_date_headers() {
    let mut s = session();
    s.execute("library.filter", &json!({"people": ["Ana", "Bo", "Cy"], "peopleMatch": {"atLeast": 2}})).unwrap();
    assert_eq!(shown(&mut s), [2, 3, 4]);
    assert!(groups(&mut s).iter().all(|(key, ..)| !key.starts_with("people:")), "date headers, not combinations");
    s.execute("library.filter", &json!({"peopleMatch": "all"})).unwrap();
    assert_eq!(shown(&mut s), [4]);
    s.execute("library.filter", &json!({"people": ["Ana", "Bo"]})).unwrap();
    assert_eq!(shown(&mut s), [2, 4]);
    // one person is a plain filter: the sort's order and its date headers
    s.execute("library.filter", &json!({"people": ["Bo"], "peopleMatch": "any"})).unwrap();
    assert_eq!(shown(&mut s), [2, 3, 4]);
    assert!(groups(&mut s).iter().all(|(key, ..)| !key.starts_with("people:")));
    // null and an empty list both clear them
    s.execute("library.filter", &json!({"people": null})).unwrap();
    assert_eq!(shown(&mut s).len(), 5);
    s.execute("library.filter", &json!({"people": ["Bo"]})).unwrap();
    s.execute("library.filter", &json!({"people": []})).unwrap();
    assert_eq!(shown(&mut s).len(), 5);
}

#[test]
fn each_person_and_the_rule_has_a_chip_that_takes_just_it_off() {
    let mut s = session();
    s.execute("library.filter", &json!({"people": ["Ana", "Bo", "Cy"], "peopleMatch": "all"})).unwrap();
    let c = chips(&mut s);
    let labels: Vec<&str> = c.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(labels, ["Person: Ana", "Person: Bo", "Person: Cy", "People: all of them"]);
    assert_eq!(c[1].1, json!({"people": ["Ana", "Cy"]}));
    assert_eq!(c[3].1, json!({"peopleMatch": "any"}));
    // taking Bo off leaves Ana and Cy together: only the photo with all three has both
    s.execute("library.filter", &c[1].1).unwrap();
    assert_eq!(shown(&mut s), [4]);
    // one more off leaves one person, and no rule behind that no chip would show
    let c = chips(&mut s);
    assert_eq!(c[0].1, json!({"people": ["Cy"], "peopleMatch": "any"}));
    s.execute("library.filter", &c[0].1).unwrap();
    assert_eq!(shown(&mut s), [3, 4]);
    assert_eq!(s.filter, lightcraft_catalog::Filter { people: vec!["Cy".into()], ..Default::default() });
    s.execute("library.filter", &json!({"people": ["Ana", "Bo", "Cy"], "peopleMatch": {"atLeast": 2}})).unwrap();
    assert!(chips(&mut s).iter().any(|(l, _)| l == "People: at least 2"));
    // no rule chip while any of them is enough, or for one person
    s.execute("library.filter", &json!({"peopleMatch": "any"})).unwrap();
    assert!(!chips(&mut s).iter().any(|(l, _)| l.starts_with("People:")));
    s.execute("library.filter", &json!({"people": ["Ana"], "peopleMatch": "all"})).unwrap();
    let labels: Vec<String> = chips(&mut s).into_iter().map(|(l, _)| l).collect();
    assert_eq!(labels, ["Person: Ana"]);
}

/// A person narrows together with every other kind of filter, each with a chip of its own that takes just it off.
#[test]
fn a_person_goes_with_the_other_filters() {
    let mut s = session();
    s.execute("library.select", &json!({"ids": [2, 3]})).unwrap();
    s.execute("photo.rate", &json!({"rating": 4})).unwrap();
    s.execute("library.select", &json!({"ids": [2]})).unwrap();
    s.execute("photo.flag", &json!({"flag": "pick"})).unwrap();
    s.execute("library.filter", &json!({"person": null, "people": ["Bo"]})).unwrap();
    assert_eq!(shown(&mut s), [2, 3, 4]);
    s.execute("library.filter", &json!({"rating": 3})).unwrap();
    assert_eq!(shown(&mut s), [2, 3], "Bo's photos with three stars or more");
    s.execute("library.filter", &json!({"flag": "pick", "kind": "image", "edited": false})).unwrap();
    assert_eq!(shown(&mut s), [2]);
    assert_eq!(chips(&mut s).len(), 5, "{:?}", chips(&mut s));
    s.execute("library.filter", &json!({"kind": "raw"})).unwrap();
    assert_eq!(shown(&mut s), Vec::<u64>::new());
    // the others taken off again, Bo stays
    s.execute("library.filter", &json!({"rating": 0, "flag": null, "kind": null, "edited": null})).unwrap();
    assert_eq!(shown(&mut s), [2, 3, 4]);
    assert_eq!(chips(&mut s).len(), 1);
}
