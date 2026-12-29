//! Bounded time series: how storage changed and who caused disk traffic.
//!
//! Every sample is added to three rings at once (5 minutes, 1 hour, 1 local day), so any query
//! reads one ring and nothing ever needs to be compacted.

use crate::model::{Disk, Io, IoByTarget, IoSample, Time};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

const FINE: i64 = 300;
const HOUR: i64 = 3600;
const DAY: i64 = 86_400;
/// Two days of 5-minute points, 40 days of hours, 5 years of days.
const KEEP: [usize; 3] = [576, 960, 1830];
/// Smaller wobbles are filesystem bookkeeping, not user data. They are carried over, not lost.
const NOISE: u64 = 4 << 20;
const MAX_FOLDERS_PER_DAY: usize = 300;

/// Index into `History::names`.
type NameId = u32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub added: u64,
    pub removed: u64,
}

impl Change {
    fn apply(&mut self, delta: i64) {
        if delta >= 0 {
            self.added += delta as u64;
        } else {
            self.removed += delta.unsigned_abs();
        }
    }
    fn merge(&mut self, o: Self) {
        self.added += o.added;
        self.removed += o.removed;
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Bucket {
    start: Time,
    /// Seconds of I/O sampling that landed here; less than the bucket length means gaps.
    covered: u32,
    /// Bytes in use over all data disks at the end of the bucket.
    used: u64,
    total: Change,
    disks: Vec<(NameId, Change)>,
    disk_io: Vec<(NameId, Io)>,
    containers: Vec<(NameId, IoByTarget)>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Baseline {
    size: u64,
    free: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct FolderDay {
    start: Time,
    bytes: Vec<(NameId, u64)>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct History {
    names: Vec<String>,
    rings: [VecDeque<Bucket>; 3],
    folders: VecDeque<FolderDay>,
    baseline: BTreeMap<String, Baseline>,
    /// When recording first started, so the UI can say how far back answers go.
    pub since: Time,
}

fn upsert<T: Default>(list: &mut Vec<(NameId, T)>, id: NameId) -> &mut T {
    let i = list.iter().position(|(n, _)| *n == id).unwrap_or_else(|| {
        list.push((id, T::default()));
        list.len() - 1
    });
    &mut list[i].1
}

fn merge_io(into: &mut IoByTarget, o: &IoByTarget) {
    into.docker += o.docker;
    into.pool += o.pool;
    into.array += o.array;
    into.other += o.other;
    into.shares_est += o.shares_est;
}

/// Start of the bucket holding `now`. Days follow the server's local midnight.
fn bucket_start(ring: usize, now: Time, offset: i64) -> Time {
    match ring {
        0 => now - now.rem_euclid(FINE),
        1 => now - now.rem_euclid(HOUR),
        _ => now - (now + offset).rem_euclid(DAY),
    }
}

impl History {
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        postcard::from_bytes(bytes).ok()
    }

    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(self).unwrap_or_default()
    }

    /// Give up the oldest tenth of the detail when a snapshot no longer fits its slot.
    pub fn shed(&mut self) {
        for ring in &mut self.rings {
            let drop = ring.len().div_ceil(10);
            ring.drain(..drop);
        }
        let drop = self.folders.len().div_ceil(10);
        self.folders.drain(..drop);
        self.forget_unused_names();
    }

    fn name_id(&mut self, name: &str) -> NameId {
        if let Some(i) = self.names.iter().position(|n| n == name) {
            return i as NameId;
        }
        self.names.push(name.to_owned());
        (self.names.len() - 1) as NameId
    }

    fn name(&self, id: NameId) -> &str {
        self.names.get(id as usize).map_or("?", String::as_str)
    }

    /// Each ring's bucket for `now`, creating it and dropping the oldest when needed.
    fn each_bucket(&mut self, now: Time, offset: i64, mut edit: impl FnMut(&mut Bucket)) {
        if self.since == 0 {
            self.since = now;
        }
        for (i, ring) in self.rings.iter_mut().enumerate() {
            let start = bucket_start(i, now, offset);
            // If the clock stepped back, keep adding to the newest bucket: order matters more.
            if ring.back().is_none_or(|b| b.start < start) {
                let used = ring.back().map_or(0, |b| b.used);
                ring.push_back(Bucket {
                    start,
                    used,
                    ..Bucket::default()
                });
                while ring.len() > KEEP[i] {
                    ring.pop_front();
                }
            }
            if let Some(bucket) = ring.back_mut() {
                edit(bucket);
            }
        }
    }

    /// Compare free space with the last sample. Only disks present both times, with the same
    /// size, count: a new or replaced disk is not "data added".
    pub fn record_space(&mut self, now: Time, offset: i64, disks: &[Disk]) {
        let used = disks.iter().map(|d| d.size.saturating_sub(d.free)).sum();
        let mut deltas = Vec::new();
        for disk in disks {
            let last = self.baseline.get(&disk.name).copied();
            // ZFS reports a slightly different size every time.
            let same = last.is_some_and(|b| b.size.abs_diff(disk.size) <= disk.size / 20);
            if let (Some(base), true) = (last, same) {
                if base.free.abs_diff(disk.free) < NOISE {
                    continue;
                }
                deltas.push((
                    self.name_id(&disk.name),
                    base.free as i64 - disk.free as i64,
                ));
            }
            let base = Baseline {
                size: disk.size,
                free: disk.free,
            };
            self.baseline.insert(disk.name.clone(), base);
        }
        // The total nets disks against each other, so moving a file is not add + remove.
        let net = deltas.iter().map(|(_, d)| d).sum();
        self.each_bucket(now, offset, |bucket| {
            bucket.used = used;
            bucket.total.apply(net);
            for &(id, delta) in &deltas {
                upsert(&mut bucket.disks, id).apply(delta);
            }
        });
    }

    /// Containers are keyed by name, because Unraid recreates them (new id) on every update.
    pub fn record_io(&mut self, now: Time, offset: i64, sample: &IoSample) {
        let containers: Vec<_> = sample
            .containers
            .iter()
            .filter(|c| c.io != IoByTarget::default())
            .map(|c| (self.name_id(&c.name), c.io))
            .collect();
        let disks: Vec<_> = sample
            .disks
            .iter()
            .filter(|d| !d.io.is_zero())
            .map(|d| (self.name_id(&d.name), d.io))
            .collect();
        self.each_bucket(now, offset, |bucket| {
            bucket.covered = bucket.covered.saturating_add(sample.span_secs as u32);
            for (id, io) in &containers {
                merge_io(upsert(&mut bucket.containers, *id), io);
            }
            for (id, io) in &disks {
                *upsert(&mut bucket.disk_io, *id) += *io;
            }
        });
    }

    /// Store folder sizes for today, replacing an earlier scan of the same day.
    pub fn record_folders(&mut self, now: Time, offset: i64, mut folders: Vec<(String, u64)>) {
        folders.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
        folders.truncate(MAX_FOLDERS_PER_DAY);
        let start = bucket_start(2, now, offset);
        let bytes = folders
            .iter()
            .map(|(name, b)| (self.name_id(name), *b))
            .collect();
        if self.folders.back().is_some_and(|d| d.start >= start) {
            self.folders.pop_back();
        }
        self.folders.push_back(FolderDay { start, bytes });
        while self.folders.len() > KEEP[2] {
            self.folders.pop_front();
        }
    }

    /// Drop names no longer referenced and renumber the rest.
    pub fn forget_unused_names(&mut self) {
        let mut map: Vec<Option<NameId>> = vec![None; self.names.len()];
        let mut kept = Vec::new();
        let names = &self.names;
        let mut visit = |id: &mut NameId| {
            let slot = &mut map[*id as usize];
            *id = *slot.get_or_insert_with(|| {
                kept.push(names[*id as usize].clone());
                (kept.len() - 1) as NameId
            });
        };
        for bucket in self.rings.iter_mut().flatten() {
            bucket.disks.iter_mut().for_each(|(id, _)| visit(id));
            bucket.disk_io.iter_mut().for_each(|(id, _)| visit(id));
            bucket.containers.iter_mut().for_each(|(id, _)| visit(id));
        }
        for day in &mut self.folders {
            day.bytes.iter_mut().for_each(|(id, _)| visit(id));
        }
        self.names = kept;
    }

    /// A decoded snapshot is only used if every index is in range.
    pub fn is_consistent(&self) -> bool {
        let n = self.names.len() as NameId;
        let buckets = self.rings.iter().flatten().all(|b| {
            b.disks.iter().all(|x| x.0 < n)
                && b.disk_io.iter().all(|x| x.0 < n)
                && b.containers.iter().all(|x| x.0 < n)
        });
        buckets && self.folders.iter().all(|d| d.bytes.iter().all(|x| x.0 < n))
    }
}

// -------------------------------------------------------------------- queries

/// Half-open interval `[from, to)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Range {
    pub from: Time,
    pub to: Time,
}

/// Days since 1970-01-01 to (year, month, day). Howard Hinnant's civil_from_days.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        yoe + era * 400 + i64::from(month <= 2),
        month,
        doy - (153 * mp + 2) / 5 + 1,
    )
}

