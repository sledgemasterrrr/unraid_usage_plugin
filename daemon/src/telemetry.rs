//! Turns kernel counters into per-container and per-disk I/O deltas.

use crate::model::{
    Container, ContainerId, ContainerIo, DiskIo, DiskKind, Io, IoByTarget, IoSample, Roots,
    Storage, Time,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

type Counters = HashMap<String, Io>;

fn difference(new: Io, old: Io) -> Io {
    // A recreated cgroup or a reset device starts at zero.
    fn delta(n: u64, o: u64) -> u64 {
        n.checked_sub(o).unwrap_or(n)
    }
    Io {
        read: delta(new.read, old.read),
        write: delta(new.write, old.write),
    }
}

fn subtract(new: Io, old: Io) -> Io {
    Io {
        read: new.read.saturating_sub(old.read),
        write: new.write.saturating_sub(old.write),
    }
}

fn text(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn device_number(s: &str) -> bool {
    s.split_once(':')
        .is_some_and(|(major, minor)| major.parse::<u32>().is_ok() && minor.parse::<u32>().is_ok())
}

fn valid_name(s: &str) -> bool {
    !matches!(s, "" | "." | "..") && !s.contains('/')
}

fn diskstats(data: &str) -> (HashMap<String, String>, Counters) {
    let mut names = HashMap::new();
    let mut sectors = HashMap::new();
    for line in data.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().take(10).collect();
        let [major, minor, name, ..] = fields.as_slice() else {
            continue;
        };
        if !valid_name(name) {
            continue;
        }
        names.insert(format!("{major}:{minor}"), (*name).to_owned());
        if let [_, _, _, _, _, r, _, _, _, w] = fields.as_slice() {
            if let (Ok(read), Ok(write)) = (r.parse(), w.parse()) {
                sectors.insert((*name).to_owned(), Io { read, write });
            }
        }
    }
    (names, sectors)
}

/// Bytes written to these devices since the server started. Devices the kernel does not list
/// are left out.
pub fn written(roots: &Roots, devices: &[String]) -> BTreeMap<String, u64> {
    let (_, sectors) = diskstats(&text(roots.proc.join("diskstats")));
    let bytes = |d: &String| Some((d.clone(), sectors.get(d)?.write.saturating_mul(512)));
    devices.iter().filter_map(bytes).collect()
}

/// Bytes read from and written to each of these devices so far.
pub fn traffic(roots: &Roots, devices: &[String]) -> BTreeMap<String, u64> {
    let (_, sectors) = diskstats(&text(roots.proc.join("diskstats")));
    let bytes = |d: &String| {
        let io = sectors.get(d)?;
        Some((
            d.clone(),
            io.read.saturating_add(io.write).saturating_mul(512),
        ))
    };
    devices.iter().filter_map(bytes).collect()
}

fn io_stat(data: &str) -> Counters {
    data.lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let dev = fields.next()?;
            if !device_number(dev) {
                return None;
            }
            let mut io = Io::default();
            let mut seen = false;
            for field in fields {
                if let Some(n) = field.strip_prefix("rbytes=") {
                    io.read = n.parse().ok()?;
                    seen = true;
                } else if let Some(n) = field.strip_prefix("wbytes=") {
                    io.write = n.parse().ok()?;
                    seen = true;
                }
            }
            seen.then(|| (dev.to_owned(), io))
        })
        .collect()
}

// Linux uses a 'p' separator only after a digit, e.g. nvme0n1p1, md1p1, mmcblk0p1.
fn whole(name: &str) -> &str {
    let base = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if base.len() == name.len() {
        return name;
    }
    if let Some(parent) = base
        .strip_suffix('p')
        .filter(|s| s.ends_with(|c: char| c.is_ascii_digit()))
    {
        return parent;
    }
    if ["sd", "hd", "vd", "xvd"]
        .iter()
        .any(|p| base.starts_with(p))
    {
        base
    } else {
        name
    }
}

fn md_index(name: &str) -> Option<u32> {
    whole(name).strip_prefix("md")?.parse().ok()
}

