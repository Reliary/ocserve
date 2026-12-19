# Changelog

All notable changes to ocserve. The wire contract targets the frozen opencode
1.19.6 release and the v2 surface used by the 2.6.3 client; anything that differs is a
named `D-*` row in the ledger at `PLAN.md` section 18.

## 0.7.7 - 2026-12-19

### Added
- The v2 contract now tracks `@opencode/cli@2.6.3` (217 operations, +48 net):
  the full 2.6.3 surface is bound and `OCSERVE_V2` gates the 171 operations
  absent from the frozen v1 contract. `experimental.schedule.*` was deleted
  upstream and is replaced by `experimental.automation.*` (at/every/cron/event
  triggers; prompt/shell/code actions; a runner on the shared admission path;
  legacy schedule rows converted at schema v22 — `D-AUTOMATION-CODE`,
  `D-AUTOMATION-EVENT`, `D-AUTOMATION-COND`). New families: durable `blob`
  store, `env_secret`, `push` devices/settings/bells, `machine` registry,
  `space` sync/write, `flag`, `location/scratch`, skill file reads, session
  `asset`/`context` projections, `job` list/cancel, MCP app calls, speech /
  transcription / video generation refusals, and the 2.6.3 voice model
  catalog. Service-bound behaviour names its divergence in `PLAN.md` §18
  instead of fabricating success. (`D-PUSH-DELIVERY`, `D-MACHINE-REMOTE`,
  `D-SPACE-REMOTE`, `D-JOB-SCOPE`, `D-CONTEXT-USAGE-PROJECTION`,
  `D-SKILL-FILE`, `D-MCP-APPS-RESOURCE`, `D-GENERATE-MEDIA`.) The embedded v2
  web pack stays at the browser-verified 2.2.5 bundle (`D-UI-BUNDLE-SKEW-V2`).
- Active API keys from OpenCode 2.x's shared credential database are read as
  the lowest-precedence auth source (bounded 256 rows / 16 KiB values,
  dedicated read-only opener, absent≠unreadable with
  `ocserve_foreign_auth_read_total`), behind the
  `OCSERVE_OPENCODE_CREDENTIALS=0` kill switch. Config, `auth.json`, and
  ocserve's own credential table all win over it; keys never appear in
  provider payloads. (`D-V2-LEGACY-AUTH` for skipped OAuth entries.)

### Fixed (review remediation)
- Closed the security/SRE review findings on the 2.6.3 bug hunt:
  - Blob list pages now honor the reference base64url cursor carrying the
    originating `sessionID`/`mime` filter (cursor pages ignore direct filters
    and do not leak cross-session blobs), cap `limit` to 500, and emit both
    edge cursors on a non-empty page / nulls on an empty one. Blob byte
    deletion now tombstones and refcounts in the same writer transaction, so
    concurrent identical-content creates cannot lose chunks and a still
    referenced `msg_part` prevents object removal. On-disk chunks of a deleted
    last reference are reclaimed by the orphan sweep (no request-path unlink
    racing a concurrent identical put).
  - Session assets cap `limit` at 500, stop decoding blobs inside the DB reader,
    skip non-media part types, bound the candidate scan, and bound total
    decoded payload to 8 MiB.
  - Automation durations/dates reject overflow (`every` capped at 10 years,
    checked due/cron arithmetic, years 1–9999), cron scans iterate allowed
    day/hour/minute sets (impossible cron returns 400 quickly, matching the
    reference's `cron never runs` refusal path), and shell automations require
    a live bound session (deleted sessions pause/done rather than spawning).
  - Space writes enforce the 1 MiB total UTF-8 value cap, reject duplicate
    spaces on sync/subscribe/unsubscribe with the reference's exact field
    error, bump revisions for each accepted change (deleting an unset key is a
    no-op; setting an existing value still bumps, as probed), prune superseded
    per-key `space_change` rows, page snapshots/deltas at 500 keys with `next`
    cursors, and run revision allocation inside the single writer transaction.
  - Added regression tests for blob cursor filter carriage, blob refcounted
    deletion (including a referenced message part), asset limit bounds,
    automation overflow/cron impossible-expression and tz scheduling behaviour,
    space no-op revisions/duplicate spaces/value cap, cursor paging, push
    persistence, transactional blob delete, and aged orphan GC.
- Review remediation wave:
  - schema v23 (`idx_blob_meta_sha`, `idx_part_blob_sha`,
    `idx_space_entry_rev`, `automation.remaining_runs`,
    `push_device.server_public_key`/`server_key_pkcs8`); legacy schedule
    migration preserves `ends_at_ms`/`remaining_runs` and rejects corrupt
    `when_json` instead of dropping rows.
  - Blob delete is fully transactional (`WriteOp::BlobDelete`), chunk dirs
    are reclaimed by an hourly aged orphan sweep in the CLI maintenance
    sampler; blob upload route has a four-permit concurrency gate.
  - Push registration preserves per-device server keypair, settings and
    future-expiry validation; re-registration stability tested.
  - Automation ticks, manual runs, pause/resume and create/update/deletes share
    one lock plus `AutomationCas` (`run_count`+`time_updated` guard); errors
    propagate/log with causes; legacy run bounds are consumed; cron honors
    trigger `tz` via wall-clock zone conversion; TZif reads cached +
    canonicalized.
  - Asset list scan bound fixed (capped candidate window, 8 MiB decode budget,
    pagination ceiling); recursive job queries use `UNION` (cycle-safe).
- `SCHEMA_VERSION` is now 23; new migration test modules cover legacy bounds
  and corrupt-schedule rejection.
- The 2.6.3 v2 families now match the reference under malformed input, pagination
  and concurrency, not just happy paths (`K-V2-BUGHUNT-263`):
  - automation: decode → lookup → semantic validation order; `at` instants
    normalized to RFC3339 with IANA TZif wall-clock conversion; cron sets
    (ranges/lists/names), `every` minimum one minute and strict duration units;
    pause/resume preserve `nextDueAt`; `expires` is returned on the wire;
    update payload validated before the lookup.
  - blob: default list limit 50, reference `{time,id,direction}` cursors with
    backward paging, case-sensitive `mime` prefix, `InvalidCursorError` on bad
    cursors, 100 KB metadata cap, attachment/security response headers, content
    object cleanup on last-reference delete, 64 MiB body limit.
  - space: server-wide persisted epoch rotated on reset, probe-exact per-change
    revisions, final-state deltas with tombstones, a process lock serialising
    read-compute-write.
  - secret/push/machine: scope and projectID rules, list inclusion semantics,
    omitted null `projectID`, P-256 public-key verification and server-generated
    response key, `until`/`expiresAt` bounds, device-bell existence, machine-name
    rules, replace-on-create, update decode before lookup, ticket validation and
    `~` percent-encoding.
  - assets/context/jobs/MCP-apps/generate/skill: inline + blobbed media parts,
    counts over the filtered set, `{}` cursor at the end, closed-contract context
    projections, job enum validation with recursive descendants, MCP-app gate
    order, generate input/model validation, skill empty-path route.
  - `spec-validate.py` recognises slot-named `v2.json` contracts as v2.
- On macOS the contained-spawn shell wrapper wrote to `/proc/self/oom_score_adj`
  and appended `No such file or directory` to every bash tool result. The
  wrapper is now used on Linux only (`K-CONTAIN`).
- Live v2 events on `GET /api/event` now carry the durable envelope
  `{aggregateID,seq,version}` for events that have a log row. Paseo reads
  `event.durable.seq` for `session.execution.started/succeeded/failed/
  interrupted`; the live frame used to omit it (the coordinates lived only in
  the dropped v1 sync twin), so its event consumer threw
  `Cannot read properties of undefined (reading 'seq')` and reconciled on every
  reconnect. The live id/seq now equal the durable log row, while `/event`,
  `/global/event` and the plugin `event` hook keep their frozen v1 shapes.
- A v2 prompt's `metadata` (Paseo's `metadata.paseoClientMessageId`) is stored
  on the user message and returned by `GET /api/session/{id}/message` and the
  live `message.updated` event, so Paseo can match its submitted timeline row
  instead of rendering the message twice. It is validated as an object (or
  null) and survives a `chat.message` hook that replaces the message. The v1
  REST/event shapes still omit the v2-only field.

- `POST /api/worktree` now creates the branch named by `branch` when it is not
  an existing ref, and checks an existing ref out detached as before. The
  remote task dispatcher sends a fresh `ai/agent/<id>` name; treating it as an
  existing ref made git fail with `invalid reference`. Git's own message
  (stderr) is now returned on failure instead of an empty string, for create
  and remove. A malformed branch name is refused with `invalid branch name`.
- The differential-replay gate was position-dependent: it booted the server
  from the checkout, so the checkout's own project config (and any
  `$HOME/.opencode` above an ambient HOME) merged into the served config and
  changed `/config` and `/api/agent`. The gate now launches the server from the
  neutral fixture HOME and resolves every repo path from the script's own
  directory; `--self-test` still bites.
- Config discovery no longer walks above the git worktree root. Upstream
  bounds the project config walk with `stop: worktree` and reads
  `$HOME/.opencode` as a directory source; ocserve walked to the filesystem
  root, so a developer's `~/.opencode/opencode.json` injected its plugin and
  permission rules into every project (found by `pair-check`).
- `/config` no longer serves the internal `permissions` rules array that
  normalization derives from legacy `tools`/`permission`. The v1 `Config`
  schema is closed and freeze rejects the v2 key outright, so a plain v1
  config violated the contract on `/config` and `/global/config`.
- `scripts/remote-build.sh --pull PATH` consumed every following argument and
  swallowed the cargo verb, so the flag had never worked. It now takes exactly
  one path (repeat the flag for more).

