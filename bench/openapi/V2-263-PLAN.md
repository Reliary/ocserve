# v2 contract bump 2.2.5 -> 2.6.3 — execution plan

Decisions (user-approved): target 2.6.3 (latest); replace the removed
`/api/experimental/schedule` family with `automation`; bind all 54 new
operations (real where determinable, honest contract-shaped + named `D-*` rows
where service-bound); keep the 2.2.5 web pack for now (documented
`D-UI-BUNDLE-SKEW`).

## Phases

- **P0** fix `scripts/contract-diff.py` unhashable `type` crash + selftest
  plant; recalibrate note (217 ops at 2.6.3).
- **P1** adopt the regenerated 2.6.3 contract (slot `v2.json`), bump
  `V2_TAG = "2.6.3"`, regenerate `v2-only.tsv` (171 operations).
- **P2** schema v22: drop `schedule`, add `automation`; store helpers.
- **P3** implement all 54 new operations + automation runner replacing
  scheduler; schema v22; events flag.
- **P4** new-family behavioural tests (`v2_263.rs`) incl. planted controls.
- **P5** update `bench/sidefx/effects.tsv`, `bench/openapi/check-query-params.py`
  allowlist, docs (PLAN ledger, README counts, CHANGELOG, TRACEABILITY,
  `docs/ENVIRONMENT.md` via regen), skew guard treatment for kept 2.2.5 pack.
- **P6** gates on the i9: fmt, clippy, tests, guards, matrix, docs; drop the
  build tree (`--clean`).

## New-family verdicts

- **automation** (8 ops): real — store + runner (at/every/cron triggers;
  prompt action -> inbox admission; shell action -> declared shell runner;
  code action + event trigger -> named `D-AUTOMATION-CODE` / `D-AUTOMATION-EVENT`).
- **blob** (6 ops): real — hash-keyed blob store + `blob_object` metadata.
- **secret** (3 ops): real — env secret store (name/value/scope/project) gated
  by `experimental.env_secrets`.
- **push** (8 ops): real storage/settings/bell/registration state; delivery is
  client-polled registration only -> `D-PUSH-DELIVERY`.
- **machine** (7 ops): contract-shaped registry (add invite, list status,
  delete, link flag) with `D-MACHINE-REMOTE` for file/read/update over a real
  remote worker.
- **space** (5 ops): real single-node durable namespace store (write/sync/reset);
  subscribe is SSE registration; multi-server sync -> `D-SPACE-REMOTE`.
- **job** (2 ops): real registry over existing shell/pty/subagent jobs;
  cancel; `D-JOB-VIDEO` if model-backed.
- **flag** (1 op): real config-derived flags.
- **location/scratch** (1 op): real scratch dir creation.
- **session asset** (1 op): real projection over stored media parts
  (flag `session_asset`).
- **session context raw/usage** (2 ops): real projection over stored messages +
  token usage.
- **generate video/speech/transcription** (4 ops): shape-validated, model
  existence checked, honest `UnsupportedModelError`/`ServiceUnavailableError`
  (same class as existing image/voice).
- **mcp app call/resource** (2 ops): dispatch through existing MCP hub when
  server/tool known; honest tagged errors and `D-MCP-APPS`.
- **skill file** (1 op): real read from skill location containment-checked.
- **browser/tunnel** (1 op): honest 400 empty-body parity (probed).
- **shared ops changed** (23 GET shapes + 5 bodies): run spec-validate; absorb
  additive changes, name any regression.
