# Usage Lens for Unraid

See what is using your storage, which containers cause the traffic, and which ones save files in the wrong place. It only reads. It cannot change or delete your files.

- **Dashboard tile:** data added and removed today, this week, this month, this year, or between any two dates.
- **Overview:** history graphs of space used, data added and removed, and disk traffic.
- **Containers:** which ones read and write the most, split into cache, array, docker.img and user shares, for the same time ranges.
- **Folders:** what is inside each share, largest first.
- **Find big files:** everything above 10 GB, 20 GB or any size you type, filtered by name, folder, disk or age.
- **Docker health:** how full docker.img is, what fills it, and which container writes to a path you did not map. Each problem comes with steps to fix it. Commands are shown for you to copy; Usage Lens never runs them.

## Install

Needs Unraid 6.12 or newer. In **Plugins > Install Plugin**, paste:

```
https://github.com/sledgemasterrrr/unraid_usage_plugin/releases/latest/download/usagelens.plg
```

Then open the **Usage Lens** tab at the top of the page. The tile is on the **Dashboard**. Settings are under **Settings > Usage Lens**. Totals start counting when you install it; history from before that does not exist.

> This is a first release. It is tested automatically on Linux with real disks and Docker, but has not yet been run on a real Unraid server. Please report problems under Issues.

## Why it cannot damage your server

- When it starts, it gives up root and asks the Linux kernel to block every call that could write, rename, delete or run something. The kernel enforces this, not our code, and it cannot be undone while the program runs.
- It then tests the lock on itself. If any test fails, it stops.
- The part that talks to Docker is a separate process that can send five fixed "read" requests and cannot open files.
- The only files it can write are its own two history files, opened before the lock.
- The plugin's install and service scripts do run as root, like every Unraid plugin. They touch only Usage Lens files: the package, its settings folder and `/var/run/usagelens`.

Details are in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## How it spares your disks

| What | How often | Disk reads |
|---|---|---|
| Free space and traffic counters | every 5 minutes | none, the kernel already has them |
| Folder sizes | once a day, at a time you choose | file names and sizes, never contents |
| Saving history | every 6 hours | none; one small write to the flash drive |

Scans run at the lowest disk priority, pause for parity checks and the mover, and skip sleeping disks unless you ask otherwise. Searches use the last scan, so they do not touch your disks.

## What the numbers mean

- **Added and removed** come from comparing free space every 5 minutes. A file added and deleted within the same 5 minutes does not show.
- **≈ is an estimate.** Unraid handles `/mnt/user` itself, so the kernel cannot say which container caused that traffic. Usage Lens divides the measured total between containers that had files open there. You can turn this off.
- **Folder sizes** are as old as the last scan of each disk.

## Remove

Remove it on the Plugins page. Your settings and history stay in `/boot/config/plugins/usagelens`; delete that folder yourself if you do not want them.

## Build

`./build.sh 2026.12.28` makes the package and `.plg` in `dist/`. It needs Rust with the `x86_64-unknown-linux-musl` target.
