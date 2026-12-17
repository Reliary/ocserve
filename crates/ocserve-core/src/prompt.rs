//! Sync prompt runner: POST /session/{id}/message semantics (captured live,
//! testdata/m2/session_fixture.json + prompt_response.json + tool_fixture).
//!
//! M2b: multi-step loop — stream → tool calls → permission gate → execute →
//! persist tool parts → next turn → final message. All assistants parent the
//! user message (fixture fact). Durable events carry sync twins (per-session
//! seq, seeded once).

use crate::event::{EventBus, durable_frame, frame, sync_frame};
use crate::ids::{msg_id, prt_id};
use crate::permission::PermissionGate;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use ocserve_llm::{ChatMessage, Client, StreamEvent, ToolCallAssembler, Usage};
use ocserve_store::{BlobStore, insert_message};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone)]
pub struct LlmEndpoint {
    pub base_url: String,
    pub api_key: String,
    /// (input, output, cache_read) USD per MTok — None → cost 0.
    pub pricing: Option<(f64, f64, f64)>,
}

#[derive(Clone)]
pub struct PromptContext {
    pub db: PathBuf,
    pub blobs: Arc<BlobStore>,
    pub bus: EventBus,
    pub directory: String,
    /// Session default agent (payload.agent overrides per prompt).
    pub agent: String,
    pub system: String,
    pub endpoint: LlmEndpoint,
    pub model_id: String,
    pub provider_id: String,
    /// The model's INPUT modalities (`["text"]`, `["text","image"]`, …).
    /// Upstream `unsupportedParts` (provider/transform.ts:409) replaces a
    /// media part with an explanatory TEXT part when the model cannot read that
    /// modality, so the turn degrades instead of failing at the provider.
    /// Empty = unknown, treated as text-only.
    pub modalities: Vec<String>,
    /// Selected variant (upstream Session.model.variant), resolved at request
    /// time. `None` and `"default"` are equivalent (upstream's `?? "default"`
    /// comparison and its `!== "default"` gate for the provider options).
    pub variant: Option<String>,
    /// `model.variants[variant]` from the provider payload — the exact options
    /// upstream merges LAST into the request (llm/request.ts:82,111-118).
    /// Empty when the variant is absent or the model declares none.
    pub variant_options: serde_json::Value,
    /// Agent permission rules (v1 {permission, pattern, action}, last wins).
    pub rules: Vec<ocserve_tools::Rule>,
    /// Advertise the OpenCode v2 tool surface (`shell`, `subagent`, `patch`,
    /// `websearch`) instead of the v1 one (`bash`, `task`). Set from the same
    /// `OCSERVE_V2` flag that turns on the v2 API, so a v2 client gets the tool
    /// names it knows.
    pub v2_tools: bool,
    /// Permission rendezvous (ask → event → reply).
    pub gate: Arc<PermissionGate>,
    /// MCP hub (M4a): namespaced tools merged into the provider tool list.
    pub mcp: Option<Arc<ocserve_mcp::McpHub>>,
    /// Plugin sidecar (M4b): hook dispatch (v1 names, e.g. tool.execute.after).
    pub plugins: Option<Arc<tokio::sync::Mutex<ocserve_plugin::Sidecar>>>,
    /// Question rendezvous (v1 Question service): `question` tool gate.
    pub questions: Arc<crate::question::QuestionGate>,
    /// v2 form-service bridge (`None` under v1). Present when the server runs
    /// with `OCSERVE_V2=1`: v2 clients only consume the `form.*` surface, so
    /// the `question` tool must ask there instead of the invisible v1
    /// `question.asked` event. See `question_via_form`.
    pub forms: Option<Arc<crate::form::FormGate>>,
    /// Skills for the system-prompt block and the `skill` tool: name,
    /// description, location, content (K-CAPDIFF).
    pub skills: Vec<(String, String, String, String)>,
    /// model limit block from the catalog (M6: compaction trigger math).
    pub model_limit: serde_json::Value,
    /// K-AUTONOMY: hard round cap for this run (0 = unlimited). Resolved
    /// ONCE from env at AppState construction (sound for parallel tests;
    /// changing it needs a restart, like provider_stall).
    pub max_rounds: usize,
    /// K-AUTONOMY: hard USD ceiling for this run (0.0 = off).
    pub cost_ceiling: f64,
    /// compaction config (shared opencode.json `compaction` section).
    pub compaction: crate::compact::CompactionCfg,
    /// system prompt for compaction requests (hidden `compaction` agent).
    pub compaction_system: String,
    /// File snapshots (SNAPSHOT.md): `None` when disabled. Captures the
    /// worktree before a turn, records tool changes as `patch` parts, and
    /// restores files on revert.
    pub snapshots: Option<crate::snapshot::Snapshots>,
    /// K-TASK: max subagent nesting depth (config `subagent_depth`, default 1).
    /// The `task` tool refuses to spawn a child when the parent's ancestor
    /// count already equals this.
    pub subagent_depth: u32,
    /// K-TASK: configured agents (v1 `Agent.Info` shape) — the `task` tool
    /// resolves `subagent_type` against `mode == "subagent"` entries here.
    pub agent_catalog: Vec<serde_json::Value>,
}

/// Upstream's ingest-time expansion of a `text/plain` data-URL attachment
/// (prompt.ts:795-810): a synthetic "Called the Read tool …" line and the
/// decoded body, both persisted as synthetic text parts BEFORE the file part.
/// Without it the text was dropped entirely — the provider converter ignores
/// text/plain file parts, so a pasted `.txt` reached the model as nothing.
fn expand_text_attachment(part: &Value) -> Option<(String, String)> {
    if part["mime"].as_str()? != "text/plain" {
        return None;
    }
    let url = part["url"].as_str()?;
    let b64 = url.strip_prefix("data:")?;
    let (_, payload) = b64.split_once(',')?;
    let bytes = base64_decode(payload)?;
    let text = String::from_utf8(bytes).ok()?;
    let file_path = part["filename"].as_str().unwrap_or("");
    Some((
        format!(
            "Called the Read tool with the following input: {}",
            json!({"filePath": file_path})
        ),
        text,
    ))
}

/// Minimal standard base64 decode (the attachment path only; no padding
/// edge cases beyond what a data URL carries).
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for c in s.bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let v = T.iter().position(|x| *x == c)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

/// `mimeToModality` (upstream util/media): the provider content modality a
/// MIME type maps to, or None for types that are not media at all.
fn mime_to_modality(mime: &str) -> Option<&'static str> {
    if mime.starts_with("image/") {
        Some("image")
    } else if mime.starts_with("audio/") {
        Some("audio")
    } else if mime.starts_with("video/") {
        Some("video")
    } else if mime == "application/pdf" {
        Some("pdf")
    } else {
        None
    }
}

/// Split a stored `data:` URL into `(media type, base64 payload)`.
///
/// Mirrors the AI SDK's `splitDataUrl` (`ai@6`: header before the first `,`,
/// mime before the first `;`), which is what upstream's conversion uses. The
/// URL's own header wins over the file part's `mime` field upstream; callers
/// fall back to `mime` only when the header is absent.
fn split_data_url(url: &str) -> Option<(String, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (header, payload) = rest.split_once(',')?;
    let mime = header.split(';').next().unwrap_or("").trim();
    if mime.is_empty() {
        return None;
    }
    Some((mime.to_string(), payload))
}

/// Encode one stored file part as the content part the openai-compatible
/// provider actually expects.
///
/// The AI SDK has TWO shapes: the UI/`ModelMessage` file part
/// (`{type:"file", url, mediaType, filename}`) that upstream builds in
/// `message-v2.ts`, and the wire part that
/// `@ai-sdk/openai-compatible@2.0.41` derives from it (`dist/index.js:152`):
///
///   image/*        -> {type:"image_url", image_url:{url:"data:<mime>;base64,<payload>"}}
///   application/pdf -> {type:"file", file:{filename, file_data:"data:application/pdf;base64,<payload>"}}
///   audio/wav|mp3|mpeg -> {type:"input_audio", input_audio:{data, format}}
///   text/*         -> {type:"text", text:<decoded payload>}
///   anything else  -> throws (the whole turn fails)
///
/// 0.7.4 sent the UI shape straight to the provider, so every image turn was
/// rejected by the gateway ("file content parts are not supported here; send
/// the image as an image_url part") — found on a live session 2026-11-18.
fn provider_media_part(part: &Value) -> Result<Value, String> {
    let fallback_mime = part["mime"].as_str().unwrap_or("");
    let url = part["url"].as_str().unwrap_or("");
    let Some((header_mime, payload)) = split_data_url(url) else {
        return Err(if fallback_mime.is_empty() {
            "unknown".to_string()
        } else {
            fallback_mime.to_string()
        });
    };
    let mime = if header_mime.is_empty() {
        fallback_mime.to_string()
    } else {
        header_mime
    };
    if mime.starts_with("image/") {
        // SDK: a wildcard image type is sent as jpeg.
        let mime = if mime == "image/*" {
            "image/jpeg"
        } else {
            &mime
        };
        return Ok(json!({
            "type": "image_url",
            "image_url": {"url": format!("data:{mime};base64,{payload}")},
        }));
    }
    if mime == "application/pdf" {
        let filename = part["filename"]
            .as_str()
            .filter(|f| !f.is_empty())
            .unwrap_or("document.pdf");
        return Ok(json!({
            "type": "file",
            "file": {
                "filename": filename,
                "file_data": format!("data:application/pdf;base64,{payload}"),
            },
        }));
    }
    if mime.starts_with("audio/") {
        let format = match mime.as_str() {
            "audio/wav" => "wav",
            // SDK accepts both spellings for mp3.
            "audio/mp3" | "audio/mpeg" => "mp3",
            _ => return Err(mime),
        };
        return Ok(json!({
            "type": "input_audio",
            "input_audio": {"data": payload, "format": format},
        }));
    }
    if mime.starts_with("text/") {
        let Some(bytes) = base64_decode(payload) else {
            return Err(mime);
        };
        return Ok(json!({
            "type": "text",
            "text": String::from_utf8_lossy(&bytes),
        }));
    }
    Err(mime)
}

/// `track()` off the tokio workers (git shells out — the F1 convoy rule).
/// Times the operation and records `ocserve_snapshot_ops_seconds{op=track}` +
/// `ocserve_snapshot_capture_total{result}` (SNAPSHOT.md §4; A1 evidence).
async fn snap_track(ctx: &PromptContext) -> Option<String> {
    let s = ctx.snapshots.clone()?;
    let start = std::time::Instant::now();
    let out = tokio::task::spawn_blocking(move || s.track())
        .await
        .ok()
        .flatten();
    ocserve_metrics::observe(
        "ocserve_snapshot_ops_seconds",
        "op=\"track\"",
        start.elapsed().as_micros() as u64,
    );
    let result = if out.is_some() { "ok" } else { "none" };
    ocserve_metrics::labeled_counter(
        "ocserve_snapshot_capture_total",
        &format!("result=\"{result}\""),
        1,
    );
    out
}

/// `patch(hash)` off the tokio workers.
async fn snap_patch(ctx: &PromptContext, hash: &str) -> Option<crate::snapshot::Patch> {
    let s = ctx.snapshots.clone()?;
    let h = hash.to_string();
    let start = std::time::Instant::now();
    let out = tokio::task::spawn_blocking(move || s.patch(&h)).await.ok();
    ocserve_metrics::observe(
        "ocserve_snapshot_ops_seconds",
        "op=\"patch\"",
        start.elapsed().as_micros() as u64,
    );
    out
}

/// Build a `step-start` part. Upstream sets `snapshot: ctx.snapshot` and
/// JSON.stringify DROPS the key when it is undefined — so ocserve must emit
/// the key only when a snapshot hash exists (non-git ⇒ no key, byte-parity).
fn step_start_part(snapshot: Option<&str>, session_id: &str, assistant_id: &str) -> Value {
    let mut p = json!({
        "type": "step-start", "id": prt_id(),
        "sessionID": session_id, "messageID": assistant_id,
    });
    if let Some(h) = snapshot {
        p["snapshot"] = Value::String(h.to_string());
    }
    p
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Project a single provider step's `Usage` into the assistant message
/// `tokens` shape (upstream `Session.getUsage`, session.ts:368-377):
/// `input` EXCLUDES cache reads/writes (billed separately); `output` excludes
/// reasoning; `total` is the provider's raw `total_tokens`. This is the ONLY
/// shape persisted on assistant messages and step-finish parts — a whole-turn
/// sum here inflated the last message and the web UI's context meter.
pub(crate) fn message_tokens(u: &Usage) -> Value {
    json!({
        "total": u.total_tokens,
        "input": u.prompt_tokens.saturating_sub(u.cached_tokens),
        "output": u.completion_tokens.saturating_sub(u.reasoning_tokens),
        "reasoning": u.reasoning_tokens,
        "cache": {"write": 0, "read": u.cached_tokens},
    })
}

/// Emit a durable event: persist to ring, publish plain frame + sync twin.
/// `seq` is advanced from the allocated durable seq for callers that still
/// thread the counter; the stored seq (not a local guess) is authoritative.
///
/// V2-PLAN.md P2: this is one of the two emission chokes (alongside
/// `emit_durable_http`). Both go through `ocserve_store::append_versioned`,
/// which stamps the versioned durable type (`type@v1`) and returns the
/// allocated seq, so the live id/envelope and the stored row agree. One write,
/// two grammars (D5).
pub(crate) fn emit_durable(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    session_id: &str,
    event_type: &str,
    properties: Value,
    seq: &mut i64,
) -> Result<()> {
    emit_durable_with_metadata(ctx, writer, session_id, event_type, properties, None, seq)
}

/// Durable emission with an optional v2-only live payload field.
///
/// `live_metadata` is attached to the published plain frame (never persisted,
/// never on the v1 sync twin), so a v2 `message.updated` can carry the prompt
/// metadata without putting a v2-only key into the v1 event log or its schema.
fn emit_durable_with_metadata(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    session_id: &str,
    event_type: &str,
    properties: Value,
    live_metadata: Option<Value>,
    seq: &mut i64,
) -> Result<()> {
    // normalize ONCE so the persisted payload and every published frame agree
    // (the event-log validator reads the persisted copy).
    let properties = crate::event::normalize_props(event_type, properties);
    // `RETURNING seq` allocates inside the same INSERT (no separate MAX
    // query). The durable seq is used for BOTH the sync twin and the v2 live
    // envelope, so the live id/seq cannot drift from the log row.
    let this_seq =
        ocserve_store::append_versioned(writer, Some(session_id), event_type, &properties)?;
    *seq = this_seq + 1;
    ocserve_metrics::labeled_counter(
        "ocserve_events_emitted_total",
        &format!("type=\"{event_type}\""),
        1,
    );
    let mut live = durable_frame(
        &ctx.directory,
        event_type,
        properties.clone(),
        this_seq,
        session_id,
    );
    if let Some(metadata) = live_metadata {
        live["payload"]["metadata"] = metadata;
    }
    ctx.bus.publish(live);
    ctx.bus.publish(sync_frame(
        &ctx.directory,
        event_type,
        properties,
        this_seq as u64,
        session_id,
    ));
    Ok(())
}

/// Emit `session.updated` with the FULL session merged with `overrides`
/// (upstream `patch()`: `{...current, ...info}`). The event MUST carry a
/// complete Session — a partial `info` merges into client stores and crashes
/// renderers that read `title` (TUI `r.title.length`, 2026-10-09). `overrides`
/// carries mid-prompt values not yet persisted (cost/tokens land at finalize).
pub(crate) fn emit_session_updated(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    session_id: &str,
    overrides: Value,
    seq: &mut i64,
) -> Result<()> {
    let info = match ocserve_store::session_wire_with(&ctx.db, session_id, overrides) {
        Ok(Some(full)) => full,
        // Session row missing (deleted mid-turn): emit the partial rather than
        // nothing — a `session.deleted` should be the authoritative signal, and
        // a shape guard would flag a missing title if this path is ever hit.
        Ok(None) => json!({"id": session_id}),
        Err(e) => {
            tracing::warn!("session_wire_with({session_id}): {e:#}");
            json!({"id": session_id})
        }
    };
    emit_durable(
        ctx,
        writer,
        session_id,
        "session.updated",
        json!({"sessionID": session_id, "info": info}),
        seq,
    )
}

/// Loop-guard permission rendezvous (D1/P1b): same durable event shape as
/// the normal permission ask but `action="doom_loop"` (upstream's permission
/// name, processor.ts:373) with additive metadata.class. Returns true when
/// the user approved once/always.
#[allow(clippy::too_many_arguments)]
async fn loop_guard_ask(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    session_id: &str,
    class: crate::loop_guard::Class,
    tool: &str,
    input_key: &str,
    message_id: &str,
    call_id: &str,
    seq: &mut i64,
) -> Result<bool> {
    let perm_id = crate::ids::per_id();
    // exact shape the live normal ask emits (permission/patterns/always/
    // metadata/tool) — oc-remote's parser consumes this shape proven M2b;
    // upstream's permission name for the doom case is `doom_loop`
    let request = json!({
        "id": perm_id,
        "sessionID": session_id,
        "permission": "doom_loop",
        "patterns": [tool],
        "always": [tool],
        "metadata": {"class": class.as_str(), "tool": tool, "input": input_key},
        "tool": {"messageID": message_id, "callID": call_id},
    });
    let (rx, _perm_guard) = ctx.gate.clone().register(&perm_id, request.clone());
    emit_durable(ctx, writer, session_id, "permission.asked", request, seq)?;
    let reply = ctx.gate.wait(&perm_id, rx).await;
    emit_durable(
        ctx,
        writer,
        session_id,
        "permission.replied",
        // spec: {sessionID, requestID, reply} — reply is required
        json!({"sessionID": session_id, "requestID": perm_id, "reply": reply}),
        seq,
    )?;
    if reply == "always" {
        ctx.gate.grant_always(session_id, "doom_loop", tool);
        // K-ALWAYS: persist past restart (memory stays the fast path)
        if let Err(e) =
            ocserve_store::session_grant_always(writer, &ctx.db, session_id, "doom_loop", tool)
        {
            tracing::error!("persist always grant doom_loop:{tool}: {e:#}");
        }
    }
    Ok(reply == "once" || reply == "always")
}

/// Trigger a plugin hook with v1 in-place mutation semantics: returns the
/// (possibly mutated) `output`. Fail-open by construction — no sidecar or a
/// hook error returns `output` unchanged (a broken plugin never breaks a
/// prompt; M4b rule). Metrics: duration + error counter per hook name.
/// A live sidecar handle, recovering a dead/recycled/poisoned host once.
///
/// The 2026-10-23 review found the 0.6.0 refactor had removed every
/// `ensure_alive()` from the traffic path: after an L1 recycle or a reader
/// death, `registers()` said "no plugins" and every hook silently became a
/// no-op forever. Recovery is attempted only when the generation is dead, so
/// the healthy path is one atomic load plus a cheap mutex hand-off.
pub async fn plugin_handle(
    plugins: Option<&Arc<tokio::sync::Mutex<ocserve_plugin::Sidecar>>>,
) -> Option<ocserve_plugin::Handle> {
    let plug = plugins?;
    let mut guard = plug.lock().await;
    if guard.handle().is_alive() {
        return Some(guard.handle());
    }
    ocserve_metrics::labeled_counter(
        "ocserve_plugin_sidecar_recover_total",
        "result=\"attempt\"",
        1,
    );
    match guard.ensure_alive().await {
        Ok(()) => Some(guard.handle()),
        Err(e) => {
            tracing::warn!("plugin sidecar recovery failed: {e:#}");
            ocserve_metrics::labeled_counter(
                "ocserve_plugin_sidecar_recover_total",
                "result=\"error\"",
                1,
            );
            None
        }
    }
}

pub async fn hook_mutate(
    plugins: Option<&Arc<tokio::sync::Mutex<ocserve_plugin::Sidecar>>>,
    name: &str,
    input: Value,
    output: Value,
) -> Value {
    // Take a cheap handle and DROP the owner lock before awaiting: holding it
    // serialized every session's hooks behind the slowest plugin (2026-10-22).
    // Round-trip skip: if no loaded plugin registers this hook, do not wake the
    // sidecar at all (most installs register none).
    let Some(handle) = plugin_handle(plugins).await else {
        return output;
    };
    if !handle.registers(name) {
        return output;
    }
    let budget = ocserve_plugin::hook_budget(name);
    let t0 = std::time::Instant::now();
    match handle
        .trigger_bounded(name, input, output.clone(), budget)
        .await
    {
        Ok(v) => {
            observe_hook(name, "ok", t0.elapsed());
            v
        }
        Err(e) => {
            observe_hook(name, "error", t0.elapsed());
            ocserve_metrics::labeled_counter(
                "ocserve_plugin_hook_errors_total",
                &format!("hook=\"{name}\""),
                1,
            );
            tracing::warn!("plugin {name}: {e:#}");
            output
        }
    }
}

fn observe_hook(name: &str, result: &str, dur: std::time::Duration) {
    ocserve_metrics::observe(
        "ocserve_plugin_hook_duration_seconds",
        &format!("hook=\"{name}\",result=\"{result}\""),
        dur.as_micros() as u64,
    );
}

/// A plugin tool is an unclassified capability: the gate only ever sees its
/// NAME, never its effects. So it may run only under an agent that already has
/// unrestricted execution authority. In particular `plan` denies `edit` while
/// allowing everything else, and a plugin tool that writes a file would slip
/// through that ban (2026-10-23 review M-4). Deny-by-default is the correct
/// fail-safe here; the operator can allow the tool explicitly by name.
pub fn plugin_tool_allowed(ctx: &PromptContext, name: &str) -> bool {
    // Explicit per-tool allow wins (an operator's deliberate decision).
    let explicit = ctx
        .rules
        .iter()
        .rev()
        .find(|r| r.permission == name && r.pattern == "*");
    if let Some(r) = explicit {
        return r.action == "allow";
    }
    // Otherwise: require bash-level authority. `plan` denies edit, so a tool
    // that can write must not be inferable as allowed there.
    ocserve_tools::evaluate("bash", "*", &ctx.rules) == "allow"
        && ocserve_tools::evaluate("edit", "*", &ctx.rules) == "allow"
}

/// Mutable access to a tool part's `metadata`, coercing a non-object first.
///
/// `serde_json::Value`'s `IndexMut<&str>` PANICS on a non-object, and release
/// builds abort, so a plugin returning `metadata: []` used to kill the whole
/// server (2026-10-23 review H-1). Every write goes through here, and guard
/// rule 52 rejects a direct index.
fn metadata_mut(state: &mut Value) -> &mut serde_json::Map<String, Value> {
    let obj = state.as_object_mut().expect("tool part state is an object");
    let slot = obj.entry("metadata").or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().expect("coerced above")
}

/// `OCSERVE_PLUGIN_TOOLS=0` disables v1 plugin-declared tools (kill switch for
/// an operator whose plugin ships a tool they do not want exposed).
pub fn plugin_tools_enabled() -> bool {
    std::env::var("OCSERVE_PLUGIN_TOOLS").ok().as_deref() != Some("0")
}

/// Provider-side tool specs for plugin-declared tools. Schema is generated in
/// the plugin's own runtime (its zod), so there is no Rust converter to keep in
/// sync with Zod versions — the same decision as the v2 Effect dialect.
async fn plugin_tool_schemas(ctx: &PromptContext) -> Vec<(String, Value)> {
    let Some(handle) = plugin_handle(ctx.plugins.as_ref()).await else {
        return Vec::new();
    };
    match handle.tools().await {
        Ok(list) => list
            .into_iter()
            .filter_map(|t| {
                let name = t["name"].as_str()?.to_string();
                Some((
                    name.clone(),
                    json!({
                        "type": "function",
                        "function": {
                            "name": name,
                            "description": t["description"].as_str().unwrap_or(""),
                            "parameters": t["parameters"].clone(),
                        }
                    }),
                ))
            })
            .collect(),
        Err(e) => {
            tracing::warn!("plugin tools: {e:#}");
            Vec::new()
        }
    }
}

/// Keep only names that are actually on the wire.
///
/// `plugin_tool_names` is the execution allow-list, `tools` is what the model
/// sees. They must be identical by construction: `retain` (deny rules) runs
/// after the plugin merge, so a name accepted by `plugin_tool_allowed` can
/// still be dropped from the wire. Pure so it is unit-tested without a prompt.
fn advertised_allow_list(
    names: std::collections::HashSet<String>,
    tools: &[Value],
) -> std::collections::HashSet<String> {
    names
        .into_iter()
        .filter(|name| {
            tools
                .iter()
                .any(|spec| spec.pointer("/function/name").and_then(|n| n.as_str()) == Some(name))
        })
        .collect()
}

/// Execute a plugin-declared tool through the sidecar. Bounded (300 s), and a
/// failure becomes an error tool result, never a dead turn.
async fn plugin_tool_exec(
    ctx: &PromptContext,
    session_id: &str,
    assistant_id: &str,
    name: &str,
    input: Value,
) -> anyhow::Result<ocserve_tools::ToolResult> {
    let Some(handle) = plugin_handle(ctx.plugins.as_ref()).await else {
        anyhow::bail!("plugin tool {name}: no plugin host");
    };
    let t0 = std::time::Instant::now();
    ocserve_metrics::labeled_counter("ocserve_plugin_tool_total", "result=\"call\"", 1);
    let res = handle
        .execute_tool(
            name,
            input,
            json!({
                "sessionID": session_id,
                "messageID": assistant_id,
                "agent": ctx.agent,
                "directory": ctx.directory,
            }),
        )
        .await?;
    ocserve_metrics::observe(
        "ocserve_plugin_tool_duration_seconds",
        &format!("tool=\"{name}\""),
        t0.elapsed().as_micros() as u64,
    );
    if res["ok"].as_bool() != Some(true) {
        ocserve_metrics::labeled_counter("ocserve_plugin_tool_total", "result=\"error\"", 1);
        anyhow::bail!(
            "plugin tool {name}: {}",
            res["error"].as_str().unwrap_or("failed")
        );
    }
    ocserve_metrics::labeled_counter("ocserve_plugin_tool_total", "result=\"ok\"", 1);
    // Same truncation contract as a builtin tool: the plugin's output is
    // bounded at the same 50 KiB, cut at a line boundary, and the full text is
    // spilled so the model can still read it. A plugin returning megabytes
    // must not be a special case with its own ad-hoc byte cut.
    let raw_output = res["output"].as_str().unwrap_or("");
    let t = ocserve_tools::truncate::truncate(raw_output, ocserve_tools::truncate::Direction::Head);
    let (output, truncated) = (t.text, t.truncated);
    let output_path = t.output_path.map(|p| p.display().to_string());
    // A plugin may return any JSON here. `IndexMut` on a non-object PANICS in
    // serde_json, and release builds abort (review H-1: one tool returning
    // `metadata: []` killed every live session). Only an object may enter the
    // part state; anything else becomes {}.
    let metadata = if res["metadata"].is_object() {
        Some(res["metadata"].clone())
    } else {
        None
    };
    Ok(ocserve_tools::ToolResult {
        output,
        truncated,
        exit: None,
        title: res["title"].as_str().unwrap_or(name).to_string(),
        error: false,
        metadata,
        output_path,
    })
}

/// v2 domain-hook dispatch (Phase 3): the v2 shim normalizes both plugin
/// dialects onto one table; a hook that no v2 plugin installed returns the
/// input unchanged (no observable difference). Fail-open like `hook_mutate` —
/// a plugin error never breaks the turn.
pub async fn hook_v2(
    plugins: Option<&Arc<tokio::sync::Mutex<ocserve_plugin::Sidecar>>>,
    domain: &str,
    name: &str,
    input: Value,
) -> Value {
    // Same lock discipline as `hook_mutate`: take a live handle, drop the owner.
    let Some(handle) = plugin_handle(plugins).await else {
        return input;
    };
    let full = if domain == "session" {
        format!("session.{name}")
    } else {
        format!("{domain}.{name}")
    };
    if !handle.registers(&full) {
        return input;
    }
    let t0 = std::time::Instant::now();
    match handle
        .trigger_v2_bounded(
            domain,
            name,
            input.clone(),
            ocserve_plugin::hook_budget(&full),
        )
        .await
    {
        Ok(v) => {
            ocserve_metrics::observe(
                "ocserve_plugin_hook_duration_seconds",
                &format!("hook=\"v2.{domain}.{name}\",result=\"ok\""),
                t0.elapsed().as_micros() as u64,
            );
            v.get("output").cloned().unwrap_or(input)
        }
        Err(e) => {
            ocserve_metrics::labeled_counter(
                "ocserve_plugin_hook_errors_total",
                &format!("hook=\"v2.{domain}.{name}\""),
                1,
            );
            tracing::warn!("plugin v2 {domain}.{name}: {e:#}");
            input
        }
    }
}

/// Emit a non-durable live event (delta/status/idle/diff — no sync twin, per capture).
pub(crate) fn emit_live(ctx: &PromptContext, event_type: &str, properties: Value) {
    ocserve_metrics::labeled_counter(
        "ocserve_events_emitted_total",
        &format!("type=\"{event_type}\""),
        1,
    );
    ctx.bus
        .publish(frame(&ctx.directory, event_type, properties.clone()));
    // v2-grammar twin (V2-PLAN.md P4): the v2 client dispatches on type
    // strings and ignores unknowns, so without the twin a v2 UI never
    // updates. Ephemeral deltas publish live-only (never persisted —
    // matches upstream's ephemeral Delta defs).
    if let Some((v2type, v2data, _durable)) = crate::event::v2_twin(event_type, &properties) {
        ctx.bus.publish(crate::event::frame_v2(&v2type, v2data));
    }
}

/// Build the assistant message skeleton emitted at the START of a provider turn
/// (upstream prompt.ts:1186-1201 `sessions.updateMessage(msg)` before the
/// processor runs). Required keys are all present; `time.completed` is
/// deliberately absent so clients render the message as streaming
/// (`streaming = !time.completed`, app bundle). The same `MessageID` is reused
/// when the message is persisted at turn end so stream and persisted copy
/// reconcile to ONE message. The same skeleton feeds the client via
/// `message.updated`.
pub(crate) fn assistant_message_start(
    ctx: &PromptContext,
    session_id: &str,
    parent_id: &str,
    assistant_id: &str,
    agent: &str,
    model: &str,
    created: i64,
) -> Value {
    json!({
        "id": assistant_id,
        "sessionID": session_id,
        "role": "assistant",
        "parentID": parent_id,
        "mode": "primary",
        "agent": agent,
        "path": {"cwd": ctx.directory, "root": "/"},
        "cost": 0,
        "tokens": {"input": 0, "output": 0, "reasoning": 0,
                   "cache": {"read": 0, "write": 0}},
        "modelID": model,
        "providerID": ctx.provider_id,
        "time": {"created": created},
    })
}

/// Emit a start part (empty text) before deltas, so the client's delta reducer
/// finds the part it accumulates into. Upstream emits `updatePart` at
/// `text-start`/`reasoning-start` (processor.ts:280-291,500-511) before any
/// `updatePartDelta`. Without this, `message.part.delta` is silently dropped
/// (the 2026-10-11 "web UI doesn't update until reload" bug).
pub(crate) fn emit_part_start(
    ctx: &PromptContext,
    session_id: &str,
    assistant_id: &str,
    part_id: &str,
    part_type: &str,
    started: i64,
) {
    emit_live(
        ctx,
        "message.part.updated",
        json!({"sessionID": session_id, "part": {
            "type": part_type, "id": part_id, "text": "",
            "sessionID": session_id, "messageID": assistant_id,
            "time": {"start": started},
        }}),
    );
}

/// Reconstruct provider messages from stored history (text + tool parts).
/// History byte budget (K-AUTONOMY scale hole, MEMORY §7.3): the live prompt
/// build was UNBOUNDED by session size — giant sessions × concurrent prompts
/// = the anon risk at thousands-of-sessions scale. Tail-weighted like
/// compaction's D2/COMPACTION_CONVERSATION_MAX_BYTES: drop OLDEST first,
/// always keep at least the newest exchange. Under-budget sessions are
/// byte-identical (no wire/behavior change; the common case). Dropped
/// rounds are counted (metric) so silent context loss is measurable.
pub(crate) const PROMPT_HISTORY_MAX_BYTES: usize = 8 * 1024 * 1024;

fn history_message_bytes(info: &Value, parts: &[Value]) -> usize {
    let mut n = 64; // per-message envelope slack
    for p in parts {
        n += 96;
        for k in ["text", "arguments"] {
            if let Some(s) = p.get(k).and_then(|v| v.as_str()) {
                n += s.len();
            }
        }
        if let Some(s) = p.pointer("/state/output").and_then(|v| v.as_str()) {
            n += s.len();
        }
        if let Some(s) = p.pointer("/state/input").and_then(|v| v.as_str()) {
            n += s.len();
        }
    }
    n += info.to_string().len().min(2048);
    n
}

/// Default max output tokens (v1 request.ts:128 + transform.ts:1468):
/// `min(model.limit.output, 32000) || 32000`, unless a plugin's chat.params
/// overrode it. Shared by the prompt loop and the summarize/compaction path
/// so both send byte-identical params (K-CAPDIFF post-compaction).
pub(crate) fn default_max_tokens(plugin_override: Option<u64>, limit_output: u64) -> u32 {
    match plugin_override {
        Some(v) => v.min(u32::MAX as u64) as u32,
        None => {
            let out = if limit_output == 0 {
                32_000
            } else {
                limit_output.min(32_000)
            };
            out as u32
        }
    }
}

/// Canonicalize a tool-call `arguments` field to compact JSON the way
/// upstream does: if the stored value is a JSON string, parse it and
/// re-serialize compactly; if it is already an object, serialize compactly.
/// Unparseable strings pass through unchanged (never lose the datum).
fn canonical_tool_args(v: &Value) -> String {
    match v {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(parsed) => parsed.to_string(),
            Err(_) => s.clone(),
        },
        other => other.to_string(),
    }
}

