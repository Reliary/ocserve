//! ocserve-plugin: opencode plugin compatibility via a Node sidecar (M4b).
//!
//! Gate rationale (PLAN §10, evidence not assumption): the frozen plugins
//! import `bun:sqlite`, `child_process`, `node:fs/crypto/url` and TTY UI
//! modules (import audit of the actual artifacts). A quickjs embed would need
//! a dozen shims with a *synchronous* SQLite bridge — rejected as high-risk;
//! one Node sidecar (v25 present, `node:sqlite` built in) is the low-
//! maintenance host. Isolation: sidecar crash/restart cannot take down the
//! server; protocol = NDJSON on stdio; plugin chatter is forced to stderr by
//! the host so framing cannot corrupt.
#![cfg_attr(not(test), forbid(unsafe_code))]

pub mod normalize;
pub use normalize::{Outcome as NormalizeOutcome, normalize_or_raw_sync};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;

/// Host files (written next to the data dir once; content-addressed by embed).
pub const HOST_FILES: &[(&str, &str)] = &[
    ("host.mjs", include_str!("host/host.mjs")),
    ("native-assets.mjs", include_str!("host/native-assets.mjs")),
    ("v2.mjs", include_str!("host/v2.mjs")),
    (
        "bun-sqlite-loader.mjs",
        include_str!("host/bun-sqlite-loader.mjs"),
    ),
    (
        "shim-bun-sqlite.mjs",
        include_str!("host/shim-bun-sqlite.mjs"),
    ),
    (
        "shim-bun-sqlite.cjs",
        include_str!("host/shim-bun-sqlite.cjs"),
    ),
];

/// Per-RPC timeout (hooks are local JS; anything longer is a runaway plugin).
pub const RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Write host files into `dir` (idempotent overwrite — embed is authoritative).
pub fn materialize_host(dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("create host dir {}", dir.display()))?;
    for (name, body) in HOST_FILES {
        let path = dir.join(name);
        std::fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(dir.join("host.mjs"))
}

/// Resolve a plugin spec to an entry file (loader.ts semantics, npm-install
/// stage assumed already done by opencode's cache — we re-use it read-only):
/// - `file://` URL (what upstream configs and launchers inject) → path
/// - absolute/relative path → direct entry (a directory resolves through its
///   package.json or conventional `index`/`server` files, v2 config semantics)
/// - npm spec (`name`, `@scope/name`, `name@version`) →
///   `~/.cache/opencode/packages/{spec}[@latest]/node_modules/{pkg}/…` entry
///   via package.json exports["."] | main | module
pub fn resolve_entry(spec: &str, home: &Path) -> Result<PathBuf> {
    if let Some(p) = file_url_path(spec) {
        return entry_from_path(&p);
    }
    // Upstream config paths are allowed to start with `~/`; a literal tilde
    // otherwise falls through to the npm cache and reports "not found".
    if let Some(rest) = spec.strip_prefix("~/") {
        return entry_from_path(&home.join(rest));
    }
    if is_path_spec(spec) {
        return entry_from_path(Path::new(spec));
    }
    let cache = home.join(".cache/opencode/packages");
    let pkg_name = strip_version(spec);
    let candidates = [
        cache.join(format!("{spec}@latest")),
        cache.join(spec),
        cache.join(format!("{pkg_name}@latest")),
    ];
    for dir in &candidates {
        if !dir.exists() {
            continue;
        }
        // wrapper package.json → node_modules/<pkg>/package.json
        let direct = dir.join("package.json");
        if let Some(entry) = entry_from_package(&direct, dir, &pkg_name) {
            return Ok(entry);
        }
        let nested = dir
            .join("node_modules")
            .join(&pkg_name)
            .join("package.json");
        if let Some(entry) = entry_from_package(&nested, nested.parent().unwrap_or(dir), &pkg_name)
        {
            return Ok(entry);
        }
    }
    anyhow::bail!("plugin target not found in opencode cache: {spec}")
}

/// Upstream `isPathPluginSpec`: `file://`, dot-relative, absolute, or a
/// Windows drive path (`C:\…` / `C:/…`).
fn is_path_spec(spec: &str) -> bool {
    let b = spec.as_bytes();
    let drive = b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/');
    spec.starts_with('/')
        || spec.starts_with("./")
        || spec.starts_with("../")
        || Path::new(spec).is_absolute()
        || drive
}

/// Resolve a concrete path: a file IS the entry; a directory resolves to its
/// package entry (v2 `plugins` entries point at package directories).
fn entry_from_path(p: &Path) -> Result<PathBuf> {
    // Absolutize before the containment check: a relative base containing
    // `..` otherwise makes `entry_from_package`'s normalized entry look like
    // an escape (`../pkg` + `dist/x.js` → `pkg/dist/x.js`).
    let abs;
    let p = if p.is_absolute() {
        p
    } else {
        match std::env::current_dir() {
            Ok(cwd) => {
                abs = cwd.join(p);
                &abs
            }
            Err(_) => p,
        }
    };
    if p.is_file() {
        return Ok(p.to_path_buf());
    }
    if p.is_dir() {
        return dir_entry(p)
            .ok_or_else(|| anyhow!("plugin directory has no entrypoint: {}", p.display()));
    }
    anyhow::bail!("plugin file not found: {}", p.display())
}

