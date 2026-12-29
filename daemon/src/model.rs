//! Types shared between modules. This file is the contract: change it deliberately.

use serde::{Deserialize, Serialize};
use std::ops::AddAssign;
use std::path::PathBuf;

/// Unix time in seconds.
pub type Time = i64;

/// Where kernel and Unraid state lives. Tests point these at fixture directories.
#[derive(Clone, Debug)]
pub struct Roots {
    pub proc: PathBuf,
    pub sys: PathBuf,
    /// `/var/local/emhttp`: disks.ini, shares.ini, var.ini
    pub emhttp: PathBuf,
    pub mnt: PathBuf,
}

impl Default for Roots {
    fn default() -> Self {
        Self {
            proc: "/proc".into(),
            sys: "/sys".into(),
            emhttp: "/var/local/emhttp".into(),
            mnt: "/mnt".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Io {
    pub read: u64,
    pub write: u64,
}

impl AddAssign for Io {
    fn add_assign(&mut self, o: Self) {
        self.read = self.read.saturating_add(o.read);
        self.write = self.write.saturating_add(o.write);
    }
}

impl Io {
    pub fn is_zero(&self) -> bool {
        self.read == 0 && self.write == 0
    }
}

// ---------------------------------------------------------------- storage

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiskKind {
    Array,
    Pool,
}

/// One mounted data filesystem: an array disk or a whole pool (never parity, flash, or a
/// pool's secondary member devices).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Disk {
    /// `disk1`, `cache`, `nvme`...
    pub name: String,
    pub kind: DiskKind,
    pub mount: PathBuf,
    pub fs_type: String,
    pub size: u64,
    /// As last reported by Unraid; callers refresh it with statfs.
    pub free: u64,
    pub rotational: bool,
    /// True if *any* member device is spun down, so touching it could wake a disk.
    pub asleep: bool,
    /// Kernel names of member devices, e.g. `["sdb"]`. For array disks this is the raw disk;
    /// I/O by containers appears on the matching `mdN` device.
    pub devices: Vec<String>,
    /// Stands for the physical disks behind this name, from Unraid's ids. 0 = not known now.
    #[serde(skip)]
    pub identity: u32,
}

impl Disk {
    /// Whether results stored under `identity` belong to this disk. A disk that failed has no id
    /// while parity stands in for it, but it still has the same contents.
    pub fn is_still(&self, identity: u32) -> bool {
        self.identity == 0 || self.identity == identity
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Share {
    pub name: String,
    /// `no`, `yes`, `only`, `prefer` as stored by Unraid.
    pub use_cache: String,
    pub pool: Option<String>,
    /// Set when the share's secondary storage is another pool instead of the array.
    pub pool2: Option<String>,
    pub exclusive: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Storage {
    pub disks: Vec<Disk>,
    pub shares: Vec<Share>,
    pub array_started: bool,
    /// Parity check, sync, rebuild or clear in progress (running, not merely paused).
    pub parity_busy: bool,
    pub mover_running: bool,
}

// ---------------------------------------------------------------- docker

/// A full container id: exactly 64 lowercase hex digits, so it is always safe in a URL.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct ContainerId(String);

impl ContainerId {
    pub fn parse(s: &str) -> Option<Self> {
        let ok = s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        ok.then(|| Self(s.to_owned()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Mount {
    /// `bind`, `volume`, `tmpfs`...
    pub kind: String,
    /// Host path (empty for tmpfs).
    pub source: String,
    /// Path inside the container.
    pub target: String,
    pub writable: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Container {
    pub id: ContainerId,
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub running: bool,
    pub status: String,
    pub mounts: Vec<Mount>,
    /// Bytes this container added on top of its image. Only known after a sized query.
    pub layer_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ImageUse {
    pub id: String,
    pub tag: String,
    pub bytes: u64,
    pub shared_bytes: u64,
    pub containers: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct VolumeUse {
    pub name: String,
    pub bytes: u64,
    pub containers: u64,
}

/// From `GET /system/df`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DockerUsage {
    /// `None` where Docker cannot tell without a lot of work.
    pub layers_bytes: Option<u64>,
    pub images: Vec<ImageUse>,
    /// `None` until somebody asks for it.
    pub volumes: Option<Vec<VolumeUse>>,
}

/// What a container wrote into its own layer, i.e. into docker.img: largest folders first.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LayerEntry {
    pub path: String,
    /// `None` if sizes could not be read (container stopped).
    pub bytes: Option<u64>,
    pub files: u64,
}

// ---------------------------------------------------------------- telemetry

/// I/O measured by the kernel for one container during one interval, by destination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct IoByTarget {
    /// The device backing `/var/lib/docker`, when it is separate from a pool (docker.img).
    /// The same bytes may appear again under `pool`; never add the two together.
    pub docker: Io,
    pub pool: Io,
    pub array: Io,
    /// Devices we could not classify.
    pub other: Io,
    /// ESTIMATE of traffic through `/mnt/user`, which the kernel charges to Unraid's shfs.
    /// Never add this to the measured fields without saying so.
    pub shares_est: Io,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ContainerIo {
    pub id: ContainerId,
    pub name: String,
    pub io: IoByTarget,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DiskIo {
    pub name: String,
    pub io: Io,
}

/// Changes since the previous sample. The first sample after start has no deltas.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct IoSample {
    pub span_secs: u64,
    pub containers: Vec<ContainerIo>,
    pub disks: Vec<DiskIo>,
    /// What shfs really moved, and the part no container could be tied to.
    pub shfs_total: Option<Io>,
    pub shfs_unattributed: Io,
}

// ---------------------------------------------------------------- diagnostics

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    Warning,
    Info,
}

/// `Confirmed`: directly observed. `Suspected`: a pattern that usually means trouble.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    Confirmed,
    Suspected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    /// Only prints information.
    ReadOnly,
    /// Changes a setting or recreates a container; user data is untouched.
    Changes,
    /// Removes something. The UI shows a strong warning.
    Deletes,
}

/// Text for a human to run. The daemon has no code that runs it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Command {
    pub text: String,
    pub what: String,
    pub risk: Risk,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Finding {
    /// Stable rule id, e.g. `layer-large`.
    pub rule: &'static str,
    pub severity: Severity,
    pub confidence: Confidence,
    pub container: Option<String>,
    pub title: String,
    /// Plain-language explanation for someone who is not a Docker expert.
    pub detail: String,
    /// Facts observed, one per line.
    pub evidence: Vec<String>,
    /// Steps to take in the Unraid web UI, in order.
    pub fix: Vec<String>,
    pub commands: Vec<Command>,
    /// Bytes involved, for sorting. 0 if not applicable.
    pub bytes: u64,
}

/// Where a bind mount's host path really lives. Collected by the daemon, judged by the rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HostPath {
    Array,
    Pool,
    /// Through `/mnt/user` or `/mnt/user0`.
    UserShare,
    /// Unraid's root filesystem: RAM, lost at reboot.
    Ram,
    Flash,
    /// Unassigned devices and network mounts under `/mnt/disks`, `/mnt/remotes`, `/mnt/addons`.
    External,
    Missing,
    Other,
}

/// Everything the rule engine may look at. Building it does the I/O; judging it does none.
pub struct Facts<'a> {
    pub storage: &'a Storage,
    pub containers: &'a [Container],
    pub usage: Option<&'a DockerUsage>,
    /// Size and free bytes of the filesystem at `/var/lib/docker`.
    pub docker_fs: Option<(u64, u64)>,
    /// True if Docker uses an image file rather than a folder.
    pub docker_is_image: bool,
    pub log_bytes: &'a std::collections::HashMap<ContainerId, u64>,
    pub layers: &'a std::collections::HashMap<ContainerId, Vec<LayerEntry>>,
    /// Keyed by `Mount::source`.
    pub host_paths: &'a std::collections::HashMap<String, HostPath>,
    /// Bytes each container wrote in the last 24 h.
    pub day_io: &'a std::collections::HashMap<ContainerId, IoByTarget>,
    /// (share, disk name, bytes) from the last folder scan.
    pub share_usage: &'a [(String, String, u64)],
}
