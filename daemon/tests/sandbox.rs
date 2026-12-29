//! Proves the lock-down on a real kernel, as root, against files that really exist.
//! Alone in its file because the lock is permanent for the whole test process.
//! Needs root: `sudo -E cargo test --test sandbox -- --ignored`
#![cfg(target_os = "linux")]
#![allow(clippy::disallowed_methods, clippy::disallowed_types, unsafe_code)]

use std::fs::{self, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use usagelensd::sandbox::{lock_down, Role};

#[test]
#[ignore = "needs root"]
fn a_locked_process_cannot_change_anything() {
    let dir = std::env::temp_dir().join(format!("usagelens-lock-{}", std::process::id()));
    fs::create_dir_all(dir.join("empty")).unwrap();
    let victim = dir.join("victim");
    fs::write(&victim, "precious").unwrap();
    // Even wide-open permissions must not help.
    fs::set_permissions(&dir, Permissions::from_mode(0o777)).unwrap();
    fs::set_permissions(&victim, Permissions::from_mode(0o666)).unwrap();
    let secret = dir.join("secret");
    fs::write(&secret, "root only").unwrap();
    fs::set_permissions(&secret, Permissions::from_mode(0o600)).unwrap();
    let mut own_file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("own"))
        .unwrap();

    lock_down(Role::Main {
        inspect_processes: true,
    })
    .unwrap();

    let denied = |what: &str, result: std::io::Result<()>| {
        let error = result.expect_err(what);
        assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{what}: {error}");
    };
    denied("remove_file", fs::remove_file(&victim));
    denied("remove_dir", fs::remove_dir(dir.join("empty")));
    denied("rename", fs::rename(&victim, dir.join("moved")));
    denied("overwrite", fs::write(&victim, "gone"));
    denied("create", fs::File::create(dir.join("new")).map(drop));
    denied(
        "read-write",
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&victim)
            .map(drop),
    );
    denied("hard link", fs::hard_link(&victim, dir.join("link")));
    denied(
        "symlink",
        std::os::unix::fs::symlink(&victim, dir.join("symlink")),
    );
    denied("create_dir", fs::create_dir(dir.join("d")));
    denied(
        "chmod",
        fs::set_permissions(&victim, Permissions::from_mode(0o0)),
    );
    denied("truncate an open file", own_file.set_len(0));
    denied(
        "network",
        std::net::TcpStream::connect("127.0.0.1:80").map(drop),
    );
    let docker = std::os::unix::net::UnixStream::connect("/var/run/docker.sock");
    denied("docker socket", docker.map(drop));
    // SAFETY: raw calls that must be refused before they look at their arguments.
    unsafe {
        let null = std::ptr::null::<libc::c_char>();
        let zero = 0 as libc::c_long;
        for (name, number) in [
            ("execve", libc::SYS_execve),
            ("fork", libc::SYS_fork),
            ("kill", libc::SYS_kill),
            ("mount", libc::SYS_mount),
            ("umount2", libc::SYS_umount2),
            ("setuid", libc::SYS_setuid),
            ("ptrace", libc::SYS_ptrace),
            ("process_vm_writev", libc::SYS_process_vm_writev),
            ("openat2", libc::SYS_openat2),
            ("io_uring_setup", libc::SYS_io_uring_setup),
            ("fallocate", libc::SYS_fallocate),
            ("copy_file_range", libc::SYS_copy_file_range),
            ("ioctl", libc::SYS_ioctl),
            ("unlinkat", libc::SYS_unlinkat),
            ("renameat2", libc::SYS_renameat2),
            ("bpf", libc::SYS_bpf),
            ("reboot", libc::SYS_reboot),
        ] {
            assert_eq!(
                libc::syscall(number, zero, null, zero, zero, zero, zero),
                -1,
                "{name}"
            );
            assert_eq!(*libc::__errno_location(), libc::EPERM, "{name}");
        }
    }

    // What the daemon needs still works: reading anything, threads, files it already had open.
    assert_eq!(fs::read_to_string(&secret).unwrap(), "root only");
    let listed = std::thread::spawn(|| fs::read_dir("/root").map(Iterator::count)).join();
    assert!(listed.unwrap().is_ok());
    own_file.write_all(b"history").unwrap();
    assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
}