/// Named calendar range containing `now`, on the server's local calendar.
pub fn named_range(name: &str, now: Time, offset_at: &dyn Fn(Time) -> i64) -> Option<Range> {
    let today = (now + offset_at(now)).div_euclid(DAY);
    let (_, month, day) = civil(today);
    let first_day = match name {
        "today" => today,
        "week" => today - (today + 3).rem_euclid(7), // 1970-01-01 was a Thursday; weeks start Monday
        "month" => today - (day - 1),
        "year" => {
            let mut d = today - (day - 1);
            let mut m = month;
            while m > 1 {
                d -= 1;
                d -= civil(d).2 - 1;
                m -= 1;
            }
            d
        }
        _ => return None,
    };
    let guess = first_day * DAY - offset_at(now);
    // The offset at local midnight may differ from now's (daylight saving).
    Some(Range {
        from: first_day * DAY - offset_at(guess),
        to: now + 1,
    })
}

#[derive(Debug, Default, Serialize)]
pub struct Point {
    pub t: Time,
    pub used: u64,
    pub added: u64,
    pub removed: u64,
    pub disk: Io,
    /// False if monitoring was off for the whole step.
    pub covered: bool,
}

#[derive(Debug, Serialize)]
pub struct Named<T> {
    pub name: String,
    #[serde(flatten)]
    pub value: T,
}

