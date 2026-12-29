//! Questions answered from the last scans, without touching a disk.

use crate::model::Time;
use crate::scan::{DiskScan, Folder};
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Latest scan per disk name. Cheap to clone, so answering does not hold up the sampler.
pub type Scans = BTreeMap<String, Arc<DiskScan>>;

/// More than anyone reads; the rest is summed up.
const MAX_ENTRIES: usize = 1000;

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Entry {
    pub name: String,
    pub bytes: u64,
    pub files: u64,
    pub newest: Time,
    pub disks: Vec<(String, u64)>,
    /// Whether there is anything larger inside to open.
    pub deeper: bool,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Listing {
    pub path: String,
    pub bytes: u64,
    pub files: u64,
    pub entries: Vec<Entry>,
    /// Files directly here plus folders too small to list.
    pub rest_bytes: u64,
}

fn descend<'a>(root: &'a Folder, path: &str) -> Option<&'a Folder> {
    path.split('/')
        .filter(|p| !p.is_empty())
        .try_fold(root, |folder, name| {
            folder.children.iter().find(|c| c.name == name)
        })
}

/// One folder as the user sees it under `/mnt/user`: merged over all disks.
pub fn list(scans: &Scans, path: &str) -> Listing {
    let mut out = Listing {
        path: path.trim_matches('/').to_owned(),
        ..Listing::default()
    };
    let mut entries: BTreeMap<&str, Entry> = BTreeMap::new();
    for (disk, scan) in scans {
        let Some(folder) = descend(&scan.root, path) else {
            continue;
        };
        out.bytes += folder.bytes;
        out.files += folder.files;
        for child in &folder.children {
            let entry = entries.entry(&child.name).or_default();
            entry.name.clone_from(&child.name);
            entry.bytes += child.bytes;
            entry.files += child.files;
            entry.newest = entry.newest.max(child.newest);
            entry.deeper |= !child.children.is_empty();
            entry.disks.push((disk.clone(), child.bytes));
        }
    }
    out.entries = entries.into_values().collect();
    out.entries.sort_by_key(|e| Reverse(e.bytes));
    out.entries.truncate(MAX_ENTRIES);
    out.rest_bytes = out.bytes - out.entries.iter().map(|e| e.bytes).sum::<u64>();
    out
}

/// Sizes of shares and their direct subfolders, for growth over time.
pub fn folder_sizes(scans: &Scans, min_bytes: u64) -> Vec<(String, u64)> {
    let mut sizes: BTreeMap<String, u64> = BTreeMap::new();
    for share in scans.values().flat_map(|s| &s.root.children) {
        *sizes.entry(share.name.clone()).or_default() += share.bytes;
        for sub in &share.children {
            *sizes
                .entry(format!("{}/{}", share.name, sub.name))
                .or_default() += sub.bytes;
        }
    }
    sizes
        .into_iter()
        .filter(|(_, bytes)| *bytes >= min_bytes)
        .collect()
}

/// (share, disk, bytes) for every share on every disk.
pub fn share_usage(scans: &Scans) -> Vec<(String, String, u64)> {
    let shares = |(disk, scan): (&String, &Arc<DiskScan>)| {
        let row = |f: &Folder| (f.name.clone(), disk.clone(), f.bytes);
        scan.root.children.iter().map(row).collect::<Vec<_>>()
    };
    scans.iter().flat_map(shares).collect()
}

#[derive(Debug, Default)]
pub struct Search {
    pub min: u64,
    pub max: Option<u64>,
    /// Every word must appear somewhere in the path; case is ignored.
    pub text: String,
    pub disk: Option<String>,
    /// Folder the file must be inside, e.g. `media/tv`.
    pub under: Option<String>,
    /// Only files not modified since.
    pub older_than: Option<Time>,
    /// Only files modified since.
    pub newer_than: Option<Time>,
    pub sort: Sort,
    pub limit: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Largest,
    Oldest,
    Newest,
}

#[derive(Debug, Serialize)]
pub struct Hit<'a> {
    pub disk: &'a str,
    pub path: &'a str,
    pub size: u64,
    pub allocated: u64,
    pub modified: Time,
}

#[derive(Debug, Serialize)]
pub struct Hits<'a> {
    pub count: usize,
    pub bytes: u64,
    /// The index holds no files below this size.
    pub floor: u64,
    pub files: Vec<Hit<'a>>,
}

