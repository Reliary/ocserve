//! Runtime assembly: loads the user's opencode config/auth/models-cache and
//! derives every config-derived route payload (PLAN F1 wire surface).
//!
//! Contract facts derived from live upstream 1.18.31 + v1 source (2026-10-01):
//! - /config: raw opencode.json + plugin-registered agents (plugin part = M4;
//!   manifest uses keys_subset with raw-file keys until then)
//! - /config/providers: state.providers = auth.json order, then built-in
//!   `opencode`, then config-only entries; source = config > api > custom;
//!   models = cache models + config model overrides; key from auth.json
//! - /provider: cache order overlaid by state providers in place, config-only
//!   appended; default = priority-sort per provider; connected = state order
//!   filtered through the all[] list
//! - /agent: default_agent first, then name asc; native + config agents
//! - /command: built-in init/review first, then config commands
//!   (skills discovery separate, not in TUI hit-set)
//! - /experimental/console, /experimental/capabilities: static captures

use anyhow::{Context, Result, anyhow};
use ocserve_http::LlmRegistry;
use ocserve_store::foreign_credentials_enabled;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Priority list from v1 provider.ts sort() — determines default model choice.
const MODEL_PRIORITY: &[&str] = &["gpt-5", "claude-sonnet-4", "big-pickle", "gemini-3-pro"];

pub struct Runtime {
    /// Data dir (auth-overlay lives here) — kept so llm_registry layers the
    /// same auth as load_for (W5 read-precedence rule).
    pub data_dir: std::path::PathBuf,
    /// The merged document. A v2 config is normalized in place (canonical
    /// keys gain v1-shaped mirrors; the v2 keys stay), so every consumer sees
    /// one document. The served `/config` drops internal-only synthesized
    /// keys (`permissions` from legacy `tools`/`permission`) so a v1 config
    /// still satisfies the closed Config schema.
    pub config: Value,
    /// Parsed models catalog — read ONCE in load_for and reused by
    /// llm_registry (A1: the old re-read double-parsed the 5.3 MB file per
    /// reload and was the proven OOM-spike class, 2026-10-05 14:12 kill).
    pub catalog: Value,
    /// Default-agent-first order (GET /agent, v1 wire).
    pub agent: Vec<Value>,
    /// Declaration order: natives then config agents (GET /api/agent, v2 wire).
    pub api_agent: Vec<Value>,
    pub command: Vec<Value>,
    pub config_providers: Value,
    pub provider: Value,
    /// Active `key` credentials from OpenCode 2.x's shared database. Runtime
    /// only: these values never enter provider/model payloads.
    opencode_credentials: BTreeMap<String, String>,
    pub console: Value,
    pub capabilities: Value,
}

fn read_json(path: &Path) -> Result<Value> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))
}

/// JSON string escaping matching `JSON.stringify(s).slice(1, -1)` — the way
/// upstream splices a `{file:…}` payload into the raw config text before parse
/// (config/variable.ts:52).
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Upstream `ConfigVariable.substitute` (config/variable.ts:33-72): applied to
/// the RAW config text before parsing. `{env:NAME}` expands to the raw value
/// (upstream parity — not escaped); `{file:path}` reads a file relative to the
/// config's directory (`~/` expanded), trims it and JSON-escapes it. A missing
/// referenced file is an error (upstream's default `missing:"error"`); the
/// caller degrades to defaults loudly rather than server-defaults silently.
///
/// Issue #28: without this, a documented `"apiKey": "{env:VAR}"` reached the
/// provider as an empty Bearer token, because the token was stored verbatim
/// and no layer ever expanded it.
fn expand_config_vars(
    text: &str,
    base_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while let Some(rest) = text.get(i..) {
        let env_at = rest.find("{env:");
        let file_at = rest.find("{file:");
        let (at, is_env) = match (env_at, file_at) {
            (Some(e), Some(f)) if f < e => (f, false),
            (Some(e), _) => (e, true),
            (None, Some(f)) => (f, false),
            (None, None) => {
                out.push_str(rest);
                break;
            }
        };
        out.push_str(&rest[..at]);
        let start = i + at;
        let prefix = if is_env { 5 } else { 6 };
        let after = &text[start + prefix..];
        let Some(close) = after.find('}') else {
            out.push_str(&text[start..]);
            break;
        };
        let name = &after[..close];
        if is_env {
            out.push_str(&env(name).unwrap_or_default());
        } else {
            let mut raw = name.to_string();
            if let Some(tail) = raw.strip_prefix("~/") {
                let home = std::env::var("HOME").unwrap_or_default();
                raw = format!("{home}/{tail}");
            }
            let path = if Path::new(&raw).is_absolute() {
                std::path::PathBuf::from(&raw)
            } else {
                base_dir.join(&raw)
            };
            let content = std::fs::read_to_string(&path).map_err(|e| {
                format!(
                    "bad file reference \"{{file:{name}}}\": {} ({e})",
                    path.display()
                )
            })?;
            out.push_str(&json_escape(content.trim()));
        }
        i = start + prefix + close + 1;
    }
    Ok(out)
}

/// Global config read with upstream parity (config.ts: missing file → empty,
/// unreadable/corrupt → "using defaults" + continue). Found by CI 2026-10-08:
/// `serve` on a bare machine (no `~/.config/opencode/opencode.json`) died at
/// boot — a fresh install of the drop-in server must start with defaults, and
/// upstream treats both cases as defaults, never as fatal. Per-user errors
/// stay loud: the missing/corrupt file is logged with its path.
///
/// Production reads the full discovery stack through [`read_config_stack`];
/// this single-file probe is kept for the boot-contract tests.
#[cfg(test)]
fn read_global_config(path: &Path) -> Value {
    read_config_stack(&[path.to_path_buf()])
}

/// Read every config document in load order and merge it. Missing files are
/// skipped; an unreadable/corrupt file is logged and skipped (upstream "using
/// defaults" semantics), never fatal. `{env:}`/`{file:}` substitution runs
/// before the JSONC parse, exactly like the single-file path always did.
fn read_config_stack(paths: &[std::path::PathBuf]) -> Value {
    let mut acc = json!({});
    for path in paths {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                tracing::warn!("config unreadable ({}), skipping: {e}", path.display());
                continue;
            }
        };
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let text = match expand_config_vars(&raw, base, &|n| std::env::var(n).ok()) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("config {}: {e}; skipping", path.display());
                continue;
            }
        };
        let doc = match crate::config_compat::parse_document(&text) {
            Ok(doc) => doc,
            Err(e) => {
                tracing::warn!("config unreadable ({}), skipping: {e:#}", path.display());
                continue;
            }
        };
        crate::config_compat::merge_documents(&mut acc, doc);
    }
    acc
}

/// Layer the two explicit config channels upstream reads on top of the
/// file-derived config (config.ts: `OPENCODE_CONFIG` then
/// `OPENCODE_CONFIG_CONTENT`, the latter a final local-scope merge).
///
/// This is how launchers inject plugins: Paseo rewrites
/// `OPENCODE_CONFIG_CONTENT` with its bridge plugin tuple. Ignoring the
/// variable silently dropped the whole plugin surface (observed 2026-11-09).
/// The channels are explicit operator intent, so a malformed value is a loud
/// boot error (upstream dies on it too) rather than a silent ignore; a MISSING
/// `OPENCODE_CONFIG` file warns and contributes nothing (upstream's
/// readConfigFile returns undefined there).
///
/// Never logs the value — it carries launcher tokens.
fn layer_env_config(
    mut cfg: Value,
    config_path: Option<std::path::PathBuf>,
    content: Option<&str>,
    base_dir: &Path,
) -> Result<Value> {
    if let Some(path) = config_path {
        match std::fs::read_to_string(&path) {
            Ok(raw) => {
                let base = path.parent().unwrap_or(base_dir);
                let text = expand_config_vars(&raw, base, &|n| std::env::var(n).ok())
                    .map_err(|e| anyhow!("OPENCODE_CONFIG {}: {e}", path.display()))?;
                let v: Value = crate::config_compat::parse_document(&text)
                    .with_context(|| format!("parse OPENCODE_CONFIG {}", path.display()))?;
                if !v.is_object() {
                    anyhow::bail!("OPENCODE_CONFIG {}: expected a JSON object", path.display());
                }
                tracing::info!(
                    "loaded explicit config from OPENCODE_CONFIG ({})",
                    path.display()
                );
                merge_config_layer(&mut cfg, v);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(
                    "OPENCODE_CONFIG points at a missing file ({}) — ignored",
                    path.display()
                );
            }
            Err(e) => {
                return Err(anyhow!("read OPENCODE_CONFIG {}: {e}", path.display()));
            }
        }
    }
    if let Some(raw) = content.map(str::trim).filter(|s| !s.is_empty()) {
        let text = expand_config_vars(raw, base_dir, &|n| std::env::var(n).ok())
            .map_err(|e| anyhow!("OPENCODE_CONFIG_CONTENT: {e}"))?;
        let v: Value = crate::config_compat::parse_document(&text)
            .context("parse OPENCODE_CONFIG_CONTENT (invalid JSON; value is not logged)")?;
        if !v.is_object() {
            anyhow::bail!("OPENCODE_CONFIG_CONTENT: expected a JSON object");
        }
        tracing::info!(
            "loaded explicit config from OPENCODE_CONFIG_CONTENT ({} bytes)",
            raw.len()
        );
        merge_config_layer(&mut cfg, v);
    }
    Ok(cfg)
}

/// Merge one config layer over `base`.
///
/// `plugin` / `plugins` ACCUMULATE instead of replacing. Upstream rebuilds the
/// effective list as the deduped union of every layer's declarations
/// (`mergePluginOrigins` / v2 `external.ts`), so a launcher that injects its
/// bridge must not erase the plugins the user declared in `opencode.json`
/// (arrays still replace for every other key, matching `mergeDeep`).
fn merge_config_layer(base: &mut Value, patch: Value) {
    let mut previous: [(&str, Vec<Value>); 2] = [("plugin", Vec::new()), ("plugins", Vec::new())];
    for (key, slot) in previous.iter_mut() {
        if patch.get(*key).is_some_and(Value::is_array) {
            *slot = base
                .get(*key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
        }
    }
    ocserve_http::deep_merge(base, patch);
    for (key, prev) in previous {
        if prev.is_empty() {
            continue;
        }
        let next = base
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(obj) = base.as_object_mut() {
            obj.insert(
                key.to_string(),
                Value::Array(prev.into_iter().chain(next).collect()),
            );
        }
    }
}

/// models catalog read with upstream self-heal semantics (models-dev.ts
/// loadFromDisk): unreadable/corrupt → remove best-effort + treat missing
/// so the hourly refresh refetches. NEVER fails the caller — a broken cache
/// file must not fail boot (the old `read_json(cache)?` did exactly that,
/// where upstream deletes and refetches).
fn read_catalog(path: &Path) -> Value {
    read_catalog_with(path, read_json)
}

/// One parser, one self-heal. `parse` decides how much of the file survives:
/// fully (upstream shape) or scoped to the providers this server can actually
/// use (`read_scoped_catalog`).
fn read_catalog_with(path: &Path, parse: impl FnOnce(&Path) -> Result<Value>) -> Value {
    if !path.exists() {
        return json!({});
    }
    match parse(path) {
        Ok(v) => v,
        Err(e) => {
            // Upstream parity (models-dev.ts): remove the corrupt CACHE so the
            // refresh refetches. Never remove a file we did not write — with
            // `OPENCODE_MODELS_PATH` set the operator pinned it, and deleting
            // it loses their catalog with no refetch path when fetching is
            // disabled (PR #62 review).
            if crate::models_dev::is_operator_pinned(path) {
                tracing::warn!(
                    "models catalog unreadable ({e:#}) — keeping the operator-pinned file"
                );
            } else {
                tracing::warn!(
                    "models catalog unreadable ({e:#}) — removing for refetch (models-dev parity)"
                );
                if let Err(de) = std::fs::remove_file(path) {
                    tracing::warn!("models catalog removal failed: {de:#}");
                }
            }
            json!({})
        }
    }
}

/// `OCSERVE_MODEL_CATALOG=all` restores the full models.dev catalog (upstream
/// `/provider.all` shape). The default, `configured`, drops providers that are
/// neither configured, authenticated, credentialed nor env-enabled BEFORE they
/// are parsed into the retained catalog: the catalog and its expanded wire
/// payloads dominate idle RSS, and a provider without a key cannot serve a
/// model anyway.
/// `all` (or a truthy-disabling alias) restores the full catalog. The aliases
/// are kept for operator convenience and are named in the env contract so the
/// documented and accepted value sets agree.
fn catalog_scope_all() -> bool {
    matches!(
        std::env::var("OCSERVE_MODEL_CATALOG")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "all" | "full" | "off" | "0" | "false" | "no"
    )
}

/// Provider IDs worth keeping when the catalog is scoped: config `provider`,
/// auth entries, active credential-table keys, provider IDs named by a model
/// pin (`model` and `agent.<id>.model`), and the built-in `opencode` tier
/// (upstream's custom loader autoloads it). Providers whose catalog `env`
/// names a set variable are kept during the parse itself.
fn catalog_keep_set(
    cfg: &Value,
    auth: &Value,
    data_dir: &Path,
) -> std::collections::HashSet<String> {
    let mut keep: std::collections::HashSet<String> = std::collections::HashSet::new();
    keep.insert("opencode".to_string());
    if let Some(p) = cfg.get("provider").and_then(Value::as_object) {
        keep.extend(p.keys().cloned());
    }
    if let Some(a) = auth.as_object() {
        keep.extend(a.keys().cloned());
    }
    keep.extend(credential_keys(data_dir).into_keys());
    let mut pin = |m: Option<&str>| {
        if let Some((pid, _)) = m.and_then(|m| m.split_once('/')) {
            keep.insert(pid.to_string());
        }
    };
    pin(cfg.get("model").and_then(Value::as_str));
    if let Some(agents) = cfg.get("agent").and_then(Value::as_object) {
        for agent in agents.values() {
            pin(agent.get("model").and_then(Value::as_str));
        }
    }
    keep
}

/// One provider's metadata. Used for providers whose model bodies are NOT
/// retained: serde skips the (large) `models` value with `IgnoredAny` instead
/// of materializing it, so a dropped provider costs a few bytes, not its
/// 382-model `Value`.
///
/// TOLERANCE CONTRACT (review of PR #62): a stub parse must never be stricter
/// than the full `Value` parse it replaces. The old version typed `env` as
/// `Vec<String>`, so ONE provider anywhere in the file with `"env": null`,
/// an object, or a non-string element aborted the WHOLE document — and the
/// self-heal then deleted the shared catalog (including an operator's
/// `OPENCODE_MODELS_PATH` file). Every field now accepts any JSON and
/// degrades to "absent" instead of failing. `provider_meta_tolerance_matches_
/// full_parse` pins this matrix.
#[derive(serde::Deserialize)]
struct ProviderMeta {
    #[serde(default, deserialize_with = "lenient_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "lenient_string_list")]
    env: Vec<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    npm: Option<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    api: Option<String>,
}

/// Accept a string; any other JSON type is "absent" (the full parse would
/// have carried it through as an untyped `Value`, so nothing downstream of a
/// stub depends on it being a string).
fn lenient_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    use serde::Deserialize as _;
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::String(s) => Some(s),
        _ => None,
    })
}

/// Accept an array of strings; a non-array is empty and non-string elements
/// are dropped. The env pass only asks "is any of these set?", so a junk
/// element cannot change a decision a full parse would have made.
fn lenient_string_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    use serde::Deserialize as _;
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::Array(a) => a
            .into_iter()
            .filter_map(|x| match x {
                serde_json::Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

impl ProviderMeta {
    fn into_stub(self) -> Value {
        json!({
            "name": self.name,
            "env": self.env,
            "npm": self.npm,
            "api": self.api,
            "models": {},
        })
    }
}

/// First pass: which providers would upstream connect from the environment?
/// Unknown fields (the whole model map) are skipped, so this pass allocates
/// only the provider's `env` array.
fn read_env_enabled_providers(path: &Path) -> Result<std::collections::HashSet<String>> {
    use serde::Deserializer;
    use serde::de::{MapAccess, Visitor};
    use std::fmt;

    struct EnvVisitor;
    impl<'de> Visitor<'de> for EnvVisitor {
        type Value = std::collections::HashSet<String>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a models.dev provider catalog object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = std::collections::HashSet::new();
            while let Some((id, probe)) = map.next_entry::<String, ProviderMeta>()? {
                if probe.env.iter().any(|name| env_var_set(name)) {
                    out.insert(id);
                }
            }
            Ok(out)
        }
    }

    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut de = serde_json::Deserializer::from_reader(std::io::BufReader::new(file));
    de.deserialize_map(EnvVisitor)
        .with_context(|| format!("parse {}", path.display()))
}

/// Parse the catalog, retaining full model bodies only for wanted providers.
/// Everything else becomes a metadata stub; its model value is skipped, never
/// built, so the parse cannot leave a transient 382-model allocation behind
/// (glibc keeps freed arenas, so "parse then drop" is not a memory saving).
fn read_scoped_catalog(path: &Path, keep: &std::collections::HashSet<String>) -> Result<Value> {
    use serde::Deserializer;
    use serde::de::{MapAccess, Visitor};
    use std::fmt;

    let mut keep = keep.clone();
    keep.extend(read_env_enabled_providers(path)?);

    struct Keep<'a>(&'a std::collections::HashSet<String>);
    impl<'de> Visitor<'de> for Keep<'_> {
        type Value = serde_json::Map<String, Value>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a models.dev provider catalog object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = serde_json::Map::new();
            while let Some(id) = map.next_key::<String>()? {
                if self.0.contains(&id) {
                    out.insert(id, map.next_value::<Value>()?);
                } else {
                    out.insert(id, map.next_value::<ProviderMeta>()?.into_stub());
                }
            }
            Ok(out)
        }
    }

    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut de = serde_json::Deserializer::from_reader(std::io::BufReader::new(file));
    let map = de
        .deserialize_map(Keep(&keep))
        .with_context(|| format!("parse {}", path.display()))?;
    Ok(Value::Object(map))
}

/// Upstream's env loader connects a provider when any variable in its catalog
/// `env` array is set. Keep those providers even without config/auth so env
/// keys keep working exactly as they do with the full catalog.
fn env_var_set(name: &str) -> bool {
    std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false)
}

/// The single entry point the runtime uses: full catalog when the operator
/// asked for it, otherwise the configured-provider scope.
fn load_catalog(path: &Path, cfg: &Value, auth: &Value, data_dir: &Path) -> Value {
    if catalog_scope_all() {
        return read_catalog(path);
    }
    let keep = catalog_keep_set(cfg, auth, data_dir);
    scope_with_fallback(path, &keep, read_scoped_catalog)
}

/// Scoping is an OPTIMIZATION, never a stricter contract than the tolerant
/// full parse. If the scoped pass cannot read the file, fall back so a catalog
/// oddity degrades memory, not availability (PR #62 review: the scoped stub
/// used to abort the whole document, and the self-heal then deleted the file).
///
/// The parser is a parameter so the fallback is TESTABLE: with the tolerant
/// stub no real catalog reaches this path, and untested defensive code rots.
fn scope_with_fallback(
    path: &Path,
    keep: &std::collections::HashSet<String>,
    scoped: impl FnOnce(&Path, &std::collections::HashSet<String>) -> Result<Value>,
) -> Value {
    match scoped(path, keep) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("scoped catalog parse failed ({e:#}) — falling back to the full parse");
            ocserve_metrics::counter("ocserve_catalog_scope_fallback_total", 1);
            read_catalog(path)
        }
    }
}