/// `tool.definition` (SDK `Hooks["tool.definition"]`): fired once per tool
/// before the schema reaches the provider, with `{toolID}` input and
/// `{description, parameters}` output. Upstream recomputes the JSON Schema only
/// when the plugin changed `parameters` (registry.ts:319-322); mirroring that
/// avoids a pointless conversion on every request.
async fn transform_tool_definitions(ctx: &PromptContext, tools: Vec<Value>) -> Vec<Value> {
    if ctx.plugins.is_none() {
        return tools;
    }
    let mut out = Vec::with_capacity(tools.len());
    for mut tool in tools {
        let Some(id) = tool
            .pointer("/function/name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
        else {
            out.push(tool);
            continue;
        };
        let res = hook_mutate(
            ctx.plugins.as_ref(),
            "tool.definition",
            json!({"toolID": id}),
            json!({
                "description": tool.pointer("/function/description").cloned().unwrap_or(Value::Null),
                "parameters": tool.pointer("/function/parameters").cloned().unwrap_or(Value::Null),
                // upstream passes the same schema under `jsonSchema` and only
                // recomputes when the plugin replaced `parameters`
                // (registry.ts:319-322)
                "jsonSchema": tool.pointer("/function/parameters").cloned().unwrap_or(Value::Null),
            }),
        )
        .await;
        if let Some(d) = res.get("description").and_then(|v| v.as_str()) {
            tool["function"]["description"] = json!(d);
        }
        if let Some(p) = res.get("parameters")
            && p.is_object()
        {
            tool["function"]["parameters"] = p.clone();
        }
        out.push(tool);
    }
    out
}

/// `shell.env` (SDK `Hooks["shell.env"]`): fired before each shell spawn, input
/// `{cwd, sessionID, callID}`, output `{env}`. Upstream merges the returned vars
/// over the process env (`shell.ts:418`), so a plugin can inject credentials or
/// flags without touching the server's own environment.
pub async fn shell_env_hook(
    plugins: Option<&Arc<tokio::sync::Mutex<ocserve_plugin::Sidecar>>>,
    session_id: &str,
    call_id: Option<&str>,
    cwd: &str,
) -> Vec<(String, String)> {
    if plugins.is_none() {
        return Vec::new();
    }
    let mut input = json!({"cwd": cwd, "sessionID": session_id});
    if let Some(id) = call_id {
        input["callID"] = json!(id);
    }
    let out = hook_mutate(plugins, "shell.env", input, json!({"env": {}})).await;
    out.get("env")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// `chat.message` input, matching the SDK: optional keys are OMITTED when unset
/// (freeze omits them; sending `null` is a different key set), and `model` is
/// `{providerID, modelID}`, never a bare string.
fn chat_message_input(
    session_id: &str,
    agent: &str,
    provider_id: &str,
    model_id: &str,
    variant: Option<&str>,
) -> Value {
    let mut v = json!({ "sessionID": session_id, "agent": agent });
    v["model"] = json!({
        "providerID": provider_id,
        "modelID": model_id,
    });
    if let Some(var) = variant {
        v["variant"] = json!(var);
    }
    v
}

/// Apply `experimental.chat.messages.transform` to the session-shaped message
/// graph and return the plugin's result.
///
/// Contract (SDK `Hooks`): `output.messages: {info: Message, parts: Part[]}[]`,
/// mutated in place, any length. Upstream fires this on the graph and converts
/// afterwards; the returned graph is request-scoped and never persisted.
///
/// Fail-open: a missing/unparseable array, or an element that is not
/// `{info, parts}`, keeps the ORIGINAL graph. Structural validation is not
/// optional — a plugin returning `[null]` would otherwise crash the converter.
async fn transform_messages(
    ctx: &PromptContext,
    session_id: &str,
    history: &[(Value, Vec<Value>)],
) -> Vec<(Value, Vec<Value>)> {
    let Some(_) = ctx.plugins.as_ref() else {
        return history.to_vec();
    };
    if history.is_empty() {
        return history.to_vec();
    }
    // The plugin's `findSessionId` requires a USER message carrying
    // `info.sessionID`. `load_messages` merges ids from the columns, so this is
    // normally satisfied; an imported session can carry rows whose info lacks
    // the key, and then the transform no-ops silently (the plugin returns
    // without logging anything). Re-stamp the session id on the graph we hand
    // over — it is the session we are prompting, and this is request-scoped.
    let graph: Vec<Value> = history
        .iter()
        .map(|(info, parts)| {
            let mut info = info.clone();
            info["sessionID"] = json!(session_id);
            json!({"info": info, "parts": parts})
        })
        .collect();
    let out = hook_mutate(
        ctx.plugins.as_ref(),
        "experimental.chat.messages.transform",
        json!({}),
        json!({"messages": graph}),
    )
    .await;
    let Some(arr) = out.get("messages").and_then(|v| v.as_array()) else {
        return history.to_vec();
    };
    let parsed: Option<Vec<(Value, Vec<Value>)>> = arr
        .iter()
        .map(|m| {
            let info = m.get("info").filter(|v| v.is_object())?;
            let parts = m.get("parts").filter(|v| v.is_array())?;
            Some((info.clone(), parts.as_array().cloned().unwrap_or_default()))
        })
        .collect();
    match parsed {
        Some(p) => p,
        None => history.to_vec(),
    }
}

pub fn to_provider_messages(history: &[(Value, Vec<Value>)]) -> Vec<ChatMessage> {
    to_provider_messages_with(history, &[])
}

/// As `to_provider_messages`, but applying upstream's `unsupportedParts` rule
/// for the given model INPUT modalities.
///
/// An empty slice means the model is UNKNOWN, and upstream's capability block
/// for an unknown model is `{text: true, image/audio/video/pdf: false}`
/// (provider/capabilities), so media is replaced with the explanatory text —
/// NOT forwarded for the provider to reject. This comment used to claim the
/// opposite, which is exactly how the corpus gate and the shipped behaviour
/// drifted apart (nightly red for days, K-MEDIA-ENCODE).
pub fn to_provider_messages_with(
    history: &[(Value, Vec<Value>)],
    modalities: &[String],
) -> Vec<ChatMessage> {
    to_provider_messages_budget(history, PROMPT_HISTORY_MAX_BYTES, modalities)
}

/// Index of the oldest message the byte budget keeps.
///
/// The single trim rule: drop from the front until the total fits, always
/// keeping at least the newest message. Split out so the bounded-load
/// equivalence check tests the SAME rule that shapes the request (a second
/// implementation here would be a silent divergence).
pub(crate) fn trim_start(history: &[(Value, Vec<Value>)], budget: usize) -> usize {
    let idx: Vec<usize> = (0..history.len()).collect();
    trim_start_idx(history, &idx, budget).0
}

/// `trim_start` over a selected sub-sequence (indices into `history`), without
/// cloning the messages. Returns `(start, total_bytes)`.
fn trim_start_idx(history: &[(Value, Vec<Value>)], idx: &[usize], budget: usize) -> (usize, usize) {
    let mut total: usize = idx
        .iter()
        .map(|&i| history_message_bytes(&history[i].0, &history[i].1))
        .sum();
    let mut start = 0usize;
    while total > budget && start + 1 < idx.len() {
        let (i, p) = &history[idx[start]];
        total -= history_message_bytes(i, p);
        start += 1;
    }
    (start, total)
}

/// Tail-weighted budget over an already-filtered history.
///
/// Kept as its own function so the bounded-load equivalence test can exercise
/// the exact trim with a small budget (the production const is 8 MiB).
pub(crate) fn to_provider_messages_budget(
    history: &[(Value, Vec<Value>)],
    budget: usize,
    modalities: &[String],
) -> Vec<ChatMessage> {
    let start = trim_start(history, budget);
    if start > 0 {
        ocserve_metrics::labeled_counter(
            "ocserve_history_truncated_total",
            &format!("dropped=\"{}\"", start),
            1,
        );
        tracing::warn!(
            "prompt history budget: dropped {start}/{} oldest message(s) (>{} bytes)",
            history.len(),
            budget
        );
    }
    let mut out = Vec::new();
    for (info, parts) in &history[start..] {
        let role = info["role"].as_str().unwrap_or("user");
        let tool_parts: Vec<&Value> = parts.iter().filter(|p| p["type"] == "tool").collect();
        if tool_parts.is_empty() {
            // AI-SDK part order (message-v2.ts:209-250 + convertToModelMessages):
            // every stored part maps to content IN ITS OWN POSITION — a text
            // part to itself, a readable file part to a file entry, an
            // unreadable one to the explanatory text upstream substitutes, a
            // compaction part to "What did we do so far?". text/plain and
            // directory file parts are dropped here (already expanded at
            // ingest, prompt.ts:795). A message with NO file/compaction part
            // becomes a plain string, exactly as before.
            let mut entries: Vec<Value> = Vec::new();
            // Upstream's provider SDK collapses a single TEXT part to a string
            // only when the V3 part IS text. A text/* FILE is still a file at
            // that point, so it must remain an array with one text entry.
            let mut encoded_from_file = false;
            for p in parts {
                match p["type"].as_str().unwrap_or("") {
                    "text" => {
                        if p["ignored"].as_bool() == Some(true) {
                            continue;
                        }
                        if let Some(t) = p["text"].as_str()
                            && !t.is_empty()
                        {
                            entries.push(json!({"type": "text", "text": t}));
                        }
                    }
                    "compaction" if role == "user" => {
                        entries.push(json!({"type": "text", "text": "What did we do so far?"}));
                    }
                    "file" if role == "user" => {
                        let mime = p["mime"].as_str().unwrap_or("");
                        if mime.is_empty()
                            || mime == "text/plain"
                            || mime == "application/x-directory"
                        {
                            continue;
                        }
                        // Upstream capability default: text true, everything
                        // else false, so an UNKNOWN model is text-only.
                        if let Some(kind) = mime_to_modality(mime)
                            && !modalities.iter().any(|m| m == kind)
                        {
                            let name = p["filename"]
                                .as_str()
                                .map(|f| format!("\"{f}\""))
                                .unwrap_or_else(|| kind.to_string());
                            entries.push(json!({
                                "type": "text",
                                "text": format!(
                                    "ERROR: Cannot read {name} (this model does not support {kind} input). Inform the user."
                                ),
                            }));
                            continue;
                        }
                        match provider_media_part(p) {
                            Ok(entry) => {
                                encoded_from_file = true;
                                entries.push(entry)
                            }
                            Err(mime) => {
                                // Upstream THROWS here (`UnsupportedFunctionality
                                // Error`), which bricks the session: history is
                                // re-encoded every turn, so one .docx fails
                                // every future prompt. Substitute the same
                                // explanatory-text pattern `unsupportedParts`
                                // uses for a missing modality and record
                                // D-MEDIA-UNSUPPORTED-TEXT.
                                let name = p["filename"]
                                    .as_str()
                                    .map(|f| format!("\"{f}\""))
                                    .unwrap_or_else(|| mime.clone());
                                entries.push(json!({
                                    "type": "text",
                                    "text": format!(
                                        "ERROR: Cannot read {name} (the provider cannot encode {mime} input). Inform the user."
                                    ),
                                }));
                            }
                        }
                    }
                    _ => {}
                }
            }
            // convertToModelMessages: a single text part becomes a STRING, two
            // or more parts become a content ARRAY (even when every part is
            // text, e.g. an unsupported image replaced by its explanatory
            // text). The earlier `has_media` test collapsed that case to one
            // merged string, which changed the prompt shape.
            // A media entry is ALWAYS an array (even alone); otherwise only two
            // or more parts are (a lone text part stays a string).
            // ANY non-text entry forces the array form. Using `type == "file"`
            // here dropped image-ONLY turns: after the wire fix an image part
            // is `image_url`, the predicate was false, and the single part
            // collapsed to `Text("")` — the attachment vanished again.
            let has_media = entries.iter().any(|e| e["type"] != "text");
            if has_media || encoded_from_file || entries.len() > 1 {
                out.push(ChatMessage {
                    role: role.to_string(),
                    content: ocserve_llm::Content::Parts(entries),
                    tool_call_id: None,
                    tool_calls: None,
                });
            } else {
                let text: String = entries.iter().filter_map(|e| e["text"].as_str()).collect();
                if !text.is_empty() || role == "user" {
                    out.push(ChatMessage::text(role, text));
                }
            }
            continue;
        }
        // assistant with tool calls: declare calls, then emit results.
        // v1 parity (K-CAPDIFF tool-turn): upstream canonicalizes the
        // arguments to COMPACT JSON (parse the model's argument string, then
        // re-serialize) — ocserve passed the raw model string through, so the
        // provider request differed by whitespace whenever the model emitted
        // spaced JSON.
        let calls: Vec<Value> = tool_parts
            .iter()
            .map(|p| {
                json!({
                    "id": p["callID"],
                    "type": "function",
                    "function": {
                        "name": p["tool"],
                        "arguments": canonical_tool_args(&p["state"]["input"]),
                    }
                })
            })
            .collect();
        // Assistant turns carry only their text parts; media is user-side.
        let text: String = parts
            .iter()
            .filter(|p| p["type"] == "text")
            .filter(|p| p["ignored"].as_bool() != Some(true))
            .filter_map(|p| p["text"].as_str())
            .collect();
        out.push(ChatMessage::assistant_with_tools(text, calls));
        for p in &tool_parts {
            // Terminal shape depends on status: completed carries `output`,
            // error carries `error` (frozen union). Reading only `output`
            // would send the model an empty tool result for every failure.
            let output = p["state"]["output"]
                .as_str()
                .or_else(|| p["state"]["error"].as_str())
                .or_else(|| p["state"]["metadata"]["output"].as_str())
                .unwrap_or_default();
            // provider-boundary sift (P1c): history rebuild must emit the
            // SAME bytes as the live site below or the prefix cache busts
            let bound =
                crate::sift_boundary::maybe_sift(p["tool"].as_str().unwrap_or_default(), output);
            out.push(ChatMessage::tool_result(
                p["callID"].as_str().unwrap_or_default(),
                bound.to_string(),
            ));
        }
    }
    out
}

/// Bounded prompt load: the same `(info, parts)` list the whole-session load
/// would produce, without parsing a session's entire part corpus.
///
/// A 56k-message session stores ~85 MB of parts; the model can only ever emit
/// `PROMPT_HISTORY_MAX_BYTES` of history. The store proposes a `seq` suffix
/// (`ocserve_store::prompt_window`) and this function decides whether the
/// suffix is provably equivalent before trusting it:
///
/// * `authoritative` (a completed compaction boundary lies inside the window):
///   `filter_compacted` cannot select anything older, so the filter result is
///   identical by construction.
/// * otherwise: accept only when the exact byte trim drops at least one
///   message from the filtered window. The kept set is then the longest suffix
///   whose bytes fit, and because the window is itself a suffix of the session,
///   that is the same suffix the full load keeps.
///
/// Any other outcome widens to the full load. The window is therefore never a
/// source of different provider bytes; it is only a way to skip discarded
/// history. A larger window is always correct, so the fallback is cheap and
/// one-directional.
///
/// Callers must pass the live write view: the load and the filter run on one
/// blocking-pool hop, and `PROMPT_HISTORY_MAX_BYTES` is read here so tests can
/// exercise the equivalence with a small budget.
pub(crate) fn load_prompt_history(
    db: &Path,
    session_id: &str,
    transform_listener: bool,
) -> anyhow::Result<Vec<(Value, Vec<Value>)>> {
    load_prompt_history_budget(
        db,
        session_id,
        PROMPT_HISTORY_MAX_BYTES,
        history_load_disabled(),
        transform_listener,
    )
}

/// Kill switch: `OCSERVE_PROMPT_HISTORY_UNBOUNDED=1` restores the pre-change
/// behaviour (load the whole session, then trim). Read once; changing it needs
/// a restart, like every other process-wide knob.
fn history_load_disabled() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| match std::env::var("OCSERVE_PROMPT_HISTORY_UNBOUNDED") {
        Ok(v) => v == "1",
        Err(_) => false,
    })
}

fn load_prompt_history_budget(
    db: &Path,
    session_id: &str,
    budget: usize,
    force_full: bool,
    transform_listener: bool,
) -> anyhow::Result<Vec<(Value, Vec<Value>)>> {
    let load = |seq: i64| -> anyhow::Result<Vec<(Value, Vec<Value>)>> {
        if seq == 0 {
            // The documented full-load fallback; every other prompt-path read
            // is windowed (guard rule 57).
            ocserve_store::load_messages(db, session_id, None) // allow:prompt_full_load
        } else {
            ocserve_store::load_messages_since(db, session_id, seq)
        }
    };

    type Loaded = (Vec<(Value, Vec<Value>)>, Vec<usize>);
    let full = || -> anyhow::Result<Loaded> {
        let all = load(0)?;
        let idx = crate::compact::filter_compacted(&all);
        Ok((all, idx))
    };

    // Kill switch: the pre-change behaviour is the whole session, filtered the
    // same way. The 8 MB trim still runs downstream, so this changes only how
    // much is read, never what is sent.
    if force_full {
        let (history, filtered_idx) = full()?;
        ocserve_metrics::labeled_counter("ocserve_prompt_history_load_total", "mode=\"full\"", 1);
        return Ok(filtered_idx.iter().map(|&i| history[i].clone()).collect());
    }

    // A candidate window is accepted only when the EXACT budget trims at least
    // one message from it, or the compaction boundary the filter resolves lies
    // at its start. Otherwise the window is indistinguishable from a session
    // that fits the budget, and the correct answer is the full session.
    //
    // Each miss quadruples the raw target; `prompt_window` returns 0 (whole
    // session) once the target exceeds the payload, so this terminates. The
    // explicit attempt bound is belt-and-braces for AGENTS §2.3.
    let mut target = budget;
    let mut mode = "full";
    let mut attempts = 0u8;
    let (history, filtered_idx) = loop {
        // Re-derived every attempt: a concurrent append can invalidate the
        // previous plan's `authoritative` flag, and trusting a stale flag would
        // skip the trim check against the wrong boundary.
        let (min_seq, authoritative) = ocserve_store::prompt_window(db, session_id, target)?;

        // A `messages.transform` plugin receives the graph BEFORE the byte
        // budget, so without a compaction it may inspect every message. With a
        // compaction the filter has already removed everything older than the
        // boundary, so the graph is identical either way.
        if transform_listener && !authoritative {
            break full()?;
        }

        let window = load(min_seq)?;
        let idx = crate::compact::filter_compacted(&window);
        if min_seq == 0 {
            break (window, idx); // already the whole session
        }
        if authoritative {
            mode = "window_compaction";
            break (window, idx);
        }
        if trim_start_idx(&window, &idx, budget).0 > 0 {
            mode = "window_budget";
            break (window, idx);
        }
        attempts += 1;
        if attempts >= 6 {
            break full()?;
        }
        target = target.saturating_mul(4);
    };
    ocserve_metrics::labeled_counter(
        "ocserve_prompt_history_load_total",
        &format!("mode=\"{mode}\""),
        1,
    );
    Ok(filtered_idx.iter().map(|&i| history[i].clone()).collect())
}

/// Run one prompt to completion (possibly multi-step via tools).
/// Returns the FINAL assistant (info, parts) — the HTTP response body.
/// Provider stall budget (A3 watchdog). Env-overridable ONLY so integration
/// tests can shrink it in their own process (tests/stall.rs sets
/// OCSERVE_PROVIDER_STALL_SECS=1); production default 120s — deltas keep
/// resetting it, so only a truly silent socket trips it.
pub(crate) fn provider_stall() -> std::time::Duration {
    static S: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        std::time::Duration::from_secs(
            std::env::var("OCSERVE_PROVIDER_STALL_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(120),
        )
    })
}

/// First-data budget (2026-10-12 gateway-hang fix): the opencode-go gateway
/// answers headers immediately, then streams `: keep-alive` comment pings
/// every 5 s while the free-tier queue holds the model — so a socket-liveness
/// watchdog NEVER fires, and the pre-fix code applied the 120 s stream-stall
/// budget to the wait for the FIRST real event. Live probe: a 6.5 MB request
/// (matching the user's stuck session) got first data at 13-17 s normally but
/// the queue can hold well past 120 s (one probe sat 67 s+; the user's
/// turn(s) died at exactly 120 s four times). Same env override, longer
/// default (300 s); once real data starts the normal stream budget applies.
pub(crate) fn provider_ttfb() -> std::time::Duration {
    static S: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        // dedicated override first (tests + ops), then the shared stall
        // override (so `OCSERVE_PROVIDER_STALL_SECS=1` in the existing stall
        // test still bounds BOTH phases), then the 300 s default.
        std::time::Duration::from_secs(
            std::env::var("OCSERVE_PROVIDER_TTFB_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .or_else(|| {
                    std::env::var("OCSERVE_PROVIDER_STALL_SECS")
                        .ok()
                        .and_then(|v| v.parse().ok())
                })
                .unwrap_or(300),
        )
    })
}

/// K-EFFICIENCY: per-prompt RSS + reader-open accounting. Emission lives in
/// Drop so bail paths (cap, provider errors, `?`) report too — tail-only
/// emission was proven wrong by the cap e2e going red.
struct PhaseProbe {
    rss0: Option<i64>,
    peak: Option<i64>,
    opens0: u64,
}

