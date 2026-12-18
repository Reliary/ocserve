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

use super::*;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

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
    action_json, expires_at, timeout, state_json, status, next_due_ms, run_count, last_run_at, \
    last_outcome, last_output, running, time_created, time_updated";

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
        "last_run_at": x.get::<_, Option<i64>>(14)?,
        "last_outcome": x.get::<_, Option<String>>(15)?,
        "last_output": x.get::<_, Option<String>>(16)?,
        "running": x.get::<_, i64>(17)? != 0,
        "time_created": x.get::<_, i64>(18)?,
        "time_updated": x.get::<_, i64>(19)?,
    }))
}

fn automation_info(row: &Value) -> Value {
    let mut out = json!({
        "id": row["id"],
        "name": row["name"],
        "projectID": row["project_id"],
        "directory": row["directory"].as_str().unwrap_or(""),
        "trigger": row["trigger"],
        "tz": row["tz"],
        "action": row["action"],
        "status": row["status"],
        "runCount": row["run_count"],
        "time": {"created": row["time_created"], "updated": row["time_updated"]},
    });
    let o = out.as_object_mut().expect("object");
    for (src, dst) in [
        ("session_id", "sessionID"),
        ("expires_at", "expiresAt"),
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

/// Normalise + validate a trigger. Returns (stored trigger, next due ms).
fn parse_trigger(v: &Value, tz_default: &str) -> Result<(Value, Option<i64>), HttpError> {
    let ty = v
        .get("type")
        .and_then(|x| x.as_str())
        .ok_or_else(|| automation_invalid("Expected Automation.Trigger"))?;
    let tz = v
        .get("tz")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(tz_default)
        .to_string();
    let _ = tz;
    let now = now_ms();
    match ty {
        "at" => {
            let raw = v
                .get("at")
                .and_then(|x| x.as_str())
                .ok_or_else(|| automation_invalid("Missing key\n  at [\"trigger\"][\"at\"]"))?;
            let due = parse_instant(raw)
                .ok_or_else(|| automation_invalid(&format!("Invalid duration: {raw}")))?;
            let mut out = json!({"type": "at", "at": raw});
            if let Some(t) = v.get("tz").and_then(|x| x.as_str()) {
                out["tz"] = json!(t);
            }
            Ok((out, Some(due)))
        }
        "every" => {
            let raw = v
                .get("every")
                .and_then(|x| x.as_str())
                .ok_or_else(|| automation_invalid("Missing key\n  at [\"trigger\"][\"every\"]"))?;
            let ms = parse_duration_ms(raw)
                .filter(|n| *n > 0)
                .ok_or_else(|| automation_invalid(&format!("Invalid duration: {raw}")))?;
            let mut out = json!({"type": "every", "every": raw, "phase_ms": now});
            if let Some(t) = v.get("tz").and_then(|x| x.as_str()) {
                out["tz"] = json!(t);
            }
            Ok((out, Some(now + ms)))
        }
        "cron" => {
            let expr = v
                .get("cron")
                .and_then(|x| x.as_str())
                .ok_or_else(|| automation_invalid("Missing key\n  at [\"trigger\"][\"cron\"]"))?;
            let due = next_cron_ms(expr, now)
                .ok_or_else(|| automation_invalid(&format!("Invalid cron: {expr}")))?;
            let mut out = json!({"type": "cron", "cron": expr});
            if let Some(t) = v.get("tz").and_then(|x| x.as_str()) {
                out["tz"] = json!(t);
            }
            Ok((out, Some(due)))
        }
        "event" => {
            let Some(server) = v.get("server").and_then(|x| x.as_str()) else {
                return Err(automation_invalid(
                    "Missing key\n  at [\"trigger\"][\"server\"]",
                ));
            };
            let Some(event) = v.get("event").and_then(|x| x.as_str()) else {
                return Err(automation_invalid(
                    "Missing key\n  at [\"trigger\"][\"event\"]",
                ));
            };
            if server.is_empty() || event.is_empty() {
                return Err(automation_invalid(
                    "Expected a non-empty string\n  at [\"trigger\"]",
                ));
            }
            Ok((v.clone(), None))
        }
        _ => Err(automation_invalid("Expected Automation.Trigger")),
    }
}

/// Next slot strictly after `now` for a recurring trigger.
pub(crate) fn automation_next_due(trigger: &Value, now: i64) -> Option<i64> {
    match trigger.get("type").and_then(|v| v.as_str()) {
        Some("every") => {
            let every = parse_duration_ms(trigger.get("every")?.as_str()?)?;
            let phase = trigger
                .get("phase_ms")
                .and_then(|v| v.as_i64())
                .unwrap_or(now);
            if every <= 0 {
                return None;
            }
            Some(phase + ((now - phase).div_euclid(every) + 1) * every)
        }
        Some("cron") => next_cron_ms(trigger.get("cron")?.as_str()?, now),
        _ => None,
    }
}

fn validate_action(
    _st: &AppState,
    action: &Value,
    session: Option<&str>,
) -> Result<Value, HttpError> {
    let ty = action
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| automation_invalid("Expected Automation.ActionInput"))?;
    match ty {
        "prompt" => {
            let Some(prompt) = action
                .get("prompt")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return Err(automation_invalid(
                    "Missing key\n  at [\"action\"][\"prompt\"]",
                ));
            };
            let to = match action.get("to") {
                Some(t) if t.is_object() => t.clone(),
                _ if session.is_some() => json!({"session": session.unwrap_or("")}),
                _ => {
                    return Err(automation_invalid(
                        "A prompt action needs `to` when there is no session",
                    ));
                }
            };
            if let Some(sid) = to.get("session").and_then(|v| v.as_str()) {
                if !sid.starts_with("ses") {
                    return Err(automation_invalid(
                        "Expected a string starting with \"ses\"\n  at [\"action\"][\"to\"][\"session\"]",
                    ));
                }
            } else if to.get("subagent").and_then(|v| v.as_str()).is_none() {
                return Err(automation_invalid(
                    "Expected Automation.Target\n  at [\"action\"][\"to\"]",
                ));
            }
            Ok(json!({"type": "prompt", "prompt": prompt, "to": to}))
        }
        "code" => {
            if session.is_none() {
                return Err(automation_invalid("A code action needs a session"));
            }
            let Some(code) = action
                .get("code")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return Err(automation_invalid(
                    "Missing key\n  at [\"action\"][\"code\"]",
                ));
            };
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
            let Some(cmd) = action
                .get("command")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return Err(automation_invalid(
                    "Missing key\n  at [\"action\"][\"command\"]",
                ));
            };
            Ok(json!({"type": "shell", "command": cmd}))
        }
        _ => Err(automation_invalid("Expected Automation.ActionInput")),
    }
}

