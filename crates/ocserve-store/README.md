# ocserve-store

SQLite + chunked blob storage for `ocserve`: the single shared pragma
profile for every connection role, the STRICT schema with step-loop
migrations, the single-writer worker with typed `WriteOp`s, zstd blob
spill with fsync+rename crash protocol, and the trigram FTS5 search
projection.

All storage rules live in `STORAGE.md` in the repository root (pragma
profiles per role, cache budgets, backup/`VACUUM INTO` drills). Read paths
use thread-parked readers; write paths funnel through one writer thread.

## Platform safety exception

`platform::macos_rss` is the crate's only production unsafe module. Darwin
exposes current-process resident size through Mach `task_info`, whose libc
binding requires raw pointers. The wrapper asks only for this process's task,
passes storage for the exact `mach_task_basic_info` result, checks the kernel
status and returned count, then reads the initialized resident-size field.
Other process IDs return `None`; no task-port privilege is assumed.
