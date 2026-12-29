//! Measures folders with as little disk work as possible.
//!
//! Metadata only: file contents are never opened. The walk streams, so memory depends on how
//! many *large* folders and files exist, and that is capped by [`Limits`]. Folders under
//! [`FOLD_BYTES`] are added to their parent and forgotten.

use crate::model::Time;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const FOLD_BYTES: u64 = 50 << 20;
/// Leaving out folders larger than this is worth telling.
const INCOMPLETE_FOLD: u64 = 1 << 30;
/// Deeper folders are still counted, but shown as part of their ancestor.
const MAX_DEPTH: usize = 64;
/// Top-level folders are listed even if small, but not without end.
const MAX_SHARES: usize = 500;
/// Work this long, then rest and look around.
const BURST: Duration = Duration::from_millis(50);
/// Snapshots repeat data that is already counted.
const SNAPSHOT_DIRS: [&str; 2] = [".zfs", ".snapshots"];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Folder {
    pub name: String,
    /// Allocated bytes, including everything below.
    pub bytes: u64,
    pub files: u64,
    /// Latest file modification below this folder.
    pub newest: Time,
    /// Large subfolders, biggest first.
    pub children: Vec<Folder>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BigFile {
    // Field order matters: the heap that keeps the largest files compares `size` first.
    pub size: u64,
    /// Smaller than `size` for sparse files such as virtual disks.
    pub allocated: u64,
    pub modified: Time,
    /// Relative to the disk's mount point, i.e. starting with the share name.
    pub path: String,
}

impl Folder {
    fn memory(&self) -> usize {
        size_of::<Self>() + self.name.len()
    }
}

impl BigFile {
    fn memory(&self) -> usize {
        size_of::<Self>() + self.path.len()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DiskScan {
    pub root: Folder,
    pub files: Vec<BigFile>,
    /// `files` is complete from this size up.
    pub min_size: u64,
    pub unreadable: u64,
    /// A limit was reached, so totals or subfolders are not complete.
    pub incomplete: bool,
    pub finished: Time,
    pub seconds: u64,
    /// Folders below this size were added to their parent.
    pub fold: u64,
    /// The disk's free space just before the scan, to tell later how much changed since.
    pub free: u64,
    /// Bytes written to every device of every data disk until just before the scan.
    pub written: BTreeMap<String, u64>,
    /// [`Disk::identity`](crate::model::Disk::identity) of what was scanned.
    pub identity: u32,
    /// Identifies what was left out on request.
    pub rules: u32,
}

/// Memory limits for one disk.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub file_bytes: usize,
    pub folder_bytes: usize,
    pub hardlinks: usize,
    /// Folder names waiting to be visited.
    pub pending_bytes: usize,
}

impl Limits {
    /// Shares one budget between all disks, so a large array needs no more RAM than a small one.
    pub fn for_disks(count: usize) -> Self {
        let share = |total: usize| total / count.max(1);
        Self {
            file_bytes: share(40 << 20),
            folder_bytes: share(30 << 20),
            hardlinks: 500_000,
            pending_bytes: 32 << 20,
        }
    }
}

pub struct Options<'a> {
    pub min_file: u64,
    /// Paths relative to the mount to leave out, e.g. `system/docker`.
    pub exclude: &'a [PathBuf],
    /// Mount points below this disk that belong to other filesystems.
    pub foreign_mounts: &'a HashSet<PathBuf>,
    /// Rest this many percent of the time spent working.
    pub rest_percent: u32,
    pub limits: Limits,
}

/// Called before the first read and then after every short burst of work, also inside large
/// folders; blocks while scanning must wait. `false` cancels the scan.
pub type Gate<'a> = &'a mut dyn FnMut(&Progress) -> bool;

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Progress {
    pub files: u64,
    pub bytes: u64,
}

struct Frame {
    folder: Folder,
    todo: Vec<OsString>,
}

struct Cancelled;

struct Walk<'a> {
    mount: &'a Path,
    options: &'a Options<'a>,
    gate: Gate<'a>,
    /// When the current burst of work began.
    worked: Instant,
    hardlinks: HashSet<(u64, u64)>,
    largest: BinaryHeap<Reverse<BigFile>>,
    file_bytes: usize,
    pending_bytes: usize,
    /// Memory used by the folders kept so far, and the size from which they are kept.
    folder_bytes: usize,
    fold: u64,
    min_size: u64,
    unreadable: u64,
    incomplete: bool,
    progress: Progress,
}

