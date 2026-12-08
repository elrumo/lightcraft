//! The film a scan was shot on: kept with the photo's metadata, found by search, the filter and smart albums, counted for
//! a filter's list, and kept by sync when another device changes other metadata of the same photo.

use serde_json::json;

use super::sync::Outbox;
use super::tests::photo;
use super::*;

fn set_film(c: &mut Catalog, id: PhotoId, stock: &str) {
    let mut m = c.photo(id).unwrap().meta.clone();
    m.set_film_stock(stock);
    c.apply(Op::SetMeta { id, meta: Box::new(m) }).unwrap();
}

fn found(c: &Catalog, f: Filter) -> Vec<PhotoId> {
    let mut ids = c.query(&f, &Sort::default());
    ids.sort();
    ids
}

fn search(c: &Catalog, text: &str) -> Vec<PhotoId> {
    found(c, Filter { text: text.into(), ..Default::default() })
}

#[test]
fn film_stock_is_kept_trimmed_and_cleared_and_stays_out_of_the_json_when_empty() {
    let mut m = Meta::default();
    m.set_film_stock("  Kodak Portra 400 ");
    assert_eq!(m.film_stock(), "Kodak Portra 400");
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v["film_stock"], json!("Kodak Portra 400"));
    assert_eq!(serde_json::from_value::<Meta>(v).unwrap(), m);
    m.set_film_stock("");
    assert_eq!((m.film_stock(), m.details.is_none()), ("", true), "no film, no details box");
    assert!(serde_json::to_value(&m).unwrap().get("film_stock").is_none());
}

#[test]
fn search_filter_rules_and_counts_find_the_film() {
    let mut c = Catalog::new();
    let (a, b, d) = (photo(&mut c, "a.jpg", "2026-01-01"), photo(&mut c, "b.jpg", "2026-01-02"), photo(&mut c, "d.jpg", "2026-01-03"));
    set_film(&mut c, a, "Kodak Portra 400");
    set_film(&mut c, b, "Ilford HP5 Plus");
    // (another spelling of the same name counts as the same film)
    set_film(&mut c, d, "kodak portra 400");

    assert_eq!(search(&c, "film:portra"), vec![a, d]);
    assert_eq!(search(&c, "stock:\"hp5 plus\""), vec![b]);
    assert_eq!(search(&c, "portra"), vec![a, d], "a plain word finds the film too");
    assert_eq!(search(&c, "film:ektar"), Vec::<PhotoId>::new());

    let only = |name: &str| found(&c, Filter { film_stock: Some(name.into()), ..Default::default() });
    assert_eq!(only("KODAK PORTRA 400"), vec![a, d]);
    assert_eq!(only("Kodak Portra"), Vec::<PhotoId>::new(), "the filter takes the whole name");
    let v = serde_json::to_value(Filter { film_stock: Some("Ilford HP5 Plus".into()), ..Default::default() }).unwrap();
    assert_eq!(v["filmStock"], json!("Ilford HP5 Plus"));

    assert_eq!(c.film_stocks(), vec![("Kodak Portra 400".to_string(), 2), ("Ilford HP5 Plus".to_string(), 1)]);

    let rule = |r: serde_json::Value| {
        let set: RuleSet = serde_json::from_value(json!({"rules": [r]})).unwrap();
        let mut ids: Vec<PhotoId> = [a, b, d].into_iter().filter(|id| set.matches(c.photo(*id).unwrap(), &c)).collect();
        ids.sort();
        ids
    };
    assert_eq!(rule(json!({"field": "filmStock", "op": "contains", "value": "hp5"})), vec![b]);
    assert_eq!(rule(json!({"field": "text", "op": "contains", "value": "portra"})), vec![a, d]);
    assert_eq!(rules::field_group("filmStock"), Some("Camera Info"));
    assert!(!revision::field_reads_develop("filmStock"));
}

/// A device sets the film while another, not yet synced, gives the same photo a title: both stay.
#[test]
fn sync_keeps_the_film_beside_another_devices_title() {
    let mut base = Catalog::new();
    let id = photo(&mut base, "scan.jpg", "2026-01-01");
    let (mut here, mut there) = (base.clone(), base);
    let mut m = there.photo(id).unwrap().meta.clone();
    m.set_film_stock("Kodak Portra 400");
    let remote = Op::SetMeta { id, meta: Box::new(m) };
    there.apply(remote.clone()).unwrap();

    let mut out = Outbox::default();
    let mut m = here.photo(id).unwrap().meta.clone();
    m.title = "Lake".into();
    let op = Op::SetMeta { id, meta: Box::new(m) };
    let inverse = here.apply(op.clone()).unwrap();
    out.record(&op, &inverse, &here);

    let merged = out.merge_remote(&remote).unwrap();
    here.apply(merged).unwrap();
    let m = &here.photo(id).unwrap().meta;
    assert_eq!((m.film_stock(), m.title.as_str()), ("Kodak Portra 400", "Lake"));
}