/// Entry file of a plugin DIRECTORY. Upstream `resolvePathPluginTarget`
/// (`plugin/shared.ts`): package.json first (`exports["./server"]`, then
/// `main`/`module`), else `index.{ts,tsx,js,mjs,cjs}`.
fn dir_entry(dir: &Path) -> Option<PathBuf> {
    if let Some(entry) = entry_from_package(&dir.join("package.json"), dir, "") {
        return Some(entry);
    }
    for name in [
        "index.ts",
        "index.tsx",
        "index.js",
        "index.mjs",
        "index.cjs",
    ] {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// `file://` URL → local path (Paseo and other launchers configure plugins as
/// `pathToFileURL(...)`). Percent-decoding is required: a temp path with a
/// space is otherwise "not found". Returns None for non-file specs; a
/// non-localhost authority is not supported (there is no local path).
fn file_url_path(spec: &str) -> Option<PathBuf> {
    let rest = spec.strip_prefix("file://")?;
    // `file:///tmp/x` (empty authority) or `file://localhost/tmp/x`.
    let rest = match rest.strip_prefix("localhost") {
        Some(r) if r.starts_with('/') => r,
        _ => rest,
    };
    if !rest.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(rest);
    if decoded.is_empty() {
        return None;
    }
    #[cfg(windows)]
    let decoded = decoded.trim_start_matches('/').to_string();
    Some(PathBuf::from(decoded))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push(hi * 16 + lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Auto-discovered plugin targets under `<config_dir>/{plugin,plugins}`.
///
/// Upstream v2 `PluginSourceDirectory.discover`: a FILE ending `.ts`/`.js`, or
/// ANY directory (a package with its own entrypoint). Sorted, deduped and
/// CAPPED — a hostile/huge config dir must not make every `/api/plugin` poll
/// pay an unbounded scan (AGENTS §2.3). `.mjs` files are deliberately not
/// discovered (upstream does not); an explicitly configured spec may still
/// name one.
pub fn discover_plugin_specs(config_dir: &Path) -> Vec<String> {
    const MAX_DISCOVERED: usize = 64;
    let mut out = Vec::new();
    for sub in ["plugin", "plugins"] {
        let dir = config_dir.join(sub);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if out.len() >= MAX_DISCOVERED {
                break;
            }
            let path = entry.path();
            // `metadata` follows symlinks: a linked plugin file/dir loads like
            // the target, matching upstream's isFile/isDir checks.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let is_source = meta.is_file()
                && matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("ts") | Some("js")
                );
            if (is_source || meta.is_dir())
                && let Some(s) = path.to_str()
            {
                out.push(s.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out.truncate(MAX_DISCOVERED);
    out
}

fn strip_version(spec: &str) -> String {
    // "@scope/name@latest" → "@scope/name"; "name@1.2.3" → "name"
    let bytes = spec.as_bytes();
    // find the LAST '@' that is NOT at index 0 (scope marker)
    let mut cut = None;
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'@' && i > 0 {
            cut = Some(i);
        }
    }
    match cut {
        Some(i) => spec[..i].to_string(),
        None => spec.to_string(),
    }
}

fn entry_from_package(pkg_json: &Path, base: &Path, _pkg_name: &str) -> Option<PathBuf> {
    let text = std::fs::read_to_string(pkg_json).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let mut rel: Option<&str> = None;
    if let Some(exp) = v.get("exports") {
        // `exports["."]` is the npm entry; v2 plugin packages name their
        // server part `exports["./server"]` (upstream `resolvePathPluginTarget`
        // tries that first for a directory target).
        for key in [".", "./server"] {
            let Some(dot) = exp.get(key) else { continue };
            rel = match dot {
                Value::String(s) => Some(s.as_str()),
                Value::Object(_) => dot
                    .get("import")
                    .and_then(|x| x.as_str())
                    .or_else(|| dot.get("default").and_then(|x| x.as_str())),
                _ => None,
            };
            if rel.is_some() {
                break;
            }
        }
    }
    rel = rel.or_else(|| v.get("main").and_then(|x| x.as_str()));
    rel = rel.or_else(|| v.get("module").and_then(|x| x.as_str()));
    let rel = rel?;
    let entry = base.join(rel);
    // G6: the package's own `exports`/`main`/`module` may point outside the
    // package (e.g. `../../other`). Lexically normalize and require the entry
    // to stay inside `base`; a plugin entry is loaded only from its package.
    let lex = lexically_normalize(&entry);
    if !lex.starts_with(base)
        && !std::fs::canonicalize(base)
            .ok()
            .is_some_and(|cb| lex.starts_with(&cb))
    {
        tracing::warn!("plugin entry {rel} escapes its package dir — refused");
        return None;
    }
    lex.exists().then_some(lex)
}

fn lexically_normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

struct Pending {
    tx: oneshot::Sender<Result<Value, String>>,
}

/// Removes its id from `pending` on every exit path, including a cancelled
/// future. Without this, abort/delete cancel the awaiting task, the entry
/// leaks, and `in_flight()` never returns 0 — the L1 recycle gate wedges.
struct PendingGuard {
    pending: Arc<parking_lot::Mutex<HashMap<i64, Pending>>>,
    id: i64,
}

impl PendingGuard {
    fn new(pending: Arc<parking_lot::Mutex<HashMap<i64, Pending>>>, id: i64) -> Self {
        Self { pending, id }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending.lock().remove(&self.id);
    }
}

/// Everything a request needs, shareable WITHOUT the owning `Sidecar` lock.
///
/// Why this exists (2026-10-22): `hook_mutate` held `Arc<Mutex<Sidecar>>` for
/// the whole hook await, so two sessions' hooks fully serialized — the
/// reference interleaves them at `await` points. Writes are serialized by the
/// stdin mutex and responses correlate by id, so nothing needs exclusive
/// access to the process while a hook runs.
///
/// Liveness (2026-10-23 review): a handle is tied to ONE child generation.
/// The reader marks `alive=false` when it stops, and `poisoned=true` when the
/// protocol is no longer trustworthy; both make requests fail fast, and the
/// owner's `ensure_alive` replaces the generation. A stale handle can never
/// deliver a response to the wrong waiter.
pub struct Inner {
    stdin: tokio::sync::Mutex<ChildStdin>,
    /// SHARED with the reader task (it resolves responses by id).
    pending: Arc<parking_lot::Mutex<HashMap<i64, Pending>>>,
    next_id: std::sync::atomic::AtomicI64,
    /// load results (spec → {hooks,…}) for introspection AND round-trip skips.
    statuses: parking_lot::Mutex<HashMap<String, Value>>,
    /// reader still running; false = requests must not be attempted.
    alive: Arc<std::sync::atomic::AtomicBool>,
    /// the child must be replaced before the next request (framing lost).
    poisoned: Arc<std::sync::atomic::AtomicBool>,
    /// last successfully fetched plugin-tool list. A busy host must not make
    /// plugin tools vanish from the provider schema for a round (M6).
    last_tools: parking_lot::Mutex<Option<Vec<Value>>>,
}

/// Cheap clone handle: hook dispatch drops the owner lock and awaits this.
#[derive(Clone)]
pub struct Handle(Arc<Inner>);

impl Handle {
    /// Is this generation still able to answer? Used by callers to decide
    /// between a fast failure and a recovery attempt.
    pub fn is_alive(&self) -> bool {
        self.0.alive.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Does any loaded plugin register `hook`? Lets the hot path skip the
    /// sidecar round-trip entirely when nobody listens (most installs).
    pub fn registers(&self, hook: &str) -> bool {
        self.0.statuses.lock().values().any(|v| {
            v.get("hooks")
                .and_then(|h| h.as_array())
                .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(hook)))
        })
    }

    /// Any v1 or v2 plugin loaded successfully. The tool fetch is gated on
    /// this (not on a specific hook/tool count) because v2 tools can be added
    /// after load.
    pub fn any_loaded(&self) -> bool {
        self.0
            .statuses
            .lock()
            .values()
            .any(|v| v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false))
    }

    /// Did any loaded plugin contribute tools outside the v1 `tool` hook
    /// (v2 `tool.transform`)? Observability only; a v2 plugin may add more
    /// tools later, so this must not gate `tools()`.
    pub fn has_tools(&self) -> bool {
        self.0.statuses.lock().values().any(|v| {
            v.get("has_tools")
                .and_then(|b| b.as_bool())
                .unwrap_or(false)
        })
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_with_timeout(method, params, Some(RPC_TIMEOUT))
            .await
    }

    pub async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Option<std::time::Duration>,
    ) -> Result<Value> {
        if !self.is_alive() {
            anyhow::bail!("plugin host is down ({method}); a respawn is required");
        }
        let id = self
            .0
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.0.pending.lock().insert(id, Pending { tx });
        let _guard = PendingGuard::new(Arc::clone(&self.0.pending), id);
        let msg = json!({"id": id, "method": method, "params": params});
        let mut line = msg.to_string();
        line.push('\n');
        // The BUDGET COVERS THE WRITE (review C2). Previously only the response
        // wait was timed, so a host that stopped draining blocked every caller
        // on the stdin mutex with no timer. A timeout now also poisons the
        // generation: a partially written frame makes the protocol untrustworthy.
        let exchange = async {
            {
                let mut stdin = self.0.stdin.lock().await;
                stdin.write_all(line.as_bytes()).await?;
                stdin.flush().await?;
            }
            match rx.await {
                Ok(res) => res.map_err(|e| anyhow!("plugin host {method}: {e}")),
                Err(_) => Err(anyhow!("plugin host dropped response for {method}")),
            }
        };
        match timeout {
            None => exchange
                .await
                .map_err(|e| e.context("plugin host stdin write")),
            Some(d) => match tokio::time::timeout(d, exchange).await {
                Ok(res) => res,
                Err(_) => {
                    self.0
                        .poisoned
                        .store(true, std::sync::atomic::Ordering::Release);
                    self.0
                        .alive
                        .store(false, std::sync::atomic::Ordering::Release);
                    ocserve_metrics::labeled_counter(
                        "ocserve_plugin_hook_timeout_total",
                        &format!("hook=\"{method}\""),
                        1,
                    );
                    Err(anyhow!(
                        "plugin host {method} timed out after {}ms (runaway hook?)",
                        d.as_millis()
                    ))
                }
            },
        }
    }
}

impl Handle {
    pub async fn trigger_bounded(
        &self,
        name: &str,
        input: Value,
        mut output: Value,
        budget: Option<std::time::Duration>,
    ) -> Result<Value> {
        let res = self
            .request_with_timeout(
                "trigger",
                json!({"name": name, "input": input, "output": output}),
                budget,
            )
            .await?;
        if res.is_object() {
            output = res;
        }
        Ok(output)
    }

    pub async fn trigger_v2_bounded(
        &self,
        domain: &str,
        name: &str,
        input: Value,
        budget: Option<std::time::Duration>,
    ) -> Result<Value> {
        self.request_with_timeout(
            "trigger_v2",
            json!({"domain": domain, "name": name, "input": input}),
            budget,
        )
        .await
    }

    pub async fn emit_event_bounded(
        &self,
        event: Value,
        budget: Option<std::time::Duration>,
    ) -> Result<Value> {
        self.request_with_timeout("event", json!({"event": event}), budget)
            .await
    }
}

/// Per-hook budget. Upstream has NO hook timeout (`Effect.promise(...)` awaits
/// forever); any bound is our safety divergence, recorded as D-HOOK-TIMEOUT.
/// Defaults come from measured maxima on a real install (27 prompts):
/// `v2.session.context` 15.3 s, `tool.execute.after` 30.0 s,
/// `system.transform` 5.4 s. `OCSERVE_HOOK_TIMEOUT_MS=0` restores parity
/// (unbounded) for an operator who needs it.
pub fn hook_budget(hook: &str) -> Option<std::time::Duration> {
    match std::env::var("OCSERVE_HOOK_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(0) => None,
        Some(ms) => Some(std::time::Duration::from_millis(ms)),
        None => Some(std::time::Duration::from_secs(
            if hook.contains("tool.execute") {
                180
            } else if hook.contains("transform")
                || hook.contains("context")
                // `experimental.session.compacting` does NOT contain
                // "compaction" (review M1: a substring miss gave it 30 s).
                || hook.contains("compact")
            {
                60
            } else {
                30
            },
        )),
    }
}

impl Handle {
    /// v2 RPC dispatch (see `Sidecar::rpc_call`, which delegates here).
    pub async fn rpc_call(&self, rpc_id: &str, method: &str, input: Value) -> Result<Value> {
        self.request(
            "rpc_call",
            json!({"rpcID": rpc_id, "method": method, "input": input}),
        )
        .await
    }

    /// v2 plugin inventory (real — id/dialect per loaded v2 plugin + the
    /// registered RPC ids). Powers `/api/plugin` without fabricating a list.
    pub async fn v2_inventory(&self) -> Result<Value> {
        self.request("v2_inventory", json!({})).await
    }

    /// Pulled v2 command/skill transform (see `Sidecar::transform_commands`).
    pub async fn transform_commands(
        &self,
        commands: Vec<Value>,
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        let r = self
            .request("v2_transform_commands", json!({ "commands": commands }))
            .await?;
        let out = r["commands"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let failures = r["failures"].as_array().cloned().unwrap_or_default();
        Ok((out, failures))
    }
}

impl Handle {
    /// Plugin-declared tools (v1 `hooks.tool`), with JSON Schema generated in
    /// the plugin's own runtime. Empty when no plugin registers one, so the
    /// provider `tools` array is byte-identical for everyone else.
    ///
    /// A failed fetch returns the LAST KNOWN list rather than an empty one
    /// (review M6): dropping tools mid-session made a later call to one fall
    /// through to "unknown tool", a worse failure than a stale schema.
    pub async fn tools(&self) -> Result<Vec<Value>> {
        // Any loaded plugin may advertise tools — v1 via the `tool` hook, v2
        // via `tool.transform`, which a launcher can call LATER (Paseo installs
        // its `paseo_*` tools on `rpc.bind`, after load). A load-time tool
        // count would therefore short-circuit exactly the tools that matter.
        // The RPC only happens when a plugin host exists at all (most installs
        // have none; `tools()` then returns before this).
        if !self.any_loaded() {
            return Ok(Vec::new());
        }
        match self.request("tools", json!({})).await {
            Ok(res) => {
                let list = res.as_array().cloned().unwrap_or_default();
                *self.0.last_tools.lock() = Some(list.clone());
                Ok(list)
            }
            Err(e) => {
                if let Some(cached) = self.0.last_tools.lock().clone() {
                    tracing::warn!("plugin tools: {e:#} — serving the last known list");
                    return Ok(cached);
                }
                Err(e)
            }
        }
    }

    /// Execute one plugin tool. `ctx` carries {sessionID, messageID, agent,
    /// directory}. The permission gate ran already for the call as a whole.
    pub async fn execute_tool(&self, name: &str, input: Value, ctx: Value) -> Result<Value> {
        self.request_with_timeout(
            "tool_execute",
            json!({"name": name, "input": input, "ctx": ctx}),
            Some(std::time::Duration::from_secs(300)),
        )
        .await
    }
}

/// Sidecar owner: one Node process, NDJSON request/response, reader task.
pub struct Sidecar {
    inner: Arc<Inner>,
    child: Child,
    /// server/directory context for loads (kept for future reloads)
    server: (String, String),
    /// spawn identity for respawn-after-death
    args: SpawnArgs,
    /// successful loads (spec, entry, input, options) — replayed on respawn
    /// (entries stored RAW; load_raw re-normalizes on replay — D1-PLAN).
    /// `options` is the v1 `[spec, options]` tuple's second element (Null when
    /// the plain-string form was used) — passed to the server factory.
    loads: Vec<(String, PathBuf, Value, Value)>,
    /// normalization output root (`data/normalized`); None = skip (tests,
    /// any sidecar without it — existing behavior untouched, D1-PLAN)
    normalize_root: Option<PathBuf>,
    /// spawn time for the L1 recycle min-uptime guard (SRE §5) — fresh on
    /// every (re)spawn, so a recycled sidecar can't be recycled again until
    /// the guard window passes.
    started_at: std::time::Instant,
    /// L1 recycle marker: set when WE killed the child on purpose; the next
    /// ensure_alive must log that as INFO (planned), not ERROR (crash) —
    /// an intentional action must never read as a failure in the logs.
    recycled: bool,
}

/// Plugin-host runtime: Bun preferred (upstream runs plugins under Bun; real
/// `bun:sqlite`, TS plugins load, lower RSS floor), Node fallback.
/// `OCSERVE_PLUGIN_RUNTIME=node|bun` forces one (lab A/B control).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginRuntime {
    Bun,
    Node,
}

impl PluginRuntime {
    pub fn program(self) -> &'static str {
        match self {
            PluginRuntime::Bun => "bun",
            PluginRuntime::Node => "node",
        }
    }
}

/// Resolve an executable on PATH plus `~/.bun/bin` (the common user-local
/// bun install location — systemd units do not see shell PATH extras).
pub(crate) fn which(prog: &str) -> Option<PathBuf> {
    // Windows resolves executables by suffix; `Path::join("bun")` never finds
    // `bun.exe` (PLATFORM.md §1.2). The suffix lives in one place — ocserve-core
    // — so the plugin host, the MCP client and the tools cannot drift.
    let name = ocserve_store::platform::exe(prog);
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join(&name);
            if ocserve_store::platform::is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    for key in ["OCSERVE_HOME", "HOME", "USERPROFILE"] {
        let Some(home) = std::env::var_os(key).filter(|v| !v.is_empty()) else {
            continue;
        };
        let cand = Path::new(&home).join(".bun/bin").join(&name);
        if ocserve_store::platform::is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

pub fn plugin_runtime() -> PluginRuntime {
    match std::env::var("OCSERVE_PLUGIN_RUNTIME").as_deref() {
        Ok("node") => return PluginRuntime::Node,
        Ok("bun") => return PluginRuntime::Bun,
        _ => {}
    }
    if which("bun").is_some() {
        PluginRuntime::Bun
    } else {
        PluginRuntime::Node
    }
}

/// Resolve the runtime to an ABSOLUTE program, or fail with a named error.
///
/// A bare name is never acceptable: `cgroup::contained` hands the program to a
/// child `sh -c … exec "$@"`, which repeats the PATH lookup in the CHILD's
/// environment. `ocserve doctor --plugins` from a plain shell has no nvm bin
/// on PATH, so the old bare-name fallback produced
/// `sh: 1: exec: node: not found` / exit 127 and a respawn loop (ideapad5,
/// 2026-12-10). Failing here gives the operator an actionable error at the
/// spawn site instead of a cryptic shell failure in a child (K-PLUGIN-RUNTIME-
/// RESOLVE, D-PLUGIN-RUNTIME-NOT-FOUND).
pub(crate) fn runtime_program(runtime: PluginRuntime) -> Result<String> {
    which(runtime.program())
        .map(|p| p.to_string_lossy().into_owned())
        .ok_or_else(|| {
            anyhow!(
                "D-PLUGIN-RUNTIME-NOT-FOUND: cannot resolve plugin runtime '{}' on PATH or ~/.bun/bin; install the runtime or set OCSERVE_PLUGIN_RUNTIME to an installed one",
                runtime.program()
            )
        })
}

#[derive(Clone)]
struct SpawnArgs {
    host_path: PathBuf,
    server_url: String,
    directory: String,
}

impl Sidecar {
    pub async fn spawn(host_path: &Path, server_url: &str, directory: &str) -> Result<Self> {
        // A3 (OOM-resilience): same wrapper as ocserve-mcp — the plugin host
        // dies first on memcg pressure (ensure_alive respawns it) instead
        // of the main service.
        let runtime = crate::plugin_runtime();
        // Absolute or a NAMED error — never a bare name (see runtime_program).
        let program = crate::runtime_program(runtime)?;
        // Containment (SRE §5.2): the child moves itself into kids/plugin and
        // raises its oom_score_adj before exec, so a memcg kill takes the
        // sidecar (ensure_alive respawns it) instead of the server.
        let shape = ocserve_store::cgroup::contained(&program, "plugin");
        // ONE bounded argv (max 8 slots) is both spawned and logged: raising
        // RUST_LOG=ocserve_plugin=debug now shows the exact argv the child
        // shell receives — the diagnostic the ideapad5 report asked for.
        let mut argv: Vec<std::ffi::OsString> = Vec::with_capacity(8);
        argv.push(shape.program.clone().into());
        argv.extend(shape.prefix.iter().map(|s| s.clone().into()));
        match runtime {
            // Bun (upstream's own plugin runtime): real bun:sqlite + TS
            // plugins load; `--smol` trades GC frequency for a lower RSS
            // floor. No V8 --max-old-space knobs exist here.
            PluginRuntime::Bun => {
                argv.push("--smol".into());
            }
            // Node (fallback when bun is absent): V8 heap cap (env-tunable).
            // Default raised64→128 after the LIVE battery (2026-10-03): with
            // the real plugin set the sidecar OOM-killed at64 (observed boot
            // death → hooks broken-piped until restart). Measured
            // 64/128/192/256: RSS flat ~145-148MB either way (native
            // dominates; heap cap only binds when heap actually grows).
            PluginRuntime::Node => {
                argv.push(
                    format!(
                        "--max-old-space-size={}",
                        std::env::var("OCSERVE_PLUGIN_HEAP_MB")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(128)
                    )
                    .into(),
                );
                argv.push("--max-semi-space-size=2".into());
            }
        }
        argv.push(host_path.as_os_str().to_os_string());
        tracing::debug!(
            "plugin host spawn: runtime={} program={program} argv={argv:?}",
            runtime.program()
        );
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        // `ctx.app.version` must match the running server, not a literal in the
        // shim (it said 0.3.1 through 0.6.x). Env keeps the host script
        // version-agnostic.
        cmd.env("OCSERVE_VERSION", env!("CARGO_PKG_VERSION"));
        match &shape.cgroup {
            Some(p) => {
                cmd.env(ocserve_store::cgroup::ENV, p);
            }
            None => {
                cmd.env_remove(ocserve_store::cgroup::ENV);
            }
        }
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn {} plugin host", runtime.program()))?;
        let stdin = child.stdin.take().context("host stdin")?;
        let stdout = child.stdout.take().context("host stdout")?;
        let pending = Arc::new(parking_lot::Mutex::new(HashMap::<i64, Pending>::new()));
        let pending_task = Arc::clone(&pending);
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let alive_task = Arc::clone(&alive);
        let poisoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let poisoned_task = Arc::clone(&poisoned);
        tokio::spawn(async move {
            // Bounded line reads: a plugin that prints a giant line (no newline)
            // would otherwise grow `line` unbounded (host.mjs stdout is reserved
            // for RPC, but a runaway plugin can still emit garbage). Cap at the
            // RPC line budget; a longer line is discarded.
            const MAX_HOST_LINE: usize = 8 * 1024 * 1024;
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                use tokio::io::AsyncBufReadExt as _;
                let n = {
                    let mut limited =
                        tokio::io::AsyncReadExt::take(&mut reader, MAX_HOST_LINE as u64 + 1);
                    limited.read_line(&mut line).await
                };
                match n {
                    Ok(0) | Err(_) => break,
                    // oversized: the rest of the line is unreadable framing —
                    // stop; in-flight RPCs fail on timeout (never hang the pump).
                    Ok(_) if line.len() > MAX_HOST_LINE => {
                        // Framing is lost. Mark the generation dead AND poisoned
                        // so the owner replaces the child instead of leaving a
                        // live-but-deaf host that times out every request
                        // (review C1/M-6).
                        tracing::warn!("plugin host: oversized line — child marked for respawn");
                        poisoned_task.store(true, std::sync::atomic::Ordering::Release);
                        break;
                    }
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(v) => {
                        if let Some(id) = v.get("id").and_then(|i| i.as_i64()) {
                            let result = match v.get("error") {
                                Some(e) if !e.is_null() => {
                                    Err(e["message"].as_str().unwrap_or("host error").to_string())
                                }
                                _ => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                            };
                            if let Some(p) = pending_task.lock().remove(&id) {
                                let _ = p.tx.send(result);
                            }
                        } else if v.get("event").and_then(|e| e.as_str()) == Some("plugin_error") {
                            // Per-plugin internal failure (the class that hid a
                            // configured plugin for weeks: the plugin caught its
                            // own TypeError and returned the input unchanged, so
                            // Rust saw Ok). Counted by name so silence is visible.
                            ocserve_metrics::labeled_counter(
                                "ocserve_plugin_internal_error_total",
                                &format!(
                                    "plugin=\"{}\",hook=\"{}\"",
                                    v["plugin"].as_str().unwrap_or("?"),
                                    v["hook"].as_str().unwrap_or("?")
                                ),
                                1,
                            );
                            tracing::warn!(
                                "plugin internal error: {} {}: {}",
                                v["plugin"].as_str().unwrap_or("?"),
                                v["hook"].as_str().unwrap_or("?"),
                                v["error"].as_str().unwrap_or("?")
                            );
                        }
                        // no id → informational; host routes plugin chatter to stderr
                    }
                    Err(_) => {
                        let head: String = trimmed.chars().take(120).collect();
                        tracing::warn!("plugin host: unparsable line: {head}");
                    }
                }
            }
            // host death (or reader death): fail everything in flight (fail
            // fast, AGENTS §2.4) and tell every handle this generation is gone.
            alive_task.store(false, std::sync::atomic::Ordering::Release);
            for (_, p) in pending_task.lock().drain() {
                let _ = p.tx.send(Err("plugin host exited".into()));
            }
            ocserve_metrics::gauge("ocserve_plugin_sidecar_up", 0);
        });
        ocserve_metrics::gauge("ocserve_plugin_sidecar_up", 1);
        Ok(Self {
            inner: Arc::new(Inner {
                stdin: tokio::sync::Mutex::new(stdin),
                pending,
                next_id: std::sync::atomic::AtomicI64::new(1),
                statuses: parking_lot::Mutex::new(HashMap::new()),
                alive,
                poisoned,
                last_tools: parking_lot::Mutex::new(None),
            }),
            child,
            server: (server_url.to_string(), directory.to_string()),
            args: SpawnArgs {
                host_path: host_path.to_path_buf(),
                server_url: server_url.to_string(),
                directory: directory.to_string(),
            },
            loads: Vec::new(),
            normalize_root: None,
            started_at: std::time::Instant::now(),
            recycled: false,
        })
    }

    /// RPCs currently in flight (the L1 recycle idle gate — a hook must
    /// never be interrupted mid-call).
    pub fn in_flight(&self) -> usize {
        self.inner.pending.lock().len()
    }

    /// Seconds since this sidecar instance was spawned (respawns reset it).
    pub fn uptime(&self) -> std::time::Duration {
        self.started_at.elapsed()
    }

    /// L1 graceful recycle (SRE §5): kill the sidecar child while idle.
    /// State is disk-backed (context.db / pins) and `loads` is kept, so the
    /// next `ensure_alive` respawns + replays hooks (warm-hash normalize is
    /// a no-op). SIGKILL is deliberate: the host has no shutdown protocol
    /// and nothing in it needs flushing. Returns false if already dead.
    pub fn recycle_child(&mut self) -> bool {
        if self.child.try_wait().ok().flatten().is_some() {
            return false;
        }
        let _ = self.child.start_kill();
        // Do NOT clear `statuses`: the loads are still known and will be
        // replayed on respawn. Clearing them made `registers()` false, so every
        // hook short-circuited to "no plugin" forever — the 2026-10-23 review
        // found a recycle silently disabled every plugin (the Magic Context
        // class again). The generation flag says "needs respawn"; the hook
        // path now acts on it.
        self.inner
            .alive
            .store(false, std::sync::atomic::Ordering::Release);
        self.recycled = true;
        true
    }

    /// Enable normalization for this sidecar (set once at boot; carried to
    /// respawns by `ensure_alive`). None/never-set = raw loads (today's
    /// behavior — all existing tests stay on this path).
    pub fn set_normalize_root(&mut self, root: PathBuf) {
        self.normalize_root = Some(root);
    }

    /// Respawn after unexpected death (V8 OOM / crash) and replay every
    /// previously loaded plugin. Without this a dead sidecar leaves ALL
    /// hooks broken-piped until service restart (live battery finding
    /// 2026-10-03: boot-time heap OOM, fail-open hid it in the prompt path).
    pub async fn ensure_alive(&mut self) -> Result<()> {
        // The reader can die while the child is alive (oversized line, lost
        // framing). A live-but-deaf host times out every request, so treat
        // poison as death and replace the whole generation.
        if self
            .inner
            .poisoned
            .load(std::sync::atomic::Ordering::Acquire)
        {
            let _ = self.child.start_kill();
            self.inner
                .alive
                .store(false, std::sync::atomic::Ordering::Release);
        } else if self.inner.alive.load(std::sync::atomic::Ordering::Acquire)
            && let Ok(None) = self.child.try_wait()
        {
            return Ok(());
        }
        ocserve_metrics::labeled_counter(
            "ocserve_plugin_sidecar_respawn_total",
            if self.recycled {
                "reason=\"recycle\""
            } else {
                "reason=\"exit\""
            },
            1,
        );
        let status = self.child.try_wait().ok().flatten();
        if std::mem::take(&mut self.recycled) {
            tracing::info!(
                "plugin sidecar recycled (L1, was {status:?}) — respawning + replaying hooks"
            );
        } else if let Some(status) = status {
            tracing::error!("plugin sidecar exited ({status}) — respawning");
        } else {
            tracing::warn!("plugin sidecar unresponsive — replacing the host");
        }
        let args = self.args.clone();
        let loads = std::mem::take(&mut self.loads);
        // Spawn failure must NOT lose `loads`: `self` is only replaced on
        // success, so restore the taken entries and surface the error. Without
        // this the plugin set is silently empty after a failed respawn — hooks
        // never replay and `in_flight()` stays zero (statuses stale).
        let mut fresh =
            match Sidecar::spawn(&args.host_path, &args.server_url, &args.directory).await {
                Ok(f) => f,
                Err(e) => {
                    self.loads = loads;
                    tracing::error!("plugin sidecar respawn failed: {e:#} — plugin set preserved");
                    return Err(e);
                }
            };
        // D1-PLAN: replay must normalize too (warm no-op; rebuilds if outputs
        // were wiped mid-run — A1 stores raw, rebuilds here AND at next boot).
        fresh.normalize_root = self.normalize_root.clone();
        for (spec, entry, input, options) in &loads {
            if let Err(e) = fresh.load_raw(spec, entry, input, options).await {
                tracing::warn!("plugin {spec} reload after respawn failed: {e:#}");
            }
        }
        *self = fresh;
        Ok(())
    }

    /// Child pid (test/diag: force-kill to prove respawn).
    pub fn child_pid(&self) -> u32 {
        self.child.id().unwrap_or(0)
    }

    pub fn handle(&self) -> Handle {
        Handle(Arc::clone(&self.inner))
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.ensure_alive().await?;
        self.handle().request(method, params).await
    }

    /// Request with an explicit budget; `None` keeps the historical RPC bound.
    pub async fn request_bounded(
        &mut self,
        method: &str,
        params: Value,
        timeout: Option<std::time::Duration>,
    ) -> Result<Value> {
        self.ensure_alive().await?;
        self.handle()
            .request_with_timeout(method, params, timeout)
            .await
    }

    /// Load one plugin (v1 server-factory extraction happens host-side).
    /// `options` is the v1 `[spec, options]` tuple's second element (pass
    /// `Value::Null` for the plain-string form) — delivered to the factory.
    pub async fn load(
        &mut self,
        spec: &str,
        entry: &Path,
        input: &Value,
        options: &Value,
    ) -> Result<Vec<String>> {
        self.ensure_alive().await?;
        self.load_raw(spec, entry, input, options).await
    }

    /// Unguarded load (respawn replay only — fresh child is alive).
    async fn load_raw(
        &mut self,
        spec: &str,
        entry: &Path,
        input: &Value,
        options: &Value,
    ) -> Result<Vec<String>> {
        // D1: normalize for the RPC (CPU on spawn_blocking — A2 class); the
        // RAW entry is what gets recorded for respawn replay (A1).
        let root = self.normalize_root.clone();
        let raw = entry.to_path_buf();
        let raw_for_spawn = raw.clone();
        let (load_path, outcome) = tokio::task::spawn_blocking(move || {
            crate::normalize::normalize_or_raw_sync(root.as_deref(), &raw_for_spawn)
        })
        .await
        .map_err(|e| anyhow!("normalize task: {e}"))?;
        ocserve_metrics::labeled_counter(
            "ocserve_plugin_normalize_total",
            &format!("result=\"{}\"", outcome.label()),
            1,
        );
        match &outcome {
            crate::normalize::Outcome::Built {
                path,
                ms,
                beside,
                rss_before_kb,
                rss_after_kb,
            } => tracing::info!(
                "plugin normalize {spec}: built {} ({}) in {ms}ms rss {rss_before_kb}→{rss_after_kb}kB",
                path.display(),
                if *beside { "beside-entry" } else { "data-dir" }
            ),
            crate::normalize::Outcome::Fallback { err, .. } => {
                tracing::warn!("plugin normalize {spec} failed, loading raw entry: {err}")
            }
            _ => {}
        }
        // server/directory context defaults from spawn (input may omit them)
        let mut input = input.clone();
        if input
            .get("serverUrl")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
        {
            input["serverUrl"] = json!(self.server.0);
        }
        if input
            .get("directory")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
        {
            input["directory"] = json!(self.server.1);
        }
        let params = json!({
            "spec": spec,
            "entry": load_path.to_string_lossy(),
            // Where the plugin ACTUALLY lives. Normalized bundles are emitted
            // outside the plugin's tree, so `createRequire(entry)` cannot
            // resolve its `zod` from there — and a tool schema that cannot be
            // converted is an invalid JSON Schema the provider 400s.
            "origin": raw.to_string_lossy(),
            "input": input,
            "options": options,
        });
        let res = self.handle().request("load", params).await?;
        let hooks: Vec<String> = res["hooks"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|h| h.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        self.inner.statuses.lock().insert(
            spec.to_string(),
            json!({
                "ok": true,
                "hooks": hooks,
                "id": res["id"],
                // v2 tools are registered through `tool.transform`, not a hook
                // name; this flag is what lets `tools()` skip the RPC when
                // nobody advertises one (v1 keeps the `tool` hook).
                "has_tools": res["has_tools"].as_bool().unwrap_or(false),
            }),
        );
        self.loads.push((
            spec.to_string(),
            entry.to_path_buf(),
            input,
            options.clone(),
        ));
        Ok(hooks)
    }

    /// Was this spec already attempted (loaded OR failed)? Failures stay
    /// recorded so a launcher polling `/api/plugin` every 50 ms cannot re-run a
    /// crashing plugin thousands of times.
    pub fn attempted(&self, spec: &str) -> bool {
        self.inner.statuses.lock().contains_key(spec)
    }

    /// Load one auto-discovered plugin on demand (hot pickup for a launcher
    /// that provisions `<config_dir>/plugins/…` after the server booted, as
    /// Paseo does). Idempotent; a resolve/load failure is recorded as a failed
    /// status instead of being retried on every poll.
    pub async fn load_discovered(&mut self, spec: &str, home: &Path) -> Result<Vec<String>> {
        if self.attempted(spec) {
            return Ok(Vec::new());
        }
        let entry = match resolve_entry(spec, home) {
            Ok(entry) => entry,
            Err(e) => {
                self.note_failure(spec, &e);
                return Err(e);
            }
        };
        self.ensure_alive().await?;
        let input = json!({
            "directory": self.server.1,
            "projectID": "global",
            "worktree": "/",
            "serverUrl": self.server.0,
        });
        match self.load(spec, &entry, &input, &json!({})).await {
            Ok(hooks) => Ok(hooks),
            Err(e) => {
                self.note_failure(spec, &e);
                Err(e)
            }
        }
    }

    /// Record a failed attempt so `/api/plugin` reports `failed` instead of
    /// pretending the plugin is absent, and the discovery poll does not retry
    /// forever.
    pub fn note_failure(&self, spec: &str, e: &anyhow::Error) {
        self.inner.statuses.lock().insert(
            spec.to_string(),
            json!({"ok": false, "hooks": [], "error": format!("{e:#}")}),
        );
    }

    /// v1 trigger semantics: sequential hooks mutate `output` in place.
    pub async fn trigger(&mut self, name: &str, input: Value, mut output: Value) -> Result<Value> {
        let params = json!({"name": name, "input": input, "output": output});
        let res = self.request("trigger", params).await?;
        if res.is_object() {
            output = res;
        }
        Ok(output)
    }

    /// v1 event delivery (plugin/index.ts:255-259): per-plugin
    /// `hooks["event"]({event})`. Returns host delivery count.
    pub async fn emit_event(&mut self, event: Value) -> Result<Value> {
        self.request("event", json!({"event": event})).await
    }

    /// v2 domain-hook dispatch (Phase 3): v2 hooks mutate the event object in
    /// place (like v1's output), so this returns `{output, matched}`. `matched`
    /// = 0 means no v2 plugin installed this hook (caller skips mutation).
    pub async fn trigger_v2(&mut self, domain: &str, name: &str, input: Value) -> Result<Value> {
        self.request(
            "trigger_v2",
            json!({"domain": domain, "name": name, "input": input}),
        )
        .await
    }

    /// v2 RPC dispatch (Phase 3): `{rpcID, method, input}` →
    /// `{output}` (success) or `{error:{type,message}}` (unavailable /
    /// method_not_found / handler_error).
    pub async fn rpc_call(&mut self, rpc_id: &str, method: &str, input: Value) -> Result<Value> {
        self.ensure_alive().await?;
        self.handle().rpc_call(rpc_id, method, input).await
    }

    /// v2 plugin inventory (real — id/dialect per loaded v2 plugin + the
    /// registered RPC ids). Powers `/api/plugin` without fabricating a list.
    pub async fn v2_inventory(&mut self) -> Result<Value> {
        self.ensure_alive().await?;
        self.handle().v2_inventory().await
    }

    /// Run every registered v2 `command.transform` / `skill.transform` over
    /// `commands` and return the edited list.
    ///
    /// PULLED by the caller on config reload (never pushed by the plugin), so
    /// a payload can only ever serve a list this call actually returned — the
    /// property that kills the push-race where a stale list is served after a
    /// reconcile that never asked. Upstream semantics mirrored from
    /// `State.create` (core/state.ts:172-194): transforms start from the
    /// pristine list each call and a throwing transform is reported, not fatal.
    ///
    /// Returns `(commands, failures)`; a sidecar error propagates so the
    /// caller can fall back to the untransformed list rather than serve an
    /// empty command surface.
    pub async fn transform_commands(
        &mut self,
        commands: Vec<Value>,
    ) -> Result<(Vec<Value>, Vec<Value>)> {
        self.ensure_alive().await?;
        self.handle().transform_commands(commands).await
    }

    pub async fn config(&mut self, cfg: Value) -> Result<Value> {
        self.request("config", json!({"config": cfg})).await
    }

    pub fn statuses(&self) -> Value {
        let mut out = serde_json::Map::new();
        for (spec, v) in self.inner.statuses.lock().iter() {
            out.insert(spec.clone(), v.clone());
        }
        Value::Object(out)
    }

    pub async fn shutdown(&mut self) {
        let _ = self.request("dispose", json!({})).await;
        let _ = self.child.start_kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_version_cases() {
        assert_eq!(strip_version("context-mode"), "context-mode");
        assert_eq!(strip_version("context-mode@latest"), "context-mode");
        assert_eq!(
            strip_version("@cortexkit/opencode-magic-context@latest"),
            "@cortexkit/opencode-magic-context"
        );
        assert_eq!(
            strip_version("@iam-brain/opencode-codex-auth@latest"),
            "@iam-brain/opencode-codex-auth"
        );
    }

    #[test]
    fn entry_from_package_shapes() {
        let dir = tempfile::tempdir().unwrap();
        // exports["."] string
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"exports": {".": "./dist/index.js"}}"#,
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("dist")).unwrap();
        std::fs::write(dir.path().join("dist/index.js"), "//").unwrap();
        let e = entry_from_package(&dir.path().join("package.json"), dir.path(), "x")
            .expect("exports dot");
        assert!(e.ends_with("dist/index.js"));
        // main fallback
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"main": "./lib/main.js"}"#,
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("lib")).unwrap();
        std::fs::write(dir.path().join("lib/main.js"), "//").unwrap();
        let e =
            entry_from_package(&dir.path().join("package.json"), dir.path(), "x").expect("main");
        assert!(e.ends_with("lib/main.js"));
    }

    #[test]
    fn resolve_entry_accepts_file_urls_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        // file:// URL (what launchers inject via OPENCODE_CONFIG_CONTENT)
        let file = dir.path().join("bridge.mjs");
        std::fs::write(&file, "//").unwrap();
        let url = format!("file://{}", file.display());
        assert_eq!(resolve_entry(&url, dir.path()).unwrap(), file);
        // percent-encoded URL (a temp path with a space must still resolve)
        let spaced = dir.path().join("bridge copy.mjs");
        std::fs::write(&spaced, "//").unwrap();
        let encoded = format!("file://{}", spaced.display()).replace(' ', "%20");
        assert_eq!(resolve_entry(&encoded, dir.path()).unwrap(), spaced);
        // directory with a v2-style package manifest: the `./server` export is
        // the entry, even when no conventional index file exists (upstream
        // resolvePathPluginTarget reads exports["./server"], then main).
        let pkg = dir.path().join("managed-bridge");
        std::fs::create_dir_all(pkg.join("dist")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"paseo-managed-bridge","type":"module","exports":{"./server":"./dist/main.mjs"}}"#,
        )
        .unwrap();
        std::fs::write(pkg.join("dist/main.mjs"), "//").unwrap();
        assert_eq!(
            resolve_entry(pkg.to_str().unwrap(), dir.path()).unwrap(),
            pkg.join("dist/main.mjs")
        );
        // no package.json exports → conventional index.ts (upstream order)
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("index.ts"), "//").unwrap();
        assert_eq!(
            resolve_entry(plain.to_str().unwrap(), dir.path()).unwrap(),
            plain.join("index.ts")
        );
        // directory without any entrypoint is a named error, never a dir import
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let err = resolve_entry(empty.to_str().unwrap(), dir.path()).unwrap_err();
        assert!(err.to_string().contains("no entrypoint"), "{err}");
    }

    #[test]
    fn resolve_entry_negative_control_still_rejects_unknown_packages() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve_entry("no-such-plugin-package", dir.path()).unwrap_err();
        assert!(err.to_string().contains("plugin target not found"), "{err}");
    }

    #[test]
    fn discover_plugin_specs_matches_upstream_layout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("plugin")).unwrap();
        std::fs::create_dir_all(dir.path().join("plugins/managed-bridge")).unwrap();
        std::fs::write(dir.path().join("plugin/a.js"), "//").unwrap();
        std::fs::write(dir.path().join("plugin/b.mjs"), "//").unwrap(); // upstream: not discovered
        std::fs::write(dir.path().join("plugins/readme.txt"), "x").unwrap();
        let got = discover_plugin_specs(dir.path());
        assert!(
            got.iter().any(|s| s.ends_with("/plugin/a.js")),
            "a .js source file is discovered: {got:?}"
        );
        assert!(
            got.iter().any(|s| s.ends_with("/plugins/managed-bridge")),
            "a package DIRECTORY is discovered: {got:?}"
        );
        assert!(
            !got.iter().any(|s| s.ends_with("b.mjs")),
            "upstream does not discover .mjs by glob: {got:?}"
        );
        assert!(!got.iter().any(|s| s.ends_with("readme.txt")));
        // Another volume of entries must not panic or duplicate; the cap is
        // enforced by construction (bounded scan).
        assert_eq!(got.len(), 2, "{got:?}");
    }

    /// v2 tools: `ctx.tool.transform(editor => editor.add(...))` must actually
    /// install the tool (Paseo's bridge depends on it), advertise its JSON
    /// Schema, and dispatch `execute(input, {sessionID})`.
    #[tokio::test]
    async fn v2_tool_transform_registers_and_executes() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("tools.mjs"),
            r#"export default {
  id: "toolshop",
  setup: async (ctx) => {
    await ctx.tool.transform((editor) => {
      editor.add({
        name: "echo",
        description: "echo the input",
        input: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
        async execute(input, call) {
          return {
            content: [{ type: "text", text: `hi ${input.text} ${call.sessionID}` }],
            metadata: { tag: "v2" },
          };
        },
      });
    });
  },
};"#,
        )
        .unwrap();
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        sc.load(
            "toolshop",
            &dir.path().join("tools.mjs"),
            &json!({"directory": "/work", "serverUrl": "http://127.0.0.1:9"}),
            &json!({}),
        )
        .await?;
        assert!(sc.handle().has_tools(), "load must report has_tools");
        let tools = sc.handle().tools().await?;
        let tool = tools
            .iter()
            .find(|t| t["name"] == "echo")
            .expect("v2 tool advertised");
        assert_eq!(tool["parameters"]["properties"]["text"]["type"], "string");
        let res = sc
            .handle()
            .execute_tool("echo", json!({"text": "x"}), json!({"sessionID": "s1"}))
            .await?;
        assert_eq!(res["ok"], true, "{res}");
        assert_eq!(res["output"], "hi x s1", "{res}");
        assert_eq!(res["metadata"]["tag"], "v2", "{res}");
        // Negative control: an unregistered name still fails honestly.
        let missing = sc
            .handle()
            .execute_tool("nope", json!({}), json!({}))
            .await?;
        assert_eq!(missing["ok"], false, "{missing}");
        sc.shutdown().await;
        Ok(())
    }

    /// The Paseo sequencing: tools are added AFTER load, from an RPC handler
    /// (`rpc.bind` → `tool.transform`). A load-time tool count must not gate
    /// `tools()` — this test goes red under that gate.
    #[tokio::test]
    async fn v2_tool_added_after_load_is_advertised() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("late.mjs"),
            r#"export default {
  id: "late",
  setup: async (ctx) => {
    await ctx.rpc.register(
      { id: "late.rpc", methods: { add: { input: {}, output: {} } }, events: {} },
      {
        add: async () => {
          await ctx.tool.transform((editor) => {
            editor.add({
              name: "late_tool",
              description: "added by rpc",
              input: { type: "object", properties: {} },
              async execute() { return { content: [{ type: "text", text: "late-ok" }] }; },
            });
          });
          return {};
        },
      },
    );
  },
};"#,
        )
        .unwrap();
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        let hooks = sc
            .load(
                "late",
                &dir.path().join("late.mjs"),
                &json!({"directory": "/work", "serverUrl": "http://127.0.0.1:9"}),
                &json!({}),
            )
            .await?;
        assert!(hooks.is_empty(), "no hooks at load: {hooks:?}");
        assert!(
            sc.handle().tools().await?.is_empty(),
            "no tools before bind"
        );
        let out = sc.rpc_call("late.rpc", "add", json!({})).await?;
        assert!(out.get("output").is_some(), "{out}");
        let tools = sc.handle().tools().await?;
        assert!(
            tools.iter().any(|t| t["name"] == "late_tool"),
            "tool added after load must be advertised: {tools:?}"
        );
        sc.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn sidecar_load_trigger_roundtrip() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests (M4b environment gate)",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        // synthetic v1 plugin: PluginModule.server factory + mutating hook
        std::fs::write(
            dir.path().join("plug.mjs"),
            r#"
export const PluginModule = {
  id: "synthetic",
  server: async () => ({
    "tool.execute.after": async (input, output) => { output.seen = input.tool; },
    "chat.message": async (input, output) => { output.touched = true; },
    "event": async (payload) => {
      if (!payload.event || !payload.event.type) throw new Error("bad event shape");
      if (payload.event.type === "boom.type") throw new Error("event boom");
    },
  }),
};
export default PluginModule.server;
"#,
        )
        .unwrap();
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work")
            .await
            .expect("spawn node");
        let ping = sc.request("ping", json!({})).await.expect("ping");
        assert_eq!(ping, "pong");

        let input =
            json!({"directory": "/work", "projectID": "global", "serverUrl": "http://127.0.0.1:9"});
        let hooks = sc
            .load(
                "synthetic",
                &dir.path().join("plug.mjs"),
                &input,
                &Value::Null,
            )
            .await
            .expect("load");
        assert_eq!(
            hooks,
            vec![
                "tool.execute.after".to_string(),
                "chat.message".to_string(),
                "event".to_string()
            ],
            "hook names registered in declaration order"
        );

        // trigger mutates output in place (v1 semantics)
        let out = sc
            .trigger(
                "tool.execute.after",
                json!({"tool": "write", "args": {"filePath": "/x"}}),
                json!({}),
            )
            .await
            .expect("trigger");
        assert_eq!(
            out["seen"], "write",
            "hook observed input and mutated output"
        );
        // unregistered hook name → output unchanged
        let out2 = sc
            .trigger("permission.ask", json!({}), json!({"keep": 1}))
            .await
            .expect("trigger2");
        assert_eq!(out2["keep"], 1);

        // v1 event delivery (plugin/index.ts:255-259): hooks["event"]
        // receives {event:{id,type,properties}}; shape-asserting fixture
        // only succeeds if the wrapper is exact (delivered counts non-
        // throwing hooks), and a throwing event hook fails open.
        let ev = sc
            .emit_event(json!({"id": "e1", "type": "session.created", "properties": {}}))
            .await
            .expect("emit_event");
        assert_eq!(ev["delivered"], 1, "event hook must receive exact shape");
        let ev2 = sc
            .emit_event(json!({"id": "e2", "type": "boom.type", "properties": {}}))
            .await
            .expect("emit_event fail-open");
        assert_eq!(ev2["delivered"], 0, "throwing event hook must not count");

        let st = sc.statuses();
        assert_eq!(st["synthetic"]["ok"], true);
        assert_eq!(st["synthetic"]["hooks"][0], "tool.execute.after");

        sc.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn sidecar_resolves_bun_pty_library_from_original_package_tree() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests (M4b environment gate)",
                crate::plugin_runtime().program()
            );
        }

        #[cfg(target_os = "macos")]
        let library_name = if cfg!(target_arch = "aarch64") {
            "librust_pty_arm64.dylib"
        } else {
            "librust_pty.dylib"
        };
        #[cfg(target_os = "linux")]
        let library_name = if cfg!(target_arch = "aarch64") {
            "librust_pty_arm64.so"
        } else {
            "librust_pty.so"
        };
        #[cfg(target_os = "windows")]
        let library_name = "rust_pty.dll";
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        let library_name = "librust_pty.so";

        let dir = tempfile::tempdir()?;
        let package = dir.path().join("opencode-pty");
        let entry = package.join("index.mjs");
        let library = package
            .join("node_modules/bun-pty/rust-pty/target/release")
            .join(library_name);
        std::fs::create_dir_all(library.parent().expect("library has parent"))?;
        std::fs::write(&library, b"synthetic native library path fixture")?;
        let expected = serde_json::to_string(&library.to_string_lossy())?;
        std::fs::write(
            &entry,
            format!(
                r#"
const expected = {expected};
if (process.env.BUN_PTY_LIB !== expected) throw new Error("native library path was not resolved from plugin origin");
export const PluginModule = {{
  id: "native-asset-probe",
  server: async () => ({{ "chat.message": async (_input, output) => {{ output.resolved = true; }} }}),
}};
export default PluginModule.server;
"#
            ),
        )?;

        let host = materialize_host(&dir.path().join("host"))?;
        // The sidecar inherits this process's environment; an operator-set
        // BUN_PTY_LIB would (correctly) win and mask the origin lookup.
        assert!(
            std::env::var_os("BUN_PTY_LIB").is_none(),
            "unset BUN_PTY_LIB to run this test"
        );
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        let hooks = sc
            .load("opencode-pty", &entry, &json!({}), &Value::Null)
            .await?;
        assert_eq!(hooks, vec!["chat.message"]);
        let output = sc.trigger("chat.message", json!({}), json!({})).await?;
        assert_eq!(output["resolved"], true);
        sc.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn sidecar_respawns_after_death_and_reloads_plugins() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests (M4b environment gate)",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("plug.mjs"),
            r#"
