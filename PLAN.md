# ocserve: an independent Rust server for the opencode API

Status (2026-12-19): **v0.7.7** is the latest release: tag-triggered CI
binaries for seven targets with `SHA256SUMS` (`release.yml`) and a crates.io
release: the web UI is split at zstd frame boundaries into six
`ocserve-ui-*` asset crates, so every part stays under the registry's 10 MiB
per-crate cap and `cargo install ocserve` delivers the same feature set as the
tarball. The wire contract is pinned to opencode **1.19.6** (v1) and **2.6.3**
(v2); schema version **21**, 18 workspace crates and 75 guard rules. This
document originated as the build plan; the milestone record, route coverage
(§17), divergence ledger (§18) and standards below are current.
Every claim is sourced from local trees/service/DB measurements, direct empirical tests, or a
verified reference (§12). Nothing is aspirational.

**Companion specs (part of this plan):**
- `STORAGE.md` — SQLite tuned within an inch of its life (pragmas, FTS5, blob protocol, storage CI gates)
- `MEMORY.md` — reconciled 300 MB budget, allocator/runtime discipline, memory CI gates
- `SRE.md` — fail-fast, metrics, tunability, CPU/arch policy, DevOps (CI/CD, runbook)
- `TESTING.md` — ISTQB-aligned test strategy: levels, techniques, traceability matrix,
  anti-theater rules, adversarial program (fuzz/property/mutation/chaos), entry/exit criteria

Related: `~/src/opencode-v1-v2-diff.md` (v1 vs v2 source comparison).

---

## 1. Goal, scope, standards

**ocserve** is a single native Rust binary replacing the local user service
`opencode serve --port 4901` (Homebrew opencode 1.18.31) for one power user, keeping these
clients working **unchanged**:

- opencode TUI in attach mode (`opencode attach <url>`)
- **oc-remote** Android client (Ktor, frozen at commit `bb43e7b`, 74 HTTP calls, SSE)

Non-goals: v2 protocol migration, desktop/web/share/console, GitHub/PR, multi-user hosting,
data migration beyond the 20-session import (§9).

### Standards traceability (functional)

| # | Standard | Where enforced |
|---|---|---|
| F1 | Drop-in: both frozen clients work with zero modifications | §3 freeze; §6 harness kill criteria; milestones |
| F2 | opencode plugin compat (3 live plugins) + MCP compat (3 servers) | §10, quickjs gate with sidecar fallback |
| F3 | Import 20 most recent sessions; original DB never written | §9; `STORAGE.md §5` |
| F4 | Pure Rust request path (no Node/Bun/TS in it) | §2 architecture; sidecar only as declared plugin fallback |
| F5 | Low maintenance vs upstream drift (no per-change code churn) | §8 contract pipeline |
| F6 | v1 wire compatibility only (v2 is reference, not target) | §3; §11 gap table |

### Standards traceability (non-functional)

| # | Standard | Where enforced |
|---|---|---|
| N1 | RSS < 300 MB steady / 24 h; zero swap growth; import peak bounded | `MEMORY.md` budget + CI gates |
| N2 | SQLite tuned day one; no query > 1 s; p95 session list < 50 ms | `STORAGE.md` pragmas + §7 KPIs + CI gates |
| N3 | Fail-fast at boot and at runtime; every KPI is a metric; all magic numbers declared | `SRE.md §1-3` |
| N4 | Vicious CPU optimization per architecture — measured first, specialized second | `SRE.md §4` |
| N5 | Deterministic compatibility: byte-golden SSE/HTTP replay, 0 diff | §6 harness |
| N6 | Auth + permissions identical to recorded freeze; no unauthenticated diagnostics | §6 C3, `SRE.md §1` |
| N7 | Full ISTQB-aligned testing: every requirement traced to a test; no testing theater; standing adversarial program (fuzz/property/mutation/chaos) with negative-control rule | `TESTING.md` (matrix + §1 anti-theater rules + §6 adversarial) |

## 2. Architecture

```
                    ┌──────────────────────── ocserve (single static binary) ───────────────────────┐
opencode TUI  ──HTTP──▶ axum router ──▶ api/v1 handlers ──▶ SessionService ──▶ AgentRunner ──▶ ProviderClient
oc-remote     ──HTTP──▶   │  auth       │  REST + SSE      │  EventBus      │  tools, perms   │  (reqwest, SSE parse)
                         │ (freeze C3)  │                  │  Store         │                 │
                         └─────────────┴──────────┬───────┴────────┬────────┴─────────────────┘
                                                  │                │
                                     SQLite (WAL, main-DB FTS5)   plugin host (Node/Bun sidecar + protocol shims)
                                     + external chunked blob store  MCP client (stdio + StreamableHTTP)
```

Workspace crates (rust 1.98+, edition 2024; release profile per `SRE.md §5`):

| Crate | Responsibility |
|---|---|
| `ocserve-core` | session domain, inbox admission, agent loop, compaction, event bus, permissions |
| `ocserve-http` | axum router, auth, SSE writer (byte-golden frames), error envelope |
| `ocserve-store` | single-writer store, role-scoped pools, blob store, FTS5, importer primitives |
| `ocserve-containment` | handle-verified path containment (Linux/macOS/Windows) |
| `ocserve-metrics` | process-wide Prometheus text registry (no external metrics crate) |
| `ocserve-pty` | PTY spawn/read/write/resize (Linux, macOS, ConPTY on Windows) |
| `ocserve-llm` | providers (openai-compatible first), auth.json, stream assembly + fuzz harness |
| `ocserve-tools` | bash, read, write, edit, glob, grep, webfetch, task, question, todowrite |
| `ocserve-mcp` | MCP stdio + StreamableHTTP + legacy SSE client, OAuth token store |
| `ocserve-plugin` | Node/Bun sidecar host (v1 + v2 plugin shims); normalizer cache |
| `ocserve-importer` | streaming 20-session read-only importer |
| `ocserve` | CLI: `serve`, `import`, `doctor`, `backup`, `replay`, `models`, `env-reference` |
| `ocserve-ui-v1-{a,b}` / `ocserve-ui-v2-{a,b,c,d}` | embedded web-UI shards (v1 1.19.6, v2 pack 2.2.5 while contract is 2.6.3 — D-UI-BUNDLE-SKEW-V2) |

## 3. Contract freeze (before any endpoint code)

| Artifact | Freeze | Verification |
|---|---|---|
| Upstream server | opencode **1.19.6** (moved 2026-12-17 from 1.19.5; the contract is structurally identical — 162 paths / 188 ops / 472 schemas — and the tag's `packages/sdk/openapi.json` is byte-identical to 1.19.5; the served `/doc` omits the SDK's `x-codeSamples` decoration) | `/global/health` → `{"healthy":true,"version":"1.19.6"}` (probed live) |
| TUI | upstream TUI at the same v1 pin | `scripts/tui-check.sh` (local/manual; not a hosted CI job) |
| oc-remote | commit `bb43e7b` (v1.9.0 tree) | static audit in `PLAN.md §17`; live client harness `scripts/tui-check.sh` (manual/local) |
| Wire surface | 162 paths / 188 ops in v1 tree `packages/sdk/openapi.json` ∩ 74 oc-remote calls; TUI-only `/tui/*` hit-set **captured** behind proxy at M1 (not assumed) | `GET /doc` + generated coverage guard (`bench/openapi/`) |
| SSE wire | raw bytes + headers: **no `id:`, no `retry:`**, `server.connected` then 10 s JSON `server.heartbeat` (first tick dropped), exact header set (`Cache-Control: no-cache, no-transform`, `X-Accel-Buffering: no`, `X-Content-Type-Options: nosniff`), `server.instance.disposed` on teardown | byte-golden capture |
| Auth mode | **recorded from live instance**: `/config` answered 200 with no `Authorization` → freeze auth mode = `off`; ocserve supports `auth=off\|basic`, default off, replay tests both | capture across all 74 calls + SSE handshake |
| Plugins | hook usage of 3 live plugins **plus** full upstream hook-name table (implemented / skipped+logged / doctor-fatal) — plugins update independently of opencode releases | static scan of installed bundles vs dispatcher table |

Anything outside the freeze is out of MVP scope; upstream releases are adopted deliberately (§8).

## 4. HTTP/SSE API surface

**P0 (MVP):** health, config, agent, command, provider, models, project(+current), path, app;
session CRUD + status/search/children/todo/messages/prompt/command/abort/summarize;
permission + question replies; `GET /event` and `GET /global/event`; file/find/file+symbol.

**P1 (TUI attach + extras):** lsp, formatter, mcp, skill, diff, revert/unrevert/share,
nine `/tui/*` control endpoints (promoted to P0 if M1 capture shows attach needs them).

**P2 (deferred):** acp, `/sync/*`, `/experimental/workspace*`, `/api/*`, `/control-plane`,
pty, workspace adapters.