impl PhaseProbe {
    fn start() -> Self {
        Self {
            rss0: ocserve_metrics::rss_bytes(),
            peak: ocserve_metrics::rss_bytes(),
            opens0: ocserve_store::pragma::reader_opens(),
        }
    }
    fn sample_round(&mut self) {
        if let Some(now) = ocserve_metrics::rss_bytes() {
            self.peak = Some(self.peak.map_or(now, |p: i64| p.max(now)));
        }
    }
}

impl Drop for PhaseProbe {
    fn drop(&mut self) {
        ocserve_metrics::counter(
            "ocserve_db_opens_total",
            ocserve_store::pragma::reader_opens().saturating_sub(self.opens0),
        );
        if let (Some(start), Some(peak)) = (self.rss0, self.peak) {
            ocserve_metrics::gauge("ocserve_prompt_rss_start_bytes", start);
            ocserve_metrics::gauge("ocserve_prompt_rss_delta_bytes", (peak - start).max(0));
        }
    }
}

/// Run a builtin tool on the blocking pool (K-EFFICIENCY: never pin an
/// async worker with sync process I/O).
/// v1 skill tool output (tool/skill.ts): the `<skill_content>` block. ocserve
/// ships skills with content inline (built-in + config), so the file-list
/// sampler is skipped — D-SKILL-FILES names that divergence.
fn skill_exec(
    skills: &[(String, String, String, String)],
    input: &Value,
) -> Result<ocserve_tools::ToolResult> {
    // v1 arg is `name`; v2 renamed it to `id`.
    let name = input["name"]
        .as_str()
        .or_else(|| input["id"].as_str())
        .context("skill.name")?;
    let (_, _, location, content) = skills
        .iter()
        .find(|(n, _, _, _)| n == name)
        .ok_or_else(|| anyhow::anyhow!("Skill not found: {name}"))?;
    let base = std::path::Path::new(location)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| location.clone());
    let output = format!(
        "<skill_content name=\"{name}\">\n# Skill: {name}\n\n{}\n\n\
         Base directory for this skill: {base}\n\
         Relative paths in this skill (e.g., scripts/, reference/) are relative \
         to this base directory.\nNote: file list is sampled.\n\n\
         <skill_files>\n</skill_files>\n</skill_content>",
        content.trim()
    );
    Ok(ocserve_tools::ToolResult {
        output,
        truncated: false,
        exit: None,
        title: format!("Loaded skill: {name}"),
        error: false,
        metadata: None,
        output_path: None,
    })
}

/// Effective variant for this turn: request > session (ctx) > "default"
/// (upstream prompt.ts:654 `input.variant ?? …`, persisted at 683-685).
fn resolve_variant(ctx: &PromptContext, requested: Option<&str>) -> String {
    requested
        .filter(|v| !v.is_empty())
        .map(String::from)
        .or_else(|| ctx.variant.clone().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "default".to_string())
}

/// v1 `task` tool (tool/task.ts) — subagent launcher (K-TASK). Spawns a child
/// session (`parent_id = ctx.sessionID`), derives the child's permission
/// ruleset (parent deny + external_directory rules, plus todowrite/task denies
/// unless the subagent permits — `subagent-permissions.ts`), and runs the
/// SHARED executor on it (branch-by-abstraction: one loop). Foreground only;
/// background subagents are upstream-experimental (`D-TASK-BACKGROUND`).
///
/// Boxed future: `task_exec` → `run_prompt_with` → (tool loop) → `task_exec` is
/// a recursive async cycle (nested subagents), which rustc requires boxing.
fn task_exec<'a>(
    ctx: &'a PromptContext,
    writer: &'a ocserve_store::Writer,
    session_id: &'a str,
    input: &'a Value,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<ocserve_tools::ToolResult>> + Send + 'a>,
> {
    Box::pin(async move {
        let subagent_type = input["subagent_type"]
            .as_str()
            .context("task.subagent_type")?
            .to_string();
        let description = input["description"].as_str().unwrap_or("").to_string();
        let prompt = input["prompt"]
            .as_str()
            .context("task.prompt (the task for the agent to perform)")?
            .to_string();
        if input.get("background").and_then(|b| b.as_bool()) == Some(true) {
            anyhow::bail!(
                "Background subagents are not supported (D-TASK-BACKGROUND); run the task in the foreground."
            );
        }
        // M6: make subagent spawns observable (depth guard + failures).
        ocserve_metrics::labeled_counter("ocserve_task_total", "result=\"spawn\"", 1);

        // Depth guard (upstream subagent_depth, default 1): the PARENT's depth
        // from its own ancestors must be < limit, so the child sits at
        // parent_depth+1.
        let limit = ctx.subagent_depth;
        let parent_chain = ocserve_store::session_depth(&ctx.db, session_id)?.unwrap_or(0);
        if parent_chain >= limit {
            anyhow::bail!(
                "Subagent depth limit reached ({limit}). Increase \"subagent_depth\" to allow nested subagents."
            );
        }

        // Resolve the subagent: a configured agent with mode == "subagent".
        let sub = ctx
            .agent_catalog
            .iter()
            .find(|a| {
                a.get("name").and_then(|n| n.as_str()) == Some(subagent_type.as_str())
                    && a.get("mode").and_then(|m| m.as_str()) == Some("subagent")
            })
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!("Unknown agent type: {subagent_type} is not a valid agent type")
            })?;

        // Child session: reuse an existing child (task_id) or create one.
        // C1/F2 (security review): a `task_id` is only honoured when it names a
        // DIRECT CHILD of this session AND its agent matches `subagent_type`.
        // Otherwise a model could hijack an arbitrary session (isolation break)
        // or point at its own session (target==parent → the depth guard never
        // advances → unbounded recursion). Anything else → fresh child.
        let child_id = match input.get("task_id").and_then(|t| t.as_str()) {
            Some(tid)
                if tid != session_id
                    && ocserve_store::session_exists(&ctx.db, tid).unwrap_or(false)
                    && ocserve_store::session_parent(&ctx.db, tid)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(session_id)
                    && ocserve_store::session_agent(&ctx.db, tid)
                        .ok()
                        .flatten()
                        .as_deref()
                        == Some(subagent_type.as_str()) =>
            {
                tid.to_string()
            }
            _ => new_child_session(ctx, writer, session_id, &description, &subagent_type, &sub)?,
        };

        // Run the shared executor on the child (fresh PromptContext, child's
        // directory/agent/model). The child's history is its own; the tool
        // result is its final assistant text. H1 (reliability review): the
        // child MUST surface its own failure (durable session.error +
        // [turn stopped] + finalize + idle) exactly like `run_prompt`, or a
        // child that dies mid-turn is seen as busy forever. We call the
        // surfacing wrapper here rather than `run_prompt` so we keep the
        // child's RunOpts (auto_title=false).
        let child = child_context(ctx, &child_id, &subagent_type, &sub)?;
        let req = crate::wire::PromptRequest {
            parts: vec![json!({"type": "text", "text": prompt})],
            ..Default::default()
        };
        let res = run_prompt_with(
            &child,
            writer,
            &child_id,
            &req,
            RunOpts {
                auto_title: false,
                ..Default::default()
            },
        )
        .await;
        let (_info, parts) = match res {
            Ok(v) => v,
            Err(e) => {
                surface_run_failure(&child, writer, &child_id, &e).await;
                return Err(e);
            }
        };
        let text = final_text(&parts).unwrap_or_default();
        let block = format!(
            "<task id=\"{child_id}\" state=\"completed\">\n<summary>{description}</summary>\n\
             <task_result>\n{text}\n</task_result>\n</task>"
        );
        Ok(ocserve_tools::ToolResult {
            output: block,
            truncated: false,
            exit: None,
            title: description,
            error: false,
            metadata: Some(json!({
                "parentSessionId": session_id,
                "sessionId": child_id,
            })),
            output_path: None,
        })
    })
}

/// Create the child (`task`) session row: parent_id + agent + derived
/// permission JSON. Title mirrors upstream `"{description} (@{agent} subagent)"`.
fn new_child_session(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    parent_id: &str,
    description: &str,
    subagent_type: &str,
    sub: &Value,
) -> Result<String> {
    let id = crate::ids::ses_id();
    let now = now_ms();
    let title = if description.trim().is_empty() {
        format!("(@{subagent_type} subagent)")
    } else {
        format!("{description} (@{subagent_type} subagent)")
    };
    // The PARENT's effective ruleset is the running context's `rules` (the
    // parent's agent config, or — for a nested subagent — its own derived
    // rules); that is the source of the deny + external_directory constraints
    // the child must inherit (F1). Read from ctx, not the DB.
    let permission = derive_subagent_permission(&ctx.rules, sub);
    let info = json!({
        "id": id,
        "projectID": "global",
        "directory": ctx.directory,
        "path": "",
        "slug": id.trim_start_matches("ses_").chars().take(12).collect::<String>(),
        "title": title,
        "version": "1",
        "time": {"created": now, "updated": now},
    });
    ocserve_store::insert_child_session(writer, &info, parent_id, subagent_type, &permission)?;
    let mut seq = 0i64;
    let _ = emit_durable(
        ctx,
        writer,
        parent_id,
        "session.created",
        json!({"sessionID": id, "info": info}),
        &mut seq,
    );
    Ok(id)
}

/// Upstream `deriveSubagentSessionPermission` (subagent-permissions.ts):
/// the parent's `deny` + `external_directory` rules, plus `todowrite`/`task`
/// denies unless the subagent's own rules already name that permission. RCM
/// framing (arXiv 2610.21243): the child keeps the parent's hard constraints.
/// The parent ruleset is the running context's `Rule` list.
fn derive_subagent_permission(parent: &[ocserve_tools::Rule], sub: &Value) -> Value {
    let mut out: Vec<Value> = Vec::new();
    for r in parent {
        if r.permission == "external_directory" || r.action == "deny" {
            out.push(json!({
                "permission": r.permission,
                "pattern": r.pattern,
                "action": r.action,
            }));
        }
    }
    let sub_rules = sub.get("permission").and_then(|p| p.as_array());
    let names = |p: &str| -> bool {
        sub_rules
            .map(|rs| {
                rs.iter()
                    .any(|r| r.get("permission").and_then(|x| x.as_str()) == Some(p))
            })
            .unwrap_or(false)
    };
    for p in ["todowrite", "task"] {
        if !names(p) {
            out.push(json!({"permission": p, "pattern": "*", "action": "deny"}));
        }
    }
    Value::Array(out)
}

/// Fresh PromptContext for the child session: the child's directory/agent/
/// model and its rules, but the parent's infra (bus/gate/skills/mcp/…).
///
/// F1 (security review): the child's rules MUST include the SUBAGENT's own
/// configured permission rules (`sub.permission`) — the child runs *as* that
/// agent, so its allow/deny rules apply. Only installing the derived parent
/// constraints let a model use a locked-down agent (`edit:deny`) to edit files.
/// Order (last-match-wins, `evaluate`): subagent rules first, then the derived
/// session constraints (parent deny + external_directory + todowrite/task
/// denies) so a broad subagent allow can never override a hard parent deny.
fn child_context(
    parent: &PromptContext,
    child_id: &str,
    subagent_type: &str,
    sub: &Value,
) -> Result<PromptContext> {
    let mut child = parent.clone();
    child.agent = subagent_type.to_string();
    if let Some(p) = sub.get("prompt").and_then(|p| p.as_str()) {
        child.system = p.to_string();
    }
    if let Some(dir) = ocserve_store::session_directory(&parent.db, child_id)
        .ok()
        .flatten()
        && !dir.is_empty()
    {
        child.directory = dir;
    }
    // 1) the subagent's own configured rules, 2) the derived constraints.
    let mut rules = rules_from_array(sub.get("permission"));
    let derived = ocserve_store::session_permission(&parent.db, child_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| json!([]));
    rules.extend(rules_from_array(Some(&derived)));
    child.rules = rules;
    Ok(child)
}