/// Layered auth: legacy auth.json with ocserve's auth-overlay merged over it
/// (W5 read-precedence: overlay wins; ocserve NEVER writes the legacy file).
/// load_for AND llm_registry read auth through this — one layering rule, so
/// keys added via PUT /auth reach actual prompts, not just the display routes
/// (was a real gap: registry read legacy-only).
fn load_auth(data_dir: &Path) -> Result<Value> {
    load_auth_with(data_dir, None)
}

/// `legacy_home` is a TEST SEAM: when set, the legacy `auth.json` is read from
/// `<legacy_home>/auth.json` instead of `$HOME/.local/share/opencode/auth.json`,
/// so a loader test cannot read the developer's real credentials. Production
/// passes `None` and keeps the documented path.
fn load_auth_with(data_dir: &Path, legacy_home: Option<&Path>) -> Result<Value> {
    if let Some(home) = legacy_home {
        return load_auth_from_path(&home.join("auth.json"), data_dir);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(std::path::PathBuf::from);
    load_auth_for(Path::new(&home), xdg_data_home.as_deref(), data_dir)
}

fn load_auth_for(home: &Path, xdg_data_home: Option<&Path>, data_dir: &Path) -> Result<Value> {
    let auth_path =
        ocserve_store::platform::opencode_data_dir_for(home, xdg_data_home).join("auth.json");
    load_auth_from_path(&auth_path, data_dir)
}

fn load_auth_from_path(auth_path: &Path, data_dir: &Path) -> Result<Value> {
    let auth = if auth_path.exists() {
        read_json(auth_path)?
    } else {
        json!({})
    };
    let overlay_path = data_dir.join("auth-overlay.json");
    if overlay_path.exists() {
        let overlay = read_json(&overlay_path)?;
        Ok(layer_auth(auth, overlay))
    } else {
        Ok(auth)
    }
}

/// OpenCode 2.x keeps current credentials in this shared SQLite database.
/// `home` is explicit; `XDG_DATA_HOME` comes from the process environment.
/// Tests that need a fully deterministic path use `opencode_auth_db_path_for`.
pub fn opencode_auth_db_path(home: &Path) -> std::path::PathBuf {
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(std::path::PathBuf::from);
    opencode_auth_db_path_for(home, xdg_data_home.as_deref())
}

pub fn opencode_auth_db_path_for(home: &Path, xdg_data_home: Option<&Path>) -> std::path::PathBuf {
    ocserve_store::platform::opencode_data_dir_for(home, xdg_data_home).join("opencode.db")
}

fn read_opencode_credentials(db: &Path, enabled: bool) -> BTreeMap<String, String> {
    if !enabled {
        return BTreeMap::new();
    }
    match ocserve_store::opencode_credential_keys(db) {
        ocserve_store::ForeignCredentialRead::Absent => {
            ocserve_metrics::labeled_counter(
                "ocserve_foreign_auth_read_total",
                "result=\"absent\"",
                1,
            );
            BTreeMap::new()
        }
        ocserve_store::ForeignCredentialRead::Unreadable(e) => {
            ocserve_metrics::labeled_counter(
                "ocserve_foreign_auth_read_total",
                "result=\"unreadable\"",
                1,
            );
            tracing::warn!("OpenCode credential database unreadable; active keys unavailable: {e}");
            BTreeMap::new()
        }
        ocserve_store::ForeignCredentialRead::Keys(keys) => {
            ocserve_metrics::labeled_counter("ocserve_foreign_auth_read_total", "result=\"ok\"", 1);
            keys
        }
    }
}

/// The auth-related GENERIC watch inputs (legacy auth.json, own overlay),
/// pure over explicit paths so tests can pin XDG precedence without touching
/// process env. The foreign credential DB is deliberately NOT here: it is a
/// growing shared SQLite file whose session writes would content-hash the
/// whole DB and reload on every OpenCode write. It is watched only through
/// the bounded key fingerprint (`watch.opencode_auth_db`).
fn auth_watch_paths(
    home: &Path,
    xdg_data_home: Option<&Path>,
    data_dir: &Path,
) -> Vec<std::path::PathBuf> {
    vec![
        ocserve_store::platform::opencode_data_dir_for(home, xdg_data_home).join("auth.json"),
        data_dir.join("auth-overlay.json"),
    ]
}

fn configured_provider_map(cfg: &Value) -> Option<&serde_json::Map<String, Value>> {
    cfg.get("providers")
        .and_then(Value::as_object)
        .or_else(|| cfg.get("provider").and_then(Value::as_object))
}

/// Pure layering rule (unit-tested): overlay patches OVER legacy — overlay
/// wins on scalars, legacy-only entries survive (deep_merge semantics).
fn layer_auth(mut legacy: Value, overlay: Value) -> Value {
    ocserve_http::deep_merge(&mut legacy, overlay);
    legacy
}

/// File-backed inputs Runtime reads (load_for + llm_registry) — the hot-reload
/// watch set (H1). OpenCode's shared SQLite credential DB is polled separately
/// through a bounded key-only snapshot; never content-hash that growing DB.
pub fn watch_paths(data_dir: &Path) -> Vec<std::path::PathBuf> {
    // OPENCODE_CONFIG is a real read input now; a changed file must reload.
    // OPENCODE_CONFIG_CONTENT is process env, not a file — restart to change.
    let explicit = std::env::var_os("OPENCODE_CONFIG")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from);
    let home = std::env::var("HOME").unwrap_or_default();
    let config_dir = ocserve_store::platform::opencode_config_dir()
        .unwrap_or_else(|| Path::new(&home).join(".config/opencode"));
    watch_paths_with(data_dir, explicit, config_dir)
}

/// Env-free variant so the watch-set test never depends on the ambient shell.
fn watch_paths_with(
    data_dir: &Path,
    opencode_config: Option<std::path::PathBuf>,
    config_dir: std::path::PathBuf,
) -> Vec<std::path::PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let h = Path::new(&home);
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME").map(std::path::PathBuf::from);
    // Every file the loader reads must reload on change: both global names plus
    // the project tree (v2 discovery).
    let mut paths = crate::config_compat::global_config_paths(&config_dir).to_vec();
    let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").into());
    if !crate::config_compat::project_config_disabled() {
        paths.extend(crate::config_compat::project_config_paths(&cwd));
    }
    paths.extend([
        h.join(".config/ocserve/config.json"),
        // K-MODELS: the catalog ocserve READS (source-aware + fixture flag)
        crate::models_dev::read_path(),
        h.join(".local/state/opencode/model.json"),
    ]);
    paths.extend(auth_watch_paths(h, xdg_data_home.as_deref(), data_dir));
    if let Some(p) = opencode_config {
        paths.push(p);
    }
    paths
}

use std::path::Path;

/// Priority-sort replicating v1 provider.ts `sort()` (multi-pass stable):
/// id desc → "latest" asc → priority-index desc.
pub fn default_model(models: &BTreeMap<String, Value>) -> Option<String> {
    let mut ids: Vec<&String> = models.keys().collect();
    ids.sort(); // base order for stable passes
    ids.sort_by(|a, b| b.as_str().cmp(a.as_str())); // id desc
    ids.sort_by_key(|id| if id.contains("latest") { 0 } else { 1 }); // latest asc
    ids.sort_by_key(|id| {
        // earlier priority list item = higher rank → negate for ascending sort
        -(MODEL_PRIORITY
            .iter()
            .position(|p| id.contains(p))
            .unwrap_or(0) as i64)
    });
    ids.first().map(|s| (*s).clone())
}

