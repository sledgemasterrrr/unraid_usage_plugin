<p align="center">
  <img src="docs/images/header.svg" alt="Usage Lens for Unraid" width="820">
</p>

<p align="center">
  <a href="https://github.com/sledgemasterrrr/unraid_usage_plugin/actions/workflows/ci.yml"><img src="https://github.com/sledgemasterrrr/unraid_usage_plugin/actions/workflows/ci.yml/badge.svg?branch=main" alt="Tests"></a>
  <a href="https://github.com/sledgemasterrrr/unraid_usage_plugin/releases/latest"><img src="https://img.shields.io/github/v/release/sledgemasterrrr/unraid_usage_plugin?label=release" alt="Latest release"></a>
  <img src="https://img.shields.io/github/languages/top/sledgemasterrrr/unraid_usage_plugin?logo=rust&color=f47230" alt="Main language: Rust">
  <img src="https://img.shields.io/badge/Unraid-6.12%2B-f15a2c" alt="Unraid 6.12 or newer">
  <img src="https://img.shields.io/badge/access-read--only-0aac23" alt="Read-only">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-338ced" alt="License: MIT"></a>
</p>

Usage Lens is an Unraid plugin that shows what is using your storage, which containers read and write the most, and which ones save files in the wrong place. It suggests fixes, but it cannot change or delete your files.

