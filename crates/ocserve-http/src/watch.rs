//! H1: config hot-reload for EXTERNAL edits (vim/TUI writing the shared
//! files) + the single reconcile pipeline that PATCH/auth paths also use.
//!
//! Divergence D-CONFIG-1 (TESTING §1.6): upstream has NO file watcher —
//! config is `Effect.cachedInvalidateWithTTL(Duration.infinity)` invalidated
//! only on its own write (v1 config/config.ts:295,302,678), so an external
//! edit does not apply until restart. ocserve applies it within one poll
//! interval. Shapes/routes unchanged; replay unaffected (file state is fixed
//! during a recording).
//!
//! Design (antagonism decisions):
//! - **Poll, not notify/inotify**: editors save via tmp+rename (inotify on
//!   the file loses the watch; dir-watch needs debounce + a dependency);
//!   stat-ing ≤6 known files every interval is bounded, rename-proof,
//!   zero-dependency. Interval clamped ≥100ms; `OCSERVE_CONFIG_WATCH=0`
//!   disables; `OCSERVE_CONFIG_POLL_MS` tunes (default 2000).
//! - **Fail-safe at runtime, fail-fast at boot** (SRE §1): a broken config
//!   keeps the OLD payloads/registry serving + `result="error"` metric and
//!   self-heals on the next successful load; boot still refuses to start.
//! - **Serialized**: PATCH/auth paths and the watcher task share one
//!   `reconcile_lock` (tokio Mutex — held across the reload + MCP awaits,
//!   never a parking_lot guard).
//! - **Observed tuples recorded only after a successful load** → failed
//!   loads retry every tick until the file is valid (no lost updates, no
//!   write side effects → no feedback loop).
//! - MCP section diffed against the previously SERVED config: added →
//!   upsert_cfg + connect; changed → connect (replaces the client) with the
//!   new cfg; removed/disabled → disconnect + drop_cfg; any change rescans
//!   tool schemas (boot parity: connect-time trust scan).

use crate::AppState;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// (mtime, len) of one watched file; (None, 0) = missing at stat time.
type Observed = (Option<SystemTime>, u64);

/// Return freed-but-retained glibc heap pages to the OS (`malloc_trim(0)`).
///
/// Measured 2026-10-05 (`bench/profiling/OOM-RELOAD-REPORT.md` §Tier-0): the
/// full-catalog build pipeline leaves ~218 MB of FREED pages in the arena —
/// a tiny-catalog control settles at 19 MB RSS while the full 5.3 MB catalog
/// settles at 237 MB, and an LD_PRELOAD trim shim collapses that to 91 MB
/// with reload deltas +3/0/−1 MB. `MALLOC_ARENA_MAX=1` (unit) removed the
/// per-reload *step*; trim removes the high-water *retention*.
///
/// Called at boot, after every reconcile swap, and on a periodic task
/// (`OCSERVE_TRIM_SECS`, default 300 s, 0 disables). `OCSERVE_TRIM=0` turns
/// every call into a no-op (lab A/B knob). No-op on non-glibc targets.
#[allow(unsafe_code)] // sole production unsafe: glibc malloc_trim (below)
pub fn trim_heap() -> bool {
    if std::env::var("OCSERVE_TRIM").is_ok_and(|v| v == "0") {
        return false;
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // Safety: `malloc_trim` is MT-Safe (glibc); it releases free heap
        // pages and takes no pointers from us. Arena lock is held briefly.
        unsafe {
            libc::malloc_trim(0);
        }
        true
    }
    // musl has no malloc_trim. Under the musl binary the global allocator is
    // mimalloc (see ocserve-cli), and `mi_collect(true)` is its equivalent:
    // force a collection and return free pages. Without this the same boot
    // retained 447 MB instead of 193 MB.
    #[cfg(all(target_os = "linux", target_env = "musl"))]
    {
        // Safety: `mi_collect` is thread-safe and takes no pointers from us; it
        // operates on mimalloc's own heap metadata.
        unsafe {
            libmimalloc_sys::mi_collect(true);
        }
        true
    }
    #[cfg(not(any(
        all(target_os = "linux", target_env = "gnu"),
        all(target_os = "linux", target_env = "musl")
    )))]
    {
        false
    }
}