fn model_map(v: &Value) -> BTreeMap<String, Value> {
    v.as_object()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// Transform a models.dev cache model entry into the served wire shape
/// (verified against live /provider output for deepinfra/tencent-Hy3).
fn transform_cache_model(pid: &str, npm: &str, mid: &str, m: &Value) -> Value {
    let modal = |side: &str, kind: &str| -> bool {
        m.pointer(&format!("/modalities/{}/{kind}", side))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().any(|x| x.as_str() == Some(side_kind(kind))))
            .unwrap_or(false)
    };
    let _ = modal;
    let has = |path: &str, kind: &str| -> bool {
        m.pointer(path)
            .and_then(|v| v.as_array())
            .map(|a| a.iter().any(|x| x.as_str() == Some(kind)))
            .unwrap_or(false)
    };
    let input = |k: &str| has("/modalities/input", k);
    let output = |k: &str| has("/modalities/output", k);
    // cost: cache_read → cache.read, cache_write → cache.write; tiers get the
    // same shape (verified against live /provider ByteDance/Seed-2.0-code).
    let cost_obj = |m: &Value| -> Value {
        let mut c = json!({
            "input": m.pointer("/cost/input").cloned().unwrap_or(Value::Null),
            "output": m.pointer("/cost/output").cloned().unwrap_or(Value::Null),
            "cache": {
                "read": m.pointer("/cost/cache_read").cloned().unwrap_or(json!(0)),
                "write": m.pointer("/cost/cache_write").cloned().unwrap_or(json!(0)),
            },
        });
        if let Some(tiers) = m.pointer("/cost/tiers").and_then(|t| t.as_array()) {
            let wire_tiers: Vec<Value> = tiers
                .iter()
                .map(|t| {
                    json!({
                        "input": t.get("input").cloned().unwrap_or(Value::Null),
                        "output": t.get("output").cloned().unwrap_or(Value::Null),
                        "cache": {
                            "read": t.pointer("/cache_read").cloned().unwrap_or(json!(0)),
                            "write": t.pointer("/cache_write").cloned().unwrap_or(json!(0)),
                        },
                        "tier": t.get("tier").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect();
            c["tiers"] = Value::Array(wire_tiers);
        }
        c
    };
    json!({
        "id": mid,
        "providerID": pid,
        "api": {"id": mid, "url": "", "npm": npm},
        "name": m.get("name").and_then(|v| v.as_str()).unwrap_or(mid),
        "family": m.get("family").cloned().unwrap_or(Value::Null),
        "capabilities": {
            "temperature": m.get("temperature").and_then(|v| v.as_bool()).unwrap_or(false),
            "reasoning": m.get("reasoning").and_then(|v| v.as_bool()).unwrap_or(false),
            "attachment": m.get("attachment").and_then(|v| v.as_bool()).unwrap_or(false),
            "toolcall": m.get("tool_call").and_then(|v| v.as_bool()).unwrap_or(false),
            "input": {"text": input("text"), "audio": input("audio"), "image": input("image"), "video": input("video"), "pdf": input("pdf")},
            "output": {"text": output("text"), "audio": output("audio"), "image": output("image"), "video": output("video"), "pdf": output("pdf")},
            // v1 provider.ts:1359: object | bool | false (cache stores object/bool)
            "interleaved": m.get("interleaved").cloned().unwrap_or(json!(false)),
        },
        "cost": cost_obj(m),
        "limit": m.get("limit").cloned().unwrap_or(json!({})),
        "status": m.get("status").and_then(|v| v.as_str()).unwrap_or("active"),
        "options": m.get("options").cloned().unwrap_or(json!({})),
        "headers": m.get("headers").cloned().unwrap_or(json!({})),
        "release_date": m.get("release_date").cloned().unwrap_or(Value::Null),
        "variants": effort_variants(m),
    })
}

/// variants from reasoning_options[{type:"effort", values:[...]}] →
/// {value: {reasoningEffort: value}} (verified vs live ByteDance/Seed-2.0-code).
fn effort_variants(m: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(opts) = m.get("reasoning_options").and_then(|v| v.as_array()) {
        for opt in opts {
            if opt.get("type").and_then(|v| v.as_str()) == Some("effort")
                && let Some(values) = opt.get("values").and_then(|v| v.as_array())
            {
                for val in values {
                    if let Some(v) = val.as_str() {
                        out.insert(v.to_string(), json!({"reasoningEffort": v}));
                    }
                }
            }
        }
    }
    Value::Object(out)
}

fn side_kind(kind: &str) -> &str {
    kind
}

/// Transform a config-defined model block (different shape: {limit,name,...}).
fn transform_config_model(pid: &str, mid: &str, m: &Value) -> Value {
    // Freeze always emits `limit.context`+`limit.output` (provider.ts:1609
    // defaults both to 0); the v1 spec marks them required. `input` is
    // OPTIONAL and omitted when absent (freeze live shape: {context,output}).
    // Carrying the raw config block verbatim left `{}` for models with no
    // limit → spec violation (caught by P4 on the live config, 2026-10-09);
    // always-emitting `input: null` then diverged from freeze (pair, same day).
    let src = m.get("limit");
    let mut limit = json!({
        "context": src.and_then(|l| l.get("context")).cloned().unwrap_or(json!(0)),
        "output": src.and_then(|l| l.get("output")).cloned().unwrap_or(json!(0)),
    });
    if let Some(input) = src.and_then(|l| l.get("input")) {
        limit["input"] = input.clone();
    }
    json!({
        "id": mid,
        "providerID": pid,
        "api": {"id": mid, "url": "", "npm": m.get("npm").and_then(|v| v.as_str()).unwrap_or("")},
        "name": m.get("name").and_then(|v| v.as_str()).unwrap_or(mid),
        "family": m.get("family").cloned().unwrap_or(Value::Null),
        "capabilities": {
            "temperature": m.get("temperature").and_then(|v| v.as_bool()).unwrap_or(true),
            "reasoning": m.get("reasoning").and_then(|v| v.as_bool()).unwrap_or(false),
            "attachment": m.get("attachment").and_then(|v| v.as_bool()).unwrap_or(false),
            "toolcall": m.get("tool_call").and_then(|v| v.as_bool()).unwrap_or(false),
            "input": {
                "text": m.pointer("/modalities/input").and_then(|v| v.as_array())
                    .map(|a| a.iter().any(|x| x.as_str()==Some("text"))).unwrap_or(true),
                "audio": m.pointer("/modalities/input").and_then(|v| v.as_array())
                    .map(|a| a.iter().any(|x| x.as_str()==Some("audio"))).unwrap_or(false),
                "image": m.pointer("/modalities/input").and_then(|v| v.as_array())
                    .map(|a| a.iter().any(|x| x.as_str()==Some("image"))).unwrap_or(false),
                "video": m.pointer("/modalities/input").and_then(|v| v.as_array())
                    .map(|a| a.iter().any(|x| x.as_str()==Some("video"))).unwrap_or(false),
                "pdf": m.pointer("/modalities/input").and_then(|v| v.as_array())
                    .map(|a| a.iter().any(|x| x.as_str()==Some("pdf"))).unwrap_or(false),
            },
            "output": {"text": true, "audio": false, "image": false, "video": false, "pdf": false},
            "interleaved": m.get("interleaved").cloned().unwrap_or(json!(false)),
        },
        "cost": {
            "input": m.pointer("/cost/input").cloned().unwrap_or(Value::Null),
            "output": m.pointer("/cost/output").cloned().unwrap_or(Value::Null),
            "cache": {"read": m.pointer("/cost/cache_read").cloned().unwrap_or(json!(0)), "write": json!(0)},
        },
        "limit": limit,
        "status": "active",
        "options": m.get("options").cloned().unwrap_or(json!({})),
        "headers": m.get("headers").cloned().unwrap_or(json!({})),
        "release_date": m.get("release_date").cloned().unwrap_or(Value::Null),
        "variants": m.get("variants").cloned().unwrap_or(json!({})),
    })
}

fn sort_json_keys(m: &serde_json::Map<String, Value>) -> BTreeMap<String, Value> {
    m.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Flatten Permission.fromConfig: string → single rule; object → per-pattern rules.
pub fn perm_from_config(cfg: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    // v2 canonical ruleset (`permissions` / an agent's `permissions`): already
    // in the internal {permission, pattern, action} shape, so pass through.
    if let Some(items) = cfg.as_array() {
        out.extend(items.iter().filter_map(|item| {
            let obj = item.as_object()?;
            let permission = match obj.get("permission").and_then(Value::as_str) {
                Some(p) => p,
                // Raw v2 rule: `action` is the permission and must be folded
                // onto the internal vocabulary (shell→bash, subagent→task).
                None => crate::config_compat::internal_action(
                    obj.get("action").and_then(Value::as_str)?,
                ),
            };
            let pattern = obj
                .get("pattern")
                .or_else(|| obj.get("resource"))
                .and_then(Value::as_str)
                .unwrap_or("*");
            let action = obj
                .get("action")
                .or_else(|| obj.get("effect"))
                .and_then(Value::as_str)?;
            // A normalized rule's `action` is the effect; a raw v2 rule's
            // `action` is the permission. Distinguish by the presence of the
            // internal `permission` key.
            let effect = if obj.contains_key("permission") {
                action
            } else {
                obj.get("effect").and_then(Value::as_str)?
            };
            Some(json!({
                "permission": permission,
                "pattern": pattern,
                "action": effect,
            }))
        }));
        return out;
    }
    let Some(obj) = cfg.as_object() else {
        return out;
    };
    for (key, value) in obj {
        match value {
            Value::String(action) => out.push(json!({
                "permission": key, "pattern": "*", "action": action
            })),
            Value::Object(pats) => {
                for (pat, action) in pats {
                    out.push(json!({
                        "permission": key,
                        "pattern": expand_pattern(pat),
                        "action": action
                    }));
                }
            }
            _ => {}
        }
    }
    out
}

fn expand_pattern(p: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    if p == "~" {
        return home;
    }
    if let Some(rest) = p.strip_prefix("$HOME/") {
        return format!("{home}/{rest}");
    }
    if let Some(rest) = p.strip_prefix("$HOME") {
        return format!("{home}{rest}");
    }
    p.to_string()
}

/// Effective default model: state `recent[]` then `favorite[]` entries,
/// but ONLY ones whose provider has an endpoint (registry-built map).
/// Endpoint-less state picks made every model-less prompt return 400
/// "no endpoint configured for provider …" and poisoned the currentModel
/// route the app echoes back (live repro 2026-10-04: state recent[0] =
/// opencode/big-pickle with no `opencode` endpoint in the registry).
/// Endpoint-ful but UNCATHALOGUED picks fail later at the provider (the
/// first fix landed on openrouter/stealth/ox-alpha — known-dead model, W6
/// warned in the same boot), so candidates must ALSO be in the catalog.
/// Deterministic final fallback: lexicographically-first endpoint + its
/// first catalog model (was HashMap iteration order — nondeterministic).
pub(crate) fn pick_default_model(
    state: &Value,
    cfg: &Value,
    config_providers: &Value,
    endpoints: &std::collections::HashMap<String, (String, String)>,
) -> (String, String) {
    let mut candidates: Vec<(String, String)> = Vec::new();
    for pointer in ["/recent", "/favorite"] {
        if let Some(arr) = state.pointer(pointer).and_then(|v| v.as_array()) {
            for m in arr {
                let p = m.get("providerID").and_then(|v| v.as_str()).unwrap_or("");
                let mid = m.get("modelID").and_then(|v| v.as_str()).unwrap_or("");
                if !p.is_empty() && !mid.is_empty() {
                    candidates.push((p.to_string(), mid.to_string()));
                }
            }
        }
    }
    if let Some(hit) = candidates.iter().find(|(p, m)| {
        endpoints.contains_key(p)
            && catalog_contains(config_providers, cfg, p, m)
            && !catalog_model_deprecated(config_providers, p, m)
    }) {
        return hit.clone();
    }
    let Some(pid) = endpoints.keys().min() else {
        return (String::new(), String::new());
    };
    let model = first_catalog_model(config_providers, cfg, pid);
    (pid.clone(), model)
}

/// B2 (K-MODEL-STATE): opencode public-tier endpoint — freeze
/// provider.ts:185-240. Key precedence: env OPENCODE_API_KEY → config
/// options.apiKey → auth.json key → **literal "public" (keyless)**.
/// Base URL = the models-cache `api` field (models.dev:
/// https://opencode.ai/zen/v1).
///
/// The 2026-10-04 "public tier is dead" verdict was WRONG — our probe was
/// malformed (missing composite UA + tools array). Proven 2026-10-05 by
/// `bench/zen-probe` (FINDINGS: P5 = exact ocserve wire completes 200;
/// P7 = same minus UA fails; P6 = no tools fails; P8 = tools+none passes).
/// Keyless now installs with `Bearer public`; `OCSERVE_ZEN_KEYLESS=0`
/// restores the pre-port behavior (no keyless endpoint → deepseek default).
pub(crate) fn opencode_public_endpoint(
    cfg: &Value,
    auth: &Value,
    cache: &Value,
) -> Option<(String, String)> {
    let keyless = !matches!(std::env::var("OCSERVE_ZEN_KEYLESS").as_deref(), Ok("0"));
    opencode_public_endpoint_inner(cfg, auth, cache, keyless)
}

/// Pure core (no env — unit tests pass the kill-switch state directly so
/// parallel tests never race on process env).
pub(crate) fn opencode_public_endpoint_inner(
    cfg: &Value,
    auth: &Value,
    cache: &Value,
    keyless_enabled: bool,
) -> Option<(String, String)> {
    let key = std::env::var("OPENCODE_API_KEY")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| {
            cfg.pointer("/provider/opencode/options/apiKey")
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .map(String::from)
        })
        .or_else(|| {
            auth.pointer("/opencode/key")
                .and_then(|v| v.as_str())
                .filter(|v| !v.is_empty())
                .map(String::from)
        });
    let base = cache
        .pointer("/opencode/api")
        .and_then(|v| v.as_str())
        .map(String::from)?;
    match key {
        Some(k) => Some((base, k)),
        // keyless free tier: discriminator headers ride in ocserve-llm
        // (composite UA) and ocserve-core (tools array) — FINDINGS P5/P8.
        None if keyless_enabled => Some((base, "public".to_string())),
        None => None,
    }
}

/// B2 (freeze provider.ts:196-201): keyless opencode keeps ONLY free
/// models — paid ones would 401 with the public key.
pub(crate) fn apply_public_tier_filter(
    pid: &str,
    has_key: bool,
    models: &mut BTreeMap<String, Value>,
) {
    if pid == "opencode" && !has_key {
        models.retain(|_, m| {
            m.get("cost")
                .and_then(|c| c.get("input"))
                .and_then(|v| v.as_u64())
                == Some(0)
        });
    }
}

/// True when the provider's served model entry is marked `deprecated`.
/// Reads the same `config_providers.providers` list the route serves, so the
/// default can never pick a model the picker no longer offers.
fn catalog_model_deprecated(config_providers: &Value, pid: &str, mid: &str) -> bool {
    config_providers
        .pointer("/providers")
        .and_then(|v| v.as_array())
        .and_then(|list| {
            list.iter()
                .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(pid))
        })
        .and_then(|e| e.pointer(&format!("/models/{mid}/status")))
        .and_then(|v| v.as_str())
        == Some("deprecated")
}

/// Provider catalog membership (W6's `known` rule, factored shared):
/// `config_providers.providers` LIST of {id, models} (cache-derived) OR the
/// config-file dict `provider.<pid>.models` — both consulted (W6 finding).
pub(crate) fn catalog_contains(
    config_providers: &Value,
    cfg: &Value,
    pid: &str,
    mid: &str,
) -> bool {
    if let Some(list) = config_providers
        .pointer("/providers")
        .and_then(|v| v.as_array())
        && let Some(entry) = list
            .iter()
            .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(pid))
        && let Some(models) = entry.get("models")
    {
        let in_models = models.as_object().is_some_and(|o| o.contains_key(mid))
            || models.as_array().is_some_and(|a| {
                a.iter().any(|m| {
                    m.as_str() == Some(mid) || m.get("id").and_then(|v| v.as_str()) == Some(mid)
                })
            });
        if in_models {
            return true;
        }
    }
    cfg.pointer(&format!("/provider/{pid}/models"))
        .and_then(|v| v.as_object())
        .is_some_and(|o| o.contains_key(mid))
}

/// First catalog model for a provider (config order, deterministic):
/// cache-derived providers list first, then the config-file dict.
pub(crate) fn first_catalog_model(config_providers: &Value, cfg: &Value, pid: &str) -> String {
    if let Some(list) = config_providers
        .pointer("/providers")
        .and_then(|v| v.as_array())
        && let Some(entry) = list
            .iter()
            .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(pid))
    {
        if let Some(o) = entry.pointer("/models").and_then(|v| v.as_object())
            && let Some(k) = o.keys().next()
        {
            return k.clone();
        }
        if let Some(a) = entry.pointer("/models").and_then(|v| v.as_array())
            && let Some(first) = a.first()
        {
            return first
                .as_str()
                .map(String::from)
                .or_else(|| first.get("id").and_then(|v| v.as_str()).map(String::from))
                .unwrap_or_default();
        }
    }
    cfg.pointer(&format!("/provider/{pid}/models"))
        .and_then(|v| v.as_object())
        .and_then(|o| o.keys().next())
        .cloned()
        .unwrap_or_default()
}

/// Active key credentials from OUR `credential` table (issue #28). Values
/// follow the 2.x tagged union (`{"type":"key","key":...}`); OAuth entries and
/// unparseable values are skipped. Fail-soft: the registry must build even if
/// the database is locked/absent (fresh install before first write).
fn credential_keys(data_dir: &Path) -> std::collections::HashMap<String, String> {
    let db = ocserve_store::writer::db_path(data_dir);
    if !db.exists() {
        return std::collections::HashMap::new();
    }
    match ocserve_store::credential_list(&db) {
        Ok(list) => list
            .into_iter()
            .filter(|c| c.active)
            .filter_map(|c| {
                let integration = c.integration_id.clone()?;
                let v: Value = serde_json::from_str(&c.value).ok()?;
                if v.get("type").and_then(|t| t.as_str()) == Some("oauth") {
                    return None;
                }
                let key = v.get("key").and_then(|k| k.as_str())?;
                (!key.is_empty()).then(|| (integration, key.to_string()))
            })
            .collect(),
        Err(e) => {
            tracing::warn!("credential store unreadable ({e:#}) — not used as an auth source");
            std::collections::HashMap::new()
        }
    }
}

impl Runtime {
    /// CONSUMING variant for the reload path: a live OOM was measured at
    /// three reloads (clone-all payloads() + mimalloc retention ratcheted
    /// 470→665→749MB then the cap killed dispose) — the reloader moves the
    /// fields instead of duplicating the whole payload set every call.
    pub fn into_payloads(self) -> ocserve_http::Payloads {
        // Publish `config.shell` for the bash tool. This is the single choke
        // point every payload build passes through (boot, file reload, plugin
        // `config` hook derive), so a hot-edited shell is visible to the very
        // next command — upstream reads it at spawn time and does not cache.
        // Without this the tool rendered the description for `$SHELL` and then
        // executed `/bin/sh`, so a command the model was told would work could
        // not find `cargo` (measured 2026-10-27).
        ocserve_store::platform::set_config_shell(
            self.config
                .get("shell")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        );
        let compaction = self
            .config
            .pointer("/compaction")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        ocserve_http::Payloads {
            config: self.config,
            agent: self.agent,
            api_agent: self.api_agent,
            command: self.command,
            config_providers: self.config_providers,
            provider: self.provider,
            console: self.console,
            capabilities: self.capabilities,
            compaction,
            // the once-parsed catalog moves with the payload set (v2 metadata
            // routes read it; re-parsing per request was 100 ms CPU + ~25 MB
            // retention — see Payloads::catalog).
            catalog: std::sync::Arc::new(self.catalog),
        }
    }

    /// data_dir-aware load (W5): the auth OVERLAY ocserve writes lives there
    /// and layers over the read-only legacy auth.json. (Boot + reloader both
    /// call this — there is deliberately no env-default variant.)
    pub fn load_for(data_dir: &std::path::Path) -> Result<Self> {
        // Explicit channels (upstream order): OPENCODE_CONFIG then
        // OPENCODE_CONFIG_CONTENT. A launcher that injects its plugin config
        // this way must win over the on-disk file.
        let env_config_path = std::env::var_os("OPENCODE_CONFIG")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from);
        let env_content = match std::env::var("OPENCODE_CONFIG_CONTENT") {
            Ok(v) => Some(v),
            Err(std::env::VarError::NotUnicode(_)) => {
                tracing::warn!("OPENCODE_CONFIG_CONTENT is not valid UTF-8 — ignored");
                None
            }
            Err(std::env::VarError::NotPresent) => None,
        };
        Self::load_for_with(
            data_dir,
            env_config_path,
            env_content,
            ocserve_store::platform::opencode_config_dir(),
            None, // production: overlay + legacy auth use their documented paths
        )
    }

    /// The env inputs are explicit here so a test can prove the WIRING (env →
    /// merged config → plugin list) without racing process-wide `set_var`.
    ///
    /// `config_dir` is explicit for the same reason, and it is load-bearing for
    /// test hygiene: the config directory is now a real env input
    /// (`OPENCODE_CONFIG_DIR` / `XDG_CONFIG_HOME`), so a test that let it
    /// default read the DEVELOPER's `~/.config/opencode` — asserting an exact
    /// plugin list against whatever plugins happen to be installed there
    /// (caught 2026-11-12: two tests failed only on a machine with plugins).
    fn load_for_with(
        data_dir: &std::path::Path,
        env_config_path: Option<std::path::PathBuf>,
        env_content: Option<String>,
        config_dir: Option<std::path::PathBuf>,
        test_root: Option<&std::path::Path>,
    ) -> Result<Self> {
        let home = std::env::var("HOME").unwrap_or_default();
        // Upstream precedence: OPENCODE_CONFIG_DIR > XDG_CONFIG_HOME/opencode
        // > ~/.config/opencode. A launcher provisioning a dedicated config dir
        // must find its opencode.json/plugins read from the same place.
        //
        // `config_dir` is explicit in the test seam so no test can read the
        // developer's `~/.config/opencode`. The overlay below is derived from
        // the SAME directory, so pointing the seam at a temp dir also isolates
        // the `~/.config/ocserve/config.json` overlay (previously ambient, which
        // a review flagged as a masked dependency).
        // OpenCode v2 discovery: both names in the global directory (JSONC
        // wins), then the project tree (cwd → root, nearest last). A stock v2
        // install keeps its config in `opencode.jsonc`, which the old
        // single-name read never opened.
        let config_dir = config_dir.unwrap_or_else(|| Path::new(&home).join(".config/opencode"));
        let base_dir = std::env::current_dir().unwrap_or_else(|_| Path::new(".").into());
        let mut config_paths = crate::config_compat::global_config_paths(&config_dir).to_vec();
        if !crate::config_compat::project_config_disabled() {
            config_paths.extend(crate::config_compat::project_config_paths(&base_dir));
        }
        // K-MODELS: OPENCODE_MODELS_URL/_PATH aware (upstream read precedence)
        let cache_path = crate::models_dev::read_path();

        let mut raw_config = read_config_stack(&config_paths);
        // W4 overlay: a ocserve-owned patch file (OCSERVE_CONFIG_WRITE=overlay
        // writes it) deep-merges OVER the shared opencode.json on every load —
        // never mutates the user's other server's config unless told to.
        let overlay_path = match test_root {
            // Test seam: an overlay under the caller's temp root, so a test
            // cannot pick up the developer's real `~/.config/ocserve`.
            Some(r) => r.join("ocserve-overlay.json"),
            None => Path::new(&home).join(".config/ocserve/config.json"),
        };
        if overlay_path.exists() {
            let overlay = read_json(&overlay_path)?;
            ocserve_http::deep_merge(&mut raw_config, overlay);
        }
        raw_config = layer_env_config(
            raw_config,
            env_config_path,
            env_content.as_deref(),
            &base_dir,
        )?;
        // The catalog scope must see the normalized providers: a v2 config's
        // providers live under `providers`, and scoping by the raw `provider`
        // key would drop every configured provider's models. `from_parts` does
        // the one authoritative normalization of the served document.
        let mut catalog_cfg = raw_config.clone();
        crate::config_compat::normalize(&mut catalog_cfg);
        // `config_dir` is a REAL input (resolved from OPENCODE_CONFIG_DIR /
        // XDG_CONFIG_HOME in production), so it must not double as the test
        // seam — the legacy auth file lives under `~/.local/share/opencode`,
        // not under the config dir. Using it for both made production read
        // `$XDG_CONFIG_HOME/opencode/auth.json` and drop every provider key
        // (caught by the differential replay, 2026-11-12).
        let auth = load_auth_with(data_dir, test_root)?;
        let cache = load_catalog(&cache_path, &catalog_cfg, &auth, data_dir);
        // Test seam: with a test root the foreign DB resolves INSIDE it, so a
        // test can never read the developer's real credential database.
        let foreign_db = match test_root {
            Some(r) => r.join("opencode.db"),
            None => opencode_auth_db_path(Path::new(&home)),
        };
        let opencode_credentials = read_opencode_credentials(
            &foreign_db,
            foreign_credentials_enabled(std::env::var("OCSERVE_OPENCODE_CREDENTIALS").ok()),
        );
        Self::from_parts_with_opencode_credentials(
            data_dir,
            raw_config,
            auth,
            cache,
            opencode_credentials,
        )
    }

    /// Build a Runtime from an explicit config value (plugin `config` hook).
    /// Auth + the model catalog are re-read — the same cost as a normal
    /// reload, and it keeps ONE derivation path for both.
    pub fn from_config(data_dir: &std::path::Path, config: Value) -> Result<Self> {
        Self::from_config_with_foreign_db(data_dir, config, None)
    }

    /// Test seam: an explicit foreign credential DB path (None = the real
    /// `$XDG_DATA_HOME/opencode/opencode.db`), so a unit test can never read
    /// the developer's live OpenCode database.
    fn from_config_with_foreign_db(
        data_dir: &std::path::Path,
        config: Value,
        foreign_db: Option<&std::path::Path>,
    ) -> Result<Self> {
        let mut catalog_cfg = config.clone();
        crate::config_compat::normalize(&mut catalog_cfg);
        let auth = load_auth(data_dir)?;
        let cache = load_catalog(
            &crate::models_dev::read_path(),
            &catalog_cfg,
            &auth,
            data_dir,
        );
        let opencode_credentials = match foreign_db {
            Some(db) => read_opencode_credentials(db, false),
            None => {
                let home = std::env::var("HOME").unwrap_or_default();
                read_opencode_credentials(
                    &opencode_auth_db_path(Path::new(&home)),
                    foreign_credentials_enabled(std::env::var("OCSERVE_OPENCODE_CREDENTIALS").ok()),
                )
            }
        };
        Self::from_parts_with_opencode_credentials(
            data_dir,
            config,
            auth,
            cache,
            opencode_credentials,
        )
    }

    #[cfg(test)]
    fn from_parts(
        data_dir: &std::path::Path,
        raw_config: Value,
        auth: Value,
        cache: Value,
    ) -> Result<Self> {
        Self::from_parts_with_opencode_credentials(
            data_dir,
            raw_config,
            auth,
            cache,
            BTreeMap::new(),
        )
    }

    fn from_parts_with_opencode_credentials(
        data_dir: &std::path::Path,
        raw_config: Value,
        auth: Value,
        cache: Value,
        opencode_credentials: BTreeMap<String, String>,
    ) -> Result<Self> {
        // Pair gate (2026-10-06): freeze's config loader ALWAYS answers
        // agent/command/mode ({} when unset) + username. Applied to the SERVED
        // config only.
        // Upstream v1 `/config` never invents an internal rules array from
        // legacy `tools`/`permission` (v1 rejects the v2 `permissions` key
        // outright). `normalize` derives one for the permission engine; strip
        // it from the SERVED document unless the raw config carried it.
        // (2026-12-08: a plain v1 config's `/config` leaked a synthesized
        // `permissions` array and violated the frozen closed Config schema.)
        let raw_has_permissions = raw_config.get("permissions").is_some();
        let mut config = raw_config;
        // `plugin_origins` exists ONLY in the config handed to the plugin
        // (upstream derives it for the hook). It must never become a served
        // payload: it carries an absolute home path and is not a wire key
        // (review M-5).
        if let Some(obj) = config.as_object_mut() {
            obj.remove("plugin_origins");
            for k in ["agent", "command", "mode"] {
                obj.entry(k).or_insert(json!({}));
            }
            if !obj.contains_key("username")
                && let Ok(u) = std::env::var("USER")
                    .or_else(|_| std::env::var("LOGNAME"))
                    .or_else(|_| std::env::var("USERNAME"))
                && !u.is_empty()
            {
                obj.insert("username".into(), json!(u));
            }
        }

        // One normalization point for every constructor (file load and the
        // plugin `config` hook): v2 canonical keys gain their internal mirrors
        // before any derivation reads the document.
        crate::config_compat::normalize(&mut config);
        let (agent, api_agent) = build_agents(&config);
        let command = build_commands(&config)?;
        let (config_providers, provider) =
            build_providers(&config, &auth, &cache, &opencode_credentials);
        if !raw_has_permissions && let Some(obj) = config.as_object_mut() {
            obj.remove("permissions");
        }

        Ok(Self {
            data_dir: data_dir.to_path_buf(),
            opencode_credentials,
            config,
            catalog: cache,
            agent,
            api_agent,
            command,
            config_providers,
            provider,
            console: json!({"consoleManagedProviders": [], "switchableOrgCount": 0}),
            capabilities: json!({"backgroundSubagents": false}),
        })
    }
}

/// `OPENCODE_ENABLE_EXPERIMENTAL_MODELS` (upstream runtime-flags.ts:40,
/// parsed as an Effect boolean: `true`/`1` are truthy). Read through a
/// OnceLock: process-wide, like the other runtime flags.
pub(crate) fn experimental_models() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("OPENCODE_ENABLE_EXPERIMENTAL_MODELS")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Upstream `provider.ts:1744-1745`: a served model must be neither
/// `deprecated` nor (`alpha` while experimental models are off). Unknown or
/// missing status counts as active.
pub(crate) fn model_is_offered(model: &Value, experimental: bool) -> bool {
    match model.get("status").and_then(|v| v.as_str()) {
        Some("deprecated") => false,
        Some("alpha") => experimental,
        _ => true,
    }
}