export const PluginModule = {
  id: "reaper",
  server: async () => ({
    "chat.message": async (_i, output) => { output.alive = true; },
  }),
};
export default PluginModule.server;
"#,
        )
        .unwrap();
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        sc.load(
            "reaper",
            &dir.path().join("plug.mjs"),
            &json!({}),
            &Value::Null,
        )
        .await
        .expect("load");
        let pid = sc.child_pid();
        // force-kill the child (the live OOM class: sidecar dies, hooks
        // silently broken-piped until a respawn guard exists)
        std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status()
            .expect("kill -9");
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // next RPC must respawn + replay loads + deliver the mutation
        let out = sc
            .trigger("chat.message", json!({"sessionID": "s"}), json!({}))
            .await
            .expect("trigger after respawn");
        assert_eq!(out["alive"], true, "hook must fire after respawn");
        assert_ne!(sc.child_pid(), pid, "child process must be replaced");
        let st = sc.statuses();
        assert_eq!(
            st["reaper"]["ok"], true,
            "previously loaded plugins must be reloaded"
        );
        sc.shutdown().await;
        Ok(())
    }

    /// v2 plugin battery (Phase 3): both dialects through the real sidecar.
    /// A promise-flavor plugin registers a session hook + an RPC; an
    /// effect-flavor plugin (with its own `effect` runtime vendored beside it)
    /// registers a tool hook. Asserts detection, dispatch, RPC round-trip, the
    /// real inventory, and that unregistered/missing RPCs keep exact errors.
    #[tokio::test]
    async fn v2_battery_promise_and_effect_dialects() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("p_v2_promise.mjs"),
            r#"export default {
  id: "v2promise",
  setup: async (ctx) => {
    await ctx.session.hook("context", (ev) => { ev.promiseTouched = true; });
    await ctx.tool.hook("execute.after", (ev) => { ev.result = "mutated-by-promise"; });
    await ctx.rpc.register({ id: "sample" }, {
      hello: async (input) => ({ echoed: input, from: "promise" }),
    });
    await ctx.storage.set("k", 41);
    if ((await ctx.storage.get("k")) !== 41) throw new Error("storage broke");
  },
};"#,
        )
        .unwrap();
        let eff = dir
            .path()
            .join("p_v2_effect")
            .join("node_modules")
            .join("effect");
        std::fs::create_dir_all(eff.join("lib")).unwrap();
        std::fs::write(
            eff.join("package.json"),
            r#"{"name":"effect","version":"3.0.0","type":"module","exports":{".":"./lib/index.js"}}"#,
        )
        .unwrap();
        std::fs::write(
            eff.join("lib/index.js"),
            "export const Effect = { scoped: (p) => p, runPromise: async (p) => { await p; } };\nexport const Scope = {};\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("p_v2_effect").join("plug.mjs"),
            r#"export default {
  id: "v2effect",
  effect: (ctx) => (async () => {
    await ctx.tool.hook("execute.before", (ev) => { ev.input.before = "effect"; });
  })(),
};"#,
        )
        .unwrap();

        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        let input = json!({"directory": "/work", "serverUrl": "http://127.0.0.1:9"});

        let h1 = sc
            .load(
                "v2promise",
                &dir.path().join("p_v2_promise.mjs"),
                &input,
                &Value::Null,
            )
            .await?;
        assert!(
            h1.contains(&"session.context".to_string()),
            "promise hooks: {h1:?}"
        );
        assert!(h1.contains(&"tool.execute.after".to_string()));
        let h2 = sc
            .load(
                "v2effect",
                &dir.path().join("p_v2_effect").join("plug.mjs"),
                &input,
                &Value::Null,
            )
            .await?;
        assert!(
            h2.contains(&"tool.execute.before".to_string()),
            "effect hooks: {h2:?}"
        );

        let out = sc.trigger_v2("session", "context", json!({})).await?;
        assert_eq!(out["matched"], 1);
        assert_eq!(out["output"]["promiseTouched"], true);
        let after = sc
            .trigger_v2(
                "tool",
                "execute.after",
                json!({"tool": "read", "result": "orig"}),
            )
            .await?;
        assert_eq!(after["output"]["result"], "mutated-by-promise");
        let before = sc
            .trigger_v2(
                "tool",
                "execute.before",
                json!({"tool": "read", "input": {}}),
            )
            .await?;
        assert_eq!(before["output"]["input"]["before"], "effect");

        let rpc = sc.rpc_call("sample", "hello", json!({"n": 7})).await?;
        assert_eq!(rpc["output"]["echoed"]["n"], 7);
        let miss = sc.rpc_call("sample", "nope", json!({})).await?;
        assert_eq!(miss["error"]["type"], "rpc.method_not_found");
        let unreg = sc.rpc_call("ghost", "hello", json!({})).await?;
        assert_eq!(unreg["error"]["type"], "rpc.unavailable");

        let inv = sc.v2_inventory().await?;
        assert_eq!(inv["plugins"].as_array().unwrap().len(), 2, "{inv}");
        assert!(
            inv["rpcs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == "sample")
        );

        sc.shutdown().await;
        Ok(())
    }

    /// Every hook upstream declares must be REGISTRABLE. Registering
    /// `experimental.ws.handshake` used to throw `unknown session hook`, which
    /// failed the plugin's whole setup and discarded the hooks ocserve does
    /// dispatch (found 2026-10-23 by diffing bench/v2/hooks.json against the
    /// shim table).
    #[tokio::test]
    async fn v2_accepts_every_declared_hook_at_registration() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        // One plugin registers every hook the extracted surface declares.
        let surface: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/v2-hooks.json"))?;
        let mut body =
            String::from("export default {\n  id: \"v2allhooks\",\n  setup: async (ctx) => {\n");
        for (domain, hooks) in surface.as_object().unwrap() {
            for hook in hooks.as_array().unwrap() {
                let hook = hook.as_str().unwrap();
                body.push_str(&format!(
                    "    await ctx.{domain}.hook(\"{hook}\", () => {{}});\n"
                ));
            }
        }
        body.push_str("    await ctx.event.subscribe(() => {});\n  },\n};\n");
        std::fs::write(dir.path().join("all_hooks.mjs"), body).unwrap();
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        let h = sc
            .load(
                "v2allhooks",
                &dir.path().join("all_hooks.mjs"),
                &json!({"directory": "/work", "serverUrl": "http://127.0.0.1:9"}),
                &Value::Null,
            )
            .await
            .expect("every declared hook must register without failing setup");
        for d in ["session", "tool", "permission", "shell"] {
            assert!(
                h.iter().any(|x| x == d || x.starts_with(&format!("{d}."))),
                "no {d} hook registered: {h:?}"
            );
        }
        sc.shutdown().await;
        Ok(())
    }

    /// A v2 plugin that registers a transform on an UNBRIDGED domain must still
    /// load, and the divergence must be reported.
    ///
    /// The corpus run on 2026-10-21 found four real plugins failing to load with
    /// `D-V2-DOMAIN: ctx.<domain>.transform is not bridged`. They were not
    /// broken plugins: they register transforms during `setup`, which is
    /// upstream's only way to contribute to those domains, and our shim threw on
    /// the registration call. That failed the WHOLE plugin, discarding the hooks
    /// we do bridge — `session.context`, `tool.execute.before`, events. A
    /// divergence must degrade one capability, never the plugin.
    ///
    /// The transform is accepted and recorded, never invoked (calling it would
    /// mean applying an edit ocserve cannot apply), and the domain is reported in
    /// the inventory so the operator can see it.
    #[tokio::test]
    async fn v2_unbridged_transform_registers_instead_of_failing_setup() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("p_v2_edit.mjs"),
            r#"export default {
  id: "v2edit",
  setup: async (ctx) => {
    // A transform on a domain ocserve does not bridge (upstream's registration
    // form, so this is what real plugins do).
    await ctx.tool.transform((editor) => { editor.remove("bash"); });
    await ctx.integration.transform(() => {});
    // The common transform -> reload -> list sequence: reload must resolve.
    await ctx.provider.reload();
    // The hooks we DO bridge must survive.
    await ctx.session.hook("context", (ev) => { ev.survived = true; });
  },
};"#,
        )
        .unwrap();

        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        let input = json!({"directory": "/work", "serverUrl": "http://127.0.0.1:9"});

        let hooks = sc
            .load(
                "v2edit",
                &dir.path().join("p_v2_edit.mjs"),
                &input,
                &Value::Null,
            )
            .await
            .expect("a transform on an unbridged domain must not fail setup");

        // The bridged hook registered by the same plugin still works.
        assert!(
            hooks.contains(&"session.context".to_string()),
            "the bridged hook must survive: {hooks:?}"
        );
        let out = sc.trigger_v2("session", "context", json!({})).await?;
        assert_eq!(out["matched"], 1);
        assert_eq!(out["output"]["survived"], true);

        // And the still-unbridged domains are reported, not silently swallowed.
        // `tool` is NOT here any more: its transform runs against a live editor
        // (see v2_tool_transform_registers_and_executes).
        let inv = sc.v2_inventory().await?;
        let unbridged: Vec<String> = inv["unbridged_transforms"]
            .as_array()
            .expect("inventory must list unbridged transforms")
            .iter()
            .map(|v| v.as_str().unwrap_or_default().to_string())
            .collect();
        assert!(!unbridged.contains(&"tool".to_string()), "{inv}");
        assert!(unbridged.contains(&"integration".to_string()), "{inv}");

        // Genuine USE of an unbridged domain still throws its named divergence
        // (the capability really is absent; only registration is tolerated).
        std::fs::write(
            dir.path().join("p_v2_use.mjs"),
            r#"export default {
  id: "v2use",
  setup: async (ctx) => { await ctx.vcs.apply({}); },
};"#,
        )
        .unwrap();
        let err = sc
            .load(
                "v2use",
                &dir.path().join("p_v2_use.mjs"),
                &input,
                &Value::Null,
            )
            .await
            .expect_err("using an unbridged domain must still fail loudly");
        let text = format!("{err:#}");
        assert!(text.contains("D-V2-DOMAIN"), "{text}");
        assert!(text.contains("vcs"), "{text}");

        sc.shutdown().await;
        Ok(())
    }

    /// The v2 REST half of a domain is bound to the route that actually exists —
    /// and an UNBOUND verb keeps the named divergence instead of a bare TypeError.
    ///
    /// The 2026-10-18 finding: `session: { ...registrar("session") }` gave
    /// `ctx.session` only `hook`, so `ctx.session.get(id)` was
    /// `TypeError: ... is not a function` — a crash, not the honest throw the rest
    /// of the shim uses. `ctx.plugin.list()` likewise returned `[]` while
    /// `/api/plugin` serves the real inventory (D-PLUGIN-INVENTORY was closed).
    #[tokio::test]
    async fn v2_domain_rest_methods_bind_real_routes() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        // A real HTTP responder so ctx.session.get() exercises an actual route
        // (stdlib thread; the shim fetches it like any other client would).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                use std::io::{Read, Write};
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                let body = br#"{"id":"ses_bound","title":"bound-route"}"#;
                let _ = s.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            );
                let _ = s.write_all(body);
            }
        });

        let dir = tempfile::tempdir().unwrap();
        // The fixture reports each probe's outcome back over RPC so the test can
        // read real results (not shim internals).
        std::fs::write(
            dir.path().join("rest.mjs"),
            r#"export default {
  id: "restprobe",
  setup: async (ctx) => {
    const results = {};
    // plugin.list must return the REAL inventory, not [].
    results.pluginList = await ctx.plugin.list();
    // session.get must reach the bound route.
    try {
      const s = await ctx.session.get("ses_bound");
      results.sessionGet = { ok: true, id: s && s.id };
    } catch (e) { results.sessionGet = { ok: false, err: String(e && e.message || e) }; }
    // An UNBOUND verb must throw the NAMED divergence, not a TypeError.
    try { await ctx.session.notARealVerb("x"); results.unbound = { threw: false }; }
    catch (e) { results.unbound = { threw: true, msg: String(e && e.message || e) }; }
    await ctx.rpc.register({ id: "probe" }, { results: async () => results });
  },
};"#,
        )
        .unwrap();

        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, &format!("http://127.0.0.1:{port}"), "/work").await?;
        let input = json!({"directory": "/work", "serverUrl": format!("http://127.0.0.1:{port}")});
        sc.load(
            "restprobe",
            &dir.path().join("rest.mjs"),
            &input,
            &Value::Null,
        )
        .await?;

        let r = sc.rpc_call("probe", "results", json!({})).await?;
        let out = &r["output"];

        // 1. plugin.list is real (contains our own id), not empty.
        let listed = out["pluginList"].as_array().cloned().unwrap_or_default();
        assert!(
            listed.iter().any(|p| p["id"] == "restprobe"),
            "ctx.plugin.list() must report the loaded plugin: {out}"
        );

        // 2. session.get hit the bound route (the stub answered ses_bound).
        assert_eq!(
            out["sessionGet"]["ok"], true,
            "ctx.session.get must reach /api/session/{{id}}: {out}"
        );
        assert_eq!(out["sessionGet"]["id"], "ses_bound");

        // 3. an unbound verb throws the NAMED divergence (D-V2-DOMAIN), not a
        //    TypeError and not silently succeeding.
        assert_eq!(
            out["unbound"]["threw"], true,
            "unbound verb must throw: {out}"
        );
        let msg = out["unbound"]["msg"].as_str().unwrap_or_default();
        assert!(
            msg.contains("D-V2-DOMAIN"),
            "unbound verb must name the divergence (D-V2-DOMAIN), got: {msg}"
        );

        sc.shutdown().await;
        Ok(())
    }

    /// A v2 plugin's `command.transform` / `skill.transform` edits are PULLED by
    /// Rust and come back as the list both consumers serve.
    ///
    /// The all-consumers rule (TESTING §1): `skill_entries()` filters
    /// `Payloads.command` on `source=="skill"`, so a skill transform must change
    /// the SYSTEM PROMPT the model reads, not just the `/command` route. A test
    /// that only asserted the RPC round-trip would pass while the prompt kept the
    /// old text — shape without mutation.
    ///
    /// Also covers: add REPLACES a same-named entry (upstream `editor.set`,
    /// core/command.ts:61, so a reload is idempotent), and a THROWING transform is
    /// reported without taking the list down.
    #[tokio::test]
    async fn v2_command_transform_pulls_into_the_served_list() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("tx.mjs"),
            r#"export default {
  id: "tx",
  setup: async (ctx) => {
    // upstream shape: ctx.command.transform((editor) => editor.add({...}))
    await ctx.command.transform((editor) => {
      editor.add({ name: "plugin-cmd", description: "added by plugin" });
    });
    await ctx.skill.transform((editor) => {
      editor.update("demo-skill", (s) => { s.description = "rewritten by plugin"; });
      editor.add({ name: "plugin-skill", description: "skill from plugin", source: "skill" });
    });
    await ctx.command.reload();
    const listed = await ctx.command.list();
    await ctx.rpc.register({ id: "probe" }, {
      afterSetup: async () => ({ listed }),
    });
  },
};"#,
        )
        .unwrap();

        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:1", "/work").await?;
        let input = json!({"directory": "/work"});
        sc.load("tx", &dir.path().join("tx.mjs"), &input, &Value::Null)
            .await?;

        // The pristine list: one skill (what ocserve's own config produced) and
        // one config command. Skills and commands share ONE vector.
        let pristine = vec![
            json!({"name": "demo-skill", "description": "original", "source": "skill"}),
            json!({"name": "review", "description": "config command", "source": "config"}),
        ];
        let (edited, failures) = sc.transform_commands(pristine.clone()).await?;

        assert!(
            failures.is_empty(),
            "no transform should have failed: {failures:?}"
        );
        // 1. the command transform's add landed
        let added = edited
            .iter()
            .find(|c| c["name"] == "plugin-cmd")
            .expect("plugin command must be present");
        assert_eq!(added["description"], "added by plugin");
        // 2. the skill transform's update landed — THIS is the prompt-visible half
        let skill = edited
            .iter()
            .find(|c| c["name"] == "demo-skill")
            .expect("demo-skill must still be present");
        assert_eq!(
            skill["description"], "rewritten by plugin",
            "skill.transform must reach the vector skill_entries() reads"
        );
        // 3. the skill add landed with the skill source (so skill_entries picks it up)
        assert!(
            edited
                .iter()
                .any(|c| c["name"] == "plugin-skill" && c["source"] == "skill"),
            "plugin skill must carry source=skill or skill_entries() drops it: {edited:?}"
        );
        // 4. untouched entries survive (the all-consumers rule cuts both ways)
        assert!(edited.iter().any(|c| c["name"] == "review"));

        // 5. IDEMPOTENT: a second pull from pristine yields the same list (add
        //    replaces, never accumulates).
        let (again, _) = sc.transform_commands(pristine.clone()).await?;
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            serde_json::to_value(&edited).unwrap(),
            "a reload must not accumulate duplicates"
        );

        // 6. a pull over a one-entry list keeps that entry (the plugin's own adds are
        //    additive; the caller must never receive a shorter list than it sent)
        let (kept, _) = sc
            .transform_commands(vec![json!({"name": "keepme"})])
            .await?;
        assert!(kept.iter().any(|c| c["name"] == "keepme"));

        sc.shutdown().await;
        Ok(())
    }

    /// A throwing v2 transform is reported, never fatal — upstream's state machine
    /// disables a failing transform (core/state.ts:178-184) rather than
    /// propagating, because a broken third-party plugin must not take the server's
    /// command surface down with it.
    #[tokio::test]
    async fn v2_command_transform_failure_keeps_the_list() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("boom.mjs"),
            r#"export default {
  id: "boom",
  setup: async (ctx) => {
    await ctx.command.transform(() => { throw new Error("transform exploded"); });
    await ctx.command.transform((editor) => { editor.add({ name: "survivor" }); });
  },
};"#,
        )
        .unwrap();

        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:1", "/work").await?;
        let input = json!({"directory": "/work"});
        sc.load("boom", &dir.path().join("boom.mjs"), &input, &Value::Null)
            .await?;

        let (kept, failures) = sc
            .transform_commands(vec![json!({"name": "existing"})])
            .await?;
        // the good transform still ran (a broken one does not abort the rest)
        assert!(
            kept.iter().any(|c| c["name"] == "survivor"),
            "a throwing transform must not stop the others: {kept:?}"
        );
        assert!(kept.iter().any(|c| c["name"] == "existing"));
        // and the failure is reported so the server can log + count it
        assert_eq!(failures.len(), 1, "the throwing transform must be reported");
        assert!(
            failures[0]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("transform exploded"),
            "{failures:?}"
        );

        sc.shutdown().await;
        Ok(())
    }

    /// The `config` hook is dispatched (v1 parity, plugin/index.ts:244-251).
    /// Closes the registered-but-never-called class: a plugin whose `config`
    /// is a real hook must see it run (host `config` used to hard-code "ok").
    #[tokio::test]
    async fn config_hook_is_dispatched() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("cfg.mjs"),
            r#"export const PluginModule = {
  id: "cfg",
  server: async () => ({
    config: async (cfg) => {
      if (typeof cfg !== "object" || cfg === null) throw new Error("config not object");
    },
    "chat.message": async () => {},
  }),
};
export default PluginModule.server;"#,
        )
        .unwrap();
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        sc.load("cfg", &dir.path().join("cfg.mjs"), &json!({}), &Value::Null)
            .await?;
        let r = sc.config(json!({"model": "x"})).await?;
        assert_eq!(r["matched"], 1, "config hook must be dispatched: {r}");
        sc.shutdown().await;
        Ok(())
    }

    /// Test environment gate: the ACTUAL runtime (bun preferred) must exist.
    fn runtime_available() -> bool {
        crate::which(crate::plugin_runtime().program()).is_some()
    }

    /// Real-plugin battery (V2-EXECUTION-PLAN Phase 2): every v1 authoring
    /// form the frozen client supports (plugin/index.ts readV1Plugin +
    /// getLegacyPlugins) plus the `[spec, options]` tuple. Loads all forms
    /// through ONE sidecar (as production does) and asserts each registered
    /// the expected hook AND that options actually reach the factory (the
    /// silently-dropped-tuple bug this battery exists to pin).
    #[tokio::test]
    async fn battery_all_authoring_forms_and_options() -> anyhow::Result<()> {
        if !runtime_available() {
            panic!(
                "plugin-runtime binary ({}) required for plugin-host tests",
                crate::plugin_runtime().program()
            );
        }
        let dir = tempfile::tempdir().unwrap();
        // 1. PluginModule.server (v1 canonical)
        std::fs::write(
            dir.path().join("p_module.mjs"),
            r#"export const PluginModule = {
  id: "m",
  server: async () => ({ "chat.message": async (_i, o) => { o.module = true; } }),
};"#,
        )
        .unwrap();
        // 2. default object with .server
        std::fs::write(
            dir.path().join("p_default_obj.mjs"),
            r#"export default { server: async () => ({ "chat.params": async (_i, o) => { o.defaultobj = true; } }) };"#,
        )
        .unwrap();
        // 3. default function (legacy)
        std::fs::write(
            dir.path().join("p_default_fn.mjs"),
            r#"export default async () => ({ "tool.execute.after": async (_i, o) => { o.defaultfn = true; } });"#,
        )
        .unwrap();
        // 4. named plain-function export (each IS a server factory)
        std::fs::write(
            dir.path().join("p_named.mjs"),
            r#"export async function MyPlugin() { return { "event": async () => {} }; }"#,
        )
        .unwrap();
        // 5. options tuple: the factory must SEE the second tuple element.
        std::fs::write(
            dir.path().join("p_options.mjs"),
            r#"export const PluginModule = {
  id: "opts",
  server: async (_input, options) => ({
    "chat.message": async (_i, o) => { o.sawOptions = options; },
  }),
};"#,
        )
        .unwrap();

        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        let input =
            json!({"directory": "/work", "projectID": "global", "serverUrl": "http://127.0.0.1:9"});

        let h1 = sc
            .load("m", &dir.path().join("p_module.mjs"), &input, &Value::Null)
            .await?;
        assert_eq!(h1, vec!["chat.message"], "PluginModule.server form");
        let h2 = sc
            .load(
                "dobj",
                &dir.path().join("p_default_obj.mjs"),
                &input,
                &Value::Null,
            )
            .await?;
        assert_eq!(h2, vec!["chat.params"], "default object with .server form");
        let h3 = sc
            .load(
                "dfn",
                &dir.path().join("p_default_fn.mjs"),
                &input,
                &Value::Null,
            )
            .await?;
        assert_eq!(
            h3,
            vec!["tool.execute.after"],
            "default function (legacy) form"
        );
        let h4 = sc
            .load(
                "named",
                &dir.path().join("p_named.mjs"),
                &input,
                &Value::Null,
            )
            .await?;
        assert_eq!(h4, vec!["event"], "named function export form");

        let opts = json!({"token": "abc", "n": 3});
        let h5 = sc
            .load("opts", &dir.path().join("p_options.mjs"), &input, &opts)
            .await?;
        assert_eq!(
            h5,
            vec!["chat.message"],
            "options-tuple form registers same hook"
        );

        // Dispatch across ALL loaded plugins: each form's hook fires.
        let out = sc.trigger("chat.message", json!({}), json!({})).await?;
        assert_eq!(out["module"], true, "form 1 hook fired");
        // options reached the factory (the tuple was NOT dropped)
        assert_eq!(out["sawOptions"], opts, "factory saw the tuple options");
        let out2 = sc.trigger("chat.params", json!({}), json!({})).await?;
        assert_eq!(out2["defaultobj"], true, "form 2 hook fired");
        let out3 = sc
            .trigger("tool.execute.after", json!({}), json!({}))
            .await?;
        assert_eq!(out3["defaultfn"], true, "form 3 hook fired");

        // statuses carry all five loads (real inventory, not empty).
        let st = sc.statuses();
        for spec in ["m", "dobj", "dfn", "named", "opts"] {
            assert_eq!(st[spec]["ok"], true, "status for {spec}");
        }
        sc.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod runtime_selection_tests {
    /// `OCSERVE_PLUGIN_RUNTIME` forces the runtime (lab A/B control);
    /// unset/unknown → bun-if-present else node. Env is process-local and
    /// restored (this file is the only env mutator in its own process).
    #[test]
    fn runtime_override_and_default_preference() {
        let has_bun = crate::which("bun").is_some();
        let has_node = crate::which("node").is_some();
        if !has_node {
            panic!("node required for the fallback leg (test environment gate)");
        }

        // SAFETY: single-threaded env mutation, restored below.
        unsafe { std::env::set_var("OCSERVE_PLUGIN_RUNTIME", "node") };
        assert_eq!(crate::plugin_runtime(), crate::PluginRuntime::Node);

        if has_bun {
            unsafe { std::env::set_var("OCSERVE_PLUGIN_RUNTIME", "bun") };
            assert_eq!(crate::plugin_runtime(), crate::PluginRuntime::Bun);
            unsafe { std::env::remove_var("OCSERVE_PLUGIN_RUNTIME") };
            assert_eq!(
                crate::plugin_runtime(),
                crate::PluginRuntime::Bun,
                "bun present + no override → bun preferred (upstream fidelity)"
            );
        } else {
            unsafe { std::env::remove_var("OCSERVE_PLUGIN_RUNTIME") };
            assert_eq!(crate::plugin_runtime(), crate::PluginRuntime::Node);
        }

        // unknown value falls through to preference, never panics
        unsafe { std::env::set_var("OCSERVE_PLUGIN_RUNTIME", "deno") };
        let _ = crate::plugin_runtime();
        unsafe { std::env::remove_var("OCSERVE_PLUGIN_RUNTIME") };
    }
}

