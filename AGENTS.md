# Working on Usage Lens

An Unraid plugin that shows what uses the storage. It must **never be able to change, delete or run anything** on the
server, and must read the disks as little as possible. If a change weakens either, do not make it.

## How work is done

We follow the [Ralph](https://github.com/snarktank/ralph) method. `prd.json` holds the stories, `progress.txt` what we learned.

1. Read "Codebase Patterns" at the top of `progress.txt`, then the open stories in `prd.json`.
2. Take the open story with the lowest `priority` number. One story at a time. Too big for one sitting: split it first.
3. Write the test for it, then the code. Bug fixes too: first a test that fails.
4. Run `./check.sh`. Everything must be `ok`. Never commit broken code.
5. A story that changes a page is not done until someone has looked at the page, in a light and a dark theme.
6. Commit as `feat: US-012 - Title` (or `fix:`, `test:`, `docs:`).
7. Set `passes` to true only when **every** criterion was seen to hold, CI included, and write in `notes` how. Say what was not checked.
8. Add to the end of `progress.txt`: what changed, what was learned. Never rewrite old entries.
9. Someone other than the author reviews anything that runs as root, the lock, or the Docker process.

We do **not** use Ralph's `ralph.sh`: it starts agents with every permission check switched off.
This repository is public: no personal details, server names or real file names, also not in test data.

## Checks

- `./check.sh`: format, lint (this machine and Linux), unit tests, shell, web, forbidden patterns. CI runs the same file.
- `daemon/tests/sandbox.rs`: the lock on a real kernel. Needs root on Linux, so CI only.
- `tests/integration.sh`: real disks and Docker, end to end. It formats images and mounts under `/mnt`: CI only, never a real server.
- `tests/large-docker.sh`: 79 containers on btrfs must not slow Docker down. CI only.
- `cargo +nightly fuzz run docker|history|text`: after changing a parser.

## Where things are

`docs/ARCHITECTURE.md` explains the design and why. `daemon/src/`: `sandbox.rs` the lock, `broker.rs` the only code that talks
to Docker, `scan.rs` walks folders, `telemetry.rs` measures traffic, `history.rs` and `store.rs` keep totals, `diagnose.rs`
finds problems, `guard.rs` ends us when something hangs, `api.rs` answers the page. `package/` is copied to the server as it is.
Facts about Unraid are in `.agents/skills/unraid-plugin/SKILL.md`. Do not guess about Unraid; check its source.
