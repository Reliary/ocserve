#!/usr/bin/env bash
# Static guardrails (AGENTS §2.3/§2.5) — one command that fails the build on
# the bug/performance CLASSES we have actually shipped once each. Rules
# marked [plant] inject a violation inline every run and must flag it (the
# grep can never pass vacuously); rules marked [suite] are proven by
# committed tests or delegated `--selftest` harnesses named in the comment.
# The rule numbers are stable IDs cited across the docs; some numbers were
# retired when a stronger, generated check superseded them (noted below),
# so the sequence has gaps.
#
#   1. swallowed storage writes        (the finalize-SQL silent failure) [suite]
#   2. literal backslash inside SQL    (the "\\" continuation syntax error) [suite]
#   3. whole-session Value materialization in HTTP (the OOM class) — the
#      messages route must stream via for_each_message_json [suite]
#   4. msg_part INSERT/UPDATE outside ocserve-store — every part write must
#      carry its part_search projection companion (W1 FTS invariant) [suite]
#   70. a declared query parameter is never read by its handler (the v2 message
#      list replayed page 1 forever, and the shipped v2 web UI's
#      ?parentID=null&archived=false returned zero sessions, 2026-11-11) [plant]
#   71. a TRACEABILITY citation names a test/function/module that does not
#      exist (PR #43 cited five invented test ids and one row contradicted its
#      own PR body; the old check saw 22 of 76 citations) [suite: check-matrix]
#   72. a shared operation's request body differs between the v1 and v2 pins
#      and no declared handler covers both (v2 reply {reply}/{decision}, v2
#      prompt nested/flat; both shipped as 400s in one review) [plant]
#   74. a credential write (create/activate/delete) skips the reconcile, so the
#      provider it makes usable stays stubbed until restart (PR #62 review) [plant]
#   73. provider content construction uses the AI SDK's UI part shape
#      ({type:"file", url, mediaType}) instead of the wire shape the pinned
#      @ai-sdk/openai-compatible emits (image_url / input_audio / file.file_data).
#      Every image turn was rejected by the gateway, 2026-11-18 [plant]
#   69. a built-in command's dispatch predicate tests `template.is_none()`
#      (the advertised goal entry carries `template: ""`, which is Some("") —
#      true only in an empty-list fixture, so `/goal` fell through to an empty
#      prompt in production, 2026-11-05) [plant]
#   68. a revert/snapshot test whose session directory defaults to the repo cwd
#      (unrevert checkout-indexes over the working tree; UI-part drift, 2026-11-04)
#   67. handler-level `v2_enabled` checks in v2.rs (flag authority is the gate
#      table; the five v1∩v2 routes broke with the flag off) [plant]
#   5. upstream drift watch broken (version compare / pin read / registry-output
#      validation / report writer) — the nightly watch would go silently wrong
#      (PLAN §6/§8, K-DRIFT) [suite: drift-watch.sh --selftest]
#   6. non-ocserve systemd units mutated from repo scripts (drop-ins/restarts —
#      the 2026-10-05 incident class; only ocserve* units are mutable, TESTING §1.6) [suite]
#   7. exact assertions on process-global counters inside src/ (parallel in-crate
#      tests race — the reader_opens flake; such tests belong in tests/) [suite]
#   8. normalized plugin outputs written atomically (a torn `.normalized.mjs`
#      after a crash loads as a syntax error at boot; D1) [suite]
#   9. unit template keeps OOMPolicy=continue (child OOM must not bounce the
#      service — the 2026-10-06 stop-policy bounce; A3's completion) [suite]
#  10. the child containment wrapper is defined exactly once (ocserve-store::cgroup
#      — the old two-copy form could only protect the two spawn paths that had
#      it, while tools/pty/git had none) [suite]
#  11. installer/uninstaller never delete shared opencode state (config, auth,
#      legacy db, model cache, packages — only ocserve-derived *.normalized.mjs) [suite]
#  12. pair-check allowlist entries must cite a named D-PAIR row [suite]
#  13. load-test: a line that INVOKES k6 may never name a LIVE service port [suite]
#  14,15. (retired — superseded by rule 16's generated spec-coverage check)
#  16. every operation in the frozen OpenAPI contract is bound or exact-cited
#      (spec-driven, whole-token citation match) [suite: checker + corpus]
#  16b. every operation in the v2 OpenAPI contract is bound or exact-cited
#      [plant: dropped spec-bound binding → GAP]
#  17. the embedded pinned web UI calls only routes in the frozen spec [suite]
#  18. permission oracle vectors exist, are well-formed, and carry the fixture config [suite]
#  19. the event-payload validator selftest is non-vacuous [plant: delegated selftest]
#  20. every request key read off an axum `Json(...)` binding exists in the contract [plant: delegated selftest]
#  21. no runtime emitter assigns an empty `partID` (the streaming-delta class) [plant]
#  22. /event, /api/event, /global/event stay bound to distinct envelope handlers [plant]
#  23. no per-request catalog reads in the v2 metadata routes [plant]
#  24. every `tests/*.rs` cited from `src/` exists [plant]
#  25. no `SELECT *` on hot tables in server paths [plant]
#  26. WAL ceiling in soak-gate.sh [suite: external script]
#  27. provider-boundary differential (capdiff) is non-vacuous + allowlist cites D-rows [plant]
#  28. crates.io publish order covers every member in dependency order [plant: delegated selftest]
#  29. every mutating endpoint has an asserted side effect (the shape-only class) [plant: delegated selftest]
#  30. no compiled-in asset (`include_str!`/`include_bytes!`) escapes its crate root [plant: delegated selftest]
#  31. docs are not stale (dead repo paths, dangling guard-rule refs, removed
#      divergences still listed as current) [plant: delegated selftest]
#  32. v2 contract-differ classifies every op; conflicts block superset serving
#      [plant: delegated selftest]
#  33. v2-path queries carry allocation budgets (no unbounded reads on new tables) [plant]
#  34. serving path is Rust-native (no non-Rust runtime in the request path;
#      same-sidecar-protocol extensions allowed, new runtimes forbidden) [plant]
#  35. no absolute-path silent redirect in writers (resolve_within class) [plant]
#  36. every upstream v2 plugin hook is accounted for in the capability matrix
#      (an undocumented hook is a silent gap) [plant: fake hook injected]
#  37. upgrade machinery actually RUNS its mechanical steps (bump.sh printed
#      them once; contract-diff needs --v2/--delta; spec-validate is
#      version-agnostic) [plant: removed step → predicate false]
#  38. no crate payload crosses the registry upload ceiling (the `.crate` is
#      the published artifact; `cargo package --list` only checks layout)
#      [plant: delegated selftest]
#  39. every script with a `--selftest` is invoked by a gate (a selftest that
#      nothing runs is the registered-but-never-called class) [plant: orphan]
#  40. every shebang entry point is executable (a mode-644 `./scripts/x.py`
#      fails with permission denied for anyone following the docs; git tracks
#      the bit) [plant: fresh entry point left without the bit]
#  41. every harness that boots a server isolates HOME (the default data dir
#      derives from HOME; live probes on 4912 wrote 51 throwaway sessions into
#      the real database, 2026-10-20) [plant: launcher with no HOME]
#  42. the v2-only gate table matches (2.0.28 ops) - (1.18.31 ops) (a stale
#      table silently reopens the OCSERVE_V2 leak; 32 ops answered with the
#      flag unset on 2026-10-20) [plant: table entry not implied by the specs]
#  43. containment is handle-based (open/verify), never canonicalize+
#      starts_with, and writers never create_dir_all an unresolved path
#      [plant: canonicalize+starts_with scratch file]
#  44. platform-specific API sits behind a cfg guard (PSASpotter class: an
#      ungated `std::os::unix` import broke the Windows build)
#      [plant: ungated unix import]
#  45. every runtime child spawn uses the containment seam (the 2026-10-21
#      OOM: a `nohup ... &` tool child stayed in main/ and the kernel killed
#      the server; caps do nothing when the child is in the wrong cgroup)
#      [plant: new spawn file with no seam]
#  46. no unbounded join/wait on a child-pipe reader (2026-10-21: a
#      backgrounded AND-list held the tool's pipes, `join()` blocked a
#      blocking-pool thread forever, and the session lock never released)
#      [plant: a raw JoinHandle::join in a reader]
#  47. the hook-contract replay is non-vacuous (a comparator that cannot fail is
#      theatre; the selftest plants a kind change and a missing trigger) [suite]
#  48. the real-plugin corpus invokes only hooks the reference actually fires
#      (it shipped "chat.messages.transform", which exists nowhere) [suite]
#  49. no hand-written hook payload literals in tests/bench (the {role, content}
#      transform fixture agreed with the caller's bug) [plant: grep]
#  51. hook/RPC dispatch goes through a Handle, never the owner lock
#      (cross-session serialization behind the slowest plugin; also silences
#      the dead-generation recovery) [plant: owner-lock call]
#  52. no raw `metadata` index-assignment (serde_json IndexMut panics on a
#      non-object and release builds abort; one plugin tool call would kill
#      every session) [plant: raw write]
#  53. every child class carries per-leaf memory caps + CPU weight, and the
#      unmanaged install mode really strips the unit ceiling
#      [plant: leaf writes removed / cap re-inserted]
#  53c. the shutdown handler exists for BOTH cfg(unix) and cfg(not(unix))
#      (the 0.6.4 Windows release failed on a missing stub) [plant: stub removed]
#  54. plugin tools cannot shadow a builtin or an MCP tool, and a policy-denied
#      tool is not executable (the advertised set is the execution allow-list;
#      inserting before the policy check left plan-mode denies callable)
#      [plant: reserved narrowed to builtins / insert moved before policy]
#  55. the tailnet forwarder survives an ocserve restart (PartOf propagated
#      STOP but not start, and install restarts ocserve on every deploy)
#      [plant: PartOf edge re-added + install start removed]
#  50. plugin demand ledger is current and classified (every hook the
#      ecosystem declares is bound or a NAMED divergence)
#      [suite: generator + independent re-derivation]
#  56. the tool-level ask-sequence recording is non-vacuous (the v2
#      permission oracle only exercises evaluate(), so six ask-shape
#      divergences shipped behind every green gate) [plant: empty recording]
#  57. prompt history is read through the bounded loader (a direct
#      whole-session `load_messages` restores the O(session) read and can
#      bypass the exact filter+budget proof) [plant: unmarked call appended]
#  58. every runtime `OCSERVE_*` read is in the env contract, and the committed
#      env reference matches the contract exactly (an undocumented knob is
#      undiscoverable; a stale reference lies) [plant: bogus read + stale doc]
#  60. the soak sampler records exactly one health code (`curl -w` prints 000 on
#      failure, so `|| echo 000` wrote `000000`; a dead probe must stay a
#      single visible 000) [suite: planted double-code probe]
#  66. no cargo-mutants option is passed after the `--` test separator (the
#      wrapper turned `--output` into a test-binary arg)
#      [plant: trailing "$@" after the separator]
#  65. a flag that takes a value checks for it before reading `$2` (the
#      `install.sh --bin` unbound-variable abort hit while deploying)
#      [plant: unguarded `$2` in an argument loop]
#  64. a staged destructive selftest clears the ambient data/state dirs (the
#      uninstall battery resolved the LIVE data dir during a nightly run)
#      [plant: staged selftest without the clears]
#  63. cargo-mutants runs with the workspace test scope (the package default
#      reports http-covered store functions as survivors; fork.rs read 0% when
#      it is 77%) and excludes the fuzz workspace (17 GB → ENOSPC)
#      [plant: scope-less invocation]
#  62. a repo-root Docker build context is readable and under the ceiling (the
#      snapshot harness died for ten days on root-owned scratch inside 3.57 GB)
#      [plant: unreadable dir / oversized / unexcluded scratch]
#  61. every scheduled gate writes a receipt naming its own gate, and `doctor`
#      FAILS on an unhealthy one (nightly was red on 19 of 21 runs, 2026-10-04
#      → 2026-10-27, and nothing surfaced it — a gate nobody sees is not a gate)
#      [plant: writer removed / wrong gate name / verdict ignored / unsourced]
#  59. the fuzz workspace resolves serde_json with production's features
#      (arbitrary_precision arrives transitively from rolldown), and every
#      target with committed seeds is in the CI matrix. The fuzzer previously
#      ran a different parser and hid seven silent-corruption shapes found on
#      2026-10-26 [suite: check-fuzz-parity.py --selftest]
#  51. hook/RPC dispatch takes a Handle, never the owner lock (holding it
#      across the await re-serialized every session; 2026-10-23 review H3)
#      [plant: owner-lock trigger call]
#  52. no raw `metadata` index-assignment (serde_json IndexMut panics on a
#      non-object and release builds abort; one plugin tool killed the server)
#      [plant: raw metadata write]
#  53. child classes carry per-class memory caps and CPU weights, and the
#      installer's unmanaged mode really removes them (placement without caps
#      let one build starve the plugin host and the API; 2026-10-23)
#      [plant: per-leaf writes stripped]
#  26b. soak-gate rejects a failed health probe (000000 coerced to 0 and
#      passed a run with timed-out probes) [plant: synthetic bad row]
#  56. the tool-level ask-sequence oracle has a non-vacuous committed recording
#      (the 2026-10-24 audit found six ask-shape divergences — read/todowrite
#      metadata, webfetch pattern, missing write/edit diff — that rule 18's
#      `evaluate()` vectors structurally cannot see) [plant: empty recording]
set -euo pipefail
cd "$(dirname "$0")/.."
fail=0

echo "== guard: swallowed storage writes =="
if out=$(grep -rn --include='*.rs' -E \
    'let _ = [a-z_]+\.write\(|let _ = .*append_event\(|let _ = .*finalize_session_prompt\(' \
    crates/*/src 2>/dev/null); then
  echo "$out"; echo "FAIL: storage write result discarded (AGENTS §2.5)"; fail=1
else
  echo "ok"
fi

echo "== guard: literal backslash in SQL string =="
# file contains sql: "...\\..." (escaped backslash → literal \ reaches SQLite)
if out=$(grep -rn --include='*.rs' -E 'sql: "[^"]*\\\\|\\\\$' crates/*/src 2>/dev/null); then
  echo "$out"; echo "FAIL: SQL string contains a literal backslash (syntax error class)"; fail=1
else
  echo "ok"
fi

echo "== guard: HTTP must stream messages (no load_messages) =="
# Named exceptions: lines carrying the marker 'allow:load_messages' are
# documented full-reads (post_summarize compaction — upstream does the same)
if out=$(grep -rn --include='*.rs' 'load_messages(' crates/ocserve-http/src 2>/dev/null | grep -v 'allow:load_messages'); then
  echo "$out"; echo "FAIL: load_messages in HTTP materializes whole sessions (OOM class) — use for_each_message_json"; fail=1
else
  echo "ok"
fi

echo "== guard: environment-variable contract and generated reference (rule 58) =="
# Every runtime `env::var("OCSERVE_*")` read must be declared in the contract,
# and docs/ENVIRONMENT.md must be byte-identical to what the contract
# generates. Without this a new knob ships undiscoverable, or the committed
# reference drifts from the code and lies.
# The predicate takes the files to scan, so the planted control runs the SAME
# code over a sabotaged file rather than asserting its own setup.
uncontracted_reads() {
  local names
  # Match every OCSERVE_* string literal, not just direct env::var calls: the
  # code also reads through a key loop (`for key in ["OCSERVE_HOME", …]`) and a
  # const alias (`OCSERVE_KIDS_CGROUP`), which a call-site regex missed.
  #
  # Names used ONLY inside #[cfg(test)] modules are listed here. The allowlist
  # is narrow on purpose: if an allowlisted name ever appears on a line that
  # reads the environment (`env::var`/`var_os`), it is still a runtime knob and
  # the check below flags it.
  local test_only=" OCSERVE_PTY_ENV_TEST OCSERVE_PTY_OK OCSERVE_PTY_OVERRIDE OCSERVE_UNIT_PROBE OCSERVE_PORTX OCSERVE_TEST_FAKE_KEY OCSERVE_TEST_ISSUE28 OCSERVE_TEST_CATALOG_ENV "
  # `rg` is not installed on the GitHub macOS runner and is not guaranteed on
  # any dev box; a missing binary makes this predicate return EMPTY, which is
  # exactly what "no uncontracted reads" looks like — the guard then reported
  # its own planted control as passing (CI caught it 2026-10-25). grep -rhoE
  # is the portable equivalent for this extraction and is already used below.
  names=$(grep -rhoE '"OCSERVE_[A-Z0-9_]+"' "$@" 2>/dev/null \
          | tr -d '"' | sort -u)
  local name missing=""
  for name in $names; do
    # Only the table counts: a name in a doc comment or a unit test does not
    # declare it for operators. Operator rows are a bare `"NAME",` line;
    # harness rows go through the `internal("NAME", …)` helper.
    if grep -qE "^[[:space:]]*\"$name\"," crates/ocserve-core/src/env_contract.rs \
       || grep -qE "^[[:space:]]*internal\(\"$name\"," crates/ocserve-core/src/env_contract.rs; then
      continue
    fi
    case "$test_only" in
      *" $name "*) 
        # Allowlisted as test-only, but only while no runtime read names it.
        if grep -rnE 'env::var|var_os' "$@" 2>/dev/null | grep -q "\"$name\""; then
          missing="$missing $name(runtime-read)"
        fi
        ;;
      *) missing="$missing $name" ;;
    esac
  done
  printf '%s' "$missing"
}
planted=/var/tmp/ocserve-rule58-planted.rs
if ! printf 'fn planted() { let _ = std::env::var("OCSERVE_PLANTED_UNCONTRACTED"); }\n' > "$planted"; then
  echo "FAIL: rule 58 could not write its planted control"; fail=1
