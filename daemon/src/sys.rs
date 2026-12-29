//! The few libc calls std does not offer. All of them only read, or lower our own priority.
#![allow(unsafe_code)]

use crate::model::{Roots, Time};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// Ask for a clean stop on SIGTERM and SIGINT.
pub fn catch_stop_signals() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
}

/// The same as a signal from outside.
pub fn stop() {
    STOP.store(true, Ordering::Relaxed);
}

pub fn stopping() -> bool {
    STOP.load(Ordering::Relaxed)
}

/// (size, free) in bytes. Answered from memory by the filesystem.
pub fn fs_space(path: &Path) -> Option<(u64, u64)> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `path` is NUL-terminated and `st` is a valid out-pointer.
    let st = unsafe {
        if libc::statfs(path.as_ptr(), st.as_mut_ptr()) != 0 {
            return None;
        }
        st.assume_init()
    };
    let block = st.f_bsize as u64;
    Some((
        block.checked_mul(st.f_blocks)?,
        block.checked_mul(st.f_bavail)?,
    ))
}

/// (from when, offset) for each change of the UTC offset between two moments.
pub fn offset_changes(from: Time, to: Time, offset_at: &dyn Fn(Time) -> i64) -> Vec<(Time, i64)> {
    const STEP: Time = 7 * 86_400; // no zone changes twice in a week
    let mut out = vec![(from, offset_at(from))];
    let mut t = from;
    while t < to {
        let next = (t + STEP).min(to);
        let (before, after) = (offset_at(t), offset_at(next));
        if before != after {
            let (mut low, mut high) = (t, next);
            while high - low > 1 {
                let middle = low + (high - low) / 2;
                if offset_at(middle) == before {
                    low = middle;
                } else {
                    high = middle;
                }
            }
            out.push((high, after));
        }
        t = next;
    }
    out
}

/// The server's UTC offset in seconds at the given moment (daylight saving included).
pub fn utc_offset(at: Time) -> i64 {
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: both pointers are valid; localtime_r fills `tm` or returns null.
    unsafe {
        if libc::localtime_r(&at, tm.as_mut_ptr()).is_null() {
            return 0;
        }
        tm.assume_init().tm_gmtoff
    }
}

/// Make the calling thread give way to everything else, for both CPU and disk.
#[cfg(target_os = "linux")]
pub fn lowest_priority() {
    const WHO_THREAD: libc::c_int = 1;
    const CLASS_IDLE: libc::c_int = 3 << 13;
    // SAFETY: affects only the calling thread. Failure just means normal priority.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS as _, 0, 19);
        libc::syscall(libc::SYS_ioprio_set, WHO_THREAD, 0, CLASS_IDLE);
    }
}

#[cfg(not(target_os = "linux"))]
pub fn lowest_priority() {}

/// Whether the kernel limits our memory and processor time, as the service script arranged.
pub fn is_limited(roots: &Roots) -> bool {
    let groups = std::fs::read_to_string(roots.proc.join("self/cgroup")).unwrap_or_default();
    let ours =
        |l: &str| Some(l.strip_prefix("0::/")?.to_owned()).filter(|g| g.starts_with("usagelens."));
    let Some(group) = groups.lines().find_map(ours) else {
        return false;
    };
    // What the page says, and what rc.usagelens sets.
    let is = |file: &str, limit: &str| {
        let path = roots.sys.join("fs/cgroup").join(&group).join(file);
        std::fs::read_to_string(path).is_ok_and(|s| s.trim_end() == limit)
    };
    is("memory.max", "536870912") && is("cpu.max", "50000 100000")
}

/// Close every descriptor we were started with except the standard three, and point those at
/// `/dev/null`. Only stderr may stay as it is, if it is a pipe, a socket or a terminal. The lock stops us from opening files for writing, so nothing
/// writable may be handed in through the back door either. Call first, before opening anything.
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
pub fn drop_inherited_files() -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    // SAFETY: no Rust object owns a descriptor yet, so none is closed behind its back.
    if unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let null = std::fs::File::open("/dev/null")?;
    let null_out = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `st` is a valid out-pointer, and zeroed memory is a valid `stat`.
    let (kind, is_terminal) = unsafe {
        libc::fstat(2, st.as_mut_ptr());
        (
            st.assume_init().st_mode & libc::S_IFMT,
            libc::isatty(2) == 1,
        )
    };
    let keep_errors = kind == libc::S_IFIFO || kind == libc::S_IFSOCK || is_terminal;
    let last = if keep_errors { 1 } else { 2 };
    for fd in 0..=last {
        let null = if fd == 0 { &null } else { &null_out };
        // SAFETY: replaces a standard stream with a valid descriptor.
        if unsafe { libc::dup2(null.as_raw_fd(), fd) } != fd {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Split off a child process connected by a socket pair. Call before any thread exists.
/// `others` are our ends of the connections to earlier children, which this one must not have.
pub fn fork_with(
    child: impl FnOnce(std::os::unix::net::UnixStream),
    others: &[&std::os::unix::net::UnixStream],
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::AsRawFd;
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    // SAFETY: single-threaded at this point, so the child may run arbitrary code.
    match unsafe { libc::fork() } {
        -1 => Err(std::io::Error::last_os_error()),
        0 => {
            drop(ours);
            for other in others {
                // SAFETY: their owners live in the parent's part of the program, which never
                // runs here: this process ends below without returning.
                unsafe { libc::close(other.as_raw_fd()) };
            }
            child(theirs);
            std::process::exit(0)
        }
        _ => Ok(ours),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn limits_are_claimed_only_if_they_hold_for_us() {
        let dir = std::env::temp_dir().join(format!("usagelens-limits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let roots = Roots {
            proc: dir.join("proc"),
            sys: dir.join("sys"),
            ..Roots::default()
        };
        let group = roots.sys.join("fs/cgroup/usagelens.0123456789");
        std::fs::create_dir_all(&group).unwrap();
        std::fs::create_dir_all(roots.proc.join("self")).unwrap();
        for (ours, memory, cpu, expected) in [
            (
                "0::/usagelens.0123456789\n",
                "536870912\n",
                "50000 100000\n",
                true,
            ),
            ("0::/\n", "536870912\n", "50000 100000\n", false),
            (
                "0::/usagelens.0123456789\n",
                "max\n",
                "50000 100000\n",
                false,
            ),
            (
                "0::/usagelens.0123456789\n",
                "8589934592\n",
                "50000 100000\n",
                false,
            ),
            (
                "0::/usagelens.0123456789\n",
                "536870912\n",
                "max 100000\n",
                false,
            ),
        ] {
            std::fs::write(roots.proc.join("self/cgroup"), ours).unwrap();
            std::fs::write(group.join("memory.max"), memory).unwrap();
            std::fs::write(group.join("cpu.max"), cpu).unwrap();
            assert_eq!(is_limited(&roots), expected, "{ours} {memory} {cpu}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!is_limited(&roots));
    }

    #[test]
    fn offset_changes_are_found_to_the_second() {
        let summer = |t: Time| {
            if (1_000_003..9_000_001).contains(&t) {
                7200
            } else {
                3600
            }
        };
        assert_eq!(
            offset_changes(0, 20_000_000, &summer),
            [(0, 3600), (1_000_003, 7200), (9_000_001, 3600)]
        );
        assert_eq!(offset_changes(5, 5, &summer), [(5, 3600)]);
    }
}