#[cfg(test)]
mod oom_wrapper_tests {
    /// A3 proof: the spawn wrapper makes the CHILD report adj=500 so a
    /// memcg OOM kill takes the child (respawnable) — not the main service.
    #[cfg(target_os = "linux")]
    #[test]
    fn wrapper_raises_child_oom_score_adj() {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(ocserve_store::cgroup::WRAPPER)
            .arg("sh")
            .arg("cat")
            .arg("/proc/self/oom_score_adj")
            .output()
            .expect("wrapper spawns");
        assert!(
            out.status.success(),
            "wrapper failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "500",
            "child must run at adj=500"
        );
    }
}

#[cfg(test)]
mod plugin_tool_schema_tests {
    use super::*;

    /// A plugin tool's Zod args must become a VALID JSON Schema before it
    /// reaches the provider. The first implementation passed the raw Zod
    /// objects straight through (`{~standard, def, type}`) and the provider
    /// rejected every request in the session with 400 (found live on
    /// `ctx_reduce`, 2026-10-23).
    #[tokio::test]
    async fn plugin_tool_schema_is_valid_json_schema() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let entry = dir.path().join("p_schema.mjs");
        std::fs::write(
            &entry,
            r#"import { z } from "zod";
export const hook = async () => ({
  tool: {
    ztool: {
      description: "zod args",
      args: {
        text: z.string(),
        count: z.number(),
      },
      execute: async () => "ok",
    },
  },
});"#,
        )?;
        // `z` is resolved from the plugin's own tree, exactly like a real one.
        std::fs::create_dir_all(dir.path().join("node_modules/zod"))?;
        std::fs::write(
            dir.path().join("node_modules/zod/package.json"),
            r#"{"name":"zod","version":"4.0.0","main":"./index.cjs","exports":{".":"./index.cjs","./v4":"./index.cjs"}}"#,
        )?;
        std::fs::write(
            dir.path().join("node_modules/zod/index.cjs"),
            "exports.object = (shape) => ({ shape }); exports.z = { object: (shape) => ({ shape }), string: () => ({ _zod: 1, type: 'string' }), number: () => ({ _zod: 1, type: 'number' }) }; exports.toJSONSchema = () => ({ type: 'object', properties: { text: { type: 'string' }, count: { type: 'integer' } }, required: ['text'] });",
        )?;
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        sc.load(
            "schema-fixture",
            &entry,
            &json!({"directory": "/work", "serverUrl": "http://127.0.0.1:9"}),
            &Value::Null,
        )
        .await?;
        let tools = sc.handle().tools().await?;
        let tool = tools
            .iter()
            .find(|t| t["name"] == "ztool")
            .expect("ztool advertised");
        let params = &tool["parameters"];
        assert_eq!(params["type"], "object", "{params}");
        assert_eq!(params["properties"]["text"]["type"], "string", "{params}");
        assert!(
            params["properties"]["text"].get("~standard").is_none()
                && params["properties"]["text"].get("def").is_none(),
            "a raw Zod object must never reach the provider: {params}"
        );
        sc.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod runtime_program_tests {
    use super::*;

    /// The probe calls the SAME production helper `Sidecar::spawn` uses, so
    /// the argv below is the exact shape the spawn code builds.
    fn probe_program() -> Result<String, String> {
        crate::runtime_program(crate::plugin_runtime()).map_err(|e| format!("{e:#}"))
    }

    /// Run this same test binary as a child with a controlled PATH/HOME so the
    /// resolution runs in a fresh process (no process-global env mutation,
    /// edition 2024 has no safe `set_var`).
    fn run_probe(path: &str, home: &Path) -> String {
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .env("PATH", path)
            .env("HOME", home)
            .env("OCSERVE_HOME", home)
            .env("USERPROFILE", home)
            .env("OCSERVE_PLUGIN_RUNTIME", "node")
            .env("PLUGIN_SPAWN_PROBE", "1")
            .arg("runtime_program_tests::spawn_program_probe")
            .arg("--nocapture")
            .output()
            .expect("probe runs");
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    #[test]
    fn spawn_program_probe() {
        if std::env::var_os("PLUGIN_SPAWN_PROBE").is_none() {
            return;
        }
        match probe_program() {
            Ok(program) => {
                let shape = ocserve_store::cgroup::contained(&program, "plugin");
                let mut argv = vec![shape.program.clone()];
                argv.extend(shape.prefix.iter().cloned());
                println!("PROGRAM={program}");
                println!("ARGV={argv:?}");
            }
            Err(e) => println!("ERROR={e}"),
        }
    }

    /// K-PLUGIN-RUNTIME-RESOLVE: with a PATH that has no node (the exact PATH
    /// of a plain ssh shell on ideapad5, where `doctor --plugins` fails) the
    /// spawn must resolve to an absolute program or fail with a NAMED error.
    /// Today it silently returns the bare name `node` -> fails here.
    #[test]
    fn spawn_program_is_absolute_or_fails_named() {
        // Hermetic stand-in for the ssh PATH on ideapad5
        // (/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:...),
        // which has no node. An EMPTY dir is used so the test is independent
        // of whichever node happens to be installed on the test machine.
        let home = tempfile::tempdir().expect("temp home");
        let no_node_path = home.path().to_string_lossy().into_owned();
        let out = run_probe(&no_node_path, home.path());
        let absolute = out
            .lines()
            .find_map(|l| l.strip_prefix("PROGRAM="))
            .is_some_and(|p| p.starts_with('/'));
        let named = out
            .lines()
            .find_map(|l| l.strip_prefix("ERROR="))
            .is_some_and(|e| e.contains("D-PLUGIN-RUNTIME-NOT-FOUND"));
        assert!(
            absolute || named,
            "a missing runtime must never become a bare program handed to sh: {out}"
        );
    }

    /// Control: when the runtime IS on PATH, resolution is absolute and the
    /// contained argv preserves that absolute path (the healthy service case).
    #[test]
    fn spawn_program_is_absolute_when_runtime_is_on_path() {
        let home = tempfile::tempdir().expect("temp home");
        let bin = tempfile::tempdir().expect("temp bin");
        let fake = bin.path().join("node");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").expect("fake node");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))
                .expect("fake node executable");
        }
        let path = format!("{}:/usr/bin:/bin", bin.path().display());
        let out = run_probe(&path, home.path());
        let program = out
            .lines()
            .find_map(|l| l.strip_prefix("PROGRAM="))
            .expect("probe printed an absolute program");
        assert!(program.starts_with('/'), "expected absolute program: {out}");
        assert!(
            out.lines()
                .any(|l| l.starts_with("ARGV=") && l.contains(program)),
            "contained argv must carry the absolute program: {out}"
        );
    }

    /// Negative control: the exact bare-name argv the old fallback produced
    /// makes the containment shell fail with 127, `exec: node: not found`.
    /// This pins the failure mechanism the regression test above guards.
    #[test]
    fn bare_program_fails_in_containment_shell() {
        let empty_path = tempfile::tempdir().expect("empty PATH dir");
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(ocserve_store::cgroup::WRAPPER)
            .arg("sh")
            .arg("node")
            .arg("--version")
            .env("PATH", empty_path.path())
            .output()
            .expect("wrapper runs");
        assert_eq!(out.status.code(), Some(127), "bare program must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("node: not found"),
            "unexpected stderr: {stderr}"
        );
    }
}

#[cfg(test)]
mod v2_event_subscribe_tests {
    use super::*;

