//! A native frontend's own shader effects through a sync server: the `shader-effects` document (docs/sync.md, "Shader
//! effects of a native frontend").

use super::*;

fn fx(name: &str) -> String {
    format!("@effect user_{name} | {name} | Yours | made on a test\nreturn c;\n")
}

fn add(s: &mut Session, id: &str) -> Value {
    s.execute("shaderEffects.add", &json!({"effects": [{"id": id, "fx": fx(id)}]})).unwrap()
}

fn ids(s: &mut Session) -> Vec<String> {
    let list = s.execute("shaderEffects.list", &json!({})).unwrap();
    let mut v: Vec<String> = list["effects"].as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap().to_string()).collect();
    v.sort();
    v
}

fn settle(a: &mut Session, b: &mut Session, f: &mut Fake) {
    sync(a, f);
    sync(b, f);
    sync(a, f);
}

#[test]
fn shader_effects_follow_the_user_to_their_other_devices() {
    let mut f = Fake::new();
    let (mut a, mut b, root) = two_devices("shader-effects", &mut f);
    let generation = b.shader_effects_generation();
    assert_eq!(add(&mut a, "user_aa")["added"], json!(["user_aa"]));
    settle(&mut a, &mut b, &mut f);
    assert_eq!(ids(&mut b), ["user_aa"], "made on A, here on B");
    assert_ne!(b.shader_effects_generation(), generation, "a frontend hears that they changed");
    assert_eq!(b.execute("shaderEffects.list", &json!({})).unwrap()["effects"][0]["fx"], fx("user_aa"), "with its text");
    // added on both while apart, one of them the same effect: each kept once
    add(&mut a, "user_bb");
    add(&mut b, "user_cc");
    add(&mut b, "user_bb");
    settle(&mut a, &mut b, &mut f);
    for s in [&mut a, &mut b] {
        assert_eq!(ids(s), ["user_aa", "user_bb", "user_cc"]);
    }
    assert_eq!(add(&mut a, "user_aa")["added"], json!([]), "one that is there already changes nothing");
    // a removal goes everywhere
    assert_eq!(b.execute("shaderEffects.remove", &json!({"ids": ["user_aa", "user_zz"]})).unwrap()["removed"], 1);
    settle(&mut a, &mut b, &mut f);
    assert_eq!(ids(&mut a), ["user_bb", "user_cc"]);
    // kept in the library: the same when it is opened again
    drop(a);
    let mut a = open(&root.join("a"));
    assert_eq!(ids(&mut a), ["user_bb", "user_cc"]);
    // quiet when nothing changed
    let before = f.requests.len();
    settle(&mut a, &mut b, &mut f);
    assert!(!f.requests[before..].iter().any(|r| r.starts_with("PUT /api/docs/shader-effects")), "{:?}", &f.requests[before..]);
    let _ = std::fs::remove_dir_all(&root);
}

/// What a server (or another device) sends is data: an effect whose id or text isn't one, or that repeats an id, is
/// left out and the others are kept; past 200 the rest are left out.
#[test]
fn shader_effects_from_elsewhere_are_checked() {
    let mut f = Fake::new();
    let (mut a, root, _) = first_device("shader-effects-hostile", &mut f);
    let mut items = vec![
        json!({"id": "user_ok", "fx": fx("ok"), "extra": "dropped"}),
        json!({"id": "../escape", "fx": fx("escape")}),
        json!({"id": "user_long", "fx": "x".repeat(crate::shader_effects::FX_MAX + 1)}),
        json!({"id": "user_number", "fx": 3}),
        json!({"id": "user_ok", "fx": fx("again")}),
        json!("not an object"),
    ];
    items.extend((0..300).map(|i| json!({"id": format!("user_{i}"), "fx": fx("many")})));
    f.docs.insert("shader-effects".into(), proto::Doc { version: 1, items: Value::Array(items) });
    sync(&mut a, &mut f);
    let list = a.execute("shaderEffects.list", &json!({})).unwrap();
    let effects = list["effects"].as_array().unwrap();
    assert_eq!(effects.len(), crate::shader_effects::KEEP_MAX);
    assert_eq!(effects[0], json!({"id": "user_ok", "fx": fx("ok")}), "the first one kept, as {{id, fx}} only");
    assert!(!effects.iter().any(|e| ["../escape", "user_long", "user_number"].contains(&e["id"].as_str().unwrap())));
    // full: a new one is refused, one there already is not
    let full = a.execute("shaderEffects.add", &json!({"effects": [{"id": "user_new", "fx": fx("new")}]})).unwrap_err().to_string();
    assert!(full.contains("limit:"), "{full}");
    assert!(a.execute("shaderEffects.add", &json!({"effects": [{"id": "user_ok", "fx": fx("ok")}]})).is_ok());
    // what a frontend asks to add is checked too
    assert!(a.execute("shaderEffects.add", &json!({"effects": [{"id": "a b", "fx": "x"}]})).is_err());
    assert!(a.execute("shaderEffects.add", &json!({})).is_err());
    // a damaged item in the library's file is set aside, the others are kept
    drop(a);
    let file = root.join("a").join(crate::shader_effects::FILE);
    std::fs::write(&file, serde_json::to_vec(&json!([{"id": "user_kept", "fx": fx("kept")}, {"id": 7}])).unwrap()).unwrap();
    let mut a = open(&root.join("a"));
    assert_eq!(ids(&mut a), ["user_kept"]);
    let set_aside =
        std::fs::read_dir(root.join("a")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("shader-effects.json.corrupt-"));
    assert!(set_aside, "the damaged file is kept aside");
    let _ = std::fs::remove_dir_all(&root);
}

/// A server from before the document answers 404: the effects stay on each device, and the rest of the sync goes on.
#[test]
fn a_server_without_shader_effects_leaves_them_on_the_device() {
    let mut f = Fake::new();
    f.unknown_docs.push("shader-effects");
    let (mut a, mut b, root) = two_devices("shader-effects-old", &mut f);
    add(&mut a, "user_aa");
    a.execute("export.savePreset", &json!({"name": "Web", "params": {"format": "jpeg"}})).unwrap();
    let st = sync(&mut a, &mut f);
    assert_eq!(st["state"], "idle", "{st}");
    sync(&mut b, &mut f);
    assert!(ids(&mut b).is_empty());
    assert!(b.export_presets.iter().any(|p| p.name == "Web"), "the other documents sync as ever");
    assert_eq!(ids(&mut a), ["user_aa"]);
    let _ = std::fs::remove_dir_all(&root);
}

/// Signing out takes the account's effects out of the library with the other shared documents.
#[test]
fn signing_out_takes_the_shader_effects_with_it() {
    let mut f = Fake::new();
    let (mut a, root, _) = first_device("shader-effects-out", &mut f);
    add(&mut a, "user_aa");
    sync(&mut a, &mut f);
    a.execute("sync.signOut", &json!({"confirm": true})).unwrap();
    a.sync_sign_out_wait_with(10_000, &mut |t| f.handle(t));
    assert!(ids(&mut a).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}
