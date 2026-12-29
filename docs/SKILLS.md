# Agent skills used on this project

Reviewed before installing (content read, scanned for remote scripts, hidden text and credential access).
`unraid-plugin` and the `rust-bug-classes` wrapper are ours. Third-party copies are not committed; to restore, copy the
folders below into `.agents/skills/` (Codex) and link them from `.claude/skills/` (Claude).

| Skill | Source | Commit | Licence |
|---|---|---|---|
| cargo-fuzz, property-based-testing, rust-review checklists | github.com/trailofbits/skills | c8b8821 | CC BY-SA 4.0 |
| rust-best-practices | github.com/apollographql/skills | 7bb6475 | MIT |
| rust-unsafe, containers-internals | github.com/mohitmishra786/low-level-dev-skills | 92ded2d | see repo |
