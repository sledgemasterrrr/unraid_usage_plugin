//! The last safety net: if Docker, this program or the whole server stops responding for
//! [`LIMIT`], Usage Lens ends and stays off until somebody switches it on again.
//!
//! Docker is asked through a connection of its own, because the other one may rightly be busy
//! for minutes with measuring one container.

use crate::app::nap;
use crate::broker::{Client, DockerId, GONE};
use crate::docker::Query;
use crate::store::OffSwitch;
use crate::sys;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// An answer that takes this long means that Docker has enough to do.
const SLOW: Duration = Duration::from_secs(3);
const LIMIT: Duration = Duration::from_secs(90);
/// Seconds between questions to Docker.
pub const PROBE: u64 = 15;
/// For saving the history before a forced end.
const SAVE_TIME: Duration = Duration::from_secs(10);

/// What did not respond. The numbers are what the note on the flash drive holds; the pages
/// have the texts for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hang {
    Docker = 1,
    Ourselves = 2,
    Server = 3,
}

/// On the note while heavy work is under way.
const WORKING: u8 = 4;

pub struct Guard {
    signs: Mutex<Signs>,
    /// The note, once we have it. Tests do without.
    switch: OnceLock<OffSwitch>,
    /// How many pieces of heavy work are under way. Hold this while changing the note.
    work: Mutex<usize>,
    /// We are ending as somebody wished, so the note says nothing any more.
    ending: AtomicBool,
    giving_up: AtomicBool,
    noted: AtomicBool,
}

#[derive(Clone, Copy)]
struct Signs {
    /// When the main loop last came round.
    main: Instant,
    /// Which Docker was last asked by [`Guard::probe_docker`], and since when it owes an answer.
    asked: Option<(DockerId, Instant)>,
    /// Which Docker answered last, and when it did so first.
    known: Option<(DockerId, Instant)>,
    /// Since when we cannot ask Docker any more. Without that, nobody would notice a hang.
    blind: Option<Instant>,
    /// How long Docker took for its last answer.
    took: Duration,
    /// Since when the connection for measuring waits for a list of containers.
    listing: Option<Instant>,
}

impl Signs {
    fn docker_is_slow(&self, now: Instant) -> bool {
        if self.blind.is_some() {
            return true; // for all we know
        }
        let waiting = [self.asked.map(|a| a.1), self.listing];
        let waiting = waiting.into_iter().flatten().min();
        let waiting = waiting.map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
        self.took.max(waiting) >= SLOW
    }

    /// `checked` is when we last looked.
    fn hanging(&self, now: Instant, checked: Instant) -> Option<Hang> {
        let too_long = |since| now.saturating_duration_since(since) >= LIMIT;
        // Docker accepts questions long before it answers any while it starts, and that may
        // take minutes. So each one counts only from its own first answer on.
        let docker = match (self.asked, self.known) {
            (Some((asked, since)), Some((known, first))) if asked == known => {
                too_long(since.max(first))
            }
            _ => false,
        };
        if too_long(checked) {
            Some(Hang::Server)
        } else if docker {
            Some(Hang::Docker)
        } else if too_long(self.main) || self.blind.is_some_and(too_long) {
            Some(Hang::Ourselves)
        } else {
            None
        }
    }
}

impl Default for Guard {
    fn default() -> Self {
        let signs = Signs {
            main: Instant::now(),
            asked: None,
            known: None,
            blind: None,
            took: Duration::ZERO,
            listing: None,
        };
        Self {
            signs: Mutex::new(signs),
            switch: OnceLock::new(),
            work: Mutex::new(0),
            ending: AtomicBool::new(false),
            giving_up: AtomicBool::new(false),
            noted: AtomicBool::new(false),
        }
    }
}

impl Guard {
    fn signs(&self) -> MutexGuard<'_, Signs> {
        self.signs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn keep_note(&self, switch: OffSwitch) {
        let _ = self.switch.set(switch);
    }