/// `None` if cancelled or the mount itself cannot be read.
pub fn scan(mount: &Path, now: Time, options: &Options, gate: Gate) -> Option<DiskScan> {
    let started = Instant::now();
    let mut walk = Walk {
        mount,
        options,
        gate,
        worked: started,
        hardlinks: HashSet::new(),
        largest: BinaryHeap::new(),
        file_bytes: 0,
        pending_bytes: 0,
        folder_bytes: 0,
        fold: FOLD_BYTES,
        min_size: options.min_file,
        unreadable: 0,
        incomplete: false,
        progress: Progress::default(),
    };
    if !(walk.gate)(&walk.progress) {
        return None;
    }
    let mut path = PathBuf::new();
    let mut stack = vec![walk.read_folder(&path, String::new()).ok()??];
    loop {
        walk.breathe().ok()?;
        let depth = stack.len();
        let frame = stack.last_mut()?;
        if let Some(name) = frame.todo.pop() {
            walk.pending_bytes -= pending_memory(&name);
            path.push(&name);
            if walk.is_excluded(&path) {
                path.pop();
            } else if let Some(child) = walk.read_folder(&path, printable(&name)).ok()? {
                stack.push(child);
            } else {
                path.pop();
            }
            continue;
        }
        let mut done = stack.pop()?.folder;
        done.children.sort_by_key(|c| Reverse(c.bytes));
        done.children.shrink_to_fit();
        let Some(parent) = stack.last_mut() else {
            return Some(walk.finish(done, now, started));
        };
        path.pop();
        parent.folder.bytes += done.bytes;
        parent.folder.files += done.files;
        parent.folder.newest = parent.folder.newest.max(done.newest);
        let is_share = depth == 2 && parent.folder.children.len() < MAX_SHARES;
        if is_share || (done.bytes >= walk.fold && depth <= MAX_DEPTH) {
            walk.folder_bytes += done.memory();
            parent.folder.children.push(done);
            while walk.folder_bytes > options.limits.folder_bytes && walk.fold < u64::MAX / 2 {
                walk.fold *= 2;
                walk.incomplete |= walk.fold > INCOMPLETE_FOLD;
                walk.folder_bytes = 0;
                for (level, frame) in stack.iter_mut().enumerate() {
                    walk.folder_bytes += fold_small(&mut frame.folder, walk.fold, level == 0);
                }
            }
        }
    }
}

/// Drop subfolders below `min`, whose sizes their parents already include. Returns the
/// memory still used. Recursion is bounded by [`MAX_DEPTH`].
fn fold_small(folder: &mut Folder, min: u64, is_root: bool) -> usize {
    folder.children.retain(|c| is_root || c.bytes >= min);
    folder.children.shrink_to_fit();
    let below = folder.children.iter_mut();
    below.map(|c| c.memory() + fold_small(c, min, false)).sum()
}

fn pending_memory(name: &OsStr) -> usize {
    size_of::<OsString>() + name.len()
}

/// Names on Linux are bytes, not text. Bytes that are not valid text become `\xNN`. So does the
/// backslash of a name that already looks like that, so two names never become the same.
pub fn printable(name: &OsStr) -> String {
    let mut out = String::with_capacity(name.len());
    for chunk in name.as_bytes().utf8_chunks() {
        out.push_str(&chunk.valid().replace("\\x", "\\x5Cx"));
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02X}"));
        }
    }
    out
}

/// Open `mount/relative` one folder at a time without ever following a link, so a folder
/// swapped for a link during the scan cannot send us to, or wake up, another disk. Each step
/// starts from the folder already open, which also allows paths longer than the kernel's limit.
#[cfg(target_os = "linux")]
fn open_folder(mount: &Path, relative: &Path) -> std::io::Result<std::fs::ReadDir> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let open = |path: &Path| {
        #[allow(clippy::disallowed_methods, clippy::disallowed_types)]
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let handle = |f: &std::fs::File| PathBuf::from(format!("/proc/self/fd/{}", f.as_raw_fd()));
    let mut folder = open(mount)?;
    for name in relative {
        folder = open(&handle(&folder).join(name))?;
    }
    std::fs::read_dir(handle(&folder))
}

#[cfg(not(target_os = "linux"))]
fn open_folder(mount: &Path, relative: &Path) -> std::io::Result<std::fs::ReadDir> {
    std::fs::read_dir(mount.join(relative))
}

