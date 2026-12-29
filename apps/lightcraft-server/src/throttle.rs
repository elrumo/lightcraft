//! Slowing down password guessing: failed sign-ins are counted by client address and by user
//! name. The first [`FREE_TRIES`] failures in a row cost nothing (typos); after that every
//! further try has to wait, doubling from a second up to [`MAX_WAIT`]. A successful sign-in
//! clears its counters, and a day without a failure forgets them.
//!
//! A try is counted before its password is looked at ([`Throttle::attempt`]), under the same lock
//! that says whether it may go ahead: tries sent at the same moment are counted one after the
//! other, not all let through because none has failed yet.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

pub const FREE_TRIES: u32 = 5;
pub const MAX_WAIT: Duration = Duration::from_secs(15 * 60);
/// A counter with no failure for this long starts over.
const FORGET: Duration = Duration::from_secs(24 * 3600);
/// Counters kept at most. Past it the ones with the fewest failures make room (the oldest first among equals), so
/// filling the table with new names doesn't wipe the counter of an account being guessed at.
const KEPT: usize = 10_000;

/// Failures in a row for one key.
struct Fails {
    count: u32,
    /// When the next try is allowed.
    next: Instant,
    last: Instant,
}

#[derive(Default)]
pub struct Throttle {
    fails: HashMap<String, Fails>,
}

impl Throttle {
    /// How long these keys must wait before trying again (`None`: go ahead).
    pub fn wait(&self, keys: &[String]) -> Option<Duration> {
        let now = Instant::now();
        keys.iter().filter_map(|k| self.fails.get(k)).filter_map(|f| f.next.checked_duration_since(now)).filter(|d| !d.is_zero()).max()
    }

    /// Let a try go ahead and count it as failed, until [`Throttle::succeeded`] or [`Throttle::refund`] says otherwise.
    /// `Err`: these keys must wait this long, and nothing was counted.
    pub fn attempt(&mut self, keys: &[String]) -> Result<(), Duration> {
        if let Some(wait) = self.wait(keys) {
            return Err(wait);
        }
        self.failed(keys);
        Ok(())
    }

    pub fn failed(&mut self, keys: &[String]) {
        let now = Instant::now();
        self.make_room(keys.len());
        for k in keys {
            let f = self.fails.entry(k.clone()).or_insert(Fails { count: 0, next: now, last: now });
            if now.saturating_duration_since(f.last) >= FORGET {
                f.count = 0;
            }
            f.count = f.count.saturating_add(1);
            f.last = now;
            if f.count > FREE_TRIES {
                let wait = Duration::from_secs(1u64 << (f.count - FREE_TRIES - 1).min(20)).min(MAX_WAIT);
                f.next = now + wait;
            }
        }
    }

    /// The try said nothing about the password (the server couldn't check it): it wasn't a failure.
    pub fn refund(&mut self, keys: &[String]) {
        let now = Instant::now();
        for k in keys {
            let Some(f) = self.fails.get_mut(k) else { continue };
            f.count = f.count.saturating_sub(1);
            f.next = now;
            if f.count == 0 {
                self.fails.remove(k);
            }
        }
    }

    pub fn succeeded(&mut self, keys: &[String]) {
        for k in keys {
            self.fails.remove(k);
        }
    }

    /// Room for `n` more counters. A quarter of the table goes at once, so a flood doesn't sort it at every try.
    fn make_room(&mut self, n: usize) {
        if self.fails.len().saturating_add(n) <= KEPT {
            return;
        }
        let now = Instant::now();
        self.fails.retain(|_, f| now.saturating_duration_since(f.last) < FORGET);
        if self.fails.len().saturating_add(n) <= KEPT {
            return;
        }
        let mut order: Vec<(u32, Instant, String)> = self.fails.iter().map(|(k, f)| (f.count, f.last, k.clone())).collect();
        order.sort_unstable();
        for (_, _, k) in order.iter().take(KEPT / 4) {
            self.fails.remove(k);
        }
    }
}