/// Watched-file state. `paths` set once at boot (the bounded set
/// `Runtime::load_for` reads — the fixed files plus `OPENCODE_CONFIG` when
/// set); `observed` tracks last-seen
/// The shared OpenCode database is checked by a credential-only
/// snapshot so session writes do not reload the catalog or cause a
/// full database hash.
/// (mtime,len)+content-hash so the watcher fires only on real CONTENT
/// changes. The hash matters: their opencode rewrites `models.json`
/// ~hourly with IDENTICAL bytes (fresh-TTL fetch) — mtime churn without a
/// content change used to trigger a full reload (the proven warm-kill
/// spike: 7 OOM kills on 2026-10-05, journal 17:01:33) for zero benefit.
pub struct WatchState {
    pub paths: Vec<PathBuf>,
    observed: HashMap<PathBuf, (Observed, u64)>,
    /// OpenCode's shared SQLite source for credentials, set by the CLI at
    /// boot. Only the bounded key projection is fingerprinted.
    pub opencode_auth_db: Option<PathBuf>,
    opencode_auth_observed: Option<u64>,
    /// Foreign-credential kill switch (`OCSERVE_OPENCODE_CREDENTIALS`),
    /// resolved once by the CLI at boot (shared store parser) so tests set
    /// it explicitly instead of racing process env.
    pub opencode_auth_enabled: bool,
}

impl Default for WatchState {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            observed: HashMap::new(),
            opencode_auth_db: None,
            opencode_auth_observed: None,
            opencode_auth_enabled: true,
        }
    }
}

/// Hash only the bounded active-key projection. OpenCode's DB also contains
/// session history and may be large; reading/hashing the whole file here would
/// violate the watcher memory and I/O bounds.
fn opencode_credential_fingerprint(path: &std::path::Path, enabled: bool) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    if !enabled {
        return None;
    }
    let keys = match ocserve_store::opencode_credential_keys(path) {
        ocserve_store::ForeignCredentialRead::Keys(k) => k,
        ocserve_store::ForeignCredentialRead::Absent => Default::default(),
        ocserve_store::ForeignCredentialRead::Unreadable(_) => return None,
    };
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (integration, key) in keys {
        integration.hash(&mut hasher);
        key.hash(&mut hasher);
    }
    Some(hasher.finish())
}

fn stat_one(p: &std::path::Path) -> Observed {
    match std::fs::metadata(p) {
        Ok(md) => (md.modified().ok(), md.len()),
        Err(_) => (None, 0),
    }
}

/// Content hash for change detection (only computed when the fast
/// (mtime,len) tuple already differs — never on the steady poll path).
/// Content comparison for the mtime-churn case. Streams 64 KiB chunks: the
/// models catalog is a 6.7 MB file and `fs::read` allocated the whole thing on
/// every touched-mtime poll (the boot refresh triggers exactly one), memory
/// glibc then keeps.
fn content_hash(p: &std::path::Path) -> u64 {
    use std::hash::Hasher;
    use std::io::Read as _;
    let Ok(mut f) = std::fs::File::open(p) else {
        return 0;
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.write(&buf[..n]),
            Err(_) => return 0,
        }
    }
    h.finish()
}

/// Record current tuples for every watched path (call after each successful
/// load AND once at boot so the first poll tick doesn't re-load fresh state).
pub fn observe(st: &AppState) {
    let (paths, opencode_auth_db, opencode_auth_enabled) = {
        let w = st.watch.read();
        (
            w.paths.clone(),
            w.opencode_auth_db.clone(),
            w.opencode_auth_enabled,
        )
    };
    let observed = paths
        .iter()
        .map(|p| (p.clone(), (stat_one(p), content_hash(p))))
        .collect();
    let opencode_auth_observed = opencode_auth_db
        .as_deref()
        .and_then(|p| opencode_credential_fingerprint(p, opencode_auth_enabled));
    let mut w = st.watch.write();
    w.observed = observed;
    w.opencode_auth_observed = opencode_auth_observed;
}

