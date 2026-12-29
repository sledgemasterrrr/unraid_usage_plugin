# PRD: Usage Lens

## Introduction

Unraid shows how full a disk is, but not what filled it, when, or which container did it. Usage Lens answers those questions
and suggests fixes. It only looks. Stories and their state are in `../prd.json`.

## Goals

- See within a minute what uses the most space and which container is responsible.
- Zero ability to change or delete anything, enforced by the kernel.
- Zero disk reads for viewing, searching and measuring. One metadata-only scan a day.

## Functional requirements

- FR-1: A dashboard tile shows data added and removed today, this week, this month, this year and in a custom range.
- FR-2: Graphs show the history of used space, changes and disk traffic.
- FR-3: Folders can be opened level by level, largest first.
- FR-4: Files can be searched by a size limit the user types, for example 10 GB, and by name, folder, disk and age.
- FR-5: Containers are ranked by reads and writes, split by cache, array, docker.img and user shares, for the ranges in FR-1.
- FR-6: Problems with docker.img and container paths are explained, with commands or path changes to copy.
- FR-7: Scans wait for a parity check and the mover, and skip sleeping disks unless the user asks otherwise.
- FR-8: Estimated numbers are marked as estimates.

## Non-goals

- Deleting, moving or cleaning up, also not behind a confirmation.
- Running suggested commands.
- Reading the contents of files.
- Alerts, user accounts, or a network port of its own.

## Technical limits

- Unraid 6.12 or newer, x86-64, one static Rust binary, no database.
- Everything a page can trigger runs behind Unraid's login. File names are untrusted.

## Success metrics

- End-to-end test: disks are identical before and after, and 0 sectors are read while searching.
- Installed package under 1 MB. Memory for scan results is bounded (see ARCHITECTURE.md).
- The array stops normally at any moment.

## Open questions

- Does Unraid's own kernel configuration support everything the lock needs? Only a real server can tell (US-011).
