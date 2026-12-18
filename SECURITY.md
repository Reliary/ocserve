# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in ocserve, please report it
privately via GitHub's private vulnerability reporting:

**https://github.com/Reliary/ocserve/security/advisories/new**

**Do not open a public GitHub issue.**

We will acknowledge receipt within 48 hours and provide an estimated timeline
for a fix.

## Scope

- The `ocserve` binary (server, CLI, MCP-capable tool host, importer)
- The embedded, version-matched opencode web UI served at `/`
- The plugin sidecar host (`ocserve-plugin`) and MCP client (`ocserve-mcp`)
- The PTY group (`ocserve-pty`)
- Build and release infrastructure

## Out of Scope

- LLM provider API keys (user-managed; ocserve never logs them)
- Third-party dependencies (managed via `cargo-deny` and Dependabot)
- The upstream opencode project itself (see its own policy)

## Threat model / posture

- ocserve reads the user's existing `~/.config/opencode` config, auth, and
  model cache. `PATCH /config` writes the shared opencode config by default;
  `OCSERVE_CONFIG_WRITE=overlay` keeps edits in `~/.config/ocserve/config.json`.
- Default bind is loopback. Exposure to a network is an operator decision
  (e.g. a Tailscale ACL or a socat forwarder); when bound non-loopback the auth
  policy is the frozen upstream contract (`off` by default, password via
  `OCSERVE_SERVER_PASSWORD` when set). **Fail-fast (2026-10-18):** binding a
  non-loopback address with `auth_mode=off` is refused at boot, because the
  credential store echoes provider API keys on GET, so an open network-reachable
  bind would expose them. Use `auth_mode="basic"` (with a mode-600 password file), or keep
  the bind loopback and expose via the tailnet forwarder (the deployed pattern).
- The credential store (`credential` table) holds provider API keys. The DB
  directory is locked to 0700 and the unit sets `UMask=0077`; SQLite's recreated
  WAL/SHM inherit owner-only access. `GET /api/credential` echoes values (upstream
  parity). That is safe only because the server is loopback or auth-gated.
- Access to filesystem routes is contained to the session worktree through the
  handle-verified containment primitive in `ocserve-containment` (`D-FS-CONTAIN`;
  writers create through verified parent directories so a symlink cannot
  redirect a create out of the tree); MCP tool trust is TOFU-pinned with an
  enforce mode.

## Current known divergences

The parity ledger (`PLAN.md §18`, `bench/*/allow.txt`) names every intentional
difference from upstream. One is security-relevant and documented, not hidden:

- `D-PTY-1`: the PTY connect-token accepts a request with no `Origin` header.
  That is safe on a loopback bind and a hazard on a non-loopback bind. The PTY
  output cursor also counts UTF-16 code units rather than bytes.

## Security Practices

- **SAST**: CodeQL runs on every push/PR (`.github/workflows/codeql-analysis.yml`)
- **Dependency scanning**: Dependabot + `cargo-deny` advisories/sources/bans
- **Secret scanning**: gitleaks on every PR diff (`.github/workflows/pr-secret-scan.yml`)
- **Supply chain**: `cargo-audit` + `cargo-deny` in CI and nightly
- **Fuzz**: `cargo-fuzz` targets for the parsers (weekly)
- **Unsafe**: crates deny/forbid `unsafe_code` by default; the documented
  opt-in modules are `ocserve-pty` (PTY/FFI), `ocserve-containment` (macOS and
  Windows handle FFI), `ocserve-http` (`malloc_trim`/`mi_collect`),
  `ocserve-store` (Linux RSS) and `ocserve-tools` (process-group
  kill/poll), each `#[allow(unsafe_code)]` with a safety note at the site
- **Least privilege**: every workflow token is scoped to the minimum

## Branch Protection

`main` is protected: pull requests are the normal path and the four required
status checks are `gates (fmt, clippy, tests, guards, matrix)`,
`differential wire replay`, `platform check (macos-latest)` and
`platform check (windows-latest)`. See `.github/workflows/`.