    fn work(&self) -> MutexGuard<'_, usize> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note(&self, reason: u8) -> std::io::Result<()> {
        self.switch.get().map_or(Ok(()), |s| s.set(reason))
    }

    /// Heavy work begins, and lasts until the result is dropped. If the server goes down
    /// meanwhile, or we do, the note remains and keeps us from doing the same after every start.
    pub fn heavy_work(&self) -> std::io::Result<HeavyWork<'_>> {
        let mut work = self.work();
        if *work == 0 && self.may_note() {
            self.note(WORKING)?;
        }
        *work += 1;
        Ok(HeavyWork(self))
    }

    /// A reason to be off stays, and after a wished end nothing is to be noted.
    fn may_note(&self) -> bool {
        !self.giving_up.load(SeqCst) && !self.ending.load(SeqCst)
    }

    /// First of all when we are told to end: whatever is under way is not to blame for that.
    pub fn end_of_work(&self) {
        let work = self.work();
        if *work > 0 && self.may_note() {
            let _ = self.note(0);
        }
        self.ending.store(true, SeqCst);
    }

    /// Call whenever the main loop comes round. It needs the state, the disks and the flash
    /// drive for that, so it stands still if any of them does.
    pub fn alive(&self) {
        self.signs().main = Instant::now();
    }

    /// Watch how long Docker takes for its list of containers, whatever comes of it.
    pub fn time_list<T>(&self, ask: impl FnOnce() -> T) -> T {
        let began = Instant::now();
        self.signs().listing = Some(began);
        let answer = ask();
        let mut signs = self.signs();
        signs.listing = None;
        if began.elapsed() >= SLOW {
            signs.took = began.elapsed(); // until the next probe
        }
        answer
    }

    /// Call when Docker answered, whoever asked.
    pub fn docker_answered(&self, docker: Option<DockerId>) {
        let mut signs = self.signs();
        if signs.known.map(|k| k.0) != docker {
            signs.known = docker.map(|id| (id, Instant::now()));
        }
    }

    /// Whether Docker takes long to answer, or did so when it was last asked.
    pub fn docker_is_slow(&self) -> bool {
        self.signs().docker_is_slow(Instant::now())
    }

    /// Keep asking Docker for its containers, which costs it next to nothing.
    pub fn probe_docker(&self, mut client: Client, docker: fn() -> Option<DockerId>, every: u64) {
        while !sys::stopping() {
            if let Some(id) = docker() {
                let began = Instant::now();
                self.signs().asked = Some((id, began));
                let answer = client.ask(&Query::Containers);
                if answer.is_ok() {
                    self.docker_answered(Some(id));
                }
                {
                    let mut signs = self.signs();
                    signs.asked = None;
                    signs.took = began.elapsed();
                }
                if answer.is_err_and(|e| e.starts_with(GONE)) {
                    self.signs().blind = Some(Instant::now());
                    return;
                }
            } else {
                self.signs().took = Duration::ZERO; // the next Docker starts afresh
            }
            nap(every);
        }
    }

    /// Returns only when we are asked to stop. Otherwise it ends the program.
    pub fn watch(&self, writer: Sender<Hang>, stopping: fn() -> bool) {
        let mut checked = Instant::now();
        while !stopping() {
            std::thread::sleep(Duration::from_secs(1));
            if stopping() {
                break; // whatever hangs now, somebody was quicker to switch us off
            }
            let now = Instant::now();
            let signs = *self.signs();
            if let Some(hang) = signs.hanging(now, checked) {
                self.giving_up.store(true, SeqCst);
                let _ = writer.send(hang);
                self.finish_note();
                // The main thread saves the history and ends us. If it cannot, end without that.
                sys::stop();
                std::thread::sleep(SAVE_TIME);
                std::process::exit(0);
            }
            checked = now;
        }
        // Here too, because the main loop may be held up for longer than we are given to stop.
        self.end_of_work();
    }

    /// A thread of its own, because the flash drive may hang as well. It exists from the start,
    /// because a server in trouble may not allow new ones.
    pub fn write_note(&self, hangs: Receiver<Hang>) {
        for hang in hangs {
            // Whoever holds this is stuck at the same flash drive, or done in a moment.
            let work = self.work();
            let result = self.note(hang as u8);
            drop(work);
            self.noted.store(true, SeqCst);
            // Not `eprintln`, which would panic if nobody reads the log any more.
            let _ = writeln!(
                std::io::stderr(),
                "switched itself off, because something did not respond for 90 seconds: {hang:?} {result:?}"
            );
        }
    }

    /// Call before ending: if we are giving up, the note must not get lost. Waits 5 s at most.
    pub fn finish_note(&self) {
        for _ in 0..50 {
            if !self.giving_up.load(SeqCst) || self.noted.load(SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// See [`Guard::heavy_work`].
pub struct HeavyWork<'a>(&'a Guard);

impl Drop for HeavyWork<'_> {
    fn drop(&mut self) {
        let mut work = self.0.work();
        *work -= 1;
        if *work == 0 && self.0.may_note() {
            let _ = self.0.note(0);
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::docker;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    const ONE: DockerId = (1, 0, 0);
    const TWO: DockerId = (2, 0, 0);

    /// Second by second: `asked`, `known` and `main`.
    fn gives_up(
        state: impl Fn(u64) -> (Option<(DockerId, u64)>, Option<(DockerId, u64)>, u64),
    ) -> Option<(u64, Hang)> {
        let start = Instant::now();
        let at = |second| start + Duration::from_secs(second);
        (1..1000).find_map(|second| {
            let (asked, known, main) = state(second);
            let signs = Signs {
                main: at(main),
                asked: asked.map(|(id, t)| (id, at(t))),
                known: known.map(|(id, t)| (id, at(t))),
                blind: None,
                took: Duration::ZERO,
                listing: None,
            };
            Some((second, signs.hanging(at(second), at(second - 1))?))
        })
    }

    #[test]
    fn only_ninety_seconds_without_any_answer_count() {
        let known = Some((ONE, 0));
        assert_eq!(gives_up(|s| (None, known, s)), None);
        let silent = gives_up(|s| (Some((ONE, 5)), known, s));
        assert_eq!(silent, Some((95, Hang::Docker)));
        // Slow again and again, but it does answer.
        let slow = |s| s - s % 89;
        assert_eq!(gives_up(|s| (Some((ONE, slow(s))), known, slow(s))), None);
        let stuck = gives_up(|s| (None, known, s.min(100)));
        assert_eq!(stuck, Some((190, Hang::Ourselves)));
    }

    #[test]
    fn every_docker_counts_only_from_its_first_answer_on() {
        assert_eq!(gives_up(|s| (Some((ONE, 0)), None, s)), None);
        // Restarted between two questions, without us seeing it go.
        assert_eq!(gives_up(|s| (Some((TWO, 0)), Some((ONE, 0)), s)), None);
        // The other connection got the first answer, after a long start.
        let started = gives_up(|s| (Some((TWO, 0)), (s >= 300).then_some((TWO, 300)), s));
        assert_eq!(started, Some((390, Hang::Docker)));
    }

    #[test]
    fn a_server_that_does_not_let_us_run_counts_too() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let signs = Signs {
            main: start,
            asked: Some((ONE, start)),
            known: Some((ONE, start)),
            blind: None,
            took: Duration::ZERO,
            listing: None,
        };
        assert_eq!(signs.hanging(after(89), start), None);
        // Nothing else could answer us meanwhile either.
        assert_eq!(signs.hanging(after(90), start), Some(Hang::Server));
    }

    #[test]
    fn a_slow_docker_is_noticed_while_it_is_slow() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let mut signs = *Guard::default().signs();
        assert!(!signs.docker_is_slow(after(999)));
        signs.asked = Some((ONE, start));
        assert!(!signs.docker_is_slow(after(2)));
        assert!(signs.docker_is_slow(after(3)));
        // It has answered, but how long did that take?
        signs.asked = None;
        signs.took = Duration::from_secs(5);
        assert!(signs.docker_is_slow(after(6)));
        signs.asked = Some((ONE, after(20)));
        assert!(signs.docker_is_slow(after(20)));
        signs.took = Duration::from_millis(20);
        assert!(!signs.docker_is_slow(after(20)));
        signs.blind = Some(start);
        assert!(signs.docker_is_slow(after(20)));
        signs.blind = None;
        // The other connection notices it too, at once and also if it ends with an error.
        signs.listing = Some(after(20));
        assert!(!signs.docker_is_slow(after(22)));
        assert!(signs.docker_is_slow(after(23)));
        let guard = Guard::default();
        assert_eq!(guard.time_list(|| "quick"), "quick");
        assert!(!guard.docker_is_slow());
        let _ = guard.time_list(|| {
            std::thread::sleep(SLOW);
            assert!(guard.docker_is_slow());
            Err::<(), _>("HTTP 500")
        });
        assert!(guard.signs().listing.is_none());
        guard.time_list(|| ());
        assert!(
            guard.docker_is_slow(),
            "only a probe can tell that it is over"
        );
    }

    #[test]
    fn losing_the_connection_for_asking_docker_counts_as_our_own_failure() {
        let guard = Guard::default();
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        guard.probe_docker(Client::new(ours), || Some(ONE), 0);
        let mut signs = *guard.signs();
        let end = signs.blind.unwrap() + LIMIT;
        signs.main = end;
        assert_eq!(signs.hanging(end - Duration::from_secs(1), end), None);
        assert_eq!(signs.hanging(end, end), Some(Hang::Ourselves));
    }

    #[test]
    fn questions_and_answers_are_noted() {
        let guard = Arc::new(Guard::default());
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let shared = guard.clone();
        std::thread::spawn(move || shared.probe_docker(Client::new(ours), || Some(ONE), 0));
        let mut to = theirs.try_clone().unwrap();
        let mut question = || {
            let mut wire = [0; docker::WIRE_LEN];
            theirs.read_exact(&mut wire).unwrap();
            assert_eq!(Query::decode(&wire), Some(Query::Containers));
            let signs = *guard.signs();
            assert_eq!(signs.asked.unwrap().0, ONE);
            signs.known
        };
        let mut answer = |status: u8, body: &str| {
            let size = (body.len() as u32).to_le_bytes();
            to.write_all(&[&[status], &size[..], body.as_bytes()].concat())
                .unwrap();
        };
        assert_eq!(question(), None);
        answer(1, "connection refused");
        assert_eq!(question(), None);
        answer(0, "HTTP/1.0 200 OK\r\n\r\n[]");
        let first = question();
        assert_eq!(first.unwrap().0, ONE);
        // Neither an error nor another answer changes since when it is known.
        answer(0, "HTTP/1.0 500 Oops\r\n\r\nsorry");
        assert_eq!(question(), first);
        answer(0, "HTTP/1.0 200 OK\r\n\r\n[]");
        assert_eq!(question(), first);
    }

    #[test]
    fn the_note_tells_when_we_ended_in_the_middle_of_heavy_work() {
        let path = std::env::temp_dir().join(format!("usagelens-work-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        let start = || {
            let guard = Guard::default();
            guard.keep_note(OffSwitch::open(&path).unwrap());
            guard
        };
        let is_on = || OffSwitch::open(&path).is_ok();
        let guard = start();
        let scan = guard.heavy_work().unwrap();
        let docker = guard.heavy_work().unwrap();
        assert!(!is_on());
        drop(scan);
        assert!(!is_on(), "the other work still goes on");
        drop(docker);
        assert!(is_on());
        // A wished end in the middle of it.
        let scan = guard.heavy_work().unwrap();
        guard.watch(std::sync::mpsc::channel().0, || true);
        assert!(is_on());
        let late = guard.heavy_work().unwrap();
        assert!(is_on());
        drop((scan, late));
        assert!(is_on());
        // Something hangs meanwhile: that reason must win, and stay.
        let guard = start();
        let scan = guard.heavy_work().unwrap();
        guard.giving_up.store(true, SeqCst);
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(Hang::Docker).unwrap();
        drop(sender);
        guard.write_note(receiver);
        drop(scan);
        guard.end_of_work();
        let text = std::fs::read_to_string(path.join("off-switch.txt")).unwrap();
        assert_eq!(text, "Usage Lens off switch: 1\n");
        std::fs::remove_dir_all(&path).unwrap();
    }

    #[test]
    fn a_stop_at_the_last_moment_is_not_a_hang() {
        static ASKED: AtomicBool = AtomicBool::new(false);
        let guard = Guard::default();
        guard.signs().main = Instant::now().checked_sub(LIMIT).unwrap();
        let (sender, hangs) = std::sync::mpsc::channel();
        guard.watch(sender, || ASKED.swap(true, SeqCst)); // told to stop while it sleeps
        assert!(hangs.recv().is_err());
    }

    #[test]
    fn an_end_waits_for_the_note() {
        let path = std::env::temp_dir().join(format!("usagelens-note-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        let switch = OffSwitch::open(&path).unwrap();
        let guard = Guard::default();
        guard.keep_note(switch);
        guard.finish_note(); // nothing to wait for
        guard.giving_up.store(true, SeqCst);
        std::thread::scope(|threads| {
            let (sender, receiver) = std::sync::mpsc::channel();
            threads.spawn(|| guard.write_note(receiver));
            threads.spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                sender.send(Hang::Ourselves).unwrap();
            });
            guard.finish_note();
            assert!(OffSwitch::open(&path).is_err());
        });
        std::fs::remove_dir_all(&path).unwrap();
    }
}