/// True when any watched path's CONTENT differs from the last observed
/// state. (mtime,len) is the fast path; when only mtime churned (same
/// bytes — their hourly identical catalog rewrite) the tuple is advanced
/// in place, `result="skipped"` is counted, and NO reload is requested.
/// Empty watch set → false (no-op).
pub fn changed(st: &AppState) -> bool {
    // Snapshot under the read lock and fingerprint OUTSIDE the write lock:
    // the bounded projection opens SQLite synchronously (500 ms busy
    // timeout) and must not stall watch writers on a tokio worker. The
    // shared DB is never in `paths`, so session writes cannot trigger a
    // reload here; an unreadable or kill-switched DB yields no fingerprint
    // and leaves credential state unchanged.
    let (paths, opencode_auth_db, opencode_auth_enabled) = {
        let w = st.watch.read();
        (
            w.paths.clone(),
            w.opencode_auth_db.clone(),
            w.opencode_auth_enabled,
        )
    };
    let credential_fingerprint = opencode_auth_db
        .as_deref()
        .and_then(|p| opencode_credential_fingerprint(p, opencode_auth_enabled));
    let mut w = st.watch.write();
    let mut any = false;
    for p in &paths {
        let tuple = stat_one(p);
        match w.observed.get(p) {
            Some((last, _)) if *last == tuple => {}
            Some((_, hash)) => {
                let h = content_hash(p);
                if h == *hash {
                    w.observed.insert(p.clone(), (tuple, h));
                    tracing::info!(
                        "watch: {} mtime changed, content identical — reload skipped",
                        p.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    );
                    ocserve_metrics::labeled_counter(
                        "ocserve_config_reload_total",
                        "result=\"skipped\"",
                        1,
                    );
                } else {
                    any = true;
                }
            }
            None => any = true,
        }
    }
    if let Some(current) = credential_fingerprint
        && w.opencode_auth_observed != Some(current)
    {
        any = true;
    }
    any
}

/// Rebuild payloads + LLM registry from disk and (re)apply both, then diff
/// the MCP section against what was previously served.
///
/// Failure contract: load error → NOTHING is swapped (old config keeps
/// serving), `result="error"` counted, Err returned for the caller to log;
/// observed tuples are NOT advanced so the watcher retries.
/// Let loaded v2 plugins transform `payloads.command` in place.
///
/// Bounded by construction (AGENTS §2.3): this runs inside `reconcile`, whose
/// `reconcile_lock` serialises it, and it holds the plugin mutex only for the
/// round-trip. A missing sidecar, a sidecar error, or a timeout all leave the
/// untransformed list in place — a broken plugin must not empty the server's
/// command surface (upstream's own state machine disables a failing transform
/// rather than propagating).
async fn apply_v2_transforms(st: &Arc<AppState>, payloads: &mut crate::Payloads) {
    let Some(plugins) = st.plugins.get() else {
        return;
    };
    let before = payloads.command.len();
    // Take a handle and drop the owner lock (2026-10-23 review H3): holding it
    // across the RPC blocked every session's hook for up to 30 s, which is the
    // exact serialization the 0.6.0 change claimed to remove.
    let Some(handle) = ocserve_core::prompt::plugin_handle(Some(plugins)).await else {
        return;
    };
    let pulled = handle.transform_commands(payloads.command.clone()).await;
    match pulled {
        Ok((edited, failures)) => {
            ocserve_metrics::labeled_counter("ocserve_plugin_transform_total", "result=\"ok\"", 1);
            if !failures.is_empty() {
                for f in &failures {
                    tracing::warn!(
                        "v2 transform failed (kind={} idx={}): {}",
                        f["kind"].as_str().unwrap_or("?"),
                        f["index"],
                        f["message"].as_str().unwrap_or("?")
                    );
                }
                ocserve_metrics::labeled_counter(
                    "ocserve_plugin_transform_total",
                    "result=\"transform_error\"",
                    failures.len() as u64,
                );
            }
            // A transform that dropped EVERY command would silently remove
            // /command and the skills block from the model's prompt. Keep the
            // pristine list in that case and say so.
            if edited.is_empty() && before > 0 {
                tracing::warn!(
                    "v2 transform produced an empty command list from {} entries — keeping pristine",
                    before
                );
                ocserve_metrics::labeled_counter(
                    "ocserve_plugin_transform_total",
                    "result=\"empty_rejected\"",
                    1,
                );
                return;
            }
            payloads.command = edited;
        }
        Err(e) => {
            tracing::warn!("v2 transform pull failed, keeping pristine list: {e}");
            ocserve_metrics::labeled_counter(
                "ocserve_plugin_transform_total",
                "result=\"pull_error\"",
                1,
            );
        }
    }
}