fn docker_loop(roots: &Roots, names: &HashMap<String, String>) -> Option<String> {
    let info = text(roots.proc.join("self/mountinfo"));
    let mount = info.lines().find_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        let mut fields = left.split_ascii_whitespace();
        let device = fields.nth(2)?;
        if fields.nth(1)? != "/var/lib/docker" {
            return None;
        }
        let source = right.split_ascii_whitespace().nth(1)?;
        names
            .get(device)
            .map(String::as_str)
            .or_else(|| source.strip_prefix("/dev/"))
    });
    let mounts = text(roots.proc.join("mounts"));
    let name = mount.or_else(|| {
        mounts.lines().find_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            let dev = fields.next()?.strip_prefix("/dev/")?;
            (fields.next()? == "/var/lib/docker").then_some(dev)
        })
    })?;
    let dev = whole(name);
    dev.strip_prefix("loop")?.parse::<u32>().ok()?;
    Some(dev.to_owned())
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Docker,
    Pool,
    Array,
    Other,
}

struct Devices {
    names: HashMap<String, String>,
    lower: HashMap<String, Vec<String>>,
    pool: HashSet<String>,
    raw_array: HashMap<String, u32>,
    parity: HashSet<String>,
    docker: Option<String>,
}

impl Devices {
    fn dependencies(
        roots: &Roots,
        names: &mut HashMap<String, String>,
        numbers: HashSet<&str>,
    ) -> HashMap<String, Vec<String>> {
        let mut lower: HashMap<String, Vec<String>> = HashMap::new();
        let mut paths = HashMap::new();
        for number in numbers {
            let path = roots.sys.join("dev/block").join(number);
            if let Ok(link) = fs::read_link(&path) {
                if let Some(name) = link.file_name().and_then(|n| n.to_str()) {
                    names.insert(number.into(), name.into());
                }
            }
            if let Some(name) = names.get(number) {
                let partition = roots.sys.join("block").join(whole(name)).join(name);
                let path = if whole(name) != name && partition.is_dir() {
                    partition
                } else {
                    path
                };
                paths.insert(name.clone(), path);
            }
        }
        for entry in fs::read_dir(roots.sys.join("block"))
            .into_iter()
            .flatten()
            .flatten()
        {
            paths.insert(
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            );
        }
        for (name, path) in paths {
            for folder in ["slaves", "holders"] {
                for entry in fs::read_dir(path.join(folder))
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    let other = entry.file_name().to_string_lossy().into_owned();
                    let (upper, base) = if folder == "slaves" {
                        (&name, &other)
                    } else {
                        (&other, &name)
                    };
                    lower.entry(upper.clone()).or_default().push(base.clone());
                }
            }
            if whole(&name) != name {
                lower
                    .entry(name.clone())
                    .or_default()
                    .push(whole(&name).into());
            }
        }

        lower
    }

    fn new(
        roots: &Roots,
        storage: &Storage,
        mut names: HashMap<String, String>,
        numbers: HashSet<&str>,
    ) -> Self {
        let mut lower = Self::dependencies(roots, &mut names, numbers);
        let docker = docker_loop(roots, &names);
        let backing = docker
            .as_ref()
            .map(|dev| text(roots.sys.join("block").join(dev).join("loop/backing_file")));
        let mut pool = HashSet::new();
        let mut raw_array = HashMap::new();
        for disk in &storage.disks {
            for dev in &disk.devices {
                if disk.kind == DiskKind::Pool {
                    pool.insert(whole(dev).to_owned());
                } else if let Some(n) = disk
                    .name
                    .strip_prefix("disk")
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    raw_array.insert(whole(dev).to_owned(), n);
                }
            }
            // Loop devices do not expose their backing filesystem in slaves/.
            if let (Some(dev), Some(path)) = (&docker, &backing) {
                let mount = Path::new("/mnt").join(&disk.name);
                if Path::new(path.trim()).starts_with(mount) {
                    let deps = lower.entry(dev.clone()).or_default();
                    if disk.kind == DiskKind::Pool {
                        deps.extend(disk.devices.iter().cloned());
                    } else if let Some(n) = disk.name.strip_prefix("disk") {
                        deps.push(format!("md{n}"));
                    }
                }
            }
        }
        let parity = crate::unraid::parity_devices(roots);
        Self {
            names,
            lower,
            pool,
            raw_array,
            parity,
            docker,
        }
    }

    fn ancestors(&self, device: &str) -> HashSet<&str> {
        let mut pending: Vec<_> = self.lower.get(device).into_iter().flatten().collect();
        let mut result = HashSet::new();
        while let Some(next) = pending.pop() {
            if result.insert(next.as_str()) {
                pending.extend(self.lower.get(next).into_iter().flatten());
            }
        }
        result
    }

    fn target(&self, name: &str) -> Target {
        if Some(whole(name)) == self.docker.as_deref() {
            Target::Docker
        } else if md_index(name).is_some() {
            Target::Array
        } else if self.pool.contains(whole(name)) {
            Target::Pool
        } else {
            Target::Other
        }
    }

    fn classify(&self, now: &Counters, old: &Counters) -> IoByTarget {
        let mut active = Vec::new();
        let mut covered = HashSet::new();
        let mut covered_disks = HashSet::new();
        let mut md = HashSet::new();
        for (number, &counter) in now {
            let io = difference(counter, old.get(number).copied().unwrap_or_default());
            if io.is_zero() {
                continue;
            }
            let name = self
                .names
                .get(number)
                .map_or(number.as_str(), String::as_str);
            let lower = self.ancestors(name);
            let mut target = self.target(name);
            md.extend(md_index(name));
            for &dep in &lower {
                md.extend(md_index(dep));
                covered.insert(dep);
                if whole(dep) != whole(name) {
                    covered_disks.insert(whole(dep));
                }
            }
            if target == Target::Other {
                target = lower
                    .iter()
                    .map(|dep| self.target(dep))
                    .min()
                    .unwrap_or(Target::Other);
            }
            active.push((name, target, io));
        }
        let mut result = IoByTarget::default();
        for (name, target, io) in active {
            let base = whole(name);
            if covered.contains(name)
                || covered_disks.contains(base)
                || self.raw_array.get(base).is_some_and(|idx| md.contains(idx))
                || (!md.is_empty() && self.parity.contains(base))
            {
                continue;
            }
            match target {
                Target::Docker => result.docker += io,
                Target::Pool => result.pool += io,
                Target::Array => result.array += io,
                Target::Other => result.other += io,
            }
        }
        result
    }
}

fn disk_deltas(storage: &Storage, now: &Counters, old: &Counters) -> Vec<DiskIo> {
    storage
        .disks
        .iter()
        .map(|disk| {
            let mut io = Io::default();
            for dev in &disk.devices {
                if let (Some(&a), Some(&b)) = (now.get(dev), old.get(dev)) {
                    let sectors = difference(a, b);
                    io += Io {
                        read: sectors.read.saturating_mul(512),
                        write: sectors.write.saturating_mul(512),
                    };
                }
            }
            DiskIo {
                name: disk.name.clone(),
                io,
            }
        })
        .collect()
}

const PID_LIMIT: usize = 128;
const FD_LIMIT: usize = 512;
/// Open flags as `fdinfo` shows them on x86-64.
const O_PATH: u32 = 0o10_000_000;
const O_DIRECTORY: u32 = 0o200_000;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Process {
    pid: u32,
    start: u64,
}

type Processes = HashMap<Process, Io>;

fn field<'a>(data: &'a str, key: &str) -> Option<&'a str> {
    data.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k == key).then(|| v.trim())
    })
}