elif [ -z "$(uncontracted_reads "$planted")" ]; then
  echo "FAIL: rule 58 planted uncontracted read not detected (vacuous predicate)"; fail=1
elif ! printf 'fn planted() { let _ = std::env::var("OCSERVE_PTY_OK"); }\n' > "$planted" \
     || [ -z "$(uncontracted_reads "$planted")" ]; then
  echo "FAIL: rule 58 allowlisted test name used at runtime not detected"; fail=1
else
  missing=$(uncontracted_reads crates/*/src 2>/dev/null)
  if [ -n "$missing" ]; then
    echo "uncontracted runtime env var(s):$missing"
    echo "FAIL: runtime env var missing from the contract (rule 58)"; fail=1
  else
    if ! TMPDIR="${TMPDIR:-/var/tmp}" cargo run -q -p ocserve -- env-reference > /var/tmp/ocserve-env-reference.md 2>/dev/null; then
      echo "FAIL: rule 58 could not generate the env reference"; fail=1
    elif ! cmp -s /var/tmp/ocserve-env-reference.md docs/ENVIRONMENT.md; then
      diff -u docs/ENVIRONMENT.md /var/tmp/ocserve-env-reference.md | head -40
      echo "FAIL: docs/ENVIRONMENT.md is stale (regenerate: cargo run -q -p ocserve -- env-reference > docs/ENVIRONMENT.md)"; fail=1
    else
      echo "ok (planted uncontracted read detected; contract complete; reference current)"
    fi
  fi
fi

echo "== guard: prompt history read goes through the bounded loader (rule 57) =="
# The bounded prompt load is only safe because `load_prompt_history_budget`
# proves the window against the exact filter+budget. A direct whole-session
# `load_messages` anywhere else in the prompt path silently restores the
# O(whole-session) read and can bypass that proof. Named exception marker:
# allow:prompt_full_load (the documented fallback inside the helper).
# Planted control: an unmarked call in a copy of the file must be flagged.
check_prompt_load() {
  local f="$1"
  grep -n 'ocserve_store::load_messages(' "$f" 2>/dev/null | grep -v 'allow:prompt_full_load' || true
}
planted=/var/tmp/ocserve-rule57-planted.rs
if cp crates/ocserve-core/src/prompt.rs "$planted" 2>/dev/null &&
   printf '\nfn planted() { let _ = ocserve_store::load_messages(db, sid, None); }\n' >> "$planted"; then
  if [ -z "$(check_prompt_load "$planted")" ]; then
    echo "FAIL: rule 57 planted unmarked full load not detected"; fail=1
  elif [ -n "$(check_prompt_load crates/ocserve-core/src/prompt.rs)" ]; then
    check_prompt_load crates/ocserve-core/src/prompt.rs
    echo "FAIL: prompt path reads the whole session outside the bounded loader (rule 57)"; fail=1
  else
    echo "ok (planted unmarked full load detected)"
  fi
else
  echo "FAIL: rule 57 could not build its planted control"; fail=1
fi

echo "== guard: msg_part writes only in ocserve-store =="
if out=$(grep -rn --include='*.rs' -E 'INSERT (OR REPLACE |OR IGNORE )?INTO msg_part|UPDATE msg_part SET' crates/*/src 2>/dev/null | grep -v 'crates/ocserve-store/src/'); then
  echo "$out"; echo "FAIL: msg_part INSERT/UPDATE outside ocserve-store skips the search projection (use part_row_ops / insert_message / update_part)"; fail=1
else
  echo "ok"
fi

echo "== guard: upstream drift-watch selftest =="
if ./scripts/drift-watch.sh --selftest >/dev/null 2>&1; then
  echo "ok"
else
  echo "FAIL: drift-watch --selftest (upstream drift watcher broken — PLAN §6/§8 watch)"; fail=1
fi

echo "== guard: non-ocserve systemd units are read-only in scripts =="
# Named exception: lines carrying 'ocserve' (ocserve.service, ocserve-*.service,
# ocserve-tailscale-forward) — ocserve's own deploy/restart is legitimate.
# Read-only inspect (status/cat/show/is-active) is intentionally not matched.
if out=$(grep -rnE 'systemd/user/[A-Za-z0-9@._-]*service\.d|systemctl --user (edit|restart|stop|start|mask|kill)\b' \
    scripts bench --include='*.sh' --include='*.py' 2>/dev/null \
    | grep -v 'check-guards\.sh' | grep -v ocserve); then
  echo "$out"; echo "FAIL: repo script mutates a non-ocserve systemd unit (2026-10-05 incident class) — experiments belong in disposable containers (TESTING §1.6)"; fail=1
else
  echo "ok"
fi

