//! `experimental.automation.*` — upstream 2.6 replaced the schedule family
//! with automations. The trigger parser and the runner semantics mirror the
//! deleted schedule runner (probed 2.2.5 and 2.6.3).
//!
//! Divergences (PLAN §18):
//!   * `D-AUTOMATION-CODE` — a code action is stored and listed, and a manual
//!     run of one records `lastOutcome: failed` with the refusal text. Code
//!     Mode has no sandbox in ocserve.
//!   * `D-AUTOMATION-EVENT` — an event trigger is stored for a configured MCP
//!     server; events are only emitted by that server's push channel, which
//!     ocserve does not subscribe to (it fires on create via `/run` only).
//!   * `D-AUTOMATION-SUBAGENT` — a prompt action targeting `{subagent}` is
//!     accepted and stored, but running it records an honest failure; the
//!     shared executor only runs a prompt into an existing session.

use super::*;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

/// Serialize all automation read-modify-write transitions in this process
/// (public manual run, tick sweep, pause/resume status) so concurrent passes
/// cannot clobber run_count/outcome, admit the same run twice, or lose a
/// pause. Combined with `WriteOp::AutomationCas` (time_updated guard) this
/// makes transitions exactly-once across the process's single writer.
fn automation_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn cas_update(
    st: &Arc<AppState>,
    expected_run_count: i64,
    expected_time_updated: i64,
    row: Value,
) -> Result<bool, HttpError> {
    let id = row["id"].as_str().unwrap_or("").to_string();
    let writer = st.writer.clone();
    let ack = tokio::task::spawn_blocking(move || {
        writer.write_capture(vec![ocserve_store::writer::WriteOp::AutomationCas {
            id,
            expected_run_count,
            expected_time_updated,
            row,
        }])
    })
    .await
    .map_err(|e| internal(anyhow::anyhow!("automation state worker: {e}")))?
    .map_err(|e| internal(anyhow::anyhow!(e)))?;
    Ok(ack.captured.last().copied().unwrap_or(0) == 1)
}

fn automation_invalid(msg: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": msg.to_string(), "kind": "automation"}),
    }
}

fn automation_not_found(id: &str) -> HttpError {
    not_found_tag(
        "AutomationNotFoundError",
        json!({"automationID": id, "message": format!("Automation not found: {id}")}),
    )
}

fn automation_bad_id(id: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({
            "message": format!(
                "Expected a string starting with \"aut_\", got \"{id}\"\n  at [\"automationID\"]"
            ),
            "kind": "Params"
        }),
    }
}

const AUTOMATION_COLS: &str = "id, name, project_id, session_id, directory, trigger_json, tz, \
    action_json, expires_at, timeout, state_json, status, next_due_ms, run_count, remaining_runs, \
    last_run_at, last_outcome, last_output, running, time_created, time_updated";

fn automation_row(x: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": x.get::<_, String>(0)?,
        "name": x.get::<_, String>(1)?,
        "project_id": x.get::<_, String>(2)?,
        "session_id": x.get::<_, Option<String>>(3)?,
        "directory": x.get::<_, Option<String>>(4)?,
        "trigger": json_col(x, 5)?.unwrap_or(Value::Null),
        "tz": x.get::<_, String>(6)?,
        "action": json_col(x, 7)?.unwrap_or(Value::Null),
        "expires_at": x.get::<_, Option<i64>>(8)?,
        "timeout": x.get::<_, Option<String>>(9)?,
        "state": json_col(x, 10)?,
        "status": x.get::<_, String>(11)?,
        "next_due_ms": x.get::<_, Option<i64>>(12)?,
        "run_count": x.get::<_, i64>(13)?,
        "remaining_runs": x.get::<_, Option<i64>>(14)?,
        "last_run_at": x.get::<_, Option<i64>>(15)?,
        "last_outcome": x.get::<_, Option<String>>(16)?,
        "last_output": x.get::<_, Option<String>>(17)?,
        "running": x.get::<_, i64>(18)? != 0,
        "time_created": x.get::<_, i64>(19)?,
        "time_updated": x.get::<_, i64>(20)?,
    }))
}

/// Contract-visible trigger: internal `phase_ms` never leaves the server.
fn public_trigger(trigger: &Value) -> Value {
    let mut t = trigger.clone();
    if let Some(o) = t.as_object_mut() {
        o.remove("phase_ms");
    }
    t
}

fn automation_info(row: &Value) -> Value {
    let mut out = json!({
        "id": row["id"],
        "name": row["name"],
        "projectID": row["project_id"],
        "directory": row["directory"].as_str().unwrap_or(""),
        "trigger": public_trigger(&row["trigger"]),
        "tz": row["tz"],
        "action": row["action"],
        "status": row["status"],
        "runCount": row["run_count"],
        "time": {"created": row["time_created"], "updated": row["time_updated"]},
    });
    let o = out.as_object_mut().expect("object");
    for (src, dst) in [
        ("session_id", "sessionID"),
        ("expires_at", "expires"),
        ("timeout", "timeout"),
        ("state", "state"),
        ("next_due_ms", "nextDueAt"),
        ("last_run_at", "lastRunAt"),
        ("last_outcome", "lastOutcome"),
        ("last_output", "lastOutput"),
        ("running", "running"),
    ] {
        let v = &row[src];
        if !v.is_null() && !(src == "running" && v.as_bool() == Some(false)) {
            o.insert(dst.to_string(), v.clone());
        }
    }
    out
}

fn require_trigger_field(v: &Value, key: &str) -> Result<String, HttpError> {
    match v.get(key) {
        None => Err(bad_request(&format!(
            "Missing key\n  at [\"trigger\"][\"{key}\"]"
        ))),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(bad_request(&format!(
            "Expected string\n  at [\"trigger\"][\"{key}\"]"
        ))),
    }
}