Error envelope + status codes byte-match upstream (oc-remote's Ktor deserializers are strict).

**SSE semantics (contract, not implementation detail):**
- Frames exactly as freeze §3 — no ids, no retry hints, heartbeat cadence as above.
- One shared ring bounded by count (`BUS_CAPACITY`, 1024 frames) **and** bytes
  (`OCSERVE_EVENT_RING_MB`, default 32 MB), not a per-subscriber queue. **Overflow
  policy:** the slowest subscriber lags; it is disconnected and recovers via REST
  snapshot on reconnect (upstream buffers per subscriber unboundedly — we must not;
  the divergence is deliberate and covered by a harness test: stall a client during
  a burst, reconnect, diff UI state via REST).
- Backpressure: never block the event bus on one subscriber; slow clients never grow RSS.
- Abort/interrupt semantics replay-tested mid-stream.

## 5. Storage (summary — full spec in STORAGE.md)

Measured pathologies that must become impossible: 33 GB DB, 21 GB freelist, 888 MB WAL,
122 MB single `part.data`, 2.2 M-row unbounded `event`, 8–21 s scans, 2 min aggregations.

- **Indexed tables = fixed-size metadata only**; payloads live in an external content-addressed
  blob store (≤1 MB zstd chunks, fsync+rename-then-commit protocol, boot orphan GC).
- **FTS5 external-content lives in the main DB** over a slim `search_doc` projection, synced in
  the writer transaction. *(Empirically corrected: attached-file FTS5 sync is impossible —
  content-name qualification breaks and triggers can't write across ATTACH; contentless FTS5
  fails to even construct on the box's SQLite 3.53.0 — see STORAGE.md §1 test log.)*
- **Role-scoped caches, aggregate ≤32 MB** (writer 16, 4 readers × 4) — the original
  256 MB-per-connection figure was physically incompatible with the 300 MB budget.
- Version gate: rusqlite ≥0.40.2 `bundled` + boot assert `sqlite_version() ≥ 3.51.3`
  (WAL-reset corruption fix).
- Single writer, batched ≤50 ms txns, **no connection checkout across `.await`** (WAL-starvation
  rule), opportunistic PASSIVE checkpoints, idle-only TRUNCATE, `wal_bytes` alarm at 128 MB.
- Bounded event ring (200 k/session, 30 d) in SQLite — never RAM.

## 6. Compatibility harness (milestone 0 — built before endpoints)

Differential testing (McKeeman 1998; Roseau ICSME 2025):

1. **Record** upstream 1.18.31: all REST pairs via logging proxy, **raw SSE frames + headers
   byte-golden**, auth presence per call, TUI attach endpoint hit-set, logcat/screenshot flows.
2. **Replay** against ocserve: REST schema/status equality; SSE byte equality where deterministic,
   normalized sequence equality where timestamps intervene.
3. **Golden corpus**: fixture copy of the live DB containing exactly the 20 imported sessions.
4. **Kill criteria (all green before MVP ships):**
   - every P0 route: schema + status identical across corpus
   - SSE: byte-golden first frames; 40 event types sequence-identical; no `id:`/`retry:` ever;
     10 s heartbeat cadence (first tick dropped); abort mid-stream identical
   - 5 MB synthetic tool output: converges via deltas + REST, zero dropped frames
   - slow-client stall 30 s → disconnect → REST-reconcile → UI state diff = 0
   - TUI attach flows 100%; oc-remote nine flows 100%
   - provider stream fuzz: 10 k seeded chunk-boundary splits of recorded streams → assembled
     output byte-matches upstream
5. **Ongoing**: every PR replays corpus against ocserve vs upstream container; nightly
   probes **latest** upstream releases for version drift (triage report — adopt/ignore,
   never auto-merge) — **implemented by `scripts/drift-watch.sh` (v1) + `scripts/v2-drift.sh`
   (v2 + plugin-hook surface)**. CORRECTION 2026-11-03: drift-watch's original corpus
   replay (freeze control ×2 vs npm-latest arm) was retired with evidence — the control
   arm never exceeded 19/31 (corpus rode `testdata/fixture`, the containers mounted
   `bench/parity/config`), so ~11 routes were permanently misclassified as noise and every
   drift verdict inherited that blindness. Behavioral drift of a candidate upstream
   release is owned by `bump.sh`'s battery A/B **at adoption time** (that replay boots the
   actual new pin, seeded, with pair/capdiff alongside — a stronger comparison than the
   nightly container ever provided); the nightly keeps the cheap half: has upstream moved?
   kill criterion for the whole strategy: if >20% of divergences found are unrecordable by
   the harness, shift to contract-by-probe.

## 7. KPIs and verification

| Metric | Target | Method |
|---|---|---|
| RSS steady (24 h, 10 sessions) | <300 MB, slope <1 MB/h after h1 | soak gate (`MEMORY.md §5`) + systemd `MemoryMax=300M`, `MemorySwapMax=0` |
| Import RSS (post-idle) | ≤ steady budget; `rss_peak_bytes` reported | import fixture incl. 122 MB row |
| Session list p95 | <50 ms (fail >60 ms) | ≥1000 samples, pinned runner class |
| Any query | **max** <1 s (max tracked, not p99) | `query_duration_seconds` max gauge + CI |
| Full scans | none on tables >10 k rows | EXPLAIN audit gate |
| Checkpoint stall | <250 ms; `wal_bytes` <128 MB | soak metrics |
| Cold start | <500 ms | hyperfine |
| SSE replay diff | 0 bytes | nightly byte-golden |
| Swap growth | 0 | soak gate |
| Binary size | ≤ established ceiling | size.yml (reliary8 pattern) |

Token-layer optimizations (verified literature): byte-stable system+tool prefix for provider
prompt caches (now measurable: `ocserve_provider_prefix_changed_total{part="system"|"tools"}`
counts per-session prefix changes, so an accidental cache bust is visible instead of silent);
attention-sink-stable session head across compaction; critical context at prompt edges;
tool-output compression before compaction; durable event log + checkpoints for recovery.
**No savings percentages are claimed until the benchmark harness measures them.**

## 8. Low-maintenance pipeline

1. Contract extracted mechanically from frozen binary (record, don't hand-write).
2. Generated types (progenitor) — regeneration never touches handler bodies.
3. Differential CI per PR (upstream container); nightly drift watch on latest upstream.
4. Upgrade runbook: bump freeze → regen → compile lists touchpoints → re-record → replay.
   Target <1 day/upstream minor.
5. Adapters over forks: provider quirks in data, event mapping in one table, hook dispatcher
   with full name table (unimplemented hooks = logged no-op + doctor warning, not crash).
6. MCP OAuth: token store on disk (mode 600), refresh-before-expiry with skew, single-flight
   refresh; mock-server test with 6-minute tokens under 20-minute session.

**Adoption posture on major upstream lines (recorded 2026-10-03, evidence below):**

- **v1 freeze remains the contract.** `PLAN.md §3` wire/API/plugin surfaces are pinned to
  1.19.6; upstream v1 releases are watched nightly by **`scripts/drift-watch.sh`** — since
  2026-11-03 a version probe only (npm `opencode-ai` latest vs the `FREEZE_VERSION`
  constant read from source; the old dual-arm corpus replay is retired, see §6);
  behavioral drift of a candidate release is caught by `bump.sh`'s battery A/B at
  adoption time; reports under `bench/drift/`, gitignored; `check-guards` rule 5 proves
  the selftest; changes to a live freeze artifact (§3 tables) remain their own
  `test(corpus): …` commit. This keeps the maintenance load at the "30–60 min per minor"
  level already designed for.
- **v2 is adopted, not chased.** CORRECTION 2026-10-16: the "pre-release" premise
  below is stale. v2 ships on npm as a separate scope — the **2.6.3** pin today
  (`@opencode/cli@2.6.3`, contract 217 ops; at the time of this note it was 2.0.28) —
  while `opencode-ai@latest` stays the v1 line. The adoption trigger
  ("a v2 stable tag exists on npm") has therefore FIRED, and the v2 backend
  shipped (tracked in `V2-PLAN.md`, merged on `main`). What remains true from the
  original posture: v2 intentionally breaks v1 plugins/server/TUI contracts, so
  the v1 freeze stays the v1 contract and v2 is a second, additive surface —
  never a rewrite of the v1 routes. The original gated text is preserved below
  for the audit trail.
- **v2 was gated, not chased (historical, superseded 2026-10-16).** The v2 line
  (v2.0.*) was recorded as *pre-release* in our workspace: intentionally breaks plugins, server API contracts, and TUI config (upstream's
  own docs: "V1 plugin implementations do not run in V2"). Benefits v2 actually gives us —
  domain-scoped hook registrations with per-provider scoping (`ModelHookOptions.providerID`),
  native `http.request`/`http.response`/`experimental.ws.*` hooks, session request kinds
  (`primary|compaction|title|generate`) including a native `compaction` hook slot, per-session
  `title`/`generate` hooks — are tracked as the **future plugin-parity surface**, not an
  emergency upgrade. Ocserve's oc-remote primary client is v1-contract; the v2 server API is a
  deliberate divergence we will not mirror early.
- **`compat-pluginsv2` adapter is the bridge strategy.** When a plugin we depend on ships
  v2-only, ocserve implements upstream's own documented bridge shape: accept the v2
  registration surface (`Plugin.define({id, setup(ctx)})` + `ctx.session.hook(...)` +
  `ctx.tool.hook(...)` + `ctx.event.subscribe()` + `ctx.storage`/`options`) and map each
  domain hook to our v1-style dispatch (`hook_mutate` sites). The adapter lives in one file
  (a single `compat_v2.rs` module if it ships) so v2 drift is triaged as a mapping
  diff, not scattered edits. Maintenance cost = the shim + one nightly replay column; the
  rest of the pipeline (freeze, matrix, guards) is unchanged.
- **Explicit non-goals at the v2 boundary** (recorded so they don't creep): mirroring v2's
  breaking route tree before a tagged stable release; adopting the Effect-native plugin host
  architecture (our Node/Bun sidecar stays a v1-semantic pragmatic clone); writing v2 plugins
  ourselves for the plugins we run (magic-context/codex-auth/context-mode must ship the v2
  form; our adapter accepts it).
- **Trigger for v2 adoption work (FIRED 2026-10-16)**: a plugin in `{magic-context, codex-auth, context-mode}`
  declares a minimum `@opencode/plugin` version with no v1 entrypoint preserved *and* a v2
  stable tag exists on npm (not just the `v2` branch pre-release tags). Until then, the
  nightly watch on `latest` (v1) + version-tagged replay on `v2` stays read-only triage.
  (Trigger fired via the second condition: `@opencode/cli@latest=2.0.28` on npm.
  See `V2-PLAN.md`.)

(Deep-dive evidence for the posture: `~/src/opencode-v1-v2-diff.md` at v1.18.34/v2.0.21;
v2 migration guide at `opencode.ai/v2/docs/build/plugins/migrate-v1`; v2 hook surfaces from
`packages/plugin/src/effect/session.ts` and provider plugins under `packages/core/src/plugin/
provider/`.)

## 9. Import (20 sessions, original untouched)

- Source opened read-only (`mode=ro`, `query_only`), never read-write; no `NO_MUTEX`
  (multi-thread unsafe flag dropped); verify original untouched via mtime + `data_version`.
- **Chunked read transactions** released between batches (one long read txn would pin
  upstream's 888 MB WAL and stall the live server); abort guard if source WAL grows >500 MB.
- 122 MB row: `substr` 4 MB windows pumped straight into the zstd encoder — never parsed
  whole (stream deserializers materialize a single large value); single-allocation cap 8 MB;
  verification by incremental canonical hash, not `Value==Value`.
- External `tool-output` refs: per-ref manifest (copied/missing) surfaced in `doctor`; missing
  files warn, never fail import silently.
- Finalize: tmp build → `wal_checkpoint(TRUNCATE)` → atomic rename (stria pattern).
- Acceptance: peak post-idle RSS within budget, hash equality, blob hash check via `doctor`.

## 10. Plugins + MCP (compatibility gates)

Verified hook usage: context-mode (`tool.execute.before/after`, `experimental.session.compacting`),
magic-context (`chat.message`, `tool.execute.after`, `experimental.chat.messages.transform`,
`experimental.chat.system.transform`, `experimental.text.complete`), reliary8 (`tool.execute.after`).
Auth plugins: out (user decision). Dispatcher nevertheless carries the full upstream name table (§3).

1. ~~Install time: esbuild bundle per plugin~~ — **superseded by gate result below**.
2. ~~rquickjs isolate per plugin~~ — **quickjs rejected at the gate on measured evidence**
   (import audit of the frozen artifacts: `bun:sqlite`, `child_process`, `node:fs/crypto/url`,
   better-sqlite3/bun-branch detection, TTY UI modules → a dozen shims plus a *synchronous*
   SQLite bridge = deadlock-prone). Rejected before any rquickjs code was written.
3. State under `~/.local/share/ocserve/plugin/{name}/`.
4. **Gate result (M4b, 2026-10; runtime updated later)**: the plugin sidecar runs
   as an NDJSON JSON-RPC child over stdio, preferring **Bun** and falling back to
   **Node** (`OCSERVE_PLUGIN_RUNTIME=node|bun` forces one); host files are
   materialized next to the data dir, plugin chatter goes to stderr so framing
   cannot corrupt, RPC deadlines are per hook class (60 s transforms/context,
   180 s tool hooks, 300 s plugin tools). It is declared outside ocserve's
   300 MB main budget and capped per class in its own cgroup leaf (plugin
   288 MB high / 320 MB max; `MEMORY.md §1.1`). The early "≤80 MB" target was
   not achievable with the embedding stack and was replaced by measurement. Extraction chain ported from `readV1Plugin`+`getLegacyPlugins`
   (PluginModule.server → default object.server → default fn → named fn exports); hook
   semantics = v1 sequential `fn(input, output)` mutation; `bun:sqlite` satisfied by a
   node:sqlite shim on both the ESM import path (module.register resolver) and the CJS
   require path (`Module._resolveFilename`), with a truthy `globalThis.Bun` marker so
   plugins take their bun branches. Falsifiable acceptance: synthetic-plugin roundtrip
   tests + live: 4/5 configured plugins load (gemini-auth ships a raw `.ts` entry —
   Bun-only, user-declared unused, fails with a clear error), and
   `trigger tool.execute.after: 3 hook(s)` proven in the server log on a real write prompt.
   Remaining gate items: recorded-transcript behavioral parity + restart-state preservation
   (M5 soak).
   preserves state; else Bun sidecar fallback (JSON-RPC over unix socket, ≤80 MB, declared
   outside the 300 MB budget but scraped into metrics).
5. MCP: stdio + StreamableHTTP + legacy SSE; tools/resources/prompts; change notifications;
   OAuth per spec; upstream namespacing `{server}_{tool}`; all 3 servers survive restart.

## 11. v1→v2 gaps and ocserve's position

| v2 improvement | Client-visible? | Decision |
|---|---|---|
| Durable inbox (steer/queue admission) | no | adopt |
| Write-ahead execution claims + restart recovery | no | adopt |
| Instruction deltas (hashes, epochs) | no | adopt |
| Tool-call durability before side effects | no | adopt |
| Bounded event log w/ sequence | no | adopt + bound (upstream's grew to 2.2 M rows) |
| Provider retry classification (overflow/rate/incomplete) | no | adopt |
| Location/instance multi-project | no (v1 = one project/process) | partial: match v1 |
| Tool renames (`bash`→`shell`, `task`→`subagent`, …), CodeMode | **yes** | **reject** — keep v1 names |
| Rich `session.next.*` beyond frozen decode set | **yes** | emit only freeze set; richer set documented as future opt-in |

Beyond both versions: no whole-row JSON, no unbounded events, no scan queries, role-scoped
cache ≤32 MB, `auto_vacuum` from birth, mechanical contract, SRE instrumentation.

## 12. Verified references

| Work | Venue/Year | ID |
|---|---|---|
| SQLite: Past, Present, and Future | PVLDB 15(12) 2022 | DOI 10.14778/3554821.3554842 |
| Are You Sure You Want to Use MMAP…? | CIDR 2022 | cidrdb.org/cidr2022/papers/p13-crotty.pdf |
| LSM-Tree | Acta Informatica 1996 | DOI 10.1007/s002360050048 |
| WiscKey | FAST 2016 | usenix.org/conference/fast16/…/lu |
| Differential Testing for Software | DTJ 1998 | dblp.org/rec/journals/dtj/McKeeman98 |
| Zstandard | RFC 8878 | rfc-editor.org/rfc/rfc8878 |
| SQLite docs (auto_vacuum/WAL/optimize/FTS5) | 2026-08 | sqlite.org/pragma.html, wal.html |
| Refactoring impact on client-used APIs | IST 2017 | arXiv:1709.09474 |
| Roseau (API breaking changes) | ICSME 2025 | arXiv:2507.17369 |
| Incremental View Maintenance | PODS Gems 2024 | arXiv:2404.17679 |
| MemGPT | 2023 | arXiv:2310.08560 |
| StreamingLLM (attention sinks) | ICLR 2024 | arXiv:2309.17453 |
| vLLM/PagedAttention | SOSP 2023 | arXiv:2309.06180 |
| SGLang/RadixAttention | 2023 | arXiv:2312.07104 |
| Prompt Cache | MLSys 2024 | arXiv:2311.04934 |
| LLMLingua | EMNLP 2023 | arXiv:2310.05736 |
| Lost in the Middle | TACL 2023 | arXiv:2307.03172 |
| ReAct | ICLR 2023 | arXiv:2210.03629 |
| Context Engineering survey | 2025 | arXiv:2507.13334 |
| Durable Functions + Netherite | 2021 | arXiv:2103.00033 |

All re-verified by fetching sources this session; LSM-Tree DOI corrected during verification.

## 13. Antagonism ledger (two passes; all findings dispositioned)

**Pass 1 (2 fatal, 9 serious, 3 minor)** → resolutions: contract freeze (F1), quickjs+sidecar
gate (F2), byte-golden harness (S1/S2), streaming importer (S3), snapshot fidelity test (S4),
mechanical contract (S5), provider record/replay (S6), MCP scope (S7), auth (S8), store split
(S9), plugin paths (M1), `{id}` quirk retired (M2), streaming invariants (M3).

**Pass 2 (attack + empirical testing, 2026-10-01):**

| Finding | Severity | Disposition |
|---|---|---|
| A1 attached-file external-content FTS5 broken | fatal | **Confirmed by test** → FTS5 in main DB (§5, STORAGE.md §1) |
| A2 cross-file WAL non-atomic | fatal | Moot after A1 fix (single file) |
| A3 256 MB cache × pool ≻ 300 MB budget | fatal | Role-scoped caches, aggregate ≤32 MB (`MEMORY.md §1`) |
| A4 `temp_store=MEMORY` unbounded | serious | `temp_store=FILE` + SQLITE_TMPDIR (STORAGE.md §2) |
| A5 connection-across-await starves WAL | serious | Hard rule + CI lint + `wal_bytes` alarm |
| A6 backup omits blobs/FTS | serious | `VACUUM INTO` + generation manifest + restore drill |
| A7 rusqlite WAL-reset version gate | serious | ≥0.40.2 bundled + boot assert ≥3.51.3 |
| A8/A9 pragma preamble/freelist | minor | Shared `open()` routine; idle `incremental_vacuum` |
| B1 ring must be SQLite not RAM | fatal | Bounded ring in SQLite, declared in §5 |
| B2 import peak measured pre-purge | serious | Post-idle measurement (MEMORY.md §5) |
| B3 sidecar outside budget | minor | Declared boundary + metrics scrape |
| C1 SSE bytes/headers/timing | serious | Byte-golden capture (§3, §6) |
| C2 slow-client unbounded upstream vs our bound | serious | Disconnect + REST reconcile policy, harness-tested (§4) |
| C3 auth mode freeze artifact | serious | Recorded: live is passwordless → `auth=off` default, both modes replayed |
| C4 TUI hit-set assumed | minor | Captured behind proxy at M1, promoted if needed |
| D1 hook surface drift (plugins update independently) | serious | Full name table + static scan + doctor |
| D2 MCP OAuth | serious | Token store + skew refresh + single-flight + mock test |
| D3 TUI upgrades anyway | serious | Nightly latest-upstream replay, triage report |
| D4 provider stream edge cases | minor | 10 k seeded chunk-split fuzz (§6) |
| E1 import pins upstream WAL | serious | Chunked read txns + 500 MB abort guard |
| E2 122 MB row materialization | serious | `substr` window pump, 8 MB alloc cap, hash verify |
| E3/E4 missing refs / NO_MUTEX | minor | Manifest warn; flag dropped |
| F1 fail-fast inventory | serious | `SRE.md §1` |
| F2 metrics undefined | serious | `SRE.md §2` (every KPI = series) |
| F3 tunability | minor | `SRE.md §3` (typed config, unknown = fatal) |
| F4 per-arch CPU | minor | `SRE.md §4` (measure-first; native profile opt-in) |
| F5 CI perf gates | serious | `SRE.md §5` + §7 |

**Cheapest decisive experiments (M0 pre-work, ~1 day):** rusqlite bundled version assert;
pool+cache under `MemoryMax=300M` with 100 k-row fixture; SIGKILL fuzz of blob/DB protocol;
byte-golden capture of live `/global/event`; contentless-FTS retest under bundled build
(box's 3.53.0 fails it — `STORAGE.md §1`).

## 14. Milestones (acceptance-gated; entry/exit criteria per `TESTING.md §8`)

| # | Milestone | Acceptance |
|---|---|---|
| 0 | Freeze capture + contract + harness + decisive experiments | upstream passes corpus against itself; experiments green; traceability matrix skeleton exists |
| 1 | Skeleton: health/config/sessions + byte-golden SSE; `/metrics`, `doctor` boot checks | oc-remote renders list; TUI attach opens; fail-fast tests pass; SSE auth decision table covered |
| 2 | Agent loop: prompt → stream → tools → permissions; provider fuzz harness | transcript replay matches; provider fuzz green; state-transition suite green |
| 3 | Store + importer + FTS + all storage gates | import gates green; p95 <50 ms; full-scan detector clean; mutation threshold met |
| 4 | Plugins (quickjs) + MCP + OAuth | 3+3 pass; restart preserves state; sidecar gate decided; OAuth expiry test green |
| 5 | Soak + hardening | every §7 row green over 24 h; systemd hardening live; fault + security suites green; rollback drill done |
| 6 | Auto-compaction (`COMPACTION.md` — design reviewed before code, §10 gate) | COMPACTION §9 suite green: stub overflow e2e, cap-3, P1/P7 equivalence, P3 atomicity, no-inflation, classifier +±, serialize golden, hook exactly-once with negative twins; K-SUMMARIZE re-verified byte `true`; K-COMPACTION green |

## 15. Open questions (originally "decide before M1" — statuses updated 2026-10-03)

1. Plugin fallback boundary (B3): **ANSWERED** — sidecar RSS measured 121–151 MB under a
   160 MB cap (MEMORY provenance; heap default 128 via `OCSERVE_PLUGIN_HEAP_MB`).
2. Snapshot/revert for imported sessions: **SHIPPED** — the shadow-git snapshot engine and
   real revert/unrevert (plus `/vcs/apply`) shipped after the 2026-10-03 "out" decision;
   see `SNAPSHOT.md` (`K-SNAPSHOT`).
3. Network: **ANSWERED** — socat tailnet forwarder shipped (`ocserve-tailscale-forward.service`).
4. `native` CPU profile: **STILL OPEN** — portable default ships; decide if a native-tuned
   laptop build is worth the artifact matrix.
5. Service cutover: **STILL OPEN, pending readiness report** — recommended shape unchanged
   (`ocserve.service` takes 4901, Homebrew opencode stays installed as instant rollback);
   gate on the migration-readiness checklist (T5) before scheduling.

### 15.5 Migration readiness snapshot (2026-10-03 — **historical**; cutover completed
and the service has been running since; current state is in `SRE.md §5` and `ocserve doctor`)

| Item | Status | Evidence |
|---|---|---|
| Legacy delta-sync lag | **green** | `ocserve_sync_last_age` = 33 s (≤1×60 s tick), 198 msgs adopted, error counter never emitted |
| Route table (post-disposition pass) | **green** | replay vs live **26/0** (5 honest defers printed); §17 rows all evidence-linked; K-OCREMOTE green |
| Plugin stack | **green** | P0 battery + post-fix live run (sidecar RSS 185 MB under CPU storm vs 121 MB calm baseline — watch, under 160 MB boundary) |
|24 h soak gate | **pending** | fresh sampler started 2026-10-03 14:51 (systemd timer, `~/.local/state/ocserve/soak/soak.csv`); gate = `scripts/soak-gate.sh` after 24 h — earliest cutover decision +24 h |
| Memory vs 750 M cap | **ok, tight high-water** | anon RSS 367 MB; cgroup current 632 MB / peak 740 MiB of 750 MiB — peak = page cache during the mutants+tests storm (reclaimable), zero swap |
| Backup drill | **green** | nightly6/6 (VACUUM INTO integrity=ok, msg counts equal) |
| oc-remote holes | **green** | none left unclassified; dead diff caller documented; SSE stub honest |
| Armory (timers/watch) | **green** | soak/drift/nightly timers enabled (Persistent); pre-commit hook live; first mutants run grinding (529) |
| Legacy untouched | **green** | :4901 untouched, forwarder active, ocserve = only writer of its own DB |

**Cutover preconditions:** soak-gate PASS (+24 h) → then §15.5 re-run → your go on §15.5 cutover shape.

## 16. Immediate stopgap (independent)

Live 33 GB DB reclaim while ocserve is built: `VACUUM` (~21 GB back), rotate 577 MB logs, WAL
checkpoint, raise `cache_size`, `swappiness` 150 → 10. Optional; not part of ocserve.

## 16.5. Client behavior discovered in the field (2026-10-02, oc-remote)

**Cross-server SSE fusion**: `OpenCodeConnectionService` keeps an SSE connection to
**every saved server simultaneously** ("Maintains persistent SSE connections to one or
more servers"), all feeding **one `EventReducer` whose message/part maps are keyed by
`sessionId` only** (`EventReducer.kt:81,144` — `serverId` tracks session *ownership*,
never content; `ChatViewModel.kt:602-606` combines those flows without serverId
filtering). Consequence: a session that exists on two servers (imported copy + live
source) displays live events from **both** SSE streams in either server's view — the
user watched a legacy session stream live while the bound REST connection (ocserve)
returned the frozen import snapshot. REST requests follow the bound connection; live
content can come from the other. Implication for the delta bridge: REST freshness (K-SYNC)
makes the fusion consistent instead of contradictory; until then, sends from a view write
to that view's server and the two DBs diverge underneath a unified display.

## 16.7. `POST /session/search` contract (W1 — fork client codes against this)

```
POST /session/search       Content-Type: application/json
{ "query": string          // required, trimmed, 1..=512 chars
  "sessionID"?: string     // optional scope
  "limit"?: int            // default 50, clamped 1..=200
  "offset"?: int }         // default 0
→ 200 { "hits": [ { "sessionID", "messageID", "partID",
                    "role", "time", "snippet" } ], "truncated": bool }
→ 400 {"name":"BadRequest","data":{"message":"query must be ..."}}  (empty/oversized)
```
Semantics: case-insensitive **substring** (trigram ≥3 chars, LIKE ≤2 — identical
results either way); matches part payload JSON text; blobbed parts included;
`truncated=true` when more hits remain past limit+offset; snippet = ±80 chars
around the first match with ellipses; hits ordered by message time DESC.

## 16.9. Plugin-contract classes (2026-10-22)

The plugin surface is guarded by **capture, not inference**. `scripts/capture-hooks.sh`
loads a probe plugin into the reference implementation and records every v1 trigger with
its real `input`/`output`; `bench/hooks/normalise.py` compares key sets *and* value kinds
(a string where the contract says object is a break); `bench/hooks/order_check.py` asserts
the per-request order (`system.transform` → `chat.params` → `chat.headers`); and the
**active** probe proves the mutation is consumed (provider request, persisted tool part,
child env).

Named divergence:

| id | what | evidence |
|---|---|---|
| `D-HOOK-TRANSFORM-PER-TURN` | `experimental.chat.messages.transform` fires once per turn here, once per LLM request upstream (`prompt.ts:1255` is inside `while(true)` at `:1088`). The converted list is reused across tool rounds, which is what makes the trimmed/injected history survive to the end of the turn. | measured: 1 transform per tool turn vs the reference's 2 |

Guards: rule 47 (replay non-vacuity), rule 48 (corpus must invoke real hook names),
rule 49 (no hand-written hook payload literals).

### Hook liveness and plugin tools (2026-10-22)

| id | what | evidence |
|---|---|---|
| `D-HOOK-TIMEOUT` | Every hook has a budget. Upstream has none (`Effect.promise` awaits forever). Defaults: 60 s transforms/context/compaction, 180 s tool hooks, 300 s plugin tools; `OCSERVE_HOOK_TIMEOUT_MS=0` restores parity. | measured maxima: `v2.session.context` 15.3 s, `tool.execute.after` 30.0 s over 27 real prompts |
| `D-V2-SESSION-GENERATE` | The transient generate path exists (`POST /api/session/{id}/generate` runs the shared executor with `persist:false`), but the v2 `session.generate` hook is not dispatched. The one corpus plugin that registers it also registers `session.context`, which IS bridged, so the loss is the hook, not the plugin. | demand ledger: 1 declared, 0 invoked |
| `D-ZEN-TLS` | opencode.ai requests are sent over a BoringSSL TLS stack (`hyper-boring`) instead of reqwest/rustls. The free-tier gate fingerprints the ClientHello: the byte-identical body and headers pass from Bun/BoringSSL and return 429 `FreeUsageLimitError` from rustls, OpenSSL and curl (5-stack replay, 2026-10-25). Only `opencode.ai` takes this lane; every other provider keeps rustls. | 5-stack replay in `bench/zen-probe` (bun 200 / node 429 / curl 429 / openssl 429 / BoringSSL 200 with identical bytes); live trio `crates/ocserve-core/tests/zen_live.rs`; end-to-end prompt returns `ZEN_E2E` |
| `D-PLUGIN-TOOL-SHADOW` | A plugin tool that collides with a builtin (or another plugin tool) is not advertised. Upstream concatenates `[...builtin, ...custom]` and assigns `tools[item.id]`, so a plugin tool named `bash` silently replaces the builtin. ocserve's permission gate evaluates the tool NAME, so a shadow would hand `bash` authority to plugin code (confused deputy). The colliding tool alone is dropped (`ocserve_plugin_tool_skipped_total{reason="name_collision"}`); the plugin's other tools remain. | probed: `registry.ts:256` + `session/tools.ts:88-95`; `plugin_tool_cannot_shadow_a_builtin` (planted removal of the reserved check puts `SHADOW_MARKER` on the wire) |
| `D-TOOLS-DISABLED-EXECUTION` | `tools_enabled=false` (summarize, v2 generate, a tools-off finalize round) omits the tool schemas but is not an execution boundary: an unsolicited builtin/MCP tool call still executes. Plugin tools are the exception (their allow-list is empty). Pre-existing; recorded because the security review flagged it. | `prompt.rs` dispatch order; plugin-tool allow-list is per-request and empty when schemas are off |
| `D-HOOK-TOOL-ASK` | A plugin tool's intra-call `ask` is advisory: the permission gate decided the call as a whole, and an intra-tool ask cannot widen it. | CaMeL (arXiv 2503.18813): authority stays outside the untrusted component |

Dispatch no longer holds the sidecar owner lock across a hook await (upstream
interleaves at `await` points; ocserve serialized every session behind the
slowest plugin). Plugin-declared tools are advertised with schemas generated in
the plugin's own runtime and executed through the sidecar; `OCSERVE_PLUGIN_TOOLS=0`
is the kill switch. Demand for every declared hook is recorded in
`bench/plugins/demand.json` and enforced by guard 50.

## 18. Divergence ledger (single source)

Every `D-*` token that appears in code, a crate README or another document has
exactly one row here. `scripts/check-docs.py` fails a token that is used but not
declared, so a divergence cannot exist only in a comment. "open" rows are known
and accepted; "closed" rows are recorded history and must not be re-listed as
current anywhere.

| ID | Divergence | Status |
|---|---|---|
| `D-CATALOG-SCOPE` | A models.dev provider that is neither in config, auth, the credential table, nor enabled by one of its catalog `env` variables, and not named by a model pin or the built-in `opencode` tier, keeps its model bodies resident only when it is usable; every other provider stays as a metadata stub with an empty model map, so `/provider.all` and `/api/integration` still list it for the connect UI (upstream keeps the full catalog including every model body). `OCSERVE_MODEL_CATALOG=all` restores the full catalog. Kept providers keep their complete model map. The stub parse is never stricter than the full parse (wrong-typed fields degrade to absent), a scoped failure falls back to the full parse, and a catalog pinned by `OPENCODE_MODELS_PATH` is never deleted by the self-heal. | open |
| `D-V2-BOOT-CLOSE` | A claim orphaned by a process that died mid-turn is closed at boot with `session.execution.failed` (`type: "ExecutionAbortedError"`, flat upstream error shape) and released, so the client releases the turn and the session is usable. Upstream resumes the orphaned turn with a synthetic "server restarted" message (`restart.ts`); ocserve cannot resume a half-finished step. Admitted inbox rows stay pending and run with the next wake. | open |
| `D-AGENT-MODEL` | Compaction runs on the request's model; upstream honors a per-agent model pin (`agent.model`). | open |
| `D-BACKGROUND-NOOP` | `POST /api/session/{id}/background` records the request and returns 204; turns run tools inline, so there is nothing to background. | accepted |
| `D-BASH-SPLIT` | `bash_patterns::split_commands` approximates the shell (quote-aware only). Heredocs, `$( )`, backticks, `&>` and `2>&1` can split a sub-command, which can produce a slightly-off external-directory or arity ask. The tool still runs the whole command. | accepted |
| `D-PATCH-NO-GIT-DIR` | The v2 `patch` tool refuses any path whose first component is `.git`. Containment alone permits it (`.git/` is inside the project) but writing `.git/hooks/pre-commit` is a code-execution primitive that fires on the user's next commit, and no legitimate patch does it. Every other path goes through the same handle-verified `containment::create_within`/`open_within` primitive the file routes use, so `..`, absolute paths and symlinked components out of the tree are refused. | accepted |
| `D-SHELL-NO-FILE` | v2 `Shell.Info` requires a `file` string; ocserve keeps shell output in memory (bounded by `SHELL_OUTPUT_CAP` = 64 KiB) instead of spilling it to a file, so `file` names the path upstream would have written (`shell/<id>.log`) rather than one that exists. Output is served by `GET /api/shell/{id}/output`. | accepted |
| `D-SCOPE-CALLER-BASE` | **Decision (issue #67), 2026-11-25: no request-scoped containment base; the base is the session directory.** The v2 directory-scope routes (`/api/vcs*`, `/api/worktree`, `/api/vcs/init`) and the file routes resolve a caller-named directory, and that name comes from `?directory=`, `location[directory]`, `?projectID=` or `x-opencode-directory`. The resolved path is then verified against TWO fixed roots: the server working directory and `$HOME`, through the handle-based `containment::open_within` (Linux `openat2(RESOLVE_BENEATH)`, macOS `F_GETPATH`, Windows `GetFinalPathNameByHandleW` + `CompareStringOrdinal`). It is deliberately NOT verified against a base the request also supplies: if the same body/query could set both the target and the root it is checked against, containment would be self-referential and prove nothing. Every user-supplied git ref also carries `--end-of-options`, and every git invocation carries `-c core.fsmonitor=false -c core.hooksPath=/dev/null` with `--no-ext-diff --no-textconv` on diffs, because a client-named directory means the REPOSITORY config there decides what runs (measured: `fsmonitor` executes on `git status`, `diff.<driver>.textconv` on `git diff --patch`). Upstream has no containment at all here; this is stricter, and anything that later needs a narrower base must derive it server-side from the session row, never from the request. | accepted |
| `D-VCS-REF-STRICT` | `GET /api/vcs/diff?base=` rejects a value that is not a resolvable ref: no leading `-`, no control characters, no `..`, and it is resolved with `git rev-parse --verify --end-of-options`. Upstream forwards it to `git diff` as a positional argument, which lets `--output=/path` write a file and `--ext-diff` re-enable a repo's external diff driver. | accepted |
| `D-PLUGIN-SPAWN-LATCH` | A failed plugin sidecar spawn disables on-demand plugin discovery until restart (metric `ocserve_plugin_spawn_total{result}`). Upstream loads plugins at boot only, so there is no equivalent retry to match. | accepted |
| `D-LOCATION-PARAM` | The v2 `?location=…` parameter is ignored: every process serves one location, and the reference also echoes its own directory regardless of the value (`/api/vcs/status?location[directory]=/home` → `{"directory":"/tmp"}`, measured on 2.2.5). | accepted |
| `D-EVENT-TYPE-FILTER` | `GET /api/event?types=` streams every type; the filter would narrow server-side. No shipped client sends it (grep over the 2.2.5 TUI, app and web bundle). | open |
| `D-MODEL-TYPE-FILTER` | `GET /api/model?types=` is accepted and ignored; the response already carries every entry with its `type`, and the shipped clients filter locally. | open |
| `D-PROJECT-ARCHIVE` | Projects are not archivable in our store, so `GET /api/project?archived=` is accepted and ignored. Sessions do archive (`PATCH /api/session {archived}`). | open |
| `D-SHELL-OUTPUT-PAGING` | `GET /api/shell/{id}/output?cursor=&limit=` returns the whole bounded buffer (64 KiB cap) instead of a page. The web app re-reads on poll rather than resuming mid-stream. | open |
| `D-STATS-WINDOW` | `GET /api/experimental/session/stats` aggregates all history; `from`/`to`/`project`/`timezone`/`tools` are accepted and ignored. The TUI passes `from`+`timezone`, so its yearly view currently shows lifetime totals. | open |
| `D-EXPORT-SANITIZE` | `GET …/export?sanitize=` always exports unsanitized. No shipped client sends the parameter. | open |
| `D-TERMINAL-READ-LINES` | `GET …/terminal/read?lines=` returns the whole retained scrollback; the parameter is accepted and ignored. | open |
| `D-SESSION-DIFF-WINDOW` | `GET /api/session/{id}/diff` returns the full turn snapshot; `from`/`to`/`context` are accepted and ignored (the v2 TUI sends `context`). | open |
| `D-PTY-RESUME-CURSOR` | WebSocket PTY cursors are ignored on connect; the client resubscribes rather than resuming mid-stream. | open |
| `D-PTY-TICKET-QUERY` | The PTY `?ticket=` connect token is honoured from the marker header only; the query form is accepted and ignored. | open |
| `D-PERSISTENT-PTY-PARAMS` | `role`/`attachment_id`/`takeover`/`input_protocol`/`ticket` on the persistent-PTY connect route are accepted and ignored (single local client). | open |
| `D-CLIENT-MCP-TICKET` | `GET /api/experimental/client-mcp?ticket=` is accepted and ignored; the route serves the local client inventory. | open |
| `D-EXPERIMENTAL-SESSION-DIRECTORY` | `GET /experimental/session?directory=` is accepted and ignored; the listing is already scoped to the server's location. | open |
| `D-VCS-BRANCH-PAGING` | `GET /api/vcs/branch?search=&limit=` filters and truncates the branch list in memory rather than in git; fine for local branch counts. | accepted |
| `D-CONFIG-VAR` | A `{env:…}`/`{file:…}` that cannot be resolved degrades the load to defaults with a named warning; upstream aborts the config load with `InvalidError`. `{env:}` is honoured, literal keys pass through, `{file:}` resolves relative to the config dir and is JSON-escaped (issue #28). | accepted |
| `D-CONFIG-1` | Upstream has no config file watcher (invalidated only on its own write), so an external edit needs a restart there. ocserve applies it within one poll interval. | accepted |
| `D-CREDENTIAL` | The credential store is implemented (`GET`/`POST`/`PATCH`/`DELETE /api/credential`); only the OAuth code exchange is absent, so `connect/oauth` answers the probe's 401. | open (OAuth only) |
| `D-ENV` | Session environment variables are stored and injected into the bash tool's child env; they are never sent to the provider. | accepted |
| `D-EVENT-ALWAYSON` | The durable event log is on by default; upstream needs `persist: true` per session. | accepted |
| `D-ARTIFACTS` | The v2 `experimental.artifacts` family answers the reference's own `ForbiddenError` ("Artifacts are disabled; set experimental.artifacts in config"). ocserve has no artifact store, so unlike upstream the answer does not change when the config flag is on: shape-without-mutation is worse than a named refusal. | accepted |
| `D-HEAP-DUMP` | `POST /api/debug/heap-dump` satisfies the contract's 200 (`path`, `pid`, all five `memory` counters, `additionalProperties:false`) but the file it writes is a JSON memory report, not a V8 `.heapsnapshot`: a Rust process has no V8 heap, so `rss` is real and `heapTotal`/`heapUsed`/`external`/`arrayBuffers` are 0 rather than invented. Output goes under the server data dir, never the user's project. | accepted |
| `D-FS-WATCH` | `POST/DELETE /api/experimental/fs/watch` resolve the path inside the session location (an existing file 204s; outside the location or a directory is `FileNotFoundError`, as probed) and record the registration, but emit no `file.watch` events: ocserve has no file watcher. | accepted |
| `D-GENERATE-IMAGE` | `POST /api/experimental/generate/image` resolves the model against the live registry and answers `ModelNotFoundError` for an unknown ref exactly like the reference, then `UnsupportedModelError` for a known one: ocserve has no image-synthesis provider client. | accepted |
| `D-VOICE-TRANSPORT` | `POST /api/experimental/voice/session` validates the request (`model` string, `transport` the discriminated `VoiceTransportInput` union, unknown models 400 `Unsupported voice model`) then answers the reference's own 503 for a missing OpenAI credential: realtime voice needs an audio transport ocserve does not implement. `GET /api/experimental/voice/models` mirrors the reference's built-in models so a client's menu is populated. | accepted |
| `D-CLIENT-MCP` | `GET /api/experimental/client-mcp` requires `name` (Query decode) then answers the reference's BARE 400 (empty body — it expects a WebSocket upgrade); `POST .../token` answers its `ForbiddenError`. The feature hands a browser-side MCP client the tool surface, and ocserve runs MCP server-side. | accepted |
| `D-SCHEDULE-CHECK` (historical, schedule removed 2.6.3) | A schedule's `if`/`until` CONDITION check (shell or codemode sandbox) is validated, stored and returned, but NOT evaluated before firing: upstream's evaluator needs its codemode sandbox and permission flow. A row with a condition behaves as if it had none and fires on schedule. | accepted |
| `D-SCHEDULE-LEADER` (historical, schedule removed 2.6.3) | No leader lease. Upstream elects one firing process per database because auxiliary processes (`acp`, `--standalone`) share a data directory; ocserve is one server process per data dir and its single writer is already the serialization point, so an extra lease row would be dead weight. | accepted |
| `D-SCHEDULE-DISABLED` (historical, schedule removed 2.6.3) | The `experimental.schedules` flag is read from the process's loaded config, not per session location as upstream does. One server serves one config set; the runner re-reads it every pass, so enabling it through a config reload takes effect without a restart. | accepted |
| `D-SYNC-HISTORY-BOUND` | `POST /sync/history` returns `[]` for an EMPTY body and caps a request at 2,000 events / 4 MiB, filtered in SQL to the aggregates the caller names. The reference materialises whichever aggregates the map lists and, for `{}`, the ENTIRE log — 73,295 events / 542 MB on this database, which OOM-killed the server (kernel OOM at the 768 MB main cap). Upstream's own caller always sends the session ids it wants, so the empty-map dump is reachable only by a hand-written request. Truncation is silent because the contract response is a bare array with nowhere to put a flag; `ocserve_sync_history_truncated_total` counts it. | accepted |
| `D-WORKSPACE-ADAPTER` | `POST /experimental/workspace` validates like the reference (only `worktree` is a known adapter; it requires a git project; the body accepts only `id`/`type`/`branch`/`extra`) and answers a contract-valid `Workspace` with `directory: null` (it creates nothing, so it claims no path), but does NOT run `git worktree add` and does not persist the workspace: `GET /experimental/workspace` stays `[]`. Creating a real worktree is `POST /api/worktree`. Reference contrast: the reference's `create` runs the adapter and then WAITS up to 5 s for a `connected` event, so on this box it answers 400 `"Timed out waiting for global event"` — its own failure, not a shape to imitate. | accepted |
| `D-SAVED-PERM-SCOPE` | Saved permissions are written at BOTH scopes on an "always" reply: the per-session grant that answers the turn (K-ALWAYS) and the project-level `permission_saved` row (upstream `permission.ts:333`). Upstream writes only the project row because its evaluation reads that set; ocserve's gate evaluates session grants, so the session write is what makes the reply take effect immediately. Listed and edited through the same v2 routes. | accepted |
| `D-SCHEDULE-CRON` (historical, schedule removed 2.6.3) | A 5-field `cron` spec is evaluated by an in-tree minute walker (`next_cron_ms`: `*`, `*/n`, and plain values per field, 0 and 7 both Sunday) rather than upstream's full `Cron` parser, so named months/weekdays and ranges (`MON`, `1-5`) are not accepted. The schedule fires like any other. | accepted |
| `D-V2-DOMAIN-TRANSFORM` | The v2 `vcs` / `worktree` / `websearch` plugin domains are bound for every verb ocserve serves, but their `transform`/`reload` editor hooks are accepted and recorded without effect: upstream lets a plugin REPLACE the git/worktree/search provider wholesale, which is not an HTTP route and has no ocserve equivalent. Recorded so a plugin that registers one is not told a capability exists that does not. | accepted |
| `D-V2-EVENT-SUBSCRIBE` | `ctx.event.subscribe` accepts a callback function only. Upstream's `{ signal }` async-iterator options form is NOT bridged: a non-function throws this named error at registration (`setup`), so a plugin learns the gap at the call site instead of flooding delivery with `TypeError: cb is not a function`. | accepted |
| `D-PLUGIN-RUNTIME-NOT-FOUND` | The plugin runtime must resolve to an absolute path on PATH or `~/.bun/bin`. A missing runtime is a named spawn-time error rather than a bare program name handed to the containment shell, which would repeat the PATH lookup in a child `sh -c … exec "$@"` and die with `exec: node: not found` / exit 127. | accepted |
| `D-GOAL-NO-BACKGROUND-SHELLS` | The goal judge never sees a running background shell. `ShellRegistry` now carries an owning `session_id` and `list()` emits it, but no serving route populates it (`POST /api/shell` has no session, and `/api/session/{id}/shell` runs a tool-less turn instead of registering a shell), so `after_turn` still reports "no background shells" and `wait` is rejected. Upstream offers `wait` while a session shell runs and pauses after 30 minutes of silence. Consequence: goal waits are impossible here; the reviewer judges on evidence instead. The filter and the `WAIT_LIMIT_SECS` constant are kept and documented so the mechanism starts working the day a route attributes its spawns; the timer is not implemented because it would be dead code today. | accepted |
| `D-GOAL-REVIEW-CAP` | At most 128 goal reviewer tasks can be pending or running. When the bounded registry is full, a new wake is counted (`review_deferred`) and retried by the single retry owner with doubling backoff (2 s to a 60 s cap, 6 attempts); if capacity never frees the goal is PAUSED with an operator-visible reason instead of stalling silently. Before this row was rewritten the only retrigger was the next human turn, which is exactly the overnight-goal failure mode. | accepted |
| `D-GOAL-CHANGED` | The goal RPC emits no `changed` event (upstream publishes one on every goal write from the built-in plugin's `rpc.events`). No shipped client subscribes at 2.2.5: greps of the app, TUI and CLI find zero consumers, and `get` is polled by nothing either — the state is only ever written by our own loop. Named so a future client that needs the event is a small addition, not a discovery. | accepted |
| `D-GOAL-REVIEWER-ACCOUNTING` | The reviewer call is transient (no session writes, exactly like upstream's `session.generate`), so its tokens and cost do NOT land in the session meter. Whether upstream bills them is unprobed: comparing would need a live paid model turn on the reference. Until probed, this row is the honest statement of our behaviour rather than a claim of parity. The spend is not unattributed: `RunOpts::attribution_session` makes the reviewer count into `ocserve_transient_tokens_total{owner="session"}`. | accepted |
| `D-GOAL-RPC-PRECEDENCE` | `POST /api/rpc/opencode.goal/get` is answered from ocserve's own `session_goal` table BEFORE any plugin dispatch, so a user plugin registering the same RPC id would be shadowed. Upstream's built-in plugin registers the id first, and no plugin on either side registers it today, so the observable behaviour is identical. | accepted |
| `D-GOAL-V1-SURFACE` | The goal loop is a v2 feature upstream (first shipped at 2.2.1, where it is a built-in plugin). ocserve implements it natively and exposes the COMMAND on both surfaces, so a 1.x client can drive it too. That is additive: upstream 1.19.6 has no `goal` command at all, and a client that never types `/goal` sees no difference. | accepted |
| `D-TIMEOUT-STALL` | Timeout budgets: first real data 300 s (matches upstream `headerTimeout` default 300_000 ms), then a 120 s silent-stream budget where upstream `chunkTimeout` also defaults to 300 s. The tighter mid-stream budget is deliberate reliability (`OCSERVE_PROVIDER_STALL_SECS` raises it). CORRECTION 2026-11-04: the bump analysis claimed `timeoutFetch` was new in 1.19.5 — it exists at 1.18.31; 1.19.5 refactors it and applies it to ai-gateway's own clients. The wire axis is unchanged for us. Per-provider `options.headerTimeout`/`chunkTimeout` from config are not yet threaded (env only). | accepted |
| `D-HEADERS-FAMILY` | The provider session-header family is chosen by `is_zen()` (the only `opencode*` endpoint the registry installs). A config provider whose id starts with `opencode` but whose baseURL points elsewhere would get the `x-session-affinity` family, where upstream keys off `providerID.startsWith("opencode")` (request.ts:187). | accepted |
| `D-FIND-IGNORE` | `/find` uses an explicit exclude list where upstream discovers ignores from `.gitignore`. | open |
| `D-FORK-1` | `session.created` fires after the copy completes; upstream publishes before cloning, so a client reacting to the event can read a partial session. | accepted |
| `D-FS-CONTAIN` | Filesystem routes resolve and verify through a handle (`openat2`/`F_GETPATH`/`GetFinalPathNameByHandleW`); a path outside the allowed root is refused rather than lexically rewritten. | accepted |
| `D-MODELS-1` | No embedded model-catalog snapshot, so a first boot with no network and no cache has an empty catalog. | accepted |
| `D-MODELS-2` | The fetched catalog is parse-validated before it replaces the previous file. | accepted |
| `D-MODELS-3` | Catalog paths stay `$HOME`-based; the XDG environment variables are ignored, matching the rest of the runtime path resolution. | accepted |
| `D-PARITY-METRICS` | Upstream has no public `/metrics` (it serves the SPA there), so differential harnesses report ocserve's counters and `n/a` for the reference rather than a fabricated zero. There is nothing to compare metric-by-metric. | accepted |
| `D-PLATFORM-XDG` | Data and config roots stay XDG-shaped on macOS and Windows, which is both upstream's own resolution and the choice that does not orphan an existing database. | accepted |
| `D-PLATFORM-UNVERIFIED` | A platform shipped without a differential run against its own freeze binary. | closed (macOS and Windows each ran `pair-check` against their own binary) |
| `D-PLUGIN-INVENTORY` | `/api/plugin` served an empty list while plugins were loaded. | closed |
| `D-PROMPT-BUDGET` | Prompt history is tail-weighted to an 8 MiB byte budget; upstream sends the whole session. Oldest messages are dropped first, newest always kept. | accepted |
| `D-PROMPT-LOAD` | History is loaded as a provable `seq` suffix (O(8 MB)) with a full-load fallback, instead of reading the whole session. | accepted |
| `D-PROV-SECRETS` | Provider `settings` carry non-secret values only; API keys stay in config and never appear on the v2 wire. | accepted |
| `D-PTY-1` | The PTY output cursor counts UTF-16 code units (JS `chunk.length`), and the connect-token accepts a request with no `Origin` header (safe on loopback). | accepted |
| `D-PTY-2` | The `workspace` query is ignored: one directory per server. | accepted |
| `D-REPORT` | A few internal report documents use a different shape than the shipped tool output (diagnostics only, no model-facing surface). | accepted |
| `D-REVERT-EVENTS` | The inner `session.revert.*` payload is `{sessionID, info}`; the outer event envelope matches every other event. Clients read `event.type` and resync. | accepted |
| `D-REVERT-NODELETE` | Revert restores files, reverts tool `patch` parts and marks history; rows are kept, not deleted. | accepted |
| `D-RPC` | No constructible state enables v2 RPC upstream either, so an unregistered id answers the byte-exact 400 `rpc.unavailable`. | closed |
| `D-SHARE-NOBACKEND` | `POST /session/{id}/share` returns the Session record, but no hosted share backend exists, so `share` is never set. | accepted |
| `D-SKILL-FILES` | Skill content ships inline, so the v1 file-list sampler is skipped. | accepted |
| `D-SNAP-GC-PROC` | Snapshot `gc --prune=7.days` runs on an in-process hourly tick rather than an Effect-scoped fiber. | accepted |
| `D-SNAP-NOOP-NONGIT` | A non-git project has snapshots disabled, so revert does not restore files there. | accepted |
| `D-SNAP-RUST-GIT` | Snapshots shell out to the host `git` binary (as upstream does) rather than linking libgit2. | accepted |
| `D-TASK-BACKGROUND` | `task` runs in the foreground; background subagents are refused with that reason. | accepted |
| `D-TITLE-1` | ocserve derives a session title from the first user message; the frozen v1 server never generates one. | accepted |
| `D-TOKENS-FORK` | A forked session copies the messages but starts its usage row at zero; upstream nets the cloned step usage. | accepted |
| `D-TOKENS-PARTDELETE` | Deleting or patching a part does not subtract from the session usage row; upstream applies `-1` on PartRemoved. | accepted |
| `D-TOOLS-SHELL-PROFILE` | The bash tool now resolves the SAME shell for its description and its spawn (`config.shell` > `$SHELL` > platform fallback, fish/nu denied), but it does not replicate upstream's per-shell login/rc argument forms: upstream's shell TOOL spawns `ChildProcess.make(command, [], {shell})` (a plain `<shell> -c`), while its `!` command path uses `Shell.args()` with `-l` plus an rc-sourcing wrapper. We implement the former for both. Consequence: a zsh user gets `zsh -c`, so `~/.zshenv` is read (as measured on this host: `cargo` resolves) but `~/.zshrc` is not. Named rather than silently assumed. | accepted |
| `D-V2-AISDK` | The v2 AI-SDK adapter is Effect-specific; ocserve has its own provider client. | accepted |
| `D-V2-DOMAIN` | A v2 plugin hook on an unbridged `ctx` domain throws a named `notBridged` error instead of silently doing nothing. | accepted |
| `D-V2-PERM-EVAL` | `permission.evaluate` is not bridged as a v2 hook; the server's own gate is authoritative. | accepted |
| `D-V2-RPC-EVENTS` | `rpc.events.emit` is not bridged: there is no v2 RPC event SSE surface. | accepted |
| `D-V2-SESSION-LIFECYCLE` | Transport-level v2 hooks (`model.request`, `http.*`, `retry`, `title`, `generate`) are not bridged. | accepted |
| `D-V2-DRAIN-CAP` | At most 128 v2 sessions may hold an active drain slot. A request that needs a new slot receives `ServiceUnavailableError` before its inbox row is written; a background wake source takes a slot only if one is free (the scheduler retries on its next pass rather than blocking its serial loop). This bounds the per-session drain task registry and preserves durable admitted work. It is a COUNT bound: concurrent turns are additionally capped at 64 by `MAX_PROMPT_LOCKS`, so the worst-case history held in memory is min(128, 64) x `PROMPT_HISTORY_MAX_BYTES`. | accepted |
| `D-V2-STORAGE-MEM` | `ctx.storage` is in-memory for the life of the sidecar; it is not disk-backed. | accepted |
| `D-V2-SESSION-GENERATE` | The transient generate path runs, but the v2 `session.generate` hook is not dispatched. | accepted |
| `D-V2-TOOL-EDITOR` | `tool.transform` registers and records, but the tool registry is static, so it is not applied; `tool.list` returns `[]`. | closed (the callback runs against a live editor; added tools are advertised with their JSON Schema and dispatched; a disposed registration removes its names) |
| `D-V2-UNION` | One port serves both wire shapes; no client sends a version discriminator. | accepted |
| `D-V2-WS` | Experimental WebSocket hooks register but are not dispatched. | accepted |
| `D-VIEW-NOWATERMARK` | View records and their 204s are served without tracking a read watermark. | accepted |
| `D-WEBFETCH-MD` | Markdown conversion of fetched HTML is implemented locally rather than with upstream's turndown, so edge-case formatting can differ (the fetch itself is identical). | accepted |
| `D-WEBSEARCH-PARTIAL` | Tavily and Exa are implemented directly; Firecrawl, Parallel and TinyFish return the same backend-failure envelope upstream emits when its own backend fails, never fabricated results. | accepted |
| `D-WIN-LONGPATH` | Paths beyond `MAX_PATH` are rejected rather than transparently prefixed. | open |
| `D-WIN-WAL-NETWORK` | A data directory on a network filesystem is refused at boot rather than degraded. | accepted |
| `D-MACOS-TRIM` | `trim_heap()` is a no-op off glibc unless measurement justifies otherwise. | open |
| `D-TOOLS-TASK` | The `task` subagent tool was advertised by the frozen provider but not implemented. | closed (the tool runs on the shared executor with a depth guard) |
| `D-PERM-SOURCE-KEY` | The permission `source` object uses different keys per contract line: the v1 (1.19.5) SDK type `PermissionV2Source` is `{type,messageID,callID}` while v2 (2.2.5) `Permission.Source` is `{type,messageID,id}`. ocserve emits `id` on the v2 wire and `callID` on the v1 wire; the gate stores the call id under `callID` and each projector renames it. A body cannot satisfy both schemas because both are `additionalProperties:false`. | open |
| `D-PERM-EVENT-NAME` | Upstream 1.19.5 names the v2 permission event `permission.v2.asked`; 2.2.5 names it `permission.asked`. ocserve keeps the v1 name `permission.asked` on every stream and projects the v2 *payload* on `/api/event`, so a 1.19.5-era consumer that dispatches on `permission.v2.asked` will not see it. No shipped 1.19.5 client dispatches on that event: the TUI refreshes permissions over REST, and the web app's adapter maps `permission.v2.asked` only when the server sends it. The 1.19.5/2.2.5 web app also probes `/global/health` first and treats any `{healthy:true}` answer as a v1 server (`server-protocol.ts`), so against ocserve it subscribes to `/global/event` and consumes the v1 payload — the v2 permission frame is reachable only from a client that calls `/api/event` directly. | open |
| `D-V2-INTERRUPT-STATUS` | `/api/session/{id}/interrupt` is in BOTH frozen contracts: v1 declares 204, v2 declares a 200 `SessionInterruptResponse`. One handler cannot return both, and the route is not in the v2-only table, so a v2-disabled server now answers 200 where its own v1 contract says 204. No shipped v1 client calls it (the 1.19.5 v1 SDK uses `/session/{id}/abort`), so the impact is contract-visible only. | open |
| `D-PROV-ENDPOINTS` | This server can only speak the OpenAI chat-completions dialect, so a provider is prompt-ready only when its configured base URL or a catalog `api` on an OpenAI-shaped `npm` resolves (`@ai-sdk/openai-compatible`, `@ai-sdk/openai`, `@openrouter/ai-sdk-provider`), or when it is one of two documented overrides (`openai`, `mistral`) whose catalog entry carries no `api`. Anthropic-shaped catalog providers therefore do not appear in the v2 provider/model lists, because advertising them produced requests in the wrong dialect (nine providers on main). Upstream implements a per-provider SDK adapter instead. | accepted |
| `D-V2-PERM-REPLY-BODY` | `/api/session/{sessionID}/permission/{requestID}/reply` exists in both frozen contracts with different required bodies: 1.19.5 declares `{reply}`, 2.2.5 declares `{decision}` (same `once|always|reject` vocabulary, both 204). The 1.19.5 v2 SDK sends `reply` to this exact URL, so the handler accepts either key (decision wins when both are present) and keeps the frozen 204. | accepted |
| `D-TOOL-EXIT-STATUS` | A non-zero bash exit sets `error: true` in the tool layer, so the part is persisted with `status:"error"`; the frozen 1.19.5 `core/tool/bash.ts` instead returns `status:"completed"` with `metadata.exit`, while `tool/shell.ts` (the legacy shell wrapper behind `--version`-gated routes) appends an exit notice and also completes. The user's upstream database shows 0 of 15,824 completed bash parts with a non-zero exit and 1,665 `status:"error"` bash parts whose text is an abort, a permission rejection, a validation failure or an unmapped 404 — no exit-code text — so upstream does not represent a plain non-zero exit as an error. ocserve's loop guard, error-storm detector and model-facing `Error:` framing all key on the flag, and the flag's behaviour is what shipped clients already render; flipping it on an ambiguous source reading would change three behaviours at once. Recorded, not changed. | open |
| `D-MEDIA-UNSUPPORTED-TEXT` | A file part whose mime the provider dialect cannot encode (e.g. `.docx`) is replaced with an explanatory text part. Upstream's openai-compatible SDK throws `UnsupportedFunctionalityError` instead, which fails the turn — and because history is re-encoded on every later turn, one such attachment would fail every future prompt in that session. The substitution mirrors upstream's own `unsupportedParts` text pattern so the model is told what it cannot see. | accepted |
| `D-V2-ASK-DUAL` | Under `OCSERVE_V2=1` the `question` tool registers the SAME ask in both the v1 question gate and the v2 form gate and emits `question.asked` and `form.created`, because the 1.19.5 freeze and oc-remote render the v1 surface while Paseo/2.2.5 render the form surface. Whichever surface answers first settles the other; the form-row `pending` transition dedups the partner event. Upstream has one surface per era, so serving both generations at once is additive. | accepted |
| `D-V2-INTERRUPT-ADDS-V1-EVENTS` | A v1 session abort now also publishes `permission.replied` / `question.rejected` for asks that were pending, and `form.cancelled` when a v2 form exists. Upstream's abort does not emit ask-settlement events (the cancelled path simply drops), which leaves clients with a dead card; ocserve emits them so the card clears. Additive only: unknown event types are ignored by every shipped client, and the event validator allowlists the `form.*` family (absent from the 1.19.5 union, present in 2.2.5). | accepted |
| `D-V2-PROMPT-BODY` | `/api/session/{sessionID}/prompt` exists in both pins with different bodies: 1.19.5 declares `{prompt:{text,files,agents}, delivery, resume}` and 2.2.5 flattens `text/files/agents/skills/metadata` to the top level. The decoder lifts the nested form onto the flat shape (explicit top-level fields win when both are present), so a 1.19.5 v2 SDK call no longer 400s on a body its own contract declares valid. | accepted |
| `D-V2-LEGACY-AUTH` | OpenCode 2.x credentials stored as OAuth (`type:"oauth"`) in the shared credential database are not ingested: only active `type:"key"` rows become an auth source. OAuth flow (token refresh, expiry) has no ocserve equivalent. | accepted |

Historical rows kept for the tokens' own history, all closed: `D-GENERATE-EPHEMERAL`,
`D-REVERT-NOSNAP`, `D-VCS-NOAPPLY`, `D-HOOK-*` items are in §16.9 and
`D-PERM-*` items are in §17.

---

## 17. oc-remote route coverage (exhaustive client audit)

Source: static extraction of all 58 route templates + call graph from
`~/src/oc-remote` (`OpenCodeApi.kt` + callers), diffed against ocserve's router.
Status codes: **live** = implemented + tested this session; **probe-by-design** =
the client probes for MiMoCode extensions; vanilla opencode also 404s, so our
404 *is* freeze behavior; **out** = explicitly out of MVP scope with reason;
**batch N** = follow-up batches from the 2026-10-03 audit, since implemented (the status cells below carry the final state).

| Route (oc-remote) | Method | Status |
|---|---|---|
| `/global/health` `/global/event` `/path` `/project` `/project/current` `/project/{id}/directories` `/agent` `/command` `/config` `/config/providers` `/provider` `/session` `/session/{id}` `/session/{id}/message` `/session/{id}/prompt_async` `/session/status` `/experimental/session` `/experimental/workspace` `/mcp` `/permission` `/permission/{id}/reply` | GET/POST/… | **live** (M0–M5 core) |
| `/session/{id}/children` `/session/{id}/todo` `/session/{id}/abort`, `DELETE /session/{id}`, `PATCH /session/{id}` | GET/POST/DELETE/PATCH | **live** (Batch 1) |
| `DELETE/PATCH /session/{id}/message/{mid}`, `DELETE/PATCH …/part/{pid}` | DELETE/PATCH | **live** (Batch 1) |
| `/file`, `/file/content`, `/find/file`, `/find` | GET | **live** (Batch 2: scope-guarded fs reads, bounded walk, single-spawn grep) |
| `/question`, `/question/{id}/reply|reject` | GET/POST | **live** — full question tool flow: QuestionGate rendezvous, asked/replied/rejected events, v1 output formatting, oc-remote empty-body reject; live tailnet E2E (`GOT=Blue`) |
| `/session/{id}/task`, `/session/{id}/actors`, `/bash-interactive`, `/workflows` | GET | **probe-by-design** — no v1 route exists upstream either (verified in v1 httpapi groups); client tolerates the absence |
| `/session/{id}/command` `/session/{id}/shell` | POST | **live** — command = v1 template expansion ($N/$ARGUMENTS/append rules) + session.error SSE on unknown; shell = direct bash exec (no model), synthetic-user + assistant/bash messages, cost 0 |
| `/session/{id}/summarize` | POST | **live (W3)** — probe bytes: 200 `true`; probe shape: empty user marker (parts=[]) with last-user agent + summarize model, assistant summary follows; port = one transient text-only turn (ocserve-core::compact = v1 buildPrompt+serialize verbatim), sync, try_lock→409; divergences: no compaction-state/history filter, no info.summary marker (TESTING §1.6) |
| `PATCH /config` `PATCH /global/config` | PATCH | **live (W4)** — echo payload, shared-file default (overlay via env), reloader swap; see K-CONFIG |
| `POST /mcp/{name}/connect\|disconnect` `DELETE /mcp/{name}/auth` `PUT/DELETE /auth/{providerID}` `GET /provider/auth` `POST /global/dispose` | mixed | **live (W5)** — see K-ADMIN; auth writes ocserve overlay; GET mcp auth/callback routes intentionally absent (no OAuth servers → SPA HTML, documented) |
| `GET /event` | GET | **live (2026-10-03)** — alias of `/global/event` (upstream serves `/event`,`/global/event`,`/api/event` from ONE handler, public.ts:155); golden `event_alias_is_byte_identical_to_global_event` |
| `/session/{id}/diff` | GET | **live (K-TUI-SURFACE, 2026-10-09)** — the earlier "out" row was STALE and wrong: the 1.18.31 **TUI** hydrates the session with `Promise.all([…, session.diff])` (sync.tsx:602) and its sidebar `SidebarFiles` consumes the result. Unbound, the catch-all served HTML and the sidebar crashed. Now returns the freeze shape `[]` — a **session-level** diff is `[]` unless a messageID is given (then the message's stored `summary.diffs`); the client's empty call is the session-diff convenience path. `D-REVERT-NOSNAP` REMOVED (SNAPSHOT.md): the snapshot engine now backs revert + per-message diffs |
| `/skill`, `/find/symbol`, `/file/status`, `/vcs`, `/vcs/status`, `/vcs/diff`, `/vcs/diff/raw`, `/vcs/apply` | GET/POST | **live (K-WEBUI-PERF + K-TUI-SURFACE + SNAPSHOT)** — `/skill` bare array, `/vcs*` freeze git shapes, `/file/status`+`/find/symbol` → `[]` (no LSP engine). `/vcs/apply` now real: `git apply` in the session directory (success→`{applied:true}`, non-git→`reason:non-git`, rejected→`reason:not-clean`); **`D-VCS-NOAPPLY` REMOVED**. The 2026-10-03 "zero oc-remote callers → out" reasoning missed the **TUI**, which calls `/vcs/status`,`/vcs/diff` and `/skill` |
| file watcher / `file.watched` events | — | **parked (2026-10-03, evidence)** — zero consumers in either client (oc-remote: no `file.*` event handling anywhere; ocserve bus unbounded-watched upstream). Reopen on TUI hit-set evidence or a consumer request |
| manifest defer dispositions (audit 2026-10-03) | — | `mcp` **flipped live** — re-recorded as connected-state `keys_subset` (status-keys only: improvement-safe, missing status = health-regression signal; M0 record captured pre-PATH-fix error state); `provider_auth` defer relabeled **`divergence:K-ADMIN-api-key-only`** (route live, shape diverges by design); `api_model|provider|skill|integration` relabeled **`out`** (M2 milestone labels were stale — never shipped, TUI-tolerated, not oc-remote). Replay after audit: **26 pass / 0 fail** |
| `/pty` + `/pty/{id}` + `/pty/{id}/connect` + `/pty/shells` | mixed | **live (K-PTY)** — full PTY group ported (see bench/pty/PTY-PLAN.md); web-UI integrated terminal works |
| `/provider/{id}/oauth/authorize` `/provider/{id}/oauth/callback` | POST | **shape-only** — routes bound, answer the freeze 400 `{"name":"BadRequest","data":{}}` for non-OAuth providers; real OAuth login flows out of MVP (PLAN §2) |
| `/mcp/{name}/auth/authenticate` `/mcp/{name}/auth/callback` | POST | **shape-only** — bound; unknown server → 404 `McpServerNotFoundError`, known → 400 `McpUnsupportedOAuthError` (freeze-probed shapes); no OAuth-capable MCP servers exist in practice |
| `/instance/dispose` | POST | **live** — freeze returns `true`; ocserve publishes server.instance.disposed (same as /global/dispose) |
| `/global/config` | GET | **live (K-WEBUI-PERF)** — freeze shape = /config minus instance-scoped keys (`agent`/`command`/`mode`/`username`); served from the wire cache with negotiation + ETag. Probed key diff 2026-10-08 |
| `/vcs` `/vcs/status` `/vcs/diff` `/vcs/diff/raw` | GET | **live (K-WEBUI-PERF)** — freeze git shapes (info/FileStatus[]/FileDiff[]/raw text); bad `mode` → 400 Query envelope; one batched tracked patch + single status/numstat spawn (never per-file), 10 MB total cap. `/vcs/apply` **out** (write path, zero web-bundle call sites) |
| `/file/status` `/find/symbol` | GET | **live (shape-only)** — freeze returns snapshot-engine files / LSP symbols; with neither engine the honest shape is `[]`, which the web UI tolerates (it only checks length) |
| web-UI performance program | — | `bench/webui/WEBUI-PLAN.md` — compression (precomputed br/gzip wire variants + dynamic JSON + lazy asset cache), ETag/304 validators, session-list scaling (`limit`/`roots`/`search`/`start`), route closure. Boot wire 9.10 MB → 1.03 MB (br). Guard rule 17 (embedded-bundle ⊆ frozen spec) |
| `/session/{id}/share` (POST/DELETE) | POST | **live (shape)** — returns the Session record (freeze shape). No hosted share backend; divergence **D-SHARE-NOBACKEND** (share field never set). Was wrongly "out/404 tolerated" — freeze answers 200 with the record |
| `/session/{id}/revert` `/session/{id}/unrevert` `/session/{id}/diff?messageID=` | POST/GET | **live (SNAPSHOT.md, K-SNAPSHOT)** — real file-restoring revert: snapshot the worktree, restore pre-turn files, revert the tool `patch` parts, compute + persist per-message `summary.diffs` + session `summary`, emit `session.diff`, set the marker; busy→409. `unrevert` restores the snapshot + clears. The next prompt runs `revert.cleanup` (drop the range + clear the marker). **`D-REVERT-NOSNAP` REMOVED**. v2 `stage/clear/commit` + `session.next.revert.*` events likewise real |
| `/session/{id}/fork` | POST | **live** (K-FORK) — freeze session.fork ported (session.ts:691). The earlier "out, 404 tolerated" row was STALE: oc-remote defines `forkSession` (OpenCodeApi.kt:551) with 3 UI call sites (ChatScreen.kt:2074/2298/2552 → ChatViewModel.kt:2284) and shows a "fork failed" snackbar on 404 — a dead feature, not a tolerated probe |
| `/api/session/{id}/agent|model|prompt` | POST | **live (K-TUI-SURFACE, 2026-10-09)** — the earlier "out" row was wrong for the **TUI**: its `DataProvider`/session view call the full `/api/*` v2 group. All bound; `prompt` shares the single `run_prompt` executor with v1 (no duplicated loop) |
| `/experimental/workspace` `/project/{id}/directories` | GET | live; call graph UNUSED by client but served (freeze) |
| `/session/{id}/message` (collection DELETE) | — | not a route: the client's second `.delete` was temp-file cleanup (static call graph false positive) |
| permission semantics (K-PERMISSION) | — | **live (2026-10-09)** — upstream-parity: write/apply_patch asked as `edit`; bash per-subcommand `patterns` + arity-prefix `always` grants (ARITY table pinned from the tag); `external_directory` gate for out-of-worktree paths; reply cascade (reject fails siblings; always grants rules then auto-approves covered pending); hard deny stops the turn (`OCSERVE_CONTINUE_ON_DENY=1` to continue). |
| **D-PERM-V2-MODEL** | — | **named divergence** — freeze's V2 permission oracle uses V2-native agent rules and returns `allow` for the V1 built-ins (`doom_loop`, `question`, `plan_*`) that its OWN V1 tool loop asks/denies (V1: `doom_loop: ask` vs V2 oracle: `allow`). ocserve's v2 route reports its real V1 tool-loop behavior (self-consistent). The differential matrix is scoped to the config-driven flat-action model where both agree. Reproduce: fixture config + `gen-vectors.py`. |
| **D-PERM-ASK-DIFF** | — | **named divergence** — the `diff` string in `edit`/`write` ask metadata is rendered with `similar` (line diff) plus a verbatim port of upstream `trimDiff` (`edit.ts:646`). Hunk arithmetic, headers, content and indentation trimming match the reference on every case in `bench/permission/1.18.31.tool-asks.json`; where two Myers diff alignments are equally valid, upstream's `diff` npm package may pick a different one than `similar`, so the text can differ while the change set is identical. The tool-oracle compares the text too, so any case where this bites becomes a red gate and gets a recorded exception rather than silent drift. |
| **D-PERM-V2-SUBPATTERN** | — | **named divergence** — freeze's V2 permission oracle honors flat action rules (`edit`/`read`/`bash`) but ignores sub-pattern rules, unlike V1. The `permission-check.sh` differential is scoped to the shared flat-action model. |
| **D-V2-TOOLS** | — | **implemented** — with `OCSERVE_V2=1` the model-facing tool surface is the v2 one: `shell` (was `bash`), `subagent` (was `task`), `patch` instead of `edit`+`write` for GPT-family models (upstream `patch.ts` context hook), plus `websearch`. Schemas are the live 2.2.6 capture (`crates/ocserve-tools/assets/provider-tools-v2.json`); the `shell` description is re-rendered for the running host. v1 names still execute if a client sends them. |
| **D-V2-CODEMODE** | — | **named divergence** — v2 advertises an `execute` tool that runs JavaScript in a confined Code Mode VM and exposes the remaining tool catalog through it (`tools.*`). ocserve advertises the directly executable tools and does NOT advertise `execute`; a v2 client still gets a working tool set, but Code-Mode-only tools (opencode session/worktree/artifact/schedule/MCP-resource namespaces) are absent. Revisit when a JS runtime is allowed on the server path. |
| **D-V2-IMAGE-GEN** | — | **named divergence** — `experimental_image_generate` is captured but not advertised: ocserve has no image-generation backend. |
| **D-V2-FLAG-TOOLS** | — | **named divergence** — v2 gates `todowrite`, artifact and schedule tools behind release flags (off in the release channel; the default capture therefore has no `todowrite`). ocserve keeps its v1 `todowrite` executable but, under v2, advertises the release default (no todowrite). Setting `OPENCODE_FLAGS=all` in v2 does not add the artifact/schedule/opencode namespaces (they are `D-V2-CODEMODE` territory). |
| **D-V2-BACKGROUND-SHELL** | — | **named divergence** — v2 `shell` accepts `background: true` and notifies the session when the job finishes. ocserve runs tools inline (D-BACKGROUND-NOOP), so a background request fails loudly and the model is told to run it in the foreground; `workdir` is supported. |
| **D-V2-SUBAGENT-MODEL** | — | **named divergence** — v2 `subagent` accepts a `model` override. The child runs the configured subagent's own model (the shared executor's contract); the field is ignored rather than silently resending a different model than the client displays. |
| **D-V2-CONFIG** | — | **implemented** — config discovery is the v2 one: global `opencode.json` + `opencode.jsonc` (JSONC wins), project tree `.opencode/opencode.json(c)` from the git worktree root (or the filesystem root outside a repo) to cwd, plus `~/.opencode` as a directory source, and normalization of `providers`/`agents`/`commands`/`permissions`/`mcp.servers`/object-`model`/`experimental.subagent_depth`. `PATCH /config` writes an existing `.jsonc` (a fresh `.json` beside it would be shadowed). Still not read: `references`, `skills` URL sources, `.claude`/`.agents` skill compatibility directories, `policies` (named gaps, not silent). |
| **D-V2-WEBSEARCH-KEY** | — | **named divergence** — the v2 `websearch` tool reads its backend key from `TAVILY_API_KEY`/`EXA_API_KEY` or the legacy `auth.json`; the stored credential table (the `/api/websearch` path) is not consulted by the tool executor. No key → the tool is not advertised, matching upstream's provider-required state. |
| **D-V2-CONFIG-WRITE-COMMENTS** | — | **named divergence** — `PATCH /config` targets an existing `opencode.jsonc` (correct precedence) but rewrites it as plain JSON, so `//`/`/* */` comments in that file are not preserved. Upstream applies text edits that keep them. The values are correct; only comments are lost. A comment-preserving writer needs a JSONC AST and is not in this change. |

### 18.1 2.6.3 additions (v2 bump 2.2.5 -> 2.6.3)

| Token | Status | Reason |
|---|---|---|
| **D-AUTOMATION-SUBAGENT** | named divergence | A prompt automation whose `to` is `{subagent}` is accepted and stored like upstream, but executing it records an honest `failed` outcome instead of spawning a child session; the shared executor only sends prompts into an existing session. |
| **D-AUTOMATION-TZ** | implemented | Wall-clock automation times without a numeric offset are converted using the host TZif zoneinfo database for the named zone (DST transitions included); explicit RFC3339 offsets are exact and `in <duration>` is relative to now. |
| **D-AUTOMATION-CRON** | implemented | A 5-field cron expression supports `*`, `*/n`, lists, ranges, stepped ranges and JAN-DEC/SUN-SAT names (7 = Sunday); the next slot is computed in server-local minute granularity. |
| **D-AUTOMATION-CODE** | named divergence | A `code` automation action (Code Mode JS) is stored/listed; executing it (tick or manual `/run`) records `lastOutcome: "failed"` with the refusal text. No JS sandbox on the server path. |
| **D-AUTOMATION-EVENT** | named divergence | An `event` trigger (MCP server push) is validated against configured servers and stored, but no push source is subscribed; it fires only through `/run`. |
| **D-AUTOMATION-COND** | named divergence | The migrated legacy `schedule.condition` (if/until checks) is dropped at schema v22; automation triggers have no conditions. |
| **D-AUTOMATION-BOUNDS** | implemented | Legacy schedule `ends_at_ms` and `remaining_runs` migrate to automation `expires_at`/`remaining_runs` (schema v23); already-ended/exhausted rows become `done`, and the tick decrements `remaining_runs` and finishes when zero. Conditions (`if`/`until`) remain the named D-AUTOMATION-COND divergence. |
| **D-BLOB-GC** | implemented | Blob delete tombstones atomically and removes `blob_object` only when no live metadata row or `msg_part.blob_sha` references the sha; on-disk chunk dirs are reclaimed by the hourly aged orphan sweep (1 h grace protects a concurrent identical put-before-commit). |
| **D-UI-BUNDLE-SKEW-V2** | named divergence | The embedded v2 web pack is pinned at 2.2.5 (the last browser-verified bundle) while the v2 contract is at 2.6.3. The pack's called routes are a subset of the 2.6.3 spec (skew guard green) and the server serves the new 2.6.3 API surface; the pack is refreshed when the new UI is browser-verified. |
| **D-PUSH-DELIVERY** | named divergence | Push device registration, settings and per-session bells are persisted and served in the reference shapes; each device gets a persisted P-256 server keypair (stable across re-registration/restart) in `push_device.server_public_key`/`server_key_pkcs8`; no notification transport delivers to a callback URL. |
| **D-MACHINE-REMOTE** | named divergence | Machine registry/invite/list/delete is real (name rules, replace-on-create, offline status); `file/list`, `file/read`, `{name}/update` require a connected worker and answer the reference's offline `ServiceUnavailableError`; tickets are validated (`401` on a bad/foreign/expired ticket before the registry lookup) and a valid one still ends at the offline refusal. |
| **D-SPACE-REMOTE** | named divergence | `space/sync`, `space/write`, `space/reset` are a real single-node durable protocol: one server-wide persisted epoch (rotated on reset), per-change revisions, snapshot when no cursor or an epoch mismatch, and a delta of the final state of keys changed after the cursor (tombstoned keys in `deleted`); `space/subscribe`/`unsubscribe` refuse with the reference's `stream_not_found` (no open-SSE stream registry). |
| **D-JOB-SCOPE** | named divergence | `GET /api/experimental/job` lists shell-registry jobs and subagent child sessions; `POST /job/{id}/cancel` kills a shell or aborts a child prompt. Image/video/code-mode job kinds are not tracked. |
| **D-LOCATION-SCRATCH-DIR** | named divergence | `POST /api/experimental/location/scratch` creates the per-request directory under ocserve's own data dir (`<data>/scratch/<uuid>`), not under the user's opencode data dir. The path is a real writable directory returned to the client; the location differs only so ocserve never mutates the reference install. |
| **D-SESSION-ASSET-PROJECTION** | named divergence | `GET /api/experimental/session/{sessionID}/asset` projects stored file/media parts (inline and blobbed) into the reference shape with a stable id/key, but it does not re-render every attachment slot the reference's live message model knows; `id` uses the stored part index and `key` uses the content sha/data-url hash. |
| **D-CONTEXT-USAGE-PROJECTION** | named divergence | `session/context/usage` and `context/raw` project the stored lifetime token columns and assistant-step counts; `buckets`, `steps`, prompt parts are empty rather than provider-wire re-renderings (`topItems`/`includeText`/`includePrompt` accepted, not materialized). |
| **D-SKILL-FILE** | named divergence | `skill/{id}/file/*` serves `SKILL.md` from the skill catalog template and the built-in `opencode` docs file; multi-file skill directories are not indexed. |
| **D-MCP-APPS-RESOURCE** | named divergence | `mcp/{server}/app/call` dispatches through the MCP hub when the server and tool are known; `app/resource` answers `ServiceUnavailableError` because ocserve-mcp has no resource client. Both require `experimental.mcp_apps`. |
| **D-GENERATE-MEDIA** | named divergence | `generate/speech`, `generate/transcription`, `generate/video` validate the model ref, answer `ModelNotFoundError` for unknown providers and the reference's `UnsupportedModelError {capability}` for a chat model; a media-capable provider would need a media client ocserve does not ship. `video/{id}` validates the id and answers `VideoNotFoundError`. |