fn action_kind_needs_session(action: &Value) -> bool {
    matches!(
        action.get("type").and_then(|v| v.as_str()),
        Some("shell") | Some("code")
    )
}

fn merge_fields(st: &AppState, body: &Value, existing: Option<&Value>) -> Result<Value, HttpError> {
    let name = match body.get("name").and_then(|v| v.as_str()) {
        Some(n) if !n.is_empty() => n.to_string(),
        Some(_) => {
            return Err(automation_invalid(
                "Expected a non-empty string\n  at [\"name\"]",
            ));
        }
        None => existing
            .and_then(|e| e.get("name").and_then(|v| v.as_str()))
            .map(str::to_string)
            .ok_or_else(|| bad_request("Missing key\n  at [\"name\"]"))?,
    };
    let trigger = match body.get("trigger") {
        Some(t) => t,
        None => existing
            .and_then(|e| e.get("trigger"))
            .ok_or_else(|| bad_request("Missing key\n  at [\"trigger\"]"))?,
    };
    let action = match body.get("action") {
        Some(a) => a,
        None => existing
            .and_then(|e| e.get("action"))
            .ok_or_else(|| bad_request("Missing key\n  at [\"action\"]"))?,
    };
    let session_id = body
        .get("sessionID")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            existing.and_then(|e| {
                e.get("session_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
        });
    let directory = body
        .get("directory")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            existing.and_then(|e| {
                e.get("directory")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
        });
    let tz_default = existing
        .and_then(|e| e.get("tz").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_tz);
    let (trigger_norm, next_due) = parse_trigger(trigger, &tz_default)?;
    let action_norm = validate_action(st, action, session_id.as_deref())?;
    if action_kind_needs_session(&action_norm) && session_id.is_none() {
        return Err(automation_invalid(&format!(
            "A {} action needs a session",
            action_norm["type"].as_str().unwrap_or("")
        )));
    }
    if trigger_norm.get("type").and_then(|v| v.as_str()) == Some("event") {
        let server = trigger_norm
            .get("server")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let known = st.mcp.get().map(|h| h.known(server)).unwrap_or(false);
        if !known {
            return Err(automation_invalid(
                "Create or update an event automation from a tool call in a local session",
            ));
        }
    }
    let expires_at = match body.get("expires") {
        Some(Value::Bool(false)) => None,
        Some(Value::String(s)) => Some(
            parse_instant(s)
                .ok_or_else(|| automation_invalid(&format!("Invalid duration: {s}")))?,
        ),
        _ => existing.and_then(|e| e.get("expires_at").and_then(|v| v.as_i64())),
    };
    let timeout = match body.get("timeout") {
        Some(Value::Bool(false)) => None,
        Some(Value::String(s)) => {
            parse_duration_ms(s)
                .filter(|n| *n > 0)
                .ok_or_else(|| automation_invalid(&format!("Invalid duration: {s}")))?;
            Some(json!(s))
        }
        _ => existing.and_then(|e| e.get("timeout").cloned()),
    };
    let state = body.get("state").cloned().unwrap_or_else(|| {
        existing
            .and_then(|e| e.get("state").cloned())
            .unwrap_or(Value::Null)
    });
    let tz = trigger_norm
        .get("tz")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or(tz_default);
    let project_id = session_id
        .as_deref()
        .and_then(|s| ocserve_store::session_project_id(&st.db, s).ok().flatten())
        .unwrap_or_else(|| "global".to_string());
    let directory =
        directory.unwrap_or_else(|| st.paths["directory"].as_str().unwrap_or("/").to_string());
    let title = trigger_norm
        .get("tz")
        .and_then(|v| v.as_str())
        .filter(|s| *s != tz)
        .map(|t| json!(t));
    let _ = title;
    Ok(json!({
        "name": name,
        "project_id": project_id,
        "session_id": session_id,
        "directory": directory,
        "trigger": trigger_norm,
        "tz": tz,
        "action": action_norm,
        "expires_at": expires_at,
        "timeout": timeout,
        "state": state,
        "next_due_ms": next_due,
    }))
}

fn insert_ops(row: &Value) -> Vec<ocserve_store::writer::WriteOp> {
    vec![ocserve_store::writer::WriteOp::Sql {
        sql: "INSERT OR REPLACE INTO automation (id, name, project_id, session_id, directory, \
              trigger_json, tz, action_json, expires_at, timeout, state_json, status, \
              next_due_ms, run_count, last_run_at, last_outcome, last_output, running, \
              time_created, time_updated) \
              VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)"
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

/// GET /api/experimental/automation?sessionID=&directory= → `{data:[Info]}`.
pub async fn automation_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session = q.get("sessionID").cloned();
    if let Some(sid) = &session {
        ensure_session(&st, sid)?;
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
    let session = body.get("sessionID").and_then(|v| v.as_str());
    if let Some(sid) = session {
        if !sid.starts_with("ses") {
            return Err(HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({
                    "message": "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
                    "kind": "Payload"
                }),
            });
        }
        if !ocserve_store::session_exists(&st.db, sid).map_err(internal)? {
            return Err(session_not_found(sid));
        }
    } else if let Some(action) = body.get("action")
        && action_kind_needs_session(action)
    {
        let kind = action.get("type").and_then(|t| t.as_str()).unwrap_or("");
        return Err(automation_invalid(&format!(
            "A {kind} action needs a session"
        )));
    }
    let fields = merge_fields(&st, &body, None)?;
    let now = now_ms();
    let id = ocserve_core::ids::prefixed_id("aut");
    let mut row = fields;
    row["id"] = json!(id);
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
    let Some(existing) = load_automation(&st, &id).await? else {
        return Err(automation_not_found(&id));
    };
    let merged = merge_fields(&st, &body, Some(&existing))?;
    let mut row = existing;
    for (k, v) in merged.as_object().into_iter().flatten() {
        row[k] = v.clone();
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
    let Some(mut row) = load_automation(st, id).await? else {
        return Err(automation_not_found(id));
    };
    row["status"] = json!(status);
    if status == "active" {
        let due = automation_next_due(&row["trigger"], now_ms());
        row["next_due_ms"] = due.map_or(Value::Null, |d| json!(d));
    }
    row["time_updated"] = json!(now_ms());
    write_ops(st, insert_ops(&row)).await?;
    Ok(Json(json!({"data": automation_info(&row)})))
}

/// POST /api/experimental/automation/{automationID}/run — execute once.
pub async fn automation_run(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if !id.starts_with("aut_") {
        return Err(automation_bad_id(&id));
    }
    let Some(mut row) = load_automation(&st, &id).await? else {
        return Err(automation_not_found(&id));
    };
    let now = now_ms();
    let run = row["run_count"].as_i64().unwrap_or(0) + 1;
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
    write_ops(&st, insert_ops(&row)).await?;
    Ok(Json(json!({"data": automation_info(&row)})))
}

/// DELETE /api/experimental/automation/{automationID}.
pub async fn automation_delete(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    if !id.starts_with("aut_") {
        return Err(automation_bad_id(&id));
    }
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
                .map_err(|_| anyhow::anyhow!("blocking read failed"))?;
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
        // A prior admitted prompt still pending: skip this slot (re-arm only).
        let aut_id = row["id"].as_str().unwrap_or("").to_string();
        let target = row["action"]
            .get("to")
            .and_then(|t| t.get("session"))
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        if !target.is_empty() && !ocserve_store::session_exists(&st.db, &target)? {
            row["status"] = json!("paused");
            row["next_due_ms"] = Value::Null;
            row["time_updated"] = json!(now);
            write_ops(st, insert_ops(&row)).await.ok();
            continue;
        }
        let run = row["run_count"].as_i64().unwrap_or(0) + 1;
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
            }
            Err(e) => {
                row["last_outcome"] = json!("failed");
                row["last_output"] = json!(format!("{e:#}"));
            }
        }
        // Next slot: a one-shot `at` or expired bound goes `done`.
        let next = automation_next_due(&row["trigger"], now);
        let expired = row["expires_at"].as_i64().is_some_and(|e| now >= e);
        match (next, expired) {
            (Some(due), false) => {
                row["next_due_ms"] = json!(due);
            }
            _ => {
                row["status"] = json!("done");
                row["next_due_ms"] = Value::Null;
            }
        }
        row["time_updated"] = json!(now);
        write_ops(st, insert_ops(&row)).await.ok();
        if aut_id.is_empty() {
            continue;
        }
        fired += 1;
    }
    Ok(fired)
}