fn build_providers(
    cfg: &Value,
    auth: &Value,
    cache: &Value,
    opencode_credentials: &BTreeMap<String, String>,
) -> (Value, Value) {
    let cfg_providers = cfg.get("provider").and_then(|v| v.as_object());
    let auth_obj = auth.as_object();
    let cache_obj = cache.as_object();

    // state provider order: saved-auth order, active OpenCode DB keys, built-in
    // opencode, then config-only providers.
    let mut state_order: Vec<String> = auth_obj
        .map(|a| a.keys().cloned().collect())
        .unwrap_or_default();
    for pid in opencode_credentials.keys() {
        if !state_order.contains(pid) {
            state_order.push(pid.clone());
        }
    }
    if !state_order.iter().any(|p| p == "opencode") {
        state_order.push("opencode".into());
    }
    if let Some(cp) = cfg_providers {
        for pid in cp.keys() {
            if !state_order.contains(pid) {
                state_order.push(pid.clone());
            }
        }
    }

    let source_of = |pid: &str| -> &'static str {
        if cfg_providers.map(|c| c.contains_key(pid)).unwrap_or(false) {
            "config"
        } else if auth_obj.map(|a| a.contains_key(pid)).unwrap_or(false)
            || opencode_credentials.contains_key(pid)
        {
            "api"
        } else {
            "custom"
        }
    };

    // per-provider Info builder (cache base + config overlay + auth key)
    let build_info = |pid: &str| -> Option<Value> {
        let c = cache_obj.and_then(|c| c.get(pid));
        let cb = cfg_providers.and_then(|c| c.get(pid));
        if c.is_none() && cb.is_none() {
            return None;
        }
        let npm = cb
            .and_then(|b| b.get("npm"))
            .and_then(|v| v.as_str())
            .or_else(|| c.and_then(|x| x.get("npm")).and_then(|v| v.as_str()))
            .unwrap_or("");
        let name = cb
            .and_then(|b| b.get("name"))
            .and_then(|v| v.as_str())
            .or_else(|| c.and_then(|x| x.get("name")).and_then(|v| v.as_str()))
            .unwrap_or(pid);
        let env = c
            .and_then(|x| x.get("env"))
            .cloned()
            .or_else(|| cb.and_then(|b| b.get("env")).cloned())
            .unwrap_or_else(|| json!([]));
        // models: cache models overlaid by config model overrides; config-only
        // providers use their config models as-is
        let mut models: BTreeMap<String, Value> = c
            .and_then(|x| x.get("models"))
            .and_then(|m| m.as_object())
            .map(sort_json_keys)
            .unwrap_or_default();
        if let Some(cm) = cb.and_then(|b| b.get("models")).and_then(|m| m.as_object()) {
            for (mid, mval) in cm {
                models.insert(mid.clone(), transform_config_model(pid, mid, mval));
            }
        }
        // Freeze `provider.ts:1744-1745`: models marked `deprecated` and
        // `alpha` (unless OPENCODE_ENABLE_EXPERIMENTAL_MODELS) are DELETED
        // from the served model map, not merely hidden in one projection.
        // The catalog carried 37 retired free models for `opencode`; serving
        // them meant the picker offered models that no longer answer (and the
        // retired ones failed with provider errors rather than a clean 404).
        models.retain(|_, m| model_is_offered(m, experimental_models()));
        // B2: single site covers /config/providers + /provider routes.
        let has_key = std::env::var("OPENCODE_API_KEY").is_ok_and(|v| !v.is_empty())
            || auth_obj
                .and_then(|a| a.get(pid))
                .and_then(|v| v.get("key"))
                .and_then(|v| v.as_str())
                .is_some_and(|v| !v.is_empty())
            || cb
                .and_then(|b| b.pointer("/options/apiKey"))
                .and_then(|v| v.as_str())
                .is_some_and(|v| !v.is_empty())
            || opencode_credentials.get(pid).is_some_and(|v| !v.is_empty());
        apply_public_tier_filter(pid, has_key, &mut models);
        // re-transform cache models into wire shape (config inserts already transformed)
        let mut wire: serde_json::Map<String, Value> = serde_json::Map::new();
        for (mid, mval) in &models {
            // config-transformed entries carry providerID already; cache ones don't
            if mval.get("providerID").is_some() {
                wire.insert(mid.clone(), mval.clone());
            } else {
                wire.insert(mid.clone(), transform_cache_model(pid, npm, mid, mval));
            }
        }
        let key = auth_obj
            .and_then(|a| a.get(pid))
            .and_then(|v| v.get("key"))
            .and_then(|v| v.as_str());
        let mut info = json!({
            "id": pid,
            "name": name,
            "source": source_of(pid),
            "env": env,
            "options": cb.and_then(|b| b.get("options")).cloned().unwrap_or(json!({})),
            "models": wire,
        });
        if let Some(k) = key {
            info["key"] = json!(k);
        }
        Some(info)
    };

    // ---- /config/providers: state order ----
    let mut state_infos = Vec::new();
    let mut state_defaults = serde_json::Map::new();
    for pid in &state_order {
        if let Some(info) = build_info(pid) {
            let d = default_model(&model_map(&info["models"]));
            if let Some(m) = d {
                state_defaults.insert(pid.clone(), json!(m));
            }
            state_infos.push(info);
        }
    }
    let config_providers = json!({
        "providers": state_infos,
        "default": Value::Object(state_defaults),
    });

    // ---- /provider: cache order overlaid in place, config-only appended ----
    let mut all: Vec<(String, Value)> = Vec::new();
    if let Some(c) = cache_obj {
        for pid in c.keys() {
            if let Some(info) = build_info(pid) {
                all.push((pid.clone(), info));
            }
        }
    }
    for pid in &state_order {
        if all.iter().any(|(id, _)| id == pid) {
            continue; // overlaid in place below
        }
        if let Some(info) = build_info(pid) {
            all.push((pid.clone(), info));
        }
    }
    // overlay state entries (they replace cache entries at the same position)
    for (id, info) in all.iter_mut() {
        if state_order.contains(id)
            && let Some(fresh) = build_info(id)
        {
            *info = fresh;
        }
    }
    let mut defaults = serde_json::Map::new();
    for (pid, info) in &all {
        if let Some(d) = default_model(&model_map(&info["models"])) {
            defaults.insert(pid.clone(), json!(d));
        }
    }
    let connected: Vec<Value> = all
        .iter()
        .filter(|(pid, _)| state_order.contains(pid))
        .map(|(_, info)| info["id"].clone())
        .collect();
    let provider = json!({
        "all": all.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
        "default": Value::Object(defaults),
        "connected": connected,
    });

    (config_providers, provider)
}

fn build_agents(cfg: &Value) -> (Vec<Value>, Vec<Value>) {
    // Permission defaults ported from v1 agent.ts (user config.permission merged last).
    let home = std::env::var("HOME").unwrap_or_default();
    let data = format!("{home}/.local/share/opencode");
    let defaults = json!({
        "*": "allow",
        "doom_loop": "ask",
        "external_directory": {
            "*": "ask",
            format!("{data}/tool-output/*"): "allow",
            "/tmp/*": "allow",
        },
        "question": "deny",
        "plan_enter": "deny",
        "plan_exit": "deny",
        "read": {"*": "allow", "*.env": "ask", "*.env.*": "ask", "*.env.example": "allow"},
    });
    let user = cfg.get("permission").cloned().unwrap_or(json!({}));
    // v2 `permissions` is an ordered ruleset whose last match wins, so it is
    // appended AFTER the deprecated `permission` map (upstream `normalize.ts`
    // builds `[...tools, ...legacy, ...native]`).
    let native = cfg.get("permissions").cloned().unwrap_or(json!([]));

    let flat = |extra: Value| -> Vec<Value> {
        let mut rules = perm_from_config(&defaults);
        if !extra.is_null() {
            rules.extend(perm_from_config(&extra));
        }
        rules.extend(perm_from_config(&user));
        rules.extend(perm_from_config(&native));
        rules
    };

    let mut agents: Vec<Value> = vec![
        json!({
            "name": "build",
            "description": "The default agent. Executes tools based on configured permissions.",
            "options": {},
            "permission": flat(json!({"question": "allow", "plan_enter": "allow"})),
            "mode": "primary",
            "native": true,
        }),
        json!({
            "name": "plan",
            "description": "Plan mode. Disallows all edit tools.",
            "options": {},
            "permission": flat(json!({
                "question": "allow", "plan_exit": "allow",
                "task": {"general": "deny"},
                "edit": {"*": "deny", ".opencode/plans/*.md": "allow"},
            })),
            "mode": "primary",
            "native": true,
        }),
        json!({
            "name": "general",
            "description": "General-purpose agent for researching complex questions and executing multi-step tasks. Use this agent to execute multiple units of work in parallel.",
            "permission": flat(json!({"todowrite": "deny"})),
            "options": {},
            "mode": "subagent",
            "native": true,
        }),
        json!({
            "name": "explore",
            "description": "Fast agent specialized for exploring codebases. Use this when you need to quickly find files by patterns (eg. \"src/components/**/*.tsx\"), search code for keywords (eg. \"API endpoints\"), or answer questions about the codebase (eg. \"how do API endpoints work?\"). When calling this agent, specify the desired thoroughness level: \"quick\" for basic searches, \"medium\" for moderate exploration, or \"very thorough\" for comprehensive analysis across multiple locations and naming conventions.",
            "prompt": include_str!("../assets/explore.txt"),
            "options": {},
            "mode": "subagent",
            "native": true,
            "permission": flat(json!({
                "*": "deny",
                "grep": "allow", "glob": "allow", "list": "allow", "bash": "allow",
                "webfetch": "allow", "websearch": "allow", "read": "allow",
            })),
        }),
        json!({
            "name": "compaction",
            "mode": "primary",
            "native": true,
            "hidden": true,
            "prompt": include_str!("../assets/compaction.txt"),
            "permission": flat(json!({"*": "deny"})),
            "options": {},
        }),
        json!({
            "name": "title",
            "mode": "primary",
            "options": {},
            "native": true,
            "hidden": true,
            "temperature": 0.5,
            "permission": flat(json!({"*": "deny"})),
            "prompt": include_str!("../assets/title.txt"),
        }),
        json!({
            "name": "summary",
            "mode": "primary",
            "options": {},
            "native": true,
            "hidden": true,
            "permission": flat(json!({"*": "deny"})),
            "prompt": include_str!("../assets/summary.txt"),
        }),
    ];

    // config agents overlay (v1 agent.ts loop)
    if let Some(cfg_agents) = cfg.get("agent").and_then(|v| v.as_object()) {
        for (key, value) in cfg_agents {
            if value.get("disable").and_then(|v| v.as_bool()) == Some(true) {
                agents.retain(|a| a["name"].as_str() != Some(key.as_str()));
                continue;
            }
            let existing = agents
                .iter_mut()
                .find(|a| a["name"].as_str() == Some(key.as_str()));
            if let Some(item) = existing {
                merge_agent(item, value);
            } else {
                let mut item = json!({
                    "name": key,
                    "mode": "all",
                    "permission": flat(json!({})),
                    "options": {},
                    "native": false,
                });
                merge_agent(&mut item, value);
                agents.push(item);
            }
        }
    }

    // declaration order is the /api/agent order (natives then config, no sort)
    let declaration_order = agents.clone();

    // sort: default_agent first, then name asc (v1 agent.ts list())
    let default_agent = cfg
        .get("default_agent")
        .and_then(|v| v.as_str())
        .unwrap_or("build");
    agents.sort_by(|a, b| {
        let an = a["name"].as_str().unwrap_or("");
        let bn = b["name"].as_str().unwrap_or("");
        let ad = an == default_agent;
        let bd = bn == default_agent;
        bd.cmp(&ad).then_with(|| an.cmp(bn))
    });
    (agents, declaration_order)
}

fn merge_agent(item: &mut Value, value: &Value) {
    let Some(v) = value.as_object() else { return };
    // permission handled after the object borrow ends (borrowck)
    // PER-AGENT `tools` map: upstream normalizes it into permission rules
    // (core/v1/config/agent.ts normalize: `tools:{bash:false}` → `bash:deny`,
    // and write/edit/patch fold into `edit`). ocserve dropped the map entirely,
    // so a config agent's `tools` had no effect (2026-10-24 review R8).
    // Tools folded BEFORE the explicit permission map, which upstream applies
    // last (Object.assign(permission, agent.permission)).
    let tools_perm = v.get("tools").and_then(|t| t.as_object()).map(|tools| {
        let mut out = serde_json::Map::new();
        for (name, enabled) in tools {
            let action = if enabled.as_bool().unwrap_or(false) {
                "allow"
            } else {
                "deny"
            };
            let key = if name == "write" || name == "edit" || name == "patch" {
                "edit"
            } else {
                name.as_str()
            };
            out.insert(key.to_string(), json!(action));
        }
        Value::Object(out)
    });
    let extra_perm = v.get("permission").cloned();
    let obj = item.as_object_mut().expect("agent object");
    for (k, val) in v {
        // `disable`/`permission` handled specially. `tools` is consumed by the
        // prompt layer and is NOT an Agent response field (upstream agent.ts
        // copies a fixed set; `tools` is absent). `model` is a
        // "provider/model" string in config but an object in the response
        // (upstream `Provider.parseModel`).
        if k == "disable" || k == "permission" || k == "tools" {
            continue;
        }
        if k == "top_p" {
            obj.insert("topP".into(), val.clone());
        } else if k == "model" {
            if let Some(s) = val.as_str()
                && let Some((pid, mid)) = s.split_once('/')
            {
                obj.insert("model".into(), json!({"providerID": pid, "modelID": mid}));
            }
            // a non-string model (already an object) is left untouched
        } else if k == "options" {
            let opts = obj
                .entry("options")
                .or_insert(json!({}))
                .as_object_mut()
                .expect("options");
            if let Some(extra) = val.as_object() {
                for (ok, ov) in extra {
                    opts.insert(ok.clone(), ov.clone());
                }
            }
        } else {
            obj.insert(k.clone(), val.clone());
        }
    }
    if let Some(perm) = extra_perm {
        let mut rules = obj
            .get("permission")
            .and_then(|p| p.as_array())
            .cloned()
            .unwrap_or_default();
        // tools first, then explicit permission (upstream order: permission wins)
        if let Some(tp) = &tools_perm {
            rules.extend(perm_from_config(tp));
        }
        rules.extend(perm_from_config(&perm));
        obj.insert("permission".into(), Value::Array(rules));
    } else if let Some(tp) = &tools_perm {
        let mut rules = obj
            .get("permission")
            .and_then(|p| p.as_array())
            .cloned()
            .unwrap_or_default();
        rules.extend(perm_from_config(tp));
        obj.insert("permission".into(), Value::Array(rules));
    }
}

fn build_commands(cfg: &Value) -> Result<Vec<Value>> {
    build_commands_with(cfg, std::env::var("OCSERVE_GOAL").as_deref() != Ok("0"))
}

/// `build_commands` with the goal switch as a PARAMETER: env is process-global,
/// this crate forbids `unsafe`, and `set_var` is unsafe since Rust 2024, so the
/// switch must be injectable for testing.
fn build_commands_with(cfg: &Value, goals: bool) -> Result<Vec<Value>> {
    let init = include_str!("../assets/initialize.txt");
    let review = include_str!("../assets/review.txt");
    // Built-in skill command (freeze parity): v1 skill/index.ts registers
    // `customize-opencode` unconditionally and command/index.ts:134 exposes
    // it through /command with source "skill". Content is the upstream MIT
    // skill body (THIRD-PARTY.md carries the notice).
    let customize = include_str!("../assets/customize-opencode.txt");
    const CUSTOMIZE_DESC: &str = "Use ONLY when the user is editing or creating opencode's own configuration: \
         opencode.json, opencode.jsonc, files under .opencode/, or files under \
         ~/.config/opencode/. Also use when creating or fixing opencode agents, subagents, \
         skills, plugins, MCP servers, or permission rules. Do not use for the user's own \
         application code, or for any project that is not configuring opencode itself.";
    let hints_of = |template: &str| -> Vec<String> {
        let mut hints: Vec<String> = Vec::new();
        let mut rest = template;
        while let Some(idx) = rest.find('$') {
            let tail = &rest[idx..];
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let h = format!("${digits}");
                if !hints.contains(&h) {
                    hints.push(h);
                }
            }
            rest = &tail[1..];
        }
        if template.contains("$ARGUMENTS") && !hints.contains(&"$ARGUMENTS".to_string()) {
            hints.push("$ARGUMENTS".into());
        }
        hints
    };
    let mut cmds = vec![
        json!({
            "name": "init", "description": "guided AGENTS.md setup", "source": "command",
            "template": init, "hints": hints_of(init),
        }),
        json!({
            "name": "review", "description": "Code review", "source": "command",
            "template": review, "hints": hints_of(review),
        }),
        json!({
            "name": "customize-opencode", "description": CUSTOMIZE_DESC, "source": "skill",
            "template": customize, "hints": <Vec<String>>::new(),
        }),
    ];
    // `/goal` is a built-in command (upstream: a command.transform entry from
    // its built-in goal plugin, not a template). It has no template because
    // its argument is state; the command handler branches on the name. Listed
    // here so both surfaces can discover it. A user command named `goal`
    // below replaces it (upstream's transform also lets a user command win).
    if goals
        && !cfg
            .get("command")
            .and_then(|v| v.as_object())
            .is_some_and(|m| m.contains_key("goal"))
    {
        cmds.push(json!({
            "name": "goal",
            "description": "keep working until an objective is met [pause|resume|clear]",
            "source": "command",
            "template": "",
            "hints": <Vec<String>>::new(),
        }));
    }
    if let Some(commands) = cfg.get("command").and_then(|v| v.as_object()) {
        for (name, c) in commands {
            let template = c
                .get("template")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            cmds.push(json!({
                "name": name,
                "description": c.get("description").and_then(|v| v.as_str()).unwrap_or(""),
                "source": "command",
                "template": template,
                "hints": hints_of(template),
            }));
        }
    }
    Ok(cmds)
}

impl Runtime {
    /// Assemble the LLM registry from auth/config/models-cache/state
    /// (endpoints, pricing, default model, agent systems).
    pub fn llm_registry(&self) -> Result<LlmRegistry> {
        let auth = load_auth(&self.data_dir)?;
        self.llm_registry_from_auth(auth)
    }