/// Normalise + validate a trigger. Returns (stored trigger, next due ms).
fn parse_trigger(v: &Value, tz_default: &str, now: i64) -> Result<(Value, Option<i64>), HttpError> {
    if !v.is_object() {
        return Err(bad_request(
            "Expected Automation.Trigger\n  at [\"trigger\"]",
        ));
    }
    let caller_tz = match v.get("tz") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) if t.is_empty() => None,
        Some(Value::String(t)) => Some(t.clone()),
        Some(_) => {
            return Err(bad_request("Expected string\n  at [\"trigger\"][\"tz\"]"));
        }
    };
    if let Some(t) = &caller_tz
        && !valid_tz(t)
    {
        return Err(automation_invalid(&format!("Unknown time zone: {t}")));
    }
    let tz = caller_tz.clone().unwrap_or_else(|| tz_default.to_string());
    let Some(ty) = v.get("type").and_then(|x| x.as_str()) else {
        return Err(bad_request(
            "Expected Automation.Trigger\n  at [\"trigger\"]",
        ));
    };
    let mut base = json!({"type": ty});
    if let Some(t) = &caller_tz {
        base["tz"] = json!(t);
    }
    match ty {
        "at" => {
            let raw = require_trigger_field(v, "at")?;
            let due = parse_instant_tz(&raw, &tz, now)
                .ok_or_else(|| automation_invalid(&format!("Invalid time: {raw}")))?;
            // Upstream normalizes relative `in …` to an absolute instant but
            // echoes explicit wall-clock/offset strings verbatim.
            if raw.trim_start().starts_with("in ") {
                base["at"] = json!(format_rfc3339_ms(due));
            } else {
                base["at"] = json!(raw);
            }
            Ok((base, Some(due)))
        }
        "every" => {
            let raw = require_trigger_field(v, "every")?;
            let ms = parse_duration_ms(&raw)
                .ok_or_else(|| automation_invalid(&format!("Invalid duration: {raw}")))?;
            if ms <= 0 {
                return Err(automation_invalid(&format!(
                    "Duration must be positive: {raw}"
                )));
            }
            if !(60_000..=10 * 365 * 86_400_000).contains(&ms) {
                return Err(automation_invalid("every must be at least 1 minute"));
            }
            let due = now
                .checked_add(ms)
                .ok_or_else(|| automation_invalid(&format!("Invalid duration: {raw}")))?;
            base["every"] = json!(raw);
            base["phase_ms"] = json!(now);
            Ok((base, Some(due)))
        }
        "cron" => {
            let expr = require_trigger_field(v, "cron")?;
            let due = next_cron_ms_tz(&expr, now, &tz).ok_or_else(|| {
                if expr.split_whitespace().count() != 5 {
                    automation_invalid("Invalid number of segments in cron expression")
                } else {
                    automation_invalid("Expected a positive integer")
                }
            })?;
            base["cron"] = json!(expr);
            Ok((base, Some(due)))
        }
        "event" => {
            let server = require_trigger_field(v, "server")?;
            let event = require_trigger_field(v, "event")?;
            if server.is_empty() {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"trigger\"][\"server\"]",
                ));
            }
            if event.is_empty() {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"trigger\"][\"event\"]",
                ));
            }
            if let Some(args) = v.get("args") {
                if !args.is_object() {
                    return Err(bad_request("Expected object\n  at [\"trigger\"][\"args\"]"));
                }
                base["args"] = args.clone();
            }
            base["server"] = json!(server);
            base["event"] = json!(event);
            Ok((base, None))
        }
        _ => Err(bad_request(
            "Expected Automation.Trigger\n  at [\"trigger\"]",
        )),
    }
}

/// Next slot strictly after `now` for a recurring trigger.
pub(crate) fn automation_next_due(trigger: &Value, now: i64, tz: &str) -> Option<i64> {
    match trigger.get("type").and_then(|v| v.as_str()) {
        Some("every") => {
            let every = parse_duration_ms(trigger.get("every")?.as_str()?)?;
            if every <= 0 {
                return None;
            }
            let phase = trigger
                .get("phase_ms")
                .and_then(|v| v.as_i64())
                .unwrap_or(now);
            let steps = now.checked_sub(phase)?.div_euclid(every).checked_add(1)?;
            phase.checked_add(steps.checked_mul(every)?)
        }
        Some("cron") => next_cron_ms_tz(
            trigger.get("cron")?.as_str()?,
            now,
            trigger.get("tz").and_then(|v| v.as_str()).unwrap_or(tz),
        ),
        _ => None,
    }
}

fn validate_target(to: &Value) -> Result<Value, HttpError> {
    if !to.is_object() {
        return Err(bad_request(
            "Expected Automation.Target\n  at [\"action\"][\"to\"]",
        ));
    }
    let has_session = to.get("session").is_some();
    let has_subagent = to.get("subagent").is_some();
    if has_session == has_subagent {
        return Err(bad_request(
            "Expected Automation.Target\n  at [\"action\"][\"to\"]",
        ));
    }
    if has_session {
        if to.get("model").is_some() {
            return Err(bad_request(
                "Expected undefined\n  at [\"action\"][\"to\"][\"model\"]",
            ));
        }
        let Some(s) = to.get("session").and_then(|v| v.as_str()) else {
            return Err(bad_request(
                "Expected string\n  at [\"action\"][\"to\"][\"session\"]",
            ));
        };
        if !s.starts_with("ses") {
            return Err(bad_request(
                "Expected a string starting with \"ses\"\n  at [\"action\"][\"to\"][\"session\"]",
            ));
        }
        return Ok(json!({"session": s}));
    }
    let Some(agent) = to.get("subagent").and_then(|v| v.as_str()) else {
        return Err(bad_request(
            "Expected string\n  at [\"action\"][\"to\"][\"subagent\"]",
        ));
    };
    if agent.is_empty() {
        return Err(bad_request(
            "Expected a value with a length of at least 1\n  at [\"action\"][\"to\"][\"subagent\"]",
        ));
    }
    let mut out = json!({"subagent": agent});
    if let Some(m) = to.get("model") {
        let Some(model) = m.as_str() else {
            return Err(bad_request(
                "Expected string\n  at [\"action\"][\"to\"][\"model\"]",
            ));
        };
        let ok = model.split_once('/').is_some_and(|(p, rest)| {
            !p.is_empty() && !rest.is_empty() && !p.contains('#') && !rest.contains('/')
        });
        if !ok {
            return Err(bad_request(
                "Expected a string matching the RegExp ^[^/#]+\\/[^#]+(?:#[^#]+)?$\n  at [\"action\"][\"to\"][\"model\"]",
            ));
        }
        out["model"] = json!(model);
    }
    Ok(out)
}