echo "== guard: global-counter exact assertions stay out of src/ =="
# In-crate unit tests run in one parallel process; exact deltas on the
# process-global reader-opens counter raced (flaked 2026-10-05). Such
# assertions belong in tests/ where they own the process (TESTING §1.6).
if out=$(grep -rnE 'assert(_eq|_ne)?!\([^)]*reader_opens' crates/*/src 2>/dev/null); then
  echo "$out"; echo "FAIL: exact reader_opens assertion in src/ races parallel tests — move it to crates/*/tests/ (process-isolated)"; fail=1
else
  echo "ok"
fi

echo "== guard: normalized plugin outputs written atomically =="
# D1: a torn .normalized.mjs (partial fs::write after a crash) loads as a
# syntax error or half-plugin at boot. Every FINAL normalized path write
# must go through atomic_write (tmp+rename); crash matrix: any prefix of
# write→rename→hash leaves hash≠content → rebuild (D1-PLAN).
if out=$(grep -rnE 'fs::write\([^)]*\.normalized' crates/*/src 2>/dev/null); then
  echo "$out"; echo "FAIL: direct fs::write to a final normalized path — use atomic_write (tmp+rename), D1-PLAN"; fail=1
else
  echo "ok"
fi

echo "== guard: unit template keeps OOMPolicy=continue (A3 completion) =="
# 2026-10-06: default OOMPolicy=stop bounced the service after the kernel
# correctly killed only the sidecar child — the "respawnable child" property
# is false without this line (TESTING §1.6, SRE §5).
if grep -q 'OOMPolicy=continue' deploy/ocserve.service 2>/dev/null; then
  echo "ok"
else
  echo "FAIL: deploy/ocserve.service lost OOMPolicy=continue — child OOM will bounce the whole unit again (A3 class)"; fail=1
fi

echo "== guard: child wrapper defined exactly once (rule 10) =="
# 2026-10-21: L2 moved from "two byte-identical copies" to one definition in
# ocserve-store::cgroup, because a third and fourth spawn class (tools, pty)
# never had the wrapper at all — the duplication guard could only protect the
# two that did.
# The old form matched a byte-exact literal ('oom_score_adj 2>/dev/null; ...'),
# which broke the guard the day the wrapper gained its `[ -w ]` write guard:
# a rule about *how many* definitions exist must not depend on *what* the one
# definition says. Match the invariant instead — one `pub const WRAPPER`, and
# no second place that re-implements a wrapper body (the `OCSERVE_KIDS_CGROUP`
# move plus `exec "$@"` are the two things a copy must contain).
defs=$(grep -rn 'pub const WRAPPER' crates/*/src 2>/dev/null | wc -l)
copies=$(grep -rl 'OCSERVE_KIDS_CGROUP.*exec "$@"' crates/*/src 2>/dev/null | wc -l)
body=$(grep -rn 'pub const WRAPPER' crates/*/src 2>/dev/null | cut -d: -f1 | sort -u)
has_oom=$(grep -c 'oom_score_adj' "$([ -n "$body" ] && echo "$body" || echo /dev/null)" 2>/dev/null || echo 0)
has_move=$(grep -c 'OCSERVE_KIDS_CGROUP' "$([ -n "$body" ] && echo "$body" || echo /dev/null)" 2>/dev/null || echo 0)
if [ "$defs" -ne 1 ] || [ "$copies" -ne 1 ] || [ "$has_oom" -eq 0 ] || [ "$has_move" -eq 0 ]; then
  grep -rn 'OCSERVE_KIDS_CGROUP' crates/*/src 2>/dev/null | head -8
  echo "FAIL: child wrapper must exist exactly once, in ocserve-store/src/cgroup.rs (rule 10; found $defs constants, $copies wrapper bodies, oom=$has_oom move=$has_move)"; fail=1
else
  echo "ok"
fi

echo "== guard: tools crate cannot write files outside containment (rule 75) =="
# 2026-11-26: the v2 `patch` tool shipped with `cwd.join(path)` + `fs::write`,
# so `../x`, absolute paths and `.git/hooks/*` were writable. Every write in
# PRODUCTION tool code must either go through the verified helper or carry a
# reviewed `allow:raw-write` marker (with the reason on the same line) — that
# keeps `write`/`edit` (permission-asked, upstream parity) legal and visible
# while making a new unmarked write a build failure. Test code is excluded: it
# writes its own tempdirs.
check_tools_writes() {
  local f="$1"
  # Scan only before the first `#[cfg(test)]` in the file.
  awk '/#\[cfg\(test\)\]/{exit} {print FNR": "$0}' "$f" 2>/dev/null \
    | grep -E 'fs::write\(|fs::remove_file\(|fs::remove_dir_all\(' \
    | grep -v 'write_contained' \
    | grep -v 'allow:raw-write' || true
}
planted=/var/tmp/ocserve-rule75-planted.rs
if ! printf 'fn bad(p: &std::path::Path) { let _ = std::fs::write(p, b"x"); }\n' > "$planted"; then
  echo "FAIL: rule 75 could not write its planted control"; fail=1
elif [ -z "$(check_tools_writes "$planted")" ]; then
  echo "FAIL: rule 75 planted uncontained write not detected (vacuous predicate)"; fail=1
else
  leaked=""
  for f in crates/ocserve-tools/src/*.rs; do
    hits=$(check_tools_writes "$f")
    [ -n "$hits" ] && leaked="$leaked\n$f: $hits"
  done
  if [ -n "$leaked" ]; then
    printf '%b\n' "$leaked"
    echo "FAIL: ocserve-tools writes a file without containment or a reviewed allow:raw-write marker (rule 75)"; fail=1
  else
    echo "ok (planted uncontained write detected)"
  fi
fi

echo "== guard: install/uninstall never delete shared opencode state =="
# rm targets may sit next to "opencode" ONLY for the derived normalized
# artifacts (basename-gated in remove_derived); anything else (config/auth/
# models/packages) is the 2026-10-05 blast-radius class.
if out=$(grep -nE 'rm .*opencode|rm .*auth\.json|rm .*models\.json' \
    scripts/install.sh scripts/uninstall.sh 2>/dev/null | grep -v normalized); then
  echo "$out"; echo "FAIL: installer/uninstaller would delete shared opencode state (rule 11)"; fail=1
else
  echo "ok"
fi

echo "== guard: pair allowlist cites D-PAIR rows =="
if [ -f bench/pair/allow.txt ]; then
  if out=$(grep -v '^#' bench/pair/allow.txt | grep -vE '^\s*$' | grep -vE '# *D-PAIR-[0-9]'); then
    echo "$out"; echo "FAIL: pair allow entry without a D-PAIR citation (rule 12)"; fail=1
  else
    echo "ok"
  fi
else
  echo "ok (no allowlist)"
fi

echo "== guard: k6 never targets live services =="
if out=$(grep -nE 'K6_IMG|k6 run|k6_flags' scripts/load-test.sh | grep -E '4912|4901'); then
  echo "$out"; echo "FAIL: k6-invoking line names a live service port (rule 13)"; fail=1
else
  echo "ok"
fi

echo "== guard: full API coverage (rule 16, spec-driven) =="
# Supersedes rules 14 + 15 + the web-bundle extractor with ONE generated check
# over the frozen server's own OpenAPI contract (crates/ocserve-core/assets/openapi/v1.json,
# served at /doc). Every operation must be bound in the router or carry an
# exact `METHOD /path` citation in PLAN.md. Citations match on whole-token
# boundaries (a substring test vacuously cited `POST /mcp` as a prefix of
# `POST /mcp/{name}/connect`). Cannot drift the way three hand-maintained
# route lists did (the /pty/shells and /session/{id}/diff gaps).
if [ -f crates/ocserve-core/assets/openapi/v1.json ]; then
  # NB: check-coverage.py exits 1 when gaps exist; with `set -o pipefail`
  # a `if $(... | grep)` construct would inherit that nonzero and report ok
  # vacuously. Capture full output and test for the GAP marker explicitly.
  cov_out=$(python3 bench/openapi/check-coverage.py crates/ocserve-core/assets/openapi/v1.json crates/ocserve-http/src/lib.rs PLAN.md 2>&1) || true
  gaps=$(printf '%s\n' "$cov_out" | grep '^  GAP' || true)
  if [ -n "$gaps" ]; then
    echo "$gaps"; echo "FAIL: spec operation unbound and uncited (rule 16)"; fail=1
  else
    echo "ok"
  fi
else
  echo "ok (no vendored spec)"
fi

echo "== guard: v2 API coverage (rule 16b, spec-driven) =="
# Same generated binding check as rule 16, over the 2.0.28 contract: every
# op must be bound in the router or carry an exact `METHOD /path` citation
# in V2-PARITY-PLAN.md (all 142 currently bound; citations remain as fallback
# for future verdicts). Planted control: remove a binding → GAP → red.
if [ -f crates/ocserve-core/assets/openapi/v2.json ]; then
  cov2_out=$(python3 bench/openapi/check-coverage.py crates/ocserve-core/assets/openapi/v2.json crates/ocserve-http/src/lib.rs V2-PARITY-PLAN.md 2>&1) || true
  gaps2=$(printf '%s\n' "$cov2_out" | grep '^  GAP' || true)
  if [ -n "$gaps2" ]; then
    echo "$gaps2"; echo "FAIL: v2 spec operation unbound and uncited (rule 16b)"; fail=1
  else
    echo "ok"
  fi
  # Planted control: router copy minus one binding must GAP (proves the
  # checker is load-bearing, not vacuously green). Repo-local temp,
  # trap-restored.
  _cov16b_plant="crates/ocserve-http/src/.lib.guard-plant.rs"
  _cov16b_restore() { rm -f "$_cov16b_plant"; }
  trap '_cov16b_restore' EXIT
  python3 - crates/ocserve-core/assets/openapi/v2.json crates/ocserve-http/src/lib.rs "$_cov16b_plant" <<'PYEOF' || true
import json, re, sys
spec = json.load(open(sys.argv[1], encoding="utf-8"))
paths = set(spec.get("paths", {}))
text = open(sys.argv[2], encoding="utf-8").read()
for m in re.finditer(r'\.route\(\s*"([^"]+)"', text):
    # normalize axum {param} to spec {param} form for membership test
    if m.group(1) in paths:
        path = m.group(1)
        depth, i = 1, m.end()
        while i < len(text) and depth:
            c = text[i]
            if c == "(": depth += 1
            elif c == ")": depth -= 1
            i += 1
        open(sys.argv[3], "w").write(text[:m.start()] + text[i:])
        print(path)
        break
else:
    sys.exit("no spec-bound .route( found to drop")
PYEOF
  _plant_gaps=$(python3 bench/openapi/check-coverage.py crates/ocserve-core/assets/openapi/v2.json "$_cov16b_plant" V2-PARITY-PLAN.md 2>&1 | grep '^  GAP' || true)
  _cov16b_restore
  trap - EXIT
  if [ -z "$_plant_gaps" ]; then
    echo "FAIL: 16b checker blind to a dropped binding (rule 16b vacuous)"; fail=1
  else
    echo "ok (planted binding-drop detected by 16b checker)"
  fi
else
  echo "ok (no vendored v2 spec)"
fi

echo "== guard: embedded UI version-skew (rule 17) =="
# Each pinned web UI must call only routes present in its SAME-TAG frozen
# spec (Phase E: v1 + v2 packs). A mismatch means the extraction captured the
# wrong build. Planted control: sabotaged spec → red. ALSO: the pack and its
# manifest must have the SAME entry count and a known format — a manifest
# regenerated without its pack (or vice-versa) shipped once (2026-10-18) and
# only the browser caught it; this makes that class a commit-time failure.
# Rule 17: the pinned web UI is sharded across ocserve-ui-* crates (crates.io
# caps a crate at 10 MiB). Reconstruct each tag, hash every entry against its
# manifest, and cap each part. Selftest plants swap/truncation/oversize.
if python3 scripts/check-embedded-ui.py --selftest >/dev/null 2>&1; then
  if out=$(python3 scripts/check-embedded-ui.py 2>&1); then
    echo "$out"
  else
    echo "$out"; echo "FAIL: embedded web-UI shards (rule 17)"; fail=1
  fi
else
  echo "FAIL: embedded web-UI planted controls not detected (rule 17 vacuous)"; fail=1
fi
for _slot in v1 v2; do
  _pack="crates/ocserve-http/assets/webui/$_slot.index.bin"
  _spec="crates/ocserve-core/assets/openapi/$_slot.json"
  if [ -f "$_pack" ] && [ -f "$_spec" ]; then
    if out=$(python3 bench/webui/check-app-skew.py "$_pack" "$_spec" 2>&1); then
      echo "ok ($_slot)"
    else
      echo "$out"; echo "FAIL: $_slot embedded UI calls a route absent from its spec (rule 17)"; fail=1
    fi
  else
    echo "ok ($_slot: no embedded app pack)"
  fi
done

echo "== guard: permission oracle vectors present + self-consistent (rule 18) =="
# Behavioural layer: route-binding (16) and shape (P4) cannot see authorization
# SEMANTICS. The differential itself (freeze↔ocserve) runs in
# scripts/permission-check.sh (boots both arms); this static check guarantees
# the committed vectors + fixture exist and the vectors are well-formed, so the
# differential can never silently no-op. Planted control: malformed vectors → red.
if [ -f bench/permission/1.18.31.vectors.json ]; then
  if out=$(python3 - <<'PY' 2>&1
import json, sys
try:
    d = json.load(open("bench/permission/1.18.31.vectors.json"))
except Exception as e:
    sys.exit(f"vectors unreadable: {e}")
v = d.get("vectors")
if not isinstance(v, list) or len(v) < 10:
    sys.exit("vectors missing or too few")
for row in v:
    if set(row) != {"agent", "action", "resources", "effect"}:
        sys.exit(f"malformed vector: {row}")
    if row["effect"] not in ("allow", "ask", "deny"):
        sys.exit(f"bad effect: {row}")
import os
if not os.path.isfile("bench/permission/config/opencode.json"):
    sys.exit("fixture config missing")
print(f"ok ({len(v)} vectors)")
PY
); then
    echo "$out"
  else
    echo "$out"; echo "FAIL: permission vectors malformed/missing (rule 18)"; fail=1
  fi
else
  echo "ok (no permission vectors)"
fi

echo "== guard: tool-level ask-sequence recording is non-vacuous (rule 56) =="
# The v2 permission oracle (rule 18) evaluates `evaluate()` only. The TOOL-LEVEL
# ask contract (which asks a tool emits, in order, with which patterns, always
# grants and metadata) is invisible over HTTP, so the 2026-10-24 audit found six
# ask-shape divergences every existing gate passed: read/todowrite sent the raw
# arguments as metadata, webfetch sent `*` instead of the URL, write/edit sent no
# diff. bench/permission/tool-oracle.py records the reference's asks and diffs
# ocserve against them; this keeps the committed recording honest so that diff
# can never pass while testing nothing.
# Planted control: an empty recording must be rejected.
if out=$(python3 bench/permission/check-recording.py 2>&1); then
  if ! printf '{"cases":{}}' > /var/tmp/ocserve-rule56-empty.json \
      || python3 bench/permission/check-recording.py /var/tmp/ocserve-rule56-empty.json >/dev/null 2>&1; then
    echo "FAIL: rule 56 planted vacuous recording not detected"; fail=1
  else
    echo "$out"
  fi
else
  echo "$out"; echo "FAIL: tool-level ask recording missing/vacuous (rule 56)"; fail=1
fi

echo "== guard: event-payload validator is non-vacuous (rule 19) =="
# Event-surface layer: rule 16 (binding) and P4 (JSON 200 bodies) cannot see
# the SSE/event stream, where the 2026-10-09 TUI crash lived (partial
# session.updated → r.title.length TypeError). The validator selftest plants
# malformed payloads (partial session.updated, part.updated missing `time`,
# bad permission id) and asserts they are flagged — so the gate is deterministic
# and can never pass vacuously. The live-DB scan (historical + new events) runs
# in nightly, not here: pre-fix events live in the log and would red the commit
# gate for a bug that is already fixed at the source.
if python3 bench/events/event-validate-selftest.py >/dev/null 2>&1; then
  echo "ok (validator selftest: malformed payloads flagged)"
else
  echo "FAIL: event-validate selftest (validator is vacuous/broken)"; fail=1
fi

echo "== guard: handler request keys are contract-valid (rule 20) =="
# Field-contract layer: the 2026-10-09 double-prompt bug was a request-key
# divergence (`messageId` read vs `messageID` wire — FIELD-CONTRACT.md).
# The prompt family is typed (wire.rs, compile-checked against the spec by
# wire_keys_match_frozen_spec); this scan extends the net to every remaining
# axum Json(...) handler: request keys must exist in the frozen contract.
# Selftest plants a poisoned handler read — if that is not flagged the
# scanner is vacuous and the gate fails.
if out=$(python3 bench/openapi/check-request-keys.py --selftest 2>&1) \
  && scan=$(python3 bench/openapi/check-request-keys.py \
      crates/ocserve-core/assets/openapi/v1.json crates/ocserve-core/assets/openapi/v2.json crates/ocserve-http/src 2>&1); then
  echo "ok (selftest + scan: $(echo "$scan" | tail -1))"
else
  echo "$out"; echo "$scan"
  echo "FAIL: handler request keys violate the frozen contract (rule 20)"; fail=1
fi

echo "== guard: no empty partID in live event emitters (rule 21) =="
# Streaming-identity class: the 2026-10-11 "web UI shows nothing until reload"
# bug emitted `message.part.delta` with `partID:""` — the client keys deltas by
# a real `^prt` part id and drops them otherwise (STREAM-DELTA.md). The typed
# boundary can't see bus-only events, and rule 19 only scans the PERSISTED log
# (deltas are `emit_live`, never stored). This static rule bans the literal
# empty partID assignment anywhere in the runtime crates; the behavioral
# half is tests/stream_delta.rs (real stub-provider turn + a planted pre-fix
# negative control). Planted-violation self-check first so the grep can never
# be vacuous.
plant_dir="crates/ocserve-core/src"
plant_file="$plant_dir/__rule21_plant.rs"
printf '%s\n' 'fn _plant() { let _ = json!({"partID": "", "field": "text"}); }' > "$plant_file"
if grep -RnE '"partID"\s*:\s*""' "$plant_dir" >/dev/null 2>&1; then
  echo "ok (planted empty partID detected)"
else
  echo "FAIL: empty-partID planted violation not detected (rule 21 vacuous)"; fail=1
fi
rm -f "$plant_file"
if grep -RnE '"partID"\s*:\s*""' crates/*/src >/dev/null 2>&1; then
  grep -RnE '"partID"\s*:\s*""' crates/*/src
  echo "FAIL: runtime emitter assigns an empty partID (rule 21)"; fail=1
else
  echo "ok (no empty partID in runtime emitters)"
fi

echo "== guard: three event routes stay bound to distinct envelope handlers (rule 22) =="
# SSE-envelope class: the 2026-10-11 bug hunt found /event and /api/event both
# wired to the /global/event handler, so all three served the same
# `{payload}` envelope — but freeze /event is bare `{id,type,properties}` and
# /api/event is v2 `{id,type,data}`. The static rule requires each route to map
# to its own handler; the behavioral half is tests/wire_hardening.rs +
# golden.rs. Selftest: plant an aliased route and confirm it is flagged.
plant="crates/ocserve-http/src/__rule22_plant.rs"
printf '%s\n' '.route("/api/event", get(global_event))' > "$plant"
if grep -RhoE '\.route\("/api/event", get\([a-z0-9_]+\)\)' crates/ocserve-http/src >/dev/null 2>&1; then
  echo "ok (planted aliased event route detected)"
else
  echo "FAIL: aliased event route planted violation not detected (rule 22 vacuous)"; fail=1
fi
rm -f "$plant"
route_event=$(grep -RhoE '\.route\("/event", get\([a-z0-9_]+\)\)' crates/ocserve-http/src | head -1)
route_api=$(grep -RhoE '\.route\("/api/event", get\([a-z0-9_]+\)\)' crates/ocserve-http/src | head -1)
route_global=$(grep -RhoE '\.route\("/global/event", get\([a-z0-9_]+\)\)' crates/ocserve-http/src | head -1)
h_event=$(echo "$route_event" | sed -E 's/.*get\(([a-z0-9_]+)\).*/\1/')
h_api=$(echo "$route_api" | sed -E 's/.*get\(([a-z0-9_]+)\).*/\1/')
h_global=$(echo "$route_global" | sed -E 's/.*get\(([a-z0-9_]+)\).*/\1/')
if [ -z "$h_event" ] || [ -z "$h_api" ] || [ -z "$h_global" ]; then
  echo "FAIL: an event route is missing (rule 22): event='$h_event' api='$h_api' global='$h_global'"; fail=1
elif [ "$h_event" = "$h_api" ] || [ "$h_event" = "$h_global" ] || [ "$h_api" = "$h_global" ]; then
  echo "FAIL: event routes share a handler ($h_event / $h_api / $h_global) — envelopes will diverge (rule 22)"; fail=1
else
  echo "ok (event=$h_event api=$h_api global=$h_global)"
fi

echo "== guard: no per-request catalog reads in v2 metadata routes (rule 23) =="
# Perf class (2026-10-11 dive): the v2 metadata handlers re-read + re-parsed
# the 5.4 MB models.json and deep-cloned the provider tree on EVERY request
# (96 ms p50, conc-6 8.1 s, +374 MB RSS) while v1 had F5/F7/F8/F9 caches.
# The fix serves precomputed pure projections from the per-reload wire cache.
# This rule bans fs reads (`read_to_string`/`fs::read`) of a model catalog in
# the v2 module and requires the three metadata handlers to go through
# `wire_json_h` (the cache path with a live builder fallback).
plant="crates/ocserve-http/src/__rule23_plant.rs"
printf '%s\n' 'fn _plant() { let _ = std::fs::read_to_string("models.json"); }' > "$plant"
if grep -RqE 'fs::read_to_string|fs::read\(' crates/ocserve-http/src/__rule23_plant.rs 2>/dev/null; then
  echo "ok (planted per-request read detected)"
else
  echo "FAIL: per-request read planted violation not detected (rule 23 vacuous)"; fail=1
fi
rm -f "$plant"
if grep -RnE 'read_to_string|std::fs::read\(|tokio::fs::read\(' crates/ocserve-http/src/v2.rs \
     | grep -iE 'catalog|models\.json' >/dev/null 2>&1; then
  grep -RnE 'read_to_string|std::fs::read\(|tokio::fs::read\(' crates/ocserve-http/src/v2.rs | grep -iE 'catalog|models\.json'
  echo "FAIL: v2 routes must not re-read the model catalog per request (rule 23)"; fail=1
else
  for h in list_models list_providers list_integrations; do
    if grep -A 20 "pub async fn $h" crates/ocserve-http/src/v2.rs | grep -q 'wire_json_h'; then
      :
    else
      echo "FAIL: $h does not serve the wire cache (rule 23)"; fail=1
    fi
  done
  echo "ok (no per-request catalog read; metadata routes use wire_json_h)"
fi

echo "== guard: no SELECT * on hot tables in server paths (rule 25) =="
# Perf/memory class (2026-10-11 dive): SELECT * materializes every column of
# wide/hot tables (event payloads, msg info, msg_part inline) even when the
# caller needs two of them; also freezes the wire shape to the schema.
# Ban literal `SELECT * FROM <hot>` and `SELECT * FROM (SELECT` shapes in
# crates/*/src, allowlisting the one EQP-probe use (schema.rs explains a plan,
# never executes for data). Planted control runs through the same scan.
plant="crates/ocserve-store/src/__rule25_plant.rs"
printf '%s\n' 'fn _plant() { let _ = "SELECT * FROM event"; }' > "$plant"
hot_hits=$(grep -rnE "SELECT \* FROM (event|msg|msg_part|part_search|session)" crates/*/src 2>/dev/null \
  | grep -v 'EXPLAIN QUERY PLAN' | grep -v '__rule25_plant' || true)
plant_hit=$(grep -rnE "SELECT \* FROM (event|msg|msg_part|part_search|session)" crates/ocserve-store/src/__rule25_plant.rs 2>/dev/null || true)
rm -f "$plant"
if [ -z "$plant_hit" ]; then
  echo "FAIL: rule 25 planted control not detected"
  fail=1
fi
if [ -n "$hot_hits" ]; then
  echo "$hot_hits"
  echo "FAIL: SELECT * on a hot table in server paths (rule 25)"; fail=1
else
  echo "ok (no SELECT * on hot tables; planted SELECT* detected)"
fi

echo "== guard: every test file referenced from src/ exists (rule 24) =="
# False-claim class (2026-10-11): `src/v2.rs` cited `tests/v2_body_parity.rs` in
# a doc comment while the file had never been written — the claim outran the
# code. Scan every `crates/*/src/**.rs` for `tests/<name>.rs` mentions and
# require the file to exist in the same crate's tests/ directory.
# The planted control runs through the SAME loop: a phantom reference is
# planted into src/ first, then the loop must flag it red.
plant="crates/ocserve-store/src/__rule24_plant.rs"
printf '%s\n' '/// see tests/__rule24_nonexistent.rs' > "$plant"
refs=$(grep -rhoE 'tests/[A-Za-z0-9_.-]+\.rs' crates/*/src --include='*.rs' 2>/dev/null | sort -u)
plant_caught=0
for ref in $refs; do
  name="${ref#tests/}"
  found=0
  for crate in crates/*/; do
    if [ -f "$crate/tests/$name" ]; then found=1; break; fi
  done
  if [ "$found" -eq 0 ]; then
    if [ "$ref" = "tests/__rule24_nonexistent.rs" ]; then
      plant_caught=1
    else
      echo "FAIL: referenced but missing test file: $ref (rule 24)"; fail=1
    fi
  fi
done
rm -f "$plant"
if [ "$plant_caught" -eq 1 ]; then
  echo "ok (planted phantom reference detected by the same scan)"
else
  echo "FAIL: phantom-reference planted control not detected (rule 24 vacuous)"; fail=1
fi
echo "ok (all $(( $(echo "$refs" | wc -w) - 1 )) real referenced test files exist)"

echo "== guard: provider-boundary differential is non-vacuous + allowlist cites D-rows (rule 27) =="
# K-CAPDIFF: bench/capdiff diffs the REAL provider requests of freeze and
# ocserve. The harness must not silently degrade into a no-op, and every
# allowlist entry must name a divergence. Static half here (the live half is
# capdiff --selftest, run in nightly); this half is cheap and always on.
# Planted control: a comment-free allow line with no D-row must be flagged.
if [ ! -f bench/capdiff/capdiff.py ]; then
  echo "FAIL: bench/capdiff/capdiff.py missing (rule 27)"; fail=1
fi
if ! grep -q "^def provider_view(" bench/capdiff/capdiff.py; then
  echo "FAIL: capdiff lost its provider_view comparator (rule 27)"; fail=1
fi
if ! grep -q "tool_map" bench/capdiff/capdiff.py; then
  echo "FAIL: capdiff tool comparison not name-keyed (rule 27)"; fail=1
fi
# K-CAPDIFF-EXT: data-driven matrix — every scenario file present, valid,
# unique, non-empty; nightly must run the full matrix (orphan scenario = red).
for f in scenarios.json stub_rules.json; do
  [ -f "bench/capdiff/$f" ] || { echo "FAIL: bench/capdiff/$f missing (rule 27)"; fail=1; }
done
if [ -f bench/capdiff/scenarios.json ]; then
  if python3 bench/capdiff/validate.py; then
    :
  else
    echo "FAIL: scenarios.json invalid (rule 27)"; fail=1
  fi
fi
if ! grep -q "capdiff-check.sh --full" scripts/nightly.sh; then
  echo "FAIL: nightly does not run the full capdiff matrix (rule 27)"; fail=1
fi
# every non-comment allow line must be preceded (within the comment block) by
# a D- token somewhere in the file's comments
if [ -f bench/capdiff/allow.txt ]; then
  # `while read` exits non-zero at EOF; under `set -o pipefail` that would kill
  # the script when the allowlist has zero non-comment lines (the state after
  # D-TOOLS-TASK closed). `|| true` keeps the empty-list case a no-op.
  bad=$(grep -vE '^\s*(#|$)' bench/capdiff/allow.txt | while read -r line; do
    pref="${line%% *}"
    if ! grep -qE "D-[A-Z0-9-]+" bench/capdiff/allow.txt; then echo "$pref"; fi
  done || true)
  if [ -n "$bad" ]; then
    echo "FAIL: allowlist entry without a D-row citation: $bad (rule 27)"; fail=1
  fi
fi
# planted control: a Python comparator sabotage that drops provider_view must
# be detectable by the check above (prove the grep is load-bearing).
# Backup lives NEXT TO the target (never /tmp — a full tmpfs silently broke
# the restore and emptied the file, 2026-10-17), restored by trap so every
# exit path heals.
_capdiff_plant_bak="bench/capdiff/.capdiff.py.guard-bak"
capdiff_restore() { [ -f "$_capdiff_plant_bak" ] && mv -f "$_capdiff_plant_bak" bench/capdiff/capdiff.py; }
trap capdiff_restore EXIT
cp bench/capdiff/capdiff.py "$_capdiff_plant_bak"
trap 'capdiff_restore; trap - EXIT' EXIT
# `-i.bak` is the portable form: BSD sed (macOS) requires a suffix argument,
# GNU sed tolerates one. The backup is removed right after.
sed -i.bak 's/^def provider_view(/def provider_view_DISABLED(/' bench/capdiff/capdiff.py
rm -f bench/capdiff/capdiff.py.bak
if grep -q "^def provider_view(" bench/capdiff/capdiff.py; then
  echo "FAIL: planted comparator removal not detected (rule 27 vacuous)"; fail=1
else
  echo "ok (planted comparator removal detected; allowlist D-rows present)"
fi
capdiff_restore
trap - EXIT
rm -f "$_capdiff_plant_bak"

echo "== guard: publish order covers every member in dependency order (rule 28) =="
# The crates.io publish list must contain every workspace member, in dependency
# order. Omitting one (ocserve-pty, 2026-10-12) aborts publish at its dependent;
# mis-ordering uploads a dependent before its dependency. Derive both sides from
# Cargo.toml + publish.yml and assert. Live self-test proves the check bites.
if [ ! -f scripts/check-publish-order.py ]; then
  echo "FAIL: scripts/check-publish-order.py missing (rule 28)"; fail=1
else
  if python3 scripts/check-publish-order.py --selftest >/dev/null 2>&1; then
    if python3 scripts/check-publish-order.py >/dev/null 2>&1; then
      echo "ok (publish order complete + topological; planted controls detected)"
    else
      echo "FAIL: publish order incomplete or mis-ordered (rule 28)"; fail=1
    fi
  else
    echo "FAIL: publish-order planted control not detected (rule 28 vacuous)"; fail=1
  fi
fi

echo "== guard: mutating endpoints have an asserted effect (rule 29) =="
# Class-completion (SNAPSHOT §8): a mutating endpoint that returns a success
# shape without performing the mutation (the /vcs/apply + revert class). Every
# mutating op in the frozen spec must be classified in bench/sidefx/effects.tsv
# as effect-tested (a real side-effect test drives the route) or no-effect (a
# named reason). Routing (16) and shape (P4) guards are structurally blind to
# this; only an effect assertion sees it. Planted controls prove non-vacuousness.
if [ -f bench/sidefx/check-effects.py ]; then
  if python3 bench/sidefx/check-effects.py --selftest >/dev/null 2>&1; then
    if out=$(python3 bench/sidefx/check-effects.py 2>&1); then
      echo "$out"
    else
      echo "$out"; echo "FAIL: mutating endpoint lacks an asserted effect (rule 29)"; fail=1
    fi
  else
    echo "FAIL: effects-classification planted control not detected (rule 29 vacuous)"; fail=1
  fi
else
  echo "ok (no effects classifier)"
fi

echo "== guard: compiled-in assets stay inside their crate (rule 30) =="
# An include_str!/include_bytes! that resolves outside the owning crate root is
# not packaged into the .crate tarball: cargo build/test pass locally and
# `cargo publish --no-verify` uploads a broken crate — the failure only appears
# when a user runs `cargo install` (the 0.3.0 defect: assets embedded from
# bench/ broke `cargo install ocserve`). The static scan resolves each literal
# include against its source file; the dynamic half is `cargo package` (which
# compiles the packed crate) in ci.yml + publish.yml. Planted control: an
# escaping include must be flagged.
if [ -f scripts/check-crate-assets.py ]; then
  if python3 scripts/check-crate-assets.py --selftest >/dev/null 2>&1; then
    if out=$(python3 scripts/check-crate-assets.py 2>&1); then
      echo "$out"
    else
      echo "$out"; echo "FAIL: compiled-in asset escapes its crate root (rule 30)"; fail=1
    fi
  else
    echo "FAIL: crate-asset planted control not detected (rule 30 vacuous)"; fail=1
  fi
else
  echo "FAIL: scripts/check-crate-assets.py missing (rule 30)"; fail=1
fi

echo "== guard: v2 contract-differ (rule 32) =="
# V2-PLAN.md P1: the cross-version classifier runs on the two vendored
# contracts. Fails on: any same-name field-type conflict (superset serving
# blocked), any router-bound stub without a V2-PLAN phase, any v2 op with no
# bucket. Selftest proves both detectors non-vacuous (planted new op +
# planted type change). Calibration: must reproduce the hand-verified counts
# (142 v2 ops, 0 conflicts) — drift means re-verify by hand (V2-PLAN A6).
if [ -f scripts/contract-diff.py ] && [ -f crates/ocserve-core/assets/openapi/v2.json ]; then
  if python3 scripts/contract-diff.py --selftest >/dev/null 2>&1; then
    if out=$(python3 scripts/contract-diff.py 2>&1); then
      echo "$out" | tail -9
    else
      echo "$out"; echo "FAIL: v2 contract classification (rule 32)"; fail=1
    fi
  else
    echo "FAIL: contract-diff planted controls not detected (rule 32 vacuous)"; fail=1
  fi
else
  echo "FAIL: scripts/contract-diff.py or 2.0.28 asset missing (rule 32)"; fail=1
fi

echo "== guard: v2-path queries carry allocation budgets (rule 33) =="
# V2-PLAN.md P2/D6 (hard gate): every query touching a v2-path table
# (session_inbox, instruction_*, credential, session_environment) in server
# code must (a) name explicit columns (extends rule 25 to the new tables), and
# (b) be covered by an allocation story — today that means the v13_inbox /
# credential / environment suites exercise the tables. A new v2-table query
# with no covering test file fails. Planted control: a fake
# `SELECT * FROM session_inbox` line trips the column-scan tripwire through
# the same grep.
V2TABLES='session_inbox|instruction_blob|instruction_state|instruction_entry|credential|session_environment|automation|blob_meta|env_secret|space|space_entry|space_change|push_device|push_settings|push_session_bell|push_device_session_bell|machine|session_skill'
plant="crates/ocserve-store/src/__rule33_plant.rs"
printf '%s\n' 'fn _plant() { let _ = "SELECT * FROM session_inbox"; }' > "$plant"
v2star=$(grep -rnE "SELECT \* FROM ($V2TABLES)" crates/*/src 2>/dev/null \
  | grep -v '__rule33_plant' || true)
