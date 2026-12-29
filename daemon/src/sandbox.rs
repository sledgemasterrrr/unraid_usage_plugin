//! Makes the process physically unable to change the system.
//!
//! Call [`lock_down`] once, while still single-threaded, after opening the few
//! descriptors the daemon writes to. Afterwards the kernel refuses every call that
//! could create, modify, rename or delete a file, start a program or signal another
//! process. There is no way to undo it, and a self-test proves it took effect.
//!
//! There are two processes. The **main** daemon reads files but cannot connect to anything,
//! so it cannot reach Docker. The **broker** can talk to Docker but cannot open any file.
#![allow(unsafe_code)]

/// Unprivileged identity. Deliberately not `nobody` (99), who owns user files on Unraid.
pub const LOCKED_ID: u32 = 61_861;

#[derive(Clone, Copy, Debug)]
pub enum Role {
    /// May open files read-only. `inspect_processes` keeps `CAP_SYS_PTRACE`, which the kernel
    /// requires for *reading* `/proc/<pid>/io`; the ptrace call itself stays blocked.
    Main { inspect_processes: bool },
    /// May connect to local sockets as a member of `docker_gid`. May not open files.
    Broker { docker_gid: Option<u32> },
}

#[cfg(target_os = "linux")]
pub use linux::lock_down;

