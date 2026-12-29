//! Reads Unraid's own state files. Never touches a disk.

use crate::model::{Disk, DiskKind, Roots, Share, Storage};
use std::{collections::HashMap, fs, path::Path};

const MOVER_PID: &str = "/var/run/mover.pid";

#[derive(Default)]
struct Section {
    key: String,
    fields: HashMap<String, String>,
}

impl Section {
    fn get(&self, key: &str) -> &str {
        self.fields.get(key).map_or("", String::as_str)
    }

    fn name(&self) -> &str {
        match self.get("name") {
            "" => &self.key,
            name => name,
        }
    }

    fn flag(&self, key: &str) -> bool {
        matches!(
            self.get(key).to_ascii_lowercase().as_str(),
            "1" | "yes" | "true" | "on"
        )
    }

    fn number(&self, key: &str) -> u64 {
        self.get(key).parse().unwrap_or(0)
    }

    fn sleeping(&self) -> bool {
        let status = self.get("status").to_ascii_lowercase();
        self.flag("spundown")
            || status.contains("sby")
            || status.contains("standby")
            || matches!(self.get("color"), "green-blink" | "yellow-blink")
    }
}

fn value(s: &str) -> String {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('"') {
        if let Some(inner) = rest.strip_suffix('"') {
            return inner.replace("\\\"", "\"");
        }
    }
    s.strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .unwrap_or(s)
        .to_owned()
}

fn parse(bytes: &[u8]) -> Vec<Section> {
    let mut sections = Vec::new();
    let mut section = Section::default();
    for line in String::from_utf8_lossy(bytes).lines().map(str::trim) {
        if line.starts_with(['#', ';']) || line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            sections.push(section);
            section = Section {
                key: header.strip_suffix(']').map(value).unwrap_or_default(),
                ..Section::default()
            };
        } else if let Some((k, v)) = line.split_once('=') {
            section.fields.insert(k.trim().into(), value(v));
        }
    }
    sections.push(section);
    sections
}

fn component(s: &str) -> bool {
    !matches!(s, "" | "." | "..") && !s.contains(['/', '\0'])
}

fn disks(sections: &[Section], mnt: &Path) -> Vec<Disk> {
    // webGui's pool_name() strips both the slot number and any ~subpool suffix.
    let mut pools: HashMap<&str, Vec<&Section>> = HashMap::new();
    for slot in sections.iter().filter(|s| s.get("type") == "Cache") {
        let name = slot.name();
        let base = name.split_once('~').map_or(name, |(pool, _)| pool);
        let base = base.trim_end_matches(|c: char| c.is_ascii_digit());
        pools.entry(base).or_default().push(slot);
    }
    let mut result = Vec::new();
    for s in sections {
        let name = s.name();
        if !component(name) || !s.get("fsStatus").eq_ignore_ascii_case("Mounted") {
            continue;
        }
        let (kind, members) = match s.get("type") {
            "Data" => (DiskKind::Array, vec![s]),
            "Cache" => match pools.remove(name) {
                Some(slots) => (DiskKind::Pool, slots),
                None => continue,
            },
            _ => continue,
        };
        let mount = s.get("fsMountpoint").trim_end_matches('/');
        let leaf = mount.strip_prefix("/mnt/").unwrap_or(name);
        if !component(leaf) || (!mount.is_empty() && !mount.starts_with("/mnt/")) {
            continue;
        }
        let mut devices = Vec::new();
        for member in &members {
            let dev = member.get("device").trim_start_matches("/dev/");
            if component(dev) && !devices.iter().any(|known| known == dev) {
                devices.push(dev.to_owned());
            }
        }
        result.push(Disk {
            name: name.into(),
            kind,
            mount: mnt.join(leaf),
            fs_type: s.get("fsType").into(),
            size: s.number("fsSize").saturating_mul(1024),
            free: s.number("fsFree").saturating_mul(1024),
            rotational: members.iter().any(|m| m.flag("rotational")),
            asleep: members.iter().any(|m| m.sleeping()),
            devices,
            identity: identity(&members),
        });
    }
    result
}