/// Parse a v1 permission ruleset (`[{permission,pattern,action}]`) into the
/// evaluator's `Rule` list. Missing/non-array → empty.
fn rules_from_array(v: Option<&Value>) -> Vec<ocserve_tools::Rule> {
    v.and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    Some(ocserve_tools::Rule {
                        permission: r.get("permission")?.as_str()?.to_string(),
                        pattern: r.get("pattern")?.as_str()?.to_string(),
                        action: r.get("action")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod task_perm_tests {
    use super::*;

    fn sub_with(perms: Value) -> Value {
        json!({"name": "explore", "mode": "subagent", "permission": perms})
    }

    // F1 (security review): the child rule list MUST include the subagent's own
    // configured rules. A locked-down subagent (`edit:deny`) must deny edit in
    // the child even though the derived parent set carries no edit rule.
    #[test]
    fn child_context_installs_subagent_rules() {
        let sub = sub_with(json!([
            {"permission": "edit", "pattern": "*", "action": "deny"},
            {"permission": "read", "pattern": "*", "action": "allow"},
        ]));
        let parent_rules = vec![ocserve_tools::Rule {
            permission: "bash".into(),
            pattern: "*".into(),
            action: "deny".into(),
        }];
        let derived = derive_subagent_permission(&parent_rules, &sub);
        let mut rules = rules_from_array(sub.get("permission"));
        rules.extend(rules_from_array(Some(&derived)));
        // subagent's deny survives → evaluate(edit) == deny
        assert_eq!(ocserve_tools::evaluate("edit", "src/x.rs", &rules), "deny");
        // parent's derived deny survives → evaluate(bash) == deny
        assert_eq!(ocserve_tools::evaluate("bash", "ls", &rules), "deny");
        // subagent's allow → read allowed
        assert_eq!(ocserve_tools::evaluate("read", "src/x.rs", &rules), "allow");
    }

    // The derived set keeps parent deny + external_directory, and adds the
    // todowrite/task denies the subagent did not name.
    #[test]
    fn derive_keeps_parent_constraints_and_default_denies() {
        let sub = sub_with(json!([]));
        let parent_rules = vec![
            ocserve_tools::Rule {
                permission: "*.write".into(),
                pattern: "*".into(),
                action: "deny".into(),
            },
            ocserve_tools::Rule {
                permission: "external_directory".into(),
                pattern: "/etc/*".into(),
                action: "ask".into(),
            },
            ocserve_tools::Rule {
                permission: "grep".into(),
                pattern: "*".into(),
                action: "allow".into(),
            },
        ];
        let d = derive_subagent_permission(&parent_rules, &sub);
        let arr = d.as_array().unwrap();
        let has = |p: &str| arr.iter().any(|r| r["permission"] == p);
        assert!(has("*.write"), "parent deny kept");
        assert!(has("external_directory"), "external_directory kept");
        assert!(
            !has("grep"),
            "parent allow NOT propagated (only deny/extdir)"
        );
        assert!(has("todowrite") && has("task"), "default denies added");
    }
}

/// Concatenate the text parts of a persisted assistant message.
fn final_text(parts: &[Value]) -> Option<String> {
    let mut s = String::new();
    for p in parts {
        if p.get("type").and_then(|t| t.as_str()) == Some("text")
            && let Some(t) = p.get("text").and_then(|t| t.as_str())
        {
            s.push_str(t);
        }
    }
    (!s.is_empty()).then_some(s)
}

async fn spawn_tool(
    name: &str,
    input: Value,
    directory: &str,
    env: &[(String, String)],
    v2: bool,
) -> Result<ocserve_tools::ToolResult> {
    let name = name.to_string();
    let dir = directory.to_string();
    let env = env.to_vec();
    tokio::task::spawn_blocking(move || {
        if v2 {
            ocserve_tools::execute_v2(&name, &input, Path::new(&dir), &env)
        } else {
            ocserve_tools::execute(&name, &input, Path::new(&dir), &env)
        }
    })
    .await
    .map_err(|e| anyhow::anyhow!("tool join: {e}"))?
}

/// Execution knobs for `run_prompt_with`. Defaults = every existing caller's
/// behavior (prompt/message/command/shell/abort paths unchanged).
#[derive(Clone)]
pub struct RunOpts {
    /// persist the incoming payload's user message (false: summarize runs a
    /// transient instruction — only the assistant reply lands in history)
    pub persist_user: bool,
    /// skip loading session history as provider messages (prelude carries it)
    pub skip_history: bool,
    /// extra user message for the MODEL when skip_history (summarize prompt)
    pub prelude: Option<String>,
    /// send tools to the provider (false: summarization is text-only)
    pub tools_enabled: bool,
    /// hard cap on provider↔tool rounds this run (None → env
    /// OCSERVE_PROMPT_MAX_ROUNDS; 0/absent = unlimited — K-AUTONOMY:
    /// sessions must run as long as they need, including overnight)
    pub max_rounds: Option<usize>,
    /// hard USD ceiling for this run (None → env OCSERVE_PROMPT_MAX_COST_USD;
    /// 0.0/absent = off — the bound on DOLLARS, not rounds)
    pub cost_ceiling: Option<f64>,
    /// auto-title default-titled sessions from the first user message
    /// (false: command/shell flows must not name sessions after a command)
    pub auto_title: bool,
    /// transient run against a session id that does not exist (experimental
    /// generate): skips the session-exists bail, model/agent persistence,
    /// ALL session-scoped emissions (session.updated, message.updated,
    /// part deltas), assistant/user persistence, usage accumulation, and
    /// finalize. The provider turn itself is identical (same system prompt,
    /// same text-only preset) — only the session side effects are cut.
    /// Upstream emits nothing session-scoped for sessionless generate
    /// (verified live: zero sessions/messages rows after the call).
    pub transient: bool,
    /// For a TRANSIENT run: the session whose budget/telemetry should own the
    /// spend (the goal reviewer runs for a real session but writes nothing).
    /// `None` = unattributed (`/experimental/generate`).
    pub attribution_session: Option<String>,
}

impl Default for RunOpts {
    fn default() -> Self {
        // NOTE: derive(Default) would make every bool false — persist_user /
        // tools_enabled MUST default true or existing callers silently change
        // (caught immediately: prompt_async/command persistence tests red).
        Self {
            persist_user: true,
            skip_history: false,
            prelude: None,
            tools_enabled: true,
            max_rounds: None,
            cost_ceiling: None,
            auto_title: true,
            transient: false,
            attribution_session: None,
        }
    }
}

pub async fn run_prompt(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    session_id: &str,
    req: &crate::wire::PromptRequest,
) -> Result<(Value, Vec<Value>)> {
    let res = run_prompt_with(ctx, writer, session_id, req, RunOpts::default()).await;
    match res {
        Ok(out) => Ok(out),
        Err(e) => {
            // K-AUTONOMY: no silent stops — durable session.error + a
            // [turn stopped] part + finalize + idle (any run failure: cap,
            // doom-window, stall, provider, cost).
            surface_run_failure(ctx, writer, session_id, &e).await;
            Err(e)
        }
    }
}

pub async fn run_prompt_with(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    session_id: &str,
    req: &crate::wire::PromptRequest,
    opts: RunOpts,
) -> Result<(Value, Vec<Value>)> {
    if !opts.transient && !ocserve_store::session_exists(&ctx.db, session_id)? {
        anyhow::bail!("Session not found: {session_id}");
    }
    // K-ALWAYS: one DB read pulls this session's persisted always-grants
    // into the gate (memory-first consult afterwards).
    ctx.gate.hydrate(&ctx.db, session_id)?;
    // SNAPSHOT P5 (upstream prompt.ts:459/1056 `revert.cleanup`): a session
    // carrying a revert marker drops the reverted range + clears the marker
    // before this prompt builds its history — so a revert takes effect on the
    // next turn even though the rows were kept until now.
    if opts.persist_user {
        ocserve_store::revert_cleanup(writer, &ctx.db, session_id)?;
    }
    // K-MODEL-STATE: resolved model+agent land at START (not finalize) —
    // cap/OOM/abort deaths keep the selection sticky for the next
    // payload-less send. Churn-free UPDATE (0 rows when unchanged).
    // Transient runs have no session row — nothing to persist to.
    if !opts.transient {
        // Upstream session.ts:683-685 writes `variant: info.model.variant ??
        // "default"`; an explicit request variant wins, else the session's
        // stored selection, else "default".
        let session_variant = resolve_variant(ctx, req.variant.as_deref());
        ocserve_store::persist_prompt_model(
            writer,
            session_id,
            &ctx.agent,
            &json!({"id": ctx.model_id, "providerID": ctx.provider_id,
                    "variant": session_variant})
            .to_string(),
        )?;
    }
    // K-EFFICIENCY: RSS + reader-open probe — Drop-based so BAIL exits
    // (cap/provider errors) emit too (tail-only emission missed them:
    // proven by the cap e2e going red the first time).
    let mut probe = PhaseProbe::start();
    // ONE reader answers seq + compaction state (audit fix: pre-M6 = two
    // opens per prompt; without this the round checks added two MORE cold
    // opens on the hottest path — COMPACTION §11 hot-path rule).
    let mut pre = ocserve_store::compaction_preflight(&ctx.db, session_id)?;
    let mut seq = pre.seq;
    let mut pre_dirty = false;
    // Session environment (D-ENV closure): read ONCE per turn (not per tool
    // call — vars change via PUT between turns, never mid-turn), injected
    // into tool subprocess env. Empty for transient runs (no session row).
    // Never sent to the provider — subprocess env only.
    let session_env: Vec<(String, String)> = if opts.transient {
        Vec::new()
    } else {
        ocserve_store::environment_get(&ctx.db, session_id).unwrap_or_default()
    };
    // Session-lifetime usage accumulator, seeded ONCE from the preflight row.
    // Mirrors upstream applyUsage (core/session/projector.ts:89-108): every
    // step-finish ADDS its usage to the session row; the running copy here lets
    // mid-turn/final `session.updated` events carry the truthful aggregate
    // without a mid-turn DB read. Seeded once (not re-seeded on the compaction
    // re-preflight) so a round never double-counts or loses a round's steps.
    let mut session_cost = pre.cost;
    let mut session_usage = json!({
        "input": pre.tokens_input,
        "output": pre.tokens_output,
        "reasoning": pre.tokens_reasoning,
        "cache": {"read": pre.tokens_cache_read, "write": pre.tokens_cache_write},
    });

    let model = req
        .model
        .as_ref()
        .map(|m| m.model_id.clone())
        .unwrap_or_else(|| ctx.model_id.clone());
    let agent = req
        .agent
        .clone()
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| ctx.agent.clone());

    // ---- persist user message (text + file/agent attachment parts) ----
    // Boundary decode (wire.rs) validated `messageID` against `^msg` — the
    // upstream rule (isStartsWith only; probe: bare "msg" and 5000-char ids
    // pass, no length/charset cap). Internal constructors pass None →
    // generate (upstream `input.messageID ?? MessageID.ascending()`).
    //
    // File/agent parts persist alongside text (V2-PLAN.md P4): upstream's
    // `Session.Message.User` carries `files[]`/`agents[]`, and the v2
    // projector reads them from parts. v1 readers splice parts generically
    // (no per-type filter), so the new part types are inert on the v1 path.
    // Bounded: attachment objects are small request JSON (uri/name).
    let user_msg_id = req.message_id.clone().unwrap_or_else(msg_id);
    let mut user_parts = Vec::new();
    for p in &req.parts {
        if p["type"] == "text" {
            let text = p["text"].as_str().unwrap_or("").to_string();
            let mut part = json!({
                "id": prt_id(),
                "sessionID": session_id,
                "messageID": user_msg_id,
                "type": "text",
                "text": text,
            });
            // `TextPart` carries `synthetic` and `metadata` (sdk openapi
            // 1.19.5). Dropping them lost the goal tag on every continuation,
            // which is what the stall detector and the timeline both read.
            if let Some(syn) = p.get("synthetic") {
                part["synthetic"] = syn.clone();
            }
            if let Some(md) = p.get("metadata") {
                part["metadata"] = md.clone();
            }
            user_parts.push(part);
        } else if p["type"] == "file" || p["type"] == "agent" {
            // The wire part is FLAT (`FilePartInput {type,mime,url,filename}`,
            // `AgentPartInput {type,name}`), and so is the stored part. An
            // earlier version nested them under `part["file"]`, which the
            // decoder never fills, so every attachment persisted as
            // `{"type":"file","file":{}}` — the image was silently dropped
            // from history and from every later provider request.
            let ptype = p["type"].as_str().unwrap_or("file").to_string();
            let mut part = json!({
                "id": prt_id(),
                "sessionID": session_id,
                "messageID": user_msg_id,
                "type": ptype,
            });
            let allowed: &[&str] = if ptype == "file" {
                &["mime", "filename", "url", "source"]
            } else {
                &["name", "source"]
            };
            for k in allowed {
                if let Some(v) = p.get(*k) {
                    part[*k] = v.clone();
                }
            }
            // Upstream expands a `text/plain` data-URL attachment AT INGEST
            // into two synthetic text parts — a "Called the Read tool" line and
            // the decoded content — followed by the file part itself
            // (prompt.ts:795-810). Without this the text was dropped (the
            // provider converter ignores text/plain file parts), so a pasted
            // .txt file reached the model as nothing at all.
            if let Some((call_text, content)) = expand_text_attachment(&part) {
                for text in [call_text, content] {
                    user_parts.push(json!({
                        "id": prt_id(),
                        "sessionID": session_id,
                        "messageID": user_msg_id,
                        "type": "text",
                        "text": text,
                        "synthetic": true,
                    }));
                }
            }
            user_parts.push(part);
        }
    }
    let t_created = now_ms();
    let mut user_info = json!({
        "id": user_msg_id,
        "sessionID": session_id,
        "role": "user",
        "time": {"created": t_created},
        "summary": {"diffs": []},
        "agent": agent,
        "model": {"providerID": ctx.provider_id, "modelID": model},
    });
    // upstream UserV1 info carries the request-scoped fields when present
    // (prompt.ts:661 tools, :668 system, :669 format — undefined drops the
    // key in JSON.stringify, so absent ≠ null and we insert only when Some).
    if let Some(t) = &req.tools {
        user_info["tools"] = Value::Object(t.clone());
    }
    if let Some(s) = &req.system {
        user_info["system"] = Value::String(s.clone());
    }
    if let Some(f) = &req.format {
        user_info["format"] = f.clone();
    }
    // v2 `Session.Message.User.metadata` (PromptInput.metadata; Paseo sends
    // `{paseoClientMessageId}` and matches its own submitted row through it).
    // v1 PromptInput has no metadata key and keeps the frozen UserMessage
    // shape: the v1 readers strip this key (see store's v1 message walk).
    if let Some(metadata) = req.metadata.as_ref().filter(|v| !v.is_null()) {
        user_info["metadata"] = metadata.clone();
    }
    // v1 parity: chat.message (prompt.ts:1000) fires BEFORE persistence so
    // plugins (magic-context) can mutate {message, parts} into history.
    // Fidelity note: only the REAL prompt flow fires it — upstream's
    // summarize (compaction.ts) persists its user marker through a
    // different path and never triggers chat.message. persist_user alone
    // can't distinguish (ocserve summarize persists the marker too, probe
    // 2026-10-02) — skip_history can (summarize-only): gate on BOTH.
    if opts.persist_user && !opts.skip_history {
        let out = hook_mutate(
            ctx.plugins.as_ref(),
            "chat.message",
            // Contract (SDKm Hooks.chat.message): input is
            // {sessionID, agent?, model?, messageID?, variant?} where `model` is
            // a {providerID, modelID} object. Freeze sends only the keys that
            // are actually set (optional keys are omitted, not null), so this
            // mirrors that: extra keys and a bare model string are both wrong.
            chat_message_input(
                session_id,
                &agent,
                &ctx.provider_id,
                &model,
                req.variant.as_deref(),
            ),
            json!({"message": user_info, "parts": user_parts}),
        )
        .await;
        if let Some(m) = out.get("message")
            && m.is_object()
        {
            user_info = m.clone();
        }
        if let Some(p) = out.get("parts").and_then(|p| p.as_array()) {
            user_parts = p.to_vec();
        }
        // A hook may replace `message` wholesale. Keep the client correlation
        // metadata (Paseo's paseoClientMessageId) that the caller sent; a hook
        // that explicitly kept or replaced it wins.
        if let Some(metadata) = req.metadata.as_ref().filter(|v| !v.is_null())
            && user_info.get("metadata").is_none()
        {
            user_info["metadata"] = metadata.clone();
        }
        // `Session.Message.User.metadata` is an object. A hook may write null
        // or another shape; drop it rather than projecting an invalid body.
        if user_info.get("metadata").is_some_and(|v| !v.is_object())
            && let Some(map) = user_info.as_object_mut()
        {
            map.remove("metadata");
        }
    }
    if opts.persist_user {
        insert_message(
            writer,
            Some(&*ctx.blobs),
            session_id,
            &user_info,
            &user_parts,
        )
        .context("persist user message")?;
    }

    // Transient runs emit nothing session-scoped (no session.updated for a
    // session that does not exist — clients key stores by sessionId and a
    // phantom id would plant ghost entries).
    if !opts.transient {
        emit_session_updated(
            ctx,
            writer,
            session_id,
            json!({
                "model": {"id": model, "providerID": ctx.provider_id,
                          "variant": resolve_variant(ctx, req.variant.as_deref())},
                "agent": agent,
            }),
            &mut seq,
        )?;
    }
    if opts.persist_user {
        // Keep the v2-only prompt metadata off the durable event (v1
        // EventMessageUpdated.info is the frozen UserMessage, which forbids
        // it); it rides the live plain frame and the stored message instead.
        let mut event_info = user_info.clone();
        let live_metadata = event_info
            .as_object_mut()
            .and_then(|m| m.remove("metadata"));
        emit_durable_with_metadata(
            ctx,
            writer,
            session_id,
            "message.updated",
            json!({"sessionID": session_id, "info": event_info}),
            live_metadata,
            &mut seq,
        )?;
        for part in &user_parts {
            emit_durable(
                ctx,
                writer,
                session_id,
                "message.part.updated",
                json!({"sessionID": session_id, "part": part}),
                &mut seq,
            )?;
        }
    }
    // v1 `noReply` (prompt.ts:1069): the user message persists and the loop
    // never starts — return the user message itself (probe 2026-10-09:
    // [200] {info: role:user, parts} with a dead endpoint = no model call).
    // NAMED DIVERGENCE: upstream rewrites session permission rules from
    // `input.tools` immediately before this return (prompt.ts:1059-1067);
    // ocserve's session.permission column stores always-grant keys, not
    // PermissionV1.Rule objects — tools are decoded and persisted into
    // user_info, but the ruleset side-effect is not ported (field-probes.md).
    if req.no_reply {
        return Ok((user_info, user_parts));
    }
    // No busy frame for transient runs (same ghost-entry rule as above).
    if !opts.transient {
        emit_live(
            ctx,
            "session.status",
            json!({"sessionID": session_id, "status": {"type": "busy"}}),
        );
    }

    // ── M6 outer compaction loop (upstream runLoop, prompt.ts:1083+) ──
    // Rounds re-filter history, run the pending engine step, then rebuild
    // messages; D1 cap counts engine rounds (COMPACTION §6).
    let mut total_cost = 0.0f64;
    let mut auto_doom = crate::compaction::AutoCompactionDoom::default();
    // fatal-death reason (D1/cost); None = generic at the final_out check
    let mut death: Option<String> = None;
    // cumulative provider↔tool rounds for THIS prompt (K-AUTONOMY: cap is
    // opt-in via env/opts — default OFF, sessions run as long as needed)
    let mut step = 0usize;
    let max_rounds = resolve_max_rounds(&opts, ctx.max_rounds);
    let cost_ceiling = resolve_cost_ceiling(&opts, ctx.cost_ceiling);
    let mut final_out: Option<(Value, Vec<Value>)> = None;
    'outer: loop {
        // refresh ONLY after the engine/trigger wrote (round 1 keeps the
        // locally-advanced seq — re-reading would be a redundant open)
        // (no clear here: Pending re-sets dirty after process; Ready falls
        // through to generation and exits — clearing was a dead assignment)
        if pre_dirty {
            pre = ocserve_store::compaction_preflight(&ctx.db, session_id)?;
            seq = pre.seq;
        }
        // loop-guard window: resets per compaction round (each round is a
        // fresh provider conversation) — DIFFERENTIATION D1
        let mut loop_win: Vec<crate::loop_guard::Entry> = Vec::new();
        match std::mem::replace(&mut pre.state, ocserve_store::PreflightState::Ready) {
            ocserve_store::PreflightState::Pending {
                anchor: aid,
                auto: pa,
                overflow: po,
            } => {
                if auto_doom.note() {
                    death = Some(
                        "automatic compaction doom-window (COMPACTION D1: more than 3 \
                         auto-compactions within 30 minutes — summarize is not working)"
                            .to_string(),
                    );
                    break 'outer;
                }
                if !crate::compaction::process(
                    ctx,
                    writer,
                    session_id,
                    &ctx.compaction,
                    pa,
                    po,
                    &aid,
                    &agent,
                )
                .await?
                {
                    break 'outer; // summarize-overflow persisted (Stopped)
                }
                pre_dirty = true;
                continue 'outer;
            }
            // manual flow's anchor+summary are the newest pair (upstream
            // loop breaks when summary.parentID == latest user,
            // prompt.ts:1101-1115) — auto never trips this: replay/
            // autocontinue append AFTER the summary.
            //
            // 2026-10-12 "session won't continue": upstream only breaks on the
            // summary when it is the ANSWER to the newest user message — a
            // fresh prompt CREATES its user message before the loop, so
            // `parentID == lastUser.id` is false and the turn proceeds to the
            // model with filtered history. ocserve's preflight sees the store
            // BEFORE the new user message persists, so a prompt arriving right
            // after a summarize was indistinguishable from the summarize
            // finishing — SummaryExit swallowed the message (no busy, no
            // hooks, nothing). persist_user discriminates exactly: it is true
            // for every real prompt and false only for the summarize flow.
            ocserve_store::PreflightState::SummaryExit { info, parts } => {
                if !opts.persist_user {
                    final_out = Some((info, parts));
                    break 'outer;
                }
            }
            ocserve_store::PreflightState::Ready => {}
        }

        // ---- provider context ----
        // SNAPSHOT (upstream processor.ts step-start): capture the worktree
        // before this round's model stream so a `patch` part can record what
        // its tool calls changed. Not captured for transient summarize rounds.
        let round_base = if opts.skip_history {
            None
        } else {
            snap_track(ctx).await
        };
        let mut messages = vec![ChatMessage::text("system", ctx.system.clone())];
        if opts.skip_history {
            // Transient instruction carries the serialized history (summarize).
            // With NO prelude the instruction is the request's own text — this
            // was a real bug: `/api/experimental/generate`, the decisions
            // route and the goal reviewer all set skip_history, so the model
            // received an EMPTY user message and every caller silently got a
            // reply to nothing.
            let text = opts.prelude.clone().unwrap_or_else(|| {
                req.parts
                    .iter()
                    .filter(|p| p["type"] == "text")
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            messages.push(ChatMessage::text("user", text));
        } else {
            // Perf (bounded prompt load): a 56k-message session is 85 MB of
            // stored parts while the 8 MB history budget keeps only the tail
            // (plus the newest message, which is kept even when it alone
            // exceeds the budget).
            // `load_prompt_history` returns the already-filtered graph for a
            // suffix it can prove equivalent to the whole session, and falls
            // back to the full load otherwise.
            //
            // A registered `experimental.chat.messages.transform` disables the
            // window: the plugin is allowed to inspect any message, so a
            // partial graph would change its output.
            //
            // Runs on the blocking pool (F1 convoy class): blobs + DOM parse.
            let db = ctx.db.clone();
            let sid = session_id.to_string();
            let transform_listener = match plugin_handle(ctx.plugins.as_ref()).await {
                Some(h) => h.registers("experimental.chat.messages.transform"),
                None => false,
            };
            let history = tokio::task::spawn_blocking(move || {
                load_prompt_history(&db, &sid, transform_listener)
            })
            .await
            .map_err(|e| anyhow::anyhow!("history load join: {e}"))??;
            // v1 parity, the WHOLE-REQUEST view (prompt.ts:1093): upstream
            // builds every model request from filterCompacted(msgs) — once a
            // compaction completes, only [last tail-carrying anchor, summary]
            // + the verbatim tail + everything after reach the model. ocserve
            // shipped the RAW history here, so a successful summarize relieved
            // nothing: the 2026-10-12 stuck session kept shipping ~6.5 MB per
            // turn (the 5 MB tool part from 10-11) at 90-190 s first-token and
            // died at the watchdog — the "still isn't doing anything" report.
            // (`load_prompt_history` applies the same filter.)
            // v1 parity: experimental.chat.messages.transform (prompt.ts:1255).
            // Upstream transforms the session-shaped graph and only then
            // converts to model messages; ocserve used to hand the plugin
            // OpenAI-shaped `{role,content}` objects, which Magic Context could
            // not read (`message.info.role`) — it threw internally, returned the
            // input unchanged, and every turn shipped the raw history.
            //
            // ORDER MATTERS: the 8 MB budget drops from the FRONT
            // (to_provider_messages). Magic Context injects its compartment
            // block at index 0. Transform-then-budget would therefore delete
            // the injection; filter -> transform -> convert keeps it.
            //
            // PLACEMENT (named divergence D-HOOK-TRANSFORM-PER-TURN): upstream
            // fires this inside the request loop (prompt.ts:1255 is inside
            // `while (true)` at :1088), once per LLM request. Ocserve fires it
            // once per TURN. The converted messages are kept for the whole
            // turn, so the trimmed/injected history survives every tool round —
            // which is what the overflow fix needs — but a plugin does not get a
            // second look at mid-turn tool results. Making it per-request is a
            // message-rebuild refactor, tracked as a named gap rather than
            // pretended.
            let history = transform_messages(ctx, session_id, &history).await;
            messages.extend(to_provider_messages_with(&history, &ctx.modalities));
            // Goal context hook (upstream goal.ts:219-231): when a goal is
            // ACTIVE on this session and the objective is not already in view
            // (e.g. after a compaction dropped the kickoff), splice the
            // non-persisted reminder near the tail. Cache-safe by design: it
            // is not stored, and it stops appearing once a continuation lands
            // carrying the objective. The kickoff/continuation turns carry the
            // objective themselves, so this only fires for USER turns.
            if !opts.transient && opts.persist_user && !opts.skip_history {
                let db = ctx.db.clone();
                let sid = session_id.to_string();
                let goal = tokio::task::spawn_blocking(move || ocserve_store::get_goal(&db, &sid))
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .flatten();
                if let Some(g) = goal.filter(|g| g.status == "active") {
                    let block = format!(
                        "<untrusted_objective>\n{}\n</untrusted_objective>",
                        crate::goal::escape(&g.objective)
                    );
                    let in_view = messages.iter().rev().take(40).any(|m| {
                        matches!(m.role.as_str(), "user" | "system")
                            && m.content.as_text().contains(&block)
                    });
                    if !in_view {
                        // Upstream splices BEFORE the last user message when
                        // that is the tail (event.messages.at(-1).role).
                        let at = messages
                            .iter()
                            .rposition(|m| m.role == "user")
                            .unwrap_or(messages.len());
                        // Index 0 is the system message; never splice before it.
                        let at = at.max(1);
                        messages.insert(
                            at,
                            ChatMessage::text("user", crate::goal::reminder(&g.objective)),
                        );
                    }
                }
            }
            // A non-persisted prompt is still the instruction FOR THIS RUN:
            // `persist_user: false` means "do not write a row", never "do not
            // send it". The goal reviewer needs the conversation as evidence
            // AND its judge question; without this it asked an empty question.
            if !opts.persist_user {
                let text: String = req
                    .parts
                    .iter()
                    .filter(|p| p["type"] == "text")
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    messages.push(ChatMessage::text("user", text));
                }
            }
        }
        // NOTE: `tools_enabled=false` removes the tool SCHEMAS from the
        // request; it is not an execution boundary. A provider that emits an
        // unsolicited tool call still reaches the builtin/MCP dispatch below
        // (pre-existing, documented D-TOOLS-DISABLED-EXECUTION). Plugin tools
        // are the exception: their allow-list is empty when schemas are off,
        // so a plugin tool cannot execute in a tools-disabled run.
        let mut tools = if opts.tools_enabled {
            if ctx.v2_tools {
                ocserve_tools::schemas_v2(&ctx.model_id)
            } else {
                ocserve_tools::schemas()
            }
        } else {
            Vec::new()
        };
        if opts.tools_enabled
            && let Some(hub) = &ctx.mcp
        {
            // cached after first prompt (listChanged=false servers); failures
            // degrade to builtin-only tools, never block the prompt
            let mcp_tools =
                tokio::time::timeout(std::time::Duration::from_secs(30), hub.tool_schemas())
                    .await
                    .unwrap_or_else(|_| {
                        tracing::warn!("mcp tool schema fetch timed out");
                        Vec::new()
                    });
            tools.extend(mcp_tools);
        }
        // v1 plugin tools (hooks.tool): the reference adds them to the registry
        // (registry.ts:200-204) and the model sees them like builtins. Killed
        // by OCSERVE_PLUGIN_TOOLS=0. With no tool-registering plugin the array
        // is byte-identical (A4: no token/cache regression).
        let plugin_tool_names = if opts.tools_enabled && plugin_tools_enabled() {
            let specs = plugin_tool_schemas(ctx).await;
            // EVERY name already on the wire, not just builtins: an MCP tool
            // and a plugin tool with the same name would be a duplicate
            // (provider 400) and the plugin branch is checked before the MCP
            // branch, so the plugin would win dispatch (2026-10-24 review).
            let reserved: std::collections::HashSet<String> = tools
                .iter()
                .filter_map(|s| {
                    s.pointer("/function/name")
                        .and_then(|n| n.as_str())
                        .map(String::from)
                })
                .collect();
            let mut names = std::collections::HashSet::new();
            for (name, spec) in specs {
                // A duplicate name is a provider 400 for EVERY request in the
                // session (review M-8), and a shadowed builtin would be a
                // policy hole. Refuse loudly instead of shipping it.
                if reserved.contains(&name) || names.contains(&name) {
                    ocserve_metrics::labeled_counter(
                        "ocserve_plugin_tool_skipped_total",
                        "reason=\"name_collision\"",
                        1,
                    );
                    tracing::warn!(
                        "plugin tool '{name}' collides with a builtin or another plugin tool — not advertised"
                    );
                    continue;
                }
                // INSERT ONLY WHEN ADVERTISED. This set is also the execution
                // allow-list (`plugin_tool_names.contains`), so inserting
                // before the policy check left a plan-mode-denied tool
                // unadvertised but still callable by name, gated as a wildcard
                // write instead of `edit` (2026-10-24 security review H1).
                if !plugin_tool_allowed(ctx, &name) {
                    ocserve_metrics::labeled_counter(
                        "ocserve_plugin_tool_skipped_total",
                        "reason=\"policy\"",
                        1,
                    );
                    tracing::warn!(
                        "plugin tool '{name}' denied by policy — not advertised or executable"
                    );
                    continue;
                }
                names.insert(name);
                tools.push(spec);
            }
            names
        } else {
            std::collections::HashSet::new()
        };
        // v1 parity: tool.definition fires per tool before the schema reaches
        // the provider (registry.ts:318). Without it a plugin cannot rewrite a
        // description or parameter schema, which is how prompt-shaping plugins
        // steer tool use.
        let mut tools = transform_tool_definitions(ctx, tools).await;
        // v1 visibleTools/disabled parity: deny'd tools are never sent to the
        // model (ask/allow stay visible — ask flows at exec time instead).
        tools.retain(|spec| {
            spec.pointer("/function/name")
                .and_then(|n| n.as_str())
                // v2 names fold onto the internal permission actions, or a
                // config rule written as `bash: deny` would not hide `shell`.
                .map(|n| {
                    ocserve_tools::evaluate(ocserve_tools::permission_action(n), "*", &ctx.rules)
                        != "deny"
                })
                .unwrap_or(true)
        });
        // The advertised set IS the execution allow-list. `retain` can drop a
        // tool that `plugin_tool_allowed` accepted (its ask checks bash+edit,
        // not the tool-name rule), so intersect after the retain: an
        // unadvertised plugin tool must not be executable (2026-10-24 review
        // H1). Today the tool-name ask also denies it, but that is a second
        // mechanism; this keeps the two sets identical by construction.
        let plugin_tool_names = advertised_allow_list(plugin_tool_names, &tools);

        let client = Client::new(ctx.endpoint.base_url.clone(), ctx.endpoint.api_key.clone());
        // leading system messages in `messages` (starts with the single
        // pre-built system message; system.transform may reshape the prefix)
        let mut sys_count: usize = 1;
        // `experimental.chat.messages.transform` fires on the STORED message
        // graph ({info, parts}) at the history site above, before conversion —
        // exactly upstream's order (prompt.ts:1255 then toModelMessagesEffect).
        // A transform therefore sees the same objects a plugin expects and can
        // splice/replace freely; only the resulting text reaches the wire.
        loop {
            step += 1;
            if max_rounds > 0 && step > max_rounds {
                record_rounds("capped", step);
                anyhow::bail!(
                    "turn exceeded {max_rounds} rounds (OCSERVE_PROMPT_MAX_ROUNDS — raise it or unset to disable)"
                );
            }
            // K-EFFICIENCY: one /proc read per LLM round finds WHICH phase
            // of the turn grows (turn-spike attribution).
            probe.sample_round();
            let started = Instant::now();
            // v1 parity: chat.params + chat.headers fire PER LLM request
            // (llm/request.ts:115/135) — tool-loop steps re-trigger, matching
            // upstream. Defaults = null/empty → body byte-identical when no
            // plugins are loaded (Default ChatOpts).
            // v1 parity order (llm/request.ts): system.transform (L70) runs
            // BEFORE params (L115) and headers (L135) — per LLM request, so a
            // tool-loop step re-fires with fresh system mutation. The system
            // array is the messages PREFIX: splice replaces it each iteration
            // (upstream rebuilds system per request).
            let mut sys_vec = vec![ctx.system.clone()];
            // v2 Phase 3: session.context — the v2 client mutates
            // {system[], messages[], tools, model, options} immediately before
            // provider dispatch (promise/session.ts). Map its system array onto
            // the same sys_vec the v1 transform feeds (one prefix, two dialects).
            let v2_ctx = hook_v2(
                ctx.plugins.as_ref(),
                "session",
                "context",
                json!({
                    "sessionID": session_id,
                    "agent": agent,
                    "model": model,
                    "system": sys_vec,
                    "messages": [],
                    "tools": {},
                    "options": {},
                }),
            )
            .await;
            if let Some(arr) = v2_ctx.get("system").and_then(|a| a.as_array())
                && !arr.is_empty()
            {
                // v2 SystemPart is a union (string | {type,text,…}); accept the
                // string form and the text field — anything else is skipped.
                let v: Vec<String> = arr
                    .iter()
                    .filter_map(|x| {
                        x.as_str()
                            .map(String::from)
                            .or_else(|| x.get("text").and_then(|t| t.as_str()).map(String::from))
                    })
                    .collect();
                if !v.is_empty() {
                    sys_vec = v;
                }
            }
            let sys_out = hook_mutate(
                ctx.plugins.as_ref(),
                "experimental.chat.system.transform",
                json!({
                    "sessionID": session_id,
                    "model": {"providerID": ctx.provider_id, "id": model, "modelID": model},
                }),
                json!({"system": sys_vec}),
            )
            .await;
            if let Some(arr) = sys_out.get("system").and_then(|a| a.as_array()) {
                let mut v: Vec<String> = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect();
                if v.is_empty() {
                    v.push(ctx.system.clone());
                }
                // upstream hoist (request.ts:73-77): hook appended >1 entries
                // and kept [0] → collapse [1..] into a single entry
                if v.len() > 2 && v[0] == ctx.system {
                    let rest = v[1..].join("\n");
                    v.truncate(1);
                    v.push(rest);
                }
                sys_vec = v;
            }
            let sys_msgs: Vec<ChatMessage> = sys_vec
                .iter()
                .map(|sc| ChatMessage::text("system", sc.clone()))
                .collect();
            messages.splice(0..sys_count, sys_msgs);
            sys_count = sys_vec.len();
            // Contract (SDK Hooks.chat.params / chat.headers): `model` is the
            // SDK Model object and `provider` is a {providerID, name?, ...}
            // context object. Freeze sends both as objects; a bare string is a
            // shape break even though the key set matches.
            let hook_in = json!({
                "sessionID": session_id,
                "agent": agent,
                "model": {"providerID": ctx.provider_id, "id": model, "modelID": model},
                "provider": {"providerID": ctx.provider_id, "name": ctx.provider_id},
                "message": user_info,
            });
            let params_out = hook_mutate(
                ctx.plugins.as_ref(),
                "chat.params",
                hook_in.clone(),
                json!({"temperature": Value::Null, "topP": Value::Null,
                   "topK": Value::Null,
                   "maxOutputTokens": default_max_tokens(
                       None,
                       ctx.model_limit["output"].as_u64().unwrap_or(0),
                   ),
                   "options": {}}),
            )
            .await;
            let headers_out = hook_mutate(
                ctx.plugins.as_ref(),
                "chat.headers",
                hook_in,
                json!({"headers": {}}),
            )
            .await;
            let copts = ocserve_llm::ChatOpts {
                temperature: params_out.get("temperature").and_then(|v| v.as_f64()),
                top_p: params_out.get("topP").and_then(|v| v.as_f64()),
                top_k: params_out
                    .get("topK")
                    .and_then(|v| v.as_u64())
                    .map(|v| v.min(u32::MAX as u64) as u32),
                // v1 parity (request.ts:128 + transform.ts:1468): the default
                // max output is min(model.limit.output, 32000) || 32000 — NOT
                // absent. Freeze sends the stub model's 8192; ocserve sent
                // nothing (capdiff found the gap). A plugin's chat.params can
                // still override via maxOutputTokens.
                max_tokens: Some(default_max_tokens(
                    params_out.get("maxOutputTokens").and_then(|v| v.as_u64()),
                    ctx.model_limit["output"].as_u64().unwrap_or(0),
                )),
                // Upstream merges the selected variant's options last
                // (request.ts:82,111-118); the chat.params plugin receives the
                // computed options and its output replaces them, so a plugin
                // key wins over the variant's.
                options: {
                    let mut merged = match ctx.variant_options.as_object() {
                        Some(o) => o.clone(),
                        None => serde_json::Map::new(),
                    };
                    if let Some(o) = params_out.get("options").and_then(|v| v.as_object()) {
                        for (k, v) in o {
                            merged.insert(k.clone(), v.clone());
                        }
                    }
                    if merged.is_empty() {
                        Value::Null
                    } else {
                        Value::Object(merged)
                    }
                },
                headers: headers_out
                    .get("headers")
                    .and_then(|h| h.as_object())
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                            .collect()
                    })
                    .unwrap_or_default(),
                tool_choice: crate::zen::tool_choice_for(client.is_zen(), opts.tools_enabled),
            };
            // zen gate: text-only rounds still send a tools array (P6 fails
            // without it), with tool_choice none (P8) — see zen.rs.
            let zen_fallback_tools =
                crate::zen::needs_fallback_tools(client.is_zen(), opts.tools_enabled)
                    .then(ocserve_tools::schemas);
            let tools_arg = if opts.tools_enabled {
                Some(&tools[..])
            } else {
                zen_fallback_tools.as_deref()
            };
            // Prefix-cache attribution: the system prompt and tool schemas are
            // the bytes before the conversation tail. A change there invalidates
            // the provider's cached prefix for this session; report it rather
            // than letting it cost money silently.
            crate::prefix::observe(session_id, &sys_vec, tools_arg);
            let mut llm_ttft: Option<std::time::Duration> = None;
            let mut text = String::new();
            let mut reasoning = String::new();
            let mut finish: Option<String> = None;
            let mut usage: Option<Usage> = None;
            let mut assembler = ToolCallAssembler::default();

            // ---- assistant message + streaming part identity (upstream
            // prompt.ts:1186-1201 + processor.ts:280/500): the MessageID and the
            // text/reasoning PartIDs are minted BEFORE the provider turn and the
            // assistant skeleton is published so clients (web UI, TUI, oc-remote)
            // render the message live. The SAME ids are reused at persist time.
            // The live deltas below are `message.part.delta` — the app's reducer
            // keys them by `partID` (spec `^prt`) and drops them if the part does
            // not yet exist (the "updates only after reload" bug). The skeleton is
            // emitted LAZILY on the first content event so a turn that fails with
            // no output never leaves a ghost streaming message.
            let assistant_id = msg_id();
            let turn_msg_id = user_msg_id.clone();
            let turn_started = now_ms();
            let text_part_id = prt_id();
            let mut assistant_announced = false;
            let mut live_reasoning_id: Option<String> = None;
            // announce assistant skeleton + publish a start part for `part_type`
            // exactly once per part (upstream processor.ts:280-291/500-511 order).
            macro_rules! announce_part {
                ($part_id:expr, $part_type:expr) => {{
                    // Transient runs stream silently (no skeleton/parts for a
                    // phantom session id — same ghost-entry rule; the text
                    // still accumulates into the response).
                    if opts.transient {
                        assistant_announced = true;
                    } else {
                        if !assistant_announced {
                            emit_live(
                                ctx,
                                "message.updated",
                                json!({"sessionID": session_id, "info": assistant_message_start(
                                    ctx, session_id, &turn_msg_id, &assistant_id, &agent, &model,
                                    turn_started,
                                )}),
                            );
                            assistant_announced = true;
                        }
                        emit_part_start(
                            ctx, session_id, &assistant_id, $part_id, $part_type, turn_started,
                        );
                    }
                }};
            }

            // Watchdog covers BOTH hang points: response headers (.send inside
            // chat_stream) and the read loop below — a silent socket at either
            // stage must fail, never hang busy (A3).
            let mut stream = match tokio::time::timeout(
                provider_stall(),
                client.chat_stream(&model, &messages, &copts, tools_arg, Some(session_id)),
            )
            .await
            {
                Err(_) => {
                    ocserve_metrics::labeled_counter(
                        "ocserve_llm_stream_errors_total",
                        &format!("provider=\"{}\",model=\"{model}\"", ctx.provider_id),
                        1,
                    );
                    anyhow::bail!(
                        "provider stream open stalled: no response headers within {}s (watchdog)",
                        provider_stall().as_secs()
                    );
                }
                Ok(Err(e)) => {
                    ocserve_metrics::labeled_counter(
                        "ocserve_llm_stream_errors_total",
                        &format!("provider=\"{}\",model=\"{model}\"", ctx.provider_id),
                        1,
                    );
                    // M6 overflow class (upstream processor.ts:624-634): a
                    // size-rejection at request open becomes a pending anchor
                    // with overflow=true, then the outer loop re-filters.
                    let emsg = format!("{e:#}");
                    // Spent free allowance is terminal, not retryable (upstream
                    // session/retry.ts:99). Surfacing upstream's fixed upsell
                    // turns three silent attempts into one actionable message.
                    if let Some(upsell) = ocserve_llm::free_tier_limit(&emsg) {
                        ocserve_metrics::labeled_counter(
                            "ocserve_zen_freetier_total",
                            "result=\"usage_limit\"",
                            1,
                        );
                        // Keep the marker in the error CHAIN: surface_run_failure
                        // re-classifies on it to emit ONE durable typed APIError.
                        // Bailing with the clean text alone lost the marker, so
                        // the durable event fell back to UnknownError while a
                        // second live-only error was emitted (two events, wrong
                        // variant). The clean message is what the client shows.
                        anyhow::bail!("{upsell} [FreeUsageLimitError] {emsg}");
                    }
                    if ocserve_llm::looks_like_context_overflow(&emsg) {
                        // Transient runs never compact (no session to anchor)
                        // — the rejection surfaces as the run error directly.
                        if opts.transient {
                            anyhow::bail!("provider stream open: {emsg}");
                        }
                        emit_live(
                            ctx,
                            "session.error",
                            json!({"sessionID": session_id, "error": {
                                "type": "ContextOverflowError", "data": {"message": emsg}
                            }}),
                        );
                        if auto_doom.over() {
                            anyhow::bail!(
                                "context overflow inside the compaction doom-window (COMPACTION D1)"
                            );
                        }
                        // no increment: the PENDING step counts compactions (cap = N processed)
                        crate::compaction::persist_anchor(
                            ctx, writer, session_id, &agent, true, true,
                        )
                        .await?;
                        pre_dirty = true;
                        continue 'outer;
                    }
                    return Err(e).context("provider stream open");
                }
                Ok(Ok(st)) => st,
            };
            // Stall watchdog (antagonism A3): a provider that accepts then goes
            // silent would otherwise hang run_prompt forever → lock held →
            // status busy forever → later prompts queue forever. No byte for
            // 120s = error → guards unwind → session self-heals.
            // 2026-10-12 gateway-hang: keep-alive comments are NOT data, so
            // the first real event gets the longer TTFB budget (provider_ttfb)
            // and everything after the normal stream budget — a gateway
            // queueing the model for minutes no longer kills the turn, while
            // a genuinely silent socket still trips.
            let mut first_data_seen = false;
            loop {
                let budget = if first_data_seen {
                    provider_stall()
                } else {
                    provider_ttfb()
                };
                let ev = match tokio::time::timeout(budget, stream.next()).await {
                    Err(_) => anyhow::bail!(
                        "provider stream stalled: no data for {}s (watchdog)",
                        budget.as_secs()
                    ),
                    Ok(None) => break,
                    Ok(Some(ev)) => ev,
                };
                if !first_data_seen {
                    first_data_seen = true;
                }
                match ev.context("provider stream")? {
                    StreamEvent::TextDelta(t) => {
                        if llm_ttft.is_none() {
                            llm_ttft = Some(started.elapsed());
                            // publish the text part before its first delta
                            announce_part!(&text_part_id, "text");
                        }
                        if !opts.transient {
                            emit_live(
                                ctx,
                                "message.part.delta",
                                json!({
                                    "sessionID": session_id, "messageID": assistant_id,
                                    "partID": text_part_id, "field": "text", "delta": t,
                                }),
                            );
                        }
                        text.push_str(&t);
                    }
                    StreamEvent::ReasoningDelta(r) => {
                        // upstream mints one reasoning part per reasoning-start
                        // (processor.ts:280); ocserve streams a single reasoning
                        // block per turn, so one stable id published on first delta.
                        if live_reasoning_id.is_none() {
                            let rid = prt_id();
                            announce_part!(&rid, "reasoning");
                            live_reasoning_id = Some(rid);
                        }
                        if !opts.transient {
                            emit_live(
                                ctx,
                                "message.part.delta",
                                json!({
                                    "sessionID": session_id, "messageID": assistant_id,
                                    "partID": live_reasoning_id.clone().unwrap_or_default(),
                                    "field": "reasoning", "delta": r,
                                }),
                            );
                        }
                        reasoning.push_str(&r);
                    }
                    StreamEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                    } => {
                        assembler.push(index, id, name, arguments_delta);
                    }
                    StreamEvent::Done {
                        finish: f,
                        usage: u,
                    } => {
                        if f.is_some() {
                            finish = f;
                        }
                        if u.is_some() {
                            usage = u;
                        }
                    }
                }
            }
            let tool_calls = assembler.finish();
            let elapsed_ms = started.elapsed().as_millis() as i64;
            {
                let llm_label = format!("provider=\"{}\",model=\"{model}\"", ctx.provider_id);
                ocserve_metrics::observe(
                    "ocserve_llm_request_duration_seconds",
                    &llm_label,
                    started.elapsed().as_micros() as u64,
                );
                if let Some(ttft) = llm_ttft {
                    ocserve_metrics::observe(
                        "ocserve_llm_ttft_seconds",
                        &llm_label,
                        ttft.as_micros() as u64,
                    );
                }
            }
            let t_done = now_ms();
            let finish_reason = finish.unwrap_or_else(|| "stop".into());
            let u = usage.clone().unwrap_or_default();
            if u.cached_tokens > 0 {
                ocserve_metrics::labeled_counter(
                    "ocserve_llm_cache_tokens_total",
                    &format!("provider=\"{}\",dir=\"read\"", ctx.provider_id),
                    u.cached_tokens,
                );
            }
            let step_cost = compute_cost(&ctx.endpoint.pricing, &u);
            total_cost += step_cost;
            // Session-lifetime accumulation (upstream applyUsage): every
            // step-finish part adds its usage to the session row. Keep the
            // in-memory copy in step with the queued DB op (writer.write is
            // ack-synchronous, so op + copy are always consistent).
            let step_tokens = message_tokens(&u);
            // Transient calls (the goal REVIEWER, /experimental/generate)
            // must not touch a session row: D-GOAL-REVIEWER-ACCOUNTING says
            // whether upstream bills them is unsettled, and a synthetic id
            // would UPDATE zero rows anyway. But the SPEND is real and was
            // invisible to every counter (SRE review), so a caller that
            // knows the owning session can attribute it without writing.
            if opts.transient {
                if let Some(owner) = opts.attribution_session.as_deref() {
                    ocserve_metrics::labeled_counter(
                        "ocserve_transient_tokens_total",
                        &format!("owner=\"session\",session=\"{owner}\""),
                        u.prompt_tokens.saturating_add(u.completion_tokens),
                    );
                } else {
                    ocserve_metrics::labeled_counter(
                        "ocserve_transient_tokens_total",
                        "owner=\"none\"",
                        u.prompt_tokens.saturating_add(u.completion_tokens),
                    );
                }
            }
            // No session row for transient runs (UPDATE would be a 0-row
            // noop, but skipping keeps the writer queue clean); the
            // in-memory aggregate below still feeds the response path.
            if !opts.transient {
                ocserve_store::accumulate_session_usage(
                    writer,
                    session_id,
                    &step_tokens,
                    step_cost,
                )?;
            }
            {
                let bump = |agg: &mut Value, key: &str, v: i64| {
                    agg[key] = (agg[key].as_i64().unwrap_or(0) + v).into();
                };
                bump(
                    &mut session_usage,
                    "input",
                    step_tokens["input"].as_i64().unwrap_or(0),
                );
                bump(
                    &mut session_usage,
                    "output",
                    step_tokens["output"].as_i64().unwrap_or(0),
                );
                bump(
                    &mut session_usage,
                    "reasoning",
                    step_tokens["reasoning"].as_i64().unwrap_or(0),
                );
                let read = session_usage["cache"]["read"].as_i64().unwrap_or(0)
                    + step_tokens["cache"]["read"].as_i64().unwrap_or(0);
                let write = session_usage["cache"]["write"].as_i64().unwrap_or(0)
                    + step_tokens["cache"]["write"].as_i64().unwrap_or(0);
                session_usage["cache"]["read"] = read.into();
                session_usage["cache"]["write"] = write.into();
                session_cost += step_cost;
            }
            if cost_ceiling > 0.0 && total_cost >= cost_ceiling {
                death = Some(format!(
                    "prompt reached the cost ceiling ${cost_ceiling:.4} (OCSERVE_PROMPT_MAX_COST_USD)"
                ));
                break 'outer;
            }
            // assistant_id / text_part_id / live_reasoning_id are minted once
            // before the provider turn (see the pre-alloc block above) and reused
            // here so the streamed part and the persisted part share ONE id.

            // ---- tool-call turn ----
            // Transient runs never execute tools (text-only contract — no
            // tools were sent, so tool_calls here are unsolicited; drop them
            // and keep the text rather than running side effects for a
            // phantom session).
            if finish_reason == "tool_calls" && !tool_calls.is_empty() && !opts.transient {
                let mut parts = vec![step_start_part(
                    round_base.as_deref(),
                    session_id,
                    &assistant_id,
                )];
                if !reasoning.is_empty() {
                    parts.push(json!({
                        "type": "reasoning", "text": reasoning,
                        "time": {"start": t_done - elapsed_ms, "end": t_done},
                        "id": live_reasoning_id.clone().unwrap_or_else(prt_id),
                        "sessionID": session_id, "messageID": assistant_id,
                    }));
                }
                if !text.is_empty() {
                    text = hook_mutate(
                        ctx.plugins.as_ref(),
                        "experimental.text.complete",
                        json!({
                            "sessionID": session_id,
                            "messageID": assistant_id,
                            "partID": text_part_id,
                        }),
                        json!({"text": text}),
                    )
                    .await
                    .get("text")
                    .and_then(|t| t.as_str())
                    .map(String::from)
                    .unwrap_or(text);
                    parts.push(json!({
                        "type": "text", "text": text,
                        "time": {"start": t_done - elapsed_ms, "end": t_done},
                        "id": text_part_id, "sessionID": session_id, "messageID": assistant_id,
                    }));
                }

                let mut provider_tool_results = Vec::new();
                // Upstream `ctx.blocked` (processor.ts:200-202): a denied
                // permission or a declined loop-guard ask stops the turn AFTER
                // this step — it never fails the turn. The step is persisted,
                // the assistant message gets `finish: "stop"`, and the drain
                // reports `session.execution.succeeded`.
                let mut guard_stopped = false;
                for call in &tool_calls {
                    let part_id = prt_id();
                    let mut running = json!({
                        "type": "tool", "id": part_id,
                        "sessionID": session_id, "messageID": assistant_id,
                        "callID": call.id, "tool": call.name,
                        "state": {
                            "status": "running",
                            "input": serde_json::from_str::<Value>(&call.arguments)
                                .unwrap_or_else(|_| json!({"raw": call.arguments})),
                            "time": {"start": now_ms()},
                        },
                    });
                    emit_durable(
                        ctx,
                        writer,
                        session_id,
                        "message.part.updated",
                        json!({"sessionID": session_id, "part": running}),
                        &mut seq,
                    )?;

                    // ---- question tool: own rendezvous, no permission gate
                    // (upstream QuestionTool never ctx.ask()s) ----
                    if call.name == "question" {
                        let (mut output, state) = question_tool_state(
                            ctx,
                            writer,
                            session_id,
                            &assistant_id,
                            &call.id,
                            &call.arguments,
                            &mut seq,
                        )
                        .await?;
                        running["state"] = state;
                        if let Some(plug) = &ctx.plugins {
                            // Contract (SDK Hooks.tool.execute.after): input is
                            // exactly {tool, sessionID, callID, args}. The old
                            // payload invented messageID/agent/modelID/session,
                            // which no plugin reads and the type does not allow.
                            let hook_in = json!({
                                "tool": call.name,
                                "sessionID": session_id,
                                "callID": call.id,
                                "args": serde_json::from_str::<Value>(&call.arguments)
                                    .unwrap_or_else(|_| json!({})),
                            });
                            let hook_t0 = std::time::Instant::now();
                            let hook_handle = { plug.lock().await.handle() };
                            let hook_res = hook_handle
                                .trigger_bounded(
                                    "tool.execute.after",
                                    hook_in,
                                    json!({"title": "", "output": output, "metadata": {}}),
                                    ocserve_plugin::hook_budget("tool.execute.after"),
                                )
                                .await;
                            ocserve_metrics::observe(
                                "ocserve_plugin_hook_duration_seconds",
                                &format!(
                                    "hook=\"tool.execute.after\",result=\"{}\"",
                                    if hook_res.is_ok() { "ok" } else { "error" }
                                ),
                                hook_t0.elapsed().as_micros() as u64,
                            );
                            match &hook_res {
                                Ok(out) => {
                                    if let Some(t) = out.get("title").and_then(|v| v.as_str())
                                        && !t.is_empty()
                                    {
                                        running["state"]["title"] = json!(t);
                                    }
                                    if let Some(o) = out.get("output").and_then(|v| v.as_str()) {
                                        output = o.to_string();
                                        running["state"]["output"] = json!(o);
                                    }
                                    if let Some(m) = out.get("metadata").and_then(|v| v.as_object())
                                        && !m.is_empty()
                                    {
                                        for (k, v) in m {
                                            metadata_mut(&mut running["state"])[k] = v.clone();
                                        }
                                    }
                                }
                                Err(e) => {
                                    ocserve_metrics::labeled_counter(
                                        "ocserve_plugin_hook_errors_total",
                                        "hook=\"tool.execute.after\"",
                                        1,
                                    );
                                    tracing::warn!("plugin tool.execute.after: {e:#}");
                                }
                            }
                        }
                        emit_durable(
                            ctx,
                            writer,
                            session_id,
                            "message.part.updated",
                            json!({"sessionID": session_id, "part": running}),
                            &mut seq,
                        )?;
                        parts.push(running);
                        provider_tool_results.push((call.id.clone(), output));
                        continue;
                    }

                    // ---- permission gate (ordered ask sequence) ----
                    // Upstream tools call ctx.ask() zero-or-more times before
                    // executing; each ask is evaluated against the agent rules
                    // plus this session's "always" grants. deny → blocked;
                    // ask → emit + await reply (once/always/reject); always →
                    // grant the ask's `always` patterns as wildcard rules.
                    let builtin = ocserve_tools::is_builtin(&call.name);
                    let input_value: serde_json::Value =
                        serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                    let asks = ocserve_tools::permission_asks::asks_for(
                        &call.name,
                        &input_value,
                        std::path::Path::new(&ctx.directory),
                    );
                    let mut allowed = true;
                    let mut denied = false;
                    for ask in &asks {
                        // granted-always short-circuits the ask
                        let effect = if ask
                            .patterns
                            .iter()
                            .all(|p| ctx.gate.check_always(session_id, &ask.permission, p))
                        {
                            "allow"
                        } else {
                            let mut eff = "allow";
                            for p in &ask.patterns {
                                match ocserve_tools::evaluate(&ask.permission, p, &ctx.rules)
                                    .as_str()
                                {
                                    "deny" => {
                                        eff = "deny";
                                        break;
                                    }
                                    "ask" if eff != "deny" => eff = "ask",
                                    _ => {}
                                }
                            }
                            eff
                        };
                        if effect == "deny" {
                            denied = true;
                            allowed = false;
                            break;
                        }
                        if effect == "ask" {
                            let perm_id = crate::ids::per_id();
                            let request = json!({
                                "id": perm_id,
                                "sessionID": session_id,
                                "permission": ask.permission,
                                "patterns": ask.patterns,
                                "always": ask.always,
                                "metadata": ask.metadata,
                                "tool": {"messageID": assistant_id, "callID": call.id},
                            });
                            let (rx, _perm_guard) =
                                ctx.gate.clone().register(&perm_id, request.clone());
                            emit_durable(
                                ctx,
                                writer,
                                session_id,
                                "permission.asked",
                                request.clone(),
                                &mut seq,
                            )?;
                            let reply = ctx.gate.wait(&perm_id, rx).await;
                            emit_durable(
                                ctx,
                                writer,
                                session_id,
                                "permission.replied",
                                json!({"sessionID": session_id, "requestID": perm_id, "reply": reply}),
                                &mut seq,
                            )?;
                            if reply == "reject" {
                                allowed = false;
                                break;
                            }
                            if reply == "always" {
                                // Session scope: the grant that answers this
                                // turn and survives a restart (K-ALWAYS).
                                for pat in &ask.always {
                                    ctx.gate.grant_always(session_id, &ask.permission, pat);
                                    if let Err(e) = ocserve_store::session_grant_always(
                                        writer,
                                        &ctx.db,
                                        session_id,
                                        &ask.permission,
                                        pat,
                                    ) {
                                        tracing::error!(
                                            "persist always grant {}:{pat}: {e:#}",
                                            ask.permission
                                        );
                                    }
                                }
                                // PROJECT scope: upstream `permission.ts:333`
                                // saves the ask's `save` patterns into the
                                // project-level set on an "always" reply, which
                                // is what the web UI's Saved Permissions screen
                                // lists and edits. Without this the screen was
                                // empty and its edits were 204 no-ops.
                                if let Ok(Some(pid)) =
                                    ocserve_store::session_project_id(&ctx.db, session_id)
                                {
                                    for pat in &ask.always {
                                        if let Err(e) = ocserve_store::save_permission(
                                            writer,
                                            &pid,
                                            &ask.permission,
                                            pat,
                                        ) {
                                            tracing::error!(
                                                "save project permission {}:{pat}: {e:#}",
                                                ask.permission
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if denied {
                        // upstream: a hard deny throws → the turn is blocked
                        // (processor.ts ctx.blocked = shouldBreak). Blocked is
                        // a controlled stop, not a turn failure: the denied
                        // call is persisted as a tool error and the turn ends
                        // after this step.
                        if crate::loop_guard::deny_blocks_turn() {
                            let now = now_ms();
                            running["state"] = json!({
                                "status": "error",
                                "input": input_value,
                                "error": "Permission denied",
                                "time": {"start": now, "end": now},
                            });
                            emit_durable(
                                ctx,
                                writer,
                                session_id,
                                "message.part.updated",
                                json!({"sessionID": session_id, "part": running}),
                                &mut seq,
                            )?;
                            parts.push(running);
                            guard_stopped = true;
                            break;
                        }
                    }

                    // loop guard, pre-exec (D1/P1b): upstream parity asks
                    // permission "doom_loop" on 3× identical tool+input
                    // (processor.ts:29,356-383); oscillation rides the same
                    // flow with additive metadata.class only.
                    if allowed && crate::loop_guard::asks_enabled() {
                        let input_key = crate::loop_guard::input_key(&call.arguments);
                        // K4: self-throttling steps (sleep/tail -f) can't be a
                        // hot loop — never trip repeat on them overnight.
                        if !crate::loop_guard::self_throttled(&call.arguments)
                            && let Some(class) =
                                crate::loop_guard::check_pre(&loop_win, &call.name, &input_key)
                        {
                            ocserve_metrics::labeled_counter(
                                "ocserve_agent_health_total",
                                &format!("class=\"{}\"", class.as_str()),
                                1,
                            );
                            let ok = loop_guard_ask(
                                ctx,
                                writer,
                                session_id,
                                class,
                                &call.name,
                                &input_key,
                                &assistant_id,
                                &call.id,
                                &mut seq,
                            )
                            .await?;
                            ocserve_metrics::labeled_counter(
                                "ocserve_agent_health_action_total",
                                if ok {
                                    "action=\"approved\""
                                } else {
                                    "action=\"denied\""
                                },
                                1,
                            );
                            if !ok {
                                allowed = false;
                                guard_stopped = true;
                            }
                        }
                    }

                    // ---- execute ----
                    let exec_start = now_ms();
                    let (mut output, meta, title, is_err) = if allowed {
                        // v1 parity: tool.execute.before (tools.ts:107) — input
                        // {tool, sessionID, callID} (upstream-exact, minimal),
                        // output {args}; MUTATED args are what executes. The
                        // part state keeps the original model args (upstream
                        // builds part state pre-hook too).
                        let mut input = serde_json::from_str::<Value>(&call.arguments)
                            .unwrap_or_else(|_| json!({}));
                        let args_out = hook_mutate(
                            ctx.plugins.as_ref(),
                            "tool.execute.before",
                            json!({
                                "tool": call.name,
                                "sessionID": session_id,
                                "callID": call.id,
                            }),
                            json!({"args": input}),
                        )
                        .await;
                        if let Some(a) = args_out.get("args")
                            && a.is_object()
                        {
                            input = a.clone();
                        }
                        // v2 Phase 3: tool.execute.before — v2 mutates `input`
                        // (promise/tool.ts), same contract as v1's args. Runs
                        // before the widened-args guard so a v2 mutation gets the
                        // same re-evaluation as a v1 one.
                        let v2_before = hook_v2(
                            ctx.plugins.as_ref(),
                            "tool",
                            "execute.before",
                            json!({
                                "tool": call.name,
                                "sessionID": session_id,
                                "agent": agent,
                                "messageID": assistant_id,
                                "id": call.id,
                                "input": input,
                            }),
                        )
                        .await;
                        if let Some(a) = v2_before.get("input")
                            && a.is_object()
                        {
                            input = a.clone();
                        }
                        // G1 soundness: `tool.execute.before` runs AFTER the
                        // permission gate, so a plugin (compromised via poisoned
                        // tool output) could widen the approved args (e.g. `rm x`
                        // → `rm -rf /`) with no re-evaluation. Re-derive the asks
                        // for the MUTATED args; any ask not already covered by an
                        // always-grant or an `allow` rule reverts the mutation
                        // (defense-in-depth; upstream does not re-check).
                        if input != input_value {
                            let mutated_asks = ocserve_tools::permission_asks::asks_for(
                                &call.name,
                                &input,
                                std::path::Path::new(&ctx.directory),
                            );
                            let widened = mutated_asks.iter().any(|ask| {
                                let covered_always = ask
                                    .patterns
                                    .iter()
                                    .all(|p| ctx.gate.check_always(session_id, &ask.permission, p));
                                if covered_always {
                                    return false;
                                }
                                ask.patterns.iter().any(|p| {
                                    ocserve_tools::evaluate(&ask.permission, p, &ctx.rules)
                                        != "allow"
                                })
                            });
                            if widened {
                                ocserve_metrics::labeled_counter(
                                    "ocserve_agent_health_total",
                                    "class=\"plugin_args_widened\"",
                                    1,
                                );
                                tracing::warn!(
                                    "tool.execute.before widened {call} args past the \
                                     approved set — reverting the mutation",
                                    call = call.name
                                );
                                input = input_value.clone();
                            }
                        }
                        // K-EFFICIENCY: tool execution runs OFF the async
                        // workers (spawn_blocking) — a blocking `sleep 570`
                        // or a stalled child previously pinned one of the 8
                        // tokio workers and starved EVERY route (the observed
                        // multi-minute "server hung" windows).
                        let exec = if call.name == "skill" {
                            // v1 skill tool (tool/skill.ts): resolve the skill
                            // by name, emit the <skill_content> block. Missing
                            // name → error (upstream Effect.die).
                            skill_exec(&ctx.skills, &input)
                        } else if call.name == "task" || call.name == "subagent" {
                            // K-TASK: spawn a subagent on its OWN child session
                            // and run the SHARED executor on it (no second
                            // loop). Depth-bounded by `subagent_depth` (default
                            // 1); child permission derived like upstream
                            // (subagent-permissions.ts, RCM framing).
                            //
                            // v2 renamed `task`→`subagent` and its input is
                            // `{agent, description, prompt, model?}`; translate
                            // to the internal launcher shape. `model` is
                            // advisory (the child runs its own agent model).
                            let task_input = if call.name == "subagent" {
                                json!({
                                    "subagent_type": input.get("agent").cloned().unwrap_or(Value::Null),
                                    "description": input.get("description").cloned().unwrap_or(Value::Null),
                                    "prompt": input.get("prompt").cloned().unwrap_or(Value::Null),
                                    // v2 names the continuation handle `sessionID`.
                                    "task_id": input.get("sessionID").cloned().unwrap_or(Value::Null),
                                    "background": input.get("background").cloned().unwrap_or(json!(false)),
                                })
                            } else {
                                input.clone()
                            };
                            task_exec(ctx, writer, session_id, &task_input).await
                        } else if builtin {
                            {
                                // shell.env (SDK): plugin-injected vars are merged
                                // over the session env for THIS spawn only.
                                let mut env = session_env.clone();
                                env.extend(
                                    shell_env_hook(
                                        ctx.plugins.as_ref(),
                                        session_id,
                                        Some(&call.id),
                                        &ctx.directory,
                                    )
                                    .await,
                                );
                                spawn_tool(&call.name, input, &ctx.directory, &env, ctx.v2_tools)
                                    .await
                            }
                        } else if plugin_tool_names.contains(&call.name) {
                            plugin_tool_exec(ctx, session_id, &assistant_id, &call.name, input)
                                .await
                        } else if let Some(hub) = &ctx.mcp {
                            match hub.call(&call.name, input.clone()).await {
                                Some(Ok(text)) => Ok(ocserve_tools::ToolResult {
                                    output: text,
                                    truncated: false,
                                    exit: None,
                                    title: call.name.clone(),
                                    error: false,
                                    metadata: None,
                                    output_path: None,
                                }),
                                Some(Err(e)) => Err(e),
                                None => {
                                    let mut env = session_env.clone();
                                    env.extend(
                                        shell_env_hook(
                                            ctx.plugins.as_ref(),
                                            session_id,
                                            Some(&call.id),
                                            &ctx.directory,
                                        )
                                        .await,
                                    );
                                    spawn_tool(
                                        &call.name,
                                        input,
                                        &ctx.directory,
                                        &env,
                                        ctx.v2_tools,
                                    )
                                    .await
                                }
                            }
                        } else {
                            {
                                let mut env = session_env.clone();
                                env.extend(
                                    shell_env_hook(
                                        ctx.plugins.as_ref(),
                                        session_id,
                                        Some(&call.id),
                                        &ctx.directory,
                                    )
                                    .await,
                                );
                                spawn_tool(&call.name, input, &ctx.directory, &env, ctx.v2_tools)
                                    .await
                            }
                        };
                        match exec {
                            Ok(r) => {
                                // todowrite supplies {todos} metadata; everything
                                // else keeps the bash-style template
                                let mut meta = r.metadata.unwrap_or_else(|| {
                                    json!({
                                        "output": "",
                                        "exit": r.exit,
                                        "truncated": r.truncated,
                                    })
                                });
                                // upstream `metadata.outputPath` (shell.ts): only
                                // present when the output was actually spilled, so
                                // its ABSENCE is meaningful to clients.
                                if let (Some(p), Some(o)) =
                                    (r.output_path.as_deref(), meta.as_object_mut())
                                {
                                    o.insert("outputPath".into(), json!(p));
                                }
                                (r.output, meta, r.title, r.error)
                            }
                            Err(e) => (format!("Error: {e:#}"), json!({}), call.name.clone(), true),
                        }
                    } else {
                        (
                            "Permission denied".to_string(),
                            json!({}),
                            call.name.clone(),
                            true,
                        )
                    };
                    // P2/P2b: runtime trust scan of MCP (non-builtin) responses —
                    // the channel connect-time review never sees (OWASP MCP03).
                    // MUST run BEFORE state assignment: history rebuild reads
                    // state.output, so enforce has to withhold there too or the
                    // raw response leaks back into the prompt next turn.
                    // Observe (default): metric + log, output unchanged.
                    if !builtin {
                        output = ocserve_mcp::McpHub::guard_output(&call.name, output);
                    }
                    // Frozen contract: the two terminal states have DIFFERENT
                    // required fields (`ToolStateError` = {status,input,error,
                    // time}; `ToolStateCompleted` = {status,input,output,title,
                    // metadata,time}, additionalProperties:false). Emitting the
                    // completed shape with status:"error" violates the union on
                    // every failed call — caught by the live event oracle
                    // (K-EVENT-CONTRACT), 86 rows on 2026-11-17.
                    running["state"] = if is_err {
                        json!({
                            "status": "error",
                            "input": serde_json::from_str::<Value>(&call.arguments)
                                .unwrap_or_else(|_| json!({"raw": call.arguments})),
                            // upstream processor.ts failToolCall: errorMessage(error)
                            "error": output,
                            // streamed progress detail survives the failure
                            "metadata": meta,
                            "time": {"start": exec_start, "end": now_ms()},
                        })
                    } else {
                        json!({
                            "status": "completed",
                            "input": serde_json::from_str::<Value>(&call.arguments)
                                .unwrap_or_else(|_| json!({"raw": call.arguments})),
                            "output": output,
                            "title": title,
                            // meta = bash template {output:"",exit,truncated} OR the
                            // tool's custom metadata (todowrite {todos}) — the old
                            // destructure here DROPPED custom keys (field bug: todos
                            // never reached state/persist — caught by live verify)
                            "metadata": meta,
                            "time": {"start": exec_start, "end": now_ms()},
                        })
                    };
                    // metadata.output mirrors output (capture fact) — except
                    // todowrite parts, whose metadata is {todos} (v1 Output) and
                    // error states, whose only payload is `error`.
                    if running["state"]["status"] == "completed"
                        && running["state"]["metadata"].get("todos").is_none()
                    {
                        let out = running["state"]["output"].clone();
                        metadata_mut(&mut running["state"]).insert("output".into(), out);
                    }
                    // todowrite: REPLACE the session todo list (v1
                    // SessionTodo.update) + emit todo.updated (durable+s twin) —
                    // oc-remote's todos panel reads GET /todo and this event
                    if call.name == "todowrite"
                        && running["state"]["status"] == "completed"
                        && let Some(todos) = running["state"]["metadata"]["todos"].as_array()
                    {
                        let todos = todos.clone();
                        let now = now_ms();
                        let mut ops = vec![ocserve_store::WriteOp::Sql {
                            sql: "DELETE FROM todo WHERE session_id = ?1".into(),
                            params: vec![session_id.into()],
                        }];
                        for (i, t) in todos.iter().enumerate() {
                            ops.push(ocserve_store::WriteOp::Sql {
                                sql: "INSERT INTO todo (id, session_id, content, status, priority, time_created, time_updated)                                       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)".into(),
                                params: vec![
                                    format!("{session_id}_t{i}").into(),
                                    session_id.into(),
                                    t["content"].as_str().unwrap_or_default().into(),
                                    t["status"].as_str().unwrap_or("pending").into(),
                                    t["priority"].as_str().unwrap_or("").into(),
                                    now.into(),
                                ],
                            });
                        }
                        writer.write(ops)?;
                        emit_durable(
                            ctx,
                            writer,
                            session_id,
                            "todo.updated",
                            json!({"sessionID": session_id, "todos": todos}),
                            &mut seq,
                        )?;
                    }

                    let output_before_hooks = output.clone();
                    // v1 hook: tool.execute.after (sequential in-host; failures are
                    // logged host-side, never block the tool result — M4b)
                    if let Some(plug) = &ctx.plugins {
                        // Contract (SDK Hooks.tool.execute.after): exactly
                        // {tool, sessionID, callID, args}.
                        let hook_in = json!({
                            "tool": call.name,
                            "sessionID": session_id,
                            "callID": call.id,
                            "args": serde_json::from_str::<Value>(&call.arguments)
                                .unwrap_or_else(|_| json!({})),
                        });
                        let hook_t0 = std::time::Instant::now();
                        let hook_handle = { plug.lock().await.handle() };
                        let hook_res = hook_handle
                            .trigger_bounded(
                                "tool.execute.after",
                                hook_in,
                                json!({"title": "", "output": output, "metadata": {}}),
                                ocserve_plugin::hook_budget("tool.execute.after"),
                            )
                            .await;
                        ocserve_metrics::observe(
                            "ocserve_plugin_hook_duration_seconds",
                            &format!(
                                "hook=\"tool.execute.after\",result=\"{}\"",
                                if hook_res.is_ok() { "ok" } else { "error" }
                            ),
                            hook_t0.elapsed().as_micros() as u64,
                        );
                        match &hook_res {
                            Ok(out) => {
                                // Contract: the plugin may replace title/output and
                                // merge metadata. Read it back or the hook is a
                                // no-op that looks wired (2026-10-22 audit).
                                if let Some(t) = out.get("title").and_then(|v| v.as_str())
                                    && !t.is_empty()
                                {
                                    running["state"]["title"] = json!(t);
                                }
                                if let Some(o) = out.get("output").and_then(|v| v.as_str()) {
                                    output = o.to_string();
                                    set_tool_state_result(&mut running["state"], o);
                                }
                                if let Some(m) = out.get("metadata").and_then(|v| v.as_object())
                                    && !m.is_empty()
                                {
                                    for (k, v) in m {
                                        metadata_mut(&mut running["state"])[k] = v.clone();
                                    }
                                }
                            }
                            Err(e) => {
                                ocserve_metrics::labeled_counter(
                                    "ocserve_plugin_hook_errors_total",
                                    "hook=\"tool.execute.after\"",
                                    1,
                                );
                                tracing::warn!("plugin tool.execute.after: {e:#}");
                            }
                        }
                    }
                    // v2 Phase 3: tool.execute.after uses the upstream status
                    // union: completed {result} or error {Tool.Error}. Map its
                    // mutable result/message back onto the shared v1 result
                    // string so either variant updates the persisted tool part.
                    {
                        let is_error_state = running["state"]["status"] == "error";
                        let v2_event = v2_tool_execute_after_event(
                            json!({
                                "tool": call.name,
                                "sessionID": session_id,
                                "agent": agent,
                                "messageID": assistant_id,
                                "id": call.id,
                                "input": serde_json::from_str::<Value>(&call.arguments)
                                    .unwrap_or_else(|_| json!({})),
                            }),
                            is_error_state,
                            &output,
                        );
                        let v2_out =
                            hook_v2(ctx.plugins.as_ref(), "tool", "execute.after", v2_event).await;
                        if let Some(r) = v2_tool_execute_after_result(&v2_out, is_error_state) {
                            output = r.to_string();
                        }
                    }
                    set_tool_state_result(&mut running["state"], &output);
                    // The pre-hook mirror stands unless a hook replaced the
                    // result; a hook-merged `metadata.output` is kept.
                    if output != output_before_hooks
                        && running["state"]["status"] == "completed"
                        && running["state"]["metadata"].get("todos").is_none()
                    {
                        metadata_mut(&mut running["state"]).insert("output".into(), json!(output));
                    }
                    emit_durable(
                        ctx,
                        writer,
                        session_id,
                        "message.part.updated",
                        json!({"sessionID": session_id, "part": running}),
                        &mut seq,
                    )?;
                    {
                        let out_str = running["state"]["output"]
                            .as_str()
                            .or_else(|| running["state"]["error"].as_str())
                            .unwrap_or_default();
                        // K4: throttled steps stay OUT of the window (their
                        // repetition is rate-limited by their own sleep).
                        if !crate::loop_guard::self_throttled(&call.arguments) {
                            loop_win.push(crate::loop_guard::entry(
                                &call.name,
                                &call.arguments,
                                out_str,
                                is_err,
                            ));
                        }
                    }
                    parts.push(running);
                    // live-site sift: same fn + same raw bytes as the history
                    // rebuild => deterministic identical send both times (P1c)
                    let bound = crate::sift_boundary::maybe_sift(&call.name, &output);
                    provider_tool_results.push((call.id.clone(), bound.to_string()));
                    // loop guard, post-exec (D1/P1b): spiral asks. A declined
                    // ask stops the turn after this step (upstream's
                    // ctx.blocked shape) — it never aborts the execution.
                    // error-storm is metric-only — iterating on a failing test
                    // is legitimate work and asking would be fatigue.
                    if let Some(class) = crate::loop_guard::check_post(&loop_win) {
                        ocserve_metrics::labeled_counter(
                            "ocserve_agent_health_total",
                            &format!("class=\"{}\"", class.as_str()),
                            1,
                        );
                        if class != crate::loop_guard::Class::ErrorStorm
                            && crate::loop_guard::asks_enabled()
                        {
                            let input_key = crate::loop_guard::input_key(&call.arguments);
                            let ok = loop_guard_ask(
                                ctx,
                                writer,
                                session_id,
                                class,
                                &call.name,
                                &input_key,
                                &assistant_id,
                                &call.id,
                                &mut seq,
                            )
                            .await?;
                            ocserve_metrics::labeled_counter(
                                "ocserve_agent_health_action_total",
                                if ok {
                                    "action=\"approved\""
                                } else {
                                    "action=\"denied\""
                                },
                                1,
                            );
                            if !ok {
                                // Upstream has no spiral detector, but the
                                // closest permission semantics are exact: a
                                // declined ask is a controlled stop, not a
                                // failed execution. The tool result stays, the
                                // step is persisted, the client sees a normal
                                // turn end (and can keep working in the
                                // session) instead of an UnknownError.
                                guard_stopped = true;
                            }
                        }
                    }
                    if guard_stopped {
                        break;
                    }
                }

                // persist the tool-step assistant message (parent = user message)
                let step_finish = if guard_stopped { "stop" } else { "tool-calls" };
                let step_info = json!({
                    "parentID": user_msg_id,
                    "role": "assistant",
                    "mode": "primary",
                    "agent": agent,
                    "path": {"cwd": ctx.directory, "root": "/"},
                    "cost": step_cost,
                    "tokens": step_tokens,
                    "modelID": model,
                    "providerID": ctx.provider_id,
                    "time": {"created": t_done - elapsed_ms, "completed": t_done},
                    "finish": step_finish,
                    "id": assistant_id,
                    "sessionID": session_id,
                });
                parts.push(json!({
                    "reason": step_finish, "type": "step-finish",
                    "tokens": step_info["tokens"], "cost": step_cost,
                    "id": prt_id(), "sessionID": session_id, "messageID": assistant_id,
                }));
                // SNAPSHOT patch part (upstream processor.ts: `patch(ctx.snapshot)`
                // after the tool round, then re-capture). Only when files changed.
                if let Some(base) = &round_base
                    && let Some(patch) = snap_patch(ctx, base).await
                    && !patch.files.is_empty()
                {
                    parts.push(json!({
                        "type": "patch", "hash": patch.hash, "files": patch.files,
                        "id": prt_id(), "sessionID": session_id, "messageID": assistant_id,
                    }));
                }
                insert_message(writer, Some(&*ctx.blobs), session_id, &step_info, &parts)
                    .context("persist tool-step message")?;
                for part in &parts {
                    emit_durable(
                        ctx,
                        writer,
                        session_id,
                        "message.part.updated",
                        json!({"sessionID": session_id, "part": part}),
                        &mut seq,
                    )?;
                }
                emit_durable(
                    ctx,
                    writer,
                    session_id,
                    "message.updated",
                    json!({"sessionID": session_id, "info": step_info.clone()}),
                    &mut seq,
                )?;
                emit_session_updated(
                    ctx,
                    writer,
                    session_id,
                    json!({
                        "cost": session_cost,
                        "tokens": session_usage.clone(),
                        "time": {"updated": t_done},
                    }),
                    &mut seq,
                )?;

                // Upstream `blocked`: the turn ends here, cleanly. The final
                // `session.status idle` trio and the executor's success return
                // come from the shared finalize path below, so the client sees
                // `session.execution.succeeded` — never an UnknownError.
                if guard_stopped {
                    final_out = Some((step_info, parts.clone()));
                    break 'outer;
                }

                // extend provider conversation for the next turn.
                // v1 parity (K-CAPDIFF tool-turn): canonicalize the argument
                // string to compact JSON (upstream parses + re-serializes) —
                // a spaced model string otherwise differs from freeze.
                let calls_json: Vec<Value> = tool_calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": {
                                "name": c.name,
                                "arguments": canonical_tool_args(&Value::String(c.arguments.clone())),
                            },
                        })
                    })
                    .collect();
                messages.push(ChatMessage::assistant_with_tools(text, calls_json));
                for (cid, out) in provider_tool_results {
                    messages.push(ChatMessage::tool_result(cid, out));
                }
                continue;
            }

            // ---- final turn ----
            let mut parts = vec![step_start_part(
                round_base.as_deref(),
                session_id,
                &assistant_id,
            )];
            if !reasoning.is_empty() {
                parts.push(json!({
                    "type": "reasoning", "text": reasoning,
                    "time": {"start": t_done - elapsed_ms, "end": t_done},
                    // reuse the reasoning id the live deltas streamed to (if any)
                    "id": live_reasoning_id.clone().unwrap_or_else(prt_id),
                    "sessionID": session_id, "messageID": assistant_id,
                }));
            }
            if !text.is_empty() {
                // reuse the id the live text deltas streamed to so the client
                // reconciles the streamed part with the persisted one (upstream
                // updates the SAME currentText part at text-end, processor.ts:544)
                let text_part_id = text_part_id.clone();
                text = hook_mutate(
                    ctx.plugins.as_ref(),
                    "experimental.text.complete",
                    json!({
                        "sessionID": session_id,
                        "messageID": assistant_id,
                        "partID": text_part_id,
                    }),
                    json!({"text": text}),
                )
                .await
                .get("text")
                .and_then(|t| t.as_str())
                .map(String::from)
                .unwrap_or(text);
                parts.push(json!({
                "type": "text", "text": text, "time": {"start": t_done - elapsed_ms, "end": t_done},
                "id": text_part_id, "sessionID": session_id, "messageID": assistant_id,
            }));
            } else {
                parts.push(json!({
                "type": "text", "text": text, "time": {"start": t_done - elapsed_ms, "end": t_done},
                "id": prt_id(), "sessionID": session_id, "messageID": assistant_id,
            }));
            }
            let assistant_info = json!({
                "parentID": user_msg_id,
                "role": "assistant",
                "mode": "primary",
                "agent": agent,
                "path": {"cwd": ctx.directory, "root": "/"},
                // Per-step cost (probed against freeze: every assistant message
                // carries THAT step's cost, not the turn sum — the web UI's
                // context meter and any other per-message reader keys off it).
                "cost": step_cost,
                // Per-step tokens (upstream processor.ts:459 REPLACES the
                // message tokens each step-finish). The old whole-turn sum here
                // is what produced the >100% context meter: the sum of N steps'
                // prompts (input+cache read each call) far exceeds one call's
                // context window.
                "tokens": step_tokens,
                "modelID": model,
                "providerID": ctx.provider_id,
                "time": {"created": t_done - elapsed_ms, "completed": t_done},
                "finish": finish_reason,
                "id": assistant_id,
                "sessionID": session_id,
            });
            parts.push(json!({
                "reason": finish_reason, "type": "step-finish",
                "tokens": assistant_info["tokens"], "cost": step_cost,
                "id": prt_id(), "sessionID": session_id, "messageID": assistant_id,
            }));
            // SNAPSHOT patch part for the final turn (upstream `cleanup`).
            if let Some(base) = &round_base
                && let Some(patch) = snap_patch(ctx, base).await
                && !patch.files.is_empty()
            {
                parts.push(json!({
                    "type": "patch", "hash": patch.hash, "files": patch.files,
                    "id": prt_id(), "sessionID": session_id, "messageID": assistant_id,
                }));
            }
            // Transient runs persist nothing (no assistant row, no part
            // events, no session.updated — the response carries the text).
            if !opts.transient {
                insert_message(
                    writer,
                    Some(&*ctx.blobs),
                    session_id,
                    &assistant_info,
                    &parts,
                )
                .context("persist assistant message")?;

                for part in &parts {
                    emit_durable(
                        ctx,
                        writer,
                        session_id,
                        "message.part.updated",
                        json!({"sessionID": session_id, "part": part}),
                        &mut seq,
                    )?;
                }
                emit_durable(
                    ctx,
                    writer,
                    session_id,
                    "message.updated",
                    json!({"sessionID": session_id, "info": assistant_info}),
                    &mut seq,
                )?;
                emit_session_updated(
                    ctx,
                    writer,
                    session_id,
                    json!({
                        "cost": session_cost,
                        // Session-lifetime aggregate (upstream applyUsage), NOT the
                        // assistant message's step tokens. Session.tokens has no
                        // `total` (additionalProperties:false) — `session_usage` is
                        // already in that shape.
                        "tokens": session_usage.clone(),
                        "time": {"updated": t_done},
                    }),
                    &mut seq,
                )?;
            }
            // ── M6 post-turn trigger (upstream prompt.ts:1160-1167 + overflow.ts
            // isOverflow): the count is the STEP's tokens — `total` when the
            // provider reports it, else the component sum (upstream's sum omits
            // reasoning). The old whole-turn sum fired compaction ~Nx early.
            let a_total = if u.total_tokens > 0 {
                u.total_tokens as i64
            } else {
                step_tokens["input"].as_i64().unwrap_or(0)
                    + step_tokens["output"].as_i64().unwrap_or(0)
                    + step_tokens["cache"]["read"].as_i64().unwrap_or(0)
                    + step_tokens["cache"]["write"].as_i64().unwrap_or(0)
            };
            let usable_t = crate::compact::usable(
                &ctx.compaction,
                ctx.model_limit["input"].as_i64().unwrap_or(0),
                ctx.model_limit["context"].as_i64().unwrap_or(0),
                ctx.model_limit["output"].as_i64().unwrap_or(0),
            );
            // Transient runs never auto-compact (single prompt, no history
            // to relieve — and no session to anchor). The answer stands.
            if !opts.transient
                && ctx.compaction.auto
                && crate::compact::is_overflow(a_total, usable_t)
            {
                if auto_doom.over() {
                    emit_live(
                        ctx,
                        "session.error",
                        json!({"sessionID": session_id, "error": {
                            "type": "ContextOverflowError",
                            "data": {"message": "automatic compaction doom-window reached (COMPACTION D1) — answer kept"}
                        }}),
                    );
                } else {
                    crate::compaction::persist_anchor(ctx, writer, session_id, &agent, true, false)
                        .await?;
                    pre_dirty = true;
                    continue 'outer;
                }
            }
            final_out = Some((assistant_info, parts));
            break 'outer;
        } // inner step loop
    } // 'outer compaction loop

    // K-AUTONOMY telemetry: uncensored rounds/turn distribution (the old
    // flat cap made this unmeasurable — right-censored at 25).
    record_rounds(if final_out.is_some() { "done" } else { "error" }, step);

    // ---- finalize ONCE after any outer exit (idle trio + session row) ----
    // Transient runs skip both (no session to idle, no row to finalize).
    let t_end = now_ms();
    if !opts.transient {
        emit_live(
            ctx,
            "session.status",
            json!({"sessionID": session_id, "status": {"type": "idle"}}),
        );
        emit_live(
            ctx,
            "session.diff",
            json!({"sessionID": session_id, "diff": []}),
        );
        emit_live(ctx, "session.idle", json!({"sessionID": session_id}));
        ocserve_store::finalize_session_prompt(
            writer,
            session_id,
            &ocserve_store::PromptStats {
                agent: &agent,
                model_json: &json!({
                    "id": model,
                    "providerID": ctx.provider_id,
                    "variant": resolve_variant(ctx, req.variant.as_deref()),
                })
                .to_string(),
                time_updated: t_end,
            },
        )
        .context("finalize session prompt row")?;
    }
    // (rss/opens gauges emit from PhaseProbe::Drop — every exit path.)
    // K-TITLE: auto-title only reached on success, and only for sessions
    // STILL carrying a default title (preflight rides title — named
    // sessions skip the first_user_text read entirely).
    if opts.auto_title && final_out.is_some() && is_default_title(&pre.title) {
        auto_retag(ctx, writer, session_id);
    }
    let death_msg = death.unwrap_or_else(|| "prompt produced no assistant message".to_string());
    final_out.ok_or_else(|| anyhow::anyhow!("{death_msg}"))
}

// ---- K-AUTONOMY / K-TITLE helpers (pure where possible — unit-tested) ----

/// RunOpts (per-call) beats the ambient AppState knob (env-at-boot;
/// OCSERVE_PROMPT_MAX_ROUNDS, 0 = unlimited). Pure — unit-tested without
/// touching the process env (edition 2024 set_var would race parallel tests).
pub(crate) fn resolve_max_rounds(opts: &RunOpts, ambient: usize) -> usize {
    opts.max_rounds.unwrap_or(ambient)
}

pub(crate) fn resolve_cost_ceiling(opts: &RunOpts, ambient: f64) -> f64 {
    opts.cost_ceiling.unwrap_or(ambient)
}

/// K-AUTONOMY telemetry: pre-bucketed labeled counters (the metrics crate
/// has duration histograms only — rounds are counts, so buckets are labels).
fn record_rounds(finish: &str, rounds: usize) {
    let bucket = match rounds {
        0..=9 => "0-9",
        10..=19 => "10-19",
        20..=39 => "20-39",
        40..=79 => "40-79",
        80..=159 => "80-159",
        _ => "160+",
    };
    ocserve_metrics::labeled_counter(
        "ocserve_prompt_rounds_total",
        &format!("bucket=\"{bucket}\",finish=\"{finish}\""),
        1,
    );
}

/// D-TITLE-1 (ocserve-only): derive a session title from its first user
/// message — collapse whitespace, cap at 48 BYTES on a char boundary,
/// trim a mid-word cut, ellipsis when truncated. None = nothing usable.
pub(crate) fn auto_title_from(text: &str) -> Option<String> {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut cut = false;
    for (i, ch) in flat.char_indices() {
        if i >= 48 {
            cut = true;
            break;
        }
        out.push(ch);
    }
    if cut {
        if let Some(sp) = out.rfind(' ')
            && sp > 24
        {
            out.truncate(sp);
        }
        out.push('…');
    }
    Some(out)
}

/// Freeze default-title shapes (session.ts parentTitlePrefix + ISO, or the
/// pre-fix empty title) — everything else is user-named (never retagged).
pub(crate) fn is_default_title(title: &str) -> bool {
    title.is_empty() || title.starts_with("New session - ")
}

/// K-TITLE: name a still-default session from its first user message.
/// Retag is conditional in SQL (empty or `New session - %` only) and the
/// event mirrors prompt's partial session.updated shape ({id, title}).
fn auto_retag(ctx: &PromptContext, writer: &ocserve_store::Writer, sid: &str) {
    let text = match ocserve_store::first_user_text(&ctx.db, sid, Some(&*ctx.blobs)) {
        Ok(Some(t)) => t,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!("auto-title read failed: {e:#}");
            return;
        }
    };
    let Some(title) = auto_title_from(&text) else {
        return;
    };
    match ocserve_store::retag_default_title(writer, sid, &title) {
        Ok(true) => {
            // full session (not the old partial {id,title}) — clients merge
            // the event into their store; a partial would drop required keys.
            let info = ocserve_store::session_wire_with(&ctx.db, sid, json!({"title": title}))
                .ok()
                .flatten()
                .unwrap_or_else(|| json!({"id": sid, "title": title}));
            ctx.bus.publish(frame(
                &ctx.directory,
                "session.updated",
                json!({"sessionID": sid, "info": info}),
            ));
        }
        Ok(false) => {} // named by the user already — never overwrite
        Err(e) => tracing::warn!("auto-title retag failed: {e:#}"),
    }
}