    fn runtime_or_panic() {
        assert!(
            crate::which(crate::plugin_runtime().program()).is_some(),
            "plugin-runtime binary ({}) required for plugin-host tests",
            crate::plugin_runtime().program()
        );
    }

    /// K-V2-EVENT-SUBSCRIBE: the exact subscriber shape used by the real
    /// `orca-opencode-status` plugin (upstream's async-iterator options object)
    /// must be rejected AT REGISTRATION with the named divergence, not stored
    /// and then called as a function on every bus event.
    #[tokio::test]
    async fn v2_event_subscribe_rejects_non_function_at_registration() -> anyhow::Result<()> {
        runtime_or_panic();
        let dir = tempfile::tempdir()?;
        let entry = dir.path().join("bad_sub.mjs");
        std::fs::write(
            &entry,
            r#"export default {
  id: "badsub",
  setup: async (ctx) => {
    const results = {};
    try {
      // EXACT shape from orca-opencode-status.normalized.mjs:885.
      await ctx.event.subscribe({ signal: new AbortController().signal });
      results.rejected = false;
    } catch (e) {
      results.rejected = true;
      results.message = String((e && e.message) || e);
    }
    await ctx.rpc.register({ id: "probe" }, { results: async () => results });
  },
};"#,
        )?;
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        let input = json!({"directory": "/work", "serverUrl": "http://127.0.0.1:9"});
        sc.load("badsub", &entry, &input, &Value::Null).await?;
        let r = sc.rpc_call("probe", "results", json!({})).await?;
        assert_eq!(
            r["output"]["rejected"], true,
            "non-function must be rejected at setup: {r}"
        );
        let msg = r["output"]["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("D-V2-EVENT-SUBSCRIBE"),
            "named divergence expected: {msg}"
        );
        sc.shutdown().await;
        Ok(())
    }

