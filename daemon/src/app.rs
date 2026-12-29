//! Shared state and the background workers.

use crate::broker::{self, Client};
use crate::config::Config;
use crate::diagnose::diagnose;
use crate::docker::{self, Query};
use crate::history::{History, Range};
use crate::library::{self, Scans};
use crate::model::*;
use crate::store::Store;
use crate::telemetry::Telemetry;
use crate::{scan, sys, unraid};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SAMPLE_SECS: Time = 60;
const SPACE_SECS: Time = 300;
const DOCKER_DETAIL_SECS: Time = 6 * 3600;
const FINDINGS_SECS: Time = 600;
/// Look inside a container's own layer only when it is at least this big.
const INSPECT_LAYER_BYTES: u64 = 200 << 20;
/// Below this the clock has not been set yet (servers without a battery-backed clock).
const SANE_CLOCK: Time = 1_700_000_000;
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
    pub error: Option<String>,
    /// When sizes were last measured.
    pub measured: Time,
    pub measuring: bool,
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
    /// 0 = go, 1 = parity, 2 = mover.
    hold: AtomicU8,
    /// 0 = none, 1 = awake disks, 2 = all disks.
    scan_request: AtomicU8,
    docker_request: AtomicBool,
}

pub fn now() -> Time {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as Time)
}