> **Early version.** It is tested automatically on Linux with real disks and Docker. Its first run on a real Unraid server showed that measuring many containers at once could make the server hang for a while; since 2026.12.29 containers are only measured when you ask. Please report problems under [Issues](https://github.com/sledgemasterrrr/unraid_usage_plugin/issues).

![Overview page with graphs of space used, data added and removed, and disk traffic](docs/images/overview.png)

<sub>All pictures show sample data.</sub>

## What it shows you

- **Dashboard tile:** gigabytes added and removed today, this week, this month, this year, or between any two dates.
- **Overview:** history graphs of space used, data added and removed, and disk traffic, plus the folders that changed most.
- **Containers:** which ones read and write the most, split into cache, array, docker.img and user shares, over the same time ranges.
- **Folders:** what is inside each share, largest first.
- **Find big files:** everything above 10 GB, 20 GB or another size you type (from 100 MB, which you can change; higher if a server has too many to remember), filtered by name, folder, disk or age.
- **Docker health:** how full docker.img is, what fills it, and which container writes to a path you did not map, with steps to fix it.

<details>
<summary><b>More pictures</b></summary>

**Dashboard tile**

![Dashboard tile with data added and removed](docs/images/tile.png)

**Containers**

![Containers ranked by data written](docs/images/containers.png)

**Docker health**

![A container that writes to the wrong path, with steps to fix it](docs/images/docker.png)

</details>

## What it does and does not do

| ✅ It does | ❌ It does not |
|---|---|
| Read file names, sizes and dates | Read what is inside your files |
| Suggest commands and path changes for you to copy | Run any of those commands |
| Point out what you could clean up | Delete, move, rename or change your files |
| Ask Docker for sizes and settings | Start, stop, update or remove containers |
| Leave sleeping disks asleep, unless you ask otherwise | Scan your disks all day |
| Switch itself off if the server or Docker stops responding for 90 seconds | Start again by itself after that |
| Keep its history on your own server | Send anything to the internet |

## Install

You need Unraid 6.12 or newer.

1. In Unraid, open **Plugins > Install Plugin**.
2. Paste this address and press **Install**:

   ```
   https://github.com/sledgemasterrrr/unraid_usage_plugin/releases/latest/download/usagelens.plg
   ```

3. Open the **Usage** tab at the top of the page. The tile is on the **Dashboard**, and settings are under **Settings > Usage Lens**.

Totals start counting when you install it. There is no history from before that.

**To remove it,** use the Plugins page. Your settings and history stay in `/boot/config/plugins/usagelens`; delete that folder yourself if you do not want them.

## Why it cannot damage your server

- **The Linux kernel enforces it.** When it starts, the program gives up root and asks the kernel to block every call that could change or delete files or start programs. This cannot be undone while it runs.
- **It tests its own lock.** If the test fails, it does not start.
- **Docker is kept apart.** A separate process talks to Docker. It cannot open files, and its small, reviewed code knows only six fixed read requests. The kernel cannot check that last part, because it does not understand Docker requests.
- **It writes only its own files:** two small history files, a note that says whether it may start, and the last scan results, which it keeps in RAM.
- **It cannot take over the server.** The kernel limits it to half a processor core and 512 MB of memory, whatever goes wrong inside it. That needs a setting Docker switches on with its first container; the page says whether the limit is in force. If the server runs out of memory, Usage Lens is first in line to be ended.
- **It gives way.** Scans and container measurements pause while Docker answers slowly, the processor or memory is short, or something else is using the same hard disk.
- **It gives up before it gets in the way.** If Docker, the server or Usage Lens itself does not respond for 90 seconds, it ends, says why on its page, and stays off, also after a reboot or an update. Choose **Yes** under **Settings > Usage Lens** to start it again. It cannot tell who caused the problem, only that there is one. A request Docker is already working on may still take a while to finish.

- **It does not come back after a crash.** If the server goes down while Usage Lens is scanning or measuring, it stays off until you choose **Yes** again. A power cut at such a moment looks the same.

Two limits to know. Like every Unraid plugin, its install and service scripts run as root; they touch only Usage Lens files, and give Usage Lens the limits above. And those limits hold for Usage Lens, not for Docker: when you press **Measure containers**, the work is done by Docker itself. Usage Lens can only ask for one container at a time and stop asking.

## How it spares your disks

| What | How often, unless you change it | Disk reads |
|---|---|---|
| Free space | every 5 minutes | none, the kernel already knows it |
| Container and disk traffic | every minute | none, the kernel already counts it |
| Folder sizes | once a day, at a time you choose | file names and sizes, never contents |
| Image and log sizes | every 6 hours | almost none, Docker already knows them |
| What containers and volumes hold inside Docker | only when you ask | the disk that holds Docker, one container at a time, with rests |
| Saving history | every 6 hours, and when it stops | none; one small write to the flash drive |

Scans run at the lowest disk priority, wait for parity checks, the mover and anything else that keeps a hard disk busy, and skip sleeping disks. Searches use the last scan, so they do not touch your disks.

## What the numbers mean

- **Added and removed** come from comparing free space every 5 minutes. A file added and deleted within the same 5 minutes does not show.
- **≈ is an estimate.** Unraid handles `/mnt/user` itself, so the kernel cannot say which container caused that traffic. Usage Lens divides the measured total between containers that had files open there. You can turn this off.
- **Folder sizes** are as old as the last scan of each disk.
- **Folders that changed most** needs complete scans of all disks from two days. It is an estimate: changes that could come from files moving between disks during the scans are left out where they can be recognised, but swapping a large folder between disks at that moment can still show up as growth until the next day.

## What it is made with

- **[Rust](https://www.rust-lang.org)** for the program: one small file, with no database and nothing else to install.
- **seccomp**, the Linux kernel feature behind the read-only lock.
- **PHP** for a tiny bridge to the Unraid page, and **plain JavaScript** for the pages and graphs.

Every version is tested automatically: unit tests, the lock on a real Linux kernel, and a full run with real disks and Docker. That run checks that no name, size, owner or date on the disks changed, and that searching reads nothing from them. The badge at the top shows the latest result.

## Build it yourself

```
./check.sh              # every check that runs without root
./build.sh 2026.12.28   # makes the package and .plg in dist/
```

You need Rust with the `x86_64-unknown-linux-musl` target. The design is explained in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), and how work is done in [AGENTS.md](AGENTS.md).

## License

[MIT](LICENSE): use, change and share it freely, as long as you keep the copyright notice.
