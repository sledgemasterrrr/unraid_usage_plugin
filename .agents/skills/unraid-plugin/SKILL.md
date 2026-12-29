---
name: unraid-plugin
description: Verified facts for building Unraid plugins (6.12 to 7.x) - .plg packaging, array events, state files, disk sleep, dashboard tiles, CSRF, Docker storage. Use when writing or reviewing packaging/, web pages, unraid.rs or anything that touches an Unraid box.
---

# Unraid plugin facts

Checked against github.com/unraid/webgui, December 2026. When unsure, read that source; do not guess.

## Never break the box
- `emhttp` **hangs until every event script returns**. Background slow work, bound every wait.
- Start order: driver_loaded, starting, array_started, disks_mounted, svcs_restarted, docker_started,
  libvirt_started, started. Stop order: stopping, stopping_libvirt, stopping_docker, stopping_svcs,
  unmounting_disks, stopping_array, stopped.
- Anything holding a file or directory open on /mnt/diskN or a pool blocks the array from stopping.
  Release it at `stopping_svcs` at the latest.
- The OS runs from RAM. `/usr`, `/etc`, `/var` vanish at reboot; only `/boot` (FAT32 flash) and disks persist.
  Write to flash rarely. A write to `/mnt/<name>` where nothing is mounted goes to RAM.
- Package directory entries must be root:root 0755, or `/usr`, `/usr/local` get their permissions changed.

## State files, `/var/local/emhttp/*.ini` (PHP ini, quoted, values may be empty)
- disks.ini: `name device type(Parity|Data|Cache|Flash) status color spundown fsStatus fsType fsSize fsFree fsMountpoint rotational`; sizes in KiB.
  Asleep = `spundown` is 1/true/yes/on or `status` contains sby/standby.
- var.ini: `fsState` ("Started"), `mdResync` (>0 while parity runs, 0 when paused), `mdResyncPos`, `csrf_token`.
- shares.ini: `useCache` no=array, only=pool, yes=pool then array, prefer=array then pool; `cachePool`, `cachePool2`, `exclusive`.
- Mover: `/var/run/mover.pid`, verify the pid is alive.

## Storage
- `/mnt/user` is FUSE (`shfs`); I/O through it is charged to shfs, not to the container. Exclusive shares are symlinks that bypass it.
- Scan `/mnt/diskN` and pools directly, never `/mnt/user` as well (double counting).
- btrfs subvolumes and ZFS datasets have a different st_dev without being foreign disks.
- Docker data is at `/var/lib/docker`: a loop-mounted image or a folder; driver overlay2, btrfs or zfs.
- Container cgroup (v2): `/sys/fs/cgroup/docker/<64-hex id>/`.

## Web UI
- nginx authenticates `/plugins/*`; `auto_prepend` rejects any POST without a valid `csrf_token` field or `X-CSRF-Token` header.
  GET is not CSRF-checked, so a GET must never change anything.
- PHP runs as root and so does everything the UI triggers: XSS in the webGui is root. Use `textContent`.
- Settings: `/boot/config/plugins/<name>/<name>.cfg`, defaults in the plugin's `default.cfg`, read with `parse_plugin_cfg`,
  saved by posting to `/update.php` with `#file` and optional `#command`.
- Dashboard tile: `.page` with `Menu="Dashboard:0"` that sets `$mytiles['<name>']['column1']` to a `<tbody title="...">`.
  7.2+ uses `.tile-header > .tile-header-left > .section > h3.tile-header-main` and `.tile-header-right`.
- Themes white, black, azure, gray; 7.x exposes `--text-color`, `--background-color`, `--border-color`,
  `--brand-orange`... 6.12 does not: always give fallbacks.

## .plg
- Attributes `name author version pluginURL launch icon min support`; `<FILE Name Run>` with `<URL>` and `<SHA256>`;
  `Run="upgradepkg --install-new"`; `<FILE Run="/bin/bash" Method="remove"><INLINE>`.
- The .plg and package are replayed from flash at every boot, possibly without network.