fn validate_action(action: &Value, session: Option<&str>) -> Result<Value, HttpError> {
    if !action.is_object() {
        return Err(bad_request(
            "Expected Automation.ActionInput\n  at [\"action\"]",
        ));
    }
    let Some(ty) = action.get("type").and_then(|v| v.as_str()) else {
        return Err(bad_request(
            "Expected Automation.ActionInput\n  at [\"action\"]",
        ));
    };
    match ty {
        "prompt" => {
            let prompt = match action.get("prompt") {
                None => {
                    return Err(bad_request("Missing key\n  at [\"action\"][\"prompt\"]"));
                }
                Some(Value::String(s)) => s.clone(),
                Some(_) => {
                    return Err(bad_request(
                        "Expected string\n  at [\"action\"][\"prompt\"]",
                    ));
                }
            };
            if prompt.is_empty() {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"action\"][\"prompt\"]",
                ));
            }
            let to = match action.get("to") {
                Some(Value::Null) | None => match session {
                    Some(s) => json!({"session": s}),
                    None => {
                        return Err(automation_invalid(
                            "A prompt action needs `to` when there is no session",
                        ));
                    }
                },
                Some(t) => validate_target(t)?,
            };
            Ok(json!({"type": "prompt", "prompt": prompt, "to": to}))
        }
        "code" => {
            if session.is_none() {
                return Err(automation_invalid("A code action needs a session"));
            }
            let code = match action.get("code") {
                None => {
                    return Err(bad_request("Missing key\n  at [\"action\"][\"code\"]"));
                }
                Some(Value::String(s)) => s.clone(),
                Some(_) => {
                    return Err(bad_request("Expected string\n  at [\"action\"][\"code\"]"));
                }
            };
            if code.is_empty() {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"action\"][\"code\"]",
                ));
            }
            let mut out = json!({"type": "code", "code": code});
            if let Some(args) = action.get("args") {
                out["args"] = args.clone();
            }
            Ok(out)
        }
        "shell" => {
            if session.is_none() {
                return Err(automation_invalid("A shell action needs a session"));
            }
            let cmd = match action.get("command") {
                None => {
                    return Err(bad_request("Missing key\n  at [\"action\"][\"command\"]"));
                }
                Some(Value::String(s)) => s.clone(),
                Some(_) => {
                    return Err(bad_request(
                        "Expected string\n  at [\"action\"][\"command\"]",
                    ));
                }
            };
            if cmd.is_empty() {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"action\"][\"command\"]",
                ));
            }
            Ok(json!({"type": "shell", "command": cmd}))
        }
        _ => Err(bad_request(
            "Expected Automation.ActionInput\n  at [\"action\"]",
        )),
    }
}

fn action_kind_needs_session(action: &Value) -> bool {
    matches!(
        action.get("type").and_then(|v| v.as_str()),
        Some("shell") | Some("code")
    )
}

fn parse_expires(
    body: &Value,
    existing: Option<&Value>,
    tz: &str,
    now: i64,
) -> Result<Option<i64>, HttpError> {
    match body.get("expires") {
        None => Ok(existing.and_then(|e| e.get("expires_at").and_then(|v| v.as_i64()))),
        Some(Value::Bool(false)) => Ok(None),
        Some(Value::String(s)) => parse_instant_tz(s, tz, now)
            .map(Some)
            .ok_or_else(|| automation_invalid(&format!("Invalid time: {s}"))),
        Some(_) => Err(bad_request("Expected string | false\n  at [\"expires\"]")),
    }
}

fn parse_timeout(body: &Value, existing: Option<&Value>) -> Result<Option<String>, HttpError> {
    match body.get("timeout") {
        None => Ok(existing
            .and_then(|e| e.get("timeout").and_then(|v| v.as_str()))
            .map(str::to_string)),
        Some(Value::Bool(false)) => Ok(None),
        Some(Value::String(s)) => {
            let ok = parse_duration_ms(s).is_some_and(|ms| ms > 0);
            if !ok {
                return Err(automation_invalid(&format!(
                    "Invalid timeout: {s}. Use a positive duration like \"10 minutes\", or omit for no limit."
                )));
            }
            Ok(Some(s.clone()))
        }
        Some(_) => Err(bad_request("Expected string | false\n  at [\"timeout\"]")),
    }
}