/// The network an address counts as: itself, or for IPv6 its /64. One home or one rented machine has a whole /64 to
/// pick addresses from, so counting single IPv6 addresses would count nothing.
pub fn network(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            IpAddr::V6(Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

/// An address as a proxy writes it: `198.51.100.7`, `198.51.100.7:51234`, `2001:db8::1`, `[2001:db8::1]:51234`.
fn forwarded_ip(s: &str) -> Option<IpAddr> {
    let s = s.trim();
    s.parse::<IpAddr>().ok().or_else(|| s.parse::<SocketAddr>().ok().map(|a| a.ip())).or_else(|| s.strip_prefix('[')?.strip_suffix(']')?.parse().ok())
}

/// The address a request came from, as it is counted ([`network`]): the peer, or — when the peer is this machine or a
/// private network (a reverse proxy such as Caddy) — the last address in its `X-Forwarded-For`. Anything there that
/// isn't an address is ignored: it would be a new name for every try.
pub fn client(peer: Option<SocketAddr>, forwarded: Option<&str>) -> String {
    let Some(peer) = peer else { return "unknown".into() };
    // (listening on `[::]`, an IPv4 peer is `::ffff:172.18.0.3`)
    let ip = peer.ip().to_canonical();
    let proxied = match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local(),
    };
    let named = forwarded.filter(|_| proxied).and_then(|f| f.rsplit(',').next()).and_then(forwarded_ip);
    network(named.unwrap_or(ip)).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(k: &[&str]) -> Vec<String> {
        k.iter().map(|k| k.to_string()).collect()
    }

    #[test]
    fn typos_are_free_guessing_waits() {
        let mut t = Throttle::default();
        let k = keys(&["ip:1", "user:ann"]);
        for _ in 0..FREE_TRIES {
            t.failed(&k);
            assert_eq!(t.wait(&k), None);
        }
        t.failed(&k);
        assert!(t.wait(&k).is_some_and(|w| w <= Duration::from_secs(1)));
        assert!(t.wait(&keys(&["user:ann"])).is_some(), "by name too, from any address");
        assert_eq!(t.wait(&keys(&["ip:2"])), None);
        for _ in 0..40 {
            t.failed(&k);
        }
        assert!(t.wait(&k).is_some_and(|w| w <= MAX_WAIT));
        t.succeeded(&k);
        assert_eq!(t.wait(&k), None);
    }

    /// Tries sent together are each counted before any has been checked: only the free ones and the one that starts the
    /// waiting go ahead.
    #[test]
    fn tries_at_the_same_moment_are_counted_one_by_one() {
        let mut t = Throttle::default();
        let k = keys(&["ip:1", "user:ann"]);
        let ahead = (0..64).filter(|_| t.attempt(&k).is_ok()).count();
        assert_eq!(ahead, FREE_TRIES as usize + 1);
        // the right password clears them
        t.succeeded(&k);
        assert!(t.attempt(&k).is_ok());
        // a check the server couldn't make costs nothing
        t.succeeded(&k);
        for _ in 0..50 {
            assert!(t.attempt(&k).is_ok());
            t.refund(&k);
        }
        assert!(t.fails.is_empty());
    }

    #[test]
    fn a_flood_of_names_does_not_forget_the_account_being_guessed() {
        let mut t = Throttle::default();
        let ann = keys(&["user:ann"]);
        for _ in 0..FREE_TRIES + 8 {
            t.failed(&ann);
        }
        for i in 0..KEPT * 2 {
            t.failed(&[format!("user:made-up-{i}")]);
        }
        assert!(t.fails.len() <= KEPT);
        assert!(t.wait(&ann).is_some_and(|w| w > Duration::from_secs(60)), "still waiting");
    }

    #[test]
    fn a_client_is_its_address_or_the_one_its_proxy_names() {
        let peer = |s: &str| Some(s.parse().unwrap());
        assert_eq!(client(peer("203.0.113.9:5000"), Some("1.2.3.4")), "203.0.113.9", "a public peer can't name another address");
        assert_eq!(client(peer("172.18.0.3:5000"), Some("6.6.6.6, 198.51.100.7")), "198.51.100.7");
        assert_eq!(client(peer("127.0.0.1:5000"), None), "127.0.0.1");
        assert_eq!(client(peer("[::ffff:172.18.0.3]:5000"), Some("198.51.100.7")), "198.51.100.7", "a proxy on IPv4, listening on [::]");
        assert_eq!(client(peer("127.0.0.1:5000"), Some("198.51.100.7:4711")), "198.51.100.7");
        for made_up in ["", "x", "try-1", "198.51.100.7.1", "unknown"] {
            assert_eq!(client(peer("172.18.0.3:5000"), Some(made_up)), "172.18.0.3", "{made_up:?} is no address");
        }
        // one IPv6 network is one client, whichever of its addresses it uses
        let a = client(peer("[2001:db8:1:2::1]:5000"), None);
        assert_eq!(a, client(peer("[2001:db8:1:2:ffff:eeee:dddd:cccc]:5000"), None));
        assert_eq!(a, client(peer("127.0.0.1:5000"), Some("[2001:db8:1:2::9]:80")));
        assert_ne!(a, client(peer("[2001:db8:1:3::1]:5000"), None));
    }
}