#[derive(Debug, Serialize)]
pub struct Growth {
    /// The two scan days compared.
    pub from: Time,
    pub to: Time,
    /// (folder, size now, change)
    pub rows: Vec<(String, u64, i64)>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub range: Range,
    /// Seconds per point.
    pub step: i64,
    /// Where the data actually begins, if later than `range.from`.
    pub data_from: Time,
    pub total: Change,
    pub disks: Vec<Named<Change>>,
    pub disk_io: Vec<Named<Io>>,
    pub containers: Vec<Named<IoByTarget>>,
    pub points: Vec<Point>,
}

/// Traffic of a container for ranking: direct I/O plus the user-share estimate. docker.img bytes
/// are left out because they may already be included in the pool's.
fn weight(io: &IoByTarget) -> u64 {
    let direct = [io.pool, io.array, io.other, io.shares_est];
    direct
        .iter()
        .map(|x| x.read + x.write)
        .sum::<u64>()
        .max(io.docker.read + io.docker.write)
}

impl History {
    /// The finest ring that still reaches back to `from`.
    fn ring_for(&self, range: Range) -> usize {
        let long = range.to - range.from;
        for (i, limit) in [(0, 2 * DAY), (1, 40 * DAY)] {
            let reaches = self.rings[i].front().is_some_and(|b| b.start <= range.from)
                || self.rings[i].len() < KEEP[i];
            if long <= limit && reaches {
                return i;
            }
        }
        2
    }