pub async fn reconcile(st: &Arc<AppState>) -> anyhow::Result<()> {
    reconcile_inner(st, None).await
}

/// Apply a config value produced by the plugin `config` hook (no file read):
/// the same swap path as a reload, so there is exactly ONE derivation and ONE
/// wire-cache rebuild. An invalid value keeps the previous state serving.
pub async fn apply_config_value(st: &Arc<AppState>, cfg: serde_json::Value) -> anyhow::Result<()> {
    reconcile_inner(st, Some(cfg)).await
}

async fn reconcile_inner(
    st: &Arc<AppState>,
    explicit: Option<serde_json::Value>,
) -> anyhow::Result<()> {
    let _guard = st.reconcile_lock.lock().await;
    let explicit_deriver = explicit.as_ref().and_then(|_| st.deriver.read().clone());
    let Some(reload) = st.reloader.read().clone() else {
        tracing::warn!("config reload: reloader unset (tests/boot) — restart to apply");
        return Ok(());
    };
    // A2 (2026-10-05 OOM postmortem): every reload is now attributable —
    // which files changed, how long it took, and the RSS delta. The old
    // silent reloads hid the catalog-reconcile kill (14:12:21 write → :27).
    let reload_t0 = std::time::Instant::now();
    let rss0 = ocserve_metrics::rss_bytes().unwrap_or(0);
    // capture the previously SERVED mcp section for the diff (before swap)
    let old_mcp = st
        .payloads
        .read()
        .config
        .get("mcp")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let loaded = match (explicit, explicit_deriver) {
        (Some(cfg), Some(derive)) => derive(cfg),
        (Some(_), None) => Err(anyhow::anyhow!("config deriver unset")),
        (None, _) => reload(),
    };
    let (mut payloads, registry) = match loaded {
        Ok(pair) => pair,
        Err(e) => {
            ocserve_metrics::labeled_counter("ocserve_config_reload_total", "result=\"error\"", 1);
            return Err(e.context("config reload"));
        }
    };
    // Tier 2 (2026-10-18): let v2 plugins transform the command list BEFORE the
    // payload swap, so BOTH consumers see the same edited list in this same
    // window — `GET /command` and `skill_entries()` → `skills_block()` → the
    // composed system prompt. This is the all-consumers rule: editing only the
    // served list would be shape-without-mutation, because the model reads
    // skills from the system prompt, not from the route.
    apply_v2_transforms(st, &mut payloads).await;
    // capture the changed-file set BEFORE observe() advances the tuples
    let changed_files: Vec<String> = {
        let w = st.watch.read();
        w.paths
            .iter()
            .filter(|p| w.observed.get(*p).map(|(t, _)| *t) != Some(stat_one(p)))
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect()
    };
    // F5: re-serialize the wire cache in the SAME swap window as the values
    // (build first from the borrow, then publish both — a reader never sees
    // values without their matching bytes). Location is static per process
    // (paths never change after boot).
    let location = json!({
        "directory": st.paths["directory"].as_str().unwrap_or("/"),
        "project": {"id": "global", "directory": "/"},
    });
    let wire_map = crate::rebuild_wire(
        &payloads,
        st.wire_off.load(std::sync::atomic::Ordering::Relaxed),
        &location,
    );
    *st.payloads.write() = payloads;
    *st.wire.write() = wire_map;
    *st.llm.write() = registry;
    observe(st); // only after success (retry semantics above)
    // hand the build pipeline's freed pages back (measured ~218 MB high-water)
    trim_heap();
    let rss1 = ocserve_metrics::rss_bytes().unwrap_or(0);
    tracing::info!(
        "config hot-reload ok in {}ms: [{}] rss {:.1} → {:.1} MB",
        reload_t0.elapsed().as_millis(),
        changed_files.join(", "),
        rss0 as f64 / 1_048_576.0,
        rss1 as f64 / 1_048_576.0,
    );

    let new_mcp = st
        .payloads
        .read()
        .config
        .get("mcp")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mcp_changed = if old_mcp != new_mcp {
        reconcile_mcp(st, &old_mcp, &new_mcp).await
    } else {
        false
    };
    ocserve_metrics::labeled_counter(
        "ocserve_config_reload_total",
        if mcp_changed {
            "result=\"mcp\""
        } else {
            "result=\"ok\""
        },
        1,
    );
    Ok(())
}

