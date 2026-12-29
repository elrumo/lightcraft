//! A data folder the server can't write in (a Docker volume that belongs to someone else): the real program says so,
//! and its health check fails until the folder is repaired. (Before, `serve` said nothing and `health` was content.)
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn server() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_lightcraft-server"));
    c.env("LIGHTCRAFT_PASSWORD", "correct horse").env("LIGHTCRAFT_TELEMETRY", "0").env_remove("LIGHTCRAFT_DATA").env_remove("LIGHTCRAFT_LISTEN");
    c
}

fn mode(dir: &Path, mode: u32) {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn said(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Ask `health` until its answer has `text` in it (a server just started isn't listening yet; a folder found good is
/// taken for good for a moment).
fn health(listen: &str, ok: bool, text: &str) {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let o = server().args(["health", "--listen", listen]).output().unwrap();
        if o.status.success() == ok && said(&o).contains(text) {
            return;
        }
        assert!(Instant::now() < until, "health never answered {ok} ({text}): {} {}", o.status, said(&o));
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_data_folder_it_cannot_write_in_is_said_and_fails_the_health_check() {
    let root: PathBuf = std::env::temp_dir().join(format!("lc-server-data-dir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    mode(&data, 0o555);
    if std::fs::write(data.join("probe"), b"").is_ok() {
        lightcraft_testkit::skip!(System, "these tests run as root, who may write in any folder");
        return;
    }
    let add = server().args(["user", "add", "ann", "--data"]).arg(&data).output().unwrap();
    assert!(!add.status.success());
    let missing = |text: &str| -> Vec<&str> {
        ["can't write in the data folder", "Permission denied", "docs/self-hosting.md"].into_iter().filter(|s| !text.contains(s)).collect()
    };
    assert!(missing(&said(&add)).is_empty(), "`user add` says why: {}", said(&add));

    // (a port that is free now)
    let listen = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    let log = root.join("log");
    let running = Running(
        server()
            .args(["serve", "--listen", &listen, "--data"])
            .arg(&data)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let logged = || std::fs::read_to_string(&log).unwrap();
    health(&listen, false, "can't write in its data folder");
    assert!(missing(&logged()).is_empty() && logged().contains("ERROR"), "the log says it at the start: {}", logged());

    mode(&data, 0o755);
    health(&listen, true, "");
    assert!(logged().contains("can be written again"), "{}", logged());
    mode(&data, 0o555);
    health(&listen, false, "can't write in its data folder");
    assert_eq!(logged().matches("can't write in the data folder").count(), 2, "once each time, not at every check: {}", logged());

    mode(&data, 0o755);
    drop(running);
    let _ = std::fs::remove_dir_all(&root);
}
