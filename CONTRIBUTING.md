# Contributing

## Build

**Build on the build host, never on your laptop.** A local `target/` grows into
hundreds of gigabytes, and on a btrfs `/home` the deleted extents stay pinned by
timeline snapshots, so the space is not reclaimed and the machine eventually
crashes. `scripts/remote-build.sh` rsyncs the tree, runs the command there, and
returns its exit status verbatim:

```bash
scripts/remote-build.sh build --release    # target/release/ocserve on the host
scripts/remote-build.sh test --workspace
scripts/remote-build.sh clippy --workspace --all-targets -- -D warnings
```

Every run prints free space before and after and refuses to start below a floor
(`OCSERVE_BUILD_MIN_FREE_GB`, default 60). Pass `--clean` to delete the remote
`target/` when you are done, and `--prune` to drop incremental artefacts and
stale scratch without a full wipe.

## Test

```bash
scripts/remote-build.sh test --workspace    # unit + integration (offline)
scripts/remote-build.sh clippy --workspace --all-targets -- -D warnings
cargo fmt --check                           # cheap; fine locally
./scripts/check-guards.sh                   # static bug-class rules
./scripts/check-matrix.sh                   # TRACEABILITY requirement rows exist
```

Or all of the static gates at once, on the build host:

```bash
scripts/remote-build.sh gates
```

Differential gates (need the vendored freeze binary; see `bench/pair/`):

```bash
./scripts/replay-check.sh
./scripts/pair-check.sh
./scripts/capdiff-check.sh --selftest --full
```

## PR Workflow

1. Branch from `main`: `feat/<area>-<slug>`, `fix/<issue>-<slug>`,
   `test/<slug>`, `docs/<slug>`.
2. Keep commits small and conventional (`feat:`, `fix:`, `docs:`, `test:`).
   A `crates/**/*.rs` change must stage a `TRACEABILITY.md` row (pre-commit).
3. Run the gates above. All must pass locally before opening the PR.
4. Open a PR against `main`. CI runs the gates you ran plus the offline
   differential wire replay; the freeze-based differentials (`pair`, `pair-v2`,
   `capdiff`) run in the local `scripts/nightly.sh` and stay manual until a
   self-hosted runner exists.

## Release

Releases are tag-triggered; nothing is built by hand.

1. Bump `[workspace.package] version` in `Cargo.toml` (all `workspace.dependencies`
   entries in the same file follow it) and commit as `release: vX.Y.Z`.
2. Push the commit, then tag: `git tag -a vX.Y.Z -m "..." && git push origin vX.Y.Z`.
3. `.github/workflows/release.yml` builds the seven targets (Linux x86_64/aarch64
   glibc + x86_64 musl, macOS x86_64/aarch64, Windows x86_64; Windows aarch64 is
   `continue-on-error`), packages tarballs with `SHA256SUMS`, and attaches them
   to the GitHub Release.
4. Deploy a host with `./scripts/install.sh --release` (fetches and verifies the
   artifact; no Rust toolchain needed).

crates.io publishes from the same `v*` tag (`publish.yml`), in dependency order
with `ocserve` last, and needs the `CARGO_REGISTRY_TOKEN` secret; a
`workflow_dispatch` run defaults to a dry-run rehearsal. `check-crate-payload.py`
(rule 38) fails the build if any crate would exceed the registry's 10 MiB upload
limit, and `check-publish-order.py` (rule 28) derives the order from the
workspace graph. Verify a publish with a clean
`CARGO_HOME=$(mktemp -d) cargo install ocserve@<version>`, then boot it.

## Docs are the spec

The core documents below are normative and disagreements are fixed as doc
commits (precedence: `TESTING.md` → `PLAN.md` → domain spec):

| Doc | Holds |
|---|---|
| `PLAN.md` | scope, milestones, divergence ledger §18, route coverage §17 |
| `STORAGE.md` | pragmas, schema, blob/DB crash protocol |
| `SRE.md` | boot checks, metrics, config knobs, runbook |
| `MEMORY.md` | memory budget and allocation rules |
| `TESTING.md` | test levels, anti-theater rules, bug-class table |
| `SNAPSHOT.md` | file snapshots, revert/unrevert/session-diff, `/vcs/apply` |
| `TRACEABILITY.md` | requirement → test → status matrix |

## Code style

- Edition 2024; formatting pinned by `rustfmt.toml` (`cargo fmt --check`).
- No `unwrap`/`expect`/`panic` in server paths (`ocserve-*` runtime crates).
- No `unbounded_channel` in runtime code; every channel/cache/pool is bounded
  by construction.
- No new `unsafe`: crates deny/forbid `unsafe_code` by default. The documented
  opt-ins are `ocserve-pty`, `ocserve-containment`, `ocserve-http`
  (`malloc_trim`/`mi_collect`), `ocserve-store` (Linux RSS) and `ocserve-tools`
  (process-group kill/poll); each site carries `#[allow(unsafe_code)]` and a
  safety note.
- Storage goes through the shared `open()` routine; pragmas never inlined.
- No personal names or absolute home paths anywhere (use `~`/`$HOME`); the
  pre-commit hook enforces this.

## Recognition

Contributions are credited in four places, all of them permanent:

- **The commit.** A change sent as a patch or a PR keeps its author, and joint
  work carries a `Co-authored-by:` trailer. Do not rename someone else's
  commits when rebasing or squashing.
- **`CONTRIBUTORS.md`.** One row per person, with the specific thing they did.
  Add yourself in the same PR that earns the row; a maintainer will add it for
  you if you would rather not.
- **The changelog.** A user-visible fix or feature credits the reporter or
  author by handle in `CHANGELOG.md`, so the release notes carry it too.
- **The release notes.** A release whose content includes outside work names
  the handles in the release body.

What earns a row: a merged change, a report that led to a fix, a reproduction
that made a bug actionable, or a harness that catches a class of bug. A report
that is closed as already-fixed still earns the row when the diagnosis was
real.

Handles only, never an email address or a legal name. This repository's
pre-commit hook rejects absolute home paths and personal names for the same
reason: documents are published, and the people in them did not ask to be
enumerated.

## Anti-theater

A bug fix lands with a test that fails without the fix (a negative control),
and a guard that would have caught the class. See `TESTING.md §1`. A test that
passes with its guard removed is theatre and will be rejected.