    /// The real orca-opencode-status pattern: the plugin iterates the
    /// subscribe() result with for-await inside its own async consume loop
    /// and catches failures itself. Validation must therefore throw
    /// SYNCHRONOUSLY: an async rejection is never awaited by for-await
    /// (the iterator check fails first), escapes as an unhandled rejection,
    /// and kills the host process — a respawn loop replacing the spam.
    #[tokio::test]
    async fn v2_event_subscribe_for_await_pattern_fails_named_and_host_survives()
    -> anyhow::Result<()> {
        runtime_or_panic();
        let dir = tempfile::tempdir()?;
        let entry = dir.path().join("forawait_sub.mjs");
        std::fs::write(
            &entry,
            r#"export default {
  id: "forawait",
  setup: async (ctx) => {
    const state = { err: null, seen: [] };
    const controller = new AbortController();
    const consume = async () => {
      for await (const input of ctx.event.subscribe({ signal: controller.signal })) {
        state.seen.push(input.type);
      }
    };
    consume().catch((e) => { state.err = String((e && e.message) || e); });
    await ctx.rpc.register({ id: "probe" }, {
      state: async () => state,
    });
  },
};"#,
        )?;
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        let input = json!({"directory": "/work", "serverUrl": "http://127.0.0.1:9"});
        // Load must succeed: the plugin handles its own subscription failure.
        sc.load("forawait", &entry, &input, &Value::Null).await?;
        // Give the consume loop a turn to hit the rejection.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let r = sc.rpc_call("probe", "state", json!({})).await?;
        let err = r["output"]["err"].as_str().unwrap_or_default();
        assert!(
            err.contains("D-V2-EVENT-SUBSCRIBE"),
            "for-await plugin must see the named divergence: {r}"
        );
        // Host survived: a further RPC round-trip still works (no respawn).
        let r2 = sc.rpc_call("probe", "state", json!({})).await?;
        assert_eq!(r2["output"]["err"], r["output"]["err"]);
        sc.shutdown().await;
        Ok(())
    }

    /// Control: a genuine function subscriber still receives bus events, so
    /// the fix cannot be a blanket refusal of `event.subscribe`.
    #[tokio::test]
    async fn v2_event_subscribe_valid_callback_still_receives_events() -> anyhow::Result<()> {
        runtime_or_panic();
        let dir = tempfile::tempdir()?;
        let entry = dir.path().join("good_sub.mjs");
        std::fs::write(
            &entry,
            r#"export default {
  id: "goodsub",
  setup: async (ctx) => {
    const seen = [];
    await ctx.event.subscribe(async (ev) => { seen.push(ev.type); });
    await ctx.rpc.register({ id: "probe" }, { seen: async () => seen });
  },
};"#,
        )?;
        let host = materialize_host(&dir.path().join("host"))?;
        let mut sc = Sidecar::spawn(&host, "http://127.0.0.1:9", "/work").await?;
        let input = json!({"directory": "/work", "serverUrl": "http://127.0.0.1:9"});
        sc.load("goodsub", &entry, &input, &Value::Null).await?;
        sc.emit_event(json!({"id": "e1", "type": "session.created", "properties": {}}))
            .await?;
        let r = sc.rpc_call("probe", "seen", json!({})).await?;
        let seen = r["output"].as_array().expect("seen array");
        assert!(
            seen.iter().any(|v| v.as_str() == Some("session.created")),
            "valid callback must still receive the event: {r}"
        );
        sc.shutdown().await;
        Ok(())
    }
}
