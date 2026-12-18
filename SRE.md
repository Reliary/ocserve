# ocserve — SRE / DevOps spec (fail-fast, metrics, tunability, CPU)

Companion to `PLAN.md`. Mindset: every failure is loud and actionable at boot; every KPI in
`PLAN.md §10` is a queryable metric; every knob is declared, typed, and validated; CPU work
is measured before it is specialized.

## Minimum CPU ISA

Release binaries are built with the **baseline x86-64 ISA** (no `.cargo/config.toml`).
An earlier plan (PERF-10X C1) added `-Ctarget-cpu=x86-64-v3` / `-march=x86-64-v3`, but the
A/B sandwich failed the keep-rule (post-flag throughput tied the pre-flag binary to 0.1%, so
the flag bought nothing measurable) and the config was **removed** (`PERF-10X.md` C1+C4).
No per-architecture flags are set today, so the release binary runs on any x86-64 host.
`RUSTFLAGS`/`CFLAGS` overrides remain available for a local, measured experiment; a change
is adopted only if it clears the A/B keep-rule (`PERF-10X.md` Phase IV).

## 1. Fail-fast (what `ocserve serve` actually checks)

**Boot checks (`ocserve::boot_checks`, refuses to start on failure):**
- `sqlite_version() ≥ 3.51.3` (WAL-reset fix) — bundled SQLite only, never system
  libsqlite3