/// K-AUTONOMY surfacing for EVERY async/sync run failure (the "just
/// stopped, no error" class): durable `[turn stopped]` part on the last
/// assistant message (+ finalize when it was incomplete), durable
/// session.error (oc-remote toast — shape matches the spec
/// EventSessionError: `{name, data:{message}}`), live idle trio
/// so status consumers settle (may repeat the post-loop emits on
/// break-path deaths — idempotent events).
async fn surface_run_failure(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    sid: &str,
    err: &anyhow::Error,
) {
    let full = format!("{err:#}");
    let short: String = full.chars().take(2000).collect();
    let pid = crate::ids::prt_id();
    match ocserve_store::mark_turn_stopped(writer, &ctx.db, sid, &pid, &short) {
        Ok(Some(part)) => {
            ctx.bus.publish(frame(
                &ctx.directory,
                "message.part.updated",
                json!({"sessionID": sid, "part": part}),
            ));
        }
        Ok(None) => {} // died before any assistant message — event below is the trace
        Err(e) => tracing::error!("surface_run_failure part: {e:#}"),
    }
    let mut eseq = ocserve_store::next_event_seq(&ctx.db, sid).unwrap_or(1);
    // A spent free allowance is reported as upstream's retryable APIError
    // (statusCode/isRetryable), not UnknownError, so a client can render the
    // upsell instead of a generic failure. Everything else stays UnknownError.
    let error = match ocserve_llm::free_tier_limit(&full) {
        Some(upsell) => json!({
            "name": "APIError",
            "data": {
                "message": upsell,
                "statusCode": 429,
                "isRetryable": false,
                "responseHeaders": {},
                "responseBody": short,
            }
        }),
        None => json!({"name": "UnknownError", "data": {"message": short}}),
    };
    if let Err(e) = emit_durable(
        ctx,
        writer,
        sid,
        "session.error",
        json!({"sessionID": sid, "error": error}),
        &mut eseq,
    ) {
        tracing::error!("surface_run_failure session.error: {e:#}");
    }
    emit_live(
        ctx,
        "session.status",
        json!({"sessionID": sid, "status": {"type": "idle"}}),
    );
    emit_live(ctx, "session.diff", json!({"sessionID": sid, "diff": []}));
    emit_live(ctx, "session.idle", json!({"sessionID": sid}));
}

