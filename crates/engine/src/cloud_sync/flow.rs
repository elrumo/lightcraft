//! The bytes of the photo files on their way: a transfer whose connection has gone quiet gives up, one that isn't
//! wanted any more can be stopped, and how fast files arrive.
//!
//! **Going quiet.** A phone that leaves the Wi-Fi a download runs over keeps the connection open and never hears of it
//! again: nothing is refused, reset or closed, so a read waits for ever. Each such transfer kept one of the few places
//! there are ([`super::BLOB_PARALLEL`]), and four of them stopped every download until the app was started again (HB-1039).
//! [`Quiet`] gives every read and write that has no limit of its own one: [`QUIET`] without a single byte is an error,
//! however long the whole file takes. The transfer is then tried again, an original from where it stopped.

use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport};

/// A transfer that gets or sends nothing for this long has lost its connection. (The server answers a photo file from
/// its disk; what may take it longer, an answer it works on, has limits of its own.)
pub(super) const QUIET: Duration = Duration::from_secs(30);

/// Connections of ureq's own kind that give up when they go quiet.
#[derive(Debug)]
pub(super) struct Quiet {
    after: Duration,
    inner: DefaultConnector,
}

impl Quiet {
    pub(super) fn after(after: Duration) -> Quiet {
        Quiet { after, inner: DefaultConnector::default() }
    }
}

impl Connector<()> for Quiet {
    type Out = QuietTransport;

    fn connect(&self, details: &ConnectionDetails, chained: Option<()>) -> Result<Option<QuietTransport>, ureq::Error> {
        Ok(self.inner.connect(details, chained)?.map(|inner| QuietTransport { after: self.after, inner }))
    }
}

#[derive(Debug)]
pub(super) struct QuietTransport {
    after: Duration,
    inner: Box<dyn Transport>,
}

impl QuietTransport {
    /// The time a read or write is given: its own limit when it has one (a wait for the server's answer), else [`Quiet`]'s.
    fn limit(&self, asked: NextTimeout, reason: ureq::Timeout) -> NextTimeout {
        if asked.after.is_not_happening() { NextTimeout { after: self.after.into(), reason } } else { asked }
    }
}

impl Transport for QuietTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let limit = self.limit(timeout, ureq::Timeout::SendBody);
        self.inner.transmit_output(amount, limit)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let limit = self.limit(timeout, ureq::Timeout::RecvBody);
        self.inner.await_input(limit)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

/// The requests to stop, by task id ([`super::Task::id`]: unique in the process).
fn stopped() -> &'static Mutex<HashSet<u64>> {
    static STOPPED: OnceLock<Mutex<HashSet<u64>>> = OnceLock::new();
    STOPPED.get_or_init(Mutex::default)
}

/// Stop the download `task` at its next bytes (an original keeps what has come, and goes on from there).
pub(super) fn stop(task: u64) {
    stopped().lock().unwrap_or_else(PoisonError::into_inner).insert(task);
}

/// `task` has ended.
pub(super) fn ended(task: u64) {
    stopped().lock().unwrap_or_else(PoisonError::into_inner).remove(&task);
}

fn is_stopped(task: u64) -> bool {
    stopped().lock().unwrap_or_else(PoisonError::into_inner).contains(&task)
}

/// Copy a file as it arrives for `task`, counting it ([`speed`]), until it is whole or the task is stopped.
pub(super) fn copy(task: u64, from: &mut dyn Read, to: &mut dyn Write) -> std::io::Result<()> {
    let mut buf = vec![0u8; 64 << 10];
    loop {
        if is_stopped(task) {
            return Err(std::io::Error::other("stopped"));
        }
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(buf.get(..n).unwrap_or(&buf))?;
        meter().lock().unwrap_or_else(PoisonError::into_inner).add(Instant::now(), n as u64);
    }
}

/// How long the speed looks back.
const WINDOW: Duration = Duration::from_secs(5);
/// Bytes that come closer together than this are one entry.
const GRAIN: Duration = Duration::from_millis(250);

/// How fast files arrive: the bytes of the last [`WINDOW`].
#[derive(Debug, Default)]
struct Meter {
    /// When bytes came, and how many (oldest first).
    came: VecDeque<(Instant, u64)>,
}

impl Meter {
    fn add(&mut self, now: Instant, bytes: u64) {
        match self.came.back_mut() {
            Some((t, n)) if now.saturating_duration_since(*t) < GRAIN => *n = n.saturating_add(bytes),
            _ => {
                self.came.push_back((now, bytes));
                self.forget(now);
            }
        }
    }

    fn forget(&mut self, now: Instant) {
        while self.came.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > WINDOW) {
            self.came.pop_front();
        }
    }

    /// Bytes a second over the window, or over the time since they began to come when that is shorter (at least a second:
    /// the first bytes of a file say nothing yet).
    fn speed(&mut self, now: Instant) -> u64 {
        self.forget(now);
        let Some((first, _)) = self.came.front() else { return 0 };
        let over = now.saturating_duration_since(*first).max(Duration::from_secs(1));
        let bytes: u64 = self.came.iter().map(|(_, n)| *n).fold(0, u64::saturating_add);
        (bytes as f64 / over.as_secs_f64()) as u64
    }
}

fn meter() -> &'static Mutex<Meter> {
    static METER: OnceLock<Mutex<Meter>> = OnceLock::new();
    METER.get_or_init(Mutex::default)
}

/// How fast photo files are arriving on this device now, in bytes a second.
pub(super) fn speed() -> u64 {
    meter().lock().unwrap_or_else(PoisonError::into_inner).speed(Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_speed_is_the_last_seconds_and_falls_to_nothing() {
        let mut m = Meter::default();
        let t0 = Instant::now();
        assert_eq!(m.speed(t0), 0, "nothing came");
        // a megabyte a second in small pieces, for eight seconds
        for i in 0..80u64 {
            m.add(t0 + Duration::from_millis(i * 100), 100_000);
        }
        let v = m.speed(t0 + Duration::from_secs(8));
        assert!((900_000..=1_150_000).contains(&v), "{v}");
        assert!(m.came.len() < 40, "pieces that come together are one entry: {}", m.came.len());
        // then the connection goes quiet
        assert_eq!(m.speed(t0 + Duration::from_secs(20)), 0);
        // the very first bytes don't read as an enormous speed
        m.add(t0 + Duration::from_secs(30), 500_000);
        assert_eq!(m.speed(t0 + Duration::from_secs(30)), 500_000);
    }

    #[test]
    fn a_stopped_transfer_ends_at_its_next_bytes_and_keeps_what_came() {
        let task = u64::MAX - 7;
        let mut out = Vec::new();
        copy(task, &mut &b"all of it"[..], &mut out).unwrap();
        assert_eq!(out, b"all of it");
        stop(task);
        let e = copy(task, &mut &b"more"[..], &mut out).unwrap_err();
        assert_eq!((e.to_string().as_str(), out.len()), ("stopped", 9));
        ended(task);
        copy(task, &mut &b"more"[..], &mut out).unwrap();
        assert_eq!(out.len(), 13);
    }
}