/// Diff old/new `mcp` config sections against the live hub. Returns true
/// when any server was connected/disconnected/reconnected.
async fn reconcile_mcp(st: &Arc<AppState>, old: &Value, new: &Value) -> bool {
    let to_map = |v: &Value| -> HashMap<String, ocserve_mcp::ServerCfg> {
        ocserve_mcp::parse_config(v)
            .into_iter()
            .map(|c| (c.name.clone(), c))
            .collect()
    };
    let old_cfgs = to_map(old);
    let new_cfgs = to_map(new);
    let Some(hub) = st.mcp.get().cloned() else {
        tracing::info!("mcp config changed but no hub is set — skipped");
        return false;
    };

    let mut any = false;
    // removed or newly-disabled servers
    for (name, old_cfg) in &old_cfgs {
        let keep = new_cfgs.get(name).is_some_and(|c| c.enabled);
        if old_cfg.enabled && !keep {
            if let Err(e) = hub.disconnect(name).await {
                tracing::debug!("mcp reconcile disconnect {name}: {e:#}"); // absent = fine
            }
            hub.drop_cfg(name);
            any = true;
        }
    }
    // added / changed / newly-enabled servers
    for (name, new_cfg) in &new_cfgs {
        if !new_cfg.enabled {
            continue;
        }
        match old_cfgs.get(name) {
            Some(old_cfg) if old_cfg == new_cfg && old_cfg.enabled => {}
            Some(old_cfg) => {
                // changed definition: connect() replaces the live client,
                // but only AFTER the new cfg is retained (connect reads cfgs)
                if !old_cfg.enabled {
                    // was disabled (client absent) — connect alone is enough
                }
                hub.upsert_cfg(new_cfg.clone());
                if let Err(e) = hub.connect(name).await {
                    tracing::warn!("mcp reconcile connect {name}: {e:#}");
                }
                any = true;
            }
            None => {
                hub.upsert_cfg(new_cfg.clone());
                if let Err(e) = hub.connect(name).await {
                    tracing::warn!("mcp reconcile connect {name}: {e:#}");
                }
                any = true;
            }
        }
    }
    if any {
        // boot parity: enumerate + connect-time trust scan the new surface
        // (connect/disconnect invalidate tools_cache, so this rebuilds it)
        let listed = hub.tool_schemas().await;
        tracing::info!("mcp reconcile: {} tool schemas rescanned", listed.len());
    }
    any
}