    fn llm_registry_from_auth(&self, auth: Value) -> Result<LlmRegistry> {
        let home = std::env::var("HOME").unwrap_or_default();
        let read_json = |p: &str| -> Option<Value> {
            std::fs::read_to_string(p)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
        };
        // One derivation source: the Runtime's OWN parsed config (which the
        // plugin `config` hook may have replaced via `from_config`). Reading
        // the file again here silently discarded hook-mutated providers and
        // duplicated a disk read (issue #28's test exposed it).
        let cfg = self.config.clone();
        // A1: reuse the catalog load_for already parsed (never re-read —
        // double-parsing the 5.3 MB file per reload was the proven spike).
        let cache = &self.catalog;
        let state_model = read_json(&format!("{home}/.local/state/opencode/model.json"))
            .unwrap_or_else(|| json!({}));

        let mut endpoints = std::collections::HashMap::new();
        if let Some(obj) = auth.as_object() {
            for (pid, entry) in obj {
                let key = entry.get("key").and_then(|k| k.as_str()).unwrap_or("");
                if key.is_empty() {
                    continue; // oauth-typed entries: M2 supports key auth only
                }
                // ONE resolver, shared with the v2 metadata routes. It keeps
                // the catalog fallback (a hand list of endpoints dropped 286
                // OpenAI-compatible providers in the PR #43 draft) and gates
                // it on the catalog's own `npm` dialect marker, so an
                // Anthropic-shaped provider can no longer be routed through
                // this OpenAI-compatible client.
                if let Some(base) = ocserve_http::prompt_endpoint_base_url(pid, &cfg, cache) {
                    endpoints.insert(pid.clone(), (base, key.to_string()));
                }
            }
        }
        // config providers without auth entries (baseURL + env-less key)
        if let Some(provs) = configured_provider_map(&cfg) {
            for (pid, p) in provs {
                if endpoints.contains_key(pid) {
                    continue;
                }
                if let Some(base) = ocserve_http::prompt_endpoint_base_url(pid, &cfg, cache) {
                    // issue #28: auth layer first, then the provider's own
                    // config key. `{env:}`/`{file:}` are already expanded by
                    // the loader, so this is the literal secret here.
                    let key = auth
                        .pointer(&format!("/{pid}/key"))
                        .and_then(|v| v.as_str())
                        .filter(|k| !k.is_empty())
                        .or_else(|| {
                            p.pointer("/options/apiKey")
                                .or_else(|| p.pointer("/settings/apiKey"))
                                .and_then(|v| v.as_str())
                                .filter(|k| !k.is_empty())
                        })
                        .unwrap_or("");
                    if key.is_empty() {
                        tracing::warn!(
                            "provider {pid} has a baseURL but resolves to an empty API key \
                             (checked auth.json, auth-overlay, credential store, provider.options.apiKey)"
                        );
                    }
                    endpoints.insert(pid.clone(), (base.to_string(), key.to_string()));
                }
            }
        }

        // B2 (K-MODEL-STATE): opencode public-tier endpoint (pure fn below).
        if let Some(pair) = opencode_public_endpoint(&cfg, &auth, cache) {
            endpoints.insert("opencode".into(), pair);
        }

        // Third auth source (issue #28, 2.x): active `credential`-table keys in
        // OUR database, layered over auth.json/auth-overlay. opencode 2.x does
        // not write auth.json, so config-declared providers otherwise had no
        // path to a key at all. `credential_list` is a read-only handle; a
        // read failure is loud but never fails the registry (boot must survive).
        for (pid, key) in credential_keys(&self.data_dir) {
            if let Some(slot) = endpoints.get_mut(&pid) {
                slot.1 = key;
                continue;
            }
            // A credential-only provider has NO config entry and NO auth.json
            // row, so it must resolve through the SAME rule as every other
            // provider — config baseURL, then the catalog's OpenAI-shaped
            // `api`, then the named overrides. Reading only the config key
            // left it unpromptable ("no endpoint configured") while the
            // picker showed its models (PR #62 review; pre-existing on main).
            if let Some(base) = ocserve_http::prompt_endpoint_base_url(&pid, &cfg, cache) {
                endpoints.insert(pid, (base, key));
            }
        }

        // Lowest precedence (issue #63): foreign OpenCode DB keys only fill
        // a provider that has no key from config, auth.json, or our own
        // credential table (all applied above), and only where an endpoint
        // already exists or resolves through the shared resolver. Keys are
        // runtime-only and never projected into provider payloads.
        for (pid, key) in &self.opencode_credentials {
            match endpoints.get_mut(pid) {
                Some(slot) => {
                    // The keyless public-tier placeholder ("public" for the
                    // built-in `opencode` provider) is not a credential: a
                    // foreign key must replace it, or paid models stay
                    // advertised as keyed while requests authenticate public.
                    let placeholder = pid == "opencode" && slot.1 == "public";
                    if slot.1.is_empty() || placeholder {
                        slot.1 = key.clone();
                    }
                }
                None => {
                    if let Some(base) = ocserve_http::prompt_endpoint_base_url(pid, &cfg, cache) {
                        endpoints.insert(pid.clone(), (base, key.clone()));
                    }
                }
            }
        }

        // pricing from models cache: (in, out, cache_read) USD per MTok
        let mut pricing = std::collections::HashMap::new();
        let mut limits = std::collections::HashMap::new();
        // Input modalities decide whether an attachment may be sent as media
        // or must become an explanatory text part (upstream `unsupportedParts`).
        let mut modalities: std::collections::HashMap<(String, String), Vec<String>> =
            std::collections::HashMap::new();
        if let Some(provs) = cache.as_object() {
            for (pid, p) in provs {
                if let Some(models) = p.get("models").and_then(|v| v.as_object()) {
                    for (mid, m) in models {
                        limits.entry((pid.clone(), mid.clone())).or_insert_with(|| {
                            m.get("limit").cloned().unwrap_or(serde_json::Value::Null)
                        });
                        if let Some(arr) = m.pointer("/modalities/input").and_then(|v| v.as_array())
                        {
                            modalities.insert(
                                (pid.clone(), mid.clone()),
                                arr.iter()
                                    .filter_map(|x| x.as_str().map(String::from))
                                    .collect(),
                            );
                        }
                        let c = m.get("cost");
                        if let (Some(i), Some(o)) = (
                            c.and_then(|c| c.get("input")).and_then(|v| v.as_f64()),
                            c.and_then(|c| c.get("output")).and_then(|v| v.as_f64()),
                        ) {
                            let cr = c
                                .and_then(|c| c.get("cache_read"))
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0);
                            pricing.insert((pid.clone(), mid.clone()), (i, o, cr));
                        }
                    }
                }
            }
        }
        // config-defined model costs
        if let Some(provs) = cfg.get("provider").and_then(|v| v.as_object()) {
            for (pid, p) in provs {
                if let Some(models) = p.get("models").and_then(|v| v.as_object()) {
                    for (mid, m) in models {
                        limits.entry((pid.clone(), mid.clone())).or_insert_with(|| {
                            m.get("limit").cloned().unwrap_or(serde_json::Value::Null)
                        });
                        // Upstream derives capabilities from `modalities` with
                        // `text` defaulting TRUE and the rest FALSE
                        // (provider.ts:1577-1581); a config model that omits
                        // `modalities` is text-only, so an attachment must be
                        // stripped rather than sent.
                        let input_mods: Vec<String> = m
                            .pointer("/modalities/input")
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().map(String::from))
                                    .collect()
                            })
                            .unwrap_or_else(|| vec!["text".to_string()]);
                        modalities.insert((pid.clone(), mid.clone()), input_mods);
                        if let (Some(i), Some(o)) = (
                            m.pointer("/cost/input").and_then(|v| v.as_f64()),
                            m.pointer("/cost/output").and_then(|v| v.as_f64()),
                        ) {
                            let cr = m
                                .pointer("/cost/cache_read")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0);
                            pricing.insert((pid.clone(), mid.clone()), (i, o, cr));
                        }
                    }
                }
            }
        }

        // endpoint-aware state default (pick_default_model): a state entry
        // whose provider has no endpoint 400s every model-less prompt and
        // poisons the currentModel route the app sends back
        // catalog source for default-pick filtering (same inputs load_for
        // uses — cheap JSON assembly, no I/O)
        let (config_providers, _provider) =
            build_providers(&cfg, &auth, cache, &self.opencode_credentials);
        let default_model = pick_default_model(&state_model, &cfg, &config_providers, &endpoints);
        if let Some(r0) = state_model.pointer("/recent/0") {
            let rp = r0.get("providerID").and_then(|v| v.as_str()).unwrap_or("");
            let rm = r0.get("modelID").and_then(|v| v.as_str()).unwrap_or("");
            if !rp.is_empty() && !endpoints.contains_key(rp) {
                tracing::warn!(
                    "state default model {rp}/{rm} has no configured endpoint — \
                     effective default falls back to {}/{}",
                    default_model.0,
                    default_model.1
                );
            }
        }

        // agent systems from the assembled agent list
        let mut systems = std::collections::HashMap::new();
        for a in &self.agent {
            if let (Some(name), Some(prompt)) = (
                a.get("name").and_then(|v| v.as_str()),
                a.get("prompt").and_then(|v| v.as_str()),
            ) {
                systems.insert(name.to_string(), prompt.to_string());
            }
        }

        let default_agent = cfg
            .pointer("/default_agent")
            .and_then(|v| v.as_str())
            .unwrap_or("build")
            .to_string();
        Ok(LlmRegistry {
            endpoints,
            pricing,
            limits,
            modalities,
            default_model,
            systems,
            default_agent,
        })
    }
}

#[cfg(test)]
mod goal_command_tests {
    #[test]
    fn goal_is_advertised_with_no_template() {
        let cmds = super::build_commands_with(&serde_json::json!({}), true).expect("commands");
        let goal = cmds
            .iter()
            .find(|c| c["name"] == "goal")
            .expect("goal advertised");
        // No template: its argument is STATE, and the command handler branches
        // on the name before template lookup.
        assert_eq!(goal["template"], "");
        assert_eq!(goal["source"], "command");
    }

    #[test]
    fn a_user_goal_command_wins() {
        let cmds = super::build_commands_with(
            &serde_json::json!({
                "command": {"goal": {"template": "mine $ARGUMENTS", "description": "user"}}
            }),
            true,
        )
        .expect("commands");
        let goals: Vec<&serde_json::Value> = cmds.iter().filter(|c| c["name"] == "goal").collect();
        assert_eq!(goals.len(), 1, "exactly one goal command");
        assert_eq!(goals[0]["template"], "mine $ARGUMENTS");
    }

    /// A built-in command is advertised with `template: ""` because the v1
    /// `Command` schema requires the field — so empty-template means "handled
    /// by name, not expandable". Every such entry must be one the HTTP
    /// dispatcher actually special-cases; an accidental empty template would
    /// advertise a command that expands to an empty prompt (the 2026-11-05
    /// `/goal` regression). This pins the set so adding one is a deliberate
    /// two-place change.
    #[test]
    fn empty_template_commands_are_the_handled_builtins() {
        let cmds = super::build_commands_with(&serde_json::json!({}), true).expect("commands");
        let empty: Vec<&str> = cmds
            .iter()
            .filter(|c| c["template"].as_str() == Some(""))
            .filter_map(|c| c["name"].as_str())
            .collect();
        assert_eq!(
            empty,
            vec!["goal"],
            "only the built-in goal command may advertise an empty template"
        );
    }

