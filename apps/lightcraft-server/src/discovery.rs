//! Announcing the server on the local network, so a device finds it without being told its address.
//!
//! While the server listens on a network address it registers a `_lightbites._tcp` service over mDNS (Bonjour, the
//! pure-Rust `mdns-sd`). The LightBites apps browse for that type and list what answers in Settings ▸ Sync; typing an
//! address, scanning a code and the iCloud list stay as they were. The announcement says only what a person needs to
//! pick the server: its name, the host name and port to reach it, and its version. No user names, no library facts.
//!
//! The service's records live [`TTL`] seconds, so a server that is killed (and can't say goodbye) leaves the list soon.
//! Nothing is announced when the server listens on this computer only, or inside a container (its network can't carry
//! multicast to the real one: set `LIGHTCRAFT_DISCOVERY=on` for host networking), or when `LIGHTCRAFT_DISCOVERY=off`
//! (`--discovery off`). `--name`/`$LIGHTCRAFT_NAME` set the name shown (default: the computer's name).

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};

use crate::brand;

/// The service type the apps browse for.
pub const SERVICE_TYPE: &str = "_lightbites._tcp.local.";
/// Version of the TXT keys (`v`): new keys are added without bumping it, a changed meaning bumps it.
const TXT_VERSION: &str = "1";
/// Seconds the records live: a server that is gone without a goodbye leaves the apps' lists within this.
const TTL: u32 = 120;

/// A running announcement; dropping it says goodbye so devices drop the server at once.
pub struct Announcement {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Drop for Announcement {
    fn drop(&mut self) {
        if let Ok(done) = self.daemon.unregister(&self.fullname) {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }
        let _ = self.daemon.shutdown();
    }
}

/// Announce the server listening on `listen`, unless it shouldn't be (`decide`). `name` is the name to show, `setting` the
/// `--discovery` / `$LIGHTCRAFT_DISCOVERY` value. A machine that can't send multicast is logged, never an error.
pub fn announce(data: &Path, listen: SocketAddr, name: Option<String>, setting: Option<String>) -> Option<Announcement> {
    let container = Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists();
    if let Err(why) = decide(listen, setting.as_deref(), container) {
        log::info!("not announcing the server on the network: {why}");
        return None;
    }
    let name = name.map(|n| clean_name(&n)).filter(|n| !n.is_empty()).unwrap_or_else(|| clean_name(&computer_name()));
    let info = match service(listen, &name, &server_id(data), env!("LIGHTCRAFT_BUILD_VERSION")) {
        Ok(i) => i,
        Err(e) => {
            log::warn!("can't announce the server on the network: {e}");
            return None;
        }
    };
    let fullname = info.get_fullname().to_string();
    let started = ServiceDaemon::new().and_then(|d| {
        // (the address a device is told is a host name: IPv6 link-local ones would only complicate it)
        d.disable_interface(IfKind::IPv6)?;
        // (127.0.0.1 is no address for another device to try)
        d.disable_interface(IfKind::LoopbackV4)?;
        d.register(info)?;
        Ok(d)
    });
    match started {
        Ok(daemon) => {
            log::info!("announcing \"{name}\" on the network ({SERVICE_TYPE} port {}), so the apps there can find it", listen.port());
            Some(Announcement { daemon, fullname })
        }
        Err(e) => {
            log::warn!("can't announce the server on the network: {e}");
            None
        }
    }
}

/// Whether to announce a server listening on `listen`, or the reason not to. `setting`: `off`/`0`/`false`/`no` never,
/// `on`/`1`/`true`/`yes` even in a container, anything else automatic.
pub fn decide(listen: SocketAddr, setting: Option<&str>, container: bool) -> Result<(), &'static str> {
    match setting.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("off" | "0" | "false" | "no") => return Err("it is turned off"),
        Some("on" | "1" | "true" | "yes") => {}
        _ if container => return Err("in a container multicast doesn't reach the network (use host networking and LIGHTCRAFT_DISCOVERY=on)"),
        _ => {}
    }
    if listen.ip().is_loopback() { Err("the server listens on this computer only") } else { Ok(()) }
}

/// The service to register for a server on `listen`: an unspecified address (`0.0.0.0`) is announced on every interface
/// (and follows them when they change), a specific one on that address only.
pub fn service(listen: SocketAddr, name: &str, id: &str, version: &str) -> Result<ServiceInfo, String> {
    // (the host name is ours, not the computer's: the system's own record for that name would be two answers to one question)
    let host = format!("{}-{id}.local.", brand::slug());
    let ip = if listen.ip().is_unspecified() { String::new() } else { listen.ip().to_string() };
    let port = listen.port().to_string();
    let txt = [("v", TXT_VERSION), ("ver", version), ("host", host.trim_end_matches('.')), ("port", port.as_str())];
    let mut info = ServiceInfo::new(SERVICE_TYPE, name, &host, ip.as_str(), listen.port(), &txt[..]).map_err(|e| e.to_string())?;
    if ip.is_empty() {
        info = info.enable_addr_auto();
    }
    info.set_host_ttl(TTL).and_then(|()| info.set_other_ttl(TTL)).map_err(|e| e.to_string())?;
    Ok(info)
}

/// A name for a service instance: no control characters, at most 60 bytes (a DNS label holds 63).
fn clean_name(raw: &str) -> String {
    let mut s: String = raw.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string();
    while s.len() > 60 {
        s.pop();
    }
    s
}