/// Unraid's ids hold model and serial number. Only a checksum is kept, so they go nowhere.
fn identity(members: &[&Section]) -> u32 {
    let mut ids: Vec<&str> = members
        .iter()
        .map(|m| match m.get("id") {
            "" => m.get("device"),
            id => id,
        })
        .filter(|id| !id.is_empty())
        .collect();
    if ids.is_empty() {
        return 0;
    }
    // The same disks in other slots are still the same pool.
    ids.sort_unstable();
    let parts: Vec<&[u8]> = ids.iter().flat_map(|id| [id.as_bytes(), b"\0"]).collect();
    crate::store::crc32(&parts).max(1)
}

fn shares(sections: &[Section]) -> Vec<Share> {
    sections
        .iter()
        .filter(|s| component(&s.key) && component(s.name()))
        .map(|s| {
            let pool = |key| Some(s.get(key).to_owned()).filter(|p| !p.is_empty());
            Share {
                name: s.name().into(),
                use_cache: s.get("useCache").to_ascii_lowercase(),
                pool: pool("cachePool"),
                pool2: pool("cachePool2"),
                exclusive: s.flag("exclusive"),
            }
        })
        .collect()
}

// The Unraid md driver does not always publish its parity devices in sysfs.
pub(crate) fn parity_devices(roots: &Roots) -> std::collections::HashSet<String> {
    let bytes = fs::read(roots.emhttp.join("disks.ini")).unwrap_or_default();
    parse(&bytes)
        .iter()
        .filter(|s| s.get("type") == "Parity")
        .map(|s| s.get("device").trim_start_matches("/dev/"))
        .filter(|dev| component(dev))
        .map(str::to_owned)
        .collect()
}

fn mover_running(proc: &Path, pid_file: &Path) -> bool {
    fs::read_to_string(pid_file)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(|pid| pid > 0 && proc.join(pid.to_string()).is_dir())
}

