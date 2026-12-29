#![no_main]
//! Kernel mount tables and the settings file.
use libfuzzer_sys::fuzz_target;
use std::path::Path;
use usagelensd::{config::Config, diagnose, scan};

fuzz_target!(|text: &str| {
    let config = Config::parse(text);
    for now in [0, 1_798_506_000, i64::from(u32::MAX)] {
        if let Some(at) = config.next_scan(now, -18_000) {
            assert!(at > now, "a scan must never be due again at once");
        }
    }
    for line in text.lines() {
        let _ = scan::parse_mount(line);
    }
    let _ = scan::foreign_mounts(text, Path::new("/mnt/disk1"));
    if let Some(quoted) = diagnose::shell_quote(text) {
        assert!(quoted.starts_with('\'') && quoted.ends_with('\''));
    }
});