- `GET /api/fs/read/*path` now reads from the directory the request names
  (`location[directory]`, `directory`, or `x-opencode-directory`) instead of the
  server's working directory. Path-escape protection is unchanged, and the
  requested directory must exist and lie beneath the server working directory
  or home (otherwise 400); `OCSERVE_WORKING_DIR` replaces home as the extra root.
  Reads are capped at 64 MiB. A client that
  reads a project file through a server started elsewhere, such as the remote
  task dispatcher's `.opencode-dispatch.json` lookup, previously got a 404. The
  other `/api/fs/*` routes are still unscoped (issue #67).
- The kids/ memory budget follows the service's own limit instead of a fixed
  700 MiB: unset `OCSERVE_KIDS_MEMORY_MAX_MB` gives the unit's `MemoryMax` less
  main's 256M `memory.low` and a 64M headroom (1/2 host memory when uncapped),
  and the tools leaf takes what the small classes leave. Raising the unit's
  `MemoryMax` now raises the budget. On the shipped 1024M unit the kids budget
  is 704M (`memory.high` 616M), so `kids.max + main.low + headroom` equals the
  unit cap and the boot-log budget warning stays quiet. Tools stays at its
  448M/640M floor, which overcommits the kids budget; that predates this change
  (see `leaf_policy_for`). Set `OCSERVE_KIDS_MEMORY_MAX_MB=700` to pin the old
  budget.
- A git worktree command that is killed (SIGKILL from the cgroup OOM killer)
  reports the signal and git's stderr. Before, it returned an empty error.
- The snapshot integration harness waited on the wrong signal. It polled the
  worktree file, then called `POST /session/{id}/revert`; that route takes the
  same per-session prompt lock the turn holds, so a turn still finishing got
  `409` (the correct `mapBusy` behaviour) and the nightly reported three
  failures on a healthy server. The driver now waits for `/session/status` to
  report the session idle.
- The provider-boundary harness now names the cause of a boot failure. A stale
  process holding its fixed port made the vendored freeze exit with only
  `ServeError`, which surfaced as "freeze never became healthy"; a preflight
  names the holding pid and command, and a failed arm reports its exit code.
- On macOS the process RSS gauges (`ocserve_rss_bytes`, peak, per-prompt
  deltas) now report the current process through Mach `task_info`; they were
  absent because the read was `/proc`-only. RSS reads go through one seam,
  `ocserve_store::platform::rss_of_pid`. The cgroup partition unit tests no
  longer need `/proc` and the SIGTERM drain test no longer asserts on `/proc`,
  so both run on macOS. Reading another process's RSS on macOS still returns
  nothing (it needs task-port privileges).
- The plugin runtime is resolved to an absolute path and a non-function
  `event.subscribe` argument is rejected synchronously instead of failing
  later at dispatch (`K-PLUGIN-RUNTIME`, `K-V2-EVENT-SUBSCRIBE`).
- The grouped dependency refresh: rolldown 1.5 (the normalizer disables
  minification, fixing a plugin bundle that tripped oxc's minifier loop and
  loaded with no hooks), rusqlite 0.44 / SQLite 3.54, boring 5.7, windows-sys
  0.101 plus the `Win32_System_IO` feature, and the action pins (CodeQL
  4.39.5 as one unit, action-gh-release 3.0.5). The binary size ceiling was
  re-baselined to 74 MB from the measured 72,264,440 bytes.
- The snapshot integration harness now waits for `/session/status` to report the
  session idle before calling `revert` (the turn holds the prompt lock, so the
  old poll-and-revert race got the correct `409 mapBusy`), and the
  provider-boundary harness names a boot failure's holding pid and exit code
  instead of only "freeze never became healthy".

### Changed
- The v1 wire contract now tracks freeze **1.19.6**. The contract is
  structurally unchanged (162 paths, 188 operations, 472 schemas, identical
  sets); the vendored document is the one the freeze serves at `/doc`, which
  omits the SDK's generated `x-codeSamples` decoration (the tag's
  `packages/sdk/openapi.json` is byte-identical to 1.19.5). The release is
  adopted so the server reports and tests against the current freeze. Four
  pipeline defects that only a real bump could expose are fixed:
  prompt extraction asked for a tag without its `v` prefix and *deleted* the
  vendored assets on the resulting 404 (the build stayed green with no system
  prompt); the provider capture baked the build host's temp directory into the
  vendored bash description; the `/global/health` byte-golden was hand-recorded
  and still named the previous version; and the pinned v1 web-UI pack was stale.

