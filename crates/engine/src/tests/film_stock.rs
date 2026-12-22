//! The film a scan was shot on through the commands (`photo.setMeta {filmStock}`, `catalog.filmStocks`, the filter's
//! `filmStock`, photo answers) and through XMP sidecars (`AnalogExif:Film`).

use serde_json::{Value, json};

use super::xmp::{temp_dir, write_png};
use crate::Session;

fn run(s: &mut Session, id: &str, p: Value) -> Value {
    s.execute(id, &p).unwrap_or_else(|e| panic!("{id}: {e}"))
}

#[test]
fn set_meta_sets_lists_filters_and_clears_the_film_stock_in_one_undo_step_each() {
    let mut s = Session::with_demo();
    let ids: Vec<u64> = s.catalog.photos().map(|p| p.id.0).collect();
    let (a, b) = (ids[0], ids[1]);

    // two photos at once, with a title, are one step
    let steps = s.undo.len();
    run(&mut s, "photo.setMeta", json!({"ids": [a, b], "filmStock": "  Kodak Portra 400 ", "title": "Roll 12"}));
    assert_eq!(s.undo.len(), steps + 1);
    let film = |s: &Session, id: u64| s.catalog.photo(lightcraft_catalog::PhotoId(id)).unwrap().meta.film_stock().to_string();
    assert_eq!((film(&s, a), film(&s, b)), ("Kodak Portra 400".into(), "Kodak Portra 400".into()));

    // what a frontend reads: the list for a filter, its choices, the photo itself, the filtered view
    assert_eq!(run(&mut s, "catalog.filmStocks", json!({})), json!({"stocks": [{"name": "Kodak Portra 400", "count": 2}]}));
    assert_eq!(run(&mut s, "library.facets", json!({"field": "filmStock"})), json!([{"value": "Kodak Portra 400", "count": 2}]));
    assert_eq!(run(&mut s, "photo.inspect", json!({"id": a}))["meta"]["film_stock"], json!("Kodak Portra 400"));
    let page = run(&mut s, "catalog.query", json!({"filter": {"filmStock": "kodak portra 400"}}));
    let listed = page["photos"].as_array().unwrap();
    assert_eq!(listed.len(), 2, "{page}");
    assert!(listed.iter().all(|p| p["filmStock"] == json!("Kodak Portra 400")), "{page}");
    let all = run(&mut s, "catalog.query", json!({"filter": {}, "limit": 100000}));
    let unset: Vec<&Value> = all["photos"].as_array().unwrap().iter().filter(|p| ![a, b].contains(&p["id"].as_u64().unwrap())).collect();
    assert!(!unset.is_empty() && unset.iter().all(|p| p.get("filmStock").is_none()), "unset: left out of the answer");

    // left out: kept; "" and null clear; anything else is refused
    run(&mut s, "photo.setMeta", json!({"ids": [a], "title": "Lake"}));
    assert_eq!(film(&s, a), "Kodak Portra 400");
    run(&mut s, "photo.setMeta", json!({"ids": [a], "filmStock": ""}));
    run(&mut s, "photo.setMeta", json!({"ids": [b], "filmStock": null}));
    assert_eq!((film(&s, a), film(&s, b)), (String::new(), String::new()));
    assert!(s.execute("photo.setMeta", &json!({"ids": [a], "filmStock": 400})).is_err());
    assert!(s.execute("photo.setMeta", &json!({"ids": [a], "filmStock": "x".repeat(201)})).is_err());
    run(&mut s, "edit.undo", json!({}));
    assert_eq!(film(&s, b), "Kodak Portra 400", "undo puts it back");

    // copied and pasted with the rest of the photo's metadata
    run(&mut s, "library.select", json!({"ids": [b]}));
    run(&mut s, "photo.copyMetadata", json!({}));
    run(&mut s, "photo.pasteMetadata", json!({"ids": [ids[2]], "fields": ["filmStock"]}));
    assert_eq!(film(&s, ids[2]), "Kodak Portra 400");
}