fn start_time(path: &Path) -> Option<u64> {
    // comm can contain spaces and closing parentheses. Field 3 begins after the last ')'.
    text(path.join("stat"))
        .rsplit_once(')')?
        .1
        .split_ascii_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

fn process_io(proc: &Path, pid: u32, block: bool) -> Option<(Process, Io)> {
    let path = proc.join(pid.to_string());
    let start = start_time(&path)?;
    let data = text(path.join("io"));
    let (r, w) = if block {
        ("read_bytes", "write_bytes")
    } else {
        ("rchar", "wchar")
    };
    let io = Io {
        read: field(&data, r)?.parse().ok()?,
        write: field(&data, w)?.parse().ok()?,
    };
    (start_time(&path)? == start).then_some((Process { pid, start }, io))
}

fn processes(proc: &Path, cgroup: &Path) -> Processes {
    let Ok(file) = fs::File::open(cgroup.join("cgroup.procs")) else {
        return Processes::new();
    };
    BufReader::new(file)
        .lines()
        .take(PID_LIMIT)
        .map_while(Result::ok)
        .filter_map(|line| process_io(proc, line.trim().parse().ok()?, false))
        .collect()
}

#[derive(Default)]
struct Services {
    shfs: Processes,
    smb: Processes,
}

fn services(proc: &Path) -> Services {
    let mut result = Services::default();
    for dir in fs::read_dir(proc).into_iter().flatten().flatten() {
        let Ok(pid) = dir.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let comm = text(dir.path().join("comm"));
        let (dest, block) = match comm.trim() {
            "shfs" => (&mut result.shfs, true),
            "smbd" => (&mut result.smb, false),
            _ => continue,
        };
        if let Some((id, io)) = process_io(proc, pid, block) {
            dest.insert(id, io);
        }
    }
    result
}

fn process_delta(now: &Processes, old: &Processes) -> Io {
    // Reaping moves a child's counters into its parent. Subtract across the group
    // before clamping, so the child's previous lifetime is not charged twice.
    if !now.keys().any(|id| old.contains_key(id)) {
        return Io::default();
    }
    let mut before = Io::default();
    let mut after = Io::default();
    for &v in old.values() {
        before += v;
    }
    let previous_pids: HashSet<_> = old.keys().map(|p| p.pid).collect();
    for (id, &v) in now {
        if !old.contains_key(id) && previous_pids.contains(&id.pid) {
            continue;
        }
        after += v;
    }
    subtract(after, before)
}

#[derive(Default, Clone, Copy)]
struct Evidence {
    read: bool,
    write: bool,
}

fn shfs_mounts(info: &str) -> HashSet<String> {
    info.lines()
        .filter_map(|line| {
            let (prefix, fs) = line.split_once(" - ")?;
            if fs.split_ascii_whitespace().next()? != "fuse.shfs" {
                return None;
            }
            Some(prefix.split_ascii_whitespace().next()?.to_owned())
        })
        .collect()
}

fn fd_info(path: &Path) -> Option<String> {
    // Event queues can add many megabytes of watch records after the standard fields.
    let mut buf = String::new();
    fs::File::open(path)
        .ok()?
        .take(1024)
        .read_to_string(&mut buf)
        .ok()?;
    Some(buf)
}

fn evidence(proc: &Path, live: &Processes) -> Evidence {
    let mut budget = FD_LIMIT;
    let mut found = Evidence::default();
    // Processes of one container nearly always see the same mounts.
    let mut known: HashMap<PathBuf, HashSet<String>> = HashMap::new();
    for id in live.keys() {
        if budget == 0 || found.write {
            break;
        }
        let path = proc.join(id.pid.to_string());
        let space = fs::read_link(path.join("ns/mnt")).unwrap_or_else(|_| path.clone());
        let mounts = known
            .entry(space)
            .or_insert_with(|| shfs_mounts(&text(path.join("mountinfo"))));
        if mounts.is_empty() {
            continue;
        }
        let Ok(files) = fs::read_dir(path.join("fd")) else {
            continue;
        };
        let mut seen = Evidence::default();
        for file in files.take(budget).flatten() {
            budget -= 1;
            let Some(info) = fd_info(&path.join("fdinfo").join(file.file_name())) else {
                continue;
            };
            let Some(flags) = field(&info, "flags").and_then(|s| u32::from_str_radix(s, 8).ok())
            else {
                continue;
            };
            // O_PATH descriptors cannot read data. Match the bind mount in the
            // process namespace, since readlink may only show a container path. Do not look at
            // the file itself: that would ask Unraid's share service, and may wake a disk.
            if flags & (O_PATH | O_DIRECTORY) != 0
                || !field(&info, "mnt_id").is_some_and(|id| mounts.contains(id))
            {
                continue;
            }
            seen.read = true;
            if matches!(flags & 3, 1 | 2) {
                seen.write = true;
                break;
            }
        }
        if start_time(&path) == Some(id.start) {
            found.read |= seen.read;
            found.write |= seen.write;
        }
    }
    found
}

#[derive(Default)]
struct Activity {
    chars: Processes,
    open: Evidence,
}

fn weight(current: &Activity, previous: &Activity, measured: &IoByTarget) -> Io {
    let mut v = process_delta(&current.chars, &previous.chars);
    for direct in [
        measured.docker,
        measured.pool,
        measured.array,
        measured.other,
    ] {
        v = subtract(v, direct);
    }
    if !(current.open.read || previous.open.read) {
        v.read = 0;
    }
    if !(current.open.write || previous.open.write) {
        v.write = 0;
    }
    v
}

fn allocate(sample: &mut IoSample, weights: &[Io], smb: Io, total: Io) {
    // Use wide sums: saturating the denominator to u64 would over-allocate.
    fn share(weight: u64, total: u64, sum: u128) -> u64 {
        if sum <= u128::from(total) {
            weight
        } else {
            (u128::from(weight) * u128::from(total) / sum) as u64
        }
    }
    let reads = weights
        .iter()
        .fold(u128::from(smb.read), |sum, v| sum + u128::from(v.read));
    let writes = weights
        .iter()
        .fold(u128::from(smb.write), |sum, v| sum + u128::from(v.write));
    sample.shfs_total = Some(total);
    sample.shfs_unattributed = total;
    for (container, w) in sample.containers.iter_mut().zip(weights) {
        let est = Io {
            read: share(w.read, total.read, reads),
            write: share(w.write, total.write, writes),
        };
        container.io.shares_est = est;
        sample.shfs_unattributed = subtract(sample.shfs_unattributed, est);
    }
}

#[derive(Default)]
struct Snapshot {
    time: Time,
    sectors: Counters,
    block: HashMap<ContainerId, Counters>,
    activity: HashMap<ContainerId, Activity>,
    services: Services,
}

pub struct Telemetry {
    roots: Roots,
    estimate_shares: bool,
    previous: Option<Snapshot>,
}

impl Telemetry {
    /// When enabled, estimate share traffic from process counters and open files.
    pub fn new(roots: Roots, estimate_shares: bool) -> Self {
        Self {
            roots,
            estimate_shares,
            previous: None,
        }
    }

    /// Returns None on the first call and after a gap or clock step that makes deltas meaningless.
    pub fn sample(
        &mut self,
        now: Time,
        containers: &[Container],
        storage: &Storage,
    ) -> Option<IoSample> {
        let prev = self.previous.take().filter(|s| {
            now.checked_sub(s.time)
                .is_some_and(|span| (1..=900).contains(&span))
        });
        let (names, sectors) = diskstats(&text(self.roots.proc.join("diskstats")));
        let mut snap = Snapshot {
            time: now,
            sectors,
            ..Snapshot::default()
        };
        if self.estimate_shares {
            snap.services = services(&self.roots.proc);
        }
        for c in containers.iter().filter(|c| c.running) {
            let dir = self.roots.sys.join("fs/cgroup/docker").join(c.id.as_str());
            if let Ok(data) = fs::read_to_string(dir.join("io.stat")) {
                snap.block.insert(c.id.clone(), io_stat(&data));
            }
            if self.estimate_shares {
                let chars = processes(&self.roots.proc, &dir);
                let previous = prev.as_ref().and_then(|p| p.activity.get(&c.id));
                let open = if previous.is_some_and(|p| process_delta(&chars, &p.chars).is_zero()) {
                    Evidence::default()
                } else {
                    evidence(&self.roots.proc, &chars)
                };
                snap.activity.insert(c.id.clone(), Activity { chars, open });
            }
        }
        let sample = prev.map(|old| self.deltas(containers, storage, names, &snap, &old));
        self.previous = Some(snap);
        sample
    }

    fn deltas(
        &self,
        containers: &[Container],
        storage: &Storage,
        names: HashMap<String, String>,
        snap: &Snapshot,
        old: &Snapshot,
    ) -> IoSample {
        let mut result = IoSample {
            span_secs: (snap.time - old.time) as u64,
            disks: disk_deltas(storage, &snap.sectors, &old.sectors),
            ..IoSample::default()
        };
        let numbers = snap
            .block
            .values()
            .flat_map(|map| map.keys().map(String::as_str))
            .collect();
        let devices = Devices::new(&self.roots, storage, names, numbers);
        let mut weights = Vec::new();
        for c in containers.iter().filter(|c| c.running) {
            let Some((now, before)) = snap.block.get(&c.id).zip(old.block.get(&c.id)) else {
                continue;
            };
            let io = devices.classify(now, before);
            result.containers.push(ContainerIo {
                id: c.id.clone(),
                name: c.name.clone(),
                io,
            });
            if self.estimate_shares {
                weights.push(
                    snap.activity
                        .get(&c.id)
                        .zip(old.activity.get(&c.id))
                        .map_or_else(Io::default, |(a, b)| weight(a, b, &io)),
                );
            }
        }
        if self.estimate_shares && !snap.services.shfs.is_empty() {
            let mut total = Io::default();
            for (id, &io) in &snap.services.shfs {
                if let Some(&previous) = old.services.shfs.get(id) {
                    total += subtract(io, previous);
                }
            }
            let smb = process_delta(&snap.services.smb, &old.services.smb);
            allocate(&mut result, &weights, smb, total);
        }
        result
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Fixture {
        dir: PathBuf,
        roots: Roots,
        c: Container,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("lens-io-{name}-{}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let roots = Roots {
                proc: dir.join("proc"),
                sys: dir.join("sys"),
                emhttp: dir.join("emhttp"),
                mnt: dir.join("mnt"),
            };
            let c = Container {
                id: ContainerId::parse(&"f".repeat(64)).unwrap(),
                name: "test".into(),
                image: String::new(),
                image_id: String::new(),
                running: true,
                status: String::new(),
                mounts: vec![],
                layer_bytes: None,
            };
            Self { dir, roots, c }
        }

        fn put(&self, path: &str, data: &str) {
            let target = self.dir.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, data).unwrap();
        }

        fn cgroup(&self, file: &str, data: &str) {
            self.put(
                &format!("sys/fs/cgroup/docker/{}/{file}", self.c.id.as_str()),
                data,
            );
        }

        fn task(&self, pid: u32, comm: &str, start: u64, read: u64, write: u64) {
            self.put(&format!("proc/{pid}/comm"), comm);
            self.put(
                &format!("proc/{pid}/stat"),
                &format!("{pid} (abc) def) S {}{start} 0", "0 ".repeat(18)),
            );
            self.put(
                &format!("proc/{pid}/io"),
                &format!("read_bytes: {read}\nwrite_bytes: {write}\nrchar: {read}\nwchar: {write}"),
            );
        }

        fn sample(&self, t: &mut Telemetry, now: Time) -> Option<IoSample> {
            t.sample(now, std::slice::from_ref(&self.c), &Storage::default())
        }
    }

    #[test]
    fn stacked_devices_count_once_and_members_sum_sectors() {
        let f = Fixture::new("devices");
        f.put("emhttp/var.ini", "fsState=Started");
        f.put("emhttp/disks.ini","[disk1]\ntype=Data\nfsStatus=Mounted\ndevice=sda\n[parity]\ntype=Parity\ndevice=sdb\n[cache]\ntype=Cache\nfsStatus=Mounted\ndevice=nvme0n1\n[cache2]\ntype=Cache\ndevice=sdc");
        let storage = crate::unraid::read_storage(&f.roots).unwrap();
        f.put(
            "proc/self/mountinfo",
            "40 1 7:2 / /var/lib/docker rw - btrfs /dev/loop2 rw",
        );
        f.put("sys/block/dm-0/slaves/md1p1", "");
        f.put("sys/block/sdc/holders/dm-1", "");
        f.put("sys/dev/block/8:1/holders/dm-0", "");
        std::os::unix::fs::symlink("../../block/dm-0", f.roots.sys.join("dev/block/253:0"))
            .unwrap();
        let stats = |r, w| {
            format!("8 0 sda 0 0 10 0 0 0 20\n8 16 sdb 0 0 0 0 0 0 0\n8 32 sdc 0 0 {r} 0 0 0 6\n259 0 nvme0n1 0 0 0 0 0 0 {w}\n259 1 nvme0n1p1\n9 1 md1p1\n253 1 dm-1\n7 2 loop2")
        };
        f.put("proc/diskstats", &stats(1, 9));
        f.cgroup("io.stat", "253:0 rbytes=50 wbytes=1\n8:32 rbytes=1");
        let mut t = Telemetry::new(f.roots.clone(), false);
        let cs = std::slice::from_ref(&f.c);
        assert!(t.sample(1, cs, &storage).is_none());
        f.put("proc/diskstats", &stats(3, 2));
        f.cgroup("io.stat","253:0 wbytes=4 rbytes=10\n9:1 rbytes=40\n8:0 rbytes=33\n8:16 wbytes=31\n259:1 rbytes=44\n259:0 rbytes=44\n8:32 rbytes=45\n253:1 rbytes=11\n7:2 wbytes=89\n90:2 wbytes=2\nbad\n1:3 rbytes=bad");
        let result = t.sample(61, cs, &storage).unwrap();
        let io = result.containers[0].io;
        assert_eq!(io.array, Io { read: 10, write: 3 });
        assert_eq!(io.pool.read, 55);
        assert_eq!(io.docker.write, 89);
        assert_eq!(io.other, Io { read: 0, write: 2 });
        assert_eq!(
            result.disks[1].io,
            Io {
                read: 1024,
                write: 1024
            }
        );
        assert_eq!(result.shfs_total, None);
    }

    #[test]
    fn gaps_and_vanished_cgroups_rebaseline() {
        let f = Fixture::new("gaps");
        let mut t = Telemetry::new(f.roots.clone(), false);
        assert!(f.sample(&mut t, 0).is_none());
        for time in [0, -1, 901, Time::MIN, Time::MAX, 30] {
            assert!(f.sample(&mut t, time).is_none());
        }
        f.cgroup("io.stat", "8:0 rbytes=23");
        assert!(f.sample(&mut t, 930).unwrap().containers.is_empty());
        f.cgroup("io.stat", "8:0 rbytes=27");
        assert_eq!(
            f.sample(&mut t, 990).unwrap().containers[0].io.other.read,
            4
        );
        assert!(t
            .sample(1000, &[], &Storage::default())
            .unwrap()
            .containers
            .is_empty());
        assert!(f.sample(&mut t, 1010).unwrap().containers.is_empty());
    }

    #[test]
    fn shfs_requires_open_file_and_preserves_smb_remainder() {
        let f = Fixture::new("shares");
        f.cgroup("io.stat", "8:9 rbytes=0 wbytes=0");
        f.cgroup("cgroup.procs", "10\n11\n");
        f.task(10, "app", 1, 0, 0);
        f.task(11, "child", 2, 80, 90);
        f.task(20, "shfs", 1, 1000, 1000);
        f.task(21, "shfs", 1, 100, 100);
        f.task(30, "smbd", 1, 0, 0);
        f.put("proc/10/mountinfo","7 1 0:1 /share /downloads rw - fuse.shfs shfs rw\n8 1 0:2 / /mnt/user rw - ext4 /dev/sda rw");
        f.put("proc/10/fd/3", "regular");
        f.put("proc/10/fdinfo/3", "flags:\t0100002\nmnt_id:\t7");
        let mut t = Telemetry::new(f.roots.clone(), true);
        assert!(f.sample(&mut t, 0).is_none());
        f.cgroup("cgroup.procs", "10");
        f.cgroup("io.stat", "8:9 rbytes=20 wbytes=10");
        f.task(10, "app", 1, 200, 200);
        f.task(20, "shfs", 1, 1050, 1100);
        f.task(21, "shfs", 1, 150, 300);
        f.task(30, "smbd", 1, 100, 100);
        f.put("proc/10/fdinfo/3", "flags: 0100000\nmnt_id: 7");
        let result = f.sample(&mut t, 60).unwrap();
        assert_eq!(
            result.shfs_total,
            Some(Io {
                read: 100,
                write: 300
            })
        );
        assert_eq!(
            result.containers[0].io.shares_est,
            Io {
                read: 50,
                write: 100
            }
        );
        assert_eq!(
            result.shfs_unattributed,
            Io {
                read: 50,
                write: 200
            }
        );

        f.put("proc/10/fdinfo/3", "flags: 0100002\nmnt_id: 8");
        f.task(10, "app", 1, 270, 300);
        f.task(20, "shfs", 1, 1150, 1200);
        assert_eq!(
            f.sample(&mut t, 120).unwrap().containers[0].io.shares_est,
            Io { read: 70, write: 0 }
        );
        f.task(10, "app", 1, 370, 400);
        f.task(20, "shfs", 1, 1250, 1300);
        assert!(f.sample(&mut t, 180).unwrap().containers[0]
            .io
            .shares_est
            .is_zero());

        f.task(10, "app", 2, 500, 500);
        f.task(20, "shfs", 2, 5000, 5000);
        f.put("proc/10/fdinfo/3", "flags: 2\nmnt_id: 7");
        f.task(21, "shfs", 1, 250, 400);
        let changed = f.sample(&mut t, 240).unwrap();
        assert_eq!(
            changed.shfs_unattributed,
            Io {
                read: 100,
                write: 100
            }
        );
    }

    #[test]
    fn estimates_do_not_overflow_or_exceed_totals() {
        let f = Fixture::new("limits");
        let row = ContainerIo {
            id: f.c.id.clone(),
            name: "app".into(),
            io: IoByTarget::default(),
        };
        let mut sample = IoSample {
            containers: vec![row; 3],
            ..IoSample::default()
        };
        let max = Io {
            read: u64::MAX,
            write: u64::MAX,
        };
        allocate(&mut sample, &[max; 3], max, max);
        assert_eq!(sample.containers[0].io.shares_est.write, u64::MAX / 4);
        assert_eq!(sample.shfs_unattributed.read, u64::MAX / 4 + 3);
    }

    #[test]
    fn loop_backing_partition_is_not_added_to_docker() {
        let f = Fixture::new("loop");
        f.put("emhttp/var.ini", "fsState=Started");
        f.put(
            "emhttp/disks.ini",
            "[cache]\ntype=Cache\nfsStatus=Mounted\ndevice=nvme0n1",
        );
        let storage = crate::unraid::read_storage(&f.roots).unwrap();
        f.put(
            "sys/block/loop3/loop/backing_file",
            "/mnt/cache/system/docker/docker.img\n",
        );
        f.put("proc/mounts", "/dev/loop3 /var/lib/docker btrfs rw 0 0");
        let (names, _) = diskstats("7 3 loop3\n259 1 nvme0n1p1");
        let now = io_stat("7:3 rbytes=8\n259:1 rbytes=8");
        let devices = Devices::new(
            &f.roots,
            &storage,
            names,
            now.keys().map(String::as_str).collect(),
        );
        let io = devices.classify(&now, &Counters::new());
        assert_eq!(io.docker.read, 8);
        assert!(io.pool.is_zero());
        let io = devices.classify(&io_stat("259:1 rbytes=8"), &Counters::new());
        assert_eq!(io.pool.read, 8);
    }

    #[test]
    fn fdinfo_only_needs_the_header() {
        let f = Fixture::new("fdinfo");
        f.put(
            "proc/1/fdinfo/7",
            &format!("flags: 02\nmnt_id: 17\n{}", "event\n".repeat(4096)),
        );
        let info = fd_info(&f.roots.proc.join("1/fdinfo/7")).unwrap();
        assert_eq!(info.len(), 1024);
        assert_eq!(field(&info, "mnt_id"), Some("17"));
    }
}