/// Structural payload decode (types, required keys, minLength) in contract
/// order. Semantic checks (durations, times, cron) and session existence run
/// after this, matching the reference's decode -> lookup -> validate order.
fn precheck_create(body: &Value) -> Result<(), HttpError> {
    if !body.is_object() {
        return Err(bad_request("Expected object\n  at [\"body\"]"));
    }
    if let Some(v) = body.get("sessionID")
        && !v.is_null()
    {
        let s = v
            .as_str()
            .ok_or_else(|| bad_request("Expected string\n  at [\"sessionID\"]"))?;
        if !s.starts_with("ses") {
            return Err(bad_request(
                "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
            ));
        }
    }
    if let Some(v) = body.get("directory")
        && !v.is_null()
        && !v.is_string()
    {
        return Err(bad_request("Expected string\n  at [\"directory\"]"));
    }
    let name = match body.get("name") {
        None => return Err(bad_request("Missing key\n  at [\"name\"]")),
        Some(Value::String(n)) => n,
        Some(_) => return Err(bad_request("Expected string\n  at [\"name\"]")),
    };
    if name.is_empty() {
        return Err(bad_request(
            "Expected a value with a length of at least 1\n  at [\"name\"]",
        ));
    }
    let trig = match body.get("trigger") {
        None => return Err(bad_request("Missing key\n  at [\"trigger\"]")),
        Some(t) if t.is_object() => t,
        Some(_) => {
            return Err(bad_request(
                "Expected Automation.Trigger\n  at [\"trigger\"]",
            ));
        }
    };
    let ty = trig.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ty {
        "at" | "every" | "cron" => {
            match trig.get(ty) {
                None => {
                    return Err(bad_request(&format!(
                        "Missing key\n  at [\"trigger\"][\"{ty}\"]"
                    )));
                }
                Some(Value::String(_)) => {}
                Some(_) => {
                    return Err(bad_request(&format!(
                        "Expected string\n  at [\"trigger\"][\"{ty}\"]"
                    )));
                }
            }
            if let Some(tz) = trig.get("tz")
                && !tz.is_null()
                && !tz.is_string()
            {
                return Err(bad_request("Expected string\n  at [\"trigger\"][\"tz\"]"));
            }
        }
        "event" => {
            for key in ["server", "event"] {
                match trig.get(key) {
                    None => {
                        return Err(bad_request(&format!(
                            "Missing key\n  at [\"trigger\"][\"{key}\"]"
                        )));
                    }
                    Some(Value::String(s)) if s.is_empty() => {
                        return Err(bad_request(&format!(
                            "Expected a value with a length of at least 1\n  at [\"trigger\"][\"{key}\"]"
                        )));
                    }
                    Some(Value::String(_)) => {}
                    Some(_) => {
                        return Err(bad_request(&format!(
                            "Expected string\n  at [\"trigger\"][\"{key}\"]"
                        )));
                    }
                }
            }
            if let Some(a) = trig.get("args")
                && !a.is_object()
            {
                return Err(bad_request("Expected object\n  at [\"trigger\"][\"args\"]"));
            }
        }
        _ => {
            return Err(bad_request(
                "Expected Automation.Trigger\n  at [\"trigger\"]",
            ));
        }
    }
    let act = match body.get("action") {
        None => return Err(bad_request("Missing key\n  at [\"action\"]")),
        Some(a) if a.is_object() => a,
        Some(_) => {
            return Err(bad_request(
                "Expected Automation.ActionInput\n  at [\"action\"]",
            ));
        }
    };
    let aty = act.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match aty {
        "prompt" => match act.get("prompt") {
            None => return Err(bad_request("Missing key\n  at [\"action\"][\"prompt\"]")),
            Some(Value::String(p)) if p.is_empty() => {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"action\"][\"prompt\"]",
                ));
            }
            Some(Value::String(_)) => {}
            Some(_) => {
                return Err(bad_request(
                    "Expected string\n  at [\"action\"][\"prompt\"]",
                ));
            }
        },
        "code" => match act.get("code") {
            None => return Err(bad_request("Missing key\n  at [\"action\"][\"code\"]")),
            Some(Value::String(c)) if c.is_empty() => {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"action\"][\"code\"]",
                ));
            }
            Some(Value::String(_)) => {}
            Some(_) => {
                return Err(bad_request("Expected string\n  at [\"action\"][\"code\"]"));
            }
        },
        "shell" => match act.get("command") {
            None => {
                return Err(bad_request("Missing key\n  at [\"action\"][\"command\"]"));
            }
            Some(Value::String(c)) if c.is_empty() => {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"action\"][\"command\"]",
                ));
            }
            Some(Value::String(_)) => {}
            Some(_) => {
                return Err(bad_request(
                    "Expected string\n  at [\"action\"][\"command\"]",
                ));
            }
        },
        _ => {
            return Err(bad_request(
                "Expected Automation.ActionInput\n  at [\"action\"]",
            ));
        }
    }
    if let Some(to) = act.get("to") {
        validate_target(to)?;
    }
    for key in ["expires", "timeout"] {
        if let Some(v) = body.get(key) {
            let ok = v.is_string() || matches!(v, Value::Bool(false));
            if !ok {
                return Err(bad_request(&format!(
                    "Expected string | false\n  at [\"{key}\"]"
                )));
            }
        }
    }
    Ok(())
}

/// Merge request fields over an existing row (or none for create). The DB
/// session lookup is done by the async callers and passed in, so this stays
/// pure and never blocks an async worker.
fn merge_fields(
    body: &Value,
    existing: Option<&Value>,
    session_id: Option<&str>,
    tz_default: &str,
    now: i64,
) -> Result<Value, HttpError> {
    let name = match body.get("name") {
        Some(Value::String(n)) if !n.is_empty() => n.clone(),
        Some(Value::String(_)) => {
            return Err(bad_request(
                "Expected a value with a length of at least 1\n  at [\"name\"]",
            ));
        }
        Some(_) => {
            return Err(bad_request("Expected string\n  at [\"name\"]"));
        }
        None => existing
            .and_then(|e| e.get("name").and_then(|v| v.as_str()))
            .map(str::to_string)
            .ok_or_else(|| bad_request("Missing key\n  at [\"name\"]"))?,
    };
    // Trigger: an update that does not change it keeps the stored phase/due.
    let (trigger_norm, next_due) = match body.get("trigger") {
        Some(t) => parse_trigger(t, tz_default, now)?,
        None => match existing {
            Some(e) => (
                e.get("trigger").cloned().unwrap_or(Value::Null),
                e.get("next_due_ms").and_then(|v| v.as_i64()),
            ),
            None => return Err(bad_request("Missing key\n  at [\"trigger\"]")),
        },
    };
    let tz = trigger_norm
        .get("tz")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| tz_default.to_string());
    let action_norm = match body.get("action") {
        Some(a) => validate_action(a, session_id)?,
        None => match existing {
            Some(e) => e.get("action").cloned().unwrap_or(Value::Null),
            None => return Err(bad_request("Missing key\n  at [\"action\"]")),
        },
    };
    if action_kind_needs_session(&action_norm) && session_id.is_none() {
        return Err(automation_invalid(&format!(
            "A {} action needs a session",
            action_norm["type"].as_str().unwrap_or("")
        )));
    }
    let expires_at = parse_expires(body, existing, &tz, now)?;
    let timeout = parse_timeout(body, existing)?;
    let state = match body.get("state") {
        Some(v) => v.clone(),
        None => existing
            .and_then(|e| e.get("state").cloned())
            .unwrap_or(Value::Null),
    };
    Ok(json!({
        "name": name,
        "trigger": trigger_norm,
        "tz": tz,
        "action": action_norm,
        "expires_at": expires_at,
        "timeout": timeout,
        "state": state,
        "next_due_ms": next_due,
    }))
}