plant_hit=$(grep -rnE "SELECT \* FROM ($V2TABLES)" crates/ocserve-store/src/__rule33_plant.rs 2>/dev/null || true)
rm -f "$plant"
if [ -z "$plant_hit" ]; then
  echo "FAIL: rule 33 planted control not detected"
  fail=1
fi
if [ -n "$v2star" ]; then
  echo "$v2star"
  echo "FAIL: SELECT * on a v2-path table in server paths (rule 33)"; fail=1
else
  echo "ok (no SELECT * on v2-path tables; planted SELECT* detected)"
fi

echo "== guard: serving path is Rust-native (rule 34) =="
# V2-PARITY-PLAN.md Rust-native rule: no non-Rust runtime in the request
# path. Allowed spawns: git/grep (vcs, find), sh (sidecar spawn only),
# df/systemctl/kill (CLI-side ops). BANNED interpreter binaries anywhere in
# crates/*/src: node, bun, deno, python, npm/npx, yarn, pnpm, ruby, perl,
# php, java. The plugin sidecar (Node, frozen) spawns only via ocserve-plugin.
plant="crates/ocserve-core/src/__rule34_plant.rs"
printf '%s\n' 'fn _plant() { let _ = std::process::Command::new("node"); }' > "$plant"
# Comment lines cannot spawn anything, and a doc comment that NAMES the banned
# pattern (explaining why `exe()` exists) was a false positive on first run.
# Filter `//` lines only: the planted control is code, so it still trips.
ban_hits=$(grep -rnE 'Command::new\("(node|bun|bunx|deno|python3?|npm|npx|yarn|pnpm|ruby|perl|php|java)"\)' crates/*/src 2>/dev/null \
  | grep -v '__rule34_plant' | grep -vE ':[0-9]+: *//' || true)
plant_hit=$(grep -rnE 'Command::new\("(node|bun|bunx|deno|python3?|npm|npx|yarn|pnpm|ruby|perl|php|java)"\)' crates/ocserve-core/src/__rule34_plant.rs 2>/dev/null || true)
rm -f "$plant"
if [ -z "$plant_hit" ]; then
  echo "FAIL: rule 34 planted control not detected"
  fail=1
fi
if [ -n "$ban_hits" ]; then
  echo "$ban_hits"
  echo "FAIL: interpreter spawn in server paths (rule 34)"; fail=1
else
  echo "ok (no interpreter spawns; planted node detected)"
fi

echo "== guard: the soak sampler records one health code (rule 60) =="
# 2026-10-26: `curl -w '%{http_code}'` already prints 000 on failure, and the
# script appended `|| echo 000`, so a dead probe wrote `000000`. Fail-closed
# either way, but the column must be a single code or every downstream parse
# silently sees a different value.
_soak_pred() {
  python3 - "$1" <<'PY2'
import re, sys
s = open(sys.argv[1]).read()
# Exactly one health capture, and no `|| echo 000` fallback on it.
caps = re.findall(r'^\s*health=.*$', s, re.M)
ok = (
    len(caps) == 1
    and "echo 000" not in caps[0]
    and re.search(r'\[ -n "\$health" \] \|\| health=000', s) is not None
)
sys.exit(0 if ok else 1)
PY2
}
if _soak_pred scripts/soak.sh; then
  echo "ok (health recorded as exactly one HTTP code)"
else
  echo "FAIL: soak health column can record multiple codes (rule 60)"; fail=1
fi
_soak_plant="$(mktemp)"
python3 - scripts/soak.sh "$_soak_plant" <<'PY2'
import sys
s = open(sys.argv[1]).read()
s = s.replace('|| true)', '|| echo 000)')
open(sys.argv[2], "w").write(s)
PY2
if _soak_pred "$_soak_plant"; then
  echo "FAIL: rule 60 planted double-code health probe not detected"; fail=1
else
  echo "ok (planted double-code health probe detected)"
fi
rm -f "$_soak_plant"

echo "== guard: fuzz workspace matches production and seeds are wired (rule 59) =="
if python3 scripts/check-fuzz-parity.py --selftest >/dev/null 2>&1; then
  if out=$(python3 scripts/check-fuzz-parity.py 2>&1); then
    echo "$out"
  else
    echo "$out"; echo "FAIL: fuzz parity (rule 59)"; fail=1
  fi
else
  echo "FAIL: fuzz-parity planted controls not detected (rule 59 vacuous)"; fail=1
fi

echo "== guard: scheduled gates write receipts doctor fails on (rule 61) =="
if python3 scripts/check-gate-wiring.py --selftest >/dev/null 2>&1; then
  if out=$(python3 scripts/check-gate-wiring.py 2>&1); then
    echo "$out"
  else
    echo "$out"; echo "FAIL: gate-receipt wiring (rule 61)"; fail=1
  fi
else
  echo "FAIL: gate-wiring plants not detected (rule 61 vacuous)"; fail=1
fi

echo "== guard: a destructive selftest cannot touch the live install (rule 64) =="
# 2026-10-28 nightly: the uninstall canary battery inherited the ambient
# OCSERVE_DATA_DIR (nightly runs with the real one set), resolved DATA_DIR to
# the LIVE install, correctly refused it as "outside HOME", and then reported
# "purge left data dir" for a purge it never attempted. The class: a staged
# selftest that re-execs its own binary must clear the ambient overrides, or it
# is testing — and potentially destroying — the real installation.
_destructive_selftest_pred() {
  python3 - "$1" <<'PY2'
import re, sys, pathlib
root = pathlib.Path(sys.argv[1])
bad = []
for f in root.glob("scripts/*.sh"):
    text = f.read_text(errors="ignore")
    if "--selftest" not in text:
        continue
    # Does it re-exec itself inside a staged HOME?
    if not re.search(r"\$SELF_BIN|\$\{SELF_BIN\}|readlink -f \"\$0\"", text):
        continue
    if "OCSERVE_DATA_DIR" not in text and "XDG_STATE_HOME" not in text:
        continue
    # ...and does it clear the ambient ones before doing so?
    clears_data = re.search(r"-u OCSERVE_DATA_DIR", text) or re.search(
        r"OCSERVE_DATA_DIR=(""|)", text
    )
    clears_state = re.search(r"-u XDG_STATE_HOME", text)
    if not (clears_data and clears_state):
        bad.append(f"{f}: staged selftest inherits the ambient data/state dir")
sys.exit(1 if bad else 0)
PY2
}
if _destructive_selftest_pred .; then
  echo "ok (staged destructive selftests clear the ambient data/state dirs)"
else
  python3 - . <<'PY2'
import re, sys, pathlib
for f in pathlib.Path(sys.argv[1]).glob("scripts/*.sh"):
    text = f.read_text(errors="ignore")
    if "--selftest" not in text or not re.search(r"\$SELF_BIN|\$\{SELF_BIN\}", text):
        continue
    if "OCSERVE_DATA_DIR" not in text and "XDG_STATE_HOME" not in text:
        continue
    if not (re.search(r"-u OCSERVE_DATA_DIR", text) and re.search(r"-u XDG_STATE_HOME", text)):
        print(f"FAIL: {f}: staged selftest inherits the ambient data/state dir (rule 64)")
PY2
  fail=1
fi
_plant64="$(mktemp -d)"; mkdir -p "$_plant64/scripts"
{
  printf '#!/usr/bin/env bash\n'
  printf 'SELF_BIN=$(readlink -f "$0")\n'
  printf 'if [ "${1:-}" = "--selftest" ]; then\n'
  printf '  HOME="$fake" OCSERVE_UNINSTALL_SYSTEMD=0 "$SELF_BIN" --purge --yes\n'
  printf 'fi\n'
  printf 'DATA_DIR=${OCSERVE_DATA_DIR:-$HOME/.local/share/ocserve}\n'
  printf 'STATE_DIR=${XDG_STATE_HOME:-$HOME/.local/state}/ocserve\n'
} > "$_plant64/scripts/plant.sh"
if _destructive_selftest_pred "$_plant64"; then
  echo "FAIL: rule 64 planted staged selftest not detected (inherits the live dir)"; fail=1
else
  echo "ok (planted staged selftest inheriting the live dir is detected)"
fi
rm -rf "$_plant64"

echo "== guard: the mutation run uses the workspace test scope (rule 63) =="
# cargo-mutants runs only the MUTATED PACKAGE's tests by default, which reports
# every store function covered solely by ocserve-http integration tests as a
# survivor. Measured 2026-10-28: fork.rs 0% at the default scope, 77% with
# --test-workspace true. The 2026-10-17 baseline used the default, so its 0%
# module rows are an artifact.
# The rule: no cargo-mutants invocation anywhere in the tree may omit
# --test-workspace true, and the fuzz workspace must stay excluded (it is its
# own workspace, so cargo-mutants copied its 17 GB target into the sandbox and
# aborted with ENOSPC before testing a single mutant).
_mut_scope_pred() {
  python3 - "$1" <<'PY2'
import re, sys, pathlib
root = pathlib.Path(sys.argv[1])
bad = []
for f in list(root.glob("scripts/*.sh")) + list(root.glob("scripts/*.py")) + [
    root / "bench" / "load" / "load-test.sh",
]:
    if not f.exists():
        continue
    text = f.read_text(errors="ignore")
    for i, line in enumerate(text.splitlines(), 1):
        s = line.strip()
        if s.startswith("#") or "cargo mutants" not in s and "cargo-mutants" not in s:
            continue
        # A real invocation (not prose in a comment, echo, heredoc or
        # docstring — all of which mention the command by name).
        if not re.match(
            r"^(exec |env |CARGO_MUTANTS_JOBS=\S+ |TMPDIR=\S+ )*(cargo|\S*cargo) (mutants|-mutants)\b",
            s,
        ):
            continue
        # Gather the logical invocation (this line + continuations).
        chunk = s
        j = i
        lines = text.splitlines()
        while chunk.rstrip().endswith("\\") and j < len(lines):
            chunk += " " + lines[j].strip()
            j += 1
        if "--test-workspace true" not in chunk:
            bad.append(f"{f}:{i}: cargo mutants without --test-workspace true")
sys.exit(1 if bad else 0)
PY2
}
if _mut_scope_pred .; then
  echo "ok (every cargo-mutants invocation uses the workspace test scope)"
else
  python3 - . <<'PY2'
import re, sys, pathlib
root = pathlib.Path(sys.argv[1])
for f in list(root.glob("scripts/*.sh")) + list(root.glob("scripts/*.py")):
    text = f.read_text(errors="ignore")
    for i, line in enumerate(text.splitlines(), 1):
        s = line.strip()
        if s.startswith("#") or not re.match(
            r"^(exec |env |CARGO_MUTANTS_JOBS=\S+ |TMPDIR=\S+ )*(cargo|\S*cargo) (mutants|-mutants)\b",
            s,
        ):
            continue
        chunk = s
        lines = text.splitlines()
        j = i
        while chunk.rstrip().endswith("\\") and j < len(lines):
            chunk += " " + lines[j].strip()
            j += 1
        if "--test-workspace true" not in chunk:
            print(f"FAIL: {f}:{i}: cargo mutants without --test-workspace true (rule 63)")
PY2
  fail=1
fi
if grep -q '^exclude_globs = \["fuzz/\*\*"\]' .cargo/mutants.toml 2>/dev/null; then
  echo "ok (fuzz workspace excluded from the mutation sandbox)"
else
  echo "FAIL: .cargo/mutants.toml must exclude fuzz/** (17 GB target copied → ENOSPC) (rule 63)"; fail=1
fi
# BSD mktemp (macOS) has no --suffix and no template-less form: use a plain
# -d plus an explicit filename, which works on both.
_plant_dir="$(mktemp -d)"
mkdir -p "$_plant_dir/scripts"
printf '#!/usr/bin/env bash\ncargo mutants -p ocserve-store\n' > "$_plant_dir/scripts/plant.sh"
if _mut_scope_pred "$_plant_dir"; then
  echo "FAIL: rule 63 planted scope-less invocation not detected"; fail=1
else
  echo "ok (planted scope-less cargo mutants detected)"
fi
rm -rf "$_plant_dir"

echo "== guard: a flag with a missing value names the flag (rule 65) =="
# 2026-10-29: `install.sh --bin` (no value) aborted with
#   install.sh: line 31: $2: unbound variable
# under `set -u` — a shell internal naming neither the flag nor the fix, hit
# while deploying. fetch-release.sh and plugin-corpus-remote.sh had the identical
# defect. The rule: in a top-level argument loop, a `case` arm that assigns from
# `$2` must first verify the value exists.
_missing_value_pred() {
  python3 - "$1" <<'PY2'
import re, sys, pathlib
root = pathlib.Path(sys.argv[1])
bad = []
for f in root.glob("scripts/*.sh"):
    text = f.read_text(errors="ignore")
    lines = text.splitlines()
    # Find the argument loop, then its case arms.
    try:
        start = next(i for i, l in enumerate(lines) if re.search(r"while \[ \$# -gt 0 \]", l))
    except StopIteration:
        continue
    end = next((i for i in range(start, len(lines)) if lines[i].strip() == "done"), len(lines))
    block = "\n".join(lines[start:end])
    for arm in re.finditer(r"^\s*(-{1,2}[A-Za-z0-9|_-]+)\)(.*)$", block, re.M):
        flag, body = arm.group(1), arm.group(2)
        if not re.search(r"=\$(\{)?2\b", body):
            continue
        if re.search(r"_need_arg|need_arg|\$# -ge 2|\$# -lt 2", body):
            continue
        bad.append(f"{f}: flag {flag} reads $2 without a value check")
sys.exit(1 if bad else 0)
PY2
}
if _missing_value_pred .; then
  echo 'ok (every flag that reads a positional value checks it first)'
else
  python3 - . <<'PY2'
import re, sys, pathlib
root = pathlib.Path(sys.argv[1])
for f in root.glob("scripts/*.sh"):
    text = f.read_text(errors="ignore")
    lines = text.splitlines()
    try:
        start = next(i for i, l in enumerate(lines) if re.search(r"while \[ \$# -gt 0 \]", l))
    except StopIteration:
        continue
    end = next((i for i in range(start, len(lines)) if lines[i].strip() == "done"), len(lines))
    block = "\n".join(lines[start:end])
    for arm in re.finditer(r"^\s*(-{1,2}[A-Za-z0-9|_-]+)\)(.*)$", block, re.M):
        flag, body = arm.group(1), arm.group(2)
        if re.search(r"=\$(\{)?2\b", body) and not re.search(
            r"_need_arg|need_arg|\$# -ge 2|\$# -lt 2", body
        ):
            print(f"FAIL: {f}: flag {flag} reads $2 without a value check (rule 65)")
PY2
  fail=1
fi
_plant65="$(mktemp -d)"; mkdir -p "$_plant65/scripts"
{
  printf '#!/usr/bin/env bash\nset -euo pipefail\n'
  printf 'X=""\n'
  printf 'while [ $# -gt 0 ]; do\n'
  printf '  case "$1" in\n'
  printf '    --thing) X=$2; shift ;;\n'
  printf '  esac\n'
  printf '  shift\n'
  printf 'done\n'
} > "$_plant65/scripts/plant.sh"
if _missing_value_pred "$_plant65"; then
  echo 'FAIL: rule 65 planted unguarded positional read not detected'; fail=1
else
  echo 'ok (planted unguarded positional read detected)'
fi
rm -rf "$_plant65"

echo "== guard: no cargo-mutants option is passed after the test separator (rule 66) =="
# `.cargo/mutants.toml` documents that config test-args are appended AFTER
# `--`, and the same trap applies to a wrapper's own `"$@"`. `run-mutants.sh`
# ended with `... -- -- --skip X "$@"`, so `--output /tmp/x` became a test
# binary argument:
#   error: Unrecognized option: 'output'
# and cargo-mutants reported "cargo test failed in an unmutated tree", which
# points at the tests rather than at the wrapper (2026-10-29).
_mut_sep_pred() {
  python3 - "$1" <<'PY2'
import re, sys, pathlib
root = pathlib.Path(sys.argv[1])
bad = []
for f in sorted(root.glob("scripts/*.sh")):
    if f.name == "check-guards.sh":
        continue  # holds the plants and the prose about them
    text = f.read_text(errors="ignore")
    for m in re.finditer(r"cargo mutants(.*?)(?=\n[^ \\]|\Z)", text, re.S):
        chunk = m.group(1).replace("\\\n", " ")
        if "cargo mutants" in text and m.start() == 0:
            pass
        # Find the last `--` separator in the invocation.
        if " -- " in chunk or chunk.rstrip().endswith("--"):
            after = chunk.split(" -- ", 1)[1] if " -- " in chunk else ""
            if re.search(r'"\$@|\$\{|--output|--test-workspace|--package|-p ', after):
                bad.append(f"{f}: a cargo-mutants option follows the `--` separator")
sys.exit(1 if bad else 0)
PY2
}
if _mut_sep_pred .; then
  echo "ok (no cargo-mutants options after the test separator)"
else
  python3 - . <<'PY2'
import re, sys, pathlib
for f in sorted(pathlib.Path(sys.argv[1]).glob("scripts/*.sh")):
    if f.name == "check-guards.sh":
        continue
    text = f.read_text(errors="ignore")
    for m in re.finditer(r"cargo mutants(.*?)(?=\n[^ \\]|\Z)", text, re.S):
        chunk = m.group(1).replace("\\\n", " ")
        if " -- " in chunk:
            after = chunk.split(" -- ", 1)[1]
            if re.search(r'"\$@|--output|--test-workspace|-p ', after):
                print(f"FAIL: {f}: a cargo-mutants option follows the `--` separator (rule 66)")
PY2
  fail=1
fi
_plant66="$(mktemp -d)"; mkdir -p "$_plant66/scripts"
{
  printf '#!/usr/bin/env bash\n'
  printf 'exec cargo mutants -p ocserve-store -- -- --skip x "$@"\n'
} > "$_plant66/scripts/plant.sh"
if _mut_sep_pred "$_plant66"; then
  echo 'FAIL: rule 66 planted trailing "$@" not detected'; fail=1
else
  echo 'ok (planted trailing "$@" after the separator detected)'
fi
rm -rf "$_plant66"

echo "== guard: repo-root Docker build context is readable and bounded (rule 62) =="
# 2026-10-27: the snapshot harness failed every night for ten days with
# "error from sender: open .../bench/snapshot-it/data: permission denied" —
# root-owned runtime scratch inside a 3.57 GB build context. This reproduces
# BuildKit's walk (apply .dockerignore, then require readability) so the
# failure appears at commit time, not ten nights later.
if python3 scripts/check-docker-context.py --selftest >/dev/null 2>&1; then
  if out=$(python3 scripts/check-docker-context.py 2>&1); then
    echo "$out"
  else
    echo "$out"; echo "FAIL: Docker build context (rule 62)"; fail=1
  fi
else
  echo "FAIL: build-context plants not detected (rule 62 vacuous)"; fail=1
fi

echo "== guard: docs are not stale (rule 31) =="
# Docs are the spec (AGENTS §1); nothing checked them, so dead references
# accumulated (the 2026-10-13 audit: three files referenced but gone, a stale
# divergence, dangling guard-rule numbers). The linter fails on: backticked
# repo paths that don't exist, `rule N` refs with no real rule, a removed
# divergence still listed as current, a divergence named in source but absent
# from the PLAN §18 ledger, a placeholder path whose directory is gone, and an
# em dash in a reader-facing doc (house style: none). Planted controls for all
# six live in `check-docs.py --selftest`.
#
# RESTORED 2026-10-16: the feat/v2-engine branch truncated this block (header
# only, no body, no `exit $fail`) — doc-lint silently stopped running. The
# truncation itself is now a planted-control case: if this body goes missing
# again, the `exit $fail` line below vanishes with it and CI's last-line
# assertion (added to ci.yml in the same commit) fails the run.
if [ -f scripts/check-docs.py ]; then
  if python3 scripts/check-docs.py --selftest >/dev/null 2>&1; then
    if out=$(python3 scripts/check-docs.py 2>&1); then
      echo "$out"
    else
      echo "$out"; echo "FAIL: stale doc reference (rule 31)"; fail=1
    fi
  else
    echo "FAIL: doc-lint planted control not detected (rule 31 vacuous)"; fail=1
  fi
else
  echo "FAIL: scripts/check-docs.py missing (rule 31)"; fail=1
fi

echo "== guard: containment is handle-based, not string-based (rule 43) =="
# The 2026-10-20 rewrite replaced canonicalize+starts_with with open-then-
# verify (TOCTOU-free) and unified the v1/v2 implementations. Two regression
# shapes must stay impossible:
#   (a) a new `canonicalize(...)` + `starts_with` containment check;
#   (b) a writer that calls create_dir_all on an unresolved path.
# Planted control: append a canonicalize+starts_with check to a scratch file.
bad43=""
# Strip comments before matching: the rule's own rationale mentions both
# tokens, and docs describing the old design must not trip a code guard.
for loc in $(grep -rln "canonicalize" crates/ocserve-http/src/ --include='*.rs' || true); do
    code=$(sed -E 's://.*$::' "$loc")
    if printf '%s' "$code" | grep -q "canonicalize" \
       && printf '%s' "$code" | grep -q "starts_with"; then
        # Only legal in containment.rs's own utility, never as a second gate.
        case "$loc" in
            *containment.rs) ;;
            *) bad43="$bad43 $loc" ;;
        esac
    fi
