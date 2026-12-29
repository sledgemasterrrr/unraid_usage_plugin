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
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(90);
/// Seconds between questions to Docker.
pub const PROBE: u64 = 15;
/// For saving the history before the end.
const LAST_SAVE: Duration = Duration::from_secs(10);

#[derive(Default)]
pub struct Guard {
    /// Since when Docker owes us an answer.
    waiting: Mutex<Option<Instant>>,
    reason: OnceLock<&'static str>,
}

impl Guard {
    /// Keep asking Docker for its containers, which costs it next to nothing.
    pub fn probe_docker(&self, mut client: Client, present: fn() -> bool, every: u64) {
        // Docker accepts questions long before it answers any while it starts, and that may
        // take minutes. So it counts only once it has answered.
        let mut answered = false;
        while !sys::stopping() {
            if present() {
                self.wait_since(answered.then(Instant::now));
                answered = client.ask(&Query::Containers).is_ok();
                self.wait_since(None);
            } else {
                answered = false;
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
        let mut pulse = Pulse::new(Instant::now());
        while !sys::stopping() {
            std::thread::sleep(Duration::from_secs(1));
            let Some(reason) = pulse.check(Instant::now(), self.waiting(), app.is_free()) else {
                continue;
            };
            let _ = self.reason.set(reason);
            eprintln!("switching itself off because {reason}");
            // The main thread saves the history and ends us. If it cannot, end without that.
            sys::stop();
            std::thread::sleep(LAST_SAVE);
            self.switch_off(switch);
            std::process::exit(0);
        }
    }

    /// Note why, if this is the reason for ending. Must come before the end.
    pub fn switch_off(&self, switch: &OffSwitch) {
        if let Some(Err(e)) = self.reason.get().map(|reason| switch.set(reason)) {
            eprintln!("could not note that Usage Lens is switched off: {e}");
        }
    }
}

/// When everything last responded.
struct Pulse {
    checked: Instant,
    free: Instant,
}

impl Pulse {
    fn new(now: Instant) -> Self {
        Self {
            checked: now,
            free: now,
        }
    }

    /// Call every second. Returns why to give up, if it is time for that.
    fn check(&mut self, now: Instant, docker: Option<Instant>, free: bool) -> Option<&'static str> {
        let late = now.duration_since(self.checked) >= LIMIT;
        self.checked = now;
        if free {
            self.free = now;
        }
        if late {
            Some("the server was too busy to let it run for 90 seconds")
        } else if docker.is_some_and(|since| now.duration_since(since) >= LIMIT) {
            Some("Docker did not answer for 90 seconds")
        } else if now.duration_since(self.free) >= LIMIT {
            Some("it did not respond itself for 90 seconds")
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    /// Second by second: since when Docker owes an answer, and whether we are free.
    fn gives_up(state: impl Fn(u64) -> (Option<u64>, bool)) -> Option<(u64, &'static str)> {
        let start = Instant::now();
        let at = |second| start + Duration::from_secs(second);
        let mut pulse = Pulse::new(start);
        (1..1000).find_map(|second| {
            let (since, free) = state(second);
            let reason = pulse.check(at(second), since.map(at), free)?;
            Some((second, reason))
        })
    }

    #[test]
    fn only_ninety_seconds_without_any_answer_count() {
        assert_eq!(gives_up(|_| (None, true)), None);
        let (second, why) = gives_up(|_| (Some(5), true)).unwrap();
        assert!(second == 95 && why.contains("Docker"), "{second} {why}");
        // Slow again and again, but it does answer.
        assert_eq!(gives_up(|s| (Some(s - s % 89), s % 89 == 0)), None);
        let (second, why) = gives_up(|s| (None, s < 100)).unwrap();
        assert!(second == 189 && why.contains("itself"), "{second} {why}");
    }

    #[test]
    fn a_server_that_does_not_let_us_run_counts_too() {
        let start = Instant::now();
        let mut pulse = Pulse::new(start);
        let after = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(pulse.check(after(89), None, true), None);
        assert_eq!(pulse.check(after(178), None, true), None);
        let why = pulse.check(after(268), None, true).unwrap();
        assert!(why.contains("too busy"), "{why}");
    }

    #[test]
    fn docker_counts_only_after_its_first_answer() {
        let guard = Arc::new(Guard::default());
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let shared = guard.clone();
        std::thread::spawn(move || shared.probe_docker(Client::new(ours), || true, 0));
        let mut question = move || {
            let mut wire = [0; docker::WIRE_LEN];
            theirs.read_exact(&mut wire).unwrap();
            assert_eq!(Query::decode(&wire), Some(Query::Containers));
            theirs.try_clone().unwrap()
        };
        let answer = |mut to: UnixStream| {
            let body = b"HTTP/1.0 200 OK\r\n\r\n[]";
            to.write_all(&[0]).unwrap();
            to.write_all(&(body.len() as u32).to_le_bytes()).unwrap();
            to.write_all(body).unwrap();
        };
        // Still starting: however long this takes, it is no reason to give up.
        let first = question();
        assert_eq!(guard.waiting(), None);
        answer(first);
        let second = question();
        assert!(guard.waiting().is_some());
        // It goes away, for example because somebody restarts it, and must answer once more.
        (&second).write_all(&[1, 1, 0, 0, 0, b'x']).unwrap();
        question();
        assert_eq!(guard.waiting(), None);
    }
}