/// Sleep in short steps so a stop request is noticed within a second.
fn nap(seconds: u64) {
    for _ in 0..seconds {
        if sys::stopping() {
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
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
            hold: AtomicU8::new(0),
            scan_request: AtomicU8::new(0),
            docker_request: AtomicBool::new(false),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn request_scan(&self, wake: bool) {
        self.scan_request.store(if wake { 2 } else { 1 }, Relaxed);
    }

    pub fn request_docker_refresh(&self) {
        self.docker_request.store(true, Relaxed);
    }

    // ------------------------------------------------------------ sampling

    /// The main loop. Returns when asked to stop, after a final save.
    pub fn run_sampler(&self, mut store: Store) {
        let mut telemetry = Telemetry::new(self.roots.clone(), self.config.estimate_shares);
        let mut known_free: HashMap<String, (u64, u64)> = HashMap::new();
        let (mut next_sample, mut next_space) = (0, 0);
        let mut next_flush = now() + self.config.flush_hours * 3600;
        while !sys::stopping() {
            let now = now();
            // A clock set backwards must not silence us until it catches up.
            next_sample = next_sample.min(now + SAMPLE_SECS);
            next_space = next_space.min(now + SPACE_SECS);
            if now >= next_sample && now >= SANE_CLOCK {
                next_sample = now + SAMPLE_SECS;
                self.sample(&mut telemetry, now);
                if now >= next_space && self.hold.load(Relaxed) != 2 {
                    next_space = now + SPACE_SECS;
                    self.sample_space(&mut known_free, now);
                }
            }
            if now >= next_flush {
                next_flush = now + self.config.flush_hours * 3600;
                self.save(&mut store);
            }
            nap(1);
        }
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
        let hold = if storage.parity_busy {
            1
        } else {
            u8::from(storage.mover_running) * 2
        };
        self.hold.store(hold, Relaxed);
        let containers = self.state().docker.containers.clone();
        let io = telemetry.sample(now, &containers, &storage);
        let mut state = self.state();
        state.storage = storage;
        state.storage_error = None;
        if let Some(io) = io {
            state.history.record_io(now, sys::utc_offset(now), &io);
            state.live = io;
        }
    }

    fn sample_space(&self, known: &mut HashMap<String, (u64, u64)>, now: Time) {
        let mut disks = self.state().storage.disks.clone();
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
            .record_space(now, sys::utc_offset(now), &disks);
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

    pub fn run_scanner(&self) {
        sys::lowest_priority();
        // Right after boot everything is starting up: stay out of the way.
        let uptime = std::fs::read_to_string(self.roots.proc.join("uptime")).unwrap_or_default();
        let uptime: f64 = uptime
            .split(' ')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        let start = now() + if uptime < 1800.0 { 600 } else { 10 };
        let mut tried: HashMap<String, Time> = HashMap::new();
        while !sys::stopping() {
            nap(5);
            let request = self.scan_request.swap(0, Relaxed);
            if request == 0 && now() < start {
                continue;
            }
            for disk in self.disks_to_scan(request, &tried) {
                if sys::stopping() {
                    return;
                }
                tried.insert(disk.name.clone(), now());
                self.scan_disk(&disk);
            }
        }
    }

    fn disks_to_scan(&self, request: u8, tried: &HashMap<String, Time>) -> Vec<Disk> {
        let now = now();
        let state = self.state();
        let due = |disk: &&Disk| {
            let may_touch = !disk.asleep || self.config.wake_disks || request == 2;
            let time = tried.get(&disk.name).map_or(Some(0), |last| {
                self.config.next_scan(*last, sys::utc_offset(now))
            });
            let first_by_hand =
                self.config.schedule == crate::config::Schedule::Manual && request == 0;
            may_touch && !first_by_hand && (request > 0 || time.is_some_and(|t| now >= t))
        };
        state.storage.disks.iter().filter(due).cloned().collect()
    }

    fn scan_disk(&self, disk: &Disk) {
        let mounts =
            std::fs::read_to_string(self.roots.proc.join("self/mountinfo")).unwrap_or_default();
        // If the disk is not mounted, its path is an empty folder in RAM.
        if !mounts
            .lines()
            .filter_map(scan::parse_mount)
            .any(|(point, ..)| point == disk.mount)
        {
            return;
        }
        let options = scan::Options {
            min_file: self.config.min_file_mb << 20,
            exclude: &self.config.exclude,
            foreign_mounts: &scan::foreign_mounts(&mounts, &disk.mount),
            rest_percent: self.config.rest_percent,
        };
        let mut gate = |progress: &scan::Progress| self.wait_for_quiet(&disk.name, progress);
        let result = scan::scan(&disk.mount, now(), &options, &mut gate);
        let mut state = self.state();
        state.scan = ScanStatus::default();
        let Some(result) = result else { return };
        state.scans.insert(disk.name.clone(), result);
        // Forget disks that no longer exist, and record growth only from complete pictures.
        let names: Vec<String> = state.storage.disks.iter().map(|d| d.name.clone()).collect();
        state.scans.retain(|name, _| names.contains(name));
        if names.iter().all(|n| state.scans.contains_key(n)) {
            let now = now();
            let sizes = library::folder_sizes(&state.scans, 1 << 30);
            state
                .history
                .record_folders(now, sys::utc_offset(now), sizes);
        }
    }

    /// Between folders: report progress and wait while parity check or mover needs the disks.
    fn wait_for_quiet(&self, disk: &str, progress: &scan::Progress) -> bool {
        loop {
            let waiting = match self.hold.load(Relaxed) {
                0 => None,
                1 => Some("parity check"),
                _ => Some("mover"),
            };
            self.state().scan = ScanStatus {
                disk: Some(disk.to_owned()),
                progress: *progress,
                waiting,
            };
            if sys::stopping() {
                return false;
            }
            if waiting.is_none() {
                return true;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    // ------------------------------------------------------------ docker

    pub fn run_docker(&self, mut client: Client) {
        let (mut next_detail, mut next_findings) = (0, 0);
        while !sys::stopping() {
            if !broker::docker_present() {
                self.state().docker = DockerState {
                    error: Some("Docker is not running".into()),
                    ..DockerState::default()
                };
                next_detail = 0;
                nap(15);
                continue;
            }
            let now = now();
            let asked = self.docker_request.swap(false, Relaxed);
            let result = if asked || now >= next_detail {
                next_detail = now + DOCKER_DETAIL_SECS;
                next_findings = 0;
                self.state().docker.measuring = true;
                self.measure_docker(&mut client)
            } else {
                self.list_containers(&mut client)
            };
            {
                let mut state = self.state();
                state.docker.measuring = false;
                state.docker.error = result.err();
            }
            if now >= next_findings {
                next_findings = now + FINDINGS_SECS;
                self.refresh_findings();
            }
            for _ in 0..SAMPLE_SECS {
                if self.docker_request.load(Relaxed) {
                    break;
                }
                nap(1);
            }
        }
    }

    fn list_containers(&self, client: &mut Client) -> Result<(), String> {
        let mut containers = docker::parse_containers(&client.ask(&Query::Containers)?)?;
        let mut state = self.state();
        for c in &mut containers {
            let before = state.docker.containers.iter().find(|old| old.id == c.id);
            c.layer_bytes = before.and_then(|old| old.layer_bytes);
        }
        state.docker.containers = containers;
        Ok(())
    }

    fn measure_docker(&self, client: &mut Client) -> Result<(), String> {
        // Names first, so telemetry can start while sizes are being measured.
        self.list_containers(client)?;
        let containers = docker::parse_containers(&client.ask(&Query::ContainersWithSize)?)?;
        let usage = docker::parse_usage(&client.ask(&Query::DiskUsage)?)?;
        let mut layers = HashMap::new();
        for c in containers
            .iter()
            .filter(|c| c.layer_bytes >= Some(INSPECT_LAYER_BYTES))
        {
            // A container removed meanwhile is not an error for the others.
            if let Ok(entries) = self.inspect_layer(client, c) {
                layers.insert(c.id.clone(), entries);
            }
        }
        let logs = containers
            .iter()
            .map(|c| (c.id.clone(), log_bytes(&c.id)))
            .collect();
        let mounts =
            std::fs::read_to_string(self.roots.proc.join("self/mountinfo")).unwrap_or_default();
        let is_image = mounts
            .lines()
            .filter_map(scan::parse_mount)
            .any(|(point, _, source)| {
                point == Path::new(DOCKER_ROOT) && source.starts_with("/dev/loop")
            });
        let mut state = self.state();
        state.docker.containers = containers;
        state.docker.usage = Some(usage);
        state.docker.layers = layers;
        state.docker.logs = logs;
        state.docker.is_image = is_image;
        state.docker.measured = now();
        Ok(())
    }

    fn inspect_layer(&self, client: &mut Client, c: &Container) -> Result<Vec<LayerEntry>, String> {
        let paths = docker::parse_changes(&client.ask(&Query::Changes(c.id.clone()))?)?;
        let pid = docker::parse_pid(&client.ask(&Query::Inspect(c.id.clone()))?)?;
        // Seen through the container's own root, so this works with every storage driver.
        let root = pid.map(|pid| self.roots.proc.join(pid.to_string()).join("root"));
        let mut size_of = |path: &str| {
            use std::os::unix::fs::MetadataExt;
            let relative = Path::new(path.trim_start_matches('/'));
            let plain = |c| matches!(c, std::path::Component::Normal(_));
            if !relative.components().all(plain) {
                return None;
            }
            let meta = std::fs::symlink_metadata(root.as_ref()?.join(relative)).ok()?;
            meta.is_file().then(|| meta.blocks() * 512)
        };
        Ok(docker::summarize_layer(&paths, &mut size_of))
    }

    fn refresh_findings(&self) {
        let mounts =
            std::fs::read_to_string(self.roots.proc.join("self/mountinfo")).unwrap_or_default();
        let points: Vec<PathBuf> = mounts
            .lines()
            .filter_map(scan::parse_mount)
            .map(|m| m.0)
            .collect();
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
mod tests {
    use super::*;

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