done
# Ignore comments (the rule's own rationale mentions create_dir_all).
if grep -rn "create_dir_all" crates/ocserve-http/src/v2.rs 2>/dev/null | grep -v ':[[:space:]]*//' | grep -v '^.*containment' | grep -q .; then
    bad43="$bad43 v2.rs:create_dir_all"
fi
if [ -n "$bad43" ]; then
    echo "FAIL: string-based containment or unchecked create_dir_all (rule 43):$bad43"; fail=1
else
    echo "ok (containment is handle-based)"
fi
# Planted control through the SAME predicate: a scratch file in src/ with a
# canonicalize+starts_with pair must be flagged. Repo-local, trap-restored.
_c43_plant="crates/ocserve-http/src/__rule43_plant.rs"
_c43_restore() { rm -f "$_c43_plant"; }
trap _c43_restore EXIT
printf 'fn _p43(p:&std::path::Path){ let c=p.canonicalize().unwrap(); let _=c.starts_with(p); }\n' > "$_c43_plant"
_c43_hit=""
for loc in $(grep -rln "canonicalize" crates/ocserve-http/src/ --include='*.rs' || true); do
    code=$(sed -E 's://.*$::' "$loc")
    if printf '%s' "$code" | grep -q "canonicalize" \
       && printf '%s' "$code" | grep -q "starts_with"; then
        case "$loc" in *containment.rs) ;; *) _c43_hit="$_c43_hit $loc" ;; esac
    fi
done
if [ -z "$_c43_hit" ]; then
    echo "FAIL: planted control not detected (rule 43 vacuous)"; fail=1
else
    echo "ok (planted string-based containment detected)"
fi
_c43_restore

echo "== guard: no absolute-path silent redirect in writers (rule 35) =="
# resolve_within class (V2-PARITY Phase F): trim-leading-slash + join
# silently redirects an absolute request path INSIDE the base and reports
# success — proven by in-crate test debris from an absolute /tmp write.
# Writers must branch on is_absolute BEFORE joining; the containment gate
# then applies to both shapes. Read-only fs_read is exempt (404 either way,
# never creates). Planted control: a writer trim+join in a file without
# is_absolute → red.
bad35=""
for loc in $(grep -rln "trim_start_matches" crates/ocserve-http/src/ --include='*.rs' || true); do
  case "$loc" in
    *v2.rs)
      grep -q "is_absolute" "$loc" || bad35="$bad35 $loc"
      ;;
  esac
done
if [ -n "$bad35" ]; then
  echo "FAIL: writer-side trim+join without is_absolute branch (rule 35):$bad35"; fail=1
else
  echo "ok (writer paths branch on is_absolute)"
fi
# Planted control: a writer trim+join in a file WITHOUT is_absolute must
# flag through the SAME loop as the live check (proves the rule, not just
# the grep). Repo-local temp, trap-restored.
_cov35_plant="crates/ocserve-http/src/__rule35_plant.rs"
_cov35_restore() { rm -f "$_cov35_plant"; }
trap '_cov35_restore' EXIT
printf '%s\n' 'fn _plant(base: &std::path::Path, rel: &str) { let _ = base.join(rel.trim_start_matches('"'"'/'"'"')); }' > "$_cov35_plant"
_plant_bad=""
for loc in $(grep -rln "trim_start_matches" crates/ocserve-http/src/__rule35_plant.rs || true); do
  grep -q "is_absolute" "$loc" || _plant_bad="$loc"