/// Deleted, moved or replaced since it was listed. Normal on a server in use.
fn vanished(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
    )
}

impl Walk<'_> {
    fn is_excluded(&self, relative: &Path) -> bool {
        let snapshot = relative
            .file_name()
            .is_some_and(|n| SNAPSHOT_DIRS.iter().any(|s| n == *s));
        snapshot
            || self.options.exclude.iter().any(|e| e == relative)
            || self
                .options
                .foreign_mounts
                .contains(&self.mount.join(relative))
    }

    /// Give the disk regular breathing room instead of one long burst.
    fn breathe(&mut self) -> Result<(), Cancelled> {
        let busy = self.worked.elapsed();
        if busy >= BURST {
            if !(self.gate)(&self.progress) {
                return Err(Cancelled);
            }
            std::thread::sleep(busy.min(Duration::from_secs(2)) * self.options.rest_percent / 100);
            self.worked = Instant::now();
        }
        Ok(())
    }

    /// `Ok(None)` if the folder cannot be read.
    fn read_folder(&mut self, relative: &Path, name: String) -> Result<Option<Frame>, Cancelled> {
        let entries = match open_folder(self.mount, relative) {
            Ok(entries) => entries,
            Err(e) => {
                self.unreadable += u64::from(!vanished(&e));
                return Ok(None);
            }
        };
        let mut frame = Frame {
            folder: Folder {
                name,
                ..Folder::default()
            },
            todo: Vec::new(),
        };
        for entry in entries {
            self.breathe()?;
            let Ok(entry) = entry else {
                self.unreadable += 1;
                continue;
            };
            // `file_type` and `metadata` do not follow symlinks.
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                let name = entry.file_name();
                if self.pending_bytes >= self.options.limits.pending_bytes {
                    self.incomplete = true;
                    continue;
                }
                self.pending_bytes += pending_memory(&name);
                frame.todo.push(name);
                continue;
            }
            match entry.metadata() {
                Ok(meta) if meta.is_file() => {
                    self.add_file(&mut frame.folder, relative, &entry.file_name(), &meta)
                }
                Ok(_) => {}
                Err(e) => self.unreadable += u64::from(!vanished(&e)),
            }
        }
        Ok(Some(frame))
    }

    /// Whether this is another name for a file already counted.
    fn seen(&mut self, meta: &std::fs::Metadata) -> bool {
        if meta.nlink() < 2 {
            return false;
        }
        let id = (meta.dev(), meta.ino());
        if self.hardlinks.len() < self.options.limits.hardlinks {
            return !self.hardlinks.insert(id);
        }
        let known = self.hardlinks.contains(&id);
        self.incomplete |= !known;
        known
    }

    fn add_file(
        &mut self,
        folder: &mut Folder,
        relative: &Path,
        name: &OsStr,
        meta: &std::fs::Metadata,
    ) {
        if self.seen(meta) {
            return;
        }
        let allocated = meta.blocks().saturating_mul(512);
        folder.bytes += allocated;
        folder.files += 1;
        folder.newest = folder.newest.max(meta.mtime());
        self.progress.files += 1;
        self.progress.bytes += allocated;
        if meta.len() < self.min_size {
            return;
        }
        let file = BigFile {
            size: meta.len(),
            allocated,
            modified: meta.mtime(),
            path: printable(relative.join(name).as_os_str()),
        };
        self.file_bytes += file.memory();
        self.largest.push(Reverse(file));
        while self.file_bytes > self.options.limits.file_bytes {
            let Some(Reverse(smallest)) = self.largest.pop() else {
                break;
            };
            self.file_bytes -= smallest.memory();
            // Others of the same size stay listed, but only larger ones are all there.
            self.min_size = self.min_size.max(smallest.size.saturating_add(1));
        }
    }

    fn finish(self, root: Folder, now: Time, started: Instant) -> DiskScan {
        let mut files: Vec<_> = self.largest.into_iter().map(|Reverse(f)| f).collect();
        files.sort_by_key(|f| Reverse(f.size));
        files.shrink_to_fit();
        let seconds = started.elapsed().as_secs();
        DiskScan {
            root,
            files,
            min_size: self.min_size,
            unreadable: self.unreadable,
            incomplete: self.incomplete,
            finished: now + seconds as Time,
            seconds,
            fold: self.fold,
            free: 0,
            written: BTreeMap::new(),
            identity: 0,
            rules: 0,
        }
    }
}

