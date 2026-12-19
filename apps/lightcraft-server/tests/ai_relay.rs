//! The AI relay: a phone hands an encrypted job to the paired desktop of the same account through the server, over
//! real HTTP. Only that account sees it, a desktop that isn't asking for work is refused at once, the phone's Stop
//! reaches the desktop, and the limits hold.

use std::path::PathBuf;

use lightcraft_server::{Config, Server, accounts};
use serde_json::{Value, json};

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lc-server-ai-relay-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn call(server: &Server, method: &str, path: &str, token: &str, body: Option<Value>) -> (u16, Value) {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).build().into();
    let url = format!("http://{}{path}", server.addr());
    let auth = format!("Bearer {token}");
    let mut r = match method {
        "GET" => agent.get(&url).header("Authorization", &auth).call().unwrap(),
        _ => agent.post(&url).header("Authorization", &auth).send(body.map(|b| b.to_string()).unwrap_or_default().as_bytes()).unwrap(),
    };
    (r.status().as_u16(), serde_json::from_slice(&r.body_mut().read_to_vec().unwrap()).unwrap_or(Value::Null))
}

fn device(server: &Server, user: &str, name: &str) -> String {
    let (status, v) = call(server, "POST", "/api/login", "", Some(json!({"user": user, "password": "correct horse", "device": name})));
    assert_eq!(status, 200, "{v}");
    v["token"].as_str().unwrap().to_string()
}

#[test]
fn a_job_goes_from_the_phone_to_its_own_mac_and_back() {
    let root = temp("trip");
    let data = root.join("data");
    for u in ["ann", "bob"] {
        accounts::set_user(&data, u, "correct horse", false).unwrap();
    }
    let mut cfg = Config::new(&data, "127.0.0.1:0");
    cfg.scan_interval = None;
    cfg.preview_threads = Some(1);
    let server = Server::start(cfg).unwrap();
    let (phone, mac, bob) = (device(&server, "ann", "Ann's iPhone"), device(&server, "ann", "Ann's Mac"), device(&server, "bob", "Bob's Mac"));
    let host = "6F9619FF-8B86-D011-B42D-00C04FC964FF";
    let job = |envelope: &str| Some(json!({"host": host, "envelope": envelope}));

    // no Mac has asked for work: refused at once, not left waiting
    let (status, v) = call(&server, "POST", "/api/ai/jobs", &phone, job("sealed-1"));
    assert_eq!(status, 404, "{v}");
    // the Mac asks (nothing yet), and is now connected for its own account only
    assert_eq!(call(&server, "GET", &format!("/api/ai/hosts/{host}/jobs"), &mac, None).0, 204);
    assert_eq!(call(&server, "POST", "/api/ai/jobs", &bob, job("sealed-x")).0, 404, "Bob can't reach Ann's Mac");

    let (status, v) = call(&server, "POST", "/api/ai/jobs", &phone, job("sealed-1"));
    assert_eq!(status, 202, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(call(&server, "GET", &format!("/api/ai/jobs/{id}"), &bob, None).0, 404, "Bob can't see it");
    assert_eq!(call(&server, "GET", &format!("/api/ai/hosts/{host}/jobs"), &bob, None).0, 204, "nor take it");

    let (status, v) = call(&server, "GET", &format!("/api/ai/hosts/{host}/jobs"), &mac, None);
    assert_eq!((status, v["id"].as_str(), v["envelope"].as_str()), (200, Some(id.as_str()), Some("sealed-1")), "{v}");
    assert_eq!(call(&server, "POST", &format!("/api/ai/jobs/{id}/progress"), &mac, Some(json!({"done": 40, "detail": "painting 8/20"}))).0, 200);
    let (_, v) = call(&server, "GET", &format!("/api/ai/jobs/{id}"), &phone, None);
    assert_eq!(
        (v["state"].as_str(), v["progress"]["done"].as_u64(), v["progress"]["detail"].as_str()),
        (Some("running"), Some(40), Some("painting 8/20")),
        "{v}"
    );
    assert_eq!(call(&server, "POST", &format!("/api/ai/jobs/{id}/result"), &mac, Some(json!({"envelope": "sealed-answer"}))).0, 200);
    let (_, v) = call(&server, "GET", &format!("/api/ai/jobs/{id}"), &phone, None);
    assert_eq!((v["state"].as_str(), v["envelope"].as_str()), (Some("completed"), Some("sealed-answer")), "{v}");

    // Stop on the phone: the Mac hears it at its next progress and its answer is refused
    let (_, v) = call(&server, "POST", "/api/ai/jobs", &phone, job("sealed-2"));
    let id = v["id"].as_str().unwrap().to_string();
    call(&server, "GET", &format!("/api/ai/hosts/{host}/jobs"), &mac, None);
    assert_eq!(call(&server, "POST", &format!("/api/ai/jobs/{id}/cancel"), &phone, None).0, 200);
    assert_eq!(call(&server, "POST", &format!("/api/ai/jobs/{id}/progress"), &mac, Some(json!({"done": 50}))).0, 409);
    assert_eq!(call(&server, "POST", &format!("/api/ai/jobs/{id}/result"), &mac, Some(json!({"envelope": "late"}))).0, 409);
    assert_eq!(call(&server, "GET", &format!("/api/ai/jobs/{id}"), &phone, None).1["state"], "cancelled");

    // at most four open jobs per account
    for n in 0..4 {
        assert_eq!(call(&server, "POST", "/api/ai/jobs", &phone, job(&format!("q{n}"))).0, 202);
    }
    assert_eq!(call(&server, "POST", "/api/ai/jobs", &phone, job("q4")).0, 429);
    // a bad host id, an empty envelope and an envelope over the limit are refused
    assert_eq!(call(&server, "POST", "/api/ai/jobs", &phone, Some(json!({"host": "a/b", "envelope": "e"}))).0, 400);
    assert_eq!(call(&server, "POST", "/api/ai/jobs", &phone, job("")).0, 400);
    assert_eq!(call(&server, "POST", "/api/ai/jobs", &phone, job(&"x".repeat((44 << 20) + 1))).0, 413);
    // and nothing without a sign-in
    assert_eq!(call(&server, "GET", &format!("/api/ai/hosts/{host}/jobs"), "nope", None).0, 401);

    // the directory: a Mac publishes its name and key for its own account, and only that account lists it
    let key = format!("{}=", "A".repeat(43));
    let (status, v) = call(&server, "POST", &format!("/api/ai/hosts/{host}"), &mac, Some(json!({"name": "Ann's Mac\u{7}", "key": key})));
    assert_eq!((status, v["account"].as_str()), (200, Some("ann")), "{v}");
    let (status, v) = call(&server, "GET", "/api/ai/hosts", &phone, None);
    assert_eq!(status, 200, "{v}");
    assert_eq!(v, json!({"account": "ann", "hosts": [{"id": host, "name": "Ann's Mac", "key": key}]}));
    assert_eq!(call(&server, "GET", "/api/ai/hosts", &bob, None).1, json!({"account": "bob", "hosts": []}), "Bob sees none of Ann's");
    assert_eq!(call(&server, "POST", &format!("/api/ai/hosts/{host}"), &mac, Some(json!({"name": "x", "key": "short"}))).0, 400);
    assert_eq!(call(&server, "GET", "/api/ai/hosts", "nope", None).0, 401);

    drop(server);
    let _ = std::fs::remove_dir_all(root);
}