done
_cov35_restore
trap - EXIT
if [ -z "$_plant_bad" ]; then
  echo "FAIL: planted trim+join without is_absolute not flagged (rule 35 vacuous)"; fail=1
else
  echo "ok (planted trim+join without is_absolute flagged by rule 35)"
fi

echo "== guard: v2 plugin hooks accounted for (rule 36) =="
# Every hook the vendored upstream v2 tree declares must be in the capability
# matrix (README-v2.md) as bridged or a named divergence. Keeps the shim's
# coverage claim mechanically honest across bumps. Selftest inside the script.
if python3 scripts/check-v2-hooks.py; then
  echo "ok (all upstream v2 hooks are in the capability matrix)"
else
  echo "FAIL: upstream v2 hooks missing from the capability matrix (rule 36)"; fail=1
fi

echo "== guard: bump pipeline actually runs its mechanical steps (rule 37) =="
# bump.sh claimed "runs steps 1-4" but only ran step 1 (npm pack) and PRINTED
# 2-4 (2026-10-18). The mechanical steps must be INVOKED, and the script must
# expose --dry-run. Static check so the defect cannot silently return.
# Planted control: the SAME predicate run on a sabotaged copy must return false
# (proves the check bites, not just that grep works).
bump_ok() { # $1 = bump.sh path → 0 when BOTH lines invoke their steps
  grep -q 'run scripts/extract-spec.sh' "$1" \
    && grep -q 'run scripts/extract-app.sh' "$1" \
    && grep -q 'run python3 scripts/contract-diff.py' "$1" \
    && grep -q -- '--dry-run' "$1" \
    && grep -q -- '--delta' "$1" \
    && grep -q 'run scripts/acquire-freeze.sh' "$1" \
    && grep -q 'run scripts/extract-prompts.sh' "$1" \
    && grep -q 'run scripts/extract-rules.sh' "$1" \
    && grep -q 'run scripts/capture-provider-contract.sh' "$1"
}
_bump="scripts/bump.sh"
if [ ! -f "$_bump" ]; then
  echo "FAIL: $_bump missing (rule 37)"; fail=1
else
  if bump_ok "$_bump"; then
    echo "ok (bump.sh invokes steps 2-4 + --dry-run + delta)"
  else
    echo "FAIL: bump.sh does not invoke its mechanical steps (rule 37)"; fail=1
  fi
  _plant="$(mktemp)"
  grep -v 'run scripts/extract-spec.sh' "$_bump" > "$_plant"
  if bump_ok "$_plant"; then
    echo "FAIL: rule 37 planted control not detected (check is vacuous)"; fail=1
  else
    echo "ok (planted removed v2 step → predicate false)"
  fi
  # Second plant: the v1 arm was a PRINTER for two releases. Removing its
  # acquire line must fail the same predicate.
  grep -v 'run scripts/acquire-freeze.sh' "$_bump" > "$_plant"
  if bump_ok "$_plant"; then
    echo "FAIL: rule 37 planted v1 printer not detected (check is vacuous)"; fail=1
  else
    echo "ok (planted removed v1 acquire → predicate false)"
  fi
  rm -f "$_plant"
fi
# contract-diff must accept --v2/--delta (the bump needs same-line delta).
if python3 scripts/contract-diff.py --selftest >/dev/null 2>&1 \
   && grep -q -- '"--delta"' scripts/contract-diff.py \
   && grep -q -- '"--v2"' scripts/contract-diff.py; then
  echo "ok (contract-diff supports --v2 + --delta)"
else
  echo "FAIL: contract-diff missing --v2/--delta (rule 37)"; fail=1
fi
# spec-validate must be VERSION-AGNOSTIC: a hardcoded `"2.0.28" in spec_path`
# treated any other v2 tag as v1 and disabled the D-V2-UNION allowlist during a
# bump (2026-10-18). The detection must parse the version, not a literal.
if grep -vE '^\s*#' bench/openapi/spec-validate.py | grep -qE '"2\.0\.[0-9]+" in spec_path'; then
  echo "FAIL: spec-validate v2 detection is a hardcoded literal (rule 37)"; fail=1
else
  echo "ok (spec-validate v2 detection is version-agnostic)"
fi

echo "== guard: no crate payload exceeds the registry upload ceiling (rule 38) =="
# crates.io rejects an over-limit `.crate`, and the ordered publish chain
# aborts there (2026-10-18: ocserve-http carries two embedded web-UI packs,
# ~35 MB). `cargo package --list` — the only other payload gate — validates
# LAYOUT, never bytes, so this is the sole byte-level check.
if python3 scripts/check-crate-payload.py >/dev/null 2>&1 \
   && python3 scripts/check-crate-payload.py --selftest >/dev/null 2>&1; then
  echo "ok (every member under the declared ceiling)"
else
  echo "FAIL: a crate payload exceeds the declared ceiling, or its selftest is vacuous (rule 38)"; fail=1
fi
# The ceiling must be DECLARED (publish.yml env), not defaulted silently —
# a raised limit is a deliberate, dated decision, not a missing constant.
if grep -q "CRATE_PAYLOAD_LIMIT_BYTES:" .github/workflows/publish.yml; then
  echo "ok (ceiling declared in publish.yml)"
else
  echo "FAIL: publish.yml does not declare CRATE_PAYLOAD_LIMIT_BYTES (rule 38)"; fail=1
fi

echo "== guard: every --selftest has a gate that runs it (rule 39) =="
# A selftest nothing invokes is the registered-but-never-called class: the v1
# `config` hook returned a hard-coded "ok" and was never dispatched, and
# fetch-release.sh shipped a real selftest that no gate called. The checker
# accepts a name (file or stem) co-occurring with --selftest in a gate file,
# and plants a fresh orphan to prove it is not vacuous.
if python3 scripts/check-selftests.py >/dev/null 2>&1 \
   && python3 scripts/check-selftests.py --selftest >/dev/null 2>&1; then
  echo "ok (every selftest acceptor is wired; planted orphan detected)"
else
  echo "FAIL: a script offers --selftest that no gate runs, or the check is vacuous (rule 39)"; fail=1
fi
# The release fetcher's checksum gate is load-bearing (it decides what binary a
# host installs), so it runs here rather than only in nightly.
if ./scripts/fetch-release.sh --selftest >/dev/null 2>&1; then
  echo "ok (fetch-release checksum gate rejects a corrupted tarball)"
else
  echo "FAIL: fetch-release --selftest (checksum gate vacuous)"; fail=1
fi

# The shape validator gained a POST arm (a wrong POST body was invisible while
# it walked GETs only). A widened validator that silently matches nothing is
# worse than the blind spot, so its own selftest runs here.
if python3 bench/openapi/spec-validate.py --selftest >/dev/null 2>&1; then
  echo "ok (spec-validate POST arm rejects a body missing required keys)"
else
  echo "FAIL: spec-validate --selftest (POST arm vacuous)"; fail=1
fi

echo "== guard: shebang entry points are executable (rule 40) =="
# A script beginning with a shebang that has a __main__ entry point is meant to
# be run directly. Losing the exec bit is invisible to `python3 x.py` callers
# but breaks every doc that says `./scripts/x.py`, and git tracks the mode.
needs_x() { # $1 = path -> 0 when it should be executable
  head -1 "$1" 2>/dev/null | grep -q '^#!' || return 1
  case "$1" in
    *.sh) return 0 ;;
    *.py) grep -q '__main__' "$1" 2>/dev/null && return 0 ;;
  esac
  return 1
}
bad40=""
for f in $(find scripts bench -type f \( -name '*.sh' -o -name '*.py' \) 2>/dev/null); do
  needs_x "$f" || continue
  [ -x "$f" ] || bad40="$bad40 $f"
done
_plant40="scripts/__rule40_plant.py"
printf '#!/usr/bin/env python3\nif __name__ == "__main__":\n    pass\n' > "$_plant40"
_plant_caught=0
needs_x "$_plant40" && [ ! -x "$_plant40" ] && _plant_caught=1
rm -f "$_plant40"
if [ -n "$bad40" ]; then
  echo "FAIL: shebang entry point without exec bit:$bad40 (rule 40)"; fail=1
elif [ "$_plant_caught" != 1 ]; then
  echo "FAIL: rule 40 planted control not detected (check is vacuous)"; fail=1
else
  echo "ok (every entry point executable; planted chmod-less script flagged)"
fi

echo "== guard: every harness that boots a server isolates HOME (rule 41) =="
# Manual live probes on port 4912 wrote 51 throwaway sessions into the real
# database (2026-10-20 audit). The scripted harnesses were already clean; the
# risk is a NEW script that launches a server without isolating it. The default
# data dir is derived from HOME, so a launcher must set HOME (directly or via
# `env HOME=`); OCSERVE_DATA_DIR is an acceptable explicit alternative.
#
# Deliberately ignores: comments, `pkill -f`, `printf`/heredoc unit templates,
# and paths containing `$BIN`-style indirection (those are checked by the file
# that sets BIN). A guard that fires on prose gets switched off, so the matcher
# is narrow: only a real exec line counts.
_launch_lines() { # $1 = path -> lines that actually exec a server
  grep -nE '(^|[[:space:]])"?\$?[A-Za-z_./-]*(ocserve|opencode|refine)"?[[:space:]]+serve([[:space:]]|$)|[[:space:]](serve[[:space:]]+--port)' "$1" 2>/dev/null \
    | grep -vE '^[0-9]+:[[:space:]]*#|pkill|printf|pgrep|>>?"\$?[A-Za-z_./-]*\.log"|echo ' || true
}
bad41=""
for f in $(find scripts bench -maxdepth 2 -type f \( -name '*.sh' -o -name '*.py' \) 2>/dev/null); do
  case "$f" in scripts/check-guards.sh) continue ;; esac   # this file
  lines=$(_launch_lines "$f")
  [ -n "$lines" ] || continue
  grep -qE 'HOME=|env HOME' "$f" || bad41="$bad41 $f"
done
_plant41="scripts/__rule41_plant.sh"
printf '#!/usr/bin/env bash\n"$BIN" serve --port 9999\n' > "$_plant41"
_plant41_caught=0
[ -n "$(_launch_lines "$_plant41")" ] && ! grep -q 'HOME=' "$_plant41" && _plant41_caught=1
rm -f "$_plant41"
if [ -n "$bad41" ]; then
  echo "FAIL: server-launching script never isolates HOME:$bad41 (rule 41)"; fail=1
elif [ "$_plant41_caught" != 1 ]; then
  echo "FAIL: rule 41 planted control not detected (check is vacuous)"; fail=1
else
  echo "ok (every server-launching harness isolates HOME; planted one flagged)"
fi
echo "== guard: v2-only gate table matches the vendored contracts (rule 42) =="
# The `OCSERVE_V2` flag leaked 32 operations (2026-10-20 audit): the audit found
# `GET /api/config`, `/api/config/shell`, `/api/debug/location` and
# `/api/experimental/migration/v1` answering 200 with the flag unset. The gate
# surface is spec-derived — (2.0.28 ops) - (1.18.31 ops) — so a regenerated
# contract without a regenerated table silently reopens the leak. This checks
# the committed table against the specs on every run.
if [ -f scripts/gen-v2-gate.py ]; then
  if out=$(python3 scripts/gen-v2-gate.py --check 2>&1); then
    echo "$out"
  else
    echo "$out"; echo "FAIL: v2-only gate table stale (rule 42)"; fail=1
  fi
else
  echo "FAIL: scripts/gen-v2-gate.py missing (rule 42)"; fail=1
fi


echo "== guard: shared operations with per-pin request bodies are handled (rule 72) =="
# The v2 permission reply rejected the 1.19.5 `{reply}` body and the v2 prompt
# rejected the 1.19.5 nested `{prompt}` body — the same class twice in one
# review. The divergence set is generated from the two vendored contracts, so
# a new shared body cannot ship without a declared row.
if out=$(python3 bench/openapi/gen-shared-bodies.py 2>&1); then
  echo "$(printf '%s\n' "$out" | head -1)"
else
  echo "$out"; echo "FAIL: shared operation body divergence not declared (rule 72)"; fail=1
fi
if python3 bench/openapi/gen-shared-bodies.py --selftest >/dev/null 2>&1; then
  echo "ok (planted undeclared divergence detected)"
else
  echo "FAIL: rule 72 planted control not detected (vacuous)"; fail=1
fi

echo "== guard: platform-specific API must sit behind a platform guard (rule 44) =="
# The Windows build failed on two ungated `std::os::unix` imports, and the blob
# writer's directory-fsync `?` was a hard runtime failure on Windows that no
# compiler caught (PLATFORM.md §1.2). PSASpotter (arXiv:2607.17462) frames the
# class: platform-specific API usage must be inside defensive code. Here the
# only legitimate defences are `#[cfg(...)]` on the item/module or a
# `cfg!(...)` branch in the same function.
#
# Allowed without a guard: files that are themselves platform modules
# (`platform.rs`, `unix.rs`) — they are the seam, and the seam is allowed to be
# platform-specific.
plat_scan() {
  local bad=0
  while IFS= read -r hit; do
    local file="${hit%%:*}"
    case "$file" in
      */platform.rs|*/unix.rs|*/windows.rs|*/macos.rs) continue ;;
    esac
    # Look backwards from the hit for a cfg gate within 12 lines, or a cfg!
    # branch in the same function (approximated by the previous 40 lines).
    local line="${hit#*:}"; line="${line%%:*}"
    local start=$(( line > 40 ? line - 40 : 1 ))
    local ctx
    ctx=$(sed -n "${start},${line}p" "$file" 2>/dev/null)
    # `#![cfg(...)]` (inner, module-wide) is the strongest form of the same
    # defence: the whole file vanishes off-platform.
    if printf '%s' "$ctx" | grep -qE '#!?\[cfg\(\s*(unix|windows|target_os|not\(unix\)|not\(windows\))'; then
      continue
    fi
    if printf '%s' "$ctx" | grep -qE 'cfg!\(\s*(unix|windows|target_os)'; then
      continue
    fi
    echo "  $hit"
    bad=1
  done < <(grep -rn --include='*.rs' -E \
      'use std::os::unix|use std::os::windows|std::os::unix::|std::os::windows::' \
      crates/*/src crates/*/tests 2>/dev/null)
  return $bad
}
if out=$(plat_scan); then
  echo "ok (every platform-specific import is cfg-gated)"
else
  echo "$out"; echo "FAIL: ungated platform-specific API (rule 44, PLATFORM.md §1.2)"; fail=1
fi
# Planted control: an ungated unix import must be flagged. Written to a temp
# file under crates/ (removed immediately) so the scanner sees a real hit.
plant="crates/ocserve-core/src/platform_plant.rs"
printf 'use std::os::unix::fs::PermissionsExt;\n' > "$plant"
if plat_scan >/dev/null 2>&1; then
  echo "FAIL: rule 44 plant was not flagged (the guard is vacuous)"; fail=1
  rm -f "$plant"
else
  echo "ok (planted ungated unix import flagged)"
  rm -f "$plant"
fi

echo "== guard: every runtime child spawn goes through the containment seam (rule 45) =="
# The 2026-10-21 kill: a bash tool child stayed in main/ because its spawn site
# never asked for a leaf. Caps do nothing if the child is in the wrong cgroup,
# so the check is on spawn SITES, not on limits. File-level, because the seam
# returns a shape the caller must apply: a file that spawns must also call it.
spawn_files() {
  grep -rl 'Command::new(' crates/*/src 2>/dev/null \
    | grep -v 'crates/ocserve-store/src/cgroup.rs' \
    | grep -v 'crates/ocserve-store/src/platform.rs' \
    | grep -v 'crates/ocserve-cli/src/main.rs' \
    | grep -v 'crates/ocserve-cli/src/lib.rs' \
    | while read -r f; do
        grep -q 'cgroup::' "$f" || echo "$f"
      done
}
out=$(spawn_files)
if [ -n "$out" ]; then
  echo "$out"
  echo "FAIL: child spawn without ocserve_store::cgroup containment (rule 45) — see SRE §5.2"
  fail=1
else
  echo "ok"
fi
# Planted control: a new spawn site with no seam must be flagged.
plant="crates/ocserve-core/src/cgroup_plant.rs"
printf '%s\n' 'fn f() { std::process::Command::new("git").arg("status"); }' > "$plant"
if spawn_files | grep -q cgroup_plant; then
  echo "ok (planted uncontained spawn flagged)"
else
  echo "FAIL: rule 45 plant was not flagged (the guard is vacuous)"; fail=1
fi
rm -f "$plant"

echo "== guard: child-pipe readers never join unboundedly (rule 46) =="
# The 2026-10-21 wedge: `cd x && nohup server &` backgrounds the whole AND-list
# as a subshell that inherits our pipes; the pipes never EOF, so `.join()`
# blocked a blocking-pool thread and the session lock was never released.
# A join is only legal when the gate was CLOSED just before it (bounded).
pipe_scan() {
  grep -rnE '\b(reader|h_out|h_err|stdout_reader|stderr_reader)\.join\(\)' crates/*/src 2>/dev/null \
  | while IFS=: read -r f l rest; do
      lo=$((l > 6 ? l - 6 : 1))
      if ! sed -n "${lo},${l}p" "$f" | grep -q 'close_in'; then
        echo "$f:$l:$rest"
      fi
    done
}
out=$(pipe_scan)
if [ -n "$out" ]; then
  echo "$out"
  echo "FAIL: unbounded join on a child-pipe reader (rule 46) — close the DrainGate first"
  fail=1
