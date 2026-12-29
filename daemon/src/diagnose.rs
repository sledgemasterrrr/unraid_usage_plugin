//! Rule engine: facts in, findings out. Pure: performs no I/O.

use crate::model::{Facts, Finding};

pub fn diagnose(_facts: &Facts) -> Vec<Finding> {
    Vec::new()
}

/// Quote a string for POSIX sh. `None` if it contains control characters.
pub fn shell_quote(_s: &str) -> Option<String> {
    None
}