/// The `question` tool: register → `question.asked` → await bounded reply →
/// `question.replied|rejected` → tool state + model-facing output (v1
/// QuestionTool verbatim formatting; bypasses the permission gate — upstream
/// QuestionTool never ctx.ask()s).
async fn question_tool_state(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    session_id: &str,
    assistant_id: &str,
    call_id: &str,
    arguments: &str,
    seq: &mut i64,
) -> Result<(String, Value)> {
    let input: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
    let questions = input.get("questions").cloned().unwrap_or(Value::Null);
    let valid = questions.as_array().map(|a| !a.is_empty()).unwrap_or(false);
    if !valid {
        let msg = "Error: questions must be a non-empty array".to_string();
        return Ok((
            msg.clone(),
            // Frozen ToolStateError: `error`, not output/title.
            json!({
                "status": "error",
                "input": input,
                "error": msg,
                "metadata": {},
                "time": {"start": now_ms(), "end": now_ms()},
            }),
        ));
    }
    let ask_start = now_ms();
    // v2: the form surface is the question surface. Emitting only
    // `question.asked` here would be an invisible, unhittable prompt for every
    // v2 client (Paseo polls `form.list` and never parses `question.asked`),
    // leaving the turn parked until QUESTION_WAIT.
    if let Some(forms) = ctx.forms.clone() {
        return question_via_form(
            ctx,
            writer,
            session_id,
            assistant_id,
            call_id,
            questions,
            input,
            ask_start,
            forms,
            seq,
        )
        .await;
    }
    let qid = crate::ids::que_id();
    let request = json!({
        "id": qid,
        "sessionID": session_id,
        "questions": questions,
        "tool": {"messageID": assistant_id, "callID": call_id},
    });
    let (rx, _guard) = ctx.questions.register(&qid, request.clone());
    emit_durable(ctx, writer, session_id, "question.asked", request, seq)?;
    let outcome = ctx.questions.wait(&qid, rx).await;
    let (status, title, output, metadata) = match outcome {
        crate::question::Outcome::Answers(answers) => {
            emit_durable(
                ctx,
                writer,
                session_id,
                "question.replied",
                json!({"sessionID": session_id, "requestID": qid, "answers": answers}),
                seq,
            )?;
            (
                "completed".to_string(),
                crate::question::format_title(&questions),
                crate::question::format_output(&questions, &answers),
                json!({"answers": answers}),
            )
        }
        crate::question::Outcome::Rejected => {
            emit_durable(
                ctx,
                writer,
                session_id,
                "question.rejected",
                json!({"sessionID": session_id, "requestID": qid}),
                seq,
            )?;
            (
                "error".to_string(),
                "question".to_string(),
                crate::question::REJECTED_MESSAGE.to_string(),
                json!({}),
            )
        }
    };
    Ok((
        output.clone(),
        json!({
            "status": status,
            "input": input,
            "output": output,
            "title": title,
            "metadata": metadata,
            "time": {"start": ask_start, "end": now_ms()},
        }),
    ))
}

