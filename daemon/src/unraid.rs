//! Reads Unraid's own state files. Never touches a disk.

use crate::model::{Roots, Storage};

/// Parse disks.ini, shares.ini, var.ini and the mover pid file into one snapshot.
pub fn read_storage(_roots: &Roots) -> Result<Storage, String> {
    Err("not implemented".into())
}