    #[test]
    fn kill_switch_hides_the_command() {
        let cmds = super::build_commands_with(&serde_json::json!({}), false).expect("commands");
        assert!(
            cmds.iter().all(|c| c["name"] != "goal"),
            "the kill switch hides it"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P4 (2026-10-09): config agents carry `model` as a "provider/model"
    /// string and a `tools` map. Upstream agent.ts parses model via
    /// Provider.parseModel and never copies `tools` into the response — the
    /// live /agent was emitting a string `model` + a `tools` key, both of
    /// which violate the Agent schema (additionalProperties:false).
    #[test]
    fn config_agent_model_parsed_and_tools_dropped() {
        let cfg = serde_json::json!({
            "agent": {
                "analyze": {
                    "mode": "primary",
                    "model": "bailian-coding-plan/qwen3.5-plus",
                    "tools": {"bash": false, "edit": false},
                    "permission": {"bash": "deny"}
                }
            }
        });
        let (agents, _decl) = build_agents(&cfg);
        let a = agents
            .iter()
            .find(|a| a["name"] == "analyze")
            .expect("config agent present");
        assert_eq!(
            a["model"],
            serde_json::json!({"providerID": "bailian-coding-plan", "modelID": "qwen3.5-plus"}),
            "model string parsed to {{providerID, modelID}}"
        );
        assert!(
            a.get("tools").is_none(),
            "tools must not appear in the Agent response"
        );
    }

    /// R8 (2026-10-24): per-agent `tools:{bash:false}` must become a deny rule,
    /// exactly as upstream normalizes it (core/v1/config/agent.ts). The old
    /// code dropped the map, so the setting silently did nothing.
    #[test]
    fn config_agent_tools_map_becomes_permission_rules() {
        let cfg = serde_json::json!({
            "agent": {
                "readonly": {
                    "mode": "primary",
                    "tools": {"bash": false, "write": false, "read": true},
                    "permission": {"bash": "allow"}
                }
            }
        });
        let (agents, _) = build_agents(&cfg);
        let a = agents.iter().find(|a| a["name"] == "readonly").unwrap();
        let rules = a["permission"].as_array().unwrap();
        let bash: Vec<&Value> = rules
            .iter()
            .filter(|r| r["permission"] == "bash" && r["pattern"] == "*")
            .collect();
        assert!(
            bash.iter().any(|r| r["action"] == "deny"),
            "tools.bash=false must contribute a deny rule: {rules:?}"
        );
        // Explicit `permission: {bash: "allow"}` is applied after tools, so it
        // wins (upstream Object.assign order). The LAST matching rule decides.
        let last_bash = bash
            .iter()
            .rev()
            .find(|r| r["action"].is_string())
            .map(|r| r["action"].as_str().unwrap().to_string())
            .unwrap();
        assert_eq!(last_bash, "allow", "explicit permission must win");
        // write folds into edit.
        assert!(
            rules
                .iter()
                .any(|r| r["permission"] == "edit" && r["action"] == "deny"),
            "tools.write=false must fold into edit:deny: {rules:?}"
        );
    }

    /// P4 (2026-10-09): a config model with no `limit` block must still emit
    /// `limit.context`+`limit.output` (freeze defaults both to 0;
    /// provider.ts:1609). The raw block left `{}` → spec violation.
    #[test]
    fn config_model_limit_defaults_to_zero() {
        let m = serde_json::json!({"name": "Free Model"});
        let out = transform_config_model("p", "free-model", &m);
        assert_eq!(out["limit"]["context"], 0);
        assert_eq!(out["limit"]["output"], 0);
        // a full limit passes through
        let m2 = serde_json::json!({"limit": {"context": 1000, "output": 500}});
        let out2 = transform_config_model("p", "m2", &m2);
        assert_eq!(out2["limit"]["context"], 1000);
        assert_eq!(out2["limit"]["output"], 500);
    }

    #[test]
    fn layer_auth_overlay_wins_and_legacy_survives() {
        let legacy = serde_json::json!({
            "keep": "legacy",
            "override": "old",
            "deep": {"a": "1", "b": "2"}
        });
        let overlay = serde_json::json!({
            "override": "new",
            "added": {"key": "k"},
            "deep": {"b": "9"}
        });
        let out = layer_auth(legacy, overlay);
        assert_eq!(out["keep"], "legacy", "legacy-only entry survives");
        assert_eq!(out["override"], "new", "overlay wins on conflict");
        assert_eq!(out["added"]["key"], "k", "overlay-only entry added");
        assert_eq!(out["deep"]["a"], "1", "deep legacy survives");
        assert_eq!(out["deep"]["b"], "9", "overlay wins deep");
    }

    fn endpoints(ids: &[&str]) -> std::collections::HashMap<String, (String, String)> {
        ids.iter()
            .map(|i| (i.to_string(), ("http://x".into(), "k".into())))
            .collect()
    }

    #[test]
    fn served_models_exclude_deprecated_and_alpha() {
        // Freeze provider.ts:1744-1745. The catalog carried 37 retired free
        // models for `opencode`; they must not reach the picker.
        let cache = serde_json::json!({
            "p": {
                "api": "http://x", "npm": "@ai-sdk/openai-compatible", "name": "P",
                "models": {
                    "live": {"id": "live", "name": "Live", "cost": {"input": 0}},
                    "retired": {"id": "retired", "name": "Retired", "status": "deprecated",
                                "cost": {"input": 0}},
                    "alpha-one": {"id": "alpha-one", "name": "A", "status": "alpha",
                                  "cost": {"input": 0}},
                }
            }
        });
        let (_cp, provider) = build_providers(
            &serde_json::json!({}),
            &serde_json::json!({}),
            &cache,
            &BTreeMap::new(),
        );
        let p = provider["all"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == "p")
            .unwrap();
        let ids: Vec<&str> = p["models"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            ids,
            vec!["live"],
            "deprecated/alpha models must not be served"
        );
        // The provider default must not be a model we no longer offer.
        assert_eq!(provider["default"]["p"], "live");
    }

    #[test]
    fn experimental_flag_admits_alpha_but_never_deprecated() {
        // Deprecated is unconditional (upstream deletes it before the alpha
        // check); the experimental flag can only revive alpha.
        assert!(!super::model_is_offered(
            &serde_json::json!({"status": "deprecated"}),
            true
        ));
        assert!(!super::model_is_offered(
            &serde_json::json!({"status": "deprecated"}),
            false
        ));
        assert!(super::model_is_offered(
            &serde_json::json!({"status": "alpha"}),
            true
        ));
        assert!(!super::model_is_offered(
            &serde_json::json!({"status": "alpha"}),
            false
        ));
        assert!(super::model_is_offered(&serde_json::json!({}), false));
    }

    #[test]
    fn default_model_skips_a_deprecated_state_entry() {
        let state = serde_json::json!({
            "recent": [
                {"providerID": "p", "modelID": "retired"},
                {"providerID": "p", "modelID": "live"},
            ]
        });
        let config_providers = serde_json::json!({
            "providers": [{
                "id": "p",
                "models": {
                    "retired": {"id": "retired", "status": "deprecated"},
                    "live": {"id": "live", "status": "active"},
                }
            }]
        });
        let (p, m) = pick_default_model(
            &state,
            &serde_json::json!({}),
            &config_providers,
            &endpoints(&["p"]),
        );
        assert_eq!((p.as_str(), m.as_str()), ("p", "live"));
    }

    #[test]
    fn default_model_skips_endpointless_state_entries() {
        // THE bug (live 2026-10-04): state recent[0] = opencode/big-pickle
        // with no `opencode` endpoint → every model-less prompt 400'd and
        // currentModel fed the app the same dead model.
        let state = serde_json::json!({
            "recent": [
                {"providerID": "opencode", "modelID": "big-pickle"},
                {"providerID": "opencode-go", "modelID": "mimo-v2.6-flash"}
            ]
        });
        let eps = endpoints(&["opencode-go"]);
        let cp = serde_json::json!({
            "providers": [{"id": "opencode-go", "models": {"mimo-v2.6-flash": {}}}]
        });
        assert_eq!(
            pick_default_model(&state, &serde_json::json!({}), &cp, &eps),
            ("opencode-go".to_string(), "mimo-v2.6-flash".to_string()),
            "first SERVABLE state entry wins"
        );
    }

    /// The port's payoff (K-MODEL-STATE): keyless zen endpoint installs →
    /// state recent[0] = opencode/big-pickle is SERVABLE → default by
    /// construction (user-confirmed target). Companion to the skip test
    /// above: same state, endpoint present instead of absent.
    #[test]
    fn keyless_zen_endpoint_makes_big_pickle_servable_default() {
        let state = serde_json::json!({
            "recent": [{"providerID": "opencode", "modelID": "big-pickle"}]
        });
        let cache = serde_json::json!({"opencode": {"api": "https://opencode.ai/zen/v1"}});
        let (base, key) = opencode_public_endpoint_inner(
            &serde_json::json!({}),
            &serde_json::json!({}),
            &cache,
            true,
        )
        .expect("keyless zen installs");
        assert_eq!(key, "public");
        let mut eps = endpoints(&["opencode"]);
        eps.insert("opencode".to_string(), (base, key));
        let cp = serde_json::json!({
            "providers": [{"id": "opencode", "models": {"big-pickle": {}}}]
        });
        assert_eq!(
            pick_default_model(&state, &serde_json::json!({}), &cp, &eps),
            ("opencode".to_string(), "big-pickle".to_string()),
            "keyless endpoint present → recent[0] big-pickle is the default"
        );
    }

    #[test]
    fn default_model_skips_uncatalogued_state_entries() {
        // the first fix's miss: openrouter HAS an endpoint but
        // stealth/ox-alpha is a known-dead model absent from the catalog
        // (W6 warned in the same boot) — must be skipped for the next
        // endpoint+catalog hit.
        let state = serde_json::json!({
            "recent": [
                {"providerID": "opencode", "modelID": "big-pickle"},
                {"providerID": "openrouter", "modelID": "stealth/ox-alpha"},
                {"providerID": "google", "modelID": "gemini-3.1-pro-preview"}
            ]
        });
        let eps = endpoints(&["openrouter", "google"]);
        let cp = serde_json::json!({
            "providers": [{"id": "google", "models": {"gemini-3.1-pro-preview": {}}}]
        });
        assert_eq!(
            pick_default_model(&state, &serde_json::json!({}), &cp, &eps),
            ("google".to_string(), "gemini-3.1-pro-preview".to_string()),
            "endpoint-ful but uncatalogued entries are skipped"
        );
    }

    #[test]
    fn default_model_falls_back_deterministically() {
        let state = serde_json::json!({
            "recent": [{"providerID": "opencode", "modelID": "big-pickle"}]
        });
        let cfg = serde_json::json!({
            "provider": {"zed": {"models": {"z-1": {}, "z-2": {}}}, "alpha": {"models": {"a-1": {}}}}
        });
        let eps = endpoints(&["zeta", "alpha"]); // HashMap order would be random
        assert_eq!(
            pick_default_model(&state, &cfg, &serde_json::json!({}), &eps),
            ("alpha".to_string(), "a-1".to_string()),
            "lexicographically-first endpoint + its first config model"
        );
    }

    #[test]
    fn default_model_empty_without_endpoints() {
        let state = serde_json::json!({"recent": [{"providerID": "x", "modelID": "y"}]});
        assert_eq!(
            pick_default_model(
                &state,
                &serde_json::json!({}),
                &serde_json::json!({}),
                &endpoints(&[])
            ),
            (String::new(), String::new())
        );
    }

    #[test]
    fn watch_paths_cover_every_runtime_read() {
        let dp = std::path::Path::new("/tmp/ocserve-data");
        // A neutral root, not a literal home path (the repo gate rejects those).
        let cfg_dir = std::path::PathBuf::from("/srv/root/.config/opencode");
        let paths = watch_paths_with(dp, None, cfg_dir.clone());
        assert_eq!(
            paths[0],
            cfg_dir.join("opencode.json"),
            "shared config first (OPENCODE_CONFIG_DIR-aware): {:?}",
            paths[0]
        );
        assert!(
            paths.contains(&cfg_dir.join("opencode.jsonc")),
            "the v2 JSONC file is a read input and must be watched: {paths:?}"
        );
        assert!(
            paths.contains(&dp.join("auth-overlay.json")),
            "data-dir overlay"
        );
        assert!(
            paths
                .iter()
                .any(|p| p.ends_with(".local/state/opencode/model.json")),
            "state model (default-model hot-swap): {paths:?}"
        );
        // An explicit OPENCODE_CONFIG is a read input and must be watched.
        let explicit = std::path::PathBuf::from("/tmp/explicit-opencode.json");
        let with_env = watch_paths_with(dp, Some(explicit.clone()), cfg_dir);
        assert!(with_env.contains(&explicit));
    }

    #[test]
    fn xdg_data_home_controls_opencode_auth_db_and_watch_paths() {
        let home = tempfile::tempdir().unwrap();
        let xdg = tempfile::tempdir().unwrap();
        let data_dir = tempfile::tempdir().unwrap();
        let opencode_dir = xdg.path().join("opencode");
        std::fs::create_dir_all(&opencode_dir).unwrap();
        std::fs::write(
            opencode_dir.join("auth.json"),
            r#"{"openai":{"type":"api","key":"xdg-auth-key"}}"#,
        )
        .unwrap();
        let db = opencode_dir.join("opencode.db");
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
        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active, time_updated)
             VALUES ('active', 'openai', '{\"type\":\"key\",\"key\":\"xdg-db-key\"}', 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);

        let auth = load_auth_for(home.path(), Some(xdg.path()), data_dir.path()).unwrap();
        assert_eq!(
            auth.pointer("/openai/key").and_then(Value::as_str),
            Some("xdg-auth-key")
        );
        assert_eq!(opencode_auth_db_path_for(home.path(), Some(xdg.path())), db);
        assert_eq!(
            read_opencode_credentials(
                &opencode_auth_db_path_for(home.path(), Some(xdg.path())),
                true
            )
            .get("openai")
            .map(String::as_str),
            Some("xdg-db-key")
        );
        let paths = auth_watch_paths(home.path(), Some(xdg.path()), data_dir.path());
        assert!(
            paths.contains(&opencode_dir.join("auth.json")),
            "XDG auth.json must be watched: {paths:?}"
        );
        assert!(
            !paths.contains(&db),
            "foreign credential DB must not be in generic watch paths: {paths:?}"
        );
        assert!(
            paths
                .iter()
                .all(|path| { path != &home.path().join(".local/share/opencode/auth.json") }),
            "the watcher must not keep polling the fallback auth file"
        );
    }

    #[test]
    fn default_model_priority_rules() {
        let mut models = BTreeMap::new();
        for id in [
            "glm-5",
            "gpt-5-mini",
            "claude-sonnet-4-20250514",
            "some-latest-model",
            "zzz-latest",
        ] {
            models.insert(id.to_string(), json!({}));
        }
        // priority wins over "latest" wins over id desc:
        // claude-sonnet-4 (priority idx1) beats gpt-5-mini (idx0)? — idx in list:
        // gpt-5=0, claude-sonnet-4=1, big-pickle=2, gemini-3-pro=3 → earlier = higher rank
        let d = default_model(&models).unwrap();
        assert_eq!(d, "claude-sonnet-4-20250514", "priority order: {d}");
    }

    #[test]
    fn default_model_latest_and_desc() {
        let mut models = BTreeMap::new();
        for id in ["aaa", "bbb-latest", "zzz"] {
            models.insert(id.to_string(), json!({}));
        }
        // no priority hits; latest asc → bbb-latest first
        assert_eq!(default_model(&models).unwrap(), "bbb-latest");
        let mut models = BTreeMap::new();
        for id in ["aaa", "zzz", "mmm"] {
            models.insert(id.to_string(), json!({}));
        }
        // no priority, no latest → id desc → zzz
        assert_eq!(default_model(&models).unwrap(), "zzz");
    }

    #[test]
    fn perm_flatten_shapes() {
        let cfg = json!({"*": "allow", "read": {"*.env": "deny"}});
        let rules = perm_from_config(&cfg);
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0]["permission"], "*");
        assert_eq!(rules[1]["pattern"], "*.env");
        assert_eq!(rules[1]["action"], "deny");
    }

    #[test]
    fn transform_cache_model_has_wire_keys() {
        let m = json!({
            "id": "t/H", "name": "H", "family": "H",
            "attachment": false, "reasoning": true, "tool_call": true,
            "temperature": true, "release_date": "2026-01-01",
            "modalities": {"input": ["text"], "output": ["text"]},
            "limit": {"context": 1000}, "cost": {"input": 1.0, "output": 2.0, "cache_read": 0.5}
        });
        let w = transform_cache_model("pid", "npm", "t/H", &m);
        for k in [
            "id",
            "providerID",
            "api",
            "name",
            "family",
            "capabilities",
            "cost",
            "limit",
            "status",
            "options",
            "headers",
            "release_date",
            "variants",
        ] {
            assert!(w.get(k).is_some(), "missing {k}");
        }
        assert_eq!(w["capabilities"]["input"]["text"], true);
        assert_eq!(w["capabilities"]["toolcall"], true);
        assert_eq!(w["cost"]["cache"]["read"], 0.5);
        assert_eq!(w["api"]["npm"], "npm");
    }
}

#[cfg(test)]
mod b2_public_tier_tests {
    use super::*;

    #[test]
    fn opencode_endpoint_keyless_public_by_default_and_kill_switch_reverts() {
        let cfg = json!({});
        let auth = json!({});
        let cache = json!({"opencode": {"api": "https://opencode.ai/zen/v1"}});
        assert_eq!(
            opencode_public_endpoint_inner(&cfg, &auth, &cache, true),
            Some(("https://opencode.ai/zen/v1".into(), "public".into())),
            "keyless zen installs (FINDINGS P5: exact ocserve wire completes 200)"
        );
        assert_eq!(
            opencode_public_endpoint_inner(&cfg, &auth, &cache, false),
            None,
            "OCSERVE_ZEN_KEYLESS=0 restores the pre-port no-endpoint behavior"
        );
        let cfg_key = json!({"provider": {"opencode": {"options": {"apiKey": "real-key"}}}});
        assert_eq!(
            opencode_public_endpoint_inner(&cfg_key, &auth, &cache, true),
            Some(("https://opencode.ai/zen/v1".into(), "real-key".into())),
            "real key still wins over keyless"
        );
    }

    #[test]
    fn opencode_endpoint_prefers_config_then_auth_key() {
        let cache = json!({"opencode": {"api": "https://opencode.ai/zen/v1"}});
        let cfg = json!({"provider": {"opencode": {"options": {"apiKey": "cfg-key"}}}});
        let auth = json!({"opencode": {"key": "auth-key"}});
        assert_eq!(
            opencode_public_endpoint(&cfg, &auth, &cache).unwrap().1,
            "cfg-key",
            "config key beats auth"
        );
        let cfg2 = json!({});
        assert_eq!(
            opencode_public_endpoint(&cfg2, &auth, &cache).unwrap().1,
            "auth-key"
        );
        // no cache api → no endpoint (nothing invented)
        assert_eq!(opencode_public_endpoint(&cfg2, &auth, &json!({})), None);
    }

    #[test]
    fn public_tier_filter_drops_paid_models_only_when_keyless() {
        let mut models: BTreeMap<String, Value> = BTreeMap::new();
        models.insert(
            "big-pickle".into(),
            json!({"cost": {"input": 0, "output": 0}}),
        );
        models.insert(
            "ling-pro".into(),
            json!({"cost": {"input": 3.0, "output": 12.0}}),
        );
        apply_public_tier_filter("opencode", false, &mut models);
        assert_eq!(models.len(), 1, "paid dropped keyless: {models:?}");
        assert!(models.contains_key("big-pickle"));

        // auth'd → both kept; other pids never filtered
        let mut models: BTreeMap<String, Value> = BTreeMap::new();
        models.insert("big-pickle".into(), json!({"cost": {"input": 0}}));
        models.insert("ling-pro".into(), json!({"cost": {"input": 3.0}}));
        apply_public_tier_filter("opencode", true, &mut models);
        assert_eq!(models.len(), 2, "auth'd keeps paid");
        let mut other: BTreeMap<String, Value> = BTreeMap::new();
        other.insert("paid".into(), json!({"cost": {"input": 9.0}}));
        apply_public_tier_filter("deepseek", false, &mut other);
        assert_eq!(other.len(), 1, "non-opencode providers never filtered");
    }
}

#[cfg(test)]
mod bare_machine_tests {
    use super::*;

    /// K-V2-CONFIG: upstream loads `opencode.json` and then
    /// `opencode.jsonc`, so the JSONC file wins on scalars and both
    /// contribute providers/plugins.
    #[test]
    fn jsonc_wins_over_json_and_both_layers_contribute() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("opencode.json"),
            r#"{"model":"a/b","plugin":["from-json"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("opencode.jsonc"),
            r#"{
                // v2 file
                "model": "c/d",
                "plugin": ["from-jsonc"],
            }"#,
        )
        .unwrap();
        let paths = crate::config_compat::global_config_paths(dir.path());
        let cfg = read_config_stack(&paths);
        assert_eq!(cfg["model"], "c/d", "jsonc loads second and wins");
        assert_eq!(
            cfg["plugin"],
            json!(["from-json", "from-jsonc"]),
            "plugin lists accumulate across layers"
        );
    }

    /// K-V2-CONFIG: a canonical v2 document reaches every derivation, and the
    /// v1-shaped mirrors are what the builders read.
    #[test]
    fn v2_config_shapes_reach_agents_and_providers() {
        let dir = tempfile::tempdir().unwrap();
        let rt = Runtime::from_parts(
            dir.path(),
            json!({
                "providers": {"p": {"name": "P", "package": "@ai-sdk/openai-compatible",
                    "settings": {"baseURL": "http://x/v1"}, "models": {"m": {"name": "M"}}}},
                "permissions": [{"action": "shell", "resource": "rm -rf *", "effect": "deny"}],
                "agents": {"reviewer": {"description": "R", "mode": "subagent"}},
                "mcp": {"servers": {"s": {"type": "local", "command": ["x"], "disabled": true}}}
            }),
            json!({}),
            json!({}),
        )
        .unwrap();
        assert!(rt.config["provider"]["p"].is_object(), "providers mirror");
        assert!(rt.config["agent"]["reviewer"].is_object(), "agents mirror");
        assert_eq!(rt.config["mcp"]["s"]["enabled"], false);
        // The build agent carries the normalized v2 rule as an internal one.
        let build = rt
            .agent
            .iter()
            .find(|a| a["name"] == "build")
            .expect("build agent");
        assert!(
            build["permission"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["permission"] == "bash"
                    && r["pattern"] == "rm -rf *"
                    && r["action"] == "deny"),
            "v2 permission rule missing: {}",
            build["permission"]
        );
    }

    /// 2026-12-08: a plain v1 config must not echo an internal synthesized
    /// `permissions` rules array on /config (v1 Config is closed; freeze
    /// rejects the v2 key outright). The permission engine still gets the
    /// rule through build_agents.
    #[test]
    fn served_config_does_not_synthesize_internal_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let rt = Runtime::from_parts(
            dir.path(),
            json!({"permission": {"bash": "allow"}}),
            json!({}),
            json!({}),
        )
        .unwrap();
        assert!(
            rt.config.get("permissions").is_none(),
            "synthesized permissions leaked into the served config: {}",
            rt.config
        );
        let build = rt
            .agent
            .iter()
            .find(|a| a["name"] == "build")
            .expect("build agent");
        assert!(
            build["permission"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["permission"] == "bash" && r["action"] == "allow"),
            "permission engine still needs the derived rule: {}",
            build["permission"]
        );
        // A v2 document that really carries `permissions` keeps it served.
        let rt2 = Runtime::from_parts(
            dir.path(),
            json!({"permissions": [{"action": "bash", "resource": "*", "effect": "allow"}]}),
            json!({}),
            json!({}),
        )
        .unwrap();
        assert!(rt2.config["permissions"].is_array());
    }

    /// CI 2026-10-08: `serve` on a bare machine (no ~/.config/opencode) died
    /// at boot with "load runtime config" — a fresh install must start with
    /// defaults (upstream parity: config.ts logs "using defaults" and
    /// continues). The regression this guards: read_json(config)? was fatal.
    #[test]
    fn missing_global_config_reads_as_defaults_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("opencode.json");
        assert_eq!(read_global_config(&missing), json!({}));
    }

    #[test]
    fn corrupt_global_config_reads_as_defaults_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("opencode.json");
        std::fs::write(&bad, "{ not json").unwrap();
        assert_eq!(read_global_config(&bad), json!({}), "warn + defaults");
        assert!(bad.exists(), "server never deletes the user's config file");
    }

    #[test]
    fn valid_global_config_is_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("opencode.json");
        std::fs::write(&good, r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(read_global_config(&good)["theme"], "dark");
    }
}

#[cfg(test)]
mod config_variable_tests {
    use super::*;

    fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        }
    }

    /// Issue #28: `{env:VAR}` in the RAW config text is expanded before parse
    /// (upstream config/variable.ts:33). The reported symptom was a config
    /// provider reaching the upstream with `Authorization: Bearer ` because
    /// the token was never expanded.
    #[test]
    fn env_substitution_expands_before_parse() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("opencode.json");
        // Tests may mutate process env (the crate forbids unsafe only outside
        // cfg(test)); the variable name is unique to this test.
        unsafe { std::env::set_var("OCSERVE_TEST_FAKE_KEY", "secret-from-env") };
        std::fs::write(
            &p,
            r#"{"provider":{"fakeprov":{"options":{"baseURL":"http://127.0.0.1:4999/v1","apiKey":"{env:OCSERVE_TEST_FAKE_KEY}"}}}}"#,
        )
        .unwrap();
        let cfg = read_global_config(&p);
        assert_eq!(
            cfg.pointer("/provider/fakeprov/options/apiKey")
                .and_then(|v| v.as_str()),
            Some("secret-from-env"),
            "the raw text must be expanded before serde parses it"
        );
    }

    /// Literal keys pass through untouched (the issue's control: it is not
    /// only about `{env:}`).
    #[test]
    fn literal_keys_survive_expansion() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("opencode.json");
        std::fs::write(
            &p,
            r#"{"provider":{"p":{"options":{"apiKey":"secret-literal"}}}}"#,
        )
        .unwrap();
        let cfg = read_global_config(&p);
        assert_eq!(
            cfg.pointer("/provider/p/options/apiKey")
                .and_then(|v| v.as_str()),
            Some("secret-literal")
        );
    }

    /// `{file:path}` is resolved relative to the CONFIG's directory and the
    /// content is JSON-escaped, so quotes/newlines survive the parse (upstream
    /// JSON.stringify(content.trim()).slice(1,-1)).
    #[test]
    fn file_substitution_is_relative_and_escaped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("key.txt"), "  line1\"quoted\"\nline2  ").unwrap();
        let p = dir.path().join("opencode.json");
        std::fs::write(
            &p,
            r#"{"provider":{"p":{"options":{"apiKey":"{file:key.txt}"}}}}"#,
        )
        .unwrap();
        let cfg = read_global_config(&p);
        assert_eq!(
            cfg.pointer("/provider/p/options/apiKey")
                .and_then(|v| v.as_str()),
            Some("line1\"quoted\"\nline2"),
            "trimmed, JSON-escaped file content"
        );
    }

    /// Negative control that proves the expansion is load-bearing: the SAME
    /// bytes parsed without expansion resolve to the literal token, which is
    /// exactly the empty-Bearer symptom when the token is `{env:…}`.
    #[test]
    fn without_expansion_the_token_is_the_raw_placeholder() {
        let raw = r#"{"apiKey":"{env:OCSERVE_TEST_FAKE_KEY}"}"#;
        let unexpanded: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            unexpanded.get("apiKey").and_then(|v| v.as_str()),
            Some("{env:OCSERVE_TEST_FAKE_KEY}")
        );
        let expanded = expand_config_vars(
            raw,
            Path::new("."),
            &env_of(&[("OCSERVE_TEST_FAKE_KEY", "secret-from-env")]),
        )
        .unwrap();
        let v: Value = serde_json::from_str(&expanded).unwrap();
        assert_eq!(
            v.get("apiKey").and_then(|v| v.as_str()),
            Some("secret-from-env")
        );
    }

    /// A bad `{file:}` reference degrades to defaults loudly (same contract as
    /// a corrupt config: the drop-in boots; the reference is named). Named
    /// divergence D-CONFIG-VAR — upstream aborts the load.
    #[test]
    fn bad_file_reference_degrades_to_defaults_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("opencode.json");
        std::fs::write(
            &p,
            r#"{"provider":{"p":{"options":{"apiKey":"{file:missing.txt}"}}}}"#,
        )
        .unwrap();
        assert_eq!(read_global_config(&p), json!({}));
        assert!(p.exists(), "never deletes the user's config");
    }

    /// `~/` expands to HOME (upstream variable.ts:44).
    #[test]
    fn home_relative_file_reference_expands() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("k"), "homed").unwrap();
        let out = expand_config_vars("{file:~/k-not-here}", dir.path(), &|_| None);
        // unreadable -> Err naming the resolved HOME path
        let err = out.unwrap_err();
        assert!(err.contains("bad file reference"), "{err}");
    }
}