fn precheck_update(body: &Value) -> Result<(), HttpError> {
    if !body.is_object() {
        return Err(bad_request(
            "Expected Automation.UpdatePayload\n  at [\"body\"]",
        ));
    }
    if let Some(v) = body.get("name") {
        match v {
            Value::String(n) if !n.is_empty() => {}
            Value::String(_) => {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"name\"]",
                ));
            }
            _ => return Err(bad_request("Expected string\n  at [\"name\"]")),
        }
    }
    if let Some(v) = body.get("trigger") {
        let trig = v
            .as_object()
            .ok_or_else(|| bad_request("Expected Automation.Trigger\n  at [\"trigger\"]"))?;
        let ty = trig.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match ty {
            "at" | "every" | "cron" => match trig.get(ty) {
                Some(Value::String(_)) => {}
                Some(_) => {
                    return Err(bad_request(&format!(
                        "Expected string\n  at [\"trigger\"][\"{ty}\"]"
                    )));
                }
                None => {
                    return Err(bad_request(&format!(
                        "Missing key\n  at [\"trigger\"][\"{ty}\"]"
                    )));
                }
            },
            "event" => {
                for key in ["server", "event"] {
                    match trig.get(key) {
                        Some(Value::String(s)) if !s.is_empty() => {}
                        _ => {
                            return Err(bad_request(&format!(
                                "Expected a value with a length of at least 1\n  at [\"trigger\"][\"{key}\"]"
                            )));
                        }
                    }
                }
            }
            _ => {
                return Err(bad_request(
                    "Expected Automation.Trigger\n  at [\"trigger\"]",
                ));
            }
        }
    }
    if let Some(a) = body.get("action") {
        if !a.is_object() {
            return Err(bad_request(
                "Expected Automation.ActionInput\n  at [\"action\"]",
            ));
        }
        let ty = a.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let key = match ty {
            "prompt" => "prompt",
            "code" => "code",
            "shell" => "command",
            _ => {
                return Err(bad_request(
                    "Expected Automation.ActionInput\n  at [\"action\"]",
                ));
            }
        };
        match a.get(key) {
            Some(Value::String(v)) if !v.is_empty() => {}
            Some(_) => {
                return Err(bad_request(&format!(
                    "Expected string\n  at [\"action\"][\"{key}\"]"
                )));
            }
            None => {
                return Err(bad_request(&format!(
                    "Missing key\n  at [\"action\"][\"{key}\"]"
                )));
            }
        }
        if let Some(to) = a.get("to") {
            validate_target(to)?;
        }
    }
    for key in ["expires", "timeout"] {
        if let Some(v) = body.get(key)
            && !(v.is_string() || matches!(v, Value::Bool(false)))
        {
            return Err(bad_request(&format!(
                "Expected string | false\n  at [\"{key}\"]"
            )));
        }
    }
    Ok(())
}

fn insert_ops(row: &Value) -> Vec<ocserve_store::writer::WriteOp> {
    vec![ocserve_store::writer::WriteOp::Sql {
        sql: "INSERT OR REPLACE INTO automation (id, name, project_id, session_id, directory, \
              trigger_json, tz, action_json, expires_at, timeout, state_json, status, \
              next_due_ms, run_count, remaining_runs, last_run_at, last_outcome, last_output, \
              running, time_created, time_updated) \
              VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)"
            .into(),
        params: vec![
            json!(row["id"].as_str().unwrap_or("")),
            json!(row["name"].as_str().unwrap_or("")),
            json!(row["project_id"].as_str().unwrap_or("global")),
            row["session_id"].clone(),
            row["directory"].clone(),
            json!(row["trigger"].to_string()),
            json!(row["tz"].as_str().unwrap_or("")),
            json!(row["action"].to_string()),
            row["expires_at"].clone(),
            row["timeout"].clone(),
            if row["state"].is_null() {
                Value::Null
            } else {
                json!(row["state"].to_string())
            },
            json!(row["status"].as_str().unwrap_or("active")),
            row["next_due_ms"].clone(),
            json!(row["run_count"].as_i64().unwrap_or(0)),
            row["remaining_runs"].clone(),
            row["last_run_at"].clone(),
            row["last_outcome"].clone(),
            row["last_output"].clone(),
            json!(row["running"].as_bool().unwrap_or(false)),
            json!(row["time_created"].as_i64().unwrap_or(0)),
            json!(row["time_updated"].as_i64().unwrap_or(0)),
        ],
    }]
}

async fn load_automation(st: &Arc<AppState>, id: &str) -> Result<Option<Value>, HttpError> {
    let id = id.to_string();
    let rows = blocking(st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let sql = format!("SELECT {AUTOMATION_COLS} FROM automation WHERE id = ?1");
        let mut stmt = r.prepare_cached(&sql)?;
        let out: Vec<Value> = stmt
            .query_map([&id], automation_row)?
            .filter_map(|x| x.ok())
            .collect();
        Ok(out)
    })
    .await?;
    Ok(rows.into_iter().next())
}

/// `(project_id, directory)` for an existing session, on the blocking pool.
async fn session_location(
    st: &Arc<AppState>,
    id: &str,
) -> Result<Option<(String, String)>, HttpError> {
    let sid = id.to_string();
    let rows = blocking(st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let row = r
            .query_row(
                "SELECT project_id, directory FROM session WHERE id = ?1",
                [&sid],
                |x| Ok((x.get::<_, String>(0)?, x.get::<_, String>(1)?)),
            )
            .ok();
        Ok(vec![row.map_or(
            Value::Null,
            |(p, d)| json!({"project_id": p, "directory": d}),
        )])
    })
    .await?;
    Ok(rows.into_iter().next().and_then(|v| {
        if v.is_null() {
            None
        } else {
            Some((
                v["project_id"].as_str().unwrap_or("global").to_string(),
                v["directory"].as_str().unwrap_or("").to_string(),
            ))
        }
    }))
}

