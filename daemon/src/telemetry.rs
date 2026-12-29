//! Turns kernel counters into per-container and per-disk I/O deltas.

use crate::model::{Container, IoSample, Roots, Storage, Time};

pub struct Telemetry {
    #[allow(dead_code)]
    roots: Roots,
}

impl Telemetry {
    /// `estimate_shares`: also read `/proc/<pid>/{io,fd,fdinfo}` to attribute shfs traffic.
    pub fn new(roots: Roots, _estimate_shares: bool) -> Self {
        Self { roots }
    }

    /// Returns `None` on the first call and after a gap or clock step that makes deltas meaningless.
    pub fn sample(
        &mut self,
        _now: Time,
        _containers: &[Container],
        _storage: &Storage,
    ) -> Option<IoSample> {
        None
    }
}