#[cfg(test)]
mod provider_key_tests {
    use super::*;

    /// Issue #28 root cause at the endpoint layer: a config provider with a
    /// baseURL and `options.apiKey` and NO auth-layer entry used to be built
    /// with `("", …)`. The registry must carry the config key.
    #[test]
    fn config_provider_key_reaches_the_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = json!({
            "provider": {"fakeprov": {
                "npm": "@ai-sdk/openai-compatible",
                "options": {"baseURL": "http://127.0.0.1:4999/v1", "apiKey": "secret-literal"},
                "models": {"m1": {"name": "M1"}}
            }}
        });
        let rt = Runtime::from_parts(dir.path(), cfg, json!({}), json!({})).unwrap();
        let reg = rt.llm_registry().unwrap();
        let (base, key) = reg.endpoints.get("fakeprov").expect("endpoint present");
        assert_eq!(base, "http://127.0.0.1:4999/v1");
        assert_eq!(key, "secret-literal", "config options.apiKey must be used");
    }

    /// Auth-layer keys still win over the config key (overlay > file > config).
    #[test]
    fn auth_layer_key_wins_over_config_key() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = json!({
            "provider": {"p": {"options": {"baseURL": "http://x.invalid/v1", "apiKey": "from-config"}}}
        });
        // llm_registry layers auth via load_auth(data_dir): auth.json + the
        // overlay in the data dir. Use the real path, not a struct field.
        std::fs::write(
            dir.path().join("auth-overlay.json"),
            r#"{"p":{"type":"api","key":"from-auth"}}"#,
        )
        .unwrap();
        let rt = Runtime::from_parts(dir.path(), cfg, json!({}), json!({})).unwrap();
        let reg = rt.llm_registry().unwrap();
        assert_eq!(reg.endpoints.get("p").unwrap().1, "from-auth");
    }

    /// OpenCode 2.x keeps active API keys in its shared `credential` table.
    /// The reader must project only active `key` rows (never OAuth) and keep
    /// the newest row when a foreign database briefly has duplicates.
    #[test]
    fn reads_only_active_key_credentials_from_opencode_database() {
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
        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active, time_updated)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                "inactive",
                "opencode-go",
                r#"{"type":"key","key":"old-inactive-key"}"#,
                0,
                1
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active, time_updated)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                "oauth",
                "github-copilot",
                r#"{"type":"oauth","access":"not-a-key"}"#,
                1,
                3
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active, time_updated)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                "active",
                "opencode-go",
                r#"{"type":"key","key":"current-active-key"}"#,
                1,
                2
            ],
        )
        .unwrap();
        drop(conn);

        let keys = match ocserve_store::opencode_credential_keys(&db) {
            ocserve_store::ForeignCredentialRead::Keys(k) => k,
            other => panic!("expected Keys, got {other:?}"),
        };
        assert_eq!(
            keys.get("opencode-go").map(String::as_str),
            Some("current-active-key")
        );
        assert!(
            !keys.contains_key("github-copilot"),
            "OAuth entries are skipped"
        );
    }

    #[test]
    fn openai_active_key_uses_builtin_endpoint_and_appears_in_v2_picker() {
        let dir = tempfile::tempdir().unwrap();
        let cache = json!({
            "openai": {
                "npm": "@ai-sdk/openai-compatible",
                "models": {"gpt-5": {"name": "GPT-5"}}
            }
        });
        let credentials = BTreeMap::from([("openai".to_string(), "openai-test-key".to_string())]);
        let rt = Runtime::from_parts_with_opencode_credentials(
            dir.path(),
            json!({}),
            json!({}),
            cache,
            credentials,
        )
        .unwrap();
        let registry = rt.llm_registry_from_auth(json!({})).unwrap();
        assert_eq!(
            registry.endpoints.get("openai"),
            Some(&(
                "https://api.openai.com/v1".to_string(),
                "openai-test-key".to_string(),
            )),
            "a saved OpenAI key needs the standard OpenAI-compatible endpoint"
        );
        let payloads = rt.into_payloads();
        let models = ocserve_http::v2::models_body(&payloads, &json!({"url": "test"}));
        assert!(models["data"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|model| model["providerID"] == "openai" && model["id"] == "gpt-5")
        }));
    }

    #[test]
    fn opencode_active_key_authenticates_and_connects_v2_model_picker() {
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
        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active, time_updated)
             VALUES (?1, ?2, ?3, 0, 1), (?4, ?2, ?5, 1, 2)",
            rusqlite::params![
                "old",
                "opencode-go",
                r#"{"type":"key","key":"inactive-key"}"#,
                "current",
                r#"{"type":"key","key":"current-active-key"}"#
            ],
        )
        .unwrap();
        drop(conn);
        let credentials = match ocserve_store::opencode_credential_keys(&db) {
            ocserve_store::ForeignCredentialRead::Keys(k) => k,
            other => panic!("expected Keys, got {other:?}"),
        };
        let cache = json!({
            "opencode-go": {
                "api": "https://opencode.ai/inference/go/openai/v1",
                "npm": "@ai-sdk/openai-compatible",
                "models": {"deepseek-v4.1-flash": {"name": "DeepSeek V4.1 Flash"}}
            }
        });
        let rt = Runtime::from_parts_with_opencode_credentials(
            dir.path(),
            json!({}),
            json!({}),
            cache,
            credentials,
        )
        .unwrap();
        let registry = rt
            .llm_registry_from_auth(json!({
                "opencode-go": {"type": "api", "key": "expired-legacy-key"}
            }))
            .unwrap();
        assert_eq!(
            registry.endpoints.get("opencode-go"),
            Some(&(
                "https://opencode.ai/inference/go/openai/v1".to_string(),
                "expired-legacy-key".to_string(),
            )),
            "per #63 precedence auth.json wins over the foreign DB; the foreign key still connects the picker below"
        );

        let payloads = rt.into_payloads();
        assert!(
            payloads.provider["connected"]
                .as_array()
                .is_some_and(|a| a.iter().any(|id| id == "opencode-go")),
            "current OpenCode credentials count as a connected provider"
        );
        let models = ocserve_http::v2::models_body(&payloads, &json!({"url": "test"}));
        assert!(
            models["data"].as_array().is_some_and(|a| {
                a.iter().any(|model| {
                    model["providerID"] == "opencode-go" && model["id"] == "deepseek-v4.1-flash"
                })
            }),
            "the provider's catalog models appear in the v2 picker"
        );
        let wire = serde_json::to_string(&models).unwrap();
        assert!(
            !wire.contains("current-active-key"),
            "the SQLite API key must not be returned on the v2 wire"
        );
        let provider_wire = serde_json::to_string(&payloads.provider).unwrap();
        assert!(
            !provider_wire.contains("current-active-key"),
            "the SQLite API key must not be projected into the v1 provider payload"
        );
        let config_wire = serde_json::to_string(&payloads.config_providers).unwrap();
        assert!(
            !config_wire.contains("current-active-key"),
            "the SQLite API key must not be projected into config providers"
        );
    }

    /// Third source (2.x): an ACTIVE key credential in OUR database feeds the
    /// provider, because opencode 2.x no longer writes auth.json.
    #[test]
    fn active_credential_table_key_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let db = ocserve_store::writer::db_path(dir.path());
        let w = ocserve_store::Writer::spawn(db.clone()).unwrap();
        ocserve_store::credential_create(
            &w,
            "cred_test",
            Some("fakeprov"),
            "default",
            &json!({"type": "key", "key": "from-credential-table"}).to_string(),
            true,
            1,
        )
        .unwrap();
        let cfg =
            json!({"provider": {"fakeprov": {"options": {"baseURL": "http://127.0.0.1:4999/v1"}}}});
        let rt = Runtime::from_parts(dir.path(), cfg, json!({}), json!({})).unwrap();
        let reg = rt.llm_registry().unwrap();
        assert_eq!(
            reg.endpoints.get("fakeprov").map(|(_, k)| k.as_str()),
            Some("from-credential-table")
        );
    }

    /// #63 precedence: config/auth keys and ocserve's own credential table
    /// all outrank the foreign OpenCode DB; the foreign key only fills a
    /// provider that has no key from any higher source, and never leaks
    /// into served provider payloads.
    #[test]
    fn foreign_credentials_are_lowest_precedence_and_never_leak() {
        let dir = tempfile::tempdir().unwrap();
        let db = ocserve_store::writer::db_path(dir.path());
        let w = ocserve_store::Writer::spawn(db.clone()).unwrap();
        // Own-table key for "ownprov".
        ocserve_store::credential_create(
            &w,
            "cred_own",
            Some("ownprov"),
            "default",
            &json!({"type": "key", "key": "own-table-key"}).to_string(),
            true,
            1,
        )
        .unwrap();
        let cfg = json!({
            "provider": {
                "cfgprov": {"options": {"baseURL": "http://127.0.0.1:4999/v1", "apiKey": "config-key"}},
                "authprov": {"options": {"baseURL": "http://127.0.0.1:4999/v1"}},
                "ownprov": {"options": {"baseURL": "http://127.0.0.1:4999/v1"}},
                "foreignprov": {"options": {"baseURL": "http://127.0.0.1:4999/v1"}}
            }
        });
        // llm_registry re-reads auth from disk (legacy + overlay), so the
        // auth.json-tier key arrives via the data-dir overlay.
        std::fs::write(
            dir.path().join("auth-overlay.json"),
            r#"{"authprov": {"key": "auth-json-key"}}"#,
        )
        .unwrap();
        let auth = json!({});
        let foreign: std::collections::BTreeMap<String, String> = [
            ("cfgprov".into(), "foreign-key".into()),
            ("authprov".into(), "foreign-key".into()),
            ("ownprov".into(), "foreign-key".into()),
            ("foreignprov".into(), "foreign-only-key".into()),
        ]
        .into_iter()
        .collect();
        let rt = Runtime::from_parts_with_opencode_credentials(
            dir.path(),
            cfg,
            auth,
            json!({}),
            foreign,
        )
        .unwrap();
        let reg = rt.llm_registry().unwrap();
        let key = |pid: &str| reg.endpoints.get(pid).map(|(_, k)| k.as_str());
        assert_eq!(key("cfgprov"), Some("config-key"), "config apiKey wins");
        assert_eq!(key("authprov"), Some("auth-json-key"), "auth.json wins");
        assert_eq!(key("ownprov"), Some("own-table-key"), "own table wins");
        assert_eq!(
            key("foreignprov"),
            Some("foreign-only-key"),
            "foreign fills when nothing else has a key"
        );
        let served = serde_json::to_string(&rt.provider).unwrap();
        assert!(
            !served.contains("foreign-only-key") && !served.contains("foreign-key"),
            "foreign keys must not leak into provider payloads"
        );
    }

    /// Built-in `opencode` keyless endpoint carries the `"public"` placeholder,
    /// not a credential: a foreign key must replace it, otherwise paid models
    /// stay advertised as keyed while requests authenticate as public.
    #[test]
    fn foreign_key_fills_opencode_public_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let cache = json!({
            "opencode": {
                "api": "https://opencode.ai/zen/v1",
                "npm": "@ai-sdk/openai-compatible",
                "models": {"free-model": {"name": "Free Model", "cost": {"input": 0, "output": 0}}}
            }
        });
        let foreign: std::collections::BTreeMap<String, String> =
            [("opencode".to_string(), "foreign-opencode-key".to_string())]
                .into_iter()
                .collect();
        let rt = Runtime::from_parts_with_opencode_credentials(
            dir.path(),
            json!({}),
            json!({}),
            cache,
            foreign,
        )
        .unwrap();
        let reg = rt.llm_registry().unwrap();
        assert_eq!(
            reg.endpoints.get("opencode").map(|(_, k)| k.as_str()),
            Some("foreign-opencode-key"),
            "foreign key must replace the keyless public placeholder"
        );
    }

    /// #63 criterion 8: a key that exists ONLY in the foreign OpenCode DB must
    /// reach a real provider request (stub sink on loopback). Builds the
    /// registry from a Runtime with the foreign map, then drives the same
    /// `Client` the prompt loop constructs and asserts the bearer on the wire.
    #[tokio::test]
    async fn foreign_key_reaches_the_provider_request() {
        use tokio::io::AsyncReadExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut got = String::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    got.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if got.contains("\r\n\r\n") || n == 0 {
                        break;
                    }
                }
                let _ = tx.send(got);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let cfg = json!({
            "provider": {"fakeprov": {
                "npm": "@ai-sdk/openai-compatible",
                "options": {"baseURL": format!("http://{addr}/v1")},
                "models": {"m1": {"name": "M1"}}
            }}
        });
        let foreign: std::collections::BTreeMap<String, String> = [(
            "fakeprov".to_string(),
            "foreign-only-key-from-db".to_string(),
        )]
        .into_iter()
        .collect();
        let rt = Runtime::from_parts_with_opencode_credentials(
            dir.path(),
            cfg,
            json!({}),
            json!({}),
            foreign,
        )
        .unwrap();
        let reg = rt.llm_registry().unwrap();
        let (base, key) = reg
            .endpoints
            .get("fakeprov")
            .expect("foreign-only provider gets an endpoint")
            .clone();
        assert_eq!(key, "foreign-only-key-from-db");
        let client = ocserve_llm::Client::new(base, key);
        let _ = client
            .chat_stream(
                "m1",
                &[ocserve_llm::ChatMessage::text("user", "hi")],
                &ocserve_llm::ChatOpts::default(),
                None,
                None,
            )
            .await;
        let req = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .expect("provider request captured")
            .unwrap();
        let lower = req.to_ascii_lowercase();
        assert!(
            lower.contains("authorization: bearer foreign-only-key-from-db"),
            "foreign DB key must be the provider request bearer:\n{req}"
        );
    }

    /// Kill switch suppresses the foreign read itself, not just parsing:
    /// with enabled=false the DB is never consulted.
    #[test]
    fn foreign_credentials_kill_switch_suppresses_read() {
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
        conn.execute(
            "INSERT INTO credential (id, integration_id, value, active, time_updated)
             VALUES ('k', 'opencode-go', ?1, 1, 1)",
            rusqlite::params![r#"{"type":"key","key":"secret-key"}"#],
        )
        .unwrap();
        drop(conn);
        assert!(read_opencode_credentials(&db, false).is_empty());
        assert_eq!(
            read_opencode_credentials(&db, true)
                .get("opencode-go")
                .map(String::as_str),
            Some("secret-key")
        );
    }

    /// #63 kill switch: OCSERVE_OPENCODE_CREDENTIALS=0 disables the foreign
    /// read entirely (pure helper so parallel tests cannot race on env).
    #[test]
    fn foreign_credentials_kill_switch_parses() {
        for off in ["0", "false", "off", "no", " 0 ", " false "] {
            assert!(
                !foreign_credentials_enabled(Some(off.to_string())),
                "{off:?} must disable the foreign read"
            );
        }
        for on in ["1", "yes", " true "] {
            assert!(
                foreign_credentials_enabled(Some(on.to_string())),
                "{on:?} must keep the foreign read on"
            );
        }
        assert!(foreign_credentials_enabled(None));
    }

    /// OAuth-typed credentials are not bearer keys and must be skipped.
    #[test]
    fn oauth_credential_is_not_treated_as_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let db = ocserve_store::writer::db_path(dir.path());
        let w = ocserve_store::Writer::spawn(db.clone()).unwrap();
        ocserve_store::credential_create(
            &w,
            "cred_oauth",
            Some("fakeprov"),
            "default",
            &json!({"type": "oauth", "access": "a", "refresh": "r", "expires": 0}).to_string(),
            true,
            1,
        )
        .unwrap();
        let keys = credential_keys(dir.path());
        assert!(keys.is_empty(), "oauth entries are skipped");
    }

    /// The exact reported shape end-to-end at the registry boundary:
    /// `{env:VAR}` in config, env set, no auth file, no overlay.
    #[test]
    fn env_token_from_config_reaches_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("OCSERVE_TEST_ISSUE28", "secret-from-env") };
        let p = dir.path().join("opencode.json");
        std::fs::write(
            &p,
            r#"{"provider":{"fakeprov":{"options":{"baseURL":"http://127.0.0.1:4999/v1","apiKey":"{env:OCSERVE_TEST_ISSUE28}"}}}}"#,
        )
        .unwrap();
        let cfg = read_global_config(&p);
        let rt = Runtime::from_parts(dir.path(), cfg, json!({}), json!({})).unwrap();
        let reg = rt.llm_registry().unwrap();
        assert_eq!(
            reg.endpoints.get("fakeprov").map(|(_, k)| k.as_str()),
            Some("secret-from-env")
        );
    }
}

#[cfg(test)]
mod catalog_selfheal_tests {
    use super::*;

    /// TESTING §1.6 class (2026-10-05): load_for did `read_json(cache)?` —
    /// a corrupt/unreadable models catalog FAILED BOOT, where upstream's
    /// models-dev.ts loadFromDisk deletes the file and refetches. The read
    /// must be fail-open + self-healing, never fatal.
    #[test]
    fn corrupt_models_catalog_self_heals_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let corrupt = dir.path().join("models.json");
        std::fs::write(&corrupt, "{ definitely not json").unwrap();
        let v = read_catalog(&corrupt);
        assert_eq!(v, json!({}), "corrupt catalog reads as empty, not Err");
        assert!(
            !corrupt.exists(),
            "corrupt file removed so the hourly refresh refetches (upstream parity)"
        );