    fn within(&self, ring: usize, range: Range) -> impl Iterator<Item = &Bucket> {
        self.rings[ring]
            .iter()
            .filter(move |b| b.start >= range.from && b.start < range.to)
    }

    pub fn change(&self, range: Range) -> Change {
        let mut sum = Change::default();
        self.within(self.ring_for(range), range)
            .for_each(|b| sum.merge(b.total));
        sum
    }

    pub fn report(&self, range: Range, max_points: usize) -> Report {
        let ring = self.ring_for(range);
        let mut total = Change::default();
        let (mut disks, mut disk_io, mut containers) = (Vec::new(), Vec::new(), Vec::new());
        let mut points: Vec<Point> = Vec::new();
        for b in self.within(ring, range) {
            total.merge(b.total);
            b.disks
                .iter()
                .for_each(|(id, c)| upsert::<Change>(&mut disks, *id).merge(*c));
            b.disk_io
                .iter()
                .for_each(|(id, io)| *upsert::<Io>(&mut disk_io, *id) += *io);
            b.containers
                .iter()
                .for_each(|(id, io)| merge_io(upsert(&mut containers, *id), io));
        }
        let unit = [FINE, HOUR, DAY][ring];
        let count = self.within(ring, range).count();
        let group = count.div_ceil(max_points.max(1)).max(1) as i64;
        let step = unit * group;
        for b in self.within(ring, range) {
            // Group by position on the time axis, so a gap stays visible as missing points.
            let slot = (b.start - range.from).div_euclid(step);
            let t = if group == 1 {
                b.start
            } else {
                range.from + slot * step
            };
            if points.last().is_none_or(|p| p.t != t) {
                points.push(Point {
                    t,
                    ..Point::default()
                });
            }
            if let Some(p) = points.last_mut() {
                p.used = b.used;
                p.added += b.total.added;
                p.removed += b.total.removed;
                b.disk_io.iter().for_each(|(_, io)| p.disk += *io);
                p.covered |= b.covered > 0;
            }
        }
        disks.sort_by_key(|(_, c)| std::cmp::Reverse(c.added + c.removed));
        disk_io.sort_by_key(|(_, io)| std::cmp::Reverse(io.read + io.write));
        containers.sort_by_key(|(_, io)| std::cmp::Reverse(weight(io)));
        Report {
            range,
            step,
            data_from: self
                .within(ring, range)
                .next()
                .map_or(range.to, |b| b.start.max(self.since)),
            total,
            disks: self.named(disks),
            disk_io: self.named(disk_io),
            containers: self.named(containers),
            points,
        }
    }

    fn named<T>(&self, list: Vec<(NameId, T)>) -> Vec<Named<T>> {
        list.into_iter()
            .map(|(id, value)| Named {
                name: self.name(id).to_owned(),
                value,
            })
            .collect()
    }

    /// One container's traffic over time: (bucket start, traffic).
    pub fn container_points(&self, name: &str, range: Range) -> Vec<(Time, IoByTarget)> {
        let Some(id) = self.names.iter().position(|n| n == name) else {
            return Vec::new();
        };
        self.within(self.ring_for(range), range)
            .map(|b| {
                let io = b.containers.iter().find(|(n, _)| *n as usize == id);
                (b.start, io.map_or_else(IoByTarget::default, |(_, io)| *io))
            })
            .collect()
    }