/// Mount points strictly below `mount` that hold *other* storage, from `/proc/self/mountinfo`.
/// ZFS child datasets of the same pool are ours; btrfs subvolumes are not mounts at all.
pub fn foreign_mounts(mountinfo: &str, mount: &Path) -> HashSet<PathBuf> {
    let parsed = || mountinfo.lines().filter_map(parse_mount);
    let own_pool = parsed()
        .filter(|(point, ..)| point == mount)
        .find(|(_, fs, _)| *fs == "zfs")
        .map(|(_, _, source)| source.split('/').next().unwrap_or(source));
    parsed()
        .filter(|(point, ..)| point != mount && point.starts_with(mount))
        .filter(|(_, fs, source)| *fs != "zfs" || own_pool != source.split('/').next())
        .map(|(point, ..)| point)
        .collect()
}

/// (mount point, filesystem type, source) of one mountinfo line.
pub fn parse_mount(line: &str) -> Option<(PathBuf, &str, &str)> {
    let (left, right) = line.split_once(" - ")?;
    let point = unescape(left.split(' ').nth(4)?);
    let mut right = right.split(' ');
    Some((point.into(), right.next()?, right.next()?))
}

/// The kernel writes space, tab, newline and backslash as `\ooo`.
fn unescape(s: &str) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let code = bytes.get(i + 1..i + 4).filter(|_| bytes[i] == b'\\');
        let value = code
            .and_then(|c| std::str::from_utf8(c).ok())
            .and_then(|c| u8::from_str_radix(c, 8).ok());
        out.push(value.unwrap_or(bytes[i]));
        i += if value.is_some() { 4 } else { 1 };
    }
    OsString::from_vec(out)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("usagelens-scan-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file(path: PathBuf, bytes: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![1u8; bytes]).unwrap();
    }

    fn run(mount: &Path, exclude: &[PathBuf], foreign: &HashSet<PathBuf>) -> DiskScan {
        let options = Options {
            min_file: 1000,
            exclude,
            foreign_mounts: foreign,
            rest_percent: 0,
            limits: Limits::for_disks(1),
        };
        scan(mount, 0, &options, &mut |_| true).unwrap()
    }

    #[test]
    fn totals_match_what_is_on_disk() {
        let dir = fixture("totals");
        file(dir.join("media/a/one.mkv"), 200_000);
        file(dir.join("media/two.mkv"), 100_000);
        file(dir.join("docs/small.txt"), 10);
        let scan = run(&dir, &[], &HashSet::new());
        assert_eq!(scan.root.files, 3);
        assert!(scan.root.bytes >= 300_000);
        assert_eq!(
            scan.root.bytes,
            scan.root.children.iter().map(|c| c.bytes).sum::<u64>()
        );
        assert_eq!(scan.root.children[0].name, "media");
        assert!(
            scan.root.children[0].children.is_empty(),
            "small folders are folded"
        );
        let found: Vec<_> = scan.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(found, ["media/a/one.mkv", "media/two.mkv"]);
    }

    #[test]
    fn hardlinks_count_once_and_symlinks_are_not_followed() {
        let dir = fixture("links");
        file(dir.join("media/movie.mkv"), 100_000);
        fs::hard_link(dir.join("media/movie.mkv"), dir.join("media/copy.mkv")).unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("media/loop")).unwrap();
        std::os::unix::fs::symlink(dir.join("media/movie.mkv"), dir.join("link.mkv")).unwrap();
        let scan = run(&dir, &[], &HashSet::new());
        assert_eq!((scan.root.files, scan.files.len()), (1, 1));
    }

    #[test]
    fn exclusions_snapshots_and_other_mounts_are_skipped() {
        let dir = fixture("skip");
        for name in [
            "keep/a",
            "system/docker/b",
            ".snapshots/c",
            "keep/.zfs/d",
            "other/e",
        ] {
            file(dir.join(name), 5000);
        }
        let foreign = HashSet::from([dir.join("other")]);
        let scan = run(&dir, &["system/docker".into()], &foreign);
        assert_eq!(
            scan.files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            ["keep/a"]
        );
    }

    #[test]
    fn cancelling_stops_immediately() {
        let dir = fixture("cancel");
        file(dir.join("a/b/c"), 1);
        let options = Options {
            min_file: 1,
            exclude: &[],
            foreign_mounts: &HashSet::new(),
            rest_percent: 0,
            limits: Limits::for_disks(1),
        };
        let mut calls = 0;
        assert!(scan(&dir, 0, &options, &mut |_| {
            calls += 1;
            false
        })
        .is_none());
        assert_eq!(calls, 1);
    }

    /// A folder replaced by a link after it was listed must not be followed.
    #[test]
    #[cfg(target_os = "linux")]
    fn swapped_folders_are_not_followed() {
        let dir = fixture("swap");
        let outside = fixture("swap-outside");
        file(outside.join("b/secret"), 5000);
        file(dir.join("a/b/ok"), 5000);
        let open = |path: &str| open_folder(&dir, Path::new(path));
        assert!(open("a/b").is_ok());
        fs::rename(dir.join("a"), dir.join("moved")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("a")).unwrap();
        assert!(vanished(&open("a").unwrap_err()));
        assert!(vanished(&open("a/b").unwrap_err()));
        assert!(open("moved/b").is_ok());
    }

    #[test]
    fn very_deep_trees_do_not_overflow() {
        let dir = fixture("deep");
        let mut path = dir.clone();
        for _ in 0..200 {
            path.push("d");
        }
        file(path.join("f"), 2000);
        assert_eq!(run(&dir, &[], &HashSet::new()).root.files, 1);
    }

    #[test]
    fn limits_drop_the_smallest_and_say_so() {
        let dir = fixture("limits");
        for i in 0..20 {
            file(dir.join(format!("s/{i:02}")), 5000);
        }
        file(dir.join("s/big"), 9000);
        let none = HashSet::new();
        let options = |limits| Options {
            min_file: 1000,
            exclude: &[],
            foreign_mounts: &none,
            rest_percent: 0,
            limits,
        };
        let tight = Limits {
            file_bytes: 5 * (size_of::<BigFile>() + 5),
            ..Limits::for_disks(1)
        };
        let result = scan(&dir, 0, &options(tight), &mut |_| true).unwrap();
        // Equal sizes must not wipe each other out.
        assert!((4..=5).contains(&result.files.len()));
        assert_eq!((result.files[0].size, result.min_size), (9000, 5001));
        assert_eq!(result.root.files, 21);

        for i in 0..5 {
            fs::hard_link(dir.join("s/big"), dir.join(format!("s/link{i}"))).unwrap();
        }
        let one = Limits {
            hardlinks: 1,
            ..Limits::for_disks(1)
        };
        let result = scan(&dir, 0, &options(one), &mut |_| true).unwrap();
        assert_eq!((result.root.files, result.incomplete), (21, false));
    }

    #[test]
    fn folding_keeps_shares_and_totals() {
        let leaf = |bytes| Folder {
            bytes,
            ..Folder::default()
        };
        let mut root = leaf(100);
        root.children = vec![leaf(5), leaf(95)];
        root.children[1].children = vec![leaf(90), leaf(5)];
        assert_eq!(fold_small(&mut root, 50, true), 3 * size_of::<Folder>());
        assert_eq!(
            (root.children.len(), root.children[1].children.len()),
            (2, 1)
        );
    }

    #[test]
    fn different_unreadable_names_stay_different() {
        let name = |b: &[u8]| printable(OsStr::from_bytes(b));
        assert_eq!(name("Zoë".as_bytes()), "Zoë");
        assert_eq!(name(b"a\xff.mkv"), "a\\xFF.mkv");
        assert_ne!(name(b"a\xff"), name(b"a\xfe"));
        assert_ne!(name(b"a\xff"), name(b"a\\xFF"));
        assert_eq!(name(b"plain\\name"), "plain\\name");
    }

    #[test]
    fn child_datasets_are_ours_and_bind_mounts_are_not() {
        let info = "\
30 1 0:40 / /mnt/tank rw - zfs tank rw
31 30 0:41 / /mnt/tank/media rw - zfs tank/media rw
32 30 0:42 / /mnt/tank/bak rw - zfs other/bak rw
33 30 7:2 / /mnt/tank/my\\040img rw - btrfs /dev/loop2 rw
34 1 9:1 / /mnt/tank2 rw - xfs /dev/md1p1 rw
garbage";
        let found = foreign_mounts(info, Path::new("/mnt/tank"));
        assert_eq!(
            found,
            HashSet::from(["/mnt/tank/bak".into(), "/mnt/tank/my img".into()])
        );
    }
}