### Credits
- The plugin-runtime absolute resolution and synchronous `event.subscribe`
  argument check (PR #100), the config/profile fixes, the gateway timeout
  admission (PR #105), the directory-scoped `fs/read` fix (PR #102), the
  worktree branch creation and stderr reporting (PR #103), and the
  Linux-only cgroup wrapper (PR #104) are [@jrzmurray](https://github.com/jrzmurray)'s,
  merged after review.
- The foreign credential-database reader (PR #107) is
  [@jrzmurray](https://github.com/jrzmurray)'s; review added the blocking-pool
  seam and the hermetic test wiring.

## 0.7.6 - 2026-11-27

### Added (OpenCode v2 compatibility)
- Config discovery now matches v2: `opencode.json` **and** `opencode.jsonc`
  (JSONC commented/trailing-comma safe), the project tree
  (`.opencode/opencode.json(c)` from the root down to the cwd), and the
  canonical v2 keys `providers`, `agents`, `commands`, `permissions`,
  `mcp.servers`, object-form `model` and `experimental.subagent_depth`.
  `PATCH /config` writes an existing `.jsonc` instead of creating a
  shadowed `.json`, and `/api/config` lists both files with their paths.
  `D-V2-CONFIG`.
- With `OCSERVE_V2=1` the model-facing tools are the v2 set: `shell`,
  `subagent`, `patch` (GPT family instead of `edit`+`write`) and
  `websearch`, with the live 2.2.6 schemas. v2 names fold onto the internal
  permission actions. Code Mode, image generation and the flag-gated
  artifact/schedule namespaces are named divergences (`D-V2-CODEMODE`,
  `D-V2-IMAGE-GEN`, `D-V2-FLAG-TOOLS`).

### Fixed
- `GET /api/shell/{id}` (and the spawn response) reports the exit status as
  `exit`, the field the upstream `Shell.Info` schema defines, and leaves it out
  while the shell runs. It was emitted as `exitCode`, so a client that judges
  a shell by `status == "exited" && exit == 0`, such as the opencode remote
  dispatcher, treated every finished bootstrap as failed and rolled back its
  worktree.
- Snapshot capture no longer deadlocks when the candidate list and the source
  repo's `git check-ignore` answer both exceed a pipe buffer. `run_git` writes
  stdin on its own thread while `wait_with_output` drains stdout, so a large
  shadow index cannot wedge `track()` (and with it the turn and every later
  cancel attempt). A failed ignore filter is now fail-closed: the shadow index
  is left untouched instead of treating the error as "nothing is ignored".
- Plugins that load a native `bun-pty` library (such as `opencode-pty`) now
  find it. The normalizer moves the plugin's ESM out of its package tree, so
  the library's relative lookup missed; the plugin host now resolves the
  matching library for the platform from the original package and sets
  `BUN_PTY_LIB` per plugin unless the operator configured it at launch (musl
  hosts prefer the `_musl` builds, as bun-pty does; musl is detected from
  `/proc/self/maps` because the `process.report` check answers "musl" on a
  glibc host under bun 1.3.14, and Windows arm64 uses `rust_pty_arm64.dll`).
- `POST /api/vcs/init` now refuses a directory that does not exist or that
  resolves outside the server working directory and home (400), and caps the
  request body at 8 KiB. Previously it would `git init` any absolute path.
- `POST /api/vcs/init` now initialises the directory named by the
  `location[directory]` query or `x-opencode-directory` header (a body
  `directory` still wins) and no longer requires a request body. Previously a
  scoped call ran `git init` in the server's working directory.
- `GET /api/vcs`, `/api/vcs/status`, `/api/vcs/diff`, `/api/vcs/base` and
  `/api/vcs/branch` now answer for the directory the request names
  (`location[directory]`, `directory`, or `x-opencode-directory`) and echo it
  as `location.directory`, instead of always reporting the server's working
  directory.
- `POST`, `DELETE` and `GET /api/worktree` now act on the project the request
  names instead of the server's working directory. Previously a server started
  outside a git repository answered `WorktreeNotGitError` for every project,
  and one started inside a repository cut worktrees of that repository. The
  directory comes from `location[directory]`, `directory`, an absolute-path
  `projectID`, or the percent-decoded `x-opencode-directory` header, in that
  order; relative values are ignored. Git is also invoked with `--` before
  the worktree path, and a branch starting with `-` is refused, so request
  values cannot be parsed as git options. Closes `D-WORKTREE-PROJECT-SCOPE`.
- The v2 message projection no longer drops data a v2 client needs: a prompt
  admitted through `/api/session/{id}/prompt` shows its text (it was stored as
  a part, so `text` came back empty), and assistant messages keep
  `time.streamed` and `time.completed`, so a finished turn no longer looks
  active.
- A failed tool call now keeps its error state through hooks and reads. A v1
  or v2 `tool.execute.after` hook that replaced the result wrote it to the
  completed-only `output` field of a failed part; it now updates `error`, and
  the v2 hook receives and can mutate `Tool.Error.message` for failed calls.
  Older failed-tool rows that stored the message in `output` are normalized to
  `error` on v1 reads and v2 projections without rewriting storage, and v2
  completed output projects as `content[]` blocks.
- On macOS, creating a file through a symlinked directory inside the project
  (`<base>/link -> /elsewhere`, then `link/sub/f.txt`) made the missing parent
  directories outside the base before refusing the write. `create_within` now
  walks each component from an opened, verified directory handle on macOS, and
  absolute targets on every Unix are rebased onto the canonical base instead of
  running `create_dir_all` on the raw string first (`K-CONTAINMENT`).
  Absolute targets outside the base, or containing `..`, are now refused as
  an escape before anything is created.
- A v2 turn now closes the way upstream does, so a loop-guard ask or a dead
  process cannot leave a session looking busy. `session.execution.*` frames
  carry `sessionID` inside `data` (v2 clients filter on it and dropped the
  events, falling back to their 5 s poll); `execution.failed` uses the flat
  `{type,message}` error shape; a declined permission or loop-guard ask
  (including the post-exec spiral detector) stops the turn with the executed
  results intact and `finish:"stop"` instead of failing the execution; the
  300 s permission auto-reject is gone (upstream waits unbounded);
  `/api/session/active` reports live drains only, and claims orphaned by a
  dead process are closed at boot with a terminal event and released
  (`D-V2-BOOT-CLOSE`).

### Fixed (model catalog)
- The models.dev catalog is now scoped to providers this server can actually
  serve, which cuts resident memory for a typical catalog by roughly two
  thirds to three quarters (`/api/provider` and `/api/model` are unchanged for
  every usable provider; the rest keep a metadata stub so the connect UI still
  lists them). `OCSERVE_MODEL_CATALOG=all` restores the full upstream catalog.
  `D-CATALOG-SCOPE`.
- Fixed two defects the scoping introduced: a provider with a wrong-typed
  field (`"env": null`, a string `name`, an object `api`) used to abort the
  whole document, and the self-heal then deleted the shared catalog — including
  a file pinned with `OPENCODE_MODELS_PATH`. The stub parser is now as tolerant
  as the full parse, a scoped failure falls back to it, and a pinned catalog is
  never deleted.
- Adding, activating or deleting a credential now reloads the provider
  registry, so the provider becomes usable immediately instead of after a
  restart. A provider known only through the credential table also resolves
  its endpoint through the same rule as every other provider; before this it
  listed its models while every prompt answered `no endpoint configured for
  provider …` (a bug that also exists in 0.7.5).
- A plugin whose bundle tripped oxc's minifier loop was silently disabled:
  the normalizer kept rolldown's default minification, whose internal
  `debug_assert!` panics on such a bundle, so the plugin loaded with no hooks
  (it loads fine raw). Minification is now off — it bought nothing for a
  bundle that is never shipped over the wire. Reproduced with
  `opencode-models-discovery@2.0.0`; present on rolldown 1.3.1 and 1.3.2.
- Git now runs in directories the client names (the `location`/`projectID`
  scope), so a repository's own config could execute a program on a
  read-only-looking route: `core.fsmonitor` runs during `git status`, and
  `diff.<driver>.textconv` runs on `git diff --patch` without being suppressed
  by `--no-ext-diff`. Every invocation now passes
  `-c core.fsmonitor=false -c core.hooksPath=/dev/null`, and every diff also
  `--no-textconv`. Both vectors were measured on git 2.54 and each carries a
  planted control.
- Every `git` invocation on the VCS and snapshot routes now has a 30 s
  deadline. The calls share the 16-thread blocking pool, so one `git status`
  against a huge, network-mounted or hostile repository could block a thread
  forever; enough of those removed the pool and stalled every store-backed
  route. A timeout increments `ocserve_vcs_git_errors_total{op}` and returns,
  rather than hanging. `POST /vcs/apply` also gets the repo-config hardening
  (`core.fsmonitor`, `core.hooksPath`, `--no-ext-diff`, `--no-textconv`) it was
  missing.
- The v2 `patch` tool is contained. It wrote with `cwd.join(path)` and no
  verification at all, so `../x`, an absolute path, or a `*** Move to:`
  escaped the project, and `.git/hooks/pre-commit` was writable. Every path now
  goes through the handle-verified containment primitive (now the
  `ocserve-containment` crate, so the tools crate shares the same one as the
  file routes), with `.git` refused outright (`D-PATCH-NO-GIT-DIR`).
- `Shell.Info` now carries the full required shape. #75 renamed `exitCode` to
  `exit` but still omitted `shell`, `file`, `metadata` and `time`, and `list()`
  added `sessionID`, which the closed schema forbids — so a strict client still
  rejected every response. All required keys are emitted and `sessionID` moved
  to a separate accessor the goal loop uses (`D-SHELL-NO-FILE`).
- The tool wrapper no longer prints a spurious error on hosts without
  `/proc`. The guard script wrote `/proc/self/oom_score_adj` under
  `2>/dev/null`, but a shell sets redirections up left to right, so when the
  open itself failed the message was emitted before `2>/dev/null` applied. On
  macOS every tool result therefore began with
  `sh: /proc/self/oom_score_adj: No such file or directory`. The write is now
  guarded by a writability test, which also covers containers that mount
  `/proc` read-only.
- A commit made by another process is now noticed even when this process holds
  no write history. In-memory caches (session bodies, page and list wire
  bytes, search) were keyed by a write epoch that only advanced on our own
  writes, so an import or a second server writing the same database left
  ocserve serving stale reads until restart. A long-lived reader now polls
  `PRAGMA data_version` and advances the epoch on an external commit
  (`ocserve_external_commit_total`).

### Dependencies
- Bumped `boring`/`boring-sys` 5.5.1 -> 5.6.0 (the zen free-tier TLS lane),
  `sha2`, `tokio`, `clap`, `base64`, `hyper`, `serde_json` and the pinned
  GitHub Actions (CodeQL 4.39.4 as one unit, scorecard 2.6.0,
  dependency-review 5.0.1). `url` 2.5.9 carries RUSTSEC-2026-0592.


### Credits
- The v2 turn-lifecycle fixes are [@glanzel](https://github.com/glanzel)'s
  (issue #58, PR #60). Review added the global-aggregate guard on the
  `sessionID` injection, the v2 lifecycle allowlist for the event validator,
  and the corrected `K-PERM` row.
- The catalog-scoping work is [@glanzel](https://github.com/glanzel)'s
  (PR #62). Review added the tolerant stub, the fallback, the
  no-delete-operator-file guard, the reconcile on credential writes, and the
  credential-only endpoint resolution.
- The shadow-snapshot pipe deadlock is [@glanzel](https://github.com/glanzel)'s
  (issue #77, PR #78). Review verified both negative controls by reverting to
  write-then-read (the 15 s timeout reproduces) and re-ran the suite on the
  build host.
- The commit-attribution split is [@jrzmurray](https://github.com/jrzmurray)'s
  (PR #69, landed as #79). Review added the epoch-cap overflow test, whose
  first version was non-discriminating and was rewritten until the planted bug
  reddened it.
- The bun-pty resolver (PR #74) came from the same contributor; review found
  two platform bugs by running it against the real package rather than the
  synthetic fixture.

- The macOS portability work is [@jrzmurray](https://github.com/jrzmurray)'s
  (PR #71). Their note on the redirect order was right and review fixed it at
  the source: the wrapper guards the `oom_score_adj` write with a writability
  test instead of relying on `2>/dev/null`. The `url` RUSTSEC bump is theirs
  too.
- The directory-scoped VCS and worktree routes are
  [@jrzmurray](https://github.com/jrzmurray)'s (PRs #64/#65/#66). Review added
  the git repo-config hardening those routes make reachable
  (`core.fsmonitor`, `core.hooksPath`, `--no-textconv`) and bounded the
  `vcs/init` body.

## 0.7.5 - 2026-11-18

### Fixed
- Image attachments now reach the provider in the shape it accepts. The
  encoder emitted the AI SDK's UI file part (`{type:"file", url, mediaType}`)
  instead of the wire part the pinned openai-compatible SDK derives, so every
  image turn failed with the gateway's "file content parts are not supported
  here; send the image as an image_url part". Images now go out as
  `image_url`, PDFs as `file.file_data`, audio as `input_audio`, and other
  `text/*` files as decoded text; a type the provider cannot encode becomes
  the same explanatory text upstream uses for a missing modality instead of
  failing the turn. An image-only turn also stayed an empty string because the
  array predicate looked for `type == "file"`.

## 0.7.4 - 2026-11-17

### Fixed
- Failed tool calls now persist the frozen `ToolStateError` shape
  (`{status, input, error, time}`). They previously carried the *completed*
  shape (`output`/`title`/`metadata` under `status:"error"`), which violates the
  contract's `additionalProperties:false` union on every failure, and the
  history rebuild read only `state.output`, so the model saw an empty tool
  result on later turns. Fixed in the tool loop, the question tool and
  `POST /session/{id}/shell`. Found by the event oracle before this release.
- Provider endpoints derive from the models catalog again. A six-provider
  whitelist had replaced the catalog fallback, so 286 OpenAI-compatible
  providers with a URL and live models stopped resolving and `/api/model`
  returned nothing for providers `/api/provider` still listed. The resolver is
  now `config baseURL -> catalog api when the catalog's npm is OpenAI-shaped ->
  two documented overrides (openai, mistral)`, and both v2 metadata routes
  share one readiness predicate so they cannot disagree. Anthropic-shaped
  providers no longer resolve, which fixes an existing wrong-dialect request
  path. Thanks to @jrzmurray for the Mistral endpoint request.
- OpenCode data paths honour `XDG_DATA_HOME`. The loader and config watcher
  hardcoded `$HOME/.local/share/opencode`, so a user with XDG set lost every
  provider key silently. Thanks to @jrzmurray.
- V2 permission replies accept both frozen body keys: 1.19.5 declares
  `{reply}` and 2.2.5 declares `{decision}`, and the 1.19.5 v2 SDK sends
  `{reply}` to the same URL. 0.7.3 required `{reply}` on that route, so the
  2.2.5 v2 SDK's `{decision}` got a 400; either key is now accepted, with
  `decision` preferred when both are present (`D-V2-PERM-REPLY-BODY`).
- The v2 prompt decoder accepts the 1.19.5 nested body
  `{prompt: {text, files, agents}, delivery, resume}` as well as the flat 2.2.5
  shape. 0.7.3 required the flat form, so a 1.19.5 v2 SDK prompt got a 400 on a
  body its own contract declares valid (`D-V2-PROMPT-BODY`).
- Interrupting a turn now settles its pending permission and question asks
  immediately instead of leaving the client waiting out the 300 s ask timeout.
  Each ask is settled exactly once, and the form scan runs on the blocking
  pool. Thanks to @glanzel (#49).
- Under `OCSERVE_V2=1` the question tool serves both ask surfaces: the 2.2.5
  form service and the 1.19.5-style `question.asked` event, and an answer on
  either surface settles both. Recorded as `D-V2-ASK-DUAL`.
  Thanks to @glanzel (#48).

## 0.7.3 - 2026-11-14

### Fixed
- Permission requests now serialize in the correct v1 or v2 shape at each API
  boundary, even when both API families share the same pending request. V2
  permission creation also rejects fields and values outside the frozen
  request schema before storing them.
  Thanks to @jrzmurray (#40).
- V2 interrupts now cancel registered provider drains and report whether a
  turn was interrupted. Drain capacity and reservation waiters are bounded;
  session deletion fences new work and waits for admitted turns before removing
  session rows. The delete-side wait is bounded by
  `OCSERVE_DRAIN_CANCEL_SECS` (default 30 s) so a drain stuck past the provider
  watchdog cannot hold a deletion fence indefinitely. Admission checks run on
  the blocking pool, not on a tokio worker.
  Thanks to @jrzmurray (#41).
- Session deletion also cancels pending goal reviews and prevents a reviewer
  from registering a continuation driver after the delete fence opens. A review
  deferred at the reviewer cap is retried with backoff instead of being dropped,
  and pauses the goal with a visible reason if capacity never frees.
  Thanks to @jrzmurray (#42).

## 0.7.2 - 2026-11-12

Paseo v2 launcher compatibility, and the query-parameter class that surfaced
while verifying it: on four endpoints a client could send a documented
parameter and silently get unfiltered or unpaginated data. Two of those were
live in the shipped clients.

### Added
- `CONTRIBUTORS.md` and a documented credit policy in `CONTRIBUTING.md`:
  commits keep their author, joint work carries `Co-authored-by`, and the
  changelog and release notes name the reporter or author by GitHub handle.
- Issue and pull-request templates that ask for the two things that make a
  report actionable here: the version, and whether upstream behaves
  differently.

### Security
- **`?base=` can no longer reach `git diff` as an option.** The v2 diff route
  passed the query value straight through as a positional ref, so
  `base=--output=/path` made the server write an attacker-chosen file and
  `base=--ext-diff` re-enabled a repository's external diff driver (command
  execution where one is configured). The value must now look like a ref and is
  resolved with `git rev-parse --verify --end-of-options`; both `git diff`
  calls also pass `--end-of-options`.

### Credits
- Paseo integration gaps reported by [@glanzel](https://github.com/glanzel)
  (issue #33) with the fix branch in #34. The message-list cursor commit
  includes the heap diagnosis that made the bug findable.
- `options.apiKey` being ignored was reported by
  [@tungmv](https://github.com/tungmv) (issue #28).

### Fixed
- **A malformed stored message could brick boot.** The v20 `msg.v2_type`
  generated column called `json_extract` unguarded, and SQLite raises (rather
  than returning NULL) on invalid JSON, so one bad imported row aborted the
  index build and made every subsequent start fail. The expression is now
  guarded with `json_valid` and classifies a malformed row as its role.
- **The pre-migration snapshot now actually runs.** It lived in
  `Writer::spawn`, but `serve` migrates in `boot_checks` before the writer
  exists, so the writer saw an already-current database and skipped the
  backup — the safety net never fired for the migration it exists for. It is
  now taken inside `migrate`, which covers boot checks, the writer, the
  importer and tests.
- **Every declared query parameter on the message and session lists is read.**
  The v2 message list accepted `?cursor=` and passed `None` down, so each page
  returned the same first window with the same `next` cursor; a client walking
  that chain grew to a 3.4 GB heap. Paging now advances, and the same route's
  other three parameters work too: `order` (asc/desc, carried inside the
  cursor), `type` (filtered in SQL before the limit, so a filtered page is
  still full), and `previous` (emitted alongside `next`, as the reference
  does). `cursor` with `order` is a 400 `InvalidCursorError`, an unknown
  anchor id is an empty page, and an invalid `limit`/`order`/`type` is the
  reference's own `InvalidRequestError` wording.
- **The v2 session list honours its filters.** `?parentID=null` — the exact
  call the shipped v2 web UI and TUI make to list root sessions — was treated
  as the literal string `"null"` and returned ZERO sessions. It now means root
  sessions. `archived`, `project`, `subpath`, `id` and a real cursor also
  work; `PATCH /api/session {archived}` sets and clears the archive state.
- **The v1 `/experimental/session` list pages.** `cursor`, `start`, `roots`
  and `archived` were accepted and ignored, so older history was unreachable
  through the offset-style cursor the endpoint advertises. It now applies the
  reference's `time_updated` window and emits `x-next-cursor`.
- **A failed plugin sidecar spawn is not retried forever.** A host without a
  working `bun`/`node` re-materialized the host files and attempted a spawn
  every config poll (2 s). The failure is now recorded once
  (`ocserve_plugin_spawn_total{result}`) and discovery is disabled until
  restart; the discovery pass is also bounded to 10 s so it cannot stall
  config hot-reload.
- **Plugin discovery happens off the request path.** `GET /api/plugin` did
  synchronous directory scans and could spawn the plugin sidecar while a
  launcher polled it every ~50 ms; discovery now runs on the config poller and
  the route is a pure read.
- **Two loader tests were reading the developer's real config.** With the
  config directory as an env input, they asserted an exact plugin list against
  whatever happened to be installed on the machine.

### Added
- **opencode v2 launcher compatibility (Paseo).** The config directory now
  follows upstream (`OPENCODE_CONFIG_DIR` → `XDG_CONFIG_HOME/opencode` →
  `~/.config/opencode`), plugin packages under `plugin/`/`plugins/` are
  auto-discovered at boot and on inventory polls (so a launcher that
  provisions a bridge after boot is picked up without a restart), and
  `GET /api/plugin` serves the contract's `Plugin.Info` (`source`, `features`,
  `state.status`) instead of a private `state:"loaded"` string. v2
  `ctx.tool.transform` is now real: the editor runs, tools are advertised
  with their JSON Schema and execute through the sidecar (`D-V2-TOOL-EDITOR`
  closed).

### Fixed
- **Launcher-injected plugin config is read.** `OPENCODE_CONFIG` and
  `OPENCODE_CONFIG_CONTENT` were documented upstream flags but never read, so
  Paseo's bridge — a `plugin` tuple inside `OPENCODE_CONFIG_CONTENT` —
  silently produced zero plugins and its `tool`/`shell.env` hooks were
  missing. Both channels now layer last (content wins for scalars, plugin
  declarations accumulate), `file://` plugin URLs
  and plugin directories resolve, and the v2 `plugins: [{package, options}]`
  form loads with `options ?? {}`. Malformed injected JSON fails boot loudly;
  the value is never logged (it carries launcher tokens).

## 0.7.1 - 2026-11-10

### Added
- **Saved permissions are real state.** `GET /api/permission/saved` returned an
  empty array and the PATCH/DELETE routes were 204 no-ops, while the shipped web
  UI lists, edits and removes them. Backed now by schema v19 `permission_saved`
  (project-scoped, unique on action + resource) with the reference's semantics:
  idempotent save, partial update, 404 for a missing id, conflict on a
  duplicate, and a bare delete that does not 404. An "always" reply writes the
  project row as well as the session grant.
- `scripts/remote-build.sh` offloads cargo to a builder host, because the
  development box's `target/` reached 912 GB on a snapshot-pinned filesystem
  and failed with ENOSPC more often than with compiler errors.

### Changed
- Dev builds default to a target dir OUTSIDE the snapshotted subvolume
  (`scripts/remote-build.sh` now uses `/var/tmp/ocserve-build`): on btrfs with
  snapper, deleting a 100 GB `target/` frees nothing while an hourly snapshot
  still references the extents.
- The nightly media corpus gate now tests what it claims to (attachment
  ENCODING, with the corpus's own modalities) and the zen free-tier gate
  reports a spent anonymous pool as a CONDITION rather than a wire
  regression, while a plain 429, an auth failure and a stream stall remain
  hard failures.
- Dependency updates: rolldown 1.3.x, boring 5.4, brotli 9.1.1, toml 1.2.1,
  rustix 1.1.6, flate2 1.1.11, similar 3.2.1. `boring` needed its requirement
  raised, not only the lock.
- CI actions: `setup-rust-toolchain` v2.0.1 (13 uses) and `upload-artifact`
  v7.0.2 (5 uses), each pin verified against its upstream tag.

### Fixed
- **Scheduled wake-ups never fired.** The v2 `experimental.schedule.*` routes
  shipped as storage only: create/list/get/pause/resume/delete worked, and no
  runner existed, so a wake-up set in the web UI silently did nothing. A
  runner now polls the due index every second (bounded by the nearest slot),
  admits a deterministic `msg_<id>_<run>` steer prompt carrying
  `metadata.schedule`, and records the reference's own state
  (`lastFiredAt`, `lastOutcome`, `runCount`, `nextDueAt`). `every` keeps its
  phase and skips missed slots, `cron` evaluates through an in-tree minute
  walker, `in`/`at` are one-shots, `ends.times|after|at` bound the run, a
  firing over 60 s late is marked `late`, a still-pending previous wake is
  skipped and re-woken, and a failed turn backs off five minutes instead of
  retrying every tick. Schema v18 adds the bookkeeping columns. Conditions
  (`if`/`until`) are stored but not evaluated (`D-SCHEDULE-CHECK`).
- **Five v2 operation families were bound from the contract, not the reference**
  (2.2.5). A live differential found each was plausible-but-wrong:
  `experimental.schedule` create REQUIRED a `type` key that upstream's untagged
  `{in|at|every|cron}` input does not have, so every valid client payload was
  rejected; `artifact` ids are branded by PREFIX only and PATCH decodes its
  body before the id lookup and feature gate; `debug.heap-dump` answered a 500
  where the contract requires a 200 (`path`, `pid`, five `memory` counters,
  no extra keys); the artifacts family refused every call even with
  `experimental.artifacts` on; `voice/session` transport is the discriminated
  `VoiceTransportInput` union and its refusal is the provider's own; and
  `client-mcp` GET answers a BARE 400 when a name is present (only the token
  route carries the tagged refusal). `fs/watch` now resolves inside the session
  location, so an existing file outside it is `FileNotFoundError`.
  The 27 vectors are committed in `pair-v2-check` (55 total) with the feature
  flags enabled in both temp HOMEs.
- **A model with unknown capabilities is text-only.** An image sent to such a
  model is now replaced with the explanatory text part (upstream's
  `unsupportedParts`) instead of forwarded for the provider to reject;
  config-declared models derive capabilities from `modalities`. A
  `text/plain` data-URL attachment is expanded AT INGEST into the synthetic
  Read-call line plus its body, and a turn with multiple parts is emitted as a
  content ARRAY in part order rather than one concatenated string — capdiff
  showed the merged form changed the prompt the model reads.
- **A provider's `options.apiKey` was never used as the credential** (issue
  #28), so every config-declared provider reached the upstream with an empty
  bearer token. Auth layering now falls back config-first; the 2.x
  `credential` table is a third source.
- **The embedded commit stamp was one build behind** after a commit (HEAD is a
  symbolic ref), and the offload path reported a foreign tree dirty. Both
  fixed; the offload passes the LOCAL sha and dirty flag.

- **The workspace picker accepted adapters the reference does not have.** `local`
  and `directory` were treated as aliases of `worktree`, so a client could get a
  `wrk_` id for a workspace that would never exist. The route now enforces the
  probed rules: `worktree` is the only adapter, and it requires a git project,
  each with the reference's own `WorkspaceCreateError` wording.

- **The `/sync/*` routes answered undecodable bodies.** `POST /sync/replay` and
  `POST /sync/steal` returned the literal `true`; `POST /sync/history` returned
  `{data:[]}`. The contract wants `{sessionID}` and an array of
  `{id,aggregate_id,seq,type,data}` respectively. Replay now validates
  `{directory, events[]}` and appends the events; steal validates the `ses`
  brand; history takes the per-aggregate watermark map and honours it. Caught
  by `pair-check`'s spec validation, which had been reporting three violations
  nobody read.
- **A wrong POST body was invisible to the shape oracle.** `POST
  /experimental/workspace` answered `{id,type}` where the contract requires
  `{id,type,name,projectID,timeUsed}` and forbids extra keys; `spec-validate`
  only walked GETs, so every gate stayed green. The validator now walks
  parameterless POSTs, with a `--selftest` that fails on a body missing
  required keys, wired into the guard suite. `DELETE /experimental/workspace/{id}`
  also decodes the `wrk_` brand first (`nope` is a 400 `Params` error, as the
  reference does) and answers 200 instead of a blanket 204. Create reports
  `directory: null`, because the route creates nothing and a path it never made
  is an answer a client would trust and then fail on.

### Security
- **RUSTSEC-2026-0459 / CVE-2026-119375** (SQLite before 3.54.0 could return
  uninitialised page-cache memory when a database and a sibling `-wal` file
  disagree on page size). The old `libsqlite3-sys` was pulled by `r2d2` and
  `r2d2_sqlite`, both declared in `ocserve-store` and imported nowhere;
  removing the two unused declarations let rusqlite 0.41 resolve
  libsqlite3-sys 0.39.1 (SQLite 3.54.1).

## 0.7.0

Both API surfaces moved to the current upstream releases: the v1 freeze to
**1.19.5**, the v2 contract to **2.2.5**. Everything below is in this release.


### Added
- **Attachments reach the provider.** A user turn with an image or PDF was
  stored and then silently flattened to text at the provider boundary: the
  model never saw the picture and nothing reported it. User `file` parts now
  encode as OpenAI content parts (`{type:"file", url, mediaType, filename}`)
  exactly where upstream's AI-SDK conversion does, with `text/plain` and
  directory files still dropped as upstream drops them. A turn with no media
  stays a plain string, so text-only provider bytes are unchanged.
  `GET /api/experimental/media/{hash}` serves content-addressed attachments.
  The gate is a corpus differential over every file part in a real database
  (decoded from blobs exactly as production does), with a planted
  encoder-drop control proven red.
- **Scheduled session wake-ups** (v2 `experimental.schedule.*`, schema v16):
  create/list/get/pause/resume/delete, with due times computed for `in`,
  `at` and `every` specs. Gated on `experimental.schedules` in config with
  the reference's own `ForbiddenError` when off. A `cron` spec is stored
  without a due time (`D-SCHEDULE-CRON`) rather than guessed at.
- A v2 UI pack now implies the v2 runtime: `OCSERVE_UI_PACK=v2` (or `2.x`)
  turns the `/api/*` surface on when `OCSERVE_V2` is unset, because the 2.2.5
  app calls those routes on boot. An explicit `OCSERVE_V2=0` still wins.

### Changed
- The v2 plugin `ctx` domains `vcs`, `worktree`, `websearch` and `generate` are
  now bound to the routes ocserve already serves; they were honest throwing
  proxies even though every verb worked, which told a plugin a present
  capability was absent (the same class fixed earlier for model, provider and
  agent). Their `transform`/`reload` editors stay recorded-but-inert with a
  named row, because replacing the git/worktree/search provider is not a
  route. Unknown verbs on any bridged domain still throw a NAMED error rather
  than an undefined-function TypeError.
- **The v1 freeze moved to upstream 1.19.5** (from 1.18.31), adopted through the
  `bump.sh v1` pipeline rather than by hand. The wire contract is unchanged:
  188 operations over the same 162 paths, two schema descriptions, one additive
  `reasoning_options` property, and identical tool/prompt text for everything
  the server sends. The measurable deltas were the composite user-agent's
  runtime segment and provider header routing (below), both caught by capdiff's
  header oracle, not by any shape gate.
- The web-UI pack, ARITY rules table, prompt assets and provider tool capture
  were re-extracted from 1.19.5 and are now slot-named (`v1.*`), so the six
  `ocserve-ui-v1-*` shard crates keep their names across bumps.
- The bash tool's description template and its command section were the last
  hand-vendored prompt files; `extract-prompts.sh` now derives both from the
  pinned tag (`tool/shell/shell.txt` plus the `bashCommandSection` TS literal),
  so they cannot silently go stale on the next bump.

### Fixed
- **v2-only routes now serve the exact contract envelope (nightly gate).**
  The nightly `spec-validate` caught `VIOL /api/experimental/usage/limits
  [location] Additional properties are not allowed ('project' was unexpected)`.
  Root cause was the D-V2-UNION envelope applied where no union is needed: the
  `{directory, project}` location shape exists because a single port serves
  both client families, but routes ABSENT from the frozen 1.18.31 contract have
  no v1 caller at all. All 41 v2-only handlers now use `api_location_ref`
  (`{directory}` only, the contract's `Location.PublicRef`), and the eight
  allowlist entries that had been papering over the extra member were removed
  rather than kept. Shared routes keep the union. Verified: spec-validate-v2
  36 checked / 0 violations (was 36/1), pair-v2 0 divergences, 847 tests.

  - The non-persisted goal reminder (upstream `goal.ts:219-231`) was compiled
    into the binary and never used, so an overnight goal lost its objective as
    soon as a compaction dropped the kickoff from the filtered history. It is
    now spliced before the tail on a user turn when the objective is not in
    view, and it is never persisted.
  - A FAILED continuation was logged and retried: the reviewer ran again, said
    `continue`, and the same failure repeated once per cycle with a provider
    call each time. A failed goal turn now pauses with the reason.
  - `ocserve_goal_total{event}` counts armed/paused/complete/turn_failed, and
    `ocserve doctor` prints the loop switch and every ACTIVE goal (session,
    rounds, objective) so "the loop is doing nothing" is visible without SQL.
- **Goal-loop reliability review findings (2026-11-05).** Six defects found by
  a production-reliability review, all fixed and covered:
  - The reviewer ran against a synthetic session id, so the history loader
    found nothing and the judge could only guess. It now runs against the real
    session (`persist_user:false` + `transient` keep it out of history).
  - Goal writes computed `seq` as a per-session `MAX(seq)+1` into the GLOBAL
    event primary key with `INSERT OR REPLACE`, so arming a goal on one session
    could delete another session's event. Both writes are gone: nothing read
    the row, and its type was not in the frozen Event union.
  - Continuations were untracked spawns: `/abort`, session delete and
    `/goal pause|clear` did not stop the loop, which re-spawned after each
    turn. A tracked driver per session now re-checks the goal id and status
    before every turn, and is cancelled by all four paths.
  - The idle hook awaited the reviewer, so `/message` and `/prompt_async` on a
    goal session waited for a second full model call. It is now fire-and-forget
    with one pending review per session (overlapping wakes could double rounds).
  - A kickoff that could not acquire the session lock or build its context left
    an ACTIVE goal with no driver; it now pauses with the reason.
  - The v2 drain never fired the idle hook, so a goal armed through the v2
    command route could never be reviewed.
  Goal state changes are now announced on the live bus as `session.updated`
  with an additive `goal` member (the frozen union has no goal event type).
  The unreachable 30-minute wait timer was NOT implemented: the shell registry
  carries no session id, so the judge is never told about a running shell;
  recorded as `D-GOAL-NO-BACKGROUND-SHELLS` rather than shipping dead code.
- **`/goal` was unreachable from every real client.** The built-in entry is
  advertised with `template: ""` because the v1 `Command` schema requires the
  field, but the dispatcher tested `template.is_none()`. That predicate is true
  only for the empty command list used by the old fixture, so in production a
  `/goal <objective>` fell through to template expansion, produced an EMPTY
  prompt, and failed the model call; zero goal rows were ever written. The
  predicate is now "missing OR empty", a user command of the same name still
  wins, and the v2 command path matches the built-in by name before its
  template lookup (it previously bailed `command disappeared`). The v1
  response is now a real `SessionV1.WithParts`: the kickoff turn runs inside
  the request and its assistant message is returned, instead of a goal-state
  object masquerading as `info` with an empty `parts` array. Control words
  (`pause`/`resume`/`clear`) persist a short assistant notice and return the
  goal state under `goal`. The command payload's `model` is honored by the
  kickoff, and the post-kickoff review is fired in the background so the
  request does not wait on a second completion.
- **CI: the musl build broke on a `cargo-zigbuild` regression.** 0.24.1 ships a
  cmake toolchain whose ASM compiler points at the 0.24.0 wrapper path, which
  does not exist in a fresh cache, so BoringSSL's `enable_language(ASM)` failed.
  Pinned to 0.24.0 in both `ci.yml` and `release.yml` with the reason recorded;
  unpin only after a newer release builds BoringSSL for musl.
- **CI: rule 58 flagged its own test knobs on macOS.** The media corpus gate
  read `OCSERVE_MEDIA_DB`/`OCSERVE_MEDIA_PLANT` from `src/`, and the guard's
  allowlist branch was itself broken (it flagged any env read on the same line
  as a listed name). The gate now lives in `tests/media_corpus.rs` where a
  test-only reader belongs, so the allowlist entries were removed rather than
  widened.
- **Transient generation sent an empty prompt.** Every caller of the
  transient executor (`/api/experimental/generate`, `generate/text`,
  `generate/decisions` and the goal reviewer) set `skip_history`, and with no
  prelude the model received a user message with an empty string: the
  instruction was never sent. Fixed for both shapes (skip-history and a
  history run with `persist_user: false`), which also un-hid the reviewer.
- **Synthetic text parts lost their metadata.** A goal continuation is tagged
  `{source:"goal", goalID}` on the PART (`TextPart.metadata`, per the 1.19.5
  contract); persistence dropped it, so the stall detector and any timeline
  saw an ordinary user message.
- **Config-declared providers could not authenticate** ([issue #28]): the API
  key was read only from the auth layer, so a key in `opencode.json` reached
  the provider as a bare `Bearer `. Three sources are now honoured in upstream's
  order: `{env:VAR}`/`{file:path}` substitution on the raw config text, the
  provider's config `options.apiKey`, and the credential table. A config
  provider resolving to an empty key logs a warning naming it.
- `switchModel` (v2) decoded `model` as a string while both contracts and the
  2.x client send `{id, providerID, variant?}`; the reasoning variant was then
  persisted as `"default"` on every switch and never applied. The object form
  is decoded, the variant is stored, and `model.variants[variant]` now reaches
  the provider request.
- 65 handler-level `OCSERVE_V2` checks are gone; the generated v2-only table is
  the single authority. Five of those handlers were operations that exist in
  the v1 contract too, so they returned `SessionNotFoundError` on a server with
  the flag unset.
- The composite user-agent is sent to every provider, not only the Zen lane,
  and session headers follow upstream's provider-family split
  (`x-opencode-session` for opencode providers, `x-session-affinity` +
  `X-Session-Id` otherwise).
- A revert test created its session with the repository as the worktree, so
  `unrevert` ran the snapshot engine's `checkout-index` over the checkout and
  silently discarded uncommitted changes. It now pins a temp directory, and
  **guard 68** requires the query-parameter form that actually sets it.

[issue #28]: https://github.com/Reliary/ocserve/issues/28

### Fixed
- **Credential rename and delete were no-ops.** `PATCH /api/credential/{id}` and
  `DELETE /api/credential/{id}` returned 204 without touching the store, so a
  client renaming a credential saw success and no change. Both now edit the
  `credential` table with the reference's exact status and error bodies
  (missing `label` is the tagged `Payload` error; an unknown id is still a 204
  no-op, as the 2.0.28 server does). `POST /api/integration/{id}/connect/key`
  also answers the known/unknown split instead of a blanket 204.

### Changed
- The README documents `cargo install ocserve` as a first-class install path
  (it was still calling crates.io stale), names the build prerequisites, and
  lists every published target.
- Every `D-*` divergence now has one row in a single ledger (`PLAN.md` §18),
  and `scripts/check-docs.py` fails a token used in source but not declared
  there.
- The CLI description and module header listed a `bench` subcommand that no
  longer exists; they now name the real set.

## 0.6.10

### Fixed
- **The JSON fast path could emit output it could not parse.** `compact_splice`
  (the zero-parse passthrough used for every stored `info`/`inline` row)
  promised "accepted output is valid JSON" and seven inputs broke that promise
  while returning success: raw C0 bytes in a value or key, VT/FF accepted as
  whitespace (`char::is_ascii_whitespace` is Rust's set, not JSON's), illegal
  escapes copied through, a container closing in the wrong phase (`{"a":}`,
  `{"a"`), a nested trailing comma (`[1,]`), and serde_json's reserved
  `$serde_json::private::Number` key. Every case now refuses and falls back to
  the DOM path, so behaviour on real payloads is unchanged. Found by the
  nightly fuzz job, which had been running with a different serde_json feature
  set than production.
- The fuzz workspace now resolves `serde_json` exactly as the shipped server
  does (`preserve_order` plus the transitively enabled `arbitrary_precision`),
  and the corpus is seeded from `fuzz/seeds/` so regression shapes cannot fall
  out of rotation (**guard 59**, with planted controls).

### Changed
- Dependency bumps: sha2 0.11 and parking_lot 0.13 required source changes
  (digest output no longer implements `LowerHex`, so hashes are hex-encoded
  explicitly; `const_mutex` was removed because `Mutex::new` is const), plus
  hyper 1.12, serde_json 1.0.154, toml 1.1, libc 0.2.191, rolldown 1.2.15,
  base64 0.23, brotli 9 and similar 3.
- CI actions: setup-rust-toolchain v2.0.0 (its `CARGO_BUILD_WARNINGS=deny`
  default is relaxed only on the musl leg, where a benign BoringSSL linker-path
  warning is not a defect), download-artifact v8.0.2, scorecard-action v2.5.0,
  and codeql-action v4.39.1 for init, analyze and upload-sarif together.

## 0.6.9

### Fixed
- **`cargo install ocserve` was stuck on 0.3.1.** `ocserve-http` embedded both
  pinned web-UI packs (35.8 MB), and crates.io caps a single `.crate` at
  10 MiB, so no version after 0.3.1 could be published. The packs are now
  split at zstd frame boundaries into six `ocserve-ui-*` crates (v1 in two
  parts, v2 in four); the index stays in `ocserve-http` and the loader maps
  absolute frame offsets across the parts. Nothing is dropped and the binary
  is unchanged: the installed product is the same one the release tarball
  ships. Largest part is 69.6% of the cap.
- The publish workflow no longer keeps a hand-written crate list: it asks
  `scripts/check-publish-order.py --order` (derived from `Cargo.toml`), so a
  new crate cannot be forgotten or mis-ordered. It also fails closed now: only
  "already published" is tolerated, while any other failure stops the chain
  instead of leaving a crate unpublished and every dependent broken. New
  crates hit crates.io's 5-per-10-minutes limit, so the job waits and retries.
- `CRATE_PAYLOAD_LIMIT_BYTES` is back to the real 10 MiB. It had been set to
  64 MiB on the belief that the size increase was granted; the registry API
  reports `max_upload_size: null`, so the guard was validating an aspiration
  and publish would have failed at `ocserve-http` after uploading ten crates.
- The size-increase request document now reflects that it was sent (2026-10-20)
  rather than "draft, not sent", with current figures. The request is no longer
  on the critical path.

## 0.6.8

### Fixed
- **Free-tier models returned 429 for every request.** Two gates, both fixed.
  The transport gate now fingerprints the TLS stack: the same body and headers
  that opencode sends pass from Bun's BoringSSL and are rejected from rustls,
  OpenSSL and curl (verified with a 5-stack replay), so opencode.ai goes
  through a BoringSSL-backed lane while other providers keep rustls
  (`D-ZEN-TLS`). The request gate also tightened: a short system prompt or a
  small hand-built tool array is rejected, while the real production prompt
  (~10 KB base + env + skills) and the real advertised tool set pass. The
  nightly live trio now sends exactly what the server sends, so the gate
  cannot silently drift again.
- **A final chunk carrying both content and `finish_reason` lost the text.**
  opencode's free tier sends `{"finish_reason":"stop","delta":{"content":"…"}}`
  in one chunk; the parser returned Done and dropped the content, so the turn
  completed with `finish=stop` and an empty reply. Content and terminal events
  are now emitted in order from one payload.
- **A spent opencode free allowance failed silently.** Three consecutive
  attempts on 2026-10-25 died with the raw provider body (429
  `FreeUsageLimitError`) and only a log line; the client showed nothing
  actionable and the user retried blindly. It is now classified as terminal
  and surfaced with upstream's exact upsell ("Free usage exceeded, subscribe
  to Go") as a typed `APIError{statusCode:429,isRetryable:false}`, plus
  `ocserve_zen_freetier_total{result="usage_limit"}`. The keyless/free tier is
  not free at scale: the allowance is shared and finite.
- **Retired models were still listed.** The served model map included every
  catalog entry, so `opencode` showed 46 models, 37 of them `deprecated`
  (upstream shows 9). Freeze deletes `status:"deprecated"` and, unless
  `OPENCODE_ENABLE_EXPERIMENTAL_MODELS` is set, `status:"alpha"`
  (`provider.ts:1744-1745`); ocserve now does the same in `build_providers`
  and when picking the effective default, so the picker and the default agree.

### Added
- `ocserve import --session <id>` (repeatable) and `--force` are now reachable
  from the CLI, matching the documented behaviour: adopt named sessions into a
  data dir that already has history (the search trigger is kept, transactions
  stay short, so a running server is safe), refuse a session that is already
  present unless `--force`, and require `--force` to name at least one
  session so a destructive import is never implicit. Session task lists are
  adopted too.
- `ocserve import --bulk` gives a populated data dir the fast index path while
  the server is stopped. Before this, stopping the server changed nothing: the
  strategy was chosen from the target's contents (`existing == 0`), so an
  existing data dir always took the per-row trigger path. `--bulk` drops the
  trigger, streams the parts and rebuilds the index once; on the measured
  5,722-part session that was 26-32 s versus 40-47 s incremental (warm), and
  the warning states that a server must not be writing.
- A live import above 10,000 source parts is refused before writing anything
  unless `--allow-slow-live` or `--bulk`: per-row indexing was measured at
  ~140 parts/s on a small populated target, and a 21k-message / 80k-part
  adoption exceeded 15 minutes with no progress output.
- `--force` snapshots the target with `VACUUM INTO` before deleting anything,
  and applies in every mode (a bulk re-import used to bypass the gate and let
  `INSERT OR REPLACE` cascade the old session away).
- The bulk index rebuild and trigger recreation are one transaction, and the
  parity stamp records `count(part_search)`; the boot gate now compares the
  index to the rows, so a row committed during the old gap is repaired instead
  of being recorded as healthy.
- The external-commit watcher survives a backup restore (per-path state keyed
  by device+inode, reopen on replacement), runs on the blocking pool, and
  counts poll failures.
- The bounded prompt load is conservative whenever ANY compaction row exists:
  an unfinished imported summary reorders history under the full filter, so a
  suffix is only used when the session has no compaction rows or the boundary
  resolves exactly.
- Source parts are size-checked before the target is created, and source paths
  are URI-encoded (`#`/`?`/`%` no longer open a different file).
- Nullable upstream columns no longer abort the import. `session.path` is
  nullable in the opencode schema; reading it as a `String` failed the whole
  import with `Invalid column type Null` on a real row.
- `ocserve doctor --env` and `ocserve env-reference` expose every `OCSERVE_*`
  variable with its default and accepted values. `docs/ENVIRONMENT.md` is
  generated from that contract, and guard rule 58 fails the build if a runtime
  read is undocumented or the committed reference is stale.
- The server notices commits made by another process into its data dir
  (`PRAGMA data_version` on one long-lived reader, folded into the write epoch
  by the 15 s sampler), so an importer's rows cannot leave the list, page or
  search caches stale.

### Changed
- **Prompt history is read as a proven suffix instead of the whole session.** A
  56k-message session stores ~85 MB of parts while the 8 MB history budget keeps
  only the tail. `prompt_window` proposes a `seq` suffix mirroring
  `filter_compacted`'s stop condition; `load_prompt_history` accepts it only when
  the exact byte trim proves it, or the compaction boundary sits at its start.
  Every other shape falls back to the full load. Interleaved, warm-up discarded:
  deep session 4.6-5.2 s -> 1.45-1.59 s, compacted session 117 ms -> 22 ms, a
  dense mid-size session 2.89 s -> 2.56 s; emitted provider messages are
  byte-identical in every case. Kill switch
  `OCSERVE_PROMPT_HISTORY_UNBOUNDED=1`; metric
  `ocserve_prompt_history_load_total{mode}`; guard rule 57.
- **Prefix-cache changes are observable.**
  `ocserve_provider_prefix_changed_total{part="system"|"tools"}` counts
  per-session changes of the system prompt and tool-schema array between
  requests, so a silent KV-prefix invalidation is visible instead of merely
  expensive.
- The per-tool-call permission path no longer re-parses the 26 KB provider tool
  schema JSON to answer "is this a builtin" (`ocserve_tools::is_builtin`).

### Fixed (review pass)
- **The server hung under `memory.high`.** `main/memory.high=512M` throttled the
  single server process into direct reclaim it could never satisfy (no swap,
  almost all anon): on 2026-10-24 it sat at 601 MiB with 325,225 high events,
  four threads parked in `mem_cgroup_handle_over_high`, and served nothing for
  over an hour while the unit stayed `active`. `main` no longer gets
  `memory.high`; the parent `MemoryHigh=960M` still throttles, `max` is the
  backstop. Regression test pins the absence.
- `--version` now reports the build commit (`ocserve 0.6.8 (e1a54dd)`), and the
  install receipt records `COMMIT=`, so a local build is distinguishable from a
  released artifact.
- Per-agent `tools:{bash:false}` in config now becomes permission rules, as
  upstream normalizes it; it was silently ignored.
- The forwarder retries forever (`StartLimitIntervalSec=0`) so a boot with
  Tailscale down cannot leave it permanently failed.
- `install.sh` no longer re-enables a forwarder the operator deliberately
  disabled; it only starts an already-enabled one.
- Plugin-tool execution allow-list is intersected with the retained wire set,
  so a name dropped by a deny rule cannot execute.
- `check-matrix.sh` has an explicit docs-only opt-out; the default stays
  fail-closed.

### Fixed (first review pass)


### Fixed
- **Tailnet access died on every deploy.** The forwarder unit used
  `PartOf=ocserve.service`, which propagates stop but not start, and
  `install.sh` restarts ocserve on every install. It is now independent
  (`Wants`+`After`, `Restart=always`), install restarts it when present, and
  `doctor` prints `TAILNET IS DOWN` instead of a neutral line. Guard 55.
- **A policy-denied plugin tool was still executable.** The advertised set is
  also the execution allow-list, and the name was inserted before the policy
  check, so a plan-mode-denied tool could be called by name and was gated as a
  wildcard write rather than `edit`. Insert now happens only on the advertised
  path.
- **Plugin tools could duplicate an MCP tool name.** The reserved set now
  covers every advertised name (builtin + MCP), not just builtins; a duplicate
  is a provider 400 and the plugin branch wins dispatch over MCP.
- `check-matrix.sh` failed open when the workspace did not build (it printed a
  WARN and exited 0); it now fails, since CI runs it after a successful build.
- `check-v2-hooks.py` no longer passes on an empty surface, an empty or
  commented-out hook const, or a stale fixture on both sides.
- Guard 54 is semantic (reserved source + policy-before-insert) with a planted
  control for each half; guard 53c rejects a `panic!` stub.

## 0.6.7

### Fixed
- v2 plugins that register `experimental.ws.handshake`/`send`/`receive` no
  longer fail to load. Upstream declares those hooks, but the shim's accepted
  list omitted them, so registration threw `unknown session hook` and the
  plugin's whole `setup` failed (losing every hook we do dispatch). All 16
  declared hooks are now accepted; the six with a dispatch site still run, the
  rest stay named divergences.
- `ctx.app.version` reports the running server version instead of a hardcoded
  `0.3.1` left over from Phase 3.
- The v2 capability matrix said `session.prompt` was diverged (it has been
  dispatched since 0.6.0) and listed five read domains as throwing proxies (they
  are proxied). Corrected; rule 36 now also requires every extracted hook to be
  *registrable*, with a planted removal as the control.

## 0.6.6

Everything in 0.6.5 plus the install provenance, advisory and CI fixes that
landed after that tag. No schema, wire, or storage change.

### Fixed
- `install.sh` installs to the one path the unit executes
  (`~/.local/bin/ocserve`, with `.prev` and a SHA256 receipt) instead of
  pointing `ExecStart` at the build output.
- tokio 1.54.1 (RUSTSEC-2026-0386, `AsyncFd` I/O-safety unsoundness).
- `--render-to` is a pure render: no build, no install.

## 0.6.5

The 0.6.4 tag never produced a release: both Windows jobs failed on a missing
non-unix `Shutdown` stub. 0.6.5 is 0.6.4 plus that fix. Content otherwise
identical; no schema, wire, or storage change.

## 0.6.4

Fixes from independent SRE and security reviews of 0.6.3. No schema, wire, or
storage change; rollback is a binary swap.

### Fixed
- Graceful shutdown closes the event bus, so an open SSE client can no longer
  hold the server until systemd SIGKILLs it (`drain_budget.rs`).
- SIGTERM is registered before all startup work and the drain deadline starts
  at the signal (`OCSERVE_DRAIN_SECS`, default 20 s).
- Partial cgroup budgets report `degraded`, never `ok`.
- L1 recycle default 280 MB so it sits below the 320 MB plugin cap.
- `MemoryLow=256M` on the unit makes `main/memory.low` effective.
- Spawns without a leaf clear `OCSERVE_KIDS_CGROUP`.
- `install.sh --render-to`; guard 53b asserts rendered units in both modes.
- Restored the non-unix `Shutdown` stub: the 0.6.4 tag failed both Windows
  release jobs with `cannot find function install_shutdown`, because the host
  build and every Linux test exercised only the unix variant. Guard 53c now
  requires both cfgs and a planted removal proves it bites.

## 0.6.3

### Fixed
- SIGTERM is registered as soon as the server starts (before boot checks,
  partition, config load, MCP probe and plugin load), and the drain deadline
  is measured from the signal, not from startup: `OCSERVE_DRAIN_SECS` (default
  20 s, 0 = wait forever). The 0.6.2 fix only covered the bind-to-serve
  window; a stop during startup, or a drain with an open connection, still hit
  systemd's 90 s timeout and SIGKILL. (The first version of this fix wrapped
  the signal wait itself, which shut the server down 20 s after every start;
  `drain_budget.rs` pins the correct behaviour.)
- `MemoryLow=256M` on the unit so `main/memory.low` is actually effective:
  kernel cgroup-v2 limits protections by the ancestors' `memory.low`, and
  every ancestor was 0.
- A partially applied partition (missing leaf, failed cap write, non-delegable
  kids subtree) now reports `degraded` instead of `ok`; it still never fails
  boot.
- `doctor --budget` reports per-node `memory.events` and pressure, and
  distinguishes "installed but stopped" from "not installed".
- Graceful shutdown closes the event bus, ending SSE streams. A connected
  event-stream client used to hold `axum::serve` open, so every restart waited
  out the drain budget (and 90 s SIGKILL before the budget existed). Verified
  with a live SSE client: shutdown now completes in under 2 s.
- L1 sidecar recycle default lowered 450 → 280 MB: 450 sat above the plugin
  leaf's 320 MB cap, so the kernel always won and the graceful path was dead
  code. Ordered invariant pinned by tests.
- Spawns with no leaf now clear `OCSERVE_KIDS_CGROUP` instead of inheriting an
  outer one; `OCSERVE_KIDS_MEMORY_MAX_MB` is range-checked; `doctor --budget`
  rejects a `..` cgroup path; `install.sh --render-to` lets the guard assert
  the rendered unit in both modes (the old rule grepped source text).
- `soak-gate.sh` now rejects samples above the parent or kids memory max (a
  500 MB kids allocation used to pass); `soak.sh` no longer references an
  undefined `$BASE` for a metric that does not exist.

## 0.6.2

### Reliability
- SIGTERM is registered **before** the socket binds. Previously the signal
  stream was created when `axum::serve` first polled it, so a signal in the
  bind-to-serve window killed the process without draining (seen once as
  `ExitStatus(15)`). `shutdown_race.rs` pins it with a deterministic window.

### Resource containment
- **Per-class memory caps and CPU weights.** Every child leaf now has its own
  `memory.high`/`memory.max` (plugin 288/320M, mcp 160/192M, tools 448/640M,
  pty 64/96M) and the `cpu` controller is enabled: the server weighs 500
  against the child classes' 50-100, so a build uses idle cores and yields
  when the API needs one. Previously all leaves inherited `max`, one shared
  700M pot, and no CPU priority.
- The aggregate `kids/` throttles at 640M before its 700M cap; `main` has a
  512M soft ceiling and a 768M backstop; the unit carries `MemoryHigh=960M`
  under the existing `MemoryMax=1024M`.
- `ocserve doctor --budget` prints the resolved caps, per-leaf current/peak,
  `memory.events` and CPU throttling.
- `scripts/install.sh --no-resource-limits` installs the unit without memory
  caps and disables the child partition and sidecar recycle for operators who
  own memory policy.
- The service deliberately does **not** set build job counts or CPU quotas;
  heavy builds belong in a `systemd-run --user --scope`, documented in README
  and SRE section 5.6.



Security and reliability review of 0.6.x (two independent audits). Fixes:

### Critical
- **A dead reader left a live-but-deaf host.** One host line over 8 MiB stopped
  the response reader while the child stayed alive, so every later hook burned
  its full budget and failed until restart. The reader now poisons the
  generation and the owner replaces the host; requests on a dead generation
  fail immediately instead of waiting.
- **The hook budget did not cover the stdin write.** A host that stopped
  draining blocked every caller on the stdin mutex with no timer. The budget
  now covers the write and the wait.

### High
- **A recycled or crashed sidecar silently disabled every plugin.** The 0.6.0
  handle refactor removed `ensure_alive()` from the traffic path and
  `recycle_child()` also cleared the loaded-plugin map, so `registers()` said
  "no plugins" forever. Recovery now runs on the hot path, and a recycle keeps
  the load knowledge.
- **A plugin tool returning a non-object `metadata` aborted the process.**
  serde_json's `IndexMut` panics on non-objects and release builds abort. The
  value is coerced at both boundaries.
- **The boot `config` hook result was overwritten** by a following
  `reconcile()` that re-read the file, so a plugin that tightened permissions
  was reverted milliseconds later. Applied once, and the follow-up only runs
  when the apply failed.
- **Plugin tools bypassed the `plan` agent's edit ban.** The gate sees a tool
  name, never its effects. A plugin tool now needs explicit `allow`, or an
  agent with bash-level authority; `ctx.ask` throws instead of silently
  approving.
- **Plugin tool names could collide** with builtins or each other, which is a
  provider 400 for every request. Refused and counted.
- **The `config` hook was serialized** behind the old mutex at three more sites;
  all now use the handle path.

### Medium
- `plugin_origins` (an absolute home path) no longer reaches the served config.
- Plugin tool output is bounded in the host, before it crosses the pipe.
- Pending RPC entries are removed by a `Drop` guard, so an aborted turn cannot
  wedge the recycle gate.
- `compacting` now matches the 60 s budget (the substring check missed it).
- `soak-gate.sh` no longer accepts a failed probe (`000000` coerced to 0).
- New metrics: plugin tool calls/failures/duration, sidecar respawns,
  config-apply failures, event-delivery failures, sidecar up/down.
- Load failures are `ERROR` with a counter instead of a single boot warning.

## 0.6.1

### Fixed
- Plugin tools advertised an **invalid JSON Schema** when the plugin's Zod was
  v3 (resolved first) or when the schema was generated from the normalized
  entry, where the plugin's `node_modules` is not resolvable. Every request in
  such a session got a provider 400. The conversion now resolves `zod/v4`
  first, uses the plugin's real entry, mirrors upstream's normalizer, and
  never emits a raw Zod object.

## 0.6.0

Both the safety work and the feature work are in this release: hook
serialization and unbounded hooks were fixed first, then the capability
gaps. They were developed and tested together, so they ship as one rollback
unit.

### Safety
- Per-hook timeouts derived from measured maxima on a live install
  (`v2.session.context` 15.3 s, `tool.execute.after` 30.0 s): 60 s for
  transforms/context/compaction, 180 s for tool hooks, 300 s for plugin tools.
  `OCSERVE_HOOK_TIMEOUT_MS` overrides every hook budget; `0` restores upstream
  parity (unbounded).
  Named divergence `D-HOOK-TIMEOUT` (upstream has no hook timeout at all).
- **Hook dispatch no longer serializes sessions.** The sidecar is reached
  through a cloneable handle; the server mutex is released before awaiting, so
  two sessions' hooks interleave. The event pump uses the same path.
- `ocserve_plugin_hook_timeout_total`, `ocserve_plugin_internal_error_total`,
  per-hook duration maxima.
- Plugin-internal hook failures (a plugin catching its own exception and
  returning the input unchanged) are counted per plugin and logged.

### Added
- **v1 plugin tools.** `hooks.tool` registrations are advertised to the model.
  The JSON Schema is generated in the plugin's own runtime (`z.toJSONSchema`,
  falling back to the legacy plain-object shape), so there is no Rust-side Zod
  converter. Execution runs in the sidecar with the reference's
  `PluginToolContext`; output is bounded to 1 MiB and failures become error
  tool results. Kill switch: `OCSERVE_PLUGIN_TOOLS=0`.
- **v2 `session.prompt` hook** fires before admission and its returned prompt
  is what the inbox row carries, matching upstream `SessionPrompt.prepare`.
- **v2 read-only context domains** (`model`, `provider`, `agent`, `integration`,
  `reference`) are proxied to the routes ocserve already serves instead of
  throwing a false `D-V2-DOMAIN`.
- **`ocserve doctor --plugins`**: per-plugin dialect, registered hooks,
  bridged/unbridged transforms.
- Demand ledger (`bench/plugins/demand.json`) + guard 50: every hook the
  ecosystem declares is classified as bound or named-diverged.

### Changed
- Hooks nobody registered are skipped without a sidecar round-trip.
- The plugin `config` hook's returned object is applied through the same
  reconcile path as a hot reload. Previously it was called and discarded.

## 0.4.1
- v1 hook-contract capture (`scripts/capture-hooks.sh`), replay/order/effect
  gates, and the fixes they found: `messages.transform` payload, length-changing
  compaction output, `tool.execute.after` keys, `tool.definition`, `shell.env`,
  and the `ctx.client` `{path,query,body}` convention.

## 0.4.0
- v2 plugin dialects (promise + Effect), command/skill transforms, RPC dispatch.

## 0.3.1
- Repository/asset packaging fix; `cargo install` works again.

## 0.3.0
- v2 plugin surface, snapshot engine, revert semantics.

## 0.2.0
- Full CI suite, aarch64 release, Linux/macOS PTY.

## 0.1.0
- First public release.