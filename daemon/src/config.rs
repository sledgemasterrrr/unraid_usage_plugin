//! Settings from `usagelens.cfg`, as written by Unraid's own settings handler.

use crate::model::Time;
use serde::Serialize;
use std::path::PathBuf;

const DAY: i64 = 86_400;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Schedule {
    Daily,
    Weekly,
    Manual,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Config {
    pub schedule: Schedule,
    pub scan_hour: i64,
    /// Percent of working time to rest while scanning.
    pub rest_percent: u32,
    pub wake_disks: bool,
    pub min_file_mb: u64,
    pub exclude: Vec<PathBuf>,
    pub estimate_shares: bool,
    pub flush_hours: i64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schedule: Schedule::Daily,
            scan_hour: 5,
            rest_percent: 100,
            wake_disks: false,
            min_file_mb: 100,
            exclude: Vec::new(),
            estimate_shares: true,
            flush_hours: 6,
        }
    }
}

impl Config {
    /// Unknown keys are ignored and bad values keep their default.
    pub fn parse(text: &str) -> Self {
        let mut c = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches('"');
            let number = |lo: i64, hi: i64| value.parse::<i64>().ok().map(|n| n.clamp(lo, hi));
            match key.trim() {
                "SCAN" => {
                    c.schedule = match value {
                        "weekly" => Schedule::Weekly,
                        "manual" => Schedule::Manual,
                        _ => Schedule::Daily,
                    }
                }
                "SCAN_HOUR" => c.scan_hour = number(0, 23).unwrap_or(c.scan_hour),
                "SCAN_SPEED" => {
                    c.rest_percent = match value {
                        "gentle" => 300,
                        "fast" => 0,
                        _ => 100,
                    }
                }
                "WAKE_DISKS" => c.wake_disks = value == "yes",
                "MIN_FILE_MB" => {
                    c.min_file_mb = number(10, 100_000).map_or(c.min_file_mb, |n| n as u64)
                }
                "EXCLUDE" => {
                    let clean = |p: &str| PathBuf::from(p.trim().trim_matches('/'));
                    c.exclude = value
                        .split(',')
                        .map(clean)
                        .filter(|p| !p.as_os_str().is_empty())
                        .collect();
                }
                "ESTIMATE_SHARES" => c.estimate_shares = value != "no",
                "FLUSH_HOURS" => c.flush_hours = number(1, 24).unwrap_or(c.flush_hours),
                _ => {}
            }
        }
        c
    }

    /// When a disk last scanned at `last` should be scanned again.
    pub fn next_scan(&self, last: Time, offset: i64) -> Option<Time> {
        let gap = match self.schedule {
            Schedule::Daily => DAY / 2,
            Schedule::Weekly => 6 * DAY + DAY / 2,
            Schedule::Manual => return None,
        };
        let earliest = last + gap + offset;
        let slot = earliest - earliest.rem_euclid(DAY) + self.scan_hour * 3600;
        Some(if slot < earliest { slot + DAY } else { slot } - offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_values_and_survives_nonsense() {
        let c = Config::parse(
            "SCAN=\"weekly\"\nSCAN_HOUR=\"99\"\nMIN_FILE_MB=\"abc\"\nEXCLUDE=\"/system/docker/, isos ,\"\nWAKE_DISKS=\"yes\"\n=\n\"",
        );
        assert_eq!(
            (c.schedule, c.scan_hour, c.min_file_mb),
            (Schedule::Weekly, 23, 100)
        );
        assert_eq!(
            c.exclude,
            [PathBuf::from("system/docker"), PathBuf::from("isos")]
        );
        assert!(c.wake_disks);
        assert_eq!(Config::parse(""), Config::default());
    }

    #[test]
    fn next_scan_lands_on_the_chosen_hour() {
        let c = Config::default();
        let midnight = 1_800_000_000 - 8 * 3600;
        assert_eq!(
            c.next_scan(midnight + 5 * 3600, 0),
            Some(midnight + DAY + 5 * 3600)
        );
        // A scan done by hand in the evening does not cause another one a few hours later.
        assert_eq!(
            c.next_scan(midnight + 20 * 3600, 0),
            Some(midnight + 2 * DAY + 5 * 3600)
        );
        assert_eq!(
            c.next_scan(midnight + 5 * 3600, 7200),
            Some(midnight + DAY + 3 * 3600)
        );
        assert_eq!(
            Config {
                schedule: Schedule::Manual,
                ..c
            }
            .next_scan(0, 0),
            None
        );
    }
}
