---
name: rust-bug-classes
description: Checklists of Rust bug classes (unsafe boundary, memory safety, panic DoS, recursion DoS, OS input safety, locking, resource handling, logic) for reviewing this repo. Use when reviewing or bug-hunting Rust code here.
---

# Rust bug classes

Single-reviewer use of Trail of Bits' `rust-review` checklists (CC BY-SA 4.0). Do **not** run their
multi-agent orchestration. Read only the files in `references/` that match the code under review:

- `sandbox.rs`, `sys.rs`: unsafe-boundary, memory-safety, layout-safety, ffi-cross-language
- parsers (`unraid.rs`, `docker.rs`, `telemetry.rs`, `store.rs`, `history.rs`): panic-dos, logic-correctness, input-os-safety
- `scan.rs`: recursion-dos, resource-handling, input-os-safety
- threads and shared state: concurrency-locking, concurrency-data-race

For each suspected bug, write the exact input or interleaving that triggers it, then try to refute it.
Report only what survives, preferably with a failing test.