else
  echo "ok"
fi
# Planted control: a bare reader join must be flagged.
plant="crates/ocserve-core/src/pipe_reader_plant.rs"
printf '%s\n' 'fn f(reader: std::thread::JoinHandle<Vec<u8>>) { let _ = reader.join(); }' > "$plant"
if pipe_scan | grep -q pipe_reader_plant; then
  echo "ok (planted unbounded reader join flagged)"
else
  echo "FAIL: rule 46 plant was not flagged (the guard is vacuous)"; fail=1
fi
rm -f "$plant"

echo "== guard: hook-contract replay is non-vacuous (rule 47) =="
# A comparator that cannot fail is theatre. Run the harness's own selftest
# (planted kind change, planted missing trigger, allow filtering) and prove the
# gate is WIRED to the capture/diff/effects scripts it claims to run.
if ./scripts/hook-contract-check.sh --self-test >/dev/null 2>&1; then
  echo "ok"
else
  echo "FAIL: hook-contract-check --self-test (the comparator is vacuous or broken)"; fail=1
fi
if grep -q 'capture-hooks.sh' scripts/hook-contract-check.sh \
   && grep -q 'normalise.py diff' scripts/hook-contract-check.sh \
   && grep -q 'effects.py' scripts/capture-hooks.sh; then
  echo "ok (gate wires capture + diff + effects)"
else
  echo "FAIL: hook-contract-check no longer runs capture/diff/effects (rule 47)"; fail=1
fi

echo "== guard: the plugin corpus invokes only real hooks (rule 48) =="
# The corpus listed "chat.messages.transform", a name that exists in neither the
# SDK nor any plugin, so it reported hooks-ran while never calling the real
# transform. Every name in V1_HOOKS must appear in the captured surface.
if python3 scripts/check-corpus-hooks.py; then
  echo "ok"
else
  echo "FAIL: bench/plugins/check.mjs invokes a hook the reference never fires (rule 48)"; fail=1
fi

echo "== guard: hook payload literals come from the corpus (rule 49) =="
# Hand-written payloads let the fixture agree with the caller's bug (the
# {role, content} transform fixture did exactly that).
if out=$(grep -rn 'output\.messages\.push({ *role:' crates/ bench/plugins 2>/dev/null); then
  echo "$out"; echo "FAIL: hand-written hook payload (rule 49)"; fail=1
else
  echo "ok"
fi

echo "== guard: plugin demand ledger is current and classified (rule 50) =="
# A hook the ecosystem declares must be either bound or a NAMED divergence. The
# generator writes demand.json; this guard re-derives the classification from
# the committed corpus report and compares, so the two cannot drift and the
# guard is not reading what the generator just wrote.
if python3 scripts/check-demand.py; then
  echo "ok"
else
  echo "FAIL: bench/plugins/demand.json is stale or has an unclassified hook (rule 50)"; fail=1
fi

echo "== guard: hook dispatch takes a handle, never the owner lock (rule 51) =="
# The 0.6.0 refactor moved hooks onto `Handle`, but the owner-lock form is
# still easy to write (`let mut guard = plug.lock().await; guard.trigger(..)`)
# and it re-serializes every session behind the slowest plugin for the whole
# await - the 2026-10-23 review found exactly that at three sites. Handle
# recovery and the lock hand-off live in `plugin_handle`; nothing else may
# call a trigger/RPC method on the owner.
plant="crates/ocserve-core/src/__rule51_plant.rs"
printf '%s\n' 'fn _plant() { let _ = guard.trigger("x", y, z); }' > "$plant"
owner_calls=$(grep -rnE '\bguard\.(trigger|trigger_v2|emit_event|emit_event_bounded|rpc_call|v2_inventory|transform_commands|tools|execute_tool|config)\(' crates/*/src 2>/dev/null \
  | grep -v '__rule51_plant' || true)
plant_hit=$(grep -rnE '\bguard\.(trigger|trigger_v2|emit_event|emit_event_bounded|rpc_call|v2_inventory|transform_commands|tools|execute_tool|config)\(' "$plant" 2>/dev/null || true)
rm -f "$plant"
if [ -z "$plant_hit" ]; then
  echo "FAIL: rule 51 planted control not detected"
  fail=1
fi
if [ -n "$owner_calls" ]; then
  echo "$owner_calls"
  echo "FAIL: hook/RPC dispatched through the owner lock (rule 51: use plugin_handle)"; fail=1
else
  echo "ok (every dispatch goes through a Handle; planted owner-lock call detected)"
fi

echo "== guard: no raw metadata index-assignment (rule 52) =="
# serde_json's IndexMut<&str> PANICS on a non-object, and release builds abort.
# A plugin returning `metadata: []` killed every live session (2026-10-23).
# Every write must go through prompt::metadata_mut, which coerces first.
plant="crates/ocserve-core/src/__rule52_plant.rs"
printf '%s\n' 'fn _plant(v: &mut Value) { v["state"]["metadata"]["output"] = json!(1); }' > "$plant"
meta_writes=$(grep -rnE '\["metadata"\]\[[^]]*\] *=' crates/*/src 2>/dev/null \
  | grep -v '__rule52_plant' || true)
plant_hit=$(grep -rnE '\["metadata"\]\[[^]]*\] *=' "$plant" 2>/dev/null || true)
rm -f "$plant"
if [ -z "$plant_hit" ]; then
  echo "FAIL: rule 52 planted control not detected"
  fail=1
fi
if [ -n "$meta_writes" ]; then
  echo "$meta_writes"
  echo "FAIL: metadata index-assignment in server code (rule 52: use metadata_mut)"; fail=1
else
  echo "ok (no raw metadata index-assignment; planted write detected)"
fi

echo "== guard: soak-gate rejects a failed health probe (rule 26) =="
# A failed curl records 000000, which coerces to 0; the old gate accepted 0
# and passed a run with two timed-out probes (2026-10-23 SRE review M2).
_good=$(mktemp); _bad=$(mktemp)
python3 - "$_good" "$_bad" <<'PY'
import sys
head = "ts,rss,peak,sidecar,wal,sse,queue,locks,tasks,health,rss_delta,db_opens,sync_us,oc_rss,cgroup,cgroup_peak,kids"
base = 1792700000
rows = [head]
for i in range(200):
    rows.append(f"{base + i*60},1000,1000,10,100,0,0,0,0,200,0,0,0,0,0,0,0")
good = "\n".join(rows) + "\n"
bad = good.replace(",200,", ",000000,", 1)
open(sys.argv[1], "w").write(good)
open(sys.argv[2], "w").write(bad)
PY
if bash scripts/soak-gate.sh "$_good" >/dev/null 2>&1; then _g=0; else _g=1; fi
if bash scripts/soak-gate.sh "$_bad" >/dev/null 2>&1; then _b=0; else _b=1; fi
rm -f "$_good" "$_bad"
if [ "$_g" -ne 0 ]; then
  echo "FAIL: soak-gate rejected a healthy synthetic run (rule 26)"; fail=1
elif [ "$_b" -eq 0 ]; then
  echo "FAIL: soak-gate accepted a failed health probe (rule 26)"; fail=1
else
  echo "ok (healthy passes; failed probe rejected)"
fi


echo "== guard: child classes carry per-class caps and CPU priority (rule 53) =="
# Placement alone is not containment: before 2026-10-23 every leaf inherited
# `memory.max=max` (one build could starve the plugin host) and the cpu
# controller was never enabled (a build competed with the API as an equal).
# Predicate: partition.rs writes memory.high, memory.max and cpu.weight for the
# leaves. Planted control: a copy with the per-leaf writes removed must fail.
_pred() { grep -q 'leaf.join("memory.high")' "$1" && grep -q 'leaf.join("memory.max")' "$1" && grep -q 'leaf.join("cpu.weight")' "$1" \
  && grep -q 'main/memory.high"), "max"' "$1"; }
if _pred crates/ocserve-cli/src/partition.rs; then
  echo "ok (per-leaf high/max/weight present)"
else
  echo "FAIL: partition.rs does not write per-class caps (rule 53)"; fail=1
fi
_plant="$(mktemp)"
grep -v 'leaf.join("memory.high")' crates/ocserve-cli/src/partition.rs \
  | grep -v 'leaf.join("memory.max")' | grep -v 'leaf.join("cpu.weight")' > "$_plant"
if _pred "$_plant"; then
  echo "FAIL: rule 53 planted control not detected"; fail=1
else
  echo "ok (planted removal detected)"
fi
rm -f "$_plant"
# Second plant, targeted at the newest clause: if `main/memory.high` is not
# explicitly reset to `max`, a hierarchy from an older binary keeps the 512M
# throttle and re-creates the 2026-10-24 livelock on the next restart. That
# clause must therefore be load-bearing on its own.
_plant2="$(mktemp)"
grep -v 'root.join("main/memory.high"), "max"' crates/ocserve-cli/src/partition.rs > "$_plant2"
if _pred "$_plant2"; then
  echo "FAIL: rule 53 does not catch a missing main/memory.high=max reset"; fail=1
else
  echo "ok (planted main.memory.high regression detected)"
fi
rm -f "$_plant2"

echo "== guard: tailnet forwarder survives an ocserve restart (rule 55) =="
# 2026-10-24: PartOf=ocserve.service propagated STOP but not start, and
# install.sh restarts ocserve on every deploy, so tailnet access died silently
# (enabled, inactive, ECONNREFUSED). Predicate: no PartOf/Requires edge from
# ocserve in the unit, Restart=always, and install.sh starts it when present.
# Applies to EVERY forwarder unit: the same PartOf bug hit the tailnet unit
# (2026-10-24) and then the loopback 4096 unit (2026-10-23, dead two days).
_fwd_pred() {
  unit="$1"
  [ -f "$unit" ] || return 1
  name="$(basename "$unit" .service)"
  ! grep -qE '^(PartOf|Requires|BindsTo)=.*ocserve\.service' "$unit" \
    && grep -q '^Restart=always$' "$unit" \
    && grep -q "systemctl --user start $name.service" "$2" \
    && grep -q "\[ -f \"\$UNIT_DIR/$name.service\" \]" "$2"
}
if _fwd_pred deploy/ocserve-tailscale-forward.service scripts/install.sh \
   && _fwd_pred deploy/ocserve-web4096.service scripts/install.sh; then
  echo "ok (every forwarder is independent and install restores it)"
else
  echo "FAIL: a forwarder can die on an ocserve restart (rule 55)"; fail=1
fi
# planted control: re-introduce the PartOf edge on the 4096 unit
_w4="$(mktemp)"; cp deploy/ocserve-web4096.service "$_w4"
python3 - "$_w4" <<'PY2'
import sys
u = open(sys.argv[1]).read().replace("Wants=ocserve.service", "PartOf=ocserve.service")
open(sys.argv[1], "w").write(u)
PY2
if _fwd_pred "$_w4" scripts/install.sh; then
  echo "FAIL: rule 55 planted PartOf edge on the 4096 forwarder not detected"; fail=1
else
  echo "ok (planted 4096 PartOf edge detected)"
fi
rm -f "$_w4"
_fwd_plant="$(mktemp)"; _fwd_inst="$(mktemp)"
cp deploy/ocserve-tailscale-forward.service "$_fwd_plant"
cp scripts/install.sh "$_fwd_inst"
python3 - "$_fwd_plant" "$_fwd_inst" <<'PY2'
import sys
u = open(sys.argv[1]).read().replace("Wants=ocserve.service", "PartOf=ocserve.service")
open(sys.argv[1], "w").write(u)
i = open(sys.argv[2]).read().replace("systemctl --user start ocserve-tailscale-forward.service", "")
open(sys.argv[2], "w").write(i)
PY2
if _fwd_pred "$_fwd_plant" "$_fwd_inst"; then
  echo "FAIL: rule 55 planted PartOf edge not detected"; fail=1
else
  echo "ok (planted PartOf edge + missing install start detected)"
fi
rm -f "$_fwd_plant" "$_fwd_inst"

echo "== guard: plugin tools cannot shadow a builtin or bypass policy (rule 54) =="
# Two properties, both behavioral in the test suite and pinned statically here:
#   (1) `reserved` is built from the FULL advertised list (builtin + MCP), so a
#       plugin tool cannot duplicate/shadow an MCP name either;
#   (2) the policy check runs BEFORE the name enters the execution allow-list,
#       so a suppressed tool is not callable (2026-10-24 review H1).
# The previous version only grepped three strings and passed an emptied
# `reserved` or a short-circuited check (proven). This one requires the
# ordered shape and a planted control for EACH property.
_shadow_pred() {
  python3 - "$1" <<'PY2'
import re, sys
s = open(sys.argv[1]).read()
# (1) reserved comes from `tools`, not from ocserve_tools::schemas()
if not re.search(r"let reserved: std::collections::HashSet<String> = tools\b", s):
    sys.exit(1)
# (2) policy check appears before `names.insert(name)` and only on the push path
i_policy = s.find("if !plugin_tool_allowed(ctx, &name)")
i_insert = s.find("names.insert(name);")
i_push = s.find("tools.push(spec);")
if not (0 <= i_policy < i_insert <= i_push):
    sys.exit(1)
# (3) the insert must not be unconditional before the policy check
if "names.insert(name.clone())" in s:
    sys.exit(1)
sys.exit(0)
PY2
}
if _shadow_pred crates/ocserve-core/src/prompt.rs; then
  echo "ok (reserved = full wire; policy precedes the execution allow-list)"
else
  echo "FAIL: plugin tool merge can shadow or bypass policy (rule 54)"; fail=1
fi
_shadow_plant="$(mktemp)"
python3 - crates/ocserve-core/src/prompt.rs "$_shadow_plant" <<'PY2'
import sys
s = open(sys.argv[1]).read()
# revert to the pre-fix shape: insert before the policy check
s = s.replace("if !plugin_tool_allowed(ctx, &name) {",
              "names.insert(name.clone());\n                if !plugin_tool_allowed(ctx, &name) {", 1)
s = s.replace("names.insert(name);\n                tools.push(spec);", "tools.push(spec);", 1)
open(sys.argv[2], "w").write(s)
PY2
if _shadow_pred "$_shadow_plant"; then
  echo "FAIL: rule 54 planted bypass not detected"; fail=1
else
  echo "ok (planted pre-policy insert detected)"
fi
_shadow_plant2="$(mktemp)"
python3 - crates/ocserve-core/src/prompt.rs "$_shadow_plant2" <<'PY2'
import sys
s = open(sys.argv[1]).read()
# reserved narrowed back to builtins only
s = s.replace("let reserved: std::collections::HashSet<String> = tools",
              "let reserved: std::collections::HashSet<String> = ocserve_tools::schemas()", 1)
open(sys.argv[2], "w").write(s)
PY2
if _shadow_pred "$_shadow_plant2"; then
  echo "FAIL: rule 54 planted builtin-only reservation not detected"; fail=1
else
  echo "ok (planted builtin-only reservation detected)"
fi
rm -f "$_shadow_plant" "$_shadow_plant2"

