//! Measures folders with as little disk work as possible.
//!
//! Metadata only: file contents are never opened. The walk streams, so memory depends on how
//! many *large* folders exist, not on how many files. Folders under [`FOLD_BYTES`] are added to
//! their parent and forgotten.

use crate::model::Time;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const FOLD_BYTES: u64 = 50 << 20;
const MAX_FILES: usize = 100_000;
const MAX_HARDLINKS: usize = 1_000_000;
/// Deeper folders are still counted, but shown as part of their ancestor.
const MAX_DEPTH: usize = 64;
/// Snapshots repeat data that is already counted.
const SNAPSHOT_DIRS: [&str; 2] = [".zfs", ".snapshots"];

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct BigFile {
    // Field order matters: the heap that keeps the largest files compares `size` first.
    pub size: u64,
    /// Smaller than `size` for sparse files such as virtual disks.
    pub allocated: u64,
    pub modified: Time,
    /// Relative to the disk's mount point, i.e. starting with the share name.
    pub path: String,
}

#[derive(Clone, Debug, Default)]
pub struct DiskScan {
    pub root: Folder,
    pub files: Vec<BigFile>,
    /// Files smaller than this are not in `files`.
    pub min_size: u64,
    pub unreadable: u64,
    pub finished: Time,
    pub seconds: u64,
}

pub struct Options<'a> {
    pub min_file: u64,
    /// Paths relative to the mount to leave out, e.g. `system/docker`.
    pub exclude: &'a [PathBuf],
    /// Mount points below this disk that belong to other filesystems.
    pub foreign_mounts: &'a HashSet<PathBuf>,
    /// Rest this many percent of the time spent working.
    pub rest_percent: u32,
}

/// Called between folders; blocks while scanning must wait. `false` cancels the scan.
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

struct Walk<'a> {
    mount: &'a Path,
    options: &'a Options<'a>,
    hardlinks: HashSet<(u64, u64)>,
    largest: BinaryHeap<Reverse<BigFile>>,
    min_size: u64,
    unreadable: u64,
    progress: Progress,
}

/// `None` if cancelled or the mount itself cannot be read.
pub fn scan(mount: &Path, now: Time, options: &Options, gate: Gate) -> Option<DiskScan> {
    let started = Instant::now();
    let mut walk = Walk {
        mount,
        options,
        hardlinks: HashSet::new(),
        largest: BinaryHeap::new(),
        min_size: options.min_file,
        unreadable: 0,
        progress: Progress::default(),
    };
    let mut path = PathBuf::new();
    let mut stack = vec![walk.read_folder(&path, String::new())?];
    let mut worked = Instant::now();
    loop {
        if !gate(&walk.progress) {
            return None;
        }
        // Give the disk regular breathing room instead of one long burst.
        let busy = worked.elapsed();
        if busy >= Duration::from_millis(50) {
            std::thread::sleep(busy.min(Duration::from_secs(2)) * options.rest_percent / 100);
            worked = Instant::now();
        }
        let depth = stack.len();
        let frame = stack.last_mut()?;
        if let Some(name) = frame.todo.pop() {
            path.push(&name);
            if walk.is_excluded(&path) {
                path.pop();
            } else if let Some(child) = walk.read_folder(&path, name.to_string_lossy().into_owned())
            {
                stack.push(child);
            } else {
                walk.unreadable += 1;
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
        let is_share = depth == 2;
        if is_share || (done.bytes >= FOLD_BYTES && depth <= MAX_DEPTH) {
            parent.folder.children.push(done);
        }
    }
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

    /// List one folder and close it again, so no descriptor stays open while we wait.
    fn read_folder(&mut self, relative: &Path, name: String) -> Option<Frame> {
        let entries = std::fs::read_dir(self.mount.join(relative)).ok()?;
        let mut frame = Frame {
            folder: Folder {
                name,
                ..Folder::default()
            },
            todo: Vec::new(),
        };
        for entry in entries {
            let Ok(entry) = entry else {
                self.unreadable += 1;
                continue;
            };
            // `file_type` and `metadata` do not follow symlinks.
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                frame.todo.push(entry.file_name());
                continue;
            }
            match entry.metadata() {
                Ok(meta) if meta.is_file() => {
                    self.add_file(&mut frame.folder, relative, &entry.file_name(), &meta)
                }
                Ok(_) => {}
                Err(_) => self.unreadable += 1, // deleted since the listing, or damaged
            }
        }
        Some(frame)
    }

    fn add_file(
        &mut self,
        folder: &mut Folder,
        relative: &Path,
        name: &OsString,
        meta: &std::fs::Metadata,
    ) {
        if meta.nlink() > 1
            && self.hardlinks.len() < MAX_HARDLINKS
            && !self.hardlinks.insert((meta.dev(), meta.ino()))
        {
            return; // another name for a file already counted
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
        self.largest.push(Reverse(BigFile {
            size: meta.len(),
            allocated,
            modified: meta.mtime(),
            path: relative.join(name).to_string_lossy().into_owned(),
        }));
        if self.largest.len() > MAX_FILES {
            if let Some(Reverse(smallest)) = self.largest.pop() {
                self.min_size = self.min_size.max(smallest.size + 1);
            }
        }
    }

    fn finish(self, root: Folder, now: Time, started: Instant) -> DiskScan {
        let mut files: Vec<_> = self.largest.into_iter().map(|Reverse(f)| f).collect();
        // Raising the limit part-way may leave some equal-sized files behind.
        files.retain(|f| f.size >= self.min_size);
        files.sort_by_key(|f| Reverse(f.size));
        files.shrink_to_fit();
        let seconds = started.elapsed().as_secs();
        DiskScan {
            root,
            files,
            min_size: self.min_size,
            unreadable: self.unreadable,
            finished: now + seconds as Time,
            seconds,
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
        };
        let mut calls = 0;
        assert!(scan(&dir, 0, &options, &mut |_| {
            calls += 1;
            false
        })
        .is_none());
        assert_eq!(calls, 1);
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