    /// Folder growth between the first and last scan day in range, largest change first.
    pub fn folder_growth(&self, range: Range) -> Option<Growth> {
        // Start from the last scan before the range, so "today" compares with yesterday.
        let first = self
            .folders
            .iter()
            .rfind(|d| d.start < range.from)
            .or_else(|| self.folders.iter().find(|d| d.start < range.to))?;
        let last = self.folders.iter().rfind(|d| d.start < range.to)?;
        if first.start >= last.start {
            return None;
        }
        let old: BTreeMap<_, _> = first.bytes.iter().copied().collect();
        let new: BTreeMap<_, _> = last.bytes.iter().copied().collect();
        let mut out: Vec<_> = old
            .keys()
            .chain(new.keys().filter(|id| !old.contains_key(id)))
            .map(|id| {
                let now = new.get(id).copied().unwrap_or(0);
                let before = old.get(id).copied().unwrap_or(0);
                (self.name(*id).to_owned(), now, now as i64 - before as i64)
            })
            .filter(|(_, _, delta)| delta.unsigned_abs() >= NOISE)
            .collect();
        out.sort_by_key(|(_, _, delta)| std::cmp::Reverse(delta.unsigned_abs()));
        Some(Growth {
            from: first.start,
            to: last.start,
            rows: out,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ContainerId, ContainerIo, DiskKind};

    const GB: u64 = 1 << 30;
    const T0: Time = 1_800_000_000; // 2027-01-15 08:00:00 UTC, a Friday

    fn disk(name: &str, used: u64) -> Disk {
        Disk {
            name: name.into(),
            kind: DiskKind::Array,
            mount: format!("/mnt/{name}").into(),
            fs_type: "xfs".into(),
            size: 1000 * GB,
            free: 1000 * GB - used,
            rotational: true,
            asleep: false,
            devices: vec![],
        }
    }

    fn all() -> Range {
        Range {
            from: T0 - DAY,
            to: T0 + DAY,
        }
    }

    #[test]
    fn counts_added_and_removed_separately() {
        let mut h = History::default();
        for (i, used) in [100, 130, 110].into_iter().enumerate() {
            h.record_space(T0 + i as i64 * FINE, 0, &[disk("disk1", used * GB)]);
        }
        assert_eq!(
            h.change(all()),
            Change {
                added: 30 * GB,
                removed: 20 * GB
            }
        );
        assert_eq!(h.report(all(), 100).points.last().unwrap().used, 110 * GB);
    }

    #[test]
    fn moving_between_disks_is_not_growth() {
        let mut h = History::default();
        h.record_space(T0, 0, &[disk("cache", 50 * GB), disk("disk1", 100 * GB)]);
        h.record_space(
            T0 + FINE,
            0,
            &[disk("cache", 10 * GB), disk("disk1", 140 * GB)],
        );
        assert_eq!(h.change(all()), Change::default());
        let disks = h.report(all(), 100).disks;
        assert_eq!(
            disks
                .iter()
                .find(|d| d.name == "disk1")
                .unwrap()
                .value
                .added,
            40 * GB
        );
    }

    #[test]
    fn a_new_or_replaced_disk_is_not_growth() {
        let mut h = History::default();
        h.record_space(T0, 0, &[disk("disk1", 100 * GB)]);
        let mut bigger = disk("disk1", 300 * GB);
        bigger.size *= 2;
        h.record_space(T0 + FINE, 0, &[bigger, disk("disk2", 500 * GB)]);
        assert_eq!(h.change(all()), Change::default());
    }

    #[test]
    fn small_changes_accumulate_instead_of_vanishing() {
        let mut h = History::default();
        for i in 0..11 {
            h.record_space(
                T0 + i * FINE,
                0,
                &[disk("disk1", 100 * GB + i as u64 * (1 << 20))],
            );
        }
        assert_eq!(h.change(all()).added, 8 << 20);
    }

    #[test]
    fn calendar_ranges_follow_the_local_clock() {
        let utc = |_| 0;
        let at = |name| named_range(name, T0, &utc).unwrap().from;
        assert_eq!(at("today"), T0 - 8 * HOUR);
        assert_eq!(at("week"), T0 - 8 * HOUR - 4 * DAY);
        assert_eq!(at("month"), T0 - 8 * HOUR - 14 * DAY);
        assert_eq!(at("year"), T0 - 8 * HOUR - 14 * DAY);
        // At UTC-10 it is still the evening of the 14th.
        assert_eq!(
            named_range("today", T0, &|_| -10 * HOUR).unwrap().from,
            T0 - 22 * HOUR
        );
        assert!(named_range("decade", T0, &utc).is_none());
        // 2024-12-31 (leap year): the year starts 365 days earlier.
        let eve = 1_735_603_200;
        assert_eq!(
            named_range("year", eve, &utc).unwrap().from,
            eve - 365 * DAY
        );
        // Clocks went forward after midnight: midnight used the old offset.
        let spring = |t| if t >= T0 - 5 * HOUR { HOUR } else { 0 };
        assert_eq!(
            named_range("today", T0, &spring).unwrap().from,
            T0 - 8 * HOUR
        );
    }

    fn io_sample(name: &str, write: u64) -> IoSample {
        let io = IoByTarget {
            pool: Io { read: 0, write },
            ..IoByTarget::default()
        };
        let id = ContainerId::parse(&"a".repeat(64)).unwrap();
        IoSample {
            span_secs: 60,
            containers: vec![ContainerIo {
                id,
                name: name.into(),
                io,
            }],
            ..IoSample::default()
        }
    }

    #[test]
    fn every_ring_gives_the_same_total() {
        let mut h = History::default();
        for i in 0..200 {
            h.record_io(T0 + i * 60, 0, &io_sample("plex", 10));
        }
        for ring in &h.rings {
            let sum: u64 = ring
                .iter()
                .flat_map(|b| &b.containers)
                .map(|c| c.1.pool.write)
                .sum();
            assert_eq!(sum, 2000);
        }
        let report = h.report(
            Range {
                from: T0,
                to: T0 + DAY,
            },
            10,
        );
        assert_eq!(report.containers[0].value.pool.write, 2000);
        assert!(report.points.len() <= 11);
    }

    #[test]
    fn rings_stay_bounded_and_round_trip() {
        let mut h = History::default();
        for i in 0..3000 {
            h.record_io(T0 + i * FINE, 0, &io_sample(&format!("c{}", i % 7), 1));
        }
        assert_eq!(h.rings[0].len(), KEEP[0]);
        let copy = History::decode(&h.encode()).unwrap();
        assert!(copy.is_consistent());
        assert_eq!(copy.encode(), h.encode());
        h.shed();
        assert!(h.is_consistent() && h.rings[0].len() < KEEP[0]);
        assert!(History::decode(b"garbage").is_none_or(|h| h.rings[0].is_empty()));
    }

    #[test]
    fn unused_names_are_forgotten_without_mixing_up_the_rest() {
        let mut h = History::default();
        h.record_io(T0, 0, &io_sample("old", 5));
        h.record_io(T0 + 2000 * DAY, 0, &io_sample("kept", 7));
        h.rings.iter_mut().for_each(|r| drop(r.pop_front()));
        h.forget_unused_names();
        assert_eq!(h.names, ["kept"]);
        let r = h.report(
            Range {
                from: T0,
                to: T0 + 3000 * DAY,
            },
            10,
        );
        assert_eq!(
            (
                r.containers[0].name.as_str(),
                r.containers[0].value.pool.write
            ),
            ("kept", 7)
        );
    }

    #[test]
    fn folder_growth_compares_scan_days() {
        let mut h = History::default();
        h.record_folders(
            T0 - DAY,
            0,
            vec![("media".into(), 10 * GB), ("gone".into(), GB)],
        );
        assert!(h.folder_growth(all()).is_none());
        h.record_folders(
            T0,
            0,
            vec![("media".into(), 14 * GB), ("new".into(), 2 * GB)],
        );
        let rows = h.folder_growth(all()).unwrap().rows;
        assert_eq!(rows[0], ("media".into(), 14 * GB, 4 * GB as i64));
        assert!(rows.contains(&("gone".into(), 0, -(GB as i64))));
        assert!(rows.contains(&("new".into(), 2 * GB, 2 * GB as i64)));
    }
}