/// GET /api/experimental/automation?sessionID=&directory= → `{data:[Info]}`.
pub async fn automation_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session = q.get("sessionID").cloned();
    if let Some(sid) = &session {
        ensure_session_query(&st, sid).await?;
    }
    let directory = q.get("directory").cloned();
    let rows = blocking(&st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let mut sql = format!("SELECT {AUTOMATION_COLS} FROM automation WHERE 1=1");
        let mut params: Vec<String> = Vec::new();
        if let Some(s) = &session {
            params.push(s.clone());
            sql.push_str(&format!(" AND session_id = ?{}", params.len()));
        }
        if let Some(d) = &directory {
            params.push(d.clone());
            sql.push_str(&format!(" AND directory = ?{}", params.len()));
        }
        sql.push_str(" ORDER BY time_created");
        let mut stmt = r.prepare_cached(&sql)?;
        let p = rusqlite::params_from_iter(params.iter());
        let out: Vec<Value> = stmt
            .query_map(p, automation_row)?
            .filter_map(|x| x.ok())
            .collect();
        Ok(out)
    })
    .await?;
    Ok(Json(json!({
        "data": rows.iter().map(automation_info).collect::<Vec<_>>()
    })))
}

/// POST /api/experimental/automation → `{data:Info}`.
pub async fn automation_create(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let _guard = automation_lock().lock().await;
    if !body.is_object() {
        return Err(bad_request("Expected object\n  at [\"body\"]"));
    }
    // Decode the payload schema in upstream property order: sessionID before
    // name/trigger/action; lookup happens only after the whole payload decodes.
    let session = match body.get("sessionID") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if !s.starts_with("ses") {
                return Err(bad_request(
                    "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
                ));
            }
            Some(s.clone())
        }
        Some(_) => {
            return Err(bad_request("Expected string\n  at [\"sessionID\"]"));
        }
    };
    let now = now_ms();
    let tz_default = default_tz();
    precheck_create(&body)?;
    // Structure decoded: session lookup precedes semantic validation
    // (duration/time/cron) in the reference.
    let mut loc = None;
    if let Some(sid) = &session {
        match session_location(&st, sid).await? {
            Some(l) => loc = Some(l),
            None => return Err(session_not_found(sid)),
        }
    }
    let fields = merge_fields(&body, None, session.as_deref(), &tz_default, now)?;
    // Event trigger must reference a configured MCP server.
    if fields["trigger"].get("type").and_then(|v| v.as_str()) == Some("event") {
        let server = fields["trigger"]["server"].as_str().unwrap_or("");
        let known = st.mcp.get().map(|h| h.known(server)).unwrap_or(false);
        if !known {
            return Err(automation_invalid(
                "Create or update an event automation from a tool call in a local session",
            ));
        }
    }
    // Action target session existence.
    if let Some(target) = fields["action"]
        .get("to")
        .and_then(|t| t.get("session"))
        .and_then(|s| s.as_str())
        && Some(target) != session.as_deref()
    {
        if session_location(&st, target).await?.is_none() {
            return Err(session_not_found(target));
        }
        // Project/directory default from the target only when there is no
        // top-level session (the more specific binding).
        if loc.is_none() {
            loc = session_location(&st, target).await?;
        }
    }
    let directory = match body.get("directory") {
        Some(Value::String(d)) => d.clone(),
        Some(_) => {
            return Err(bad_request("Expected string\n  at [\"directory\"]"));
        }
        None => loc
            .as_ref()
            .map(|(_, d)| d.clone())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| {
                st.paths["home"]
                    .as_str()
                    .or_else(|| st.paths["directory"].as_str())
                    .unwrap_or("/")
                    .to_string()
            }),
    };
    let project_id = loc
        .as_ref()
        .map(|(p, _)| p.clone())
        .unwrap_or_else(|| "global".to_string());
    let id = ocserve_core::ids::prefixed_id("aut");
    let mut row = fields;
    row["id"] = json!(id);
    row["name"] = row["name"].clone();
    row["project_id"] = json!(project_id);
    row["session_id"] = session.map_or(Value::Null, Value::String);
    row["directory"] = json!(directory);
    row["status"] = json!("active");
    row["run_count"] = json!(0);
    row["running"] = json!(false);
    row["time_created"] = json!(now);
    row["time_updated"] = json!(now);
    write_ops(&st, insert_ops(&row)).await?;
    Ok(Json(json!({"data": automation_info(&row)})))
}

/// GET /api/experimental/automation/{automationID}.
pub async fn automation_get(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if !id.starts_with("aut_") {
        return Err(automation_bad_id(&id));
    }
    let Some(row) = load_automation(&st, &id).await? else {
        return Err(automation_not_found(&id));
    };
    Ok(Json(json!({"data": automation_info(&row)})))
}

/// PATCH /api/experimental/automation/{automationID}.
pub async fn automation_update(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !id.starts_with("aut_") {
        return Err(automation_bad_id(&id));
    }
    precheck_update(&body)?;
    let _guard = automation_lock().lock().await;
    let Some(existing) = load_automation(&st, &id).await? else {
        return Err(automation_not_found(&id));
    };
    let session = existing.get("session_id").and_then(|v| v.as_str());
    let tz_default = existing
        .get("tz")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_tz);
    let merged = merge_fields(&body, Some(&existing), session, &tz_default, now_ms())?;
    if merged["trigger"].get("type").and_then(|v| v.as_str()) == Some("event") {
        let server = merged["trigger"]["server"].as_str().unwrap_or("");
        let known = st.mcp.get().map(|h| h.known(server)).unwrap_or(false);
        if !known {
            return Err(automation_invalid(
                "Create or update an event automation from a tool call in a local session",
            ));
        }
    }
    let mut row = existing;
    for (k, v) in merged.as_object().into_iter().flatten() {
        row[k] = v.clone();
    }
    // A changed action targeting another session must exist.
    if let Some(target) = row["action"]
        .get("to")
        .and_then(|t| t.get("session"))
        .and_then(|s| s.as_str())
        && session_location(&st, target).await?.is_none()
    {
        return Err(session_not_found(target));
    }
    row["time_updated"] = json!(now_ms());
    write_ops(&st, insert_ops(&row)).await?;
    Ok(Json(json!({"data": automation_info(&row)})))
}

