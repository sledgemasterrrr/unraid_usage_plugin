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

Docker: access to the Docker socket is equivalent to admin rights, so the main daemon does not
have it. Before locking down, `usagelensd` forks a small **broker** process. The broker has no
capabilities and cannot open any file; its only input is a fixed 33-byte message (an opcode and a
container id) and its only output is the reply to one of a closed list of `GET` requests. The main
daemon is not in the `docker` group and `connect` is not on its seccomp list. A second broker, the
same code, only asks for the container list, for the guard in section 2. The honest limit:
the kernel cannot inspect HTTP, so the broker's roughly 100 lines are trusted code.

What this guarantee covers: user data, containers, and system configuration. The daemon does write
its own bounded history (two fixed-size files) and log lines. Reading a folder does not update
its access time because Unraid mounts disks `noatime`.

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

Limits from outside: before the service script becomes the daemon, it enters a control group of its own,
`/sys/fs/cgroup/usagelens.<random>`: half a core, 512 MB (including the kernel's caches for our folder walks), 24
threads. If memory runs out there, the kernel ends the whole group and nothing else. The
script never switches on a controller for that, because it would change how the kernel divides the
processor between all other groups. Docker does so with its first container, and a start with the array waits up to 5 s
for that. The group is always a new one with a random name: limits on a group that exists could end programs of others. The script also lowers its priority, makes itself the first victim when the server
runs out of memory, and limits the address space of each process, which works without control groups too.
The page claims the limits only if the daemon finds itself in that group with these values. None of this limits Docker.

Brake (`brake.rs`): folder scans and container measurements pause while nobody could look at the server for 15 s, while Docker takes 3 s to answer (asked
every 15 s), more than 1.5 processes per processor want to run, or less than 512 MB of memory is free. A scan
also pauses while more than 10 MB/s go to or from the spinning disk it reads: our own reading is slower
than that, and while we pause, all of it is others'. A measurement that waits for 5 minutes ends. Pressure
stall information would be better than the load, but Unraid's kernels have it switched off or left out.

Note of heavy work: the one character in `off-switch.txt` is 4 while we scan or measure. If the server or the
daemon ends meanwhile, it is still there at the next start, and we stay off like after a hang. A normal stop
clears it first of all. That makes a boot loop impossible, at the price of a false alarm after a power cut
in the middle of a scan. Heavy work does not begin if the note cannot be written.

Guard (`guard.rs`): Docker is asked for its containers every 15 s over a connection of its own, because
measuring one container may rightly take minutes. If an answer takes 90 s, or our main loop does not come
round for that long, or we do not get to run at all, the daemon notes the reason in `off-switch.txt`, saves
its history and ends; each of these steps has a time limit. The file is opened before the lock-down and
only one character in it ever changes, so there is no half-written note. While it holds a reason, neither
the service script nor the daemon starts, whether after a reboot, an update or an array start. Only
`rc.usagelens apply` removes it, and only if Yes was chosen on a settings page that showed this very
shutdown, so an older open page cannot switch us on by accident. Each Docker counts only after its first answer, because a
starting one accepts requests minutes before it answers them; a new socket means a new Docker. When the
array stops, we stop first (`event/stopping`), so a slow end of Docker is no reason. Not covered: slow
Unraid pages while Docker answers, work that Docker had already begun when we ended, a flash drive that
fails at the same moment (we end, but may start again with the array), and a process that the kernel
itself holds in a hanging disk (it does nothing more, but ends only when the disk answers).

## 3. Data collection and its cost

| What | Source | Interval | Wakes a disk? |
|---|---|---|---|
| Space added/removed | `statfs` per mounted disk/pool | 5 min | no (in-memory superblock) |
| Disk read/write totals | `/proc/diskstats` | 60 s | no |
| Container I/O | cgroup `io.stat`, `/proc/<pid>/io` | 60 s | no |
| Container list, mounts | Docker `GET /containers/json` | 60 s | no |
| Image and log sizes | Docker `/info`, `/system/df?type=image`, `stat` | 6 h | docker storage only |
| Writable layers, volumes | Docker `/containers/<id>/json?size=1`, `/changes`, `/system/df?type=volume` | only on request | docker storage only |
| Folder sizes and big-file index | directory walk of `/mnt/diskN`, pools | daily, scheduled | skips sleeping disks |

Docker measuring rules: Docker sizes a container by walking its files, and with btrfs and ZFS by
comparing every file with its image. Asking for all containers at once made a server with 79 of
them hang for minutes. So containers are only measured on request, one at a time, resting as long
as each step took. A stop is checked before every step, and a Docker that does not answer ends the
job, because it may still be busy. Unasked, nothing but the list is read in the first 10 minutes,
then only image sizes, and only from classic storage drivers, which wrote them down. containerd's
store can look through every container for them in one go, so it is never asked, not even on request. `/system/df` is never called without `type`;
the version in its path makes a Docker that would ignore `type` refuse instead (older than 25, so
Unraid 6.12 shows no image sizes).

Scan rules: idle I/O priority, nice 19, one disk at a time, short pauses, never crosses a
filesystem, metadata only (never opens a file's contents), counts a hardlinked inode once,
uses allocated blocks. Skips any disk Unraid reports as spun down (keeps the last result and
shows its age). Waits while parity check or mover is running. Cancelled immediately on stop.
Searches (“files over 10 GB”) run against the in-memory index: zero disk reads.

## 4. Attributing I/O to containers

Direct I/O (docker.img, `/mnt/<pool>`, `/mnt/diskN`, exclusive shares) is exact, from the
container's cgroup `io.stat`, classified by device.

I/O via `/mnt/user` is done by Unraid's `shfs` process, so the kernel charges it to `shfs`, not
to the container. Most Unraid containers work this way, so leaving it out would hide the main
answer. We measure shfs's real total and divide it only among containers that **were seen holding a
file open under `/mnt/user`** (for writing, when dividing writes), weighted by syscall bytes, never
exceeding the shfs total or a container's own syscall bytes. SMB is a candidate too. It is kept in a
separate field, always labelled **estimated**, and never silently added to measured numbers. The
remainder is shown as "not attributed". It can be switched off, which also drops `CAP_SYS_PTRACE`.

Stacked devices (loop on pool, dm-crypt on md) can report the same bytes twice; layers are never summed.

## 5. History

In memory: 5-minute points for 48 h, hourly for 40 days, daily for 5 years. Persisted as
one compressed, checksummed snapshot written alternately to slot A and slot B (pre-opened
descriptors of preallocated files, so no rename, resize or delete is needed; a torn write leaves
the other slot valid). The header carries magic, schema, generation, length and checksum. Flushed every 6 h and at shutdown. Default location is the flash config folder; selectable.

"Added" and "removed" = sums of positive and negative changes between samples of the
combined total: adding and deleting the same amount within one interval cancels out, and the UI says so.
While the mover runs, samples are held so a move is not counted as add + remove. A disk that
appears, disappears or changes size contributes no change for that interval.

Before each disk, after each pause, and every 50 ms of work, the scanner checks whether the disk is
awake and free for use. A scan that fails is not tried again for an hour. Results are also kept in a file in RAM (`/var/run/usagelens`), so
restarting the service or the array does not read the disks again; a reboot does, once.

Memory is bounded: the scan streams, and folds folders under 50 MB into their parent. One budget
(40 MB of large files, 30 MB of folders) is divided over all disks; if it runs out, the smallest
entries go first and the page says so.

Disks are recognised by a checksum of Unraid's disk id, not by name or size, so a replacement starts
with a clean slate. Folder growth is recorded only when every disk has a complete scan of the same set
of disks. The disks are scanned one after the other, so a folder that moves in between is counted twice or not at
all. Free space cannot reveal that, because other files may take its place. But whatever moves must be
written, so the kernel's count of bytes written since the first of these scans limits the error. Only
changes of at least four times that are shown. A disk without a single write since its scan
counts as up to date, however old the scan is. These counters and the kept scans both end with a reboot.
The limit does not hold if the data was written before the first scan and only renamed between two
scans, or if a snapshot keeps a source whose copy was already under way. The list is therefore
labelled as an estimate. The totals of data added and removed do not depend on scans at all.

## 6. Diagnostics

Findings with severity, evidence, plain-language explanation, and suggested fix:
writable layer large; path near-miss (`/download` written, `/downloads` mapped); host path that is
really RAM (`/mnt/cache` when no such pool); share name differs only by case; mix of `/mnt/user` and
`/mnt/diskN`; logs filling docker.img; docker.img nearly full; unused images, volumes, build cache;
heavy writer to docker.img; appdata living on the array; files stranded off their configured storage.

Each finding is **confirmed** (directly observed) or **suspected** (a pattern). A near-miss path name
is only confirmed if the container really has data there in its writable layer.

## 7. Who built what

Each side reviewed the other's code, in rounds. Codex's first review of Claude's half found 25
problems, three of them in the start-up code that still runs as root; the second found that some
fixes were incomplete; the third found four more. Each now has a test that failed before its fix.
The tests in `tests/integration.sh` replay the dangerous ones.

Claude leads and has final say: contract, sandbox and broker, history, scanner, API, web UI,
packaging, CI. Codex (gpt-6.3-astra): Unraid state parsing, Docker parsing, telemetry and
attribution, diagnostics rules. Each reviews the other's code adversarially. Smaller models do
read-only research and non-critical text.