/// Development builds on other systems cannot be protected, so they refuse to run.
#[cfg(not(target_os = "linux"))]
pub fn lock_down(_role: Role) -> Result<(), String> {
    Err("the sandbox needs Linux".into())
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Role, LOCKED_ID};
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule,
    };
    use std::collections::BTreeMap;
    use std::io;

    const CAP_DAC_READ_SEARCH: u32 = 2;
    const CAP_SYS_PTRACE: u32 = 19;
    /// Any of these bits in an `open` means "could modify or create".
    /// 0o20000000 is the kernel's `__O_TMPFILE`.
    pub(super) const WRITE_FLAGS: u64 =
        (libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND | 0o20_000_000) as u64;

    /// Drop privileges, install the filter, then prove it. Any error means "do not run".
    pub fn lock_down(role: Role) -> Result<(), String> {
        let (caps, group) = match role {
            Role::Main {
                inspect_processes: true,
            } => ((1 << CAP_DAC_READ_SEARCH) | (1 << CAP_SYS_PTRACE), None),
            Role::Main {
                inspect_processes: false,
            } => (1 << CAP_DAC_READ_SEARCH, None),
            Role::Broker { docker_gid } => (0, docker_gid),
        };
        drop_privileges(caps, group).map_err(|e| format!("dropping privileges: {e}"))?;
        install_filter(role)?;
        verify(role)
    }

    fn check(ret: libc::c_int) -> io::Result<()> {
        if ret == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn drop_privileges(keep: u32, group: Option<u32>) -> io::Result<()> {
        #[repr(C)]
        struct Header {
            version: u32,
            pid: i32,
        }
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Data {
            effective: u32,
            permitted: u32,
            inheritable: u32,
        }

        // SAFETY: plain syscalls with valid, live arguments; the process is single-threaded.
        unsafe {
            // Shrink the bounding set first, while we still hold CAP_SETPCAP.
            for cap in 0..64 {
                if cap < 32 && keep & (1 << cap) != 0 {
                    continue;
                }
                if libc::prctl(libc::PR_CAPBSET_READ, cap as libc::c_ulong, 0, 0, 0) == 1 {
                    check(libc::prctl(
                        libc::PR_CAPBSET_DROP,
                        cap as libc::c_ulong,
                        0,
                        0,
                        0,
                    ))?;
                }
            }
            check(libc::prctl(
                libc::PR_SET_KEEPCAPS,
                1 as libc::c_ulong,
                0,
                0,
                0,
            ))?;
            let groups: Vec<libc::gid_t> = group.into_iter().collect();
            check(libc::setgroups(groups.len() as _, groups.as_ptr()))?;
            check(libc::setresgid(LOCKED_ID, LOCKED_ID, LOCKED_ID))?;
            check(libc::setresuid(LOCKED_ID, LOCKED_ID, LOCKED_ID))?;

            let header = Header {
                version: 0x2008_0522,
                pid: 0,
            };
            let data = [
                Data {
                    effective: keep,
                    permitted: keep,
                    inheritable: 0,
                },
                Data {
                    effective: 0,
                    permitted: 0,
                    inheritable: 0,
                },
            ];
            check(libc::syscall(libc::SYS_capset, &header, data.as_ptr()) as libc::c_int)?;
            check(libc::prctl(
                libc::PR_SET_KEEPCAPS,
                0 as libc::c_ulong,
                0,
                0,
                0,
            ))?;
            check(libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                0,
                0,
                0,
            ))?;
            if keep == 0 {
                // The broker must not outlive the daemon. Set after the uid change, which clears it.
                check(libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    libc::SIGKILL as libc::c_ulong,
                    0,
                    0,
                    0,
                ))?;
            }
        }
        Ok(())
    }

    fn arg_masked(index: u8, mask: u64, value: u64) -> Result<SeccompRule, String> {
        let cond = SeccompCondition::new(
            index,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::MaskedEq(mask),
            value,
        )
        .map_err(|e| e.to_string())?;
        SeccompRule::new(vec![cond]).map_err(|e| e.to_string())
    }

    fn arg_eq(index: u8, value: u64) -> Result<SeccompRule, String> {
        arg_masked(index, u64::from(u32::MAX), value)
    }

    fn install_filter(role: Role) -> Result<(), String> {
        // Harmless with any arguments: they read, wait, manage our own memory, or act on
        // descriptors we already hold.
        const ALWAYS: &[libc::c_long] = &[
            libc::SYS_read,
            libc::SYS_readv,
            libc::SYS_pread64,
            libc::SYS_write,
            libc::SYS_writev,
            libc::SYS_pwrite64,
            libc::SYS_lseek,
            libc::SYS_close,
            libc::SYS_fsync,
            libc::SYS_fdatasync,
            libc::SYS_stat,
            libc::SYS_lstat,
            libc::SYS_fstat,
            libc::SYS_newfstatat,
            libc::SYS_statx,
            libc::SYS_statfs,
            libc::SYS_fstatfs,
            libc::SYS_getdents64,
            libc::SYS_readlink,
            libc::SYS_readlinkat,
            libc::SYS_mmap,
            libc::SYS_munmap,
            libc::SYS_mremap,
            libc::SYS_mprotect,
            libc::SYS_madvise,
            libc::SYS_brk,
            libc::SYS_futex,
            libc::SYS_set_tid_address,
            libc::SYS_set_robust_list,
            libc::SYS_rseq,
            libc::SYS_sched_yield,
            libc::SYS_sched_getaffinity,
            libc::SYS_nanosleep,
            libc::SYS_clock_nanosleep,
            libc::SYS_clock_gettime,
            libc::SYS_gettimeofday,
            libc::SYS_getpid,
            libc::SYS_gettid,
            libc::SYS_getuid,
            libc::SYS_geteuid,
            libc::SYS_getgid,
            libc::SYS_getegid,
            libc::SYS_getrandom,
            libc::SYS_exit,
            libc::SYS_exit_group,
            libc::SYS_rt_sigaction,
            libc::SYS_rt_sigprocmask,
            libc::SYS_rt_sigreturn,
            libc::SYS_sigaltstack,
            libc::SYS_restart_syscall,
            libc::SYS_recvfrom,
            libc::SYS_sendto,
            libc::SYS_shutdown,
            libc::SYS_getsockopt,
            libc::SYS_setsockopt,
            libc::SYS_poll,
            libc::SYS_ppoll,
        ];
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> =
            ALWAYS.iter().map(|&nr| (nr, vec![])).collect();

        match role {
            Role::Main { .. } => {
                // Files may only be opened for reading.
                rules.insert(libc::SYS_open, vec![arg_masked(1, WRITE_FLAGS, 0)?]);
                rules.insert(libc::SYS_openat, vec![arg_masked(2, WRITE_FLAGS, 0)?]);
                rules.insert(libc::SYS_accept4, vec![]);
            }
            Role::Broker { .. } => {
                rules.insert(libc::SYS_socket, vec![arg_eq(0, libc::AF_UNIX as u64)?]);
                rules.insert(libc::SYS_connect, vec![]);
            }
        }
        // New threads yes, new processes no.
        let thread = libc::CLONE_THREAD as u64;
        rules.insert(libc::SYS_clone, vec![arg_masked(0, thread, thread)?]);
        // Lower our own priority (who = 0, the calling thread).
        rules.insert(libc::SYS_ioprio_set, vec![arg_eq(1, 0)?]);
        rules.insert(libc::SYS_setpriority, vec![arg_eq(1, 0)?]);
        let mut fcntl = Vec::new();
        for cmd in [
            libc::F_GETFD,
            libc::F_SETFD,
            libc::F_GETFL,
            libc::F_DUPFD_CLOEXEC,
        ] {
            fcntl.push(arg_eq(1, cmd as u64)?);
        }
        rules.insert(libc::SYS_fcntl, fcntl);

        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Errno(libc::EPERM as u32), // everything not listed
            SeccompAction::Allow,
            std::env::consts::ARCH
                .try_into()
                .map_err(|e| format!("{e:?}"))?,
        )
        .map_err(|e| e.to_string())?;
        let program: BpfProgram = filter.try_into().map_err(|e| format!("{e:?}"))?;
        seccompiler::apply_filter_all_threads(&program).map_err(|e| format!("seccomp: {e}"))
    }

    /// Attempt forbidden calls. Every one must fail with EPERM *from the filter*: the targets
    /// do not exist, so without the filter the error would be ENOENT and nothing would happen.
    fn verify(role: Role) -> Result<(), String> {
        let missing = c"/nonexistent-usagelens/probe".as_ptr();
        let null = std::ptr::null::<libc::c_char>();
        // SAFETY: valid NUL-terminated paths; all calls are expected to be rejected.
        let probes: [(&str, libc::c_long); 9] = unsafe {
            let probe = |ret: libc::c_long| {
                if ret == -1 {
                    i64::from(*libc::__errno_location())
                } else {
                    0
                }
            };
            [
                ("unlink", probe(libc::syscall(libc::SYS_unlink, missing))),
                (
                    "unlinkat",
                    probe(libc::syscall(
                        libc::SYS_unlinkat,
                        libc::AT_FDCWD,
                        missing,
                        0,
                    )),
                ),
                ("rmdir", probe(libc::syscall(libc::SYS_rmdir, missing))),
                (
                    "rename",
                    probe(libc::syscall(libc::SYS_rename, missing, missing)),
                ),
                (
                    "truncate",
                    probe(libc::syscall(libc::SYS_truncate, missing, 0)),
                ),
                ("chmod", probe(libc::syscall(libc::SYS_chmod, missing, 0))),
                (
                    "open for writing",
                    probe(libc::syscall(libc::SYS_open, missing, libc::O_WRONLY)),
                ),
                (
                    "openat with truncate",
                    probe(libc::syscall(
                        libc::SYS_openat,
                        libc::AT_FDCWD,
                        missing,
                        libc::O_RDONLY | libc::O_TRUNC,
                    )),
                ),
                (
                    "execve",
                    probe(libc::syscall(libc::SYS_execve, missing, null, null)),
                ),
            ]
        };
        // SAFETY: as above; opening a missing path or making a socket has no lasting effect.
        let (name, errno) = unsafe {
            match role {
                Role::Main { .. } => ("socket", libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0)),
                Role::Broker { .. } => ("open", libc::open(missing, libc::O_RDONLY)),
            }
        };
        let errno = if errno == -1 {
            i64::from(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
        } else {
            0
        };
        for (name, errno) in probes.into_iter().chain([(name, errno)]) {
            if errno != i64::from(libc::EPERM) {
                return Err(format!("self-test: {name} was not blocked (errno {errno})"));
            }
        }
        Ok(())
    }
}