/// POST /api/experimental/automation/{automationID}/pause.
pub async fn automation_pause(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    automation_status(&st, &id, "paused").await
}

/// POST /api/experimental/automation/{automationID}/resume.
pub async fn automation_resume(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    automation_status(&st, &id, "active").await
}

async fn automation_status(
    st: &Arc<AppState>,
    id: &str,
    status: &str,
) -> Result<Json<Value>, HttpError> {
    if !id.starts_with("aut_") {
        return Err(automation_bad_id(id));
    }
    let _guard = automation_lock().lock().await;
    let Some(mut row) = load_automation(st, id).await? else {
        return Err(automation_not_found(id));
    };
    let expected = row["run_count"].as_i64().unwrap_or(0);
    let expected_updated = row["time_updated"].as_i64().unwrap_or(0);
    let now = now_ms();
    // Resume must restore a due time after a target-deleted pause cleared it
    // (or a one-shot at was consumed): recompute when active and no due time.
    if status == "active" && row["next_due_ms"].is_null() {
        if let Some(due) =
            automation_next_due(&row["trigger"], now, row["tz"].as_str().unwrap_or_default())
        {
            row["next_due_ms"] = json!(due);
        } else if row["trigger"].get("type").and_then(|v| v.as_str()) == Some("at") {
            // An `at` trigger that already fired resumes once immediately.
            row["next_due_ms"] = json!(now);
        }
    }
    row["status"] = json!(status);
    row["time_updated"] = json!(now);
    let updated = row.clone();
    if !cas_update(st, expected, expected_updated, row).await? {
        return Err(HttpError::TaggedData {
            status: StatusCode::CONFLICT,
            tag: "ConflictError",
            fields: json!({"message": "Automation changed concurrently; retry"}),
        });
    }
    Ok(Json(json!({"data": automation_info(&updated)})))
}

/// POST /api/experimental/automation/{automationID}/run — execute once.
pub async fn automation_run(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if !id.starts_with("aut_") {
        return Err(automation_bad_id(&id));
    }
    let _guard = automation_lock().lock().await;
    let Some(mut row) = load_automation(&st, &id).await? else {
        return Err(automation_not_found(&id));
    };
    let expected = row["run_count"].as_i64().unwrap_or(0);
    let expected_updated = row["time_updated"].as_i64().unwrap_or(0);
    let now = now_ms();
    let run = expected + 1;
    let action = row["action"].clone();
    let outcome = execute_action(&st, &row, &action, run).await;
    row["run_count"] = json!(run);
    row["last_run_at"] = json!(now);
    match outcome {
        Ok(output) => {
            row["last_outcome"] = json!("fired");
            if !output.is_empty() {
                row["last_output"] = json!(output);
            }
        }
        Err(e) => {
            row["last_outcome"] = json!("failed");
            row["last_output"] = json!(format!("{e:#}"));
        }
    }
    row["time_updated"] = json!(now);
    let updated = row.clone();
    if !cas_update(&st, expected, expected_updated, row).await? {
        return Err(HttpError::TaggedData {
            status: StatusCode::CONFLICT,
            tag: "ConflictError",
            fields: json!({"message": "Automation changed concurrently; retry"}),
        });
    }
    Ok(Json(json!({"data": automation_info(&updated)})))
}

/// DELETE /api/experimental/automation/{automationID}.
pub async fn automation_delete(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    if !id.starts_with("aut_") {
        return Err(automation_bad_id(&id));
    }
    let _guard = automation_lock().lock().await;
    if load_automation(&st, &id).await?.is_none() {
        return Err(automation_not_found(&id));
    }
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "DELETE FROM automation WHERE id = ?1".into(),
            params: vec![json!(id)],
        }],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Execute one action once: prompt -> admit a steer prompt to the target
/// session and wake its drain; shell -> spawn a session shell in the shell
/// registry; code -> refused (D-AUTOMATION-CODE).
pub(crate) async fn execute_action(
    st: &Arc<AppState>,
    row: &Value,
    action: &Value,
    run: i64,
) -> anyhow::Result<String> {
    match action.get("type").and_then(|v| v.as_str()) {
        Some("prompt") => {
            if let Some(sub) = action
                .get("to")
                .and_then(|t| t.get("subagent"))
                .and_then(|s| s.as_str())
            {
                anyhow::bail!(
                    "Subagent automation targets ({sub}) are not supported (D-AUTOMATION-SUBAGENT)"
                );
            }
            let prompt = action.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
            let target = action
                .get("to")
                .and_then(|t| t.get("session"))
                .and_then(|s| s.as_str())
                .or_else(|| row["session_id"].as_str())
                .unwrap_or("");
            if target.is_empty() {
                anyhow::bail!("no target session");
            }
            let aut_id = row["id"].as_str().unwrap_or("aut");
            let msg_id = format!("msg_{aut_id}_{run}");
            let payload = json!({
                "text": prompt,
                "files": [],
                "agents": [],
                "skills": [],
                "metadata": {
                    "automation": {
                        "id": aut_id,
                        "name": row["name"],
                        "run": run,
                    }
                }
            });
            // `admit_typed` owns the admission gate, deterministic inbox row
            // and the drain wake. `steer` + resume=true is what a bound
            // schedule wake used (the inbox row is durable even if the drain
            // task is not scheduled).
            crate::v2::admit_typed(st, target, Some(msg_id), "user", payload, "steer", true)
                .await
                .map_err(|e| anyhow::anyhow!("automation admission failed: {e:?}"))?;
            Ok(String::new())
        }
        Some("shell") => {
            let cmd = action.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let cwd = row["directory"].as_str().unwrap_or("/");
            let id = st
                .shells
                .spawn_for_session(cmd, cwd, row["session_id"].as_str())
                .map_err(|e| anyhow::anyhow!(e))?;
            Ok(format!("shell {id}"))
        }
        Some("code") => {
            anyhow::bail!("Code Mode automation actions are not executed (D-AUTOMATION-CODE)");
        }
        other => anyhow::bail!("unsupported automation action: {other:?}"),
    }
}

