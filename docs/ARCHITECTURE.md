# Usage Lens: architecture

An Unraid plugin that shows what is using your storage and which containers are
doing the reading and writing. It **observes only**.

## 1. Safety model (the most important section)

Requirement: *the program must have no ability to delete or change anything on the machine.*
We do not rely on "the code doesn't call delete". The kernel enforces it.

Startup order of the daemon `usagelensd`:

1. Single-threaded. Read config. Open its own two history slot files and its unix socket.
2. Switch to an unprivileged uid, keep only `CAP_DAC_READ_SEARCH` (read any directory)
   and `CAP_SYS_PTRACE` (read `/proc/<pid>/io` and `fd`), clear every other capability,
   set `no_new_privs`.
3. Install a seccomp allowlist on the whole process. After this point:
   - no unlink, rmdir, rename, link, truncate, chmod, chown, utime, xattr, mkdir, mknod, mount, kill,
     ptrace, process_vm_writev, or exec: these are not on the list and fail with EPERM
   - `open`/`openat` is allowed only when the flags argument is read-only
     (no WRONLY, RDWR, CREAT, TRUNC, APPEND, TMPFILE); `openat2` is refused
   - `write` works only on descriptors that are already open: the two history slots, the
     log on stderr, and sockets
4. If any of these steps fails, the daemon **exits** and does not run unprotected.

Docker: the Docker socket is powerful, so the client can only send requests built from a
closed enum of `GET` endpoints. Container ids are a validated 64-hex type. There is no
generic request function and no way to express POST or DELETE.

Suggested fixes are text. They are shown with a copy button and a risk label, and never run.
Every path or name placed in a command is shell-quoted; control characters are refused.

Web UI: file names are attacker-controlled data (anything can be downloaded), and an XSS in the
Unraid webGui is root. The UI builds DOM with `textContent` only. `innerHTML` is banned by CI.

## 2. Processes

```
browser -> Unraid nginx (login) -> PHP proxy (tiny, fixed route list) -> unix socket -> usagelensd
```

No TCP port. No HTTP server in the daemon: one request line in, one JSON document out.
No async runtime, no database, no C dependencies. Static musl binary.

Lifetime = array lifetime. Started by the `started` event, stopped by `stopping_svcs`
before disks unmount, so an open directory can never block an array stop. SIGKILL is safe.

## 3. Data collection and its cost

| What | Source | Interval | Wakes a disk? |
|---|---|---|---|
| Space added/removed | `statfs` per mounted disk/pool | 5 min | no (in-memory superblock) |
| Disk read/write totals | `/proc/diskstats` | 60 s | no |
| Container I/O | cgroup `io.stat`, `/proc/<pid>/io` | 60 s | no |
| Container list, mounts | Docker `GET /containers/json` | 60 s | no |
| Writable-layer sizes, images, volumes | Docker `size=1`, `/system/df` | 6 h or on demand | docker storage only |
| Folder sizes and big-file index | directory walk of `/mnt/diskN`, pools | daily, scheduled | skips sleeping disks |

Scan rules: idle I/O priority, nice 19, one disk at a time, short pauses, never crosses a
filesystem, metadata only (never opens a file's contents), counts a hardlinked inode once,
uses allocated blocks. Skips any disk Unraid reports as spun down (keeps the last result and
shows its age). Waits while parity check or mover is running. Cancelled immediately on stop.
Searches (“files over 10 GB”) run against the in-memory index: zero disk reads.

## 4. Attributing I/O to containers

Direct I/O (docker.img, `/mnt/<pool>`, `/mnt/diskN`, exclusive shares) is exact, from the
container's cgroup `io.stat`, classified by device.

I/O via `/mnt/user` is done by Unraid's `shfs` process, so the kernel charges it to `shfs`, not
to the container. We measure shfs's real total and apportion it over the containers (and SMB)
by their unexplained syscall bytes (`rchar`/`wchar` minus direct I/O), capped at the shfs total.
These numbers are always labelled **estimated**. The remainder is shown as "other / not attributed".

## 5. History

In memory: 5-minute points for 48 h, hourly for 90 days, daily for 5 years. Persisted as
one compressed, checksummed snapshot written alternately to slot A and slot B (pre-opened
descriptors, no rename or delete needed; a torn write leaves the other slot valid).
Flushed every 6 h and at shutdown. Default location is the flash config folder; selectable.

"Added" and "removed" = sums of positive and negative changes between samples of the
combined total. While the mover runs, samples are held so a move is not counted as add + remove.

## 6. Diagnostics

Findings with severity, evidence, plain-language explanation, and suggested fix:
writable layer large; path near-miss (`/download` written, `/downloads` mapped); host path that is
really RAM (`/mnt/cache` when no such pool); share name differs only by case; mix of `/mnt/user` and
`/mnt/diskN`; logs filling docker.img; docker.img nearly full; unused images, volumes, build cache;
heavy writer to docker.img; appdata living on the array; files stranded off their configured storage.
