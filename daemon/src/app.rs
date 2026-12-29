//! Shared state and the background workers.

use crate::brake::{self, DiskUse, Reason};
use crate::broker::{self, Client};
use crate::config::{Config, Schedule};
use crate::diagnose::diagnose;
use crate::docker::{self, Query, Trouble};
use crate::guard::Guard;
use crate::history::{History, Range};
use crate::library::{self, Scans};
use crate::model::*;
use crate::scan::DiskScan;
use crate::store::{crc32, Cache, Store};
use crate::telemetry::{written, Telemetry};
use crate::{scan, sys, unraid};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SAMPLE_SECS: Time = 60;
const SPACE_SECS: Time = 300;
/// Between questions about what Docker already knows.
const DOCKER_SIZES: Duration = Duration::from_secs(6 * 3600);
/// Leave everything alone that may still be starting.
const QUIET: Duration = Duration::from_secs(600);
const FINDINGS: Duration = Duration::from_secs(600);
/// Look inside a container's own layer only when it is at least this big.
const INSPECT_LAYER_BYTES: u64 = 200 << 20;
/// A container that took longer than this is not looked into further, which takes as long again.
const LONG_MEASURE: Duration = Duration::from_secs(60);
/// Files in a container's layer to look at before a short rest.
const LOOKS_AT_ONCE: u32 = 200;
/// How long a measurement waits for a busy server or Docker before it gives up.
const PATIENCE: Duration = Duration::from_secs(300);
/// Below this the clock has not been set yet (servers without a battery-backed clock).
const SANE_CLOCK: Time = 1_790_000_000;
/// How long to wait for network time when the clock is far behind the history.
const CLOCK_WAIT: Duration = Duration::from_secs(3600);
/// Bits of `App::hold`.
const PARITY: u8 = 1;
const MOVER: u8 = 2;
/// Folders smaller than this are not tracked over time.
const GROWTH_FLOOR: u64 = 1 << 30;
/// What `App::docker_job` can be. Measuring containers is heavy work for Docker, so there is one
/// such job at most, and only because somebody asked for it.
const IDLE: u8 = 0;
const ASKED: u8 = 1;
const RUNNING: u8 = 2;
const STOPPING: u8 = 3;
/// Pause after a scan that did not finish, before trying that disk again by itself.
const SCAN_RETRY: Duration = Duration::from_secs(3600);
const DOCKER_ROOT: &str = "/var/lib/docker";

#[derive(Clone, Debug, Default, Serialize)]
pub struct ScanStatus {
    pub disk: Option<String>,
    pub progress: scan::Progress,
    /// Why scanning is paused, if it is.
    pub waiting: Option<&'static str>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DockerState {
    pub containers: Vec<Container>,
    pub usage: Option<DockerUsage>,
    pub fs: Option<(u64, u64)>,
    pub is_image: bool,
    pub logs: HashMap<ContainerId, u64>,
    pub layers: HashMap<ContainerId, Vec<LayerEntry>>,
    pub findings: Vec<Finding>,
    /// Why Docker cannot be reached.
    pub offline: Option<String>,
    /// Why the last measurement failed. Older sizes stay visible.
    pub measure_error: Option<String>,
    /// When somebody last had all containers measured.
    pub measured: Time,
    /// What a measurement is waiting for.
    pub waiting: Option<Reason>,
    /// While measuring: how many containers are done, and how many there are.
    pub measuring: Option<(usize, usize)>,
}

/// When the Docker worker does what next.
struct DockerPlan {
    sizes: Instant,
    findings: Instant,
}

impl DockerPlan {
    fn new(at: Instant) -> Self {
        Self {
            sizes: at + QUIET,
            findings: at,
        }
    }
}

enum ScanResult {
    /// Not due, or the disk is asleep.
    NotNow,
    Failed,
    Done,
}

#[derive(Default)]
pub struct State {
    pub storage: Storage,
    pub storage_error: Option<String>,
    pub history: History,
    pub scans: Scans,
    pub scan: ScanStatus,
    pub docker: DockerState,
    pub live: IoSample,
}

pub struct App {
    pub config: Config,
    pub roots: Roots,
    pub started: Time,
    state: Mutex<State>,
    pub guard: Guard,
    /// What needs the disks now: [`PARITY`], [`MOVER`], both or nothing.
    hold: AtomicU8,
    /// What all heavy work must wait for.
    brake: Mutex<(Instant, Option<Reason>)>,
    patience: Duration,
    long_measure: Duration,
    /// 0 = none, 1 = awake disks, 2 = all disks.
    scan_request: AtomicU8,
    /// [`IDLE`], [`ASKED`], [`RUNNING`] or [`STOPPING`].
    docker_job: AtomicU8,
}

pub fn now() -> Time {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as Time)
}