/// The automation tick, called from the scheduler loop: fire every due
/// `active` row (next_due_ms <= now, status active, not paused).
pub(crate) async fn tick(st: &Arc<AppState>, now: i64) -> anyhow::Result<usize> {
    // One tick at a time in-process; manual run/status share the same lock so
    // run_count/outcome transitions cannot clobber each other.
    let _guard = automation_lock().lock().await;
    let rows = blocking(st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let sql = format!(
            "SELECT {AUTOMATION_COLS} FROM automation \
              WHERE status = 'active' AND next_due_ms IS NOT NULL AND next_due_ms <= ?1 \
              ORDER BY next_due_ms"
        );
        let mut stmt = r.prepare_cached(&sql)?;
        let out: Vec<Value> = stmt
            .query_map([now], automation_row)?
            .filter_map(|x| x.ok())
            .collect();
        Ok(out)
    })
    .await
    .map_err(|_| anyhow::anyhow!("blocking read failed"))?;
    let mut fired = 0usize;
    for mut row in rows {
        let aut_id = row["id"].as_str().unwrap_or("").to_string();
        let expected = row["run_count"].as_i64().unwrap_or(0);
        let expected_updated = row["time_updated"].as_i64().unwrap_or(0);
        let mut committed = false;
        // Expired before this slot: stop for good, never execute.
        if row["expires_at"].as_i64().is_some_and(|e| now >= e) {
            row["status"] = json!("done");
            row["next_due_ms"] = Value::Null;
            row["last_outcome"] = json!("expired");
            row["time_updated"] = json!(now);
            match cas_update(st, expected, expected_updated, row).await {
                Ok(true) => continue,
                Ok(false) => continue,
                Err(e) => {
                    tracing::warn!("automation {aut_id}: expired write failed: {e:?}");
                    continue;
                }
            }
        }
        let bound = row["session_id"].as_str().unwrap_or("").to_string();
        let target = row["action"]
            .get("to")
            .and_then(|t| t.get("session"))
            .and_then(|s| s.as_str())
            .unwrap_or(&bound)
            .to_string();
        if !target.is_empty() {
            match crate::v2_263::session_exists_async(st, &target).await {
                Ok(true) => {}
                Ok(false) => {
                    row["status"] = json!("paused");
                    row["next_due_ms"] = Value::Null;
                    row["time_updated"] = json!(now);
                    if let Err(e) = cas_update(st, expected, expected_updated, row).await {
                        tracing::warn!("automation {aut_id}: pause write failed: {e:?}");
                    }
                    continue;
                }
                Err(e) => {
                    tracing::warn!("automation {aut_id}: target session check failed: {e:?}");
                    continue;
                }
            }
        }
        if row["action"].get("type").and_then(|v| v.as_str()) == Some("shell") && bound.is_empty() {
            row["status"] = json!("done");
            row["next_due_ms"] = Value::Null;
            row["last_outcome"] = json!("failed");
            row["last_output"] = json!("no target session");
            row["time_updated"] = json!(now);
            if let Err(e) = cas_update(st, expected, expected_updated, row).await {
                tracing::warn!("automation {aut_id}: no-session write failed: {e:?}");
            }
            continue;
        }
        let run = expected + 1;
        let action = row["action"].clone();
        let outcome = execute_action(st, &row, &action, run).await;
        row["run_count"] = json!(run);
        row["last_run_at"] = json!(now);
        match outcome {
            Ok(output) => {
                row["last_outcome"] = json!(if now - row["next_due_ms"].as_i64().unwrap_or(now)
                    >= 60_000
                {
                    "late"
                } else {
                    "fired"
                });
                if !output.is_empty() {
                    row["last_output"] = json!(output);
                }
                committed = true;
            }
            Err(e) => {
                row["last_outcome"] = json!("failed");
                row["last_output"] = json!(format!("{e:#}"));
                // A failed action is a recorded outcome, not a successful
                // firing; still persist state so the schedule advances/fails
                // visibly without retrying the same slot forever.
            }
        }
        // Consume one legacy run bound, and finish when exhausted.
        if let Some(remaining) = row["remaining_runs"].as_i64() {
            let left = remaining.saturating_sub(1);
            row["remaining_runs"] = json!(left);
            if left <= 0 {
                row["status"] = json!("done");
                row["next_due_ms"] = Value::Null;
            }
        }
        // Next slot: a one-shot `at`, exhausted bound, or expired goes `done`.
        let next =
            automation_next_due(&row["trigger"], now, row["tz"].as_str().unwrap_or_default());
        let expired = row["expires_at"].as_i64().is_some_and(|e| now >= e);
        if row["status"].as_str() != Some("done") {
            match (next, expired) {
                (Some(due), false) => row["next_due_ms"] = json!(due),
                _ => {
                    row["status"] = json!("done");
                    row["next_due_ms"] = Value::Null;
                }
            }
        }
        row["time_updated"] = json!(now);
        match cas_update(st, expected, expected_updated, row).await {
            Ok(true) => {
                if committed && !aut_id.is_empty() {
                    fired += 1;
                }
            }
            Ok(false) => {
                tracing::warn!("automation {aut_id}: state unchanged by concurrent writer");
            }
            Err(e) => tracing::warn!("automation {aut_id}: state write failed: {e:?}"),
        }
    }
    Ok(fired)
}
