//! A raw that one device shows from a DNG its own decoder developed (`photo.attachDecoded`), between two libraries through a real
//! server: the other device gets the DNG, and the raw, imported there too, joins that photo (card #1126).

use std::path::{Path, PathBuf};

use lightcraft_catalog::{Photo, PhotoId};
use lightcraft_codecs::{ChromaSubsampling, EncodeImage, EncodeMeta, Samples, TiffCompression, encode_jpeg, encode_tiff};
use lightcraft_engine::Session;
use lightcraft_server::{Config, Server, accounts};
use serde_json::{Value, json};

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-server-stand-ins-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn start(root: &Path) -> Server {
    let data = root.join("data");
    accounts::set_user(&data, "ann", "correct horse", false).unwrap();
    let mut cfg = Config::new(data, "127.0.0.1:0");
    cfg.scan_interval = None;
    cfg.preview_threads = Some(1);
    Server::start(cfg).unwrap()
}

fn library(dir: &Path) -> Session {
    let mut s = Session::new().with_fs();
    s.open_library(dir, false).unwrap();
    s
}

/// A library of its own, signed in to `server`.
fn device(dir: &Path, server: &Server) -> Session {
    let mut s = library(dir);
    sign_in(&mut s, server);
    s
}

fn sign_in(s: &mut Session, server: &Server) {
    let url = format!("http://{}", server.addr());
    s.execute("sync.signIn", &json!({"server": url, "user": "ann", "password": "correct horse", "device": "test"})).unwrap();
    sync(s);
}

fn sync(s: &mut Session) {
    let st = s.execute("sync.now", &json!({"wait": true})).unwrap();
    assert_eq!(st["state"], "idle", "{st}");
}

/// A CR3-shaped raw that only has a preview (no decoder of this build opens it), `name` making its content its own.
fn raw(name: &str) -> Vec<u8> {
    let (w, h) = (96u32, 64u32);
    let px: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, 128, 200]).collect();
    let jpeg = encode_jpeg(&EncodeImage::new(w, h, 3, Samples::U8(&px)), 90, ChromaSubsampling::S444, &EncodeMeta::default()).unwrap();
    let mut b = b"\0\0\0\x18ftypcrx \0\0\0\x01crx isom".to_vec();
    b.extend_from_slice(&((24 + jpeg.len()) as u32).to_be_bytes());
    b.extend_from_slice(b"PRVW\0\0\0\0\0\x01");
    b.extend_from_slice(&(w as u16).to_be_bytes());
    b.extend_from_slice(&(h as u16).to_be_bytes());
    b.extend_from_slice(b"\0\x01");
    b.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
    b.extend_from_slice(&jpeg);
    b.extend_from_slice(&(8 + name.len() as u32).to_be_bytes());
    b.extend_from_slice(b"free");
    b.extend_from_slice(name.as_bytes());
    b
}

fn import(s: &mut Session, root: &Path, on: &str, name: &str) -> Value {
    let card = root.join(on);
    std::fs::create_dir_all(&card).unwrap();
    std::fs::write(card.join(name), raw(name)).unwrap();
    s.execute("library.import", &json!({"paths": [card.join(name).to_string_lossy()], "mode": "copy"})).unwrap()
}

/// What a host does: its own decoder's picture of the raw becomes what the photo is shown from.
fn develop(s: &mut Session, root: &Path, id: PhotoId) {
    let px: Vec<f32> = (0..64 * 48).flat_map(|i| [(i % 64) as f32 / 64.0; 3]).collect();
    let tiff = encode_tiff(&EncodeImage::new(64, 48, 3, Samples::F32(&px)), TiffCompression::None, &EncodeMeta::default()).unwrap();
    let path = root.join("host.tif");
    std::fs::write(&path, tiff).unwrap();
    s.execute("photo.attachDecoded", &json!({"id": id.0, "path": path.to_string_lossy(), "force": true})).unwrap();
}

fn rate(s: &mut Session, id: PhotoId, rating: u8) {
    s.selection = lightcraft_engine::Selection::single(id);
    s.execute("photo.rate", &json!({ "rating": rating })).unwrap();
}

fn only(s: &Session) -> &Photo {
    let mut photos = s.catalog.photos();
    let p = photos.next().unwrap();
    assert!(photos.next().is_none(), "one photo");
    p
}