/// Sleep in short steps so a stop request is noticed within a second.
pub(crate) fn nap(seconds: u64) {
    for _ in 0..seconds {
        if sys::stopping() {
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn all_devices(disks: &[Disk]) -> Vec<String> {
    disks.iter().flat_map(|d| d.devices.clone()).collect()
}

impl App {
    pub fn new(config: Config, roots: Roots, history: History) -> Self {
        Self {
            config,
            roots,
            started: now(),
            state: Mutex::new(State {
                history,
                ..State::default()
            }),
            guard: Guard::default(),
            hold: AtomicU8::new(0),
            brake: Mutex::new((Instant::now(), None)),
            patience: PATIENCE,
            long_measure: LONG_MEASURE,
            scan_request: AtomicU8::new(0),
            docker_job: AtomicU8::new(IDLE),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn look_around(&self) {
        *self.last_look() = (Instant::now(), brake::server(&self.roots.proc));
    }

    fn last_look(&self) -> MutexGuard<'_, (Instant, Option<Reason>)> {
        self.brake.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Why heavy work must wait now.
    fn brake(&self) -> Option<Reason> {
        if self.guard.docker_is_slow() {
            return Some(brake::SLOW_DOCKER);
        }
        let (at, reason) = *self.last_look();
        reason.or((at.elapsed() >= brake::NEWS_AGE).then_some(brake::NO_NEWS))
    }

    pub fn request_scan(&self, wake: bool) {
        self.scan_request.store(if wake { 2 } else { 1 }, Relaxed);
    }

    /// Measure every container once, or stop doing so.
    pub fn request_docker(&self, stop: bool) {
        if stop {
            self.docker_step(ASKED, IDLE);
            self.docker_step(RUNNING, STOPPING);
        } else {
            self.docker_step(IDLE, ASKED);
        }
    }

    fn docker_step(&self, from: u8, to: u8) -> bool {
        let step = self.docker_job.compare_exchange(from, to, Relaxed, Relaxed);
        step.is_ok()
    }

    pub fn docker_job(&self) -> &'static str {
        match self.docker_job.load(Relaxed) {
            ASKED => "asked",
            RUNNING => "running",
            STOPPING => "stopping",
            _ => "idle",
        }
    }

    // ------------------------------------------------------------ sampling

    /// The main loop. Returns when asked to stop, after a final save.
    pub fn run_sampler(&self, mut store: Store) {
        let mut telemetry = Telemetry::new(self.roots.clone(), self.config.estimate_shares);
        let mut known_free: HashMap<String, (u64, u64)> = HashMap::new();
        let (mut next_sample, mut next_space) = (0, 0);
        let flush_secs = self.config.flush_hours * 3600;
        let mut next_flush = now() + flush_secs;
        let up = Instant::now();
        while !sys::stopping() {
            self.guard.alive();
            self.look_around();
            let now = now();
            // A clock set backwards must not silence us until it catches up.
            next_sample = next_sample.min(now + SAMPLE_SECS);
            next_space = next_space.min(now + SPACE_SECS);
            next_flush = next_flush.min(now + flush_secs);
            // Far behind our own history: more likely an empty clock battery than time travel.
            let behind = now + 86_400 < self.state().history.newest();
            if behind && up.elapsed() < CLOCK_WAIT {
                nap(5);
                continue;
            }
            if now >= next_sample && now >= SANE_CLOCK {
                next_sample = now + SAMPLE_SECS;
                self.sample(&mut telemetry, now);
                // Half-way through a move, a file exists twice.
                if now >= next_space && self.hold.load(Relaxed) & MOVER == 0 {
                    next_space = now + SPACE_SECS;
                    self.sample_space(&mut known_free, now);
                }
            }
            if now >= next_flush {
                next_flush = now + flush_secs;
                self.save(&mut store);
            }
            nap(1);
        }
        self.guard.end_of_work();
        self.save(&mut store);
    }

    fn sample(&self, telemetry: &mut Telemetry, now: Time) {
        let storage = match unraid::read_storage(&self.roots) {
            Ok(storage) => storage,
            Err(e) => {
                self.state().storage_error = Some(e);
                return;
            }
        };
        self.note_hold(&storage);
        let containers = self.state().docker.containers.clone();
        let io = telemetry.sample(now, &containers, &storage);
        let mut state = self.state();
        // Before anyone sees the new disk with the old one's folders.
        state.scans.retain(|name, scan| {
            let replaced = |d: &Disk| d.name == *name && !d.is_still(scan.identity);
            !storage.disks.iter().any(replaced)
        });
        state.storage = storage;
        state.storage_error = None;
        if let Some(io) = io {
            state
                .history
                .record_io(now - SAMPLE_SECS / 2, &sys::utc_offset, &io);
            state.live = io;
        }
    }

    fn note_hold(&self, storage: &Storage) {
        let parity = if storage.parity_busy { PARITY } else { 0 };
        let mover = if storage.mover_running { MOVER } else { 0 };
        self.hold.store(parity | mover, Relaxed);
    }

    fn sample_space(&self, known: &mut HashMap<String, (u64, u64)>, now: Time) {
        let mut disks = self.state().storage.disks.clone();
        known.retain(|name, _| disks.iter().any(|d| d.name == *name));
        for disk in &mut disks {
            // Nothing can change on a sleeping disk, so do not even ask.
            let cached = known.get(&disk.name).copied().filter(|_| disk.asleep);
            let Some((size, free)) = cached.or_else(|| sys::fs_space(&disk.mount)) else {
                continue;
            };
            known.insert(disk.name.clone(), (size, free));
            disk.free = free;
            // For ZFS statfs reports only the top dataset's size; Unraid knows the pool's.
            if disk.fs_type != "zfs" {
                disk.size = size;
            }
        }
        disks.retain(|d| known.contains_key(&d.name));
        self.state()
            .history
            .record_space(now - SAMPLE_SECS / 2, &sys::utc_offset, &disks);
    }

    fn save(&self, store: &mut Store) {
        // Each attempt drops a tenth of the detail, so this always ends.
        for _ in 0..40 {
            let bytes = {
                let mut state = self.state();
                state.history.forget_unused_names();
                state.history.encode()
            };
            match store.save(&bytes) {
                Ok(true) => return,
                Ok(false) => self.state().history.shed(),
                Err(e) => {
                    eprintln!("could not save history: {e}");
                    return;
                }
            }
        }
    }

    // ------------------------------------------------------------ scanning

    /// Scans survive a restart of this service, but not a reboot.
    pub fn restore_scans(&self, cache: &Cache) {
        let scans = cache
            .load()
            .and_then(|b| postcard::from_bytes::<BTreeMap<String, DiskScan>>(&b).ok());
        self.state().scans = scans
            .into_iter()
            .flatten()
            .map(|(disk, scan)| (disk, Arc::new(scan)))
            .collect();
    }

    fn keep_scans(&self, cache: &Cache) {
        let scans = self.state().scans.clone();
        let plain: BTreeMap<&String, &DiskScan> = scans.iter().map(|(k, v)| (k, &**v)).collect();
        let result = postcard::to_allocvec(&plain)
            .map_err(|e| e.to_string())
            .and_then(|b| cache.save(&b).map_err(|e| e.to_string()));
        if let Err(e) = result {
            eprintln!("could not keep scan results: {e}");
        }
    }

    pub fn run_scanner(&self, cache: &Cache) {
        sys::lowest_priority();
        let up = Instant::now();
        let mut failed: HashMap<String, Instant> = HashMap::new();
        let mut restored = true;
        while !sys::stopping() {
            nap(5);
            if restored && self.state().storage.array_started {
                self.forget_other_disks();
                restored = false;
            }
            self.correct_scan_times();
            let request = self.scan_request.swap(0, Relaxed);
            if request == 0 && up.elapsed() < QUIET {
                continue;
            }
            let names: Vec<String> = {
                let state = self.state();
                state.storage.disks.iter().map(|d| d.name.clone()).collect()
            };
            for name in names {
                let resting = failed.get(&name).is_some_and(|t| t.elapsed() < SCAN_RETRY);
                if request == 0 && resting {
                    continue;
                }
                match self.scan_disk(&name, request) {
                    ScanResult::NotNow => {}
                    ScanResult::Failed => drop(failed.insert(name, Instant::now())),
                    ScanResult::Done => {
                        failed.remove(&name);
                        self.forget_other_disks();
                        self.record_growth();
                        self.keep_scans(cache);
                    }
                }
            }
            self.state().scan = ScanStatus::default();
        }
    }

    /// Drop results of disks that are gone or were replaced.
    fn forget_other_disks(&self) {
        let State { storage, scans, .. } = &mut *self.state();
        scans.retain(|name, scan| {
            let same = |d: &Disk| d.name == *name && d.is_still(scan.identity);
            storage.disks.iter().any(same)
        });
    }

    /// After the clock was set back, a scan can seem to lie in the future.
    fn correct_scan_times(&self) {
        let now = now();
        for scan in self.state().scans.values_mut() {
            if scan.finished > now + 60 {
                Arc::make_mut(scan).finished = now;
            }
        }
    }

    /// Identifies the folders left out, so scans with other settings are not compared.
    fn scan_rules(&self) -> u32 {
        use std::os::unix::ffi::OsStrExt;
        let names = self.config.exclude.iter().map(|p| p.as_os_str().as_bytes());
        crc32(&names.flat_map(|n| [n, b"\0"]).collect::<Vec<_>>())
    }

    /// Note the folder sizes of today, to compare them with other days. Only when every disk's
    /// part is there, and together with how far they can be off.
    fn record_growth(&self) {
        let disks = self.state().storage.disks.clone();
        let free: Vec<u64> = disks
            .iter()
            .map(|d| sys::fs_space(&d.mount).map_or(d.free, |s| s.1))
            .collect();
        let devices = all_devices(&disks);
        let written = written(&self.roots, &devices);
        if devices.is_empty() || disks.iter().any(|d| d.devices.is_empty()) {
            return;
        }
        let rules = self.scan_rules();
        let State { scans, history, .. } = &mut *self.state();
        // The disks were scanned one after the other. A folder that moved in between is counted
        // twice or not at all. But whatever moves must be written, so the bytes written since the
        // first of these scans limit the error. Free space covers what is not yet on disk.
        let (mut moved, mut changed, mut folded) = (0u64, 0u64, 0u64);
        let mut identities = Vec::new();
        for (disk, free) in disks.iter().zip(free) {
            let Some(scan) = scans.get(&disk.name) else {
                return;
            };
            if scan.incomplete || scan.unreadable > 0 || scan.rules != rules {
                return;
            }
            folded += scan.fold;
            identities.push(scan.identity);
            let same =
                |d: &String| written.contains_key(d) && written.get(d) == scan.written.get(d);
            if free == scan.free && disk.devices.iter().all(same) {
                continue; // nothing came or went, so it does not matter how old this scan is
            }
            let since_scan = |d| written.get(d)?.checked_sub(*scan.written.get(d)?);
            let Some(bytes) = devices.iter().map(since_scan).sum::<Option<u64>>() else {
                return; // a device was exchanged, or the kernel does not count it
            };
            moved = moved.max(bytes);
            changed += scan.free.abs_diff(free);
        }
        // Far above the possible error, so that what is shown is also about right.
        let smallest = moved.max(changed).saturating_mul(4).saturating_add(folded);
        identities.sort_unstable();
        let mut key = rules.to_le_bytes().to_vec();
        key.extend(identities.iter().flat_map(|i| i.to_le_bytes()));
        let sizes = library::folder_sizes(scans, GROWTH_FLOOR);
        let (at, offset_at) = (now(), &sys::utc_offset);
        history.record_folders(at, offset_at, sizes, GROWTH_FLOOR, crc32(&[&key]), smallest);
    }

    /// Whether this disk may be read now. Decided from Unraid's current state each time, because
    /// a scan of the disk before it may have taken hours.
    fn may_read(&self, name: &str, wake: bool) -> Option<Disk> {
        let storage = unraid::read_storage(&self.roots).ok()?;
        self.note_hold(&storage);
        let disk = storage.disks.into_iter().find(|d| d.name == name)?;
        (storage.array_started && (wake || !disk.asleep)).then_some(disk)
    }

    fn is_due(&self, scan: &DiskScan, now: Time) -> bool {
        let next = self.config.next_scan(scan.finished, sys::utc_offset(now));
        next.is_some_and(|t| now >= t)
    }

    /// Scan one disk if it is due or asked for.
    fn scan_disk(&self, name: &str, request: u8) -> ScanResult {
        let wake = self.config.wake_disks || request == 2;
        let automatic = self.config.schedule != Schedule::Manual;
        let last = self.state().scans.get(name).cloned();
        let due = last.map_or(automatic, |scan| self.is_due(&scan, now()));
        if request == 0 && !due {
            return ScanResult::NotNow;
        }
        let Some(mut disk) = self.may_read(name, wake) else {
            return ScanResult::NotNow;
        };
        // Wait here first: after a long wait the disk may be asleep, or another disk.
        if self.hold.load(Relaxed) != 0 || self.brake().is_some() {
            if !self.wait_for_quiet(name, &scan::Progress::default(), wake, &mut || None) {
                return ScanResult::NotNow;
            }
            match self.may_read(name, wake) {
                Some(fresh) => disk = fresh,
                None => return ScanResult::NotNow,
            }
        }
        let mounts =
            std::fs::read_to_string(self.roots.proc.join("self/mountinfo")).unwrap_or_default();
        // If the disk is not mounted, its path is an empty folder in RAM.
        if !mounts
            .lines()
            .filter_map(scan::parse_mount)
            .any(|(point, ..)| point == disk.mount)
        {
            return ScanResult::Failed;
        }
        let options = scan::Options {
            min_file: self.config.min_file_mb << 20,
            exclude: &self.config.exclude,
            foreign_mounts: &scan::foreign_mounts(&mounts, &disk.mount),
            rest_percent: self.config.rest_percent,
            limits: scan::Limits::for_disks(self.state().storage.disks.len()),
        };
        let mut disk_use = DiskUse::new(&self.roots, &disk, Instant::now());
        let mut gate = |progress: &scan::Progress| {
            let mut others = || {
                disk_use
                    .by_others(Instant::now())
                    .then_some(brake::BUSY_DISK)
            };
            self.wait_for_quiet(name, progress, wake, &mut others)
        };
        // From before the scan, so that changes during the scan are noticed too.
        let free = sys::fs_space(&disk.mount).map_or(0, |s| s.1);
        let written = written(&self.roots, &all_devices(&self.state().storage.disks));
        let _work = match self.guard.heavy_work() {
            Ok(work) => work,
            Err(e) => {
                eprintln!("not scanning, because the flash drive cannot be written: {e}");
                return ScanResult::Failed;
            }
        };
        let Some(mut result) = scan::scan(&disk.mount, now(), &options, &mut gate) else {
            return ScanResult::Failed;
        };
        result.free = free;
        result.written = written;
        result.identity = disk.identity;
        result.rules = self.scan_rules();
        self.state().scans.insert(name.to_owned(), Arc::new(result));
        ScanResult::Done
    }

    /// During a scan: report progress, and wait while the server, a parity check, the mover or
    /// `others` need the disks more. `false` ends the scan: we are stopping, or the disk went to sleep meanwhile.
    fn wait_for_quiet(
        &self,
        name: &str,
        progress: &scan::Progress,
        wake: bool,
        others: &mut dyn FnMut() -> Option<Reason>,
    ) -> bool {
        let mut waited = false;
        loop {
            if sys::stopping() {
                return false;
            }
            let waiting = match self.hold.load(Relaxed) {
                0 => self.brake().or_else(&mut *others),
                h if h & PARITY != 0 => Some("parity check"),
                _ => Some("mover"),
            };
            {
                let mut state = self.state();
                state.scan = ScanStatus {
                    disk: Some(name.to_owned()),
                    progress: *progress,
                    waiting,
                };
                let asleep = |d: &Disk| d.name == name && d.asleep;
                if !wake && state.storage.disks.iter().any(asleep) {
                    return false;
                }
            }
            if waiting.is_none() {
                // It may have gone to sleep during the wait, so look again before reading.
                return !waited || self.may_read(name, wake).is_some();
            }
            waited = true;
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    // ------------------------------------------------------------ docker

    pub fn run_docker(&self, mut client: Client) {
        let mut plan = DockerPlan::new(Instant::now());
        while !sys::stopping() {
            if broker::docker_id().is_none() {
                self.docker_step(ASKED, IDLE);
                self.state().docker = DockerState {
                    offline: Some("Docker is not running.".into()),
                    ..DockerState::default()
                };
                plan = DockerPlan::new(Instant::now());
                nap(15);
                continue;
            }
            self.docker_round(&mut client, &mut plan, Instant::now());
            for _ in 0..SAMPLE_SECS {
                if self.docker_job.load(Relaxed) == ASKED {
                    break;
                }
                nap(1);
            }
        }
    }

    fn docker_round(&self, client: &mut Client, plan: &mut DockerPlan, at: Instant) {
        let began = Instant::now();
        let mut result = self.list_containers(client).map_err(Trouble::Broken);
        self.state().docker.offline = match &result {
            Err(Trouble::Broken(e)) => Some(e.clone()),
            _ => None,
        };
        if result.is_ok() && self.docker_step(ASKED, RUNNING) {
            result = match self.guard.heavy_work() {
                Ok(_work) => self.measure_docker(client),
                Err(e) => Err(Trouble::Failed(format!(
                    "The flash drive cannot be written: {e}."
                ))),
            };
            self.docker_job.store(IDLE, Relaxed);
            plan.findings = at;
            let mut state = self.state();
            state.docker.measuring = None;
            state.docker.waiting = None;
            state.docker.measure_error = match &result {
                Err(Trouble::Failed(e) | Trouble::GaveWay(e) | Trouble::Broken(e)) => {
                    Some(e.clone())
                }
                _ => None,
            };
        } else if result.is_ok() && at >= plan.sizes && self.brake().is_none() {
            plan.sizes = at + DOCKER_SIZES;
            plan.findings = at;
            result = self.known_sizes(client);
        }
        if let Err(Trouble::Broken(_)) = result {
            // It may be restarting, or busy with what it did not answer. Leave it alone from now
            // on, and let nothing that was asked for before greet it when it comes back.
            self.docker_step(ASKED, IDLE);
            plan.sizes = at + began.elapsed() + QUIET;
        }
        if at >= plan.findings {
            plan.findings = at + FINDINGS;
            self.refresh_findings();
        }
    }

    fn list_containers(&self, client: &mut Client) -> Result<(), String> {
        let docker = broker::docker_id();
        let began = Instant::now();
        let list = client.ask(&Query::Containers)?;
        let took = began.elapsed();
        let mut containers = docker::parse_containers(&list)?;
        // From here on it may be made to work, so the guard must know it.
        self.guard.docker_answered(docker, took);
        let mut state = self.state();
        for c in &mut containers {
            let before = state.docker.containers.iter().find(|old| old.id == c.id);
            c.layer_bytes = before.and_then(|old| old.layer_bytes);
        }
        let exists = |id: &ContainerId| containers.iter().any(|c| c.id == *id);
        state.docker.layers.retain(|id, _| exists(id));
        state.docker.logs.retain(|id, _| exists(id));
        state.docker.containers = containers;
        Ok(())
    }

    /// What Docker already knows, and the log files. The only sizes measured unasked.
    fn known_sizes(&self, client: &mut Client) -> Result<(), Trouble> {
        let containers = self.state().docker.containers.clone();
        let sizes = containers.iter().map(|c| (c.id.clone(), log_bytes(&c.id)));
        let logs = sizes.collect();
        self.state().docker.logs = logs;
        let info = client.ask(&Query::Info)?;
        if !docker::knows_image_sizes(&info).map_err(Trouble::Failed)? {
            return Ok(());
        }
        let images = client.ask(&Query::Images)?;
        let images = docker::parse_usage(&images).map_err(Trouble::Failed)?;
        let mut state = self.state();
        let usage = state.docker.usage.get_or_insert_default();
        usage.layers_bytes = images.layers_bytes;
        usage.images = images.images;
        Ok(())
    }

    /// Everything, because somebody asked for it: one request at a time, with rests.
    fn measure_docker(&self, client: &mut Client) -> Result<(), Trouble> {
        self.give_way()?;
        let mut problems = Vec::new();
        match self.known_sizes(client) {
            Err(Trouble::Failed(e)) => problems.push(format!("Sizes of images: {e}.")),
            Ok(()) | Err(Trouble::Gone) => {}
            end => return end,
        }
        problems.extend(self.measure_containers(client)?);
        let volumes = self.ask_gently(client, &Query::Volumes, &mut Duration::default());
        match volumes.and_then(|body| docker::parse_usage(&body).map_err(Trouble::Failed)) {
            Ok(usage) => {
                let mut state = self.state();
                state.docker.usage.get_or_insert_default().volumes = usage.volumes;
            }
            Err(Trouble::Failed(e)) => problems.push(format!("Sizes of volumes: {e}.")),
            Err(end) => return Err(end),
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Trouble::Failed(problems.join(" ")))
        }
    }

    /// Returns what is wrong if single containers could not be measured.
    fn measure_containers(&self, client: &mut Client) -> Result<Option<String>, Trouble> {
        let mut containers = self.state().docker.containers.clone();
        // The likeliest culprits first, in case somebody stops this half-way.
        let written = self.docker_writes();
        containers.sort_by_key(|c| std::cmp::Reverse(written.get(&c.name).copied()));
        let total = containers.len();
        let mut listed = Instant::now();
        let (mut measured, mut failed) = (0, Vec::new());
        for (done, c) in containers.iter().enumerate() {
            self.state().docker.measuring = Some((done, total));
            match self.measure_container(client, c) {
                Ok(()) => measured += 1,
                Err(Trouble::Gone) => {}
                Err(Trouble::Failed(e)) => failed.push(format!("{}: {e}", c.name)),
                Err(end) => return Err(end),
            }
            // The traffic counters need to know about new containers.
            if listed.elapsed() >= Duration::from_secs(SAMPLE_SECS as u64) {
                self.list_containers(client).map_err(Trouble::Broken)?;
                listed = Instant::now();
            }
        }
        if measured > 0 || total == 0 {
            self.state().docker.measured = now();
        }
        let count = failed.len();
        Ok(failed
            .pop()
            .map(|last| format!("{count} of {total} containers could not be measured. {last}")))
    }

    fn measure_container(&self, client: &mut Client, c: &Container) -> Result<(), Trouble> {
        let mut took = Duration::ZERO;
        let body = match self.ask_gently(client, &Query::Measure(c.id.clone()), &mut took) {
            Err(end @ (Trouble::Stopped | Trouble::GaveWay(_) | Trouble::Broken(_))) => {
                return Err(end)
            }
            answer => answer,
        };
        let bytes = body.as_ref().ok();
        let bytes = bytes.and_then(|b| docker::parse_layer_bytes(b).ok().flatten());
        {
            // Without a new size, the old one would look as if it were from now.
            let mut state = self.state();
            state.docker.layers.remove(&c.id);
            let known = state.docker.containers.iter_mut().find(|k| k.id == c.id);
            if let Some(known) = known {
                known.layer_bytes = bytes;
            }
        }
        let body = body?;
        let bytes = bytes.ok_or(Trouble::Failed("Docker cannot tell its size.".into()))?;
        if bytes >= INSPECT_LAYER_BYTES {
            if took >= self.long_measure {
                return Err(Trouble::Failed(
                    "it is so large that Docker was not made to look for what is in it.".into(),
                ));
            }
            let pid = docker::parse_pid(&body).map_err(Trouble::Failed)?;
            let entries = self.inspect_layer(client, c, pid)?;
            self.state().docker.layers.insert(c.id.clone(), entries);
        }
        Ok(())
    }

    /// For requests that are hard work for Docker: not after a stop, and followed by a rest as
    /// long as the work took, whether it succeeded or not. Adds that time to `took`.
    fn ask_gently(
        &self,
        client: &mut Client,
        query: &Query,
        took: &mut Duration,
    ) -> Result<Vec<u8>, Trouble> {
        self.give_way()?;
        let began = Instant::now();
        let answer = client.ask(query).map_err(Trouble::from);
        *took += began.elapsed();
        if !matches!(answer, Err(Trouble::Broken(_))) {
            self.rest(began.elapsed());
        }
        answer
    }

    /// Wait until neither the server nor Docker is short of anything, but not for ever.
    fn give_way(&self) -> Result<(), Trouble> {
        let began = Instant::now();
        loop {
            if !self.may_go_on() {
                return Err(Trouble::Stopped);
            }
            let reason = self.brake();
            self.state().docker.waiting = reason;
            let Some(reason) = reason else {
                return Ok(());
            };
            if began.elapsed() >= self.patience {
                return Err(Trouble::GaveWay(format!(
                    "Usage Lens stopped measuring to make way for {reason}. Try again at a quieter time."
                )));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn may_go_on(&self) -> bool {
        !sys::stopping() && self.docker_job.load(Relaxed) == RUNNING
    }

    /// Bytes each container wrote into Docker's own storage in the last 24 hours.
    fn docker_writes(&self) -> HashMap<String, u64> {
        let now = now();
        let day = Range {
            from: now - 86_400,
            to: now + 1,
        };
        let report = self.state().history.report(day, 1);
        let writes = report.containers.into_iter();
        writes.map(|c| (c.name, c.value.docker.write)).collect()
    }

    /// Leave Docker and its disk alone for as long as they were just kept busy.
    fn rest(&self, busy: Duration) {
        let until = Instant::now() + busy;
        while self.may_go_on() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(Duration::from_millis(200)));
        }
    }

    fn inspect_layer(
        &self,
        client: &mut Client,
        c: &Container,
        pid: Option<u32>,
    ) -> Result<Vec<LayerEntry>, Trouble> {
        let body = self.ask_gently(
            client,
            &Query::Changes(c.id.clone()),
            &mut Duration::default(),
        )?;
        let paths = docker::parse_changes(&body).map_err(Trouble::Failed)?;
        // Seen through the container's own root, so this works with every storage driver.
        let root = pid.map(|pid| self.roots.proc.join(pid.to_string()).join("root"));
        let (mut looked_at, mut end) = (0, None);
        let mut size_of = |path: &str| {
            use std::os::unix::fs::MetadataExt;
            looked_at += 1;
            if looked_at % LOOKS_AT_ONCE == 0 && end.is_none() {
                std::thread::sleep(Duration::from_millis(2));
                end = self.give_way().err();
            }
            if end.is_some() {
                return None;
            }
            let relative = Path::new(path.trim_start_matches('/'));
            let plain = |c| matches!(c, std::path::Component::Normal(_));
            if !relative.components().all(plain) {
                return None;
            }
            let meta = std::fs::symlink_metadata(root.as_ref()?.join(relative)).ok()?;
            meta.is_file().then(|| meta.blocks() * 512)
        };
        let entries = docker::summarize_layer(&paths, &mut size_of);
        end.map_or(Ok(entries), Err)
    }

    fn refresh_findings(&self) {
        let mounts =
            std::fs::read_to_string(self.roots.proc.join("self/mountinfo")).unwrap_or_default();
        let points: Vec<PathBuf> = mounts
            .lines()
            .filter_map(scan::parse_mount)
            .map(|m| m.0)
            .collect();
        let mut parsed = mounts.lines().filter_map(scan::parse_mount);
        self.state().docker.is_image = parsed.any(|(point, _, source)| {
            point == Path::new(DOCKER_ROOT) && source.starts_with("/dev/loop")
        });
        let (storage, docker, day, share_usage) = {
            let state = self.state();
            let now = now();
            let day = state
                .history
                .report(
                    Range {
                        from: now - 86_400,
                        to: now + 1,
                    },
                    1,
                )
                .containers;
            (
                state.storage.clone(),
                state.docker.clone(),
                day,
                library::share_usage(&state.scans),
            )
        };
        let host_paths = docker
            .containers
            .iter()
            .flat_map(|c| &c.mounts)
            .filter(|m| m.kind == "bind")
            .map(|m| (m.source.clone(), classify(&m.source, &storage, &points)))
            .collect();
        let by_name: HashMap<_, _> = day.into_iter().map(|n| (n.name, n.value)).collect();
        let day_io = docker
            .containers
            .iter()
            .filter_map(|c| Some((c.id.clone(), *by_name.get(&c.name)?)))
            .collect();
        let fs = sys::fs_space(Path::new(DOCKER_ROOT)).filter(|(size, _)| *size > 0);
        let findings = diagnose(&Facts {
            storage: &storage,
            containers: &docker.containers,
            usage: docker.usage.as_ref(),
            docker_fs: fs,
            docker_is_image: docker.is_image,
            log_bytes: &docker.logs,
            layers: &docker.layers,
            host_paths: &host_paths,
            day_io: &day_io,
            share_usage: &share_usage,
        });
        let mut state = self.state();
        state.docker.fs = fs;
        state.docker.findings = findings;
    }
}

/// Where a host path lives, decided from the mount table. Only paths on Unraid's RAM disk or a
/// pool are checked for existence, because looking could wake an array disk.
fn classify(source: &str, storage: &Storage, mount_points: &[PathBuf]) -> HostPath {
    let path = Path::new(source);
    let mount = mount_points
        .iter()
        .filter(|m| path.starts_with(m))
        .max_by_key(|m| m.as_os_str().len());
    let mount = mount.map_or(Path::new("/"), PathBuf::as_path);
    if path.starts_with("/mnt/user") || path.starts_with("/mnt/user0") {
        return HostPath::UserShare;
    }
    if let Some(disk) = storage.disks.iter().find(|d| path.starts_with(&d.mount)) {
        return match disk.kind {
            DiskKind::Array => HostPath::Array,
            DiskKind::Pool if disk.asleep || path.exists() => HostPath::Pool,
            DiskKind::Pool => HostPath::Missing,
        };
    }
    if path.starts_with("/boot") {
        return HostPath::Flash;
    }
    if path.starts_with("/mnt") {
        let in_ram = mount == Path::new("/") || mount == Path::new("/mnt");
        return if in_ram {
            HostPath::Ram
        } else {
            HostPath::External
        };
    }
    HostPath::Other
}

/// Size of a container's log files inside Docker's own folder.
fn log_bytes(id: &ContainerId) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let dir = Path::new(DOCKER_ROOT).join("containers").join(id.as_str());
    let files = |dir: &Path| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries
            .filter_map(|e| Some((e.file_name(), e.metadata().ok()?)))
            .collect::<Vec<_>>()
    };
    let json = files(&dir)
        .into_iter()
        .filter(|(name, _)| name.to_string_lossy().contains("-json.log"));
    let local = files(&dir.join("local-logs")).into_iter();
    json.chain(local)
        .filter(|(_, m)| m.is_file())
        .map(|(_, m)| m.blocks() * 512)
        .sum()
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn disk(name: &str, identity: u32, free: u64) -> Disk {
        Disk {
            name: name.into(),
            kind: DiskKind::Array,
            mount: format!("/mnt/{name}").into(),
            fs_type: "xfs".into(),
            size: 1000 * GB,
            free,
            rotational: true,
            asleep: false,
            devices: vec!["sdb".into()],
            identity,
        }
    }

    /// A scan that found `media` with this many bytes.
    fn scan_of(app: &App, disk: &Disk, media: u64) -> Arc<DiskScan> {
        let folder = scan::Folder {
            name: "media".into(),
            bytes: media,
            ..scan::Folder::default()
        };
        Arc::new(DiskScan {
            root: scan::Folder {
                bytes: media,
                children: vec![folder],
                ..scan::Folder::default()
            },
            finished: now(),
            free: disk.free,
            identity: disk.identity,
            rules: app.scan_rules(),
            fold: scan::FOLD_BYTES,
            ..DiskScan::default()
        })
    }

    /// A server with two disks. Yesterday `media` had 100 GB, all on disk1.
    struct Server {
        app: App,
        proc: PathBuf,
        written: [u64; 2],
    }

    impl Server {
        fn new(name: &str) -> Self {
            let name = format!("usagelens-{name}-{}", std::process::id());
            let proc = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&proc).unwrap();
            let roots = Roots {
                proc: proc.clone(),
                ..Roots::default()
            };
            let app = App::new(Config::default(), roots, History::default());
            let mut server = Self {
                app,
                proc,
                written: [900 * GB; 2],
            };
            server.write(0, 0);
            let mut disks = [disk("disk1", 1, 500 * GB), disk("disk2", 2, 500 * GB)];
            disks[1].devices = vec!["sdc".into()];
            server.app.state().storage.disks = disks.to_vec();
            server.scan(0, 100 * GB);
            server.scan(1, 0);
            server.app.record_growth();
            server.app.state().history.age_folders(86_400);
            server
        }

        fn write(&mut self, disk: usize, bytes: u64) {
            self.written[disk] += bytes;
            let line = |name, bytes| format!("8 0 {name} 1 1 1 1 1 1 {} 1\n", bytes / 512);
            let text = line("sdb", self.written[0]) + &line("sdc", self.written[1]);
            std::fs::write(self.proc.join("diskstats"), text).unwrap();
            if let Some(disk) = self.app.state().storage.disks.get_mut(disk) {
                disk.free -= bytes;
            }
        }

        fn delete(&mut self, disk: usize, bytes: u64) {
            self.app.state().storage.disks[disk].free += bytes;
        }

        /// Scan a disk on which `media` has this many bytes now.
        fn scan(&self, disk: usize, media: u64) {
            let disks = self.app.state().storage.disks.clone();
            let mut scan = scan_of(&self.app, &disks[disk], media);
            Arc::make_mut(&mut scan).written = written(&self.app.roots, &all_devices(&disks));
            let name = disks[disk].name.clone();
            self.app.state().scans.insert(name, scan);
        }

        /// What the page shows for `media`; `None` if nothing can be compared.
        fn growth(&self) -> Option<Vec<i64>> {
            self.app.record_growth();
            let range = Range {
                from: now() - 86_400,
                to: now() + 1,
            };
            let growth = self.app.state().history.folder_growth(range)?;
            Some(growth.rows.into_iter().map(|row| row.2).collect())
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.proc);
        }
    }

    #[test]
    fn data_moved_between_disks_is_not_growth() {
        // How much was moved, and how much else was then saved in its place.
        let cases = [
            (GB / 16, 0),
            (100 * GB, 0),
            (100 * GB, 80 * GB),
            (100 * GB, 100 * GB),
        ];
        for (moved, refilled) in cases {
            let mut server = Server::new("moved");
            server.scan(0, 100 * GB);
            server.write(1, moved);
            server.delete(0, moved);
            server.write(0, refilled);
            server.scan(1, moved);
            assert_eq!(server.growth(), Some(vec![]), "{moved} {refilled}");
            // A scan of the other disk completes the picture.
            server.scan(0, 100 * GB - moved);
            server.write(0, 5 * GB);
            assert_eq!(server.growth(), Some(vec![]), "{moved} {refilled}");
        }
    }

    #[test]
    fn a_part_that_became_too_small_to_list_is_not_a_loss() {
        let server = Server::new("folded");
        // `media/tv` is mostly on disk2. The part on disk1 is listed only while it is large.
        let scan = |parts: [u64; 2]| {
            for (disk, bytes) in parts.into_iter().enumerate() {
                server.scan(disk, 100 * GB + bytes);
                let tv = scan::Folder {
                    name: "tv".into(),
                    bytes,
                    ..scan::Folder::default()
                };
                let scans = &mut server.app.state().scans;
                let scan = scans.get_mut(["disk1", "disk2"][disk]).unwrap();
                if bytes >= scan::FOLD_BYTES {
                    Arc::make_mut(scan).root.children[0].children.push(tv);
                }
            }
        };
        const MB: u64 = 1 << 20;
        scan([96 * MB, 100 * GB]);
        server.app.record_growth();
        server.app.state().history.age_folders(86_400);
        scan([32 * MB, 100 * GB + 64 * MB]);
        assert_eq!(server.growth(), Some(vec![]));
    }

    #[test]
    fn a_snapshot_that_keeps_the_moved_data_changes_nothing() {
        let mut server = Server::new("snapshot");
        server.scan(0, 100 * GB);
        server.write(1, 100 * GB);
        server.write(0, 1 << 20); // the source stays as full as it was
        server.scan(1, 100 * GB);
        assert_eq!(server.growth(), Some(vec![]));
    }

    #[test]
    fn real_growth_shows_although_the_disks_are_in_use() {
        let mut server = Server::new("busy");
        server.write(0, 40 * GB);
        server.scan(0, 140 * GB);
        server.write(0, 2 * GB);
        // disk2 slept since yesterday: its old scan is still right.
        assert_eq!(server.growth(), Some(vec![40 * GB as i64]));
    }

    #[test]
    fn a_disk_that_was_used_since_its_scan_hides_smaller_changes() {
        let mut server = Server::new("stale");
        server.write(1, 30 * GB);
        server.write(0, 40 * GB);
        server.scan(0, 140 * GB);
        assert_eq!(server.growth(), Some(vec![]));
    }

    #[test]
    fn a_replaced_disk_is_not_a_loss_of_folders() {
        let server = Server::new("replaced");
        server.app.state().storage.disks[0].identity = 3;
        server.scan(0, 0);
        assert_eq!(server.growth(), None);
    }

    #[test]
    fn without_write_counters_nothing_is_claimed() {
        let mut server = Server::new("uncounted");
        server.write(0, 40 * GB);
        server.scan(0, 140 * GB);
        server.write(0, GB);
        std::fs::write(server.proc.join("diskstats"), "").unwrap();
        assert_eq!(server.growth(), None);
    }

    #[test]
    fn a_replaced_disk_loses_the_old_folders() {
        let app = App::new(Config::default(), Roots::default(), History::default());
        let scan = scan_of(&app, &disk("disk1", 1, 0), GB);
        app.state().scans.insert("disk1".into(), scan);
        // The same disk under another kernel name keeps its results.
        let mut renamed = disk("disk1", 1, 0);
        renamed.devices = vec!["sdz".into()];
        for (now, kept) in [
            (renamed, 1),
            (disk("disk1", 0, 0), 1),
            (disk("disk1", 2, 0), 0),
        ] {
            app.state().storage.disks = vec![now];
            app.forget_other_disks();
            assert_eq!(app.state().scans.len(), kept);
        }
    }

    /// Docker as the broker shows it. Returns what it was asked.
    struct FakeDocker {
        count: usize,
        info: serde_json::Value,
        /// What it answers for a container, by number.
        measure: fn(usize) -> Result<u64, &'static str>,
        /// Before version 25.
        old: bool,
        /// What happens while it works on a request.
        meanwhile: fn(&App, &Query),
        set_up: fn(&mut App),
        /// Files changed in each container.
        changes: usize,
    }

    impl Default for FakeDocker {
        fn default() -> Self {
            Self {
                count: 79,
                info: serde_json::json!({"Driver": "btrfs"}),
                measure: |i| Ok(if i == 0 { GB } else { 1000 }),
                old: false,
                meanwhile: |_, _| {},
                set_up: |_| {},
                changes: 1,
            }
        }
    }

    impl FakeDocker {
        fn answer(&self, query: &Query) -> Result<serde_json::Value, &'static str> {
            use serde_json::json;
            Ok(match query {
                Query::Containers => {
                    let one = |i| json!({"Id": format!("{i:064}"), "Names": [format!("/c{i}")], "State": "running"});
                    (0..self.count).map(one).collect::<Vec<_>>().into()
                }
                Query::Measure(id) => {
                    let bytes = (self.measure)(id.as_str().parse().unwrap())?;
                    json!({"SizeRw": bytes, "State": {"Running": false}})
                }
                Query::Info => self.info.clone(),
                Query::Images | Query::Volumes if self.old => return Err("HTTP/1.0 400 Bad"),
                Query::Images => json!({"LayersSize": 42}),
                Query::Volumes => {
                    json!({"Volumes": [{"Name": "v", "UsageData": {"Size": 7, "RefCount": 1}}]})
                }
                Query::Changes(_) => {
                    let one = |i| json!({"Path": format!("/download/{i}"), "Kind": 1});
                    (0..self.changes).map(one).collect::<Vec<_>>().into()
                }
            })
        }

        fn start(self) -> (Arc<App>, Client, Arc<Mutex<Vec<Query>>>) {
            use std::io::{Read, Write};
            let (ours, mut theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            let asked = Arc::new(Mutex::new(Vec::new()));
            let log = asked.clone();
            let mut app = App::new(Config::default(), Roots::default(), History::default());
            (self.set_up)(&mut app);
            let app = Arc::new(app);
            let shared = app.clone();
            std::thread::spawn(move || {
                let mut wire = [0; docker::WIRE_LEN];
                while theirs.read_exact(&mut wire).is_ok() {
                    let query = Query::decode(&wire).unwrap();
                    (self.meanwhile)(&shared, &query);
                    let (status, reply) = match self.answer(&query) {
                        Ok(body) => (0, format!("HTTP/1.0 200 OK\r\n\r\n{body}")),
                        Err(e) if e.starts_with("HTTP") => (0, format!("{e}\r\n\r\nsorry")),
                        Err(e) => (1, e.to_owned()),
                    };
                    log.lock().unwrap().push(query);
                    let size = (reply.len() as u32).to_le_bytes();
                    let message = [&[status], &size[..], reply.as_bytes()].concat();
                    theirs.write_all(&message).unwrap();
                }
            });
            (app, Client::new(ours), asked)
        }
    }

    fn count(asked: &Mutex<Vec<Query>>, kind: fn(&Query) -> bool) -> usize {
        asked.lock().unwrap().iter().filter(|q| kind(q)).count()
    }

    fn is_heavy(q: &Query) -> bool {
        matches!(q, Query::Measure(_) | Query::Changes(_) | Query::Volumes)
    }

    #[test]
    fn docker_is_never_made_to_work_unasked() {
        let containerd = serde_json::json!([["driver-type", "io.containerd.snapshotter.v1"]]);
        for (driver, status, images) in [
            ("btrfs", serde_json::Value::Null, 1),
            ("zfs", serde_json::Value::Null, 1),
            ("overlay2", serde_json::Value::Null, 1),
            ("btrfs", containerd.clone(), 0),
            ("overlayfs", containerd, 0),
        ] {
            let info = serde_json::json!({"Driver": driver, "DriverStatus": status});
            let docker = FakeDocker {
                info,
                ..FakeDocker::default()
            };
            let (app, mut client, asked) = docker.start();
            let start = Instant::now();
            let mut plan = DockerPlan::new(start);
            let mut minute = |m: u64| {
                app.docker_round(&mut client, &mut plan, start + Duration::from_secs(m * 60));
            };
            (0..10).for_each(&mut minute);
            // While everything may still be starting: nothing but the list.
            let only_lists = count(&asked, |q| *q == Query::Containers);
            assert_eq!((only_lists, asked.lock().unwrap().len()), (10, 10));
            (10..300).for_each(&mut minute);
            assert_eq!(count(&asked, is_heavy), 0, "{driver}");
            assert_eq!(count(&asked, |q| *q == Query::Images), images, "{driver}");
            // Also on request, no single question may make Docker look through every container.
            app.request_docker(false);
            minute(300);
            assert_eq!(count(&asked, |q| matches!(q, Query::Measure(_))), 79);
            assert_eq!(
                count(&asked, |q| *q == Query::Images),
                images * 2,
                "{driver}"
            );
            assert_eq!(app.state().docker.measure_error, None);
        }
    }

    #[test]
    fn a_docker_that_comes_back_is_left_alone_first() {
        let (app, mut client, asked) = FakeDocker::default().start();
        let start = Instant::now();
        let mut plan = DockerPlan::new(start);
        let mut lost = Client::new(std::os::unix::net::UnixStream::pair().unwrap().0);
        app.request_docker(false);
        app.docker_round(&mut lost, &mut plan, start + QUIET);
        assert!(app.state().docker.offline.is_some());
        app.docker_round(&mut client, &mut plan, start + QUIET);
        assert_eq!(*asked.lock().unwrap(), [Query::Containers]);
        app.docker_round(
            &mut client,
            &mut plan,
            start + QUIET * 2 - Duration::from_secs(1),
        );
        assert_eq!(count(&asked, |q| *q == Query::Info), 0);
        app.docker_round(
            &mut client,
            &mut plan,
            start + QUIET * 2 + Duration::from_secs(5),
        );
        assert_eq!(count(&asked, |q| *q == Query::Images), 1);
    }

    #[test]
    fn measuring_on_request_covers_everything_once() {
        let (app, mut client, asked) = FakeDocker::default().start();
        let mut plan = DockerPlan::new(Instant::now());
        app.request_docker(false);
        app.request_docker(false); // pressed twice
        assert_eq!(app.docker_job(), "asked");
        for _ in 0..2 {
            app.docker_round(&mut client, &mut plan, Instant::now());
        }
        assert_eq!(app.docker_job(), "idle");
        assert_eq!(count(&asked, |q| matches!(q, Query::Measure(_))), 79);
        // One container is large enough to look inside.
        assert_eq!(count(&asked, |q| matches!(q, Query::Changes(_))), 1);
        let docker = app.state().docker.clone();
        assert!(docker.measured > 0 && docker.measuring.is_none());
        assert_eq!(docker.measure_error, None);
        assert!(docker.containers.iter().all(|c| c.layer_bytes.is_some()));
        assert_eq!(docker.layers.len(), 1);
        let usage = docker.usage.unwrap();
        assert_eq!(usage.layers_bytes, Some(42));
        assert_eq!(usage.volumes.unwrap().len(), 1);
    }

    #[test]
    fn a_stop_is_never_lost() {
        let (app, mut client, asked) = FakeDocker::default().start();
        app.list_containers(&mut client).unwrap();
        // Before it began.
        app.request_docker(false);
        app.request_docker(true);
        assert_eq!(app.docker_job(), "idle");
        // While it runs, also if somebody presses the other button afterwards.
        app.docker_job.store(RUNNING, Relaxed);
        app.request_docker(true);
        app.request_docker(false);
        assert_eq!(app.docker_job(), "stopping");
        assert_eq!(app.measure_docker(&mut client), Err(Trouble::Stopped));
        assert_eq!(count(&asked, is_heavy), 0);
    }

    #[test]
    fn a_stop_during_a_request_lets_nothing_follow() {
        // The size of the first container is large, so without a stop a second look would follow.
        for (what, expected) in [("size", 1), ("changes", 2), ("later", 4), ("volumes", 81)] {
            let meanwhile: fn(&App, &Query) = match what {
                "size" => |app, q| {
                    if matches!(q, Query::Measure(_)) {
                        app.request_docker(true);
                    }
                },
                "changes" => |app, q| {
                    if matches!(q, Query::Changes(_)) {
                        app.request_docker(true);
                    }
                },
                "later" => |app, q| {
                    if matches!(q, Query::Measure(id) if id.as_str().ends_with("02")) {
                        app.request_docker(true);
                    }
                },
                _ => |app, q| {
                    if *q == Query::Volumes {
                        app.request_docker(true);
                    }
                },
            };
            let docker = FakeDocker {
                meanwhile,
                ..FakeDocker::default()
            };
            let (app, mut client, asked) = docker.start();
            let mut plan = DockerPlan::new(Instant::now());
            app.request_docker(false);
            for _ in 0..2 {
                app.docker_round(&mut client, &mut plan, Instant::now());
            }
            assert_eq!(count(&asked, is_heavy), expected, "{what}");
            assert_eq!(app.docker_job(), "idle");
            let docker = app.state().docker.clone();
            assert_eq!(docker.measure_error, None);
            assert_eq!(docker.measured > 0, what == "volumes");
            assert_eq!(docker.containers[0].layer_bytes, Some(GB), "{what}");
        }
    }

    #[test]
    fn a_measurement_gives_way_to_a_busy_server() {
        let docker = FakeDocker {
            meanwhile: |app, q| {
                if matches!(q, Query::Measure(id) if id.as_str().ends_with("02")) {
                    app.last_look().1 = Some(brake::SLOW_DOCKER);
                }
            },
            set_up: |app| app.patience = Duration::from_millis(500),
            ..FakeDocker::default()
        };
        let (app, mut client, asked) = docker.start();
        let mut plan = DockerPlan::new(Instant::now());
        // It gets better in time, and later it does not.
        app.request_docker(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                while app.state().docker.waiting.is_none() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(count(&asked, is_heavy), 4);
                app.last_look().1 = None;
            });
            app.docker_round(&mut client, &mut plan, Instant::now());
        });
        assert_eq!(count(&asked, is_heavy), 81);
        let state = app.state().docker.clone();
        assert_eq!((state.measure_error, state.waiting), (None, None));

        app.request_docker(false);
        app.docker_round(&mut client, &mut plan, Instant::now());
        assert_eq!(count(&asked, is_heavy), 81 + 4);
        let state = app.state().docker.clone();
        let error = state.measure_error.unwrap();
        assert!(error.contains(brake::SLOW_DOCKER), "{error}");
        assert_eq!((state.waiting, app.docker_job()), (None, "idle"));
        // Nor is there any unasked work while the server is busy.
        let later = Instant::now() + 2 * QUIET;
        let all = asked.lock().unwrap().len();
        app.docker_round(&mut client, &mut plan, later);
        assert_eq!(asked.lock().unwrap().len(), all + 1);
        app.last_look().1 = None;
        app.docker_round(&mut client, &mut plan, later);
        assert!(asked.lock().unwrap().len() > all + 2);
    }

    #[test]
    fn heavy_work_waits_if_nobody_looks_at_the_server() {
        let app = App::new(Config::default(), Roots::default(), History::default());
        assert_eq!(app.brake(), None);
        app.last_look().0 = Instant::now().checked_sub(brake::NEWS_AGE).unwrap();
        assert_eq!(app.brake(), Some(brake::NO_NEWS));
    }

    #[test]
    fn looking_through_a_large_layer_can_be_stopped() {
        let docker = FakeDocker {
            count: 1,
            changes: 100_000,
            meanwhile: |app, q| {
                if matches!(q, Query::Changes(_)) {
                    app.last_look().1 = Some(brake::SLOW_DOCKER);
                }
            },
            set_up: |app| app.patience = Duration::ZERO,
            ..FakeDocker::default()
        };
        let (app, mut client, _) = docker.start();
        app.request_docker(false);
        let now = Instant::now();
        app.docker_round(&mut client, &mut DockerPlan::new(now), now);
        let state = app.state().docker.clone();
        assert!(state.measure_error.unwrap().contains("make way"));
        assert!(
            state.layers.is_empty(),
            "half of a layer passes for all of it"
        );
        // And with a busy server, a measurement does not even begin.
        let (app, mut client, asked) = FakeDocker {
            set_up: |app| {
                app.patience = Duration::ZERO;
                app.last_look().1 = Some(brake::SLOW_DOCKER);
            },
            ..FakeDocker::default()
        }
        .start();
        app.request_docker(false);
        app.docker_round(&mut client, &mut DockerPlan::new(now), now);
        assert_eq!(*asked.lock().unwrap(), [Query::Containers]);
    }

    #[test]
    fn a_container_that_took_long_is_not_looked_into_further() {
        let docker = FakeDocker {
            count: 1,
            set_up: |app| app.long_measure = Duration::ZERO,
            ..FakeDocker::default()
        };
        let (app, mut client, asked) = docker.start();
        app.request_docker(false);
        let now = Instant::now();
        app.docker_round(&mut client, &mut DockerPlan::new(now), now);
        assert_eq!(count(&asked, |q| matches!(q, Query::Changes(_))), 0);
        let state = app.state().docker.clone();
        assert_eq!(state.containers[0].layer_bytes, Some(GB));
        assert!(state.measure_error.unwrap().contains("c0: it is so large"));
    }

    #[test]
    fn a_scan_waits_while_the_server_or_others_need_the_disk() {
        let app = Arc::new(App::new(
            Config::default(),
            Roots::default(),
            History::default(),
        ));
        for (reason, others) in [
            (Some(brake::SLOW_DOCKER), None),
            (None, Some(brake::BUSY_DISK)),
        ] {
            app.last_look().1 = reason;
            let others = Arc::new(Mutex::new(others));
            let (shared, theirs) = (app.clone(), others.clone());
            let scan = std::thread::spawn(move || {
                let mut others = || *theirs.lock().unwrap();
                // Without a disk to come back to, the end of the wait is also the end of the scan.
                shared.wait_for_quiet("disk1", &scan::Progress::default(), false, &mut others)
            });
            let expected = reason.or(*others.lock().unwrap());
            let since = Instant::now();
            while app.state().scan.waiting != expected {
                assert!(since.elapsed() < Duration::from_secs(5), "does not wait");
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(50));
            assert!(!scan.is_finished());
            app.last_look().1 = None;
            *others.lock().unwrap() = None;
            assert!(!scan.join().unwrap());
        }
        let free = &mut || None;
        assert!(app.wait_for_quiet("disk1", &scan::Progress::default(), false, free));
    }

    #[test]
    fn docker_gets_its_rest_also_after_a_failure() {
        let docker = FakeDocker {
            count: 4,
            measure: |i| {
                [
                    Err("HTTP/1.0 500 Oops"),
                    Ok(GB),
                    Err("HTTP/1.0 404 Gone"),
                    Ok(1),
                ][i]
            },
            meanwhile: |_, q| {
                if is_heavy(q) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            },
            ..FakeDocker::default()
        };
        let (app, mut client, asked) = docker.start();
        let began = Instant::now();
        app.request_docker(false);
        app.docker_round(&mut client, &mut DockerPlan::new(began), began);
        assert_eq!(count(&asked, is_heavy), 6);
        assert!(began.elapsed() >= Duration::from_millis(6 * 100));
    }

    #[test]
    fn failures_are_told_and_silence_ends_the_job() {
        let measure = |answer| {
            let docker = FakeDocker {
                measure: answer,
                ..FakeDocker::default()
            };
            let (app, mut client, asked) = docker.start();
            app.request_docker(false);
            let now = Instant::now();
            app.docker_round(&mut client, &mut DockerPlan::new(now), now);
            let docker = app.state().docker.clone();
            (docker, count(&asked, is_heavy))
        };
        let (docker, _) = measure(|i| match i {
            5 => Err("HTTP/1.0 500 Oops"),
            6 => Err("HTTP/1.0 404 Gone"),
            _ => Ok(1000),
        });
        let error = docker.measure_error.unwrap();
        assert!(
            error.starts_with("1 of 79 containers could not be measured. c5"),
            "{error}"
        );
        assert_eq!(docker.containers[7].layer_bytes, Some(1000));
        // An old Docker still measures containers.
        let docker = FakeDocker {
            old: true,
            ..FakeDocker::default()
        };
        let (app, mut client, _) = docker.start();
        app.request_docker(false);
        let now = Instant::now();
        app.docker_round(&mut client, &mut DockerPlan::new(now), now);
        assert!(app.state().docker.measured > 0);
        let error = app.state().docker.measure_error.clone().unwrap();
        assert!(error.contains("images") && error.contains("volumes"));
        // A size that could not be measured again must not pass for a new one.
        let docker = FakeDocker {
            measure: |i| Err(["HTTP/1.0 500 Oops", "HTTP/1.0 404 Gone"][i % 2]),
            ..FakeDocker::default()
        };
        let (app, mut client, _) = docker.start();
        app.list_containers(&mut client).unwrap();
        app.state().docker.containers[0].layer_bytes = Some(GB);
        app.request_docker(false);
        app.docker_round(&mut client, &mut DockerPlan::new(now), now);
        assert_eq!(app.state().docker.containers[0].layer_bytes, None);
        assert_eq!(app.state().docker.measured, 0);
        // Docker may still be busy with what it did not answer.
        let (docker, heavy) = measure(|i| if i < 3 { Ok(1) } else { Err("timed out") });
        assert_eq!(docker.measure_error.as_deref(), Some("timed out"));
        assert_eq!((heavy, docker.measured), (4, 0));
    }

    #[test]
    fn host_paths_are_classified_from_the_mount_table() {
        let storage = Storage {
            disks: vec![Disk {
                name: "disk1".into(),
                kind: DiskKind::Array,
                mount: "/mnt/disk1".into(),
                fs_type: "xfs".into(),
                size: 0,
                free: 0,
                rotational: true,
                asleep: true,
                devices: vec![],
                identity: 0,
            }],
            ..Storage::default()
        };
        let points = ["/", "/boot", "/mnt/disk1", "/mnt/user", "/mnt/disks/usb"].map(PathBuf::from);
        let at = |p| classify(p, &storage, &points);
        assert_eq!(at("/mnt/user/media"), HostPath::UserShare);
        assert_eq!(at("/mnt/disk1/media"), HostPath::Array);
        assert_eq!(at("/mnt/disk10/media"), HostPath::Ram);
        assert_eq!(at("/mnt/cache/appdata"), HostPath::Ram);
        assert_eq!(at("/mnt/disks/usb/x"), HostPath::External);
        assert_eq!(at("/mnt/disks/gone/x"), HostPath::Ram);
        assert_eq!(at("/boot/config"), HostPath::Flash);
        assert_eq!(at("/etc/localtime"), HostPath::Other);
    }
}