/// What people call this computer: "Elias's Mac Studio" on a Mac, the host name elsewhere.
fn computer_name() -> String {
    let run = |cmd: &str, args: &[&str]| {
        let out = std::process::Command::new(cmd).args(args).output().ok().filter(|o| o.status.success())?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
    };
    let named = if cfg!(target_os = "macos") { run("scutil", &["--get", "ComputerName"]) } else { None };
    named.or_else(|| run("hostname", &[])).unwrap_or_else(|| format!("{} Server", brand::PRODUCT))
}

/// Six hex digits that stay with the data folder, so the host name a device saved stays the same across restarts.
fn server_id(data: &Path) -> String {
    let file = data.join("server-id");
    if let Ok(text) = std::fs::read_to_string(&file) {
        let text = text.trim();
        if text.len() == 6 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return text.to_ascii_lowercase();
        }
    }
    let mut bytes = [0u8; 3];
    if getrandom::fill(&mut bytes).is_err() {
        let pid = std::process::id().to_le_bytes();
        bytes = [pid[0], pid[1], pid[2]];
    }
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    if let Err(e) = std::fs::write(&file, &id) {
        log::debug!("can't keep the server's network id in {}: {e}", file.display());
    }
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_server_on_the_network_is_announced_and_one_on_this_computer_only_is_not() {
        assert!(decide(addr("0.0.0.0:8080"), None, false).is_ok());
        assert!(decide(addr("192.168.1.23:8080"), None, false).is_ok());
        assert!(decide(addr("[::]:8080"), None, false).is_ok());
        assert!(decide(addr("127.0.0.1:8080"), None, false).is_err());
        assert!(decide(addr("[::1]:8080"), None, false).is_err());
        // (nothing could use it there, whatever the setting)
        assert!(decide(addr("127.0.0.1:8080"), Some("on"), false).is_err());
    }

    #[test]
    fn it_can_be_turned_off_and_a_container_must_ask_for_it() {
        for off in ["off", "OFF", " 0 ", "false", "no"] {
            assert!(decide(addr("0.0.0.0:8080"), Some(off), false).is_err(), "{off}");
        }
        assert!(decide(addr("0.0.0.0:8080"), None, true).is_err());
        assert!(decide(addr("0.0.0.0:8080"), Some("auto"), true).is_err());
        assert!(decide(addr("0.0.0.0:8080"), Some("on"), true).is_ok());
        assert!(decide(addr("0.0.0.0:8080"), Some("on"), false).is_ok());
    }

    #[test]
    fn the_service_says_the_name_the_way_in_and_nothing_else() {
        let info = service(addr("0.0.0.0:8123"), "Elias's Mac", "3f2a9c", "0.21.4").unwrap();
        assert_eq!(info.get_type(), SERVICE_TYPE);
        assert_eq!(info.get_port(), 8123);
        assert!(info.is_addr_auto(), "0.0.0.0 follows the computer's interfaces");
        let txt: std::collections::BTreeMap<_, _> = info.get_properties().iter().map(|p| (p.key().to_string(), p.val_str().to_string())).collect();
        assert_eq!(txt.get("v").map(String::as_str), Some("1"));
        assert_eq!(txt.get("ver").map(String::as_str), Some("0.21.4"));
        assert_eq!(txt.get("port").map(String::as_str), Some("8123"));
        assert_eq!(txt.get("host").map(String::as_str), Some(format!("{}-3f2a9c.local", brand::slug()).as_str()));
        assert_eq!(txt.len(), 4, "no user names, no library facts: {txt:?}");
        assert!(info.get_fullname().ends_with("._lightbites._tcp.local."), "{}", info.get_fullname());
    }

    #[test]
    fn a_server_bound_to_one_address_announces_that_address_only() {
        let info = service(addr("192.168.1.23:8080"), "Home", "000001", "0.21.4").unwrap();
        assert!(!info.is_addr_auto());
        assert_eq!(info.get_addresses().iter().map(ToString::to_string).collect::<Vec<_>>(), ["192.168.1.23"]);
    }

    #[test]
    fn names_are_cleaned_and_cut_at_a_character() {
        assert_eq!(clean_name("  Home\u{7}\nserver "), "Homeserver");
        assert_eq!(clean_name("\u{1}\u{2}"), "");
        let long = "é".repeat(100);
        let cut = clean_name(&long);
        assert!(cut.len() <= 60 && cut.chars().all(|c| c == 'é') && !cut.is_empty());
        // (a name a DNS label can carry is a name the service accepts)
        assert!(service(addr("0.0.0.0:8080"), &cut, "000001", "1").is_ok());
        assert!(service(addr("0.0.0.0:8080"), "a.b\\c", "000001", "1").is_ok(), "dots and backslashes are escaped");
    }

    #[test]
    fn the_id_is_made_once_and_kept_with_the_data_folder() {
        let dir = std::env::temp_dir().join(format!("lc-discovery-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = server_id(&dir);
        assert_eq!(first.len(), 6);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(server_id(&dir), first);
        // (a damaged file is replaced, not trusted)
        std::fs::write(dir.join("server-id"), "not an id").unwrap();
        let again = server_id(&dir);
        assert_eq!(again.len(), 6);
        assert_eq!(std::fs::read_to_string(dir.join("server-id")).unwrap(), again);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
