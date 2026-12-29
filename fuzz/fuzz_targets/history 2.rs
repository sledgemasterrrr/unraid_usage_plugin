#![no_main]
//! A damaged history file that still decodes must not break recording or reports.
use libfuzzer_sys::fuzz_target;
use usagelensd::history::{named_range, History};
use usagelensd::model::{IoSample, Storage};

fuzz_target!(|data: &[u8]| {
    let Some(mut h) = History::decode(data).filter(History::is_consistent) else {
        return;
    };
    let now = 1_798_506_000;
    for name in ["24h", "today", "week", "month", "year"] {
        if let Some(range) = named_range(name, now, &|_| -18_000) {
            let _ = h.report(range, 120);
            let _ = h.folder_growth(range);
        }
    }
    h.record_space(now, &|_| -18_000, &Storage::default().disks);
    h.record_io(now, &|_| -18_000, &IoSample::default());
    h.record_folders(now, &|_| -18_000, vec![("a".into(), 1)], 1, 0, 0);
    h.forget_unused_names();
    h.shed();
    assert!(h.is_consistent());
    let again = History::decode(&h.encode()).expect("own output must decode");
    assert!(again.is_consistent());
});