#[test]
fn the_film_goes_to_the_sidecar_and_comes_back_from_one_another_app_wrote() {
    let src = temp_dir("film-stock");
    write_png(&src.join("scan.png"), 3);
    let sidecar = src.join("scan.xmp");
    // as AnalogExif writes it: its schema's `#` URI, a prefix of its own, and fields LightCraft doesn't keep
    let by_analogexif = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about="" xmlns:ae="http://analogexif.sourceforge.net/ns#" ae:Film="Ilford HP5 Plus" ae:Developer="ID-11"/>
 </rdf:RDF></x:xmpmeta>"#;
    std::fs::write(&sidecar, by_analogexif).unwrap();
    let mut s = Session::new().with_fs();
    run(&mut s, "library.import", json!({"paths": [src.to_string_lossy()]}));
    let id = s.catalog.photos().next().unwrap().id;
    assert_eq!(s.catalog.photo(id).unwrap().meta.film_stock(), "Ilford HP5 Plus");

    run(&mut s, "library.xmpPreferences", json!({"autoWrite": true}));
    run(&mut s, "photo.setMeta", json!({"ids": [id.0], "filmStock": "Kodak Tri-X 400"}));
    let text = std::fs::read_to_string(&sidecar).unwrap();
    let read = lightcraft_meta::parse_xmp(&text).unwrap();
    assert_eq!(read.metadata.film.stock.as_deref(), Some("Kodak Tri-X 400"), "{text}");
    assert!(text.contains(r#"ae:Developer="ID-11""#), "the other app's fields are kept:\n{text}");

    // cleared here, it goes from the file under both of its names (`AnalogExif:Film` and `lc:filmStock`)
    run(&mut s, "photo.setMeta", json!({"ids": [id.0], "filmStock": ""}));
    let text = std::fs::read_to_string(&sidecar).unwrap();
    assert_eq!(lightcraft_meta::parse_xmp(&text).unwrap().metadata.film.stock, None, "{text}");
    assert!(!text.contains("Tri-X") && text.contains(r#"ae:Developer="ID-11""#), "the other app's fields are kept:\n{text}");

    // a film LightCraft never wrote stays: a photo imported before LightCraft read it never had it to clear
    std::fs::write(&sidecar, by_analogexif).unwrap();
    run(&mut s, "photo.rate", json!({"ids": [id.0], "rating": 3}));
    let text = std::fs::read_to_string(&sidecar).unwrap();
    let read = lightcraft_meta::parse_xmp(&text).unwrap().metadata;
    assert_eq!((read.film.stock.as_deref(), read.rating), (Some("Ilford HP5 Plus"), Some(3)), "{text}");
    let _ = std::fs::remove_dir_all(&src);
}

/// A scan of film's camera (from its roll's notes, or set by hand) goes to its sidecar and comes back from it on import; a
/// digital photo's camera is its file's own and stays out of its sidecar (HB-798).
#[test]
fn a_scans_film_camera_goes_to_the_sidecar_and_comes_back() {
    let scans = temp_dir("film-camera-scan");
    let digital = temp_dir("film-camera-digital");
    write_png(&scans.join("scan.png"), 3);
    write_png(&digital.join("photo.png"), 4);
    let mut s = Session::new().with_fs();
    run(&mut s, "library.xmpPreferences", json!({"autoWrite": true}));
    run(&mut s, "library.import", json!({"paths": [scans.to_string_lossy()]}));
    let scan = s.catalog.photos().next().unwrap().id;
    run(&mut s, "library.import", json!({"paths": [digital.to_string_lossy()]}));
    let photo = s.catalog.photos().map(|p| p.id).find(|id| *id != scan).unwrap();

    let shot = json!({"camera": "Nikon FM2", "lens": "Nikkor 50mm f/1.4", "focal": 50, "aperture": 8, "shutter": 0.008, "iso": 400});
    let mut scan_meta = shot.clone();
    scan_meta["ids"] = json!([scan.0]);
    scan_meta["filmStock"] = json!("Ilford HP5 Plus");
    run(&mut s, "photo.setMeta", scan_meta);
    let text = std::fs::read_to_string(scans.join("scan.xmp")).unwrap();
    let m = lightcraft_meta::parse_xmp(&text).unwrap().metadata;
    assert_eq!((m.make.as_deref(), m.model.as_deref(), m.lens_model.as_deref()), (Some("Nikon"), Some("FM2"), Some("Nikkor 50mm f/1.4")), "{text}");
    assert_eq!((m.focal_length, m.f_number, m.iso), (Some(50.0), Some(8.0), Some(400)), "{text}");
    assert!(m.exposure_time.is_some_and(|t| (t - 0.008).abs() < 1e-9), "{text}");

    let mut photo_meta = shot;
    photo_meta["ids"] = json!([photo.0]);
    run(&mut s, "photo.setMeta", photo_meta);
    let text = std::fs::read_to_string(digital.join("photo.xmp")).unwrap();
    assert!(!text.contains("tiff:Make") && !text.contains("FNumber"), "no film, no camera in the sidecar:\n{text}");

    // a library that imports the scan again finds its film camera in the sidecar
    let mut again = Session::new().with_fs();
    run(&mut again, "library.import", json!({"paths": [scans.to_string_lossy()]}));
    let m = &again.catalog.photos().next().unwrap().meta;
    assert_eq!((m.camera.as_str(), m.lens.as_str(), m.film_stock()), ("Nikon FM2", "Nikkor 50mm f/1.4", "Ilford HP5 Plus"));
    assert_eq!((m.focal_mm, m.aperture, m.iso, m.shutter.as_str()), (Some(50.0), Some(8.0), Some(400), "1/125"));
    let _ = std::fs::remove_dir_all(&scans);
    let _ = std::fs::remove_dir_all(&digital);
}

/// What a batch Edit Info starts from: the values the photos share, the fields they differ in, their keywords counted.
#[test]
fn common_meta_says_what_the_photos_share_and_where_they_differ() {
    let mut s = Session::with_demo();
    let ids: Vec<u64> = s.catalog.photos().map(|p| p.id.0).take(3).collect();
    run(
        &mut s,
        "photo.setMeta",
        json!({"ids": ids, "filmStock": "Kodak Portra 400", "creator": "Ada", "keywords": ["Lake", "roll 12"], "aperture": 2.8}),
    );
    run(&mut s, "photo.setMeta", json!({"ids": [ids[0]], "title": "First", "addKeywords": ["sunset"]}));
    run(&mut s, "library.select", json!({"ids": [ids[1]]}));
    let c = run(&mut s, "photo.commonMeta", json!({"ids": ids}));
    assert_eq!(c["count"], json!(3));
    assert_eq!(
        (&c["common"]["filmStock"], &c["common"]["creator"], &c["common"]["aperture"]),
        (&json!("Kodak Portra 400"), &json!("Ada"), &json!(2.8))
    );
    let mixed: Vec<&str> = c["mixed"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(mixed.contains(&"title") && !mixed.contains(&"filmStock"), "{c}");
    assert!(c["common"].get("title").is_none(), "{c}");
    assert_eq!(c["keywords"], json!([{"name": "Lake", "count": 3}, {"name": "roll 12", "count": 3}, {"name": "sunset", "count": 1}]));
    let anchor = s.catalog.photo(lightcraft_catalog::PhotoId(ids[1])).unwrap().date().to_string();
    assert_eq!(c["anchorCaptured"], json!(anchor), "the active photo is the one a new capture time moves");
    let none = run(&mut s, "photo.commonMeta", json!({"ids": []}));
    assert_eq!((none["count"].as_u64(), none["mixed"].as_array().map(Vec::len)), (Some(0), Some(0)));
}

#[test]
fn set_meta_moves_the_capture_times_in_the_same_undo_step() {
    let mut s = Session::with_demo();
    let ids: Vec<u64> = s.catalog.photos().map(|p| p.id.0).take(2).collect();
    let date = |s: &Session, i: u64| s.catalog.photo(lightcraft_catalog::PhotoId(i)).unwrap().date().to_string();
    run(&mut s, "photo.setCaptureTime", json!({"ids": ids, "time": "2020-01-01T10:00:00", "each": true}));
    run(&mut s, "photo.setMeta", json!({"ids": [ids[1]], "captureTime": {"time": "2020-01-01T12:00:00", "each": true}}));
    let steps = s.undo.len();
    run(&mut s, "library.select", json!({"ids": [ids[0]]}));
    run(&mut s, "photo.setMeta", json!({"ids": ids, "title": "Lake", "captureTime": {"time": "2021-06-01T10:00:00"}}));
    assert_eq!(s.undo.len(), steps + 1, "the title and the times are one step");
    assert_eq!(
        (date(&s, ids[0]), date(&s, ids[1])),
        ("2021-06-01T10:00:00".to_string(), "2021-06-01T12:00:00".to_string()),
        "the others keep their spacing"
    );
    run(&mut s, "edit.undo", json!({}));
    assert_eq!(date(&s, ids[0]), "2020-01-01T10:00:00");
    assert!(s.execute("photo.setMeta", &json!({"ids": ids, "captureTime": "soon"})).is_err());
}
