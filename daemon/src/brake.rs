//! Notices that the server has better things to do, long before anything hangs. Heavy work,
//! i.e. scanning folders and having containers measured, waits until that is over.

use crate::model::{Disk, Roots};
use crate::telemetry;
use std::path::Path;
use std::time::{Duration, Instant};

/// Waiting processes for each processor, averaged over a minute. The kernel also counts those
/// that wait for a disk.
const LOAD_PER_CPU: f64 = 1.5;
const LOW_MEMORY: u64 = 512 << 20;
/// Between two looks at a disk.
const LOOK: Duration = Duration::from_secs(10);
/// Reading folder information from a spinning disk is far slower than this, so more than that
/// means that something else uses it: a film, a backup, a download.
const OTHERS_BYTES: u64 = 10_000_000;

/// Ends up in sentences like "Scan paused for ...".
pub type Reason = &'static str;
pub const SLOW_DOCKER: Reason = "Docker, which answers slowly";
const BUSY_CPU: Reason = "other programs, because the processor is very busy";
const LITTLE_MEMORY: Reason = "other programs, because little memory is free";
pub const BUSY_DISK: Reason = "other programs that use this disk";

/// Whether the server as a whole is short of something. What cannot be read counts as fine.
pub fn server(proc: &Path) -> Option<Reason> {
    let text = |file| std::fs::read_to_string(proc.join(file)).unwrap_or_default();
    let is_cpu = |l: &&str| l.starts_with("cpu") && !l.starts_with("cpu ");
    let cpus = text("stat").lines().filter(is_cpu).count().max(1);
    let load = text("loadavg");
    let load = load.split(' ').next().and_then(|l| l.parse::<f64>().ok());
    if load.is_some_and(|l| l > 1.0 + LOAD_PER_CPU * cpus as f64) {
        return Some(BUSY_CPU);
    }
    let memory = text("meminfo");
    let free = memory.lines().find_map(|l| {
        let kib = l
            .strip_prefix("MemAvailable:")?
            .trim()
            .strip_suffix(" kB")?;
        kib.parse::<u64>().ok()
    });
    free.is_some_and(|kib| kib.saturating_mul(1024) < LOW_MEMORY)
        .then_some(LITTLE_MEMORY)
}

/// Watches one spinning disk during its scan. Others do not mind company.
pub struct DiskUse<'a> {
    roots: &'a Roots,
    devices: &'a [String],
    looked: Instant,
    bytes: Option<u64>,
    by_others: bool,
}

impl<'a> DiskUse<'a> {
    pub fn new(roots: &'a Roots, disk: &'a Disk, now: Instant) -> Self {
        let devices: &[String] = if disk.rotational { &disk.devices } else { &[] };
        Self {
            roots,
            devices,
            looked: now,
            bytes: telemetry::traffic(roots, devices),
            by_others: false,
        }
    }

    /// The scan stands still while this is true, so then all traffic is that of others.
    pub fn by_others(&mut self, now: Instant) -> bool {
        let passed = now.saturating_duration_since(self.looked);
        if !self.devices.is_empty() && passed >= LOOK {
            let bytes = telemetry::traffic(self.roots, self.devices);
            let moved = bytes
                .zip(self.bytes)
                .map(|(now, old)| now.saturating_sub(old));
            self.by_others =
                moved.is_some_and(|b| b as f64 / passed.as_secs_f64() > OTHERS_BYTES as f64);
            self.bytes = bytes;
            self.looked = now;
        }
        self.by_others
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::model::DiskKind;

    fn proc(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("usagelens-brake-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_busy_server_is_noticed() {
        let proc = proc("server");
        assert_eq!(server(&proc), None);
        let put = |file, text: &str| std::fs::write(proc.join(file), text).unwrap();
        put("stat", "cpu  1 2 3\ncpu0 1 2 3\ncpu1 1 2 3\nctxt 5\n");
        put(
            "meminfo",
            "MemTotal: 32000000 kB\nMemFree: 100 kB\nMemAvailable:   600000 kB\n",
        );
        put("loadavg", "3.90 1.00 0.50 2/900 1234\n");
        assert_eq!(server(&proc), None);
        put("loadavg", "4.10 1.00 0.50 2/900 1234\n");
        assert_eq!(server(&proc), Some(BUSY_CPU));
        put("loadavg", "0.10 9.00 9.00 2/900 1234\n");
        put(
            "meminfo",
            "MemTotal: 32000000 kB\nMemAvailable:   500000 kB\n",
        );
        assert_eq!(server(&proc), Some(LITTLE_MEMORY));
        std::fs::remove_dir_all(&proc).unwrap();
    }

    #[test]
    fn a_film_on_the_same_spinning_disk_goes_first() {
        let roots = Roots {
            proc: proc("disk"),
            ..Roots::default()
        };
        // Both layers of an array disk count the same bytes.
        let moved = |megabytes: u64| {
            let sectors = megabytes * 1_000_000 / 512;
            let line = |name| format!("9 1 {name} 1 0 {sectors} 0 1 0 100 0 0 0 0\n");
            std::fs::write(roots.proc.join("diskstats"), line("md1p1") + &line("sdb")).unwrap();
        };
        let mut disk = Disk {
            name: "disk1".into(),
            kind: DiskKind::Array,
            mount: "/mnt/disk1".into(),
            fs_type: "xfs".into(),
            size: 0,
            free: 0,
            rotational: true,
            asleep: false,
            devices: vec!["md1p1".into(), "sdb".into()],
            identity: 0,
        };
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        moved(0);
        let mut looking = DiskUse::new(&roots, &disk, start);
        moved(90); // 9 MB/s
        assert!(!looking.by_others(at(10)));
        moved(300);
        assert!(!looking.by_others(at(15)), "looked too early");
        assert!(looking.by_others(at(20)));
        assert!(looking.by_others(at(29)));
        assert!(!looking.by_others(at(30)));
        disk.rotational = false;
        moved(0);
        let mut flash = DiskUse::new(&roots, &disk, start);
        moved(9000);
        assert!(!flash.by_others(at(10)));
        std::fs::remove_dir_all(&roots.proc).unwrap();
    }
}