/// Parse disks.ini, shares.ini, var.ini and the mover pid file into one snapshot.
pub fn read_storage(roots: &Roots) -> Result<Storage, String> {
    let read = |file: &str| {
        fs::read(roots.emhttp.join(file))
            .map(|bytes| parse(&bytes))
            .map_err(|e| format!("{file}: {e}"))
    };
    let vars = read("var.ini")?;
    let var = &vars[0]; // parse always emits the global section, even for an empty file.
    Ok(Storage {
        disks: disks(&read("disks.ini")?, &roots.mnt),
        shares: shares(&read("shares.ini").unwrap_or_default()),
        array_started: var.get("fsState").eq_ignore_ascii_case("Started"),
        // mdResyncPos remains positive during a pause.
        parity_busy: var.number("mdResync") > 0,
        mover_running: mover_running(&roots.proc, Path::new(MOVER_PID)),
    })
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;

    #[test]
    fn fold_slots_by_type_including_subpools() {
        let rows = parse(
            br#"
["disk-odd2"]
type="Cache"
device=sdb
status=DISK_SBY
rotational=on
["disk1"]
type=Data
device=sda
fsStatus="Mounted"
fsSize="12"
fsFree=5
fsFree=3
["disk-odd"]
type=Cache
fsType=btrfs
fsStatus=Mounted
fsMountpoint=/mnt/disk-odd
device=nvme0n1
["disk-odd~log"]
type=Cache
device=sdc
[parity]
type=Parity
fsStatus=Mounted
[disk2]
type=Data
fsStatus=""
[../bad]
type=Data
fsStatus=Mounted
"#,
        );
        let d = disks(&rows, Path::new("/fixture"));
        assert_eq!(d.len(), 2);
        assert_eq!((d[0].size, d[0].free), (12288, 3072));
        assert_eq!(d[0].devices, ["sda"]);
        assert_eq!(d[1].kind, DiskKind::Pool);
        assert_eq!(d[1].mount, Path::new("/fixture/disk-odd"));
        assert_eq!(d[1].devices, ["sdb", "nvme0n1", "sdc"]);
        assert!(d[1].asleep && d[1].rotational);
    }

    #[test]
    fn a_disk_is_known_by_its_id_not_by_its_kernel_name() {
        let identity = |fields: &str| {
            let text = format!("[disk1]\ntype=Data\nfsStatus=Mounted\n{fields}");
            disks(&parse(text.as_bytes()), Path::new("/mnt"))[0].identity
        };
        let first = identity("id=\"WDC_WD100_AAA\"\ndevice=sdb");
        assert_ne!(first, 0);
        // Kernel names change between boots.
        assert_eq!(first, identity("id=\"WDC_WD100_AAA\"\ndevice=sdf"));
        assert_ne!(first, identity("id=\"WDC_WD100_BBB\"\ndevice=sdb"));
        // Without an id the kernel name is the next best thing.
        assert_ne!(identity("device=sdb"), identity("device=sdc"));
        // A failed disk that parity stands in for has neither.
        assert_eq!(identity("id=\"\"\ndevice=\"\""), 0);
    }

    #[test]
    fn a_pool_is_another_one_when_any_member_changes() {
        let pool = |first: &str, second: &str| {
            let text = format!(
                "[cache]\ntype=Cache\nfsStatus=Mounted\nid={first}\n[cache2]\ntype=Cache\nid={second}"
            );
            disks(&parse(text.as_bytes()), Path::new("/mnt"))[0].identity
        };
        assert_eq!(pool("A", "B"), pool("B", "A"));
        assert_ne!(pool("A", "B"), pool("A", "C"));
    }

    #[test]
    fn storage_snapshot_and_paused_resync() {
        let dir = std::env::temp_dir().join(format!("lens-ini-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::create_dir(dir.join("42")).unwrap();
        let roots = Roots {
            emhttp: dir.clone(),
            proc: dir.clone(),
            ..Roots::default()
        };
        fs::write(
            dir.join("var.ini"),
            b"fsState=\"Started\"\nmdResync=0\nmdResyncPos=2",
        )
        .unwrap();
        fs::write(
            dir.join("disks.ini"),
            b"junk=\xff\n[disk1]\ntype=Data\nfsStatus=Mounted\nspundown=TRUE",
        )
        .unwrap();
        fs::write(dir.join("shares.ini"), b"[\"foo bar\"]\nuseCache=prefer\ncachePool=fast\ncachePool2=slow\nexclusive=yes\n[empty]\ncachePool=\"\"").unwrap();
        let st = read_storage(&roots).unwrap();
        assert!(st.array_started && !st.parity_busy && st.disks[0].asleep);
        assert_eq!(
            st.shares[0],
            Share {
                name: "foo bar".into(),
                use_cache: "prefer".into(),
                pool: Some("fast".into()),
                pool2: Some("slow".into()),
                exclusive: true
            }
        );
        assert_eq!(st.shares[1].pool, None);
        let pid = dir.join("pid");
        fs::write(&pid, "42\n").unwrap();
        assert!(mover_running(&dir, &pid));
        fs::write(&pid, "123").unwrap();
        assert!(!mover_running(&dir, &pid));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn seeded_ini_recovers_after_arbitrary_bytes() {
        let mut rng = crate::docker::seeded_bytes(175);
        for n in 0..256 {
            let mut data: Vec<_> = rng.by_ref().take(n).collect();
            let value: String = rng
                .by_ref()
                .take(n % 51)
                .map(|b| char::from(b"= ;a-b#_'123"[usize::from(b) % 12]))
                .collect();
            data.extend_from_slice(
                format!("\n[\"fixture\"]\nkey=first\nkey=\"{value}\"\n").as_bytes(),
            );
            let rows = parse(&data);
            let last = rows.last().unwrap();
            assert_eq!(last.name(), "fixture");
            assert_eq!(last.get("key"), value);
            assert!(disks(&rows, Path::new("/mnt"))
                .iter()
                .all(|d| d.mount.parent() == Some(Path::new("/mnt"))));
        }
    }
}