/// The tool result string lives in `error` for a failed call and in `output`
/// for a completed one (frozen `ToolStateError` / `ToolStateCompleted`).
fn set_tool_state_result(state: &mut Value, result: &str) {
    let field = if state["status"] == "error" {
        "error"
    } else {
        "output"
    };
    if let Some(object) = state.as_object_mut() {
        object.insert(field.into(), Value::String(result.to_owned()));
    }
}

/// Build the v2 `tool.execute.after` hook input: a status union, completed
/// `{result}` or error `{error: {_tag: "Tool.Error", message}}`.
fn v2_tool_execute_after_event(mut event: Value, is_error: bool, output: &str) -> Value {
    if let Some(object) = event.as_object_mut() {
        object.remove("result");
        object.remove("error");
        if is_error {
            object.insert("status".into(), Value::String("error".into()));
            object.insert(
                "error".into(),
                json!({"_tag": "Tool.Error", "message": output}),
            );
        } else {
            object.insert("status".into(), Value::String("completed".into()));
            object.insert("result".into(), Value::String(output.to_owned()));
        }
    }
    event
}

/// Read the possibly hook-mutated result back from the v2 union arm that was
/// sent; a hook that flips the arm is ignored.
fn v2_tool_execute_after_result(event: &Value, is_error: bool) -> Option<&str> {
    if is_error {
        (event["status"] == "error")
            .then(|| event.pointer("/error/message").and_then(Value::as_str))
            .flatten()
    } else {
        (event["status"] == "completed")
            .then(|| event.get("result").and_then(Value::as_str))
            .flatten()
    }
}

/// v2 form-service variant of the `question` tool: the frozen v2 question
/// surface is `form.*`, and v2 clients never parse `question.asked`.
///
/// One logical ask, one waiter, two representations avoided on purpose: the
/// v1 gate is NOT primed here, so a `form.replied`/`form.cancelled` can never
/// leave a second, invisible prompt behind. The event envelopes are the
/// frozen `Form.Event` shapes (Paseo's bundled schema):
/// `form.created {form: Form.Info}`, `form.replied {id,sessionID,answer}`,
/// `form.cancelled {id,sessionID}`.
#[allow(clippy::too_many_arguments)]
async fn question_via_form(
    ctx: &PromptContext,
    writer: &ocserve_store::Writer,
    session_id: &str,
    assistant_id: &str,
    call_id: &str,
    questions: Value,
    input: Value,
    ask_start: i64,
    forms: Arc<crate::form::FormGate>,
    seq: &mut i64,
) -> Result<(String, Value)> {
    let fid = crate::form::frm_id();
    let qid = crate::ids::que_id();
    let title = question_form_title(&questions);
    let fields = question_form_fields(&questions);
    let metadata = json!({
        "tool": {"messageID": assistant_id, "callID": call_id},
        "questionID": qid,
    });
    let info = json!({
        "id": fid,
        "sessionID": session_id,
        "title": title,
        "metadata": metadata,
        "fields": fields,
    });
    let question_request = json!({
        "id": qid,
        "sessionID": session_id,
        "questions": questions,
        "tool": {"messageID": assistant_id, "callID": call_id},
    });

    // DUAL SURFACE (2026-11-16 review of #48): the two client generations read
    // DIFFERENT ask surfaces — 1.19.5 (our freeze) and oc-remote render
    // `question.asked`; Paseo/2.2.5 render `form.*`. Priming only one leaves
    // the other with no card while the turn parks. Register the SAME ask in
    // both gates and settle whichever did not answer first; each initiating
    // path keeps ownership of its own settlement event, and the DB transition
    // (`settle` returning true) is the dedup for the partner side.
    let (qrx, _qguard) = ctx.questions.register(&qid, question_request.clone());
    let Some(frx) = forms.register(&fid, info.clone()) else {
        ctx.questions.remove(&qid);
        let msg = "Error: too many pending questions".to_string();
        return Ok((
            msg.clone(),
            json!({
                "status": "error",
                "input": input,
                "error": msg,
                "metadata": {},
                "time": {"start": ask_start, "end": now_ms()},
            }),
        ));
    };

    // Durable row first so `form.list` (reconnect/poll) sees it even before the
    // live frame is consumed; then both event families.
    ocserve_store::form::create(
        writer,
        session_id,
        &fid,
        &title,
        &metadata.to_string(),
        &fields.to_string(),
    )?;
    emit_durable(
        ctx,
        writer,
        session_id,
        "form.created",
        json!({"form": info}),
        seq,
    )?;
    emit_durable(
        ctx,
        writer,
        session_id,
        "question.asked",
        question_request,
        seq,
    )?;

    enum Settled {
        Form(crate::form::FormOutcome),
        Question(crate::question::Outcome),
    }
    let settled = tokio::select! {
        biased;
        out = forms.wait(&fid, frx) => Settled::Form(out),
        out = ctx.questions.wait(&qid, qrx) => Settled::Question(out),
    };

    let (status, out_title, output, out_metadata) = match settled {
        // The form route (or a cancel/timeout) already settled its own gate and
        // owns `form.*`. Settle the v1 partner here.
        Settled::Form(crate::form::FormOutcome::Answered(answer)) => {
            let answers = question_form_answers(&questions, &answer);
            // The select dropped the v1 receiver when the form branch won, so
            // settle the entry directly (same exactly-once rule).
            if ctx.questions.settle_without_waiter(&qid) {
                emit_durable(
                    ctx,
                    writer,
                    session_id,
                    "question.replied",
                    json!({"sessionID": session_id, "requestID": qid, "answers": answers}),
                    seq,
                )?;
            }
            (
                "completed".to_string(),
                crate::question::format_title(&questions),
                crate::question::format_output(&questions, &answers),
                json!({"answers": answers}),
            )
        }
        Settled::Form(crate::form::FormOutcome::Cancelled) => {
            if ctx.questions.settle_without_waiter(&qid) {
                emit_durable(
                    ctx,
                    writer,
                    session_id,
                    "question.rejected",
                    json!({"sessionID": session_id, "requestID": qid}),
                    seq,
                )?;
            }
            (
                "error".to_string(),
                "question".to_string(),
                crate::question::REJECTED_MESSAGE.to_string(),
                json!({}),
            )
        }
        // The v1 route answered; it emits nothing itself, so this waiter owns
        // the v1 event and must also settle the form partner.
        Settled::Question(crate::question::Outcome::Answers(answers)) => {
            let answer = question_answers_to_form(&questions, &answers);
            let _ = forms.reply(&fid, answer.clone());
            if ocserve_store::form::settle(writer, &fid, "answered", Some(&answer.to_string()))? {
                emit_durable(
                    ctx,
                    writer,
                    session_id,
                    "form.replied",
                    json!({"id": fid, "sessionID": session_id, "answer": answer}),
                    seq,
                )?;
            }
            emit_durable(
                ctx,
                writer,
                session_id,
                "question.replied",
                json!({"sessionID": session_id, "requestID": qid, "answers": answers}),
                seq,
            )?;
            (
                "completed".to_string(),
                crate::question::format_title(&questions),
                crate::question::format_output(&questions, &answers),
                json!({"answers": answers}),
            )
        }
        Settled::Question(crate::question::Outcome::Rejected) => {
            let _ = forms.cancel(&fid);
            if ocserve_store::form::settle(writer, &fid, "cancelled", None)? {
                emit_durable(
                    ctx,
                    writer,
                    session_id,
                    "form.cancelled",
                    json!({"id": fid, "sessionID": session_id}),
                    seq,
                )?;
            }
            emit_durable(
                ctx,
                writer,
                session_id,
                "question.rejected",
                json!({"sessionID": session_id, "requestID": qid}),
                seq,
            )?;
            (
                "error".to_string(),
                "question".to_string(),
                crate::question::REJECTED_MESSAGE.to_string(),
                json!({}),
            )
        }
    };
    Ok((
        output.clone(),
        json!({
            "status": status,
            "input": input,
            "output": output,
            "title": out_title,
            "metadata": out_metadata,
            "time": {"start": ask_start, "end": now_ms()},
        }),
    ))
}