        // valid file: parsed and KEPT (no over-eager deletion)
        let valid = dir.path().join("models2.json");
        std::fs::write(&valid, r#"{"deepseek": {"name": "DeepSeek"}}"#).unwrap();
        let v2 = read_catalog(&valid);
        assert_eq!(
            v2.pointer("/deepseek/name").and_then(|x| x.as_str()),
            Some("DeepSeek")
        );
        assert!(valid.exists(), "healthy catalog must survive");

        // missing file: empty, no error, nothing to remove
        let missing = dir.path().join("nope.json");
        assert_eq!(read_catalog(&missing), json!({}));
    }
}

#[cfg(test)]
mod config_hook_tests {
    use super::*;

    /// `plugin_origins` is hook INPUT only. It carries an absolute home path
    /// and is not a wire key; `from_config` is what turns a hook result into
    /// served payloads, so it must strip it (2026-10-23 security review M-5).
    #[test]
    fn plugin_origins_is_stripped_from_served_config() {
        let dir = std::env::temp_dir().join(format!(
            "ocserve-origins-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = json!({
            "plugin_origins": [{"spec": "x", "source": "/var/tmp/opencode/.config/opencode", "scope": "global"}],
            "model": "p/m",
        });
        let rt = Runtime::from_config_with_foreign_db(&dir, raw, Some(&dir.join("no.db")))
            .expect("derive");
        assert!(
            rt.config.get("plugin_origins").is_none(),
            "hook-only key leaked into the served payload: {}",
            rt.config
        );
        for k in ["agent", "command", "mode"] {
            assert!(rt.config.get(k).is_some(), "missing pair-gate key {k}");
        }
    }
}

#[cfg(test)]
mod registry_catalog_tests {
    use super::*;

    /// A1 (2026-10-05 OOM postmortem): llm_registry must reuse the catalog
    /// load_for already parsed. The fixture API differs from disk on purpose
    /// — if registry re-read models.json it would return models.opencode.ai
    /// and this test goes red.
    #[test]
    fn llm_registry_uses_stored_catalog_not_a_second_disk_read() {
        let dir = tempfile::tempdir().unwrap();
        let rt = Runtime {
            data_dir: dir.path().to_path_buf(),
            opencode_credentials: BTreeMap::new(),
            config: json!({}),
            catalog: json!({"opencode": {"api": "https://from-stored.invalid"}}),
            agent: vec![],
            api_agent: vec![],
            command: vec![],
            config_providers: json!({}),
            provider: json!({}),
            console: json!({}),
            capabilities: json!({}),
        };
        let reg = rt.llm_registry().expect("registry builds");
        let ep = reg
            .endpoints
            .get("opencode")
            .expect("keyless endpoint installs");
        assert_eq!(ep.0, "https://from-stored.invalid", "stored catalog wins");
        assert_eq!(ep.1, "public", "keyless default");
    }

    /// C (PR #62 review): a provider known ONLY through the credential table
    /// must resolve an endpoint through the SAME shared rule as every other
    /// provider. Before the fix the branch read `/provider/{pid}/options/
    /// baseURL` only, so `/api/provider` listed the provider with its models
    /// while every prompt answered "no endpoint configured" (reproduced on
    /// main, so this is a pre-existing bug, not a #62 regression).
    /// Planted control: restore the baseURL-only branch and the catalog-derived
    /// endpoint assertion goes red.
    #[test]
    fn credential_only_provider_resolves_its_catalog_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let db = ocserve_store::writer::db_path(dir.path());
        let _w = ocserve_store::Writer::spawn(db.clone()).unwrap();
        ocserve_store::credential_create(
            &std::sync::Arc::new(ocserve_store::Writer::spawn(db.clone()).unwrap()),
            "cred_test_1",
            Some("mistral"),
            "default",
            r#"{"type":"key","key":"sk-m"}"#,
            true,
            1,
        )
        .unwrap();
        let rt = Runtime {
            data_dir: dir.path().to_path_buf(),
            opencode_credentials: std::collections::BTreeMap::new(),
            config: json!({}), // no provider entry
            catalog: json!({                      // catalog carries the endpoint
                "mistral": {"api": "https://api.mistral.ai/v1",
                            "npm": "@ai-sdk/mistral",
                            "models": {"large": {"id": "large"}}}
            }),
            agent: vec![],
            api_agent: vec![],
            command: vec![],
            config_providers: json!({}),
            provider: json!({}),
            console: json!({}),
            capabilities: json!({}),
        };
        let reg = rt.llm_registry().expect("registry builds");
        let ep = reg
            .endpoints
            .get("mistral")
            .expect("credential-only provider must get an endpoint");
        assert_eq!(ep.0, "https://api.mistral.ai/v1", "catalog api wins");
        assert_eq!(ep.1, "sk-m", "credential key attached");
    }
}

#[cfg(test)]
mod env_config_tests {
    use super::*;

    /// The Paseo regression (2026-11-09): a launcher injects its plugin tuple
    /// through OPENCODE_CONFIG_CONTENT. It must reach the merged config — and
    /// it must win over the on-disk config (upstream merges it last, local).
    #[test]
    fn content_is_merged_last_and_wins() {
        let dir = tempfile::tempdir().unwrap();
        let content = r#"{"plugin":[["file:///tmp/paseo-bridge.mjs",{"baseUrl":"http://127.0.0.1:6767","token":"t"}]],"model":"x/y"}"#;
        let cfg = layer_env_config(
            json!({"model": "stale/old", "theme": "dark"}),
            None,
            Some(content),
            dir.path(),
        )
        .unwrap();
        assert_eq!(cfg["model"], "x/y", "explicit content wins over the file");
        assert_eq!(cfg["theme"], "dark", "unrelated file keys survive");
        assert_eq!(
            cfg["plugin"][0][0], "file:///tmp/paseo-bridge.mjs",
            "the plugin tuple reaches the config the loader reads"
        );
    }

    /// Plugin declarations accumulate across layers (upstream mergePluginOrigins):
    /// a launcher's bridge must be ADDED, not replace the plugins the user
    /// already declared in opencode.json. Same for the v2 `plugins` key.
    #[test]
    fn plugin_declarations_accumulate_across_layers() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = layer_env_config(
            json!({"plugin": ["from-file"], "plugins": [{"package": "v2-from-file"}]}),
            None,
            Some(r#"{"plugin":["from-content"],"plugins":[{"package":"v2-from-content"}]}"#),
            dir.path(),
        )
        .unwrap();
        assert_eq!(cfg["plugin"], json!(["from-file", "from-content"]));
        assert_eq!(
            cfg["plugins"],
            json!([{"package": "v2-from-file"}, {"package": "v2-from-content"}])
        );
    }

    /// Anti-theater wiring test: the env inputs must reach the PLUGIN LIST, not
    /// just the merge helper. This is the exact Paseo path (file:// tuple in
    /// OPENCODE_CONFIG_CONTENT). Deleting the `layer_env_config` call in
    /// load_for_with makes this red.
    #[test]
    fn load_for_with_env_reaches_the_plugin_list() {
        let dir = tempfile::tempdir().unwrap();
        let empty_cfg = dir.path().join("cfgdir");
        std::fs::create_dir_all(&empty_cfg).unwrap();
        let rt = Runtime::load_for_with(
            dir.path(),
            None,
            Some(
                r#"{"plugin":[["file:///tmp/paseo-bridge.mjs",{"baseUrl":"http://127.0.0.1:6767","token":"t"}]]}"#
                    .into(),
            ),
            Some(empty_cfg),
            Some(dir.path()),
        )
        .unwrap();
        let specs = crate::plugin_specs(&rt.config);
        assert_eq!(specs.len(), 1, "{specs:?}");
        assert_eq!(specs[0].0, "file:///tmp/paseo-bridge.mjs");
        assert_eq!(specs[0].1["baseUrl"], "http://127.0.0.1:6767");
    }

    /// OPENCODE_CONFIG (file) and OPENCODE_CONFIG_CONTENT (inline) layer in
    /// upstream order: scalars from content win, plugin lists from both survive.
    #[test]
    fn explicit_file_and_content_layer_in_upstream_order() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("explicit.json");
        std::fs::write(&file, r#"{"model":"from/file","plugin":["file-plugin"]}"#).unwrap();
        let empty_cfg = dir.path().join("cfgdir");
        std::fs::create_dir_all(&empty_cfg).unwrap();
        // The developer's real overlay must NOT leak in; the seam's own
        // overlay must be the one applied.
        std::fs::write(
            dir.path().join("ocserve-overlay.json"),
            r#"{"__seam_overlay": true}"#,
        )
        .unwrap();
        let rt = Runtime::load_for_with(
            dir.path(),
            Some(file),
            Some(r#"{"model":"from/content","plugin":["content-plugin"]}"#.into()),
            Some(empty_cfg),
            Some(dir.path()),
        )
        .unwrap();
        assert_eq!(rt.config["model"], "from/content");
        assert_eq!(
            rt.config["__seam_overlay"], true,
            "the seam's overlay is applied, so no ambient ~/.config/ocserve leak"
        );
        let specs = crate::plugin_specs(&rt.config);
        let names: Vec<&str> = specs.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(names, vec!["file-plugin", "content-plugin"]);
    }

    /// Negative control for the silent-drop class: malformed injected config
    /// is a loud error, not an ignored variable. (Old behavior: any value of
    /// OPENCODE_CONFIG_CONTENT was never read at all.)
    #[test]
    fn corrupt_content_is_a_loud_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = layer_env_config(json!({}), None, Some("{ not json"), dir.path()).unwrap_err();
        assert!(
            format!("{err:#}").contains("OPENCODE_CONFIG_CONTENT"),
            "{err:#}"
        );
        let err = layer_env_config(json!({}), None, Some("[]"), dir.path()).unwrap_err();
        assert!(format!("{err:#}").contains("JSON object"), "{err:#}");
    }

    /// OPENCODE_CONFIG file: missing warns + contributes nothing (upstream
    /// readConfigFile returns undefined); a valid file merges; corrupt is fatal.
    #[test]
    fn explicit_config_file_layers_and_missing_is_harmless() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("explicit.json");
        std::fs::write(&file, r#"{"models":{"p":{"m":{}}}}"#).unwrap();
        let cfg = layer_env_config(
            json!({"theme": "dark"}),
            Some(file.clone()),
            None,
            dir.path(),
        )
        .unwrap();
        assert_eq!(cfg["theme"], "dark");
        assert!(cfg.pointer("/models/p/m").is_some());

        let missing = dir.path().join("nope.json");
        let cfg =
            layer_env_config(json!({"theme": "dark"}), Some(missing), None, dir.path()).unwrap();
        assert_eq!(cfg["theme"], "dark", "missing file changes nothing");

        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{").unwrap();
        assert!(
            layer_env_config(json!({}), Some(bad), None, dir.path()).is_err(),
            "a corrupt explicit config must fail loudly"
        );
    }
}

#[cfg(test)]
mod catalog_scope_tests {
    use super::*;

    fn write_catalog(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let p = dir.path().join("models.json");
        std::fs::write(
            &p,
            r#"{
              "configured": {"name":"Configured","npm":"@ai-sdk/openai-compatible","api":"https://c.invalid","env":["UNSET_CATALOG_ENV_A"],"models":{"m1":{"id":"m1","name":"M1"}}},
              "authed":     {"name":"Authed","env":["UNSET_CATALOG_ENV_B"],"models":{"m1":{"id":"m1","name":"M1"}}},
              "envonly":    {"name":"EnvOnly","env":["OCSERVE_TEST_CATALOG_ENV"],"models":{"m1":{"id":"m1","name":"M1"}}},
              "stranger":   {"name":"Stranger","env":["UNSET_CATALOG_ENV_C"],"models":{"m1":{"id":"m1","name":"M1"}}}
            }"#,
        )
        .unwrap();
        p
    }

    /// The scoped parse keeps config/auth/credential/model-pin providers and
    /// any provider whose catalog `env` names a set variable; everything else
    /// is dropped BEFORE it is retained.
    ///
    /// CONTROL: `read_catalog` (the full parse) keeps all four — asserted in
    /// the same test, so a filter that silently did nothing fails here.
    #[test]
    fn scoped_catalog_drops_unconfigured_providers() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_catalog(&dir);

        // SAFETY: unique test-only variable; no other test reads this name.
        unsafe { std::env::set_var("OCSERVE_TEST_CATALOG_ENV", "1") };
        let keep = catalog_keep_set(
            &json!({"provider": {"configured": {}}, "model": "authed/m1"}),
            &json!({}),
            dir.path(),
        );
        assert!(keep.contains("configured"));
        assert!(keep.contains("authed"));
        assert!(keep.contains("opencode"), "built-in tier stays");

        let full = read_catalog(&path);
        assert_eq!(
            full.as_object().unwrap().len(),
            4,
            "control: full parse keeps all"
        );

        let scoped = read_scoped_catalog(&path, &keep).unwrap();
        for kept in ["configured", "authed", "envonly"] {
            assert!(
                scoped.pointer(&format!("/{kept}/models/m1")).is_some(),
                "{kept} must keep its model bodies"
            );
        }
        // Discovery survives: the provider itself remains, as a metadata stub.
        assert_eq!(
            scoped.pointer("/stranger/name").and_then(Value::as_str),
            Some("Stranger"),
            "the connect UI still sees the provider"
        );
        assert_eq!(
            scoped
                .pointer("/stranger/models")
                .and_then(Value::as_object),
            Some(&serde_json::Map::new()),
            "an unconfigured provider retains no model bodies"
        );
        unsafe { std::env::remove_var("OCSERVE_TEST_CATALOG_ENV") };
    }

    /// The default scope is `configured`; the switch restores the full
    /// catalog. Pure predicate check (no process-env mutation here: the
    /// switch read is shared with the boot path and tested by the parse test
    /// above, which proves the scoped path is the default branch).
    #[test]
    fn scoped_parse_keeps_the_served_models_of_a_kept_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        std::fs::write(
            &path,
            r#"{"p":{"name":"P","env":[],"models":{"m1":{"id":"m1","name":"M1"}}}}"#,
        )
        .unwrap();
        let keep: std::collections::HashSet<String> = ["p".to_string()].into_iter().collect();
        let v = read_scoped_catalog(&path, &keep).unwrap();
        assert_eq!(
            v.pointer("/p/models/m1/name").and_then(Value::as_str),
            Some("M1")
        );
    }
    // ---- PR #62 review: the stub parse must never be stricter than the full
    // parse, and a scoped failure must never delete the catalog. ----

    /// Every shape a models.dev provider field can take. The scoped stub used
    /// to type `env` as `Vec<String>`, so ONE wrong-typed provider anywhere in
    /// the file aborted the whole document; these are exactly the shapes I
    /// measured diverging (`scoped=false, full=true`) before the fix.
    #[test]
    fn provider_meta_tolerance_matches_full_parse() {
        let shapes = [
            r#"{"env":null}"#,
            r#"{"env":"NOT_A_LIST"}"#,
            r#"{"env":{"a":1}}"#,
            r#"{"env":[null]}"#,
            r#"{"env":[42]}"#,
            r#"{"name":42}"#,
            r#"{"name":{"a":1}}"#,
            r#"{"api":{"a":1}}"#,
            r#"{"npm":7}"#,
            r#"{}"#,
            r#"{"env":[],"name":"N","npm":"n","api":"u"}"#,
        ];
        let dir = tempfile::tempdir().unwrap();
        let mut keep = std::collections::HashSet::new();
        keep.insert("keep".to_string());
        for (i, extra) in shapes.iter().enumerate() {
            let extra: Value = serde_json::from_str(extra).unwrap();
            let mut odd = serde_json::json!({
                "name": "E", "npm": "x", "api": "y", "env": [],
                "models": {"m": {"id": "m"}}
            });
            for (k, v) in extra.as_object().unwrap() {
                odd[k] = v.clone();
            }
            let doc = serde_json::json!({
                "keep": {"name":"K","env":[],"models":{"m":{"id":"m"}}},
                "odd": odd,
            });
            let p = dir.path().join(format!("shape{i}.json"));
            std::fs::write(&p, doc.to_string()).unwrap();
            let scoped = read_scoped_catalog(&p, &keep);
            assert!(
                scoped.is_ok(),
                "shape {i} ({extra}) must not fail the scoped pass: {scoped:?}"
            );
            let v = scoped.unwrap();
            assert!(
                v.pointer("/keep/models/m").is_some(),
                "shape {i} dropped the kept models"
            );
        }
    }

    /// `load_catalog` must keep every provider even when a stub has a
    /// wrong-typed field. Planted control: restore `env: Vec<String>` in
    /// `ProviderMeta` and this returns `{}` (the whole document aborted).
    #[test]
    fn load_catalog_tolerates_a_wrong_typed_stub_field() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("models.json");
        std::fs::write(
            &p,
            r#"{"keep":{"name":"K","env":[],"models":{"m":{"id":"m"}}},"odd":{"env":null}}"#,
        )
        .unwrap();
        let cfg = serde_json::json!({"provider": {"keep": {}}});
        let got = load_catalog(&p, &cfg, &serde_json::json!({}), dir.path());
        assert!(got.get("keep").is_some(), "kept provider missing: {got}");
        assert!(got.get("odd").is_some(), "stub provider missing: {got}");
        assert!(
            p.exists(),
            "a readable catalog must never be deleted: {got}"
        );
    }

    /// The self-heal must not delete a catalog the operator pinned.
    #[test]
    fn self_heal_keeps_an_operator_pinned_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("operator.json");
        std::fs::write(&p, "{ this is not json").unwrap();
        // SAFETY: test-local env mutation on a path unique to this run.
        unsafe { std::env::set_var("OPENCODE_MODELS_PATH", &p) };
        let v = read_catalog(&p);
        unsafe { std::env::remove_var("OPENCODE_MODELS_PATH") };
        assert_eq!(v, serde_json::json!({}));
        assert!(p.exists(), "operator-pinned catalog was deleted");
    }

    /// Control for the delete path: an UNPINNED corrupt cache is still removed
    /// (upstream parity), so the guard above is not simply disabling self-heal.
    #[test]
    fn self_heal_still_removes_an_unpinned_corrupt_cache() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cache.json");
        std::fs::write(&p, "{ this is not json").unwrap();
        let v = read_catalog(&p);
        assert_eq!(v, serde_json::json!({}));
        assert!(
            !p.exists(),
            "unpinned corrupt cache should be removed for refetch"
        );
    }

    /// The fallback itself: a scoped parser that errors must yield the FULL
    /// catalog and must never delete the file. Planted control: replace the
    /// `read_catalog(path)` fallback with `json!({})` and this goes red.
    #[test]
    fn scoped_failure_falls_back_to_the_full_parse() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("models.json");
        std::fs::write(
            &p,
            r#"{"keep":{"name":"K","env":[],"models":{"m":{"id":"m"}}},"other":{"name":"O","env":[],"models":{"m":{"id":"m"}}}}"#,
        )
        .unwrap();
        let keep: std::collections::HashSet<String> = ["keep".to_string()].into_iter().collect();
        let got = scope_with_fallback(&p, &keep, |_, _| anyhow::bail!("injected scoped failure"));
        assert_eq!(
            got.get("keep").and_then(|v| v.get("name")),
            Some(&serde_json::json!("K"))
        );
        assert_eq!(
            got.get("other").and_then(|v| v.get("name")),
            Some(&serde_json::json!("O")),
            "fallback must serve the FULL catalog, not a subset: {got}"
        );
        assert!(p.exists(), "a fallback must never delete the catalog");
    }
}