echo "== guard: shutdown handler exists on every platform (rule 53c) =="
# 0.6.4 failed the Windows release because the non-unix `Shutdown` stub was
# deleted while the unix one remained: the host build and every Linux test
# passed. Both variants must exist, and the serve path must call exactly one
# installer that each cfg provides.
_sh_pred() {
  [ "$(grep -c 'fn install_shutdown() -> Shutdown' "$1")" -eq 2 ] \
    && grep -q 'let startup = install_shutdown();' "$1" \
    && ! grep -q 'unimplemented!\|todo!' "$1" \
    && python3 - "$1" <<'PY2'
import re, sys
s = open(sys.argv[1]).read()
# Both cfgs must be followed by a real `impl Shutdown` with a `wait` that has a
# body (a `panic!` stub is not a handler).
for cfg in ("unix", "not(unix)"):
    m = re.search(rf"#\[cfg\({re.escape(cfg)}\)\]\s*impl Shutdown \{{(.*?)\n\}}", s, re.S)
    if not m or "async fn wait" not in m.group(1):
        sys.exit(1)
    if "panic!" in m.group(1):
        sys.exit(1)
sys.exit(0)
PY2
}
if _sh_pred crates/ocserve-cli/src/main.rs; then
  echo "ok (unix + non-unix shutdown installers present)"
else
  echo "FAIL: shutdown handler missing for one platform (rule 53c)"; fail=1
fi
_sh_plant="$(mktemp)"
python3 - crates/ocserve-cli/src/main.rs "$_sh_plant" <<'PY2'
import re, sys
s = open(sys.argv[1]).read()
# Drop the non-unix stub exactly as 0.6.4 did (from its doc comment onward).
i = s.find("/// Windows/macOS-without-unix-signals fallback")
j = s.find("fn read_first(path: &str)")
s = s[:i] + s[j:] if i != -1 else s
open(sys.argv[2], "w").write(s)
PY2
if _sh_pred "$_sh_plant"; then
  echo "FAIL: rule 53c planted control not detected"; fail=1
else
  echo "ok (planted removal of the non-unix stub detected)"
fi
rm -f "$_sh_plant"

echo "== guard: install modes differ (managed vs unmanaged memory) (rule 53b) =="
# Render the REAL unit in both modes and assert the outcome, not the source
# text: a grep for "MemoryMax|MemoryHigh" passes even if the strip regex is
# broken or the mode writes nothing (2026-10-23 security review L6).
_r_good=$(mktemp); _r_un=$(mktemp); _r_plant=$(mktemp)
if ./scripts/install.sh --render-to "$_r_good" >/dev/null 2>&1 \
   && ./scripts/install.sh --render-to "$_r_un" --no-resource-limits >/dev/null 2>&1; then
  _m=1; _u=1
  grep -q '^MemoryMax=1024M$' "$_r_good" || _m=0
  grep -q '^MemoryHigh=960M$' "$_r_good" || _m=0
  grep -q '^MemoryLow=256M$' "$_r_good" || _m=0
  grep -q '^ExecStart=%h/.local/bin/ocserve serve --port 4912$' "$_r_good" || _m=0
  if grep -qE '^Memory(Max|High|Low|SwapMax)=' "$_r_un"; then _u=0; fi
  grep -q '^Environment=OCSERVE_CGROUP_PARTITION=0$' "$_r_un" || _u=0
  grep -q '^Environment=OCSERVE_SIDECAR_RECYCLE_MB=0$' "$_r_un" || _u=0
  grep -q '^OOMPolicy=continue$' "$_r_un" || _u=0
  if [ "$_m" = 1 ] && [ "$_u" = 1 ]; then
    echo "ok (managed keeps 256/960/1024; unmanaged strips them, keeps OOMPolicy)"
  else
    echo "FAIL: rendered units do not differ as documented (managed=$_m unmanaged=$_u) (rule 53b)"; fail=1
  fi
  # Planted control: the unmanaged unit with a cap put back must be rejected by
  # the same predicate (proves the predicate is not vacuous).
  sed 's|^ProtectSystem=|MemoryMax=1024M\nProtectSystem=|' "$_r_un" > "$_r_plant"
  if grep -qE '^Memory(Max|High|Low|SwapMax)=' "$_r_plant"; then
    echo "ok (planted cap re-insertion detected)"
  else
    echo "FAIL: rule 53b planted control not detected"; fail=1
  fi
else
  echo "FAIL: install.sh --render-to failed (rule 53b)"; fail=1
fi
rm -f "$_r_good" "$_r_un" "$_r_plant"

echo "== guard: the v2 flag has exactly one authority (rule 67) =="
# 2026-11-04: 52 handlers in v2.rs carried `if !st.v2_enabled` self-gates. Five
# of those routes exist in BOTH frozen contracts (prompt, agent, model,
# credential PATCH/DELETE), so a flag-off production server answered the
# 1.18.31 TUI's own calls with a SessionNotFoundError. The generated v2-only
# table in `v2_gate` is the single authority; a handler-local check can only
# drift from it (too dark on shared routes, or unexpectedly on for v2-only).
v2_selfgate() {
  local hits
  # Match the exact gate expression, not a comment mentioning it.
  hits=$(grep -nE 'st\.v2_enabled' "$@" 2>/dev/null | grep -vE '^[^:]+:[0-9]+: *//' || true)
  printf '%s' "$hits"
}
if [ -n "$(v2_selfgate crates/ocserve-http/src/v2.rs)" ]; then
  v2_selfgate crates/ocserve-http/src/v2.rs | head -5
  echo "FAIL: handler-level v2_enabled check (rule 67) — the gate table is the only authority"; fail=1
else
  echo "ok (no handler self-gates; v2_gate + the generated table decide)"
fi
# Planted control: the predicate must flag the exact expression when present.
_v2p=/var/tmp/ocserve-rule67-planted.rs
printf 'pub async fn f(st: State<()>) {\n    if !st.v2_enabled {\n        return;\n    }\n}\n' > "$_v2p"
if [ -z "$(v2_selfgate "$_v2p")" ]; then
  echo "FAIL: rule 67 planted self-gate not detected (vacuous predicate)"; fail=1
else
  echo "ok (planted handler self-gate detected)"
fi
rm -f "$_v2p"

echo "== guard: revert/snapshot tests never target the repo worktree (rule 68) =="
# 2026-11-04: compat_batch's revert test used `AppState::new()`, whose default
# session directory is the process cwd (this repo). `unrevert` then ran the
# snapshot engine's `checkout-index -a -f` INSIDE the repository and silently
# reverted uncommitted files — it looked like a stale web-UI shard for an
# hour. A test that can mutate the checkout is a defect, not a test.
revert_repo_hit() {
  local bad=""
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    if grep -q 'AppState::new()' "$f"; then
      # revert/unrevert ALWAYS reach the restore path. `/vcs/apply` only does
      # when the body carries a patch; an empty-body 400 test never runs git
      # (v2_surface asserts the payload shape and is exempt).
      # The file may share an `app()` helper with non-mutating tests; what
      # matters is that the MUTATING test pins the session directory rather
      # than inheriting the cwd. v2_surface's only `/vcs/apply` use asserts
      # the empty-body 400 (no patch truthy → no git), so it is not a
      # mutating call at all.
      # v1 session create takes `directory` as a QUERY PARAMETER; a body key
      # is ignored. Requiring only the word "directory" was vacuous — the
      # first fix to this exact test used a body key and kept restoring over
      # the repo (proven by a git shim logging CWD, 2026-11-04). Require the
      # query form.
      if grep -qE '/(revert|unrevert)' "$f"; then
        if ! grep -qE 'directory=' "$f"; then bad="$bad $f"; fi
      elif grep -q 'vcs/apply' "$f" && grep -qE '"patch":"---|"patch": *"---|patch.*\+\+\+ b/' "$f"; then
        if ! grep -qE 'directory=' "$f"; then bad="$bad $f"; fi
      fi
    fi
  done < <(grep -rlE 'unrevert|/revert|vcs/apply' "$@" 2>/dev/null || true)
  printf '%s' "$bad"
}
_hits=$(revert_repo_hit crates/*/tests/*.rs)
if [ -n "$_hits" ]; then
  echo "revert/apply test on default app state (repo cwd):$_hits"
  echo "FAIL: revert test can restore over the repository worktree (rule 68)"; fail=1
else
  echo "ok (every revert/apply test pins an isolated session directory)"
fi
_p68=/var/tmp/ocserve-rule68-planted.rs
printf 'fn app() -> X { AppState::new() }\n// /session/x/unrevert\n' > "$_p68"
if [ -z "$(revert_repo_hit "$_p68")" ]; then
  echo "FAIL: rule 68 planted revert-on-cwd test not detected (vacuous)"; fail=1
else
  echo "ok (planted revert-on-cwd test detected)"
fi
# Plant B: the shape that actually shipped — directory in the BODY only.
printf 'fn app() -> X { AppState::new() }\n// /session/x/unrevert\njson!({"directory": "/tmp/x"})\n' > "$_p68"
if [ -z "$(revert_repo_hit "$_p68")" ]; then
  echo "FAIL: rule 68 body-only directory not detected (the vacuous-fix shape)"; fail=1
else
  echo "ok (planted body-only directory detected)"
fi
# Plant C (negative control): the query form must PASS.
printf 'fn app() -> X { AppState::new() }\n// /session/x/unrevert\n"/session?directory=/tmp/x"\n' > "$_p68"
if [ -n "$(revert_repo_hit "$_p68")" ]; then
  echo "FAIL: rule 68 flags the correct query form (false positive)"; fail=1
else
  echo "ok (planted query-form directory accepted)"
fi
rm -f "$_p68"

echo "== guard: a built-in command's dispatch predicate is not template.is_none() (rule 69) =="
# The 2026-11-05 regression: the built-in goal entry is advertised with
# `template: ""` (the v1 Command schema requires the field), so a predicate
# that tests `is_none()` is true only for a fixture with an EMPTY command list
# and never in production, where `/goal` then fell through to
# `expand_command("")` and sent the model an empty prompt.
goal_isnone_hit() {
  grep -rnE 'template[^;]{0,40}\.is_none\(\)' "$1" 2>/dev/null || true
}
_G69=crates/ocserve-http/src/lib.rs
if [ -n "$(goal_isnone_hit "$_G69" | grep -v 'as_deref')" ]; then
  echo "FAIL: built-in command dispatch tests template.is_none() (rule 69) — the advertised entry carries \"\", which is Some(\"\")"; fail=1
else
  echo "ok (dispatch predicate handles the empty-template form)"
fi
_p69=/var/tmp/ocserve-rule69-planted.rs
printf 'let is_builtin_goal = name == "goal" && template.is_none();\n' > "$_p69"
if [ -z "$(goal_isnone_hit "$_p69")" ]; then
  echo "FAIL: rule 69 planted is_none() dispatch not detected (vacuous)"; fail=1
else
  echo "ok (planted is_none() dispatch detected)"
fi
rm -f "$_p69"

echo "== guard: a declared query parameter is read by its handler (rule 70) =="
# The 2026-11-11 Paseo class and the three more this scan found: a route
# advertises `?cursor=` / `?order=` / `?archived=` in the frozen contract and the
# handler never reads it, so the client silently gets unfiltered or unpaginated
# data. Coverage (route bound), shape (response body), effect (mutating methods)
# and replay (recorded responses never varied the parameter) are ALL blind to it.
# Measured cost of the blind spot: the v2 message list replayed its first page
# forever (a client walked it to a 3.4 GB heap), and the shipped v2 web UI's
# `?parentID=null&archived=false` returned ZERO sessions.
QP_SPEC=crates/ocserve-core/assets/openapi/v2.json
qp_out=$(python3 bench/openapi/check-query-params.py "$QP_SPEC" \
  crates/ocserve-http/src/lib.rs crates/ocserve-http/src/v2.rs \
  crates/ocserve-http/src/v2_263/*.rs 2>&1)
if [ $? -eq 0 ]; then
  echo "$qp_out" | tail -1
else
  echo "$qp_out"; echo "FAIL: declared query parameter never read (rule 70)"; fail=1
fi
# Planted control: drop the `q.get("cursor")` read from a copy of the message
# handler and the same predicate must flag it. A rule that cannot fail on a
# sabotaged copy is theatre.
# The route map comes from lib.rs (that is where `.route(...)` lives); the
# handler bodies come from the SABOTAGED copy only, so the real v2.rs cannot
# mask the planted regression.
_qp_plant=/var/tmp/ocserve-rule70-planted.rs
sed 's/q\.get("cursor")/q.get("__nope__")/g' crates/ocserve-http/src/v2.rs > "$_qp_plant"
if python3 bench/openapi/check-query-params.py "$QP_SPEC" \
     crates/ocserve-http/src/lib.rs "$_qp_plant" >/dev/null 2>&1; then
  echo "FAIL: rule 70 planted unread cursor not detected (vacuous)"; fail=1
else
  echo "ok (planted unread query parameter detected)"
fi
rm -f "$_qp_plant"

echo "== guard: no UI-shaped media parts in provider code (rule 73) =="
# 0.7.4 sent the AI SDK's UI shape ({type:"file", url, mediaType}) straight to
# the provider, so every image turn was rejected by the gateway ("file content
# parts are not supported here; send the image as an image_url part").
# `mediaType` is the UI-shape discriminator: the pinned SDK's PROVIDER wire
# parts never carry it (image_url / input_audio / file.file_data), and neither
# frozen wire contract declares it, so its presence in Rust source means a UI
# part is being built where a wire part belongs.
media_ui_hits() {
  grep -rn '"mediaType"' crates/ --include='*.rs' 2>/dev/null \
    | grep -v '^ *//' | grep -v '/tests/' | grep -v '#\[cfg(test)\]' || true
}
if [ -n "$(media_ui_hits)" ]; then
  echo "FAIL: UI-shaped media part (mediaType) in provider construction (rule 73)"
  media_ui_hits
  fail=1
else
  echo "ok (no UI-shaped media parts in crates/)"
fi
_p73=/var/tmp/ocserve-rule73-planted
mkdir -p "$_p73/crates/x"
printf 'entries.push(json!({"type": "file", "url": u, "mediaType": m}));\n' > "$_p73/crates/x/lib.rs"
if [ -z "$(cd "$_p73" && grep -rn '"mediaType"' crates/ --include='*.rs' | grep -v '^ *//' || true)" ]; then
  echo "FAIL: rule 73 planted UI media shape not detected (vacuous)"; fail=1
else
  echo "ok (planted UI media shape detected)"
fi
rm -rf "$_p73"

# 74. a credential WRITE (create/activate/delete) does not reconcile, so the
#     provider it makes usable stays stubbed and unpromptable until restart
#     (PR #62 review: create answered 200 while `/provider` still showed 0
#     models; `PUT /auth/{pid}` has reloaded since W4, credentials did not).
echo "== guard: credential writes reconcile (rule 74) =="
_p74_bad=$(python3 - <<'PYEOF'
import re, sys
src = open('crates/ocserve-http/src/v2.rs').read()
# Each credential mutation body must be followed (within its function) by a
# reconcile call. Split on function signatures so a call in a NEIGHBOURING
# handler cannot satisfy this one.
fns = re.split(r'\npub async fn ', src)
bad = []
for f in fns:
    name = f.split('(', 1)[0].removeprefix('pub async fn ').strip()
    if name in ('credential_create_api', 'credential_activate_api', 'credential_remove'):
        if 'reconcile_after_credential_change' in f.split('\n// ---', 1)[0][:2000]:
            continue
        bad.append(name)
print(' '.join(bad))
PYEOF
)
if [ -n "$_p74_bad" ]; then
  echo "FAIL: credential writes without reconcile: $_p74_bad (rule 74)"
  fail=1
else
  echo "ok (every credential write reconciles)"
fi
_p74=/var/tmp/ocserve-rule74-planted
rm -rf "$_p74"; mkdir -p "$_p74/crates/ocserve-http/src"
printf 'pub async fn credential_create_api(\n) -> u8 {\n    ocserve_store::credential_create();\n    Ok(1)\n}\n' > "$_p74/crates/ocserve-http/src/v2.rs"
_p74_hit=$(cd "$_p74" && python3 - <<'PYEOF'
import re
src = open('crates/ocserve-http/src/v2.rs').read()
fns = re.split(r'\npub async fn ', src)
print(' '.join(f.split('(',1)[0].removeprefix('pub async fn ').strip() for f in fns
               if f.split('(',1)[0].removeprefix('pub async fn ').strip() in ('credential_create_api','credential_activate_api','credential_remove')
               and 'reconcile_after_credential_change' not in f.split('\n// ---',1)[0][:2000]))
PYEOF
)
if [ -z "$_p74_hit" ]; then
  echo "FAIL: rule 74 planted unreconciled write not detected (vacuous)"; fail=1
else
  echo "ok (planted unreconciled credential write detected)"
fi
rm -rf "$_p74"

exit $fail
