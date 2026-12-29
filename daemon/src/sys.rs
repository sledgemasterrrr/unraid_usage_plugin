//! The few libc calls std does not offer. All of them only read, or lower our own priority.
#![allow(unsafe_code)]

use crate::model::Time;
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

/// Close every descriptor we were started with except stdin, stdout and stderr, and point the
/// first two at `/dev/null`. The lock stops us from opening files for writing, so nothing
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
    for fd in [0, 1] {
        // SAFETY: replaces a standard stream with a valid descriptor.
        if unsafe { libc::dup2(null.as_raw_fd(), fd) } != fd {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Split off a child process connected by a socket pair. Call before any thread exists.
pub fn fork_with(
    child: impl FnOnce(std::os::unix::net::UnixStream),
) -> std::io::Result<std::os::unix::net::UnixStream> {
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    // SAFETY: single-threaded at this point, so the child may run arbitrary code.
    match unsafe { libc::fork() } {
        -1 => Err(std::io::Error::last_os_error()),
        0 => {
            drop(ours);
            child(theirs);
            std::process::exit(0)
        }
        _ => Ok(ours),
    }
}