- FTS5 create + insert + match roundtrip on the real DB (catches broken builds — we hit
  exactly such a build during planning: `content=''` constructor fails on box's 3.53.0)
- Data dir writable (write probe); free disk below 128 MB (2× the 64 MB WAL
  `journal_size_limit`) is fatal; the `df` probe falling back to a warning is loud, not
  silent
- `ocserve.toml`: `deny_unknown_fields` — unknown key = **fatal** (reliary8 warns and
  proceeds; we don't copy that)
- Schema migration runs in one transaction per step (DDL + `user_version` together) and
  the DB opens with the creation/reopen pragma profile (`auto_vacuum=INCREMENTAL`,
  `page_size=4096`, WAL, `synchronous=NORMAL`, 16 MB writer cache, 32-entry prepared
  statement cache)

**Also fatal at boot (not in `boot_checks` but refuses to start):** binding a
non-loopback address with `auth_mode=off` (`server_config::reject_open_nonloopback`),
and an invalid `ocserve.toml` / `OCSERVE_*` value (`OCSERVE_PORT` parse, auth mode).
MCP preflight is probe-only: a dead MCP server is reported and the server still starts.

**Runtime behaviour:**
- `panic=abort` + zero `unwrap`/`expect` in server paths by review (no clippy
  `unwrap_used` lint is wired). A panic aborts the process and systemd's
  `Restart=on-failure`, `RestartSec=5`, `StartLimitBurst=5` /
  `StartLimitIntervalSec=60` recover it. There is no custom panic hook.
- `/global/health` is liveness only: always `200 {"healthy":true,"version":"<pin>"}`
  (no 503 readiness state and no quick_check at request time; `ocserve doctor` runs
  `PRAGMA quick_check` on demand).
- Prompt admission returns 503 `ServiceUnavailableError` when bounded gates are full
  (e.g. the 64-entry prompt-lock map); writer queue depth is a gauge, not an admission
  gate.
- Blob/DB inconsistencies are reported by `ocserve doctor` and repaired by the boot
  recovery paths where implemented (interrupted-import backfill, trigger self-heal);
  there is no generic "refuse to serve" gate.

**Not implemented (recorded as gaps, not claimed above):** plugin bundle manifest-hash
verification, fatal MCP config validation, a pre-bind port probe, a panic hook with
task/route/session context, health-503 readiness, and a generic blob/DB boot refusal.

## 2. Metrics

Prometheus text format on the main HTTP port at `/metrics` (hand-rolled registry in
`ocserve-metrics`; no external `metrics` crate, no separate bind port), behind the
same auth middleware as every route:

| Metric | Type | Feeds KPI |
|---|---|---|
| `ocserve_http_request_duration_seconds{route,method}` | duration histogram + `_max` | p95 list <50 ms; *max* <1 s (KPI is max, not p99) |
| `ocserve_requests_total` | counter | request rate |
| `ocserve_sse_clients`, `ocserve_sse_events_total` | gauge/counter | soak, fanout sanity |
| `ocserve_event_ring_lag_total`, `ocserve_event_ring_depth`, `ocserve_event_ring_bytes`, `ocserve_event_ring_evicted_total` | counter/gauge | ring overflow alarm |
| `ocserve_wal_bytes` | gauge | WAL alarm >128 MB |
| `ocserve_writer_queue_depth` | gauge | writer backpressure |
| `ocserve_plugin_hook_duration_seconds{hook,result}`, `ocserve_plugin_hook_timeout_total`, `ocserve_plugin_hook_errors_total` | duration/counter | hook deadline monitoring |
| `ocserve_plugin_tool_duration_seconds`, `ocserve_plugin_tool_total`, `ocserve_plugin_tool_skipped_total` | duration/counter | plugin tools |
| `ocserve_config_reload_total{result}` | counter | hot-reload health: `ok`/`mcp` per applied reload; sustained `error` = broken config file (fail-safe keeps old state serving) |
| `ocserve_prompt_rss_start_bytes` / `ocserve_prompt_rss_delta_bytes` | gauge | OOM phase attribution: RSS at prompt start and peak−delta during the run (Drop-emitted — every exit path incl. bails; last-prompt semantics; paired with the 15s serve sampler for continuous history) |
| `ocserve_db_opens_total` | counter | reader-open cost per prompt (delta over the run; KPI ≤3/prompt; approximate under parallel sessions) |
| `ocserve_sync_tick` | duration | legacy-sync tick cost |
| `ocserve_db_bytes` | gauge | DB file growth (MEMORY §7.6 KPI; policy trigger at ≥5 GB / ≥1k sessions) |
| `ocserve_history_truncated_total{dropped}` | counter | prompt-history budget trips (8 MB, tail-weighted) — silent context loss made measurable |
| `ocserve_prompt_history_load_total{mode}` | counter | bounded prompt load: `full` / `window_budget` / `window_compaction`. A sustained `full` on a large session means the window could not be proven equivalent |
| `ocserve_provider_prefix_changed_total{part}` | counter | KV/prefix cache invalidation attribution: `part="system"` or `part="tools"` changed between two requests on the same session |
| `ocserve_db_commit_observed_total{source}` | counter | commits noticed through the long-lived `PRAGMA data_version` reader; `local_or_mixed` / `other_connection_only` |
| `ocserve_db_commit_poll_errors_total{source}` | counter | the watcher could not read `PRAGMA data_version` |
| soak CSV `oc_rss` column | sample | native opencode RSS = the future-usage ceiling model (`MEMORY.md §7.6`) |
| `ocserve_prompt_rounds_total{bucket,finish}` | counter | uncensored rounds-per-turn distribution |
| `ocserve_plugin_normalize_total{result}` | counter | plugin normalizer health (D1) |
| `ocserve_rss_bytes`, `ocserve_rss_peak_bytes` | gauge | 300 MB RSS budget |
| `ocserve_sidecar_rss_bytes`, `ocserve_sidecar_recycle_total{reason}`, `ocserve_plugin_sidecar_up` | gauge/counter | sidecar boundary and L1 recycle |
| `ocserve_mcp_connected`, `ocserve_mcp_trust_total`, `ocserve_mcp_tool_flagged_total`, `ocserve_mcp_tool_blocked_total`, `ocserve_mcp_tool_drift_total`, `ocserve_mcp_tool_dropped_total` | gauge/counter | MCP trust / TOFU |
| `ocserve_llm_request_duration_seconds{provider,model}`, `ocserve_llm_ttft_seconds{provider,model}`, `ocserve_llm_stream_errors_total{provider,model}`, `ocserve_llm_cache_tokens_total{provider,dir}` | duration/counter | provider health and cache read tokens |
| `ocserve_events_emitted_total{type}` | counter | contract drift evidence |
| `ocserve_snapshot_ops_seconds{op}`, `ocserve_snapshot_capture_total`, `ocserve_snapshot_git_timeouts_total` | duration/counter | snapshot/revert cost |
| `ocserve_sift_total`, `ocserve_sift_bytes_total` | counter | sift gate usage |

**Not emitted today (documented gaps):** `query_duration_seconds` (the "no query >1 s"
detector is not wired), `checkpoint_duration_seconds`, `blob_orphans`/`blob_missing_total`.

Logging: `tracing` + `tracing-subscriber` plain-text to stderr with an env filter
(`RUST_LOG`, default `ocserve=info`); JSON output is not enabled by default. Both repos
lacked a subscriber init — we ship it.

## 3. Tunability

Single configuration file: `ocserve.toml`, loaded from the data dir, with
`deny_unknown_fields`. **Today only `[server]` exists** (`port`, `hostname`,
`auth_mode`, `auth_password_file`); there is no `[store]`/`[events]`/`[plugins]`/`[mcp]`/
`[runtime]`/`[blob]`/`[metrics]` TOML section — those are environment variables
(`docs/ENVIRONMENT.md`, generated by `ocserve env-reference`). The declared knobs are:

```toml
[server]   port, hostname, auth_mode ("off"|"basic"), auth_password_file
```

Resolution precedence everywhere: explicit flag > `OCSERVE_*` environment variable >
`ocserve.toml` > built-in default. All runtime knobs live in the env contract
(`crates/ocserve-core/src/env_contract.rs`, rule 58); defaults include writer cache
16 MB, reader cache 4 MB × 4 parked readers, event ring 32 MB / 1024 frames,
`MALLOC_ARENA_MAX=1`, hook budgets via `OCSERVE_HOOK_TIMEOUT_MS`, plugin runtime
(Bun preferred, Node fallback), preloaded plugin heap 128 MB, worker threads
`max(8, parallelism)`, blocking pool 16, worker stacks 1 MB.

### Upgrade and rollback

`scripts/install.sh --release --tag vX.Y.Z` fetches that tag's checksummed
artifact and installs it at the one stable path the unit executes,
`~/.local/bin/ocserve`, keeping the previous binary as `ocserve.prev` and
writing a receipt (`~/.local/share/ocserve/install-receipt`, with the SHA256)
so the running file can be tied to an artifact. Rollback is the same command
with the previous tag, **only to a release with the same schema version**: the
schema is forward-only (currently v22) and a binary that finds an older
`user_version` migrates it forward; there is no downgrade path. Before a
release bump, take the `VACUUM INTO` backup. A failed probe leaves the new
binary in place but exits non-zero, so the operator knows to restore `.prev`.

Before 0.6.5 the unit executed `target/release/ocserve` while
`~/.local/bin/ocserve` held the verified download: two different hashes and no
way to tell which one was live. `install.sh` now places every install at the
stable path and renders `ExecStart` from it.

## 4. CPU: measure first, specialize second

**Justified per-arch work:**
- zstd and sha256 (`sha2` with `cpufeatures`) dispatch to AVX2/SHA-NI at **runtime** —
  zero code, active on any capable host; verify with `ocserve doctor` (blob GC dry-run)
  before/after (expect nothing if already active).
- `available_parallelism()` for defaults (not hard-coded 22) with env override — the reliary8
  lesson (WSL2/ARM).
- `page_size` decided per-machine at DB creation (4096 x86 NVMe; 16384 arm64) — immutable
  under WAL, so it's a creation-time decision, not a tunable.
- Build: portable baseline by default (`x86-64-v2`); a `native` profile
  (`-C target-cpu=native`) exists for laptop-only builds; CI/PR artifacts stay portable.
  **Banned without a profile**: hand-written SIMD, `target-cpu=native` as default, huge
  pages (moot with `mmap_size=0`).

**Hot paths to profile in M2/M3 (criterion benches, before deciding anything):** SSE frame
encode, JSON part encode, blob zstd, FTS insert, tool-output chunking. Optimization lands
only with a before/after number on the bench gate.


#### Runtime dependency: `git`

The directory-scoped VCS routes (`/api/vcs*`, `/api/worktree`, `/api/vcs/init`) and the snapshot engine shell out to `git`, which must be on the service PATH. `POST /api/vcs/init` additionally needs WRITE access to the named directory, so under the shipped unit (`ProtectSystem=strict`) it only works inside `ReadWritePaths`; outside those paths it fails with EROFS. Every git call is deadline-bounded (`GIT_DEADLINE` = 30 s, `ocserve-store::platform::run_with_deadline`) because the calls share the 16-thread blocking pool: an unbounded `git` against a huge or network-mounted repo would starve every store-backed route, not just that request. Timeouts and non-zero exits increment `ocserve_vcs_git_errors_total{op}`.

## 5.x Blocking filesystem I/O (M3, PERF-10X Phase II)

`GET /find/file` and `GET /file` walk the filesystem. Both bodies now run via
`tokio::task::spawn_blocking`; the walk itself is unchanged (same bounds:
20,000 directories visited, stop at 4×limit results, 5,000 entries returned).
Reason: they were the last inline blocking syscalls on an async worker — the
same convoy class as the pre-F1 SQLite work, which parked a worker behind a
slow store call.

The load harness could not see this: its `LIST_PATH` is an empty `/tmp`
directory, so a k6 run never walked anything. Proof is structural instead —
`find_files_walk_runs_off_the_worker` asserts the walk executed on a thread
other than the async worker (thread identity recorded by a test-only seam).
**Negative control**: restoring the inline call makes that test red.

## 5. DevOps

- **The service is an OPTIONAL overlay, preferred, never implicit.**
  Foreground `ocserve serve` is the contract (tests, replay-check, the parity
  harness all run it directly and gain zero requirements). Nothing in build,
  tests, or `ocserve doctor` ever installs or enables anything; the ONLY code
  path that touches systemd is an explicit `scripts/install.sh` run, and
  `doctor` reports the overlay as one informational line either way.
- **Resource-control stack (2026-10-06, "middle ground": neither unbounded
  nor a knife-edge cap).** Every layer degrades to the one below on failure;
  the cap is the BACKSTOP, not the control:
  1. **L0 bounded-by-construction (always on):** 32 MB event ring, 8 MB
     tail-weighted history budget applied to a provably-equivalent `seq`
     suffix (the kill switch disables only the suffix read), streamed
     `/message`, `malloc_trim` cadence, `MALLOC_ARENA_MAX=1`, single catalog
     parse per reload.
  2. **L1 graceful sidecar recycle** (15 s sampler): RSS ≥
     `OCSERVE_SIDECAR_RECYCLE_MB` (default 280 — above the ~100 MB steady
     state and **below the 320 MB plugin leaf cap**, so recycle can actually
     win; `0` = kill switch) × 2 consecutive samples ∧ zero
     in-flight plugin RPCs (try_lock busy ⇒ skip) ∧ uptime ≥ 300 s → kill
     the sidecar (state is disk-backed; `ensure_alive` respawns + replays
     next trigger, warm-hash normalize no-op). Never interrupts a hook,
     never storms; precise RSS via the sidecar's own `child_pid` (the old
     "first node/bun child" scan could hit the browser host after any
     respawn). Metrics: `ocserve_sidecar_recycle_total{reason="rss"}`.
  3. **L2 cgroup partition** (`partition.rs`): `mkdir main kids → move self
     into main/ → +memory +pids +cpu → kids/memory.max=704M` (the unit less
     main.low and headroom on the 1024M unit), then four class
     leaves (`kids/{plugin,mcp,tools,pty}`) each with `memory.oom.group=1`,
     `pids.max=1024` (kernel no-internal-process rule) and its own
     high/max + `cpu.weight` (plugin 288/320, mcp 160/192, tools 448/640,
     pty 64/96; main 256/512/768 at weight 500 vs kids 100, tools 50).
     A partially applied budget reports `result="degraded"`, never `ok`. Every child spawn
     goes through `ocserve_store::cgroup` (guard rule 45), whose wrapper
     moves the child into its leaf and sets `oom_score_adj=500` before `exec`.
     **Placement is the control; the cap is the guardrail** (2026-10-21: a
     bash tool ran `nohup cargo build &`; the tool returned, the shell exited,
     and the build stayed in `main/` at adj=200 until the kernel killed the
     SERVER at 321 MB while the build held ~600 MB. Had it been in
     `kids/tools`, total would have been 223+600=823 MB — under the cap, no
     OOM at all. The cap number was never the bug). Leaves are separate
     because `kids/` holds independent services: `oom.group=1` on the
     aggregate would kill the browser host because a build spiked.
     `main/memory.low=256M` plus the unit's `MemoryLow=256M` makes main the
     reclaim-protected side (the unit setting is required: cgroup-v2 bounds a
     child's protection by every ancestor's `memory.low`, and all ancestors
     were 0 until 2026-10-23). Per-class caps now bound each service instead of
     only the aggregate, and `cpu.weight` makes a build yield to the API.
     Parent `MemoryHigh=960M` throttles before the 1024M backstop. Boot logs
     the budget and WARNs when it is tight; the comparison is deliberately
     about unreclaimable memory (page cache is charged to the parent but
     reclaimed under pressure: measured 924 MB of 1024 MB used with 364 MB of
     it file cache, no OOM).
     **Probe-first:** root-exists / owned-by-us / `memory` in controllers /
     subtree-writable probed before any mutation; any failure → metric
     `ocserve_cgroup_partition{result="unavailable"}` + today's flat shared
     cap. **Scope gate:** runs only under systemd (`INVOCATION_ID`) or
     forced `OCSERVE_CGROUP_PARTITION=1`; `=0` vetoes — bare/test/harness
     runs never restructure a terminal's or cargo's cgroup tree.
  4. **Kill policy:** children `oom_score_adj=500` + `OOMPolicy=continue`
     (**2026-10-06 incident**: kernel OOM correctly killed only the sidecar
     child (A3 working) but default `OOMPolicy=stop` then bounced the WHOLE
     unit — `Failed with result 'oom-kill'` → restart, journal 11:00:16.
     Proven with synthetic control units under `MemoryMax=64M`: default →
     `failed/oom-kill`; `continue` → `active`, MainPID alive after the child
     died. `continue` = log + survive, so `ensure_alive` respawns the
     sidecar; a MAIN-process OOM still restarts via normal exit handling.
     guard rule 9).
  6. **Drain deadline (2026-10-21 wedge).** `bash` starts a reader thread per
     stream and used to `join()` them after the direct child exited. A command
     like `cd x && nohup server &` backgrounds the **whole AND-list as a
     subshell**; that subshell inherits fd 1/2 (our pipes) and waits on a
     server that never exits, so the pipes never reach EOF. The join blocked a
     blocking-pool thread **forever** and the session lock was never released
     (one wedged session, two of sixteen threads; sixteen incidents would stall
     every `spawn_blocking` caller). The tool timeout never applied because the
     direct child had exited normally.
     Fix: each call owns a `DrainGate`. The moment the direct child is reaped
     the gate closes after a 250 ms grace; Unix readers `poll(2)` with a 10 ms
     timeout so they can observe the gate, then stop reading. **Nothing is
     killed** — `cd x && nohup dev-server &` is a legitimate way to leave work
     running, and it is already contained by `kids/tools`. Windows keeps the
     blocking read (no pollable anonymous pipes) and documents the lingering
     reader as a build-only cost. `sift` uses the same gate. Guard rule 46
     requires a `close_in` before any reader `join`.
  7. **Lock-age visibility.** `ocserve_prompt_lock_age_seconds` plus a
     one-shot WARN past 600 s (the tool's own hard cap is 600 s). A wedged
     blocking task cannot be cancelled, so the honest remedy is to say so and
     let the operator restart the unit, which reaps the whole cgroup.

  5. **Containment: per-class caps, weights, one backstop.** Placement alone
     was never containment: until 2026-10-23 every leaf inherited
     `memory.max=max` (one build could starve the plugin host out of the shared
     700M pot) and the `cpu` controller was not enabled at all (a `cargo build`
     competed with the API on equal terms). The partition now writes:

     | node | memory.low | memory.high | memory.max | cpu.weight |
     |---|---|---|---|---|
     | `main` (server) | 256M | `max` (disabled) | 768M | 500 |
     | `kids/` aggregate | - | 616M | 704M | 100 |
     | `kids/plugin` | - | 288M | 320M | 100 |
     | `kids/mcp` | - | 160M | 192M | 100 |
     | `kids/tools` | - | 448M | 640M | 50 |
     | `kids/pty` | - | 64M | 96M | 100 |

     Leaf caps are ceilings, not reservations, so they sum above the parent;
     the kernel explicitly allows over-committed limits. `high < max` means a
     class is throttled and reclaimed before it is killed.

     **`main` deliberately has NO `memory.high`** (2026-10-24): it holds exactly
     one process, and `high` throttles by putting the allocating task into
     direct reclaim. With no swap and almost all anon pages that reclaim cannot
     make progress, so the server spent 325,225 high events at 601 MiB against
     a 512 MiB high and answered nothing for over an hour while the unit stayed
     `active`. `high` is for elastic classes; the parent `MemoryHigh` still
     throttles the service as a whole and `max` remains the backstop. Weights are
     work-conserving: a build uses every idle core and yields when the API
     needs one. `oom.group=1` stays on leaves only.

     **Backstop:** the unit carries `MemoryHigh=960M` and `MemoryMax=1024M`
     (plus `MemorySwapMax=0`). The numbers are a documented backstop, not a
     tuning surface: the controls are the per-class caps and weights. A
     larger ceiling costs nothing at idle (cgroups charge on touch); leak
     detection is the recycle gauge and soak slope, never cap proximity.

     The dance needs a **delegated** cgroup tree; it works because the user
     manager is delegated, and the unit itself does not set `Delegate=yes`.
     `OOMScoreAdjust=200` is pinned so the 300-point gap to children is a
     property of our config. `Restart=on-failure`, `RestartSec=5`,
     `RUST_LOG=ocserve=info`, hardening (`ProtectSystem=strict`, optional
     `ReadWritePaths`, `NoNewPrivileges`).

  6. **Heavy work is not the service's policy.** A build inside the agent is
     an **unbounded external workload**; the service contains it but does not
     schedule it. Run heavy builds in a scope the machine, not the service,
     governs:

     ```sh
     systemd-run --user --scope --collect \
       -p MemoryHigh=4G -p MemoryMax=6G -p CPUQuota=800% -p Nice=10 \
       --working-directory="$PWD" \
       cargo build --release
     ```

     The scope is outside `ocserve.service`, so it does not count against the
     service's cap and the service cannot kill it; the tradeoff is that the
     service's tool timeout and cleanup do not govern it either. For a standing
     policy, put those three properties in
     `~/.config/systemd/user/ocserve-build.slice` and use
     `systemd-run --user --slice=ocserve-build.slice`. The anti-pattern that
     caused the 2026-10-23 kill: `nohup cargo build &` inside the agent stays
     in `kids/tools`, inherits the class cap, and is killed as a unit.
     **We deliberately do not set `CARGO_BUILD_JOBS`, `RAYON_NUM_THREADS` or a
     CPU quota for tool children**: that is workload policy, invisible to the
     user, and a divergence from upstream's shell tool.

  7. **Unmanaged install.** `scripts/install.sh --no-resource-limits` renders
     the unit without `MemoryHigh`/`MemoryMax`/`MemorySwapMax` and sets
     `OCSERVE_CGROUP_PARTITION=0` and `OCSERVE_SIDECAR_RECYCLE_MB=0`; the
     operator owns memory. **Placement is gone in this mode**: the server and
     every child share the unit cgroup, which now has no memory ceiling, and a
     tool child can consume the whole machine's free memory; only
     `oom_score_adj=500` on children remains to bias the global OOM killer
     toward them, and the plugin host is no longer recycled. Timeouts, OOM
     policy and the rest of the service are unchanged. This is for operators
     with their own slice policy; the default install is the managed one.

- **Install (preferred, opt-in by invocation):** `scripts/install.sh` —
  default = full (build-if-needed, binary used IN PLACE, render
  `deploy/ocserve.service` (single source of truth), `daemon-reload`,
  enable/restart, health-probe, print overrides + kill switches + uninstall
  hint); `--dry-run` (diff, touch nothing), `--bin-only`; non-systemd host
  auto-falls to bin-only. Writes `install-receipt` (BIN=) so uninstall can
  attribute the binary. Never sudo, never non-ocserve units (rule 6).
- **Install from CI (no toolchain):** `scripts/install.sh --release [--tag vX.Y.Z]`
  fetches the tagged artifact with `scripts/fetch-release.sh`, verifies it
  against `SHA256SUMS`, and places it at `~/.local/bin/ocserve` before
  rendering the unit. Placement is deliberately outside `$TMPDIR`: the unit
  runs an absolute path, so a temp-file binary would vanish at the next reboot
  and take the service with it. The fetcher's `--selftest` (run by guard rule
  39) proves a corrupted tarball is rejected.
- **Release is a tag, not a local build.** `release.yml` fires on `v*` and
  publishes linux x86_64 + aarch64 (glibc), linux x86_64 (static musl), and
  macOS/Windows x86_64 + aarch64 tarballs + `SHA256SUMS` to the GitHub Release;
  `publish.yml` also fires on the same tag and publishes all 17 crates in
  dependency order, with `ocserve` last. A cancelled matrix leg makes the
  attach step skip, so the assets are only there once every target succeeds
  (re-run the failed leg; it is usually a reclaimed runner, not a build
  failure).
- **Uninstall (application-clean; history sacred):** `scripts/uninstall.sh`
  — default removes ocserve\* units/timers/drop-ins (glob), the
  receipt/ExecStart binary (dev `target/` builds KEPT with a note), and
  ocserve-derived `*.normalized.mjs{,.hash}` artifacts (basename-gated);
  **session history KEPT** with sizes + purge hint. `--purge` = stats →
  confirm (`--yes` for scripts) → optional `VACUUM INTO` backup
  (`--no-backup` to skip) → data/state removal (path from unit
  `Environment=`, refused unless under `$HOME` AND containing `ocserve`;
  custom non-conforming dirs are reported, never deleted). Shared opencode
  state (config, `auth.json`, `opencode.db`, `models.json`, plugin
  packages) is NEVER touched — guard rule 11 + staged `--selftest` canary
  battery (ocserve artifacts gone, canaries byte-identical, receipt binary
  removed, dev build kept, idempotent, history honored; nightly-wired).
  Journal vacuum deliberately NOT done: the journal is shared with
  opencode and unit logs age via the retention floor.
- **Release profile** (matches reliary8/stria): `lto="fat"`, `codegen-units=1`,
  `opt-level=3`, `panic="abort"`, `strip=true`; **binary size ceiling 62,000,000 B (62 MB)**
  — re-baselined 2026-10-18 from the measured K-SECREV build (61,479,024 B: the
  complete web-UI closure for both packs, incl. 36 MB of lazily-loaded
  office-preview WASM; prior: 34,000,000 B from the Phase E second pack).
  Raise ONLY with a new measurement + provenance comment in `scripts/nightly.sh`
  (the tripwire re-sets from evidence, never moves to fit). Enforced there.
- **Per-commit gates (AGENTS §3, run by hand before every commit):** clippy `-D warnings`,
  fmt, full workspace tests, `scripts/check-guards.sh`, `scripts/check-matrix.sh`
  (+ area gate: storage `STORAGE.md §7`, memory `MEMORY.md §5`, wire differential replay).
- **Pre-commit hook (`.git/hooks/pre-commit`, installed 2026-10-03):** banned-string
  check (login name / absolute home paths) + docs-required (staged `crates/*.rs` must
  stage `TRACEABILITY.md`). Fast checks only — no network, no builds.
- **Nightly (wired: systemd user timers, 2026-10-03 — repo is local, so these are the
  "CI" until a remote exists):**
  - `ocserve-nightly.timer` 06:30 → `scripts/nightly.sh`: `cargo audit`, `cargo deny check`
    (`deny.toml`), SIGKILL blob/DB crash fuzz, provider stream fuzz (10 k seeded
    chunk-boundary splits vs whole-buffer parse), backup drill (live `VACUUM INTO` +
    integrity + row counts), binary size ceiling; `--with-mutants` = manual/weekly
    (never during benchmark sessions).
  - `ocserve-drift-watch.timer` 06:00 → `scripts/drift-watch.sh` (upstream release
    triage — adopt/ignore, never auto).
  - `ocserve-soak.timer` daily → fresh 24 h soak CSV at
    `~/.local/state/ocserve/soak/soak.csv`; `scripts/soak-gate.sh <csv>` machine-checks
    slope/health (replaces eyeballing). Restart manually after every deploy.
  All timers `Persistent=true` (missed runs catch up on boot).
- **Runbook:** `ocserve doctor` = boot checks + storage health + FTS integrity + blob GC dry-run
  + **gate health**. `doctor` exits non-zero when a scheduled verification
  program (nightly, drift watch, soak) is failing, stale, abandoned, or has
  stopped sampling. Each program writes an atomic receipt to
  `<data_dir>/gate-status/<gate>.json` (`scripts/lib/gate-status.sh`); absent
  receipts on a machine with no units installed are informational, never a
  failure. This exists because nightly was red on 19 of 21 runs
  (2026-10-04 → 2026-10-27) and nothing said so — a gate nobody sees is not a
  gate. Guard rule 61 keeps both halves wired.
  + version/contract info; `ocserve import` (legacy snapshot), `ocserve replay --target|--pair`,
  and the harnesses `scripts/{replay-check,pair-check,load-test,capdiff-check}.sh` (`ocserve bench` was
  documented here but NEVER existed — clap rejects it; corrected 2026-10-06).
- **GitHub CI (`.github/workflows/`, family convention — pinned action SHAs with version
  comments):**
  - Per-PR: `ci.yml` (fmt, clippy `-D warnings`, workspace tests, `check-guards.sh`,
    `check-matrix.sh`, `cargo package --list` for every crate, publish-order guard, test-count
    ratchet floor, binary-size ceiling, aarch64 cross-check, cargo-deny/audit, artifact upload);
    `replay.yml` (route replay against the committed corpus — offline, no freeze needed);
    `codeql-analysis.yml`; `pr-secret-scan.yml` (gitleaks over the PR range + `.gitleaks.toml`);
    `dependency-review.yml`.
  - **Freeze differentials are LOCAL, not hosted:** the GitHub-hosted runner cannot drive the
    vendored freeze binary (a message POST returns HTTP 500 there — runner-specific;
    byte-identical binary is green on the dev box). `capdiff` (provider boundary),
    `pair-check` (live server-to-server), `pair-v2-check`, `spec-validate-v2` and
    `v2cli-check` therefore run in the local `scripts/nightly.sh`, and
    `scripts/acquire-freeze.sh` stages the freeze binary for the pinned v1 version
    (`FREEZE_VERSION` in `ocserve-llm`) from npm (or copies a matching host opencode) for a from-scratch box. Promote to PR CI
    when a self-hosted runner exists.
  - Scheduled: `hardening.yml` (deny hard gate + unsafe-policy assertion + weekly outdated),
    `fuzz.yml` (new `fuzz/` crate: `sse_parser`, `splice_parser`, `wire_decode`), `bench.yml`.
  - Release: `publish.yml` (tag or manual dry-run; ordered crates.io publish, covers every
    workspace member in dependency order — `scripts/check-publish-order.py`), `release.yml`
    (linux/macos x86_64+aarch64 + windows, per-target sha256 + combined SHA256SUMS).
  - `scorecard.yml` + `dependabot.yml`. Heavy Docker benches (`parity`, `load-test`, `soak`)
    run locally/manually — no hosted runner yet (decided 2026-10-12).
  - The nightly `scripts/nightly.sh` remains the local superset (it includes the live-DB
    steps CI cannot run: splice/list parity over the live db, backup drill, soak gate).
  - **Provider-boundary review (speed/efficiency):** `scripts/capdiff-check.sh --full` diffs
    every provider request the two arms send (sequence) + the SSE event-type set + a cost
    axis (bytes/round-trips; ocserve inflation = red), and prints ocserve `/metrics` deltas
    (`ocserve_db_opens_total`, `ocserve_prompt_rounds_total`, `ocserve_llm_request_duration_seconds_count`,
    `ocserve_rss_bytes`). Freeze serves its SPA at `/metrics` (no metrics) → `n/a`, never 0
    (`D-PARITY-METRICS`). Determinism: run `--full` **and** `--full --reverse` — captures must be
    byte-identical. Speed *latency* claims live in `bench/parity` + `bench/load`; capdiff's cost
    axis is a regression guard, not a latency claim. Result artifact: the JSON report on stdout.

## 6. Patterns adopted from your repos (and anti-patterns rejected)

Adopted: dual PRAGMA profiles (serve vs import), pragmas once per connection, warm-conn +
RAII guard, `prepare_cached`, `BEGIN IMMEDIATE` + rollback-on-drop guard, drop secondary
indexes for bulk import, compute-in-Rust-then-one-SQLite-pass, `user_version` gate,
`WITHOUT ROWID`, conditional ANALYZE, `wal_checkpoint(TRUNCATE)` + tmp-build + atomic rename
(import finalize), `index_gen`-style freshness stamps on responses/caches, mimalloc, rayon
cap + env override, binary-size CI gate, env-tunable prefixes, trailing-edge debounce if a
watcher ever appears.

Rejected (documented anti-patterns): swallowed `execute_batch` errors, warn-only config
validation, `lock_timeout` pragma (no-op on stock builds — use `busy_timeout`), FTS5 trigram
copied blindly (reliary8 removed theirs after measuring), advisory-only perf benches.

Not in your repos (new here, per this spec): `/metrics`, tracing-subscriber JSON, readiness
split, graceful shutdown (drain SSE → close writer → `optimize` → exit), panic hook, soak
gates, criterion harness, systemd hardening.