pub fn search<'a>(scans: &'a Scans, q: &Search) -> Hits<'a> {
    let words: Vec<String> = q
        .text
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let under = q
        .under
        .as_deref()
        .map(|u| format!("{}/", u.trim_matches('/')));
    let found = scans
        .iter()
        .filter(|(disk, _)| q.disk.as_ref().is_none_or(|d| d == *disk))
        .flat_map(|(disk, scan)| scan.files.iter().map(move |f| (disk, f)))
        .filter(|(_, f)| f.size >= q.min && q.max.is_none_or(|m| f.size <= m))
        .filter(|(_, f)| q.older_than.is_none_or(|t| f.modified < t))
        .filter(|(_, f)| q.newer_than.is_none_or(|t| f.modified >= t))
        .filter(|(_, f)| {
            under
                .as_ref()
                .is_none_or(|u| f.path.starts_with(u.as_str()))
        })
        .filter(|(_, f)| {
            words.is_empty() || {
                let path = f.path.to_lowercase();
                words.iter().all(|w| path.contains(w))
            }
        })
        .map(|(disk, f)| Hit {
            disk,
            path: &f.path,
            size: f.size,
            allocated: f.allocated,
            modified: f.modified,
        });
    let keep_best = |files: &mut Vec<Hit>| {
        match q.sort {
            Sort::Largest => files.sort_by_key(|f| Reverse(f.size)),
            Sort::Oldest => files.sort_by_key(|f| f.modified),
            Sort::Newest => files.sort_by_key(|f| Reverse(f.modified)),
        }
        files.truncate(q.limit);
    };
    let (mut count, mut bytes, mut files) = (0, 0, Vec::new());
    for hit in found {
        count += 1;
        bytes += hit.size;
        files.push(hit);
        // Only the best matches are kept, however many there are.
        if files.len() > 2 * q.limit + 1000 {
            keep_best(&mut files);
        }
    }
    keep_best(&mut files);
    Hits {
        count,
        bytes,
        floor: scans.values().map(|s| s.min_size).max().unwrap_or(0),
        files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::BigFile;

    fn folder(name: &str, bytes: u64, children: Vec<Folder>) -> Folder {
        Folder {
            name: name.into(),
            bytes,
            files: 1,
            newest: 0,
            children,
        }
    }

    fn scans() -> Scans {
        let file = |path: &str, size, modified| BigFile {
            size,
            allocated: size,
            modified,
            path: path.into(),
        };
        let one = DiskScan {
            root: folder(
                "",
                100,
                vec![folder("media", 90, vec![folder("tv", 60, vec![])])],
            ),
            files: vec![
                file("media/tv/Show S01.mkv", 60, 10),
                file("media/film.mkv", 30, 20),
            ],
            min_size: 5,
            ..DiskScan::default()
        };
        let two = DiskScan {
            root: folder(
                "",
                50,
                vec![
                    folder("media", 40, vec![folder("tv", 40, vec![])]),
                    folder("docs", 5, vec![]),
                ],
            ),
            files: vec![file("media/tv/Other.mkv", 40, 30)],
            min_size: 8,
            ..DiskScan::default()
        };
        Scans::from([
            ("disk1".into(), Arc::new(one)),
            ("disk2".into(), Arc::new(two)),
        ])
    }

    #[test]
    fn a_share_is_merged_over_its_disks() {
        let scans = scans();
        let top = list(&scans, "/");
        assert_eq!(
            (top.bytes, top.rest_bytes, top.entries[0].bytes),
            (150, 15, 130)
        );
        assert_eq!(
            top.entries[0].disks,
            [("disk1".into(), 90), ("disk2".into(), 40)]
        );
        assert_eq!(list(&scans, "media/tv").bytes, 100);
        assert_eq!(list(&scans, "media/../docs").bytes, 0);
        assert!(folder_sizes(&scans, 50).contains(&("media/tv".into(), 100)));
    }

    #[test]
    fn search_combines_filters() {
        let scans = scans();
        let paths = |q: Search| -> Vec<String> {
            search(&scans, &Search { limit: 10, ..q })
                .files
                .iter()
                .map(|f| f.path.to_owned())
                .collect()
        };
        let q = Search::default;
        assert_eq!(paths(Search { min: 40, ..q() }).len(), 2);
        assert_eq!(
            paths(Search {
                text: "s01 SHOW".into(),
                ..q()
            }),
            ["media/tv/Show S01.mkv"]
        );
        assert_eq!(
            paths(Search {
                under: Some("media/t".into()),
                ..q()
            })
            .len(),
            0
        );
        assert_eq!(
            paths(Search {
                older_than: Some(20),
                ..q()
            }),
            ["media/tv/Show S01.mkv"]
        );
        assert_eq!(
            paths(Search {
                newer_than: Some(20),
                disk: Some("disk1".into()),
                ..q()
            }),
            ["media/film.mkv"]
        );
        assert_eq!(
            paths(Search {
                sort: Sort::Newest,
                ..q()
            })[0],
            "media/tv/Other.mkv"
        );
        let limited = search(&scans, &Search { limit: 1, ..q() });
        assert_eq!(
            (
                limited.files.len(),
                limited.count,
                limited.bytes,
                limited.floor
            ),
            (1, 3, 130, 8)
        );
    }
}
