//! The last safety net: if Docker, this program or the whole server stops responding for
//! [`LIMIT`], Usage Lens ends and stays off until somebody switches it on again.
//!
//! Docker is asked through a connection of its own, because the other one may rightly be busy
//! for minutes with measuring one container.

use crate::app::{nap, App};
use crate::broker::Client;
use crate::docker::Query;
use crate::store::OffSwitch;
use crate::sys;
use std::io::Write;
use std::sync::{mpsc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(90);
/// Seconds between questions to Docker.
pub const PROBE: u64 = 15;
/// For writing the note, before the end begins.
const NOTE_TIME: Duration = Duration::from_secs(5);
/// For saving the history.
const SAVE_TIME: Duration = Duration::from_secs(10);

/// What did not respond. The numbers are what the note on the flash drive holds; the pages
/// have the texts for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hang {
    Docker = 1,
    Ourselves = 2,
    Server = 3,
}

#[derive(Default)]
pub struct Guard {
    /// Since when Docker owes us an answer.
    waiting: Mutex<Option<Instant>>,
}

impl Guard {
    /// Keep asking Docker for its containers, which costs it next to nothing. `docker` tells
    /// which Docker is there: a restarted one is another one.
    pub fn probe_docker<Id: PartialEq>(
        &self,
        mut client: Client,
        docker: fn() -> Option<Id>,
        every: u64,
    ) {
        // Docker accepts questions long before it answers any while it starts, and that may
        // take minutes. So each one counts only once it has answered.
        let mut known = None;
        while !sys::stopping() {
            let now = docker();
            if now.is_some() {
                self.wait_since((now == known).then(Instant::now));
                if client.ask(&Query::Containers).is_ok() {
                    known = now;
                }
                self.wait_since(None);
            }
            nap(every);
        }
    }

    fn wait_since(&self, at: Option<Instant>) {
        *self.waiting.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }

    fn waiting(&self) -> Option<Instant> {
        *self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns only when we are asked to stop. Otherwise it ends the program.
    pub fn watch(&self, app: &App, switch: &OffSwitch) {
        let mut checked = Instant::now();
        while !sys::stopping() {
            std::thread::sleep(Duration::from_secs(1));
            let now = Instant::now();
            if let Some(hang) = hanging(now, checked, self.waiting(), app.last_alive()) {
                give_up(hang, switch);
            }
            checked = now;
        }
    }
}

/// When we last looked, since when Docker owes an answer, and when the main loop last ran.
fn hanging(now: Instant, checked: Instant, docker: Option<Instant>, main: Instant) -> Option<Hang> {
    let too_long = |since| now.saturating_duration_since(since) >= LIMIT;
    if too_long(checked) {
        Some(Hang::Server)
    } else if docker.is_some_and(too_long) {
        Some(Hang::Docker)
    } else if too_long(main) {
        Some(Hang::Ourselves)
    } else {
        None
    }
}

/// The note comes first, so that nothing that ends us early can lose it. Everything that could
/// hang as well gets a limited time.
fn give_up(hang: Hang, switch: &OffSwitch) -> ! {
    std::thread::scope(|threads| {
        let (done, noted) = mpsc::channel();
        threads.spawn(move || {
            let result = switch.set(hang as u8);
            let _ = done.send(());
            // Not `eprintln`, which would panic if nobody reads the log any more.
            let _ = writeln!(
                std::io::stderr(),
                "switched itself off, because something did not respond for 90 seconds: {hang:?} {result:?}"
            );
        });
        let _ = noted.recv_timeout(NOTE_TIME);
        // The main thread saves the history and ends us. If it cannot, end without that.
        sys::stop();
        std::thread::sleep(SAVE_TIME);
        std::process::exit(0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    /// Second by second: since when Docker owes an answer, and when the main loop last ran.
    fn gives_up(state: impl Fn(u64) -> (Option<u64>, u64)) -> Option<(u64, Hang)> {
        let start = Instant::now();
        let at = |second| start + Duration::from_secs(second);
        (1..1000).find_map(|second| {
            let (docker, main) = state(second);
            let hang = hanging(at(second), at(second - 1), docker.map(at), at(main))?;
            Some((second, hang))
        })
    }

    #[test]
    fn only_ninety_seconds_without_any_answer_count() {
        assert_eq!(gives_up(|s| (None, s)), None);
        assert_eq!(gives_up(|s| (Some(5), s)), Some((95, Hang::Docker)));
        // Slow again and again, but it does answer.
        assert_eq!(gives_up(|s| (Some(s - s % 89), s - s % 89)), None);
        assert_eq!(
            gives_up(|s| (None, s.min(100))),
            Some((190, Hang::Ourselves))
        );
    }

    #[test]
    fn a_server_that_does_not_let_us_run_counts_too() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(hanging(after(89), start, None, start), None);
        // Nothing else could answer us meanwhile either.
        let late = hanging(after(90), start, Some(start), start);
        assert_eq!(late, Some(Hang::Server));
    }

    #[test]
    fn every_docker_counts_only_after_its_first_answer() {
        use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
        static DOCKER: AtomicU8 = AtomicU8::new(1);
        let guard = Arc::new(Guard::default());
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let shared = guard.clone();
        std::thread::spawn(move || {
            shared.probe_docker(Client::new(ours), || Some(DOCKER.load(Relaxed)), 0)
        });
        let mut to = theirs.try_clone().unwrap();
        let mut question = || {
            let mut wire = [0; docker::WIRE_LEN];
            theirs.read_exact(&mut wire).unwrap();
            assert_eq!(Query::decode(&wire), Some(Query::Containers));
            guard.waiting().is_some()
        };
        let mut answer = |status: u8, body: &str| {
            let size = (body.len() as u32).to_le_bytes();
            to.write_all(&[&[status], &size[..], body.as_bytes()].concat())
                .unwrap();
        };
        let good = "HTTP/1.0 200 OK\r\n\r\n[]";
        // Still starting: however long this takes, it is no reason to give up.
        assert!(!question());
        answer(0, good);
        assert!(question());
        // An error is an answer, and the next silence counts all the same.
        answer(0, "HTTP/1.0 500 Oops\r\n\r\nsorry");
        assert!(question());
        // Restarted between two questions, without us seeing it go.
        DOCKER.store(2, Relaxed);
        answer(0, good);
        assert!(!question());
        answer(1, "connection refused");
        assert!(!question());
        answer(0, good);
        assert!(question());
    }
}