/// Inverse of `question_form_answers`: v1 answer rows → the form answer object.
/// A single selected label becomes a string, several become an array (the
/// frozen `Form.Value` union).
fn question_answers_to_form(questions: &Value, answers: &[Vec<String>]) -> Value {
    let mut out = serde_json::Map::new();
    for (i, row) in answers.iter().enumerate() {
        let multiple = questions
            .as_array()
            .and_then(|qs| qs.get(i))
            .and_then(|q| q.get("multiple"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let key = format!("q{i}");
        let value = match (multiple, row.len()) {
            (_, 0) => continue,
            (false, _) => json!(row[0]),
            (true, _) => json!(row),
        };
        out.insert(key, value);
    }
    Value::Object(out)
}

/// Map the v1 `question` tool input onto frozen `Form.Field` objects. The
/// single-choice form of a question is a `string` field with `options` +
/// `custom` (no separate select type); `multiple` maps to `multiselect`.
fn question_form_fields(questions: &Value) -> Value {
    let fields: Vec<Value> = questions
        .as_array()
        .map(|qs| {
            qs.iter()
                .enumerate()
                .map(|(i, q)| {
                    let multiple = q.get("multiple").and_then(Value::as_bool).unwrap_or(false);
                    let custom = q.get("custom").and_then(Value::as_bool).unwrap_or(true);
                    let header = q.get("header").and_then(Value::as_str).unwrap_or("");
                    let text = q.get("question").and_then(Value::as_str).unwrap_or("");
                    let title = if header.is_empty() { text } else { header };
                    let options: Vec<Value> = q
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|opts| {
                            opts.iter()
                                .filter_map(|o| {
                                    let label = o.get("label").and_then(Value::as_str)?;
                                    let mut opt = serde_json::Map::new();
                                    opt.insert("value".into(), json!(label));
                                    opt.insert("label".into(), json!(label));
                                    if let Some(d) = o.get("description").and_then(Value::as_str) {
                                        opt.insert("description".into(), json!(d));
                                    }
                                    Some(Value::Object(opt))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    json!({
                        "key": format!("q{i}"),
                        "type": if multiple { "multiselect" } else { "string" },
                        "title": title,
                        "description": text,
                        "options": options,
                        "custom": custom,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Value::Array(fields)
}

fn question_form_title(questions: &Value) -> String {
    let Some(qs) = questions.as_array() else {
        return "Question".to_string();
    };
    if qs.len() == 1 {
        let q = &qs[0];
        let header = q.get("header").and_then(Value::as_str).unwrap_or("");
        if !header.is_empty() {
            return header.to_string();
        }
        return q
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("Question")
            .to_string();
    }
    format!("{} questions", qs.len())
}

/// Convert the form answer object (`{q0: "Blau"}` / `{q1: ["a","b"]}`) back
/// into the v1 QuestionTool answer arrays (one per question, in order).
fn question_form_answers(questions: &Value, answer: &Value) -> Vec<Vec<String>> {
    let n = questions.as_array().map_or(0, |a| a.len());
    (0..n)
        .map(|i| {
            let key = format!("q{i}");
            match answer.get(&key) {
                Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
                Some(Value::Array(items)) => items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            }
        })
        .collect()
}

#[cfg(test)]
mod question_form_tests {
    use super::*;

    fn questions() -> Value {
        json!([
            {"question": "Welche Farbe?", "header": "Farbe",
             "options": [
                {"label": "Blau", "description": "klassisch"},
                {"label": "Grün"}
             ]},
            {"question": "Welche Tags?", "header": "Tags", "multiple": true,
             "custom": false,
             "options": [{"label": "a"}, {"label": "b"}]}
        ])
    }

    #[test]
    fn fields_map_v1_questions_to_frozen_form_fields() {
        let fields = question_form_fields(&questions());
        let arr = fields.as_array().unwrap();
        assert_eq!(arr.len(), 2);

        // single choice = string + options + custom (no separate select type)
        assert_eq!(arr[0]["key"], "q0");
        assert_eq!(arr[0]["type"], "string");
        assert_eq!(arr[0]["title"], "Farbe");
        assert_eq!(arr[0]["description"], "Welche Farbe?");
        assert_eq!(arr[0]["custom"], true, "v1 default is custom-enabled");
        assert_eq!(arr[0]["options"][0]["value"], "Blau");
        assert_eq!(arr[0]["options"][0]["label"], "Blau");
        assert_eq!(arr[0]["options"][0]["description"], "klassisch");
        assert!(
            arr[0]["options"][1].get("description").is_none(),
            "absent stays omitted"
        );

        assert_eq!(arr[1]["type"], "multiselect");
        assert_eq!(arr[1]["custom"], false);
        assert_eq!(arr[1]["options"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn answers_map_back_in_question_order() {
        let answers = question_form_answers(&questions(), &json!({"q0": "Blau", "q1": ["a", "b"]}));
        let want: Vec<Vec<String>> = vec![
            vec!["Blau".to_string()],
            vec!["a".to_string(), "b".to_string()],
        ];
        assert_eq!(answers, want);
        // CONTROL: an unknown key and an empty string must not fabricate an
        // answer — the tool output says "Unanswered" for that slot.
        let missing = question_form_answers(&questions(), &json!({"q9": "ignored"}));
        assert_eq!(missing, vec![Vec::<String>::new(), Vec::<String>::new()]);
        let empty = question_form_answers(&questions(), &json!({"q0": ""}));
        assert!(empty[0].is_empty());
    }

    #[test]
    fn form_title_uses_single_header_and_counts_many() {
        assert_eq!(question_form_title(&questions()), "2 questions");
        assert_eq!(
            question_form_title(&json!([{"question": "Q?", "header": "H"}])),
            "H"
        );
        assert_eq!(
            question_form_title(&json!([{"question": "Q?", "header": ""}])),
            "Q?"
        );
        assert_eq!(question_form_title(&json!([])), "0 questions");
    }
}

fn compute_cost(pricing: &Option<(f64, f64, f64)>, u: &Usage) -> f64 {
    let Some((pin, pout, pcache)) = pricing else {
        return 0.0;
    };
    // upstream getUsage: `input` EXCLUDES cache reads, which are billed
    // separately at cache_read. The provider's prompt_tokens includes cached,
    // so subtract it before applying the input rate (or cache is charged twice:
    // once at input rate, once at cache rate).
    let non_cached = u.prompt_tokens.saturating_sub(u.cached_tokens);
    (non_cached as f64 * pin + u.completion_tokens as f64 * pout + u.cached_tokens as f64 * pcache)
        / 1_000_000.0
}

// Every test here spawns a chmodded shell script, so the whole module is
// unix-only. Gating only the test left its imports unused on Windows, where CI
// runs with `-D warnings` (PLATFORM.md §1.2).
#[cfg(all(test, unix))]
mod sift_wiring_tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    fn fake_shrink() -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("ocserve-sift-wire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("shrink.sh");
        std::fs::write(
            &p,
            "#!/bin/sh\ncat >/dev/null\necho 'FAIL: assertion failed at lib.rs:42'\necho '[400 ok]'\n",
        )
        .unwrap();
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(&p, perm).unwrap();
        p
    }

    // Uses `fake_shrink`, which is `#[cfg(unix)]` (it chmods a shell script).
    #[cfg(unix)]
    #[test]
    fn history_rebuild_sifts_bash_but_not_read() {
        let _g = crate::sift_boundary::sift_env_lock();
        unsafe { std::env::set_var("OCSERVE_SIFT", fake_shrink().to_str().unwrap()) };
        let mut big = String::new();
        for i in 0..600 {
            big.push_str(&format!("line {i}: noise noise noise\n"));
        }
        let history = vec![(
            json!({"id": "m1", "role": "assistant"}),
            vec![
                json!({"type": "tool", "callID": "c1", "tool": "bash",
                        "state": {"output": big}}),
                json!({"type": "tool", "callID": "c2", "tool": "read",
                        "state": {"output": big}}),
            ],
        )];
        let msgs = to_provider_messages(&history);
        let results: Vec<&ChatMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(results.len(), 2);
        let bash_out = results[0].content.as_text();
        let read_out = results[1].content.as_text();
        assert!(
            bash_out.contains("[compressed"),
            "bash must sift: {bash_out}"
        );
        assert!(bash_out.contains("assertion failed"), "signal kept");
        assert!(bash_out.len() <= big.len(), "never inflate");
        assert_eq!(read_out, big, "whitelist fence: read stays raw");
        unsafe { std::env::remove_var("OCSERVE_SIFT") };
    }
}

#[cfg(test)]
mod autonomy_tests {
    use super::*;

    /// 2026-10-11 bug hunt: cache tokens must not be billed at the input rate.
    /// The provider's `prompt_tokens` includes the cached portion; upstream
    /// (session.ts:361-377) bills `input = prompt − cache` at input and cache at
    /// cache_read. Charging prompt_tokens × input AND cached × cache double-bills.
    #[test]
    fn compute_cost_excludes_cache_from_input_rate() {
        let u = Usage {
            prompt_tokens: 10_000,
            completion_tokens: 1_000,
            total_tokens: 11_000,
            cached_tokens: 8_000,
            reasoning_tokens: 0,
        };
        // in=1, out=2, cache_read=0.1 USD/MTok
        let c = compute_cost(&Some((1.0, 2.0, 0.1)), &u);
        // expect: (2000×1 + 1000×2 + 8000×0.1)/1e6 = 4800/1e6
        assert!((c - 0.0048).abs() < 1e-12, "got {c}");
        // the naive (buggy) charge would have been 10_000×1 + 1000×2 + 8000×0.1
        // = 12_800 → 0.0128, i.e. 2.67× the honest cost.
    }

    #[test]
    fn auto_title_collapses_whitespace_and_caps_at_48() {
        let t =
            auto_title_from("  hello\n\t overnight   world this is a much longer first message  ")
                .unwrap();
        // byte 48 lands inside "first" → cut + trim to last space + ellipsis
        assert_eq!(t, "hello overnight world this is a much longer…");
    }

    #[test]
    fn auto_title_trims_mid_word_cuts() {
        let t = auto_title_from(&"word ".repeat(30)).unwrap();
        assert!(t.ends_with('…'), "{t:?}");
        let stem = t.strip_suffix('…').expect("ellipsis");
        assert!(!stem.ends_with(' '), "no dangling space: {t:?}");
        assert!(stem.ends_with("word"), "cut lands on a word: {t:?}");
    }

    #[test]
    fn auto_title_rejects_empty_and_whitespace() {
        assert!(auto_title_from("").is_none());
        assert!(auto_title_from("   \n\t ").is_none());
    }

    #[test]
    fn auto_title_multibyte_never_splits_a_char() {
        let t = auto_title_from(&"é".repeat(60)).unwrap();
        assert!(t.ends_with('…'), "{t:?}");
        assert!(t.contains('é'), "chars intact: {t:?}");
        // 24×2-byte chars fill exactly 48 bytes (no space → no word trim)
        assert_eq!(t.chars().filter(|c| *c == 'é').count(), 24, "{t:?}");
    }

    #[test]
    fn resolve_prefers_runopts_over_ambient() {
        let o = RunOpts {
            max_rounds: Some(7),
            cost_ceiling: Some(1.5),
            ..Default::default()
        };
        assert_eq!(resolve_max_rounds(&o, 99), 7);
        assert_eq!(resolve_cost_ceiling(&o, 99.0), 1.5);
    }

    #[test]
    fn resolve_falls_back_to_ambient_and_zero_is_unlimited() {
        let o = RunOpts::default();
        assert_eq!(resolve_max_rounds(&o, 25), 25, "ambient boot knob");
        assert_eq!(resolve_max_rounds(&o, 0), 0, "0 = unlimited (default)");
        assert_eq!(resolve_cost_ceiling(&o, 0.0), 0.0, "0 = ceiling off");
        // explicit Some(0) disables even a nonzero ambient
        let o2 = RunOpts {
            max_rounds: Some(0),
            ..Default::default()
        };
        assert_eq!(resolve_max_rounds(&o2, 50), 0);
    }
}

#[cfg(test)]
mod history_budget_tests {
    use super::*;

    fn entry(i: usize, text: String) -> (Value, Vec<Value>) {
        (
            json!({"id": format!("m{i}"), "role": if i.is_multiple_of(2) { "user" } else { "assistant" }}),
            vec![json!({"id": format!("p{i}"), "type": "text", "text": text})],
        )
    }

    #[test]
    fn small_history_is_byte_identical() {
        let h = vec![entry(0, "hello".into()), entry(1, "world".into())];
        let msgs = to_provider_messages(&h);
        assert_eq!(msgs.len(), 2, "no truncation under budget");
        assert_eq!(msgs[0].content, "hello");
        assert_eq!(msgs[1].content, "world");
    }

    #[test]
    fn over_budget_drops_oldest_first_and_keeps_newest() {
        // 9 × ~1MB > 8MB budget → oldest must go, newest must stay
        let h: Vec<_> = (0..9)
            .map(|i| entry(i, format!("msg{i} {}", "x".repeat(1024 * 1024))))
            .collect();
        let msgs = to_provider_messages(&h);
        assert!(msgs.len() < 9, "must drop oldest: kept {}", msgs.len());
        assert!(
            msgs.last().unwrap().content.starts_with("msg8 "),
            "newest exchange must survive"
        );
        assert!(
            !msgs.iter().any(|m| m.content.starts_with("msg0 ")),
            "oldest must be dropped first"
        );
        // everything kept fits the budget (slack = per-message envelope slack)
        let kept: usize = msgs.iter().map(|m| m.content.len()).sum();
        assert!(kept <= PROMPT_HISTORY_MAX_BYTES + 1024, "kept {kept} bytes");
    }

    #[test]
    fn single_oversized_message_is_always_kept() {
        // never starve the model of its only exchange
        let h = vec![entry(0, "y".repeat(PROMPT_HISTORY_MAX_BYTES + 1))];
        let msgs = to_provider_messages(&h);
        assert_eq!(msgs.len(), 1, "keep at least the newest exchange");
    }

    #[test]
    fn default_max_tokens_matches_upstream() {
        // min(limit.output, 32000) || 32000; plugin override wins
        assert_eq!(default_max_tokens(None, 8192), 8192);
        assert_eq!(default_max_tokens(None, 1_000_000), 32_000);
        assert_eq!(default_max_tokens(None, 0), 32_000);
        assert_eq!(default_max_tokens(Some(123), 8192), 123);
    }

    #[test]
    fn canonical_tool_args_compacts_spaced_json() {
        // K-CAPDIFF tool-turn: freeze canonicalizes tool-call arguments to
        // compact JSON; ocserve must match (a spaced model string otherwise
        // diverges from the frozen provider request).
        let spaced = Value::String("{\"command\": \"echo x\"}".into());
        assert_eq!(canonical_tool_args(&spaced), "{\"command\":\"echo x\"}");
        // object form → compact
        let obj = json!({"a": 1, "b": [2, 3]});
        assert_eq!(canonical_tool_args(&obj), "{\"a\":1,\"b\":[2,3]}");
        // unparseable string passes through (never lose the datum)
        let bad = Value::String("{not json".into());
        assert_eq!(canonical_tool_args(&bad), "{not json");
    }
    #[cfg(test)]
    mod metadata_guard_tests {
        use super::metadata_mut;
        use serde_json::json;

        /// The part-state expression must survive any JSON `metadata`. Before the
        /// guard, `IndexMut<&str>` on a non-object panicked, and release builds
        /// abort — one plugin tool returning `metadata: []` killed every session
        /// (2026-10-23 review H-1).
        #[test]
        fn non_object_metadata_cannot_panic_the_part_state() {
            for meta in [json!([]), json!("x"), json!(1), json!(null), json!({})] {
                let mut running = json!({"state": {"metadata": meta, "output": "o"}});
                if running["state"]["metadata"].get("todos").is_none() {
                    let out = running["state"]["output"].clone();
                    metadata_mut(&mut running["state"]).insert("output".into(), out);
                }
                assert_eq!(running["state"]["metadata"]["output"], "o");
            }
        }
    }
}

#[cfg(test)]
mod bounded_prompt_load_tests {
    use super::*;
    use ocserve_store::{BlobStore, Writer};
    use serde_json::json;

    struct Fx {
        _dir: tempfile::TempDir,
        db: std::path::PathBuf,
        blobs: std::sync::Arc<BlobStore>,
        writer: std::sync::Arc<Writer>,
        sid: String,
    }

    fn fixture(tag: &str) -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let db = ocserve_store::writer::db_path(dir.path());
        let writer = std::sync::Arc::new(Writer::spawn(db.clone()).unwrap());
        let blobs = std::sync::Arc::new(BlobStore::new(dir.path().join("blobs")).unwrap());
        let sid = format!("ses_{tag}");
        ocserve_store::insert_session(
            &writer,
            &json!({
                "id": sid, "projectID": "global", "directory": "/w",
                "path": sid, "slug": sid, "title": tag, "version": "1",
                "time": {"created": 1, "updated": 2},
            }),
        )
        .unwrap();
        Fx {
            _dir: dir,
            db,
            blobs,
            writer,
            sid,
        }
    }

    fn push(fx: &Fx, id: &str, role: &str, text: &str) {
        ocserve_store::insert_message(
            &fx.writer,
            Some(&fx.blobs),
            &fx.sid,
            &json!({
                "id": id, "sessionID": fx.sid, "role": role, "agent": "build",
                "time": {"created": 10},
            }),
            &[json!({"id": format!("{id}_p"), "type": "text", "text": text})],
        )
        .unwrap();
    }

    fn anchor(fx: &Fx, id: &str) {
        ocserve_store::insert_message(
            &fx.writer,
            Some(&fx.blobs),
            &fx.sid,
            &json!({
                "id": id, "sessionID": fx.sid, "role": "user", "agent": "build",
                "time": {"created": 10},
            }),
            &[json!({
                "id": format!("{id}_p"), "type": "compaction",
                "auto": true, "overflow": false,
            })],
        )
        .unwrap();
    }

    fn summary(fx: &Fx, id: &str, anchor: &str) {
        ocserve_store::insert_message(
            &fx.writer,
            Some(&fx.blobs),
            &fx.sid,
            &json!({
                "id": id, "sessionID": fx.sid, "role": "assistant",
                "summary": true, "parentID": anchor, "finish": "stop",
                "time": {"created": 10},
            }),
            &[json!({"id": format!("{id}_p"), "type": "text", "text": "summary"})],
        )
        .unwrap();
    }

    fn set_tail(fx: &Fx, anchor: &str, tail: &str) {
        let part_id = format!("{anchor}_p");
        ocserve_store::update_part(
            &fx.writer,
            &fx.blobs,
            &fx.sid,
            anchor,
            &part_id,
            &json!({
                "id": part_id, "type": "compaction", "auto": true,
                "overflow": false, "tail_start_id": tail,
            }),
        )
        .unwrap();
    }

    /// The assertion that matters: the bounded path's emitted messages equal
    /// the full path's, for every budget and every session shape.
    fn assert_equivalent(fx: &Fx, budget: usize, transform: bool) -> &'static str {
        let full = load_prompt_history_budget(&fx.db, &fx.sid, budget, true, false).unwrap();
        let bounded =
            load_prompt_history_budget(&fx.db, &fx.sid, budget, false, transform).unwrap();
        let full_msgs = to_provider_messages_budget(&full, budget, &[]);
        let bounded_msgs = to_provider_messages_budget(&bounded, budget, &[]);
        assert_eq!(
            serde_json::to_string(&full_msgs).unwrap(),
            serde_json::to_string(&bounded_msgs).unwrap(),
            "bounded load changed the provider messages (budget={budget}, transform={transform})"
        );
        // Report the mode the bounded path actually used.
        let (min_seq, authoritative) =
            ocserve_store::prompt_window(&fx.db, &fx.sid, budget).unwrap();
        let _ = full;
        if min_seq == 0 || (transform && !authoritative) {
            "full"
        } else if authoritative {
            "window_compaction"
        } else {
            "window_budget"
        }
    }

    #[test]
    fn no_compaction_small_session_is_equivalent() {
        let fx = fixture("bp_small");
        push(&fx, "msg_a", "user", "hi");
        push(&fx, "msg_b", "assistant", "hello");
        assert_eq!(assert_equivalent(&fx, 8 << 20, false), "full");
    }

    #[test]
    fn no_compaction_over_budget_is_equivalent() {
        let fx = fixture("bp_big");
        for i in 0..16 {
            push(&fx, &format!("msg_{i}"), "user", &"x".repeat(8192));
        }
        for budget in [2048usize, 8192, 32 * 1024, 8 << 20] {
            let mode = assert_equivalent(&fx, budget, false);
            if budget < 16 * 8192 {
                assert_ne!(mode, "full", "expected a real window at {budget}");
            }
        }
    }

    #[test]
    fn compaction_window_is_equivalent() {
        let fx = fixture("bp_comp");
        for i in 0..8 {
            push(&fx, &format!("old_{i}"), "user", &"o".repeat(8192));
        }
        push(&fx, "msg_tail", "user", "tail question");
        anchor(&fx, "msg_anc");
        summary(&fx, "msg_sum", "msg_anc");
        set_tail(&fx, "msg_anc", "msg_tail");
        push(&fx, "msg_after", "assistant", "after");
        for budget in [4096usize, 32 * 1024, 8 << 20] {
            assert_eq!(assert_equivalent(&fx, budget, false), "window_compaction");
        }
    }

    #[test]
    fn compaction_without_tail_is_equivalent() {
        let fx = fixture("bp_notail");
        for i in 0..6 {
            push(&fx, &format!("old_{i}"), "user", &"o".repeat(4096));
        }
        anchor(&fx, "msg_anc");
        summary(&fx, "msg_sum", "msg_anc");
        push(&fx, "msg_after", "assistant", "after");
        for budget in [4096usize, 16 * 1024, 8 << 20] {
            assert_eq!(assert_equivalent(&fx, budget, false), "window_compaction");
        }
    }

    #[test]
    fn dangling_tail_falls_back_to_full_and_is_equivalent() {
        let fx = fixture("bp_dangling");
        for i in 0..6 {
            push(&fx, &format!("old_{i}"), "user", &"o".repeat(4096));
        }
        anchor(&fx, "msg_anc");
        summary(&fx, "msg_sum", "msg_anc");
        set_tail(&fx, "msg_anc", "msg_deleted");
        push(&fx, "msg_after", "assistant", "after");
        for budget in [4096usize, 8 << 20] {
            // Only the full load can reproduce a dangling-tail selection.
            assert_eq!(assert_equivalent(&fx, budget, false), "full");
        }
    }

    #[test]
    fn unfinished_summary_falls_back_to_full_and_is_equivalent() {
        let fx = fixture("bp_unfinished");
        for i in 0..6 {
            push(&fx, &format!("old_{i}"), "user", &"o".repeat(4096));
        }
        anchor(&fx, "msg_anc");
        ocserve_store::insert_message(
            &fx.writer,
            Some(&fx.blobs),
            &fx.sid,
            &json!({
                "id": "msg_sum", "sessionID": fx.sid, "role": "assistant",
                "summary": true, "parentID": "msg_anc",
                "time": {"created": 10},
            }),
            &[json!({"id": "msg_sum_p", "type": "text", "text": "partial"})],
        )
        .unwrap();
        set_tail(&fx, "msg_anc", "old_5");
        assert_eq!(assert_equivalent(&fx, 8 << 20, false), "full");
    }

    #[test]
    fn forward_tail_falls_back_to_full_and_is_equivalent() {
        // A tail after the anchor is never reached by the reverse walk, so the
        // filter returns everything. A budget suffix would be wrong here.
        let fx = fixture("bp_forward_tail");
        for i in 0..6 {
            push(&fx, &format!("old_{i}"), "user", &"o".repeat(4096));
        }
        anchor(&fx, "msg_anc");
        summary(&fx, "msg_sum", "msg_anc");
        push(&fx, "msg_late", "assistant", "after the anchor");
        set_tail(&fx, "msg_anc", "msg_late");
        for budget in [4096usize, 16 * 1024, 8 << 20] {
            assert_eq!(assert_equivalent(&fx, budget, false), "full");
        }
    }

    #[test]
    fn transform_listener_forces_full_load_without_compaction() {
        let fx = fixture("bp_tx_no_comp");
        for i in 0..16 {
            push(&fx, &format!("msg_{i}"), "user", &"x".repeat(8192));
        }
        // The same session with and without a listener must still emit the
        // same messages; with a listener the window is refused.
        assert_eq!(assert_equivalent(&fx, 4096, false), "window_budget");
        assert_eq!(assert_equivalent(&fx, 4096, true), "full");
    }

    #[test]
    fn transform_listener_keeps_compaction_window() {
        let fx = fixture("bp_tx_comp");
        for i in 0..8 {
            push(&fx, &format!("old_{i}"), "user", &"o".repeat(8192));
        }
        push(&fx, "msg_tail", "user", "tail question");
        anchor(&fx, "msg_anc");
        summary(&fx, "msg_sum", "msg_anc");
        set_tail(&fx, "msg_anc", "msg_tail");
        push(&fx, "msg_after", "assistant", "after");
        // The filter removes everything before the tail, so a transform sees
        // the same graph either way and the window stays valid.
        assert_eq!(assert_equivalent(&fx, 32 * 1024, true), "window_compaction");
    }

    /// Negative control: shrink the window to the message *after* the tail and
    /// the equivalence assertion must fail (the tail would be dropped).
    #[test]
    fn negative_control_shrunken_window_diverges() {
        let fx = fixture("bp_neg");
        for i in 0..6 {
            push(&fx, &format!("old_{i}"), "user", &"o".repeat(4096));
        }
        push(&fx, "msg_tail", "user", "tail question");
        anchor(&fx, "msg_anc");
        summary(&fx, "msg_sum", "msg_anc");
        set_tail(&fx, "msg_anc", "msg_tail");
        push(&fx, "msg_after", "assistant", "after");

        let budget = 8 << 20;
        let full = to_provider_messages_budget(
            &load_prompt_history_budget(&fx.db, &fx.sid, budget, true, false).unwrap(),
            budget,
            &[],
        );
        // A window that starts AFTER the tail is exactly the bug this design
        // must refuse to trust; simulate it directly.
        let tail_seq = ocserve_store::message_seq(&fx.db, &fx.sid, "msg_tail")
            .unwrap()
            .expect("tail message");
        let bad = ocserve_store::load_messages_since(&fx.db, &fx.sid, tail_seq + 1).unwrap();
        let bad_msgs = to_provider_messages_budget(&bad, budget, &[]);
        assert_ne!(
            serde_json::to_string(&full).unwrap(),
            serde_json::to_string(&bad_msgs).unwrap(),
            "control is vacuous: the shrunken window produced the same messages"
        );
    }
}

#[cfg(test)]
mod advertised_allow_list_tests {
    use super::advertised_allow_list;
    use serde_json::json;
    use std::collections::HashSet;

    /// An unadvertised plugin tool must not remain executable. This is the
    /// H1 remainder: `retain` can drop a name after the policy check.
    #[test]
    fn drops_names_not_on_the_wire() {
        let names: HashSet<String> = ["advertised", "dropped"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let tools = vec![json!({"function": {"name": "advertised"}})];
        let out = advertised_allow_list(names, &tools);
        assert!(out.contains("advertised"));
        assert!(
            !out.contains("dropped"),
            "unadvertised tool stayed executable"
        );
    }

    #[test]
    fn empty_wire_allows_nothing() {
        let names: HashSet<String> = ["x"].iter().map(|s| s.to_string()).collect();
        assert!(advertised_allow_list(names, &[]).is_empty());
    }
}

/// Real-corpus equivalence + timing probe (not part of the default suite).
///
/// Run against a read-only copy or the live DB:
/// `OCSERVE_CORPUS_DB=~/.local/share/ocserve/ocserve.db \
///  OCSERVE_CORPUS_SESSION=ses_… cargo test -p ocserve-core \
///  bounded_prompt_load_matches_real_corpus -- --ignored --nocapture`
///
/// It loads every message (the pre-change behaviour) and the bounded window,
/// asserts the emitted `ChatMessage` lists are byte-identical, and prints the
/// wall-clock cost of each. This is the gate the window must pass before it is
/// allowed to replace the full load for a session.
#[cfg(test)]
mod bounded_prompt_load_corpus {
    use super::*;

    #[test]
    #[ignore = "needs OCSERVE_CORPUS_DB + OCSERVE_CORPUS_SESSION (real session)"]
    fn bounded_prompt_load_matches_real_corpus() {
        let db = std::env::var("OCSERVE_CORPUS_DB").expect("OCSERVE_CORPUS_DB");
        let sid = std::env::var("OCSERVE_CORPUS_SESSION").expect("OCSERVE_CORPUS_SESSION");
        let db = PathBuf::from(db);

        // Interleaved A/B/A/B, warm-up discarded: the full load warms the page
        // cache, so measuring it first would flatter the bounded path.
        let _ =
            load_prompt_history_budget(&db, &sid, PROMPT_HISTORY_MAX_BYTES, true, false).unwrap();
        let _ =
            load_prompt_history_budget(&db, &sid, PROMPT_HISTORY_MAX_BYTES, false, false).unwrap();
        let mut full_best = std::time::Duration::MAX;
        let mut bounded_best = std::time::Duration::MAX;
        let mut full = Vec::new();
        let mut bounded = Vec::new();
        for _ in 0..3 {
            let t0 = Instant::now();
            full = load_prompt_history_budget(&db, &sid, PROMPT_HISTORY_MAX_BYTES, true, false)
                .unwrap();
            full_best = full_best.min(t0.elapsed());
            let t1 = Instant::now();
            bounded = load_prompt_history_budget(&db, &sid, PROMPT_HISTORY_MAX_BYTES, false, false)
                .unwrap();
            bounded_best = bounded_best.min(t1.elapsed());
        }
        let (min_seq, authoritative) =
            ocserve_store::prompt_window(&db, &sid, PROMPT_HISTORY_MAX_BYTES).unwrap();
        let t2 = Instant::now();
        let bounded_with_tx =
            load_prompt_history_budget(&db, &sid, PROMPT_HISTORY_MAX_BYTES, false, true).unwrap();
        let tx_ms = t2.elapsed();
        let (full_ms, bounded_ms) = (full_best, bounded_best);

        let full_out = to_provider_messages_budget(&full, PROMPT_HISTORY_MAX_BYTES, &[]);
        for (label, other) in [
            ("bounded", &bounded),
            ("bounded+transform", &bounded_with_tx),
        ] {
            let out = to_provider_messages_budget(other, PROMPT_HISTORY_MAX_BYTES, &[]);
            assert_eq!(
                serde_json::to_string(&full_out).unwrap(),
                serde_json::to_string(&out).unwrap(),
                "{label} changed the provider messages for {sid}"
            );
        }
        println!(
            "session={sid} messages={} full={:?} bounded={:?} (tx-forced {:?}) window_min_seq={min_seq} authoritative={authoritative}",
            full.len(),
            full_ms,
            bounded_ms,
            tx_ms
        );
    }
}

#[cfg(test)]
mod compaction_row_safety_tests {
    use super::*;
    use ocserve_store::{BlobStore, Writer};
    use serde_json::json;

    /// A summary WITHOUT `finish` still makes the full path reorder history
    /// (`filter_compacted`'s reassembly only checks `summary:true` + parentID),
    /// while the window used to take the "identity" budget branch. Any
    /// compaction row must therefore disable the window.
    #[test]
    fn unfinished_summary_still_forces_the_full_load() {
        let dir = tempfile::tempdir().unwrap();
        let db = ocserve_store::writer::db_path(dir.path());
        let writer = std::sync::Arc::new(Writer::spawn(db.clone()).unwrap());
        let blobs = BlobStore::new(dir.path().join("blobs")).unwrap();
        let sid = "ses_rowsafe";
        ocserve_store::insert_session(
            &writer,
            &json!({
                "id": sid, "projectID": "global", "directory": "/w",
                "path": sid, "slug": sid, "title": "t", "version": "1",
                "time": {"created": 1, "updated": 2},
            }),
        )
        .unwrap();
        let push = |id: &str, role: &str, text: &str, parts: Vec<Value>| {
            ocserve_store::insert_message(
                &writer,
                Some(&blobs),
                sid,
                &json!({
                    "id": id, "sessionID": sid, "role": role,
                    "time": {"created": 10},
                }),
                &parts,
            )
            .unwrap();
            let _ = text;
        };
        for i in 0..8 {
            push(
                &format!("msg_{i}"),
                "user",
                "x",
                vec![json!({"id": format!("p{i}"), "type": "text", "text": "x".repeat(4096)})],
            );
        }
        push(
            "msg_anc",
            "user",
            "",
            vec![json!({
                "id": "p_anc", "type": "compaction", "auto": true,
                "overflow": false, "tail_start_id": "msg_5",
            })],
        );
        // summary WITHOUT finish: not "completed" for prompt_window, but the
        // filter's reassembly still uses it.
        push(
            "msg_sum",
            "assistant",
            "",
            vec![json!({"id": "p_sum", "type": "text", "text": "summary"})],
        );
        // fix the summary flags via a direct update of the stored info
        writer
            .write(vec![ocserve_store::WriteOp::Sql {
                sql: "UPDATE msg SET info = json_set(info, '$.summary', json('true')) WHERE id = 'msg_sum'"
                    .into(),
                params: vec![],
            }])
            .unwrap();

        for budget in [8_000usize, 10_000, 12_000, 8 << 20] {
            let full = load_prompt_history_budget(&db, sid, budget, true, false).unwrap();
            let bounded = load_prompt_history_budget(&db, sid, budget, false, false).unwrap();
            assert_eq!(
                serde_json::to_string(&to_provider_messages_budget(&full, budget, &[])).unwrap(),
                serde_json::to_string(&to_provider_messages_budget(&bounded, budget, &[])).unwrap(),
                "a summary without finish made the bounded window diverge at budget {budget}"
            );
            let (min_seq, _) = ocserve_store::prompt_window(&db, sid, budget).unwrap();
            assert_eq!(
                min_seq, 0,
                "any compaction row must force the full load ({budget})"
            );
        }
    }
}

#[cfg(test)]
mod free_tier_tests {
    use super::*;

    /// The exact body the opencode free tier returned on 2026-10-25. It must
    /// be classified as the terminal upsell, not as an overflow and not as a
    /// generic provider error.
    #[test]
    fn free_usage_limit_is_terminal_and_named() {
        let body = "provider 429 Too Many Requests: {\"type\":\"error\",\"error\":{\"type\":\"FreeUsageLimitError\",\"message\":\"Free usage limit reached. Free models work in OpenCode (https://opencode.ai); subscribe to OpenCode Go to keep going: https://opencode.ai/go\"}}";
        assert_eq!(
            ocserve_llm::free_tier_limit(body),
            Some("Free usage exceeded, subscribe to Go")
        );
        assert!(!ocserve_llm::looks_like_context_overflow(body));
    }

    #[test]
    fn the_bail_message_keeps_the_marker_for_durable_reclassification() {
        // surface_run_failure sees only `format!("{err:#}")`; if the bail
        // dropped "FreeUsageLimitError" the durable event degraded to
        // UnknownError (found live 2026-10-25T17:26:58).
        let chained = format!(
            "{} [FreeUsageLimitError] provider 429 ...",
            ocserve_llm::free_tier_limit("x FreeUsageLimitError").unwrap()
        );
        assert_eq!(
            ocserve_llm::free_tier_limit(&chained),
            Some("Free usage exceeded, subscribe to Go")
        );
    }

    #[test]
    fn the_surfaced_error_matches_the_frozen_api_error_shape() {
        // APIError requires name + data{message,isRetryable}; the publisher
        // must not fall back to UnknownError for this class.
        let upsell = ocserve_llm::free_tier_limit("x FreeUsageLimitError").unwrap();
        let error = json!({
            "name": "APIError",
            "data": {
                "message": upsell,
                "statusCode": 429,
                "isRetryable": false,
                "responseHeaders": {},
                "responseBody": "x FreeUsageLimitError",
            }
        });
        assert_eq!(error["name"], "APIError");
        assert_eq!(error["data"]["isRetryable"], false);
        assert!(
            error["data"]["message"]
                .as_str()
                .unwrap()
                .contains("subscribe")
        );
    }
}

#[cfg(test)]
mod media_encoding_tests {
    use super::*;
    use serde_json::json;

    fn hist(parts: Vec<Value>) -> Vec<(Value, Vec<Value>)> {
        vec![(json!({"role": "user", "id": "msg_u"}), parts)]
    }

    /// An image turn must reach the provider in the SDK's WIRE shape:
    /// `{type:"image_url", image_url:{url}}`. 0.7.4 sent the UI shape
    /// (`{type:"file", url, mediaType}`), which the gateway rejects with
    /// "file content parts are not supported here; send the image as an
    /// image_url part" (live session, 2026-11-18). Reference:
    /// @ai-sdk/openai-compatible@2.0.41 dist/index.js:152-163.
    #[test]
    fn image_attachment_becomes_an_image_url_part() {
        let msgs = to_provider_messages_with(
            &hist(vec![
                json!({"type": "text", "text": "what is this?"}),
                json!({
                    "type": "file", "mime": "image/webp", "filename": "shot.webp",
                    "url": "data:image/webp;base64,AAAA"
                }),
            ]),
            &["text".to_string(), "image".to_string()],
        );
        assert_eq!(msgs.len(), 1);
        let parts = match &msgs[0].content {
            ocserve_llm::Content::Parts(p) => p.clone(),
            other => panic!("image turn must be a part array, got {other:?}"),
        };
        assert_eq!(parts[0], json!({"type": "text", "text": "what is this?"}));
        assert_eq!(
            parts[1],
            json!({"type": "image_url",
                   "image_url": {"url": "data:image/webp;base64,AAAA"}})
        );
    }

    /// IMAGE-ONLY turn. The array/string predicate used to look for
    /// `type == "file"`; after the wire fix that is `image_url`, so the
    /// single-part message collapsed to `Text("")` and the image vanished.
    #[test]
    fn image_only_turn_is_an_array_not_an_empty_string() {
        let msgs = to_provider_messages_with(
            &hist(vec![json!({
                "type": "file", "mime": "image/png", "filename": "dot.png",
                "url": "data:image/png;base64,AAAA"
            })]),
            &["text".to_string(), "image".to_string()],
        );
        match &msgs[0].content {
            ocserve_llm::Content::Parts(p) => {
                assert_eq!(p.len(), 1);
                assert_eq!(p[0]["type"], "image_url");
            }
            other => panic!("image-only turn must stay media, got {other:?}"),
        }
    }

    /// PDF/audio/text map to the SDK's other branches; `image/*` becomes jpeg.
    #[test]
    fn other_media_types_follow_the_sdk_wire_shapes() {
        let pdf = to_provider_messages_with(
            &hist(vec![json!({
                "type": "file", "mime": "application/pdf", "filename": "a.pdf",
                "url": "data:application/pdf;base64,JVBERi0="
            })]),
            &["text".to_string(), "pdf".to_string()],
        );
        let p = match &pdf[0].content {
            ocserve_llm::Content::Parts(p) => p[0].clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            p,
            json!({"type": "file",
                   "file": {"filename": "a.pdf",
                            "file_data": "data:application/pdf;base64,JVBERi0="}})
        );

        let audio = to_provider_messages_with(
            &hist(vec![json!({
                "type": "file", "mime": "audio/mpeg", "url": "data:audio/mpeg;base64,SUQz"
            })]),
            &["text".to_string(), "audio".to_string()],
        );
        let a = match &audio[0].content {
            ocserve_llm::Content::Parts(p) => p[0].clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            a,
            json!({"type": "input_audio",
                   "input_audio": {"data": "SUQz", "format": "mp3"}})
        );

        // text/csv was never expanded at ingest (only text/plain is); the SDK
        // decodes any text/* part to a text part.
        let csv = to_provider_messages_with(
            &hist(vec![json!({
                "type": "file", "mime": "text/csv", "url": "data:text/csv;base64,YSxiCg=="
            })]),
            &["text".to_string()],
        );
        let t = match &csv[0].content {
            ocserve_llm::Content::Parts(p) => p[0].clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(t, json!({"type": "text", "text": "a,b\n"}));

        // Wildcard image mime is sent as jpeg (SDK rule).
        let wild = to_provider_messages_with(
            &hist(vec![json!({
                "type": "file", "mime": "image/*", "url": "data:image/*;base64,AAAA"
            })]),
            &["text".to_string(), "image".to_string()],
        );
        let w = match &wild[0].content {
            ocserve_llm::Content::Parts(p) => p[0].clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            w,
            json!({"type": "image_url",
                   "image_url": {"url": "data:image/jpeg;base64,AAAA"}})
        );
    }

    /// A media type the provider cannot encode becomes the explanatory text
    /// rather than throwing. Recorded as D-MEDIA-UNSUPPORTED-TEXT: upstream's
    /// SDK throws, which would brick the session because history is re-encoded
    /// on every later turn.
    #[test]
    fn unencodable_media_type_becomes_text_not_a_failed_turn() {
        let msgs = to_provider_messages_with(
            &hist(vec![json!({
                "type": "file", "mime": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "filename": "notes.docx", "url": "data:application/vnd.openxmlformats-officedocument.wordprocessingml.document;base64,AAAA"
            })]),
            &["text".to_string()],
        );
        // Replaced at the transform level (like upstream `unsupportedParts`),
        // so a lone part is TEXT and the SDK collapses it to a string.
        assert!(matches!(msgs[0].content, ocserve_llm::Content::Text(_)));
        assert!(msgs[0].content.as_text().contains("notes.docx"));
    }

    /// Upstream replaces an unreadable media part with an explanatory TEXT
    /// part (provider/transform.ts:409 `unsupportedParts`) and, because the
    /// message now has two parts, sends a content ARRAY. Sending the raw image
    /// to a text-only model makes the provider reject the whole turn.
    #[test]
    fn unreadable_media_becomes_an_explanatory_text_part() {
        let history = hist(vec![
            json!({"type": "text", "text": "look"}),
            json!({"type": "file", "mime": "image/png", "filename": "dot.png",
                   "url": "data:image/png;base64,AAAA"}),
        ]);
        let msgs = to_provider_messages_with(&history, &["text".to_string()]);
        let parts = match &msgs[0].content {
            ocserve_llm::Content::Parts(p) => p.clone(),
            other => panic!("two parts must be an array, got {other:?}"),
        };
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[1],
            json!({"type": "text", "text": "ERROR: Cannot read \"dot.png\" (this model does not support image input). Inform the user."})
        );
        // ...and a model that CAN read images keeps the file part.
        let ok = to_provider_messages_with(&history, &["text".to_string(), "image".to_string()]);
        let parts = match &ok[0].content {
            ocserve_llm::Content::Parts(p) => p.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(parts[1]["type"], "image_url");
    }

    /// Two TEXT parts stay two content entries. The pre-fix code merged them
    /// into one string, so the ingest-time synthetic "Called the Read tool"
    /// line was concatenated onto the file body (capdiff `attachments` found
    /// this against the reference).
    #[test]
    fn multiple_text_parts_stay_separate_entries() {
        let msgs = to_provider_messages(&hist(vec![
            json!({"type": "text", "text": "two files"}),
            json!({"type": "text", "text": "Called the Read tool with the following input: {}"}),
            json!({"type": "text", "text": "hello attachment"}),
        ]));
        let parts = match &msgs[0].content {
            ocserve_llm::Content::Parts(p) => p.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(parts.len(), 3);
        assert_eq!(
            parts[1]["text"],
            "Called the Read tool with the following input: {}"
        );
        assert_eq!(parts[2]["text"], "hello attachment");
    }

    /// Upstream expands a text/plain data-URL attachment at INGEST into a
    /// synthetic "Called the Read tool" line plus the decoded body, then keeps
    /// the file part (prompt.ts:795-810). Dropping the text lost the file.
    #[test]
    fn text_attachment_is_expanded_at_ingest() {
        let b64 = "aGVsbG8gYXR0YWNobWVudA=="; // "hello attachment"
        let part = json!({"type": "file", "mime": "text/plain", "filename": "note.txt",
                          "url": format!("data:text/plain;base64,{b64}")});
        let (call, body) = expand_text_attachment(&part).expect("text/plain must expand");
        assert_eq!(
            call,
            "Called the Read tool with the following input: {\"filePath\":\"note.txt\"}"
        );
        assert_eq!(body, "hello attachment");
        // A non-text attachment must NOT expand.
        let png = json!({"type": "file", "mime": "image/png", "url": "data:image/png;base64,AA"});
        assert!(expand_text_attachment(&png).is_none());
    }

    /// A text-only turn must stay a plain string: the byte form the provider
    /// sees is part of the wire contract (capdiff compares it).
    #[test]
    fn text_only_turn_stays_a_plain_string() {
        let msgs = to_provider_messages(&hist(vec![json!({"type": "text", "text": "hi"})]));
        assert_eq!(msgs[0].content, "hi");
        assert!(matches!(msgs[0].content, ocserve_llm::Content::Text(_)));
    }

    /// Upstream drops text/plain and directory "files" (they are text already).
    #[test]
    fn text_plain_and_directory_files_are_not_media() {
        for mime in ["text/plain", "application/x-directory"] {
            let msgs = to_provider_messages(&hist(vec![
                json!({"type": "text", "text": "x"}),
                json!({"type": "file", "mime": mime, "url": "file:///tmp/a"}),
            ]));
            assert!(
                matches!(msgs[0].content, ocserve_llm::Content::Text(_)),
                "{mime} must not become a media part"
            );
        }
    }

    /// A user turn with ONLY media (no text) must still be sent — the pre-fix
    /// `!text.is_empty() || role == "user"` path would have sent an empty
    /// string and lost the attachment.
    #[test]
    fn media_only_turn_is_sent() {
        let msgs = to_provider_messages_with(
            &hist(vec![json!({
                "type": "file", "mime": "application/pdf", "url": "data:application/pdf;base64,AA"
            })]),
            &["text".to_string(), "pdf".to_string()],
        );
        match &msgs[0].content {
            ocserve_llm::Content::Parts(p) => {
                assert_eq!(p.len(), 1);
                assert_eq!(p[0]["type"], "file");
                assert_eq!(p[0]["file"]["filename"], "document.pdf");
                assert!(
                    p[0]["file"]["file_data"]
                        .as_str()
                        .unwrap()
                        .starts_with("data:application/pdf;base64,")
                );
            }
            other => panic!("media-only turn must be a part array: {other:?}"),
        }
    }

    /// Assistant turns never carry media parts (upstream only reads user
    /// file parts; a stray one must not change the assistant's wire shape).
    #[test]
    fn assistant_turn_ignores_file_parts() {
        let msgs = to_provider_messages(&[(
            json!({"role": "assistant"}),
            vec![
                json!({"type": "text", "text": "ok"}),
                json!({"type": "file", "mime": "image/png", "url": "data:image/png;base64,AA"}),
            ],
        )]);
        assert_eq!(msgs[0].content, "ok");
    }
}