/// Watcher knobs. Tests construct these directly (env reads are confined to
/// `from_env` so parallel tests never race `set_var`).
#[derive(Debug, Clone, Copy)]
pub struct WatchOpts {
    pub enabled: bool,
    pub interval_ms: u64,
}

impl Default for WatchOpts {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_ms: 2000,
        }
    }
}

impl WatchOpts {
    /// OCSERVE_CONFIG_WATCH=0 disables; OCSERVE_CONFIG_POLL_MS tunes
    /// (default 2000, clamped ≥100ms — 0 must never busy-loop).
    pub fn from_env() -> Self {
        Self {
            enabled: !std::env::var("OCSERVE_CONFIG_WATCH").is_ok_and(|v| v == "0"),
            interval_ms: std::env::var("OCSERVE_CONFIG_POLL_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2000)
                .max(100),
        }
    }
}

/// Upper bound on one plugin-discovery pass inside the config poller. Chosen
/// below the 30 s sidecar RPC timeout so a wedged plugin host cannot hold the
/// config hot-reload loop for a full RPC budget.
const DISCOVERY_BUDGET: Duration = Duration::from_secs(10);

/// Watcher task (spawned by serve): poll → changed → reconcile.
/// Owns no state beyond the Arc; exits only on abort/process end.
pub async fn watch_loop(st: Arc<AppState>, opts: WatchOpts) {
    if !opts.enabled {
        tracing::info!("config hot-reload disabled (OCSERVE_CONFIG_WATCH=0)");
        return;
    }
    let interval_ms = opts.interval_ms.max(100); // clamp (defensive for direct callers)
    {
        let w = st.watch.read();
        tracing::info!(
            "config hot-reload: polling {} file(s) every {interval_ms}ms",
            w.paths.len()
        );
    }
    let mut tick = tokio::time::interval(Duration::from_millis(interval_ms));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        // The watch check reads every watched file AND (when the foreign-DB
        // source is on) opens the shared SQLite DB on a short blocked-open
        // path; keep both off the tokio worker pool (the F1 convoy class).
        let st_probe = st.clone();
        let dirty = tokio::task::spawn_blocking(move || changed(&st_probe))
            .await
            .unwrap_or(false);
        if dirty && let Err(e) = reconcile(&st).await {
            tracing::warn!("config hot-reload failed (will retry next tick): {e:#}");
        }
        // Hot plugin pickup runs HERE, not on the request path: a launcher
        // (Paseo) provisions `<config_dir>/plugins/<name>/` after boot and then
        // polls `GET /api/plugin`. Scanning the directory inside that GET did
        // synchronous `read_dir` work on a tokio worker and could spawn the
        // sidecar — a state-mutating, potentially slow GET that a 50 ms poll
        // would hammer. The poller already exists, already runs off the request
        // path, and is bounded by the same discovery cap.
        //
        // BOUNDED: this pass must not delay the config reconcile that shares
        // this loop. Discovery does synchronous `read_dir` and can block on a
        // sidecar RPC (up to 30 s), so a wedged plugin or a slow config
        // filesystem would otherwise stall hot-reload indefinitely. A timed-out
        // pass is simply skipped; the next tick retries the cheap parts and the
        // spec-level negative cache stops the expensive ones from repeating.
        if st.plugin_discovery {
            let discovery = crate::v2::load_discovered_plugins(&st);
            match tokio::time::timeout(DISCOVERY_BUDGET, discovery).await {
                Ok(()) => {}
                Err(_) => {
                    ocserve_metrics::labeled_counter(
                        "ocserve_plugin_discovery_total",
                        "result=\"timeout\"",
                        1,
                    );
                    tracing::warn!(
                        "plugin discovery exceeded {}s; skipped this tick",
                        DISCOVERY_BUDGET.as_secs()
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod opencode_credential_watch_tests {
    use super::*;

    #[test]
    fn credential_snapshot_ignores_inactive_rows_and_tracks_active_keys() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        let conn = ocserve_store::pragma::create_new(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE credential (
                id TEXT PRIMARY KEY,
                integration_id TEXT,
                value TEXT NOT NULL,
                active INTEGER,
                time_updated INTEGER
            );",
        )
        .unwrap();
        let empty = opencode_credential_fingerprint(&db, true).unwrap();
        assert_eq!(
            opencode_credential_fingerprint(&db, false),
            None,
            "kill-switched fingerprint is None (no read, no reload)"
        );
        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active, time_updated)
             VALUES (?1, ?2, ?3, 0, 1)",
            rusqlite::params![
                "inactive",
                "opencode-go",
                r#"{"type":"key","key":"old-key"}"#
            ],
        )
        .unwrap();
        assert_eq!(
            opencode_credential_fingerprint(&db, true),
            Some(empty),
            "inactive keys do not trigger config rebuilds"
        );
        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active, time_updated)
             VALUES (?1, ?2, ?3, 1, 2)",
            rusqlite::params![
                "active",
                "opencode-go",
                r#"{"type":"key","key":"current-key"}"#
            ],
        )
        .unwrap();
        let active = opencode_credential_fingerprint(&db, true).unwrap();
        assert_ne!(active, empty, "active-key changes are observed");
    }

    /// B1 regression: the shared DB is watched ONLY through the bounded
    /// credential fingerprint. Session/message writes to that same DB must
    /// not reload; an active-key change must; kill-switched or unreadable
    /// DBs leave state unchanged.
    #[test]
    fn shared_db_session_writes_do_not_reload_but_credential_changes_do() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        let auth_json = dir.path().join("auth.json");
        std::fs::write(&auth_json, "{}").unwrap();
        let conn = ocserve_store::pragma::create_new(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE credential (
                id TEXT PRIMARY KEY,
                integration_id TEXT,
                value TEXT NOT NULL,
                active INTEGER,
                time_updated INTEGER
            );
             CREATE TABLE session (id TEXT PRIMARY KEY);
             CREATE TABLE message (id TEXT PRIMARY KEY);",
        )
        .unwrap();
        conn.execute("INSERT INTO session VALUES ('ses_x')", [])
            .unwrap();

        let st = AppState::new();
        {
            let mut w = st.watch.write();
            w.paths = vec![auth_json];
            w.opencode_auth_db = Some(db.clone());
            w.opencode_auth_enabled = true;
        }
        observe(&st);
        assert!(!changed(&st));

        conn.execute("INSERT INTO message VALUES ('msg_1')", [])
            .unwrap();
        conn.execute("INSERT INTO session VALUES ('ses_y')", [])
            .unwrap();
        assert!(
            !changed(&st),
            "session writes to the shared DB must not trigger a reload"
        );

        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active, time_updated)
             VALUES ('k1', 'opencode-go', ?1, 1, 1)",
            rusqlite::params![r#"{"type":"key","key":"key-one"}"#],
        )
        .unwrap();
        assert!(changed(&st), "an active-key change must trigger a reload");
        observe(&st);
        assert!(!changed(&st));

        {
            let mut w = st.watch.write();
            w.opencode_auth_enabled = false;
        }
        conn.execute(
            "UPDATE credential SET value = ?1 WHERE id = 'k1'",
            rusqlite::params![r#"{"type":"key","key":"key-two"}"#],
        )
        .unwrap();
        assert!(
            !changed(&st),
            "kill-switched credential changes must not trigger a reload"
        );

        {
            let mut w = st.watch.write();
            w.opencode_auth_enabled = true;
        }
        observe(&st);
        drop(conn);
        std::fs::write(&db, b"this is not a sqlite database").unwrap();
        assert!(
            !changed(&st),
            "an unreadable credential DB must leave watch state unchanged"
        );
    }
}