#[test]
fn a_raw_developed_on_one_device_and_imported_on_another_is_one_photo() {
    let root = temp("joins");
    let server = start(&root);
    let mut a = device(&root.join("a"), &server);
    let r = import(&mut a, &root, "card-a", "DSC_0001.cr3");
    let id = PhotoId(r["imported"][0].as_u64().unwrap());
    develop(&mut a, &root, id);
    let album = a.execute("album.create", &json!({"name": "Trip"})).unwrap()["id"].as_u64().unwrap();
    a.execute("album.addPhotos", &json!({"id": album, "ids": [id.0]})).unwrap();
    rate(&mut a, id, 4);
    sync(&mut a);
    let mut b = device(&root.join("b"), &server);

    // the other device has the DNG, and knows whose raw it is without taking it for one it has
    let p = only(&b).clone();
    let on_a = only(&a).clone();
    assert_eq!((p.id, &p.content_hash, p.format.as_str(), p.rating), (id, &on_a.content_hash, "DNG", 4));
    assert_eq!((p.stand_in_for.as_deref(), p.converted_from.as_deref(), p.imported_raw_hash()), (None, None, None));
    assert_eq!(p.raw_elsewhere(), on_a.raw_hash());
    assert!(p.raw_elsewhere().is_some());

    // another raw is another photo; that one joins
    let r = import(&mut b, &root, "card-b", "DSC_0002.cr3");
    assert!(r["joined"].is_null() && r["imported"][0].as_u64().is_some(), "{r}");
    b.execute("edit.undo", &json!({})).unwrap();
    let r = import(&mut b, &root, "card-b", "DSC_0001.cr3");
    assert_eq!((&r["imported"], &r["joined"]), (&json!([id.0]), &json!([id.0])), "{r}");
    let kept = only(&b).kept_path().unwrap().to_string();
    assert_eq!(std::fs::read(&kept).unwrap(), raw("DSC_0001.cr3"));
    assert!(Path::new(&kept).starts_with(root.join("b")), "{kept}");
    assert_eq!(only(&b).content_hash, on_a.content_hash, "shown from the DNG as before");

    // nothing of it is the other device's: one photo everywhere, with its own raw on each, and edits go both ways
    rate(&mut b, id, 5);
    sync(&mut b);
    sync(&mut a);
    sync(&mut b);
    assert_eq!((only(&a).rating, only(&b).rating), (5, 5));
    assert_eq!((only(&a).kept_path(), only(&b).kept_path()), (on_a.kept_path(), Some(kept.as_str())));
    assert_eq!(a.catalog.album(lightcraft_catalog::AlbumId(album)).unwrap().photos, [id]);
    assert_eq!(b.catalog.album(lightcraft_catalog::AlbumId(album)).unwrap().photos, [id]);
    // opened again, each still knows its raw
    b.persist().unwrap();
    drop(b);
    let mut b = library(&root.join("b"));
    assert_eq!(only(&b).kept_path(), Some(kept.as_str()));
    let r = import(&mut b, &root, "card-b", "DSC_0001.cr3");
    assert_eq!((&r["imported"], &r["duplicates"][0]["existing"]), (&json!([]), &json!(id.0)), "{r}");
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A raw developed by a build that told the other devices nothing: they are told once when the library opens in this one.
#[test]
fn a_raw_developed_before_is_told_when_the_library_opens() {
    let root = temp("before");
    let server = start(&root);
    let mut a = library(&root.join("a"));
    let r = import(&mut a, &root, "card-a", "DSC_0001.cr3");
    let id = PhotoId(r["imported"][0].as_u64().unwrap());
    develop(&mut a, &root, id);
    // (as a build before cards #1105 and #1126 left it)
    let p = a.catalog.photo(id).unwrap().clone();
    let (file_name, source, format) = (p.file_name.clone(), p.source.clone(), Some(p.format.clone()));
    a.catalog.apply(lightcraft_catalog::Op::Relink { id, file_name, source, format, kind: None, converted_from: None }).unwrap();
    a.catalog.apply(lightcraft_catalog::Op::SetDngOrigin { id, origin: None }).unwrap();
    a.execute("library.compact", &json!({})).unwrap();
    sign_in(&mut a, &server);
    a.persist().unwrap();
    drop(a);
    let mut b = device(&root.join("b"), &server);
    assert_eq!(only(&b).raw_elsewhere(), None);

    let mut a = library(&root.join("a"));
    sync(&mut a);
    sync(&mut b);
    assert_eq!(only(&b).raw_elsewhere().map(str::len), Some(16));
    let r = import(&mut b, &root, "card-b", "DSC_0001.cr3");
    assert_eq!((&r["imported"], &r["joined"]), (&json!([id.0]), &json!([id.0])), "{r}");
    only(&b);
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}
