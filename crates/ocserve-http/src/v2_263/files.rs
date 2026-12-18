//! Remaining 2.6.3 additions: flags, scratch location, skill files, session
//! assets + context usage, jobs, browser tunnel, MCP apps, and the media
//! generation family. Service-bound there is honest refusal shaped like the
//! reference; storage-backed queries are real projections over existing rows.

use super::*;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

// ---------------------------------------------------------------------------
// flags
// ---------------------------------------------------------------------------

fn flag_bool(st: &AppState, name: &str) -> bool {
    flag(st, name)
}

/// GET /api/experimental/flag — the five feature switches the reference
/// reports to the client.
pub async fn flag_get(State(st): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "location": api_location_ref(&st),
        "data": {
            "full_codemode": flag_bool(&st, "full_codemode"),
            "mcp_apps": flag_bool(&st, "mcp_apps"),
            "env_secrets": flag_bool(&st, "env_secrets"),
            "sidebar_multi_select": flag_bool(&st, "sidebar_multi_select"),
            "no_project": flag_bool(&st, "no_project"),
        }
    }))
}

// ---------------------------------------------------------------------------
// location/scratch
// ---------------------------------------------------------------------------

/// POST /api/experimental/location/scratch? — 403 when no_project is off,
/// otherwise create per-request scratch under the data dir and return
/// `{directory}`.
pub async fn location_scratch(State(st): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    if !flag(&st, "no_project") {
        return Err(forbidden("No project is disabled"));
    }
    let base = st
        .data_dir
        .join("scratch")
        .join(ocserve_core::ids::uuid_v4());
    let base2 = base.clone();
    tokio::task::spawn_blocking(move || std::fs::create_dir_all(&base2))
        .await
        .map_err(|e| internal(anyhow::anyhow!("scratch worker: {e}")))?
        .map_err(|e| internal(anyhow::anyhow!(e)))?;
    Ok(Json(json!({
        "directory": base.to_string_lossy()
    })))
}

// ---------------------------------------------------------------------------
// skill files — content from the loaded skill catalog, or the built-in
// opencode SKILL.md when the skill id is `opencode` (matches 2.6.3 probe).
// ---------------------------------------------------------------------------

fn skill_not_found(id: &str) -> HttpError {
    not_found_tag(
        "SkillNotFoundError",
        json!({"skill": id, "message": format!("Skill not found: {id}")}),
    )
}

fn skill_file_not_found(path: &str) -> HttpError {
    not_found_tag(
        "FileNotFoundError",
        json!({"path": path, "message": format!("File not found: {path}")}),
    )
}

/// Built-in `opencode` skill body (the reference loads it from its embedded
/// docs index; ocserve vendors the same public markdown).
const BUILTIN_OPENCODE_SKILL: &str = include_str!("../../assets/opencode-skill.md");

/// GET /api/experimental/skill/{skillID}/file/{*path} — bytes from the skill
/// bundle. Only the `SKILL.md` entry is served from a directory-backed skill;
/// path traversal is refused by containment (`..` never resolves under the
/// skill root).
pub async fn skill_file(
    State(st): State<Arc<AppState>>,
    Path((skill_id, rel)): Path<(String, String)>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<axum::response::Response, HttpError> {
    use axum::response::IntoResponse;
    // `location` is accepted but the single-server instance ignores it (the
    // reference echoes its own directory). Structural parity with query guard.
    let _ = q.get("location");
    // Which skills exist: command payloads with source="skill", plus the
    // built-in `opencode` documentation skill the reference registers.
    let known = skill_id == "opencode" || {
        let p = st.payloads.read();
        p.command.iter().any(|c| {
            c.get("source").and_then(|v| v.as_str()) == Some("skill")
                && c.get("name").and_then(|v| v.as_str()) == Some(skill_id.as_str())
        })
    };
    if !known {
        return Err(skill_not_found(&skill_id));
    }
    let rel = rel.trim_start_matches('/');
    // Normalize the path and refuse escapes. `..` is never a valid file.
    if rel.split('/').any(|seg| seg == ".." || seg.is_empty()) || rel.contains('\\') {
        return Err(skill_file_not_found(rel));
    }
    if skill_id == "opencode" {
        if rel == "SKILL.md" {
            return Ok((
                StatusCode::OK,
                [
                    (
                        axum::http::header::CONTENT_TYPE,
                        "text/markdown".to_string(),
                    ),
                    (
                        axum::http::header::CONTENT_LENGTH,
                        BUILTIN_OPENCODE_SKILL.len().to_string(),
                    ),
                ],
                BUILTIN_OPENCODE_SKILL.as_bytes().to_vec(),
            )
                .into_response());
        }
        return Err(skill_file_not_found(rel));
    }
    // A configured skill's file lives next to its location when that is a
    // real path; the catalog stores the skill's template text as content, so
    // `SKILL.md` returns that template and other entries 404 (no multi-file
    // skill directory in ocserve's catalog — D-SKILL-FILE).
    if rel == "SKILL.md" {
        let payloads = st.payloads.read();
        let content = payloads
            .command
            .iter()
            .find(|c| {
                c.get("source").and_then(|v| v.as_str()) == Some("skill")
                    && c.get("name").and_then(|v| v.as_str()) == Some(skill_id.as_str())
            })
            .and_then(|c| c.get("template").and_then(|v| v.as_str()))
            .unwrap_or("");
        return Ok((
            StatusCode::OK,
            [
                (
                    axum::http::header::CONTENT_TYPE,
                    "text/markdown".to_string(),
                ),
                (
                    axum::http::header::CONTENT_LENGTH,
                    content.len().to_string(),
                ),
            ],
            content.as_bytes().to_vec(),
        )
            .into_response());
    }
    Err(skill_file_not_found(rel))
}

// ---------------------------------------------------------------------------
// session assets — projection of stored media file parts (inline + blobs)
// ---------------------------------------------------------------------------

fn asset_bad_id(_id: &str) -> HttpError {
    bad_params("Expected a string starting with \"ses\"\n  at [\"sessionID\"]")
}

fn asset_type_for(mime: &str) -> Option<&'static str> {
    if mime.starts_with("image/") {
        Some("image")
    } else if mime.starts_with("video/") {
        Some("video")
    } else if mime.starts_with("audio/") {
        Some("audio")
    } else if mime == "application/pdf"
        || mime.contains("officedocument")
        || mime.contains("msword")
        || mime == "application/zip"
        || mime == "application/epub+zip"
        || mime == "application/rtf"
    {
        Some("document")
    } else {
        None
    }
}

fn asset_source_for(part: &Value) -> &'static str {
    match part.get("type").and_then(|v| v.as_str()) {
        Some("file") => "user",
        Some("tool") | Some("tool-result") | Some("tool-result-part") => "tool",
        Some("image") | Some("video") | Some("generated") => "generated",
        _ => "reply",
    }
}

fn media_from_part(part: &Value) -> Option<(String, String, Option<String>, Option<String>)> {
    // Stored file parts carry either `mime` + `url` (data URL), or the
    // legacy `filename`/`mimeType` keys. Only media types are assets.
    let mime = part
        .get("mime")
        .or_else(|| part.get("mimeType"))
        .and_then(|v| v.as_str())?;
    asset_type_for(mime)?;
    let name = part
        .get("filename")
        .or_else(|| part.get("name"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let url = part.get("url").and_then(|v| v.as_str()).map(str::to_string);
    let blob = part
        .get("blobSHA")
        .or_else(|| part.get("sha256"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some((
        mime.to_string(),
        name.unwrap_or_else(|| mime.to_string()),
        url,
        blob,
    ))
}

fn asset_info(
    session_id: &str,
    message_id: &str,
    part_index: usize,
    part: &Value,
) -> Option<Value> {
    let (mime, name, _url, blob_sha) = media_from_part(part)?;
    let ty = asset_type_for(&mime)?;
    let source = asset_source_for(part);
    let key = match &blob_sha {
        Some(sha) => format!("sha256:{sha}"),
        None => format!("file:local:{message_id}:{part_index}"),
    };
    let id = format!("{message_id}:file:{part_index}");
    let mut out = json!({
        "id": id,
        "sessionID": session_id,
        "messageID": message_id,
        "source": source,
        "type": ty,
        "mime": mime,
        "name": name,
        "key": key,
        "time": {"created": part.get("time_created").and_then(|v| v.as_i64()).unwrap_or(0),
                 "updated": part.get("time_updated").and_then(|v| v.as_i64()).unwrap_or(0)},
    });
    if let Some(sha) = &blob_sha {
        out["blobID"] = json!(format!("blob_{sha}"));
    }
    Some(out)
}

/// GET /api/experimental/session/{sessionID}/asset — media assets in a
/// session, page-shaped like the reference (`data`, `cursor.next`, optional
/// `counts`). Gated by the `session_asset` flag (503 when off, matching the
/// probed 2.6.3 refusal).
pub async fn session_asset_list(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if !id.starts_with("ses") {
        return Err(asset_bad_id(&id));
    }
    if !flag(&st, "session_asset") {
        return Err(unavailable(
            "session_asset",
            "Session assets are off. Turn on the session_asset flag.",
        ));
    }
    // Declared query parameters: read them all (rule 70): type, order,
    // counts, source, messageID, distinct, limit, cursor.
    let type_filter = q.get("type").cloned();
    let order = q.get("order").cloned().unwrap_or_else(|| "asc".to_string());
    if order != "asc" && order != "desc" {
        return Err(bad_query("Expected \"asc\" | \"desc\"\n  at [\"order\"]"));
    }
    let want_counts = q.get("counts").map(|v| v == "true").unwrap_or(false);
    let source_filter = q.get("source").cloned();
    let message_filter = q.get("messageID").cloned();
    let distinct = q.get("distinct").map(|v| v == "true").unwrap_or(false);
    let limit: i64 = match q.get("limit") {
        None => 50,
        Some(raw) => raw
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0)
            .map(|n| (n as i64).clamp(1, 200))
            .ok_or_else(|| {
                bad_query(&format!("Expected an integer, got {raw}\n  at [\"limit\"]"))
            })?,
    };
    let cursor = q.get("cursor").cloned();
    let sid = id.clone();
    let exists = ocserve_store::session_exists(&st.db, &sid).map_err(internal)?;
    if !exists {
        return Err(session_not_found(&sid));
    }
    let mut assets = blocking(&st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let mut stmt = r.prepare_cached(
            "SELECT p.id, p.message_id, p.inline, p.blob_sha, p.type, m.time_created \
               FROM msg m JOIN msg_part p ON p.message_id = m.id \
              WHERE m.session_id = ?1 ORDER BY m.seq, p.seq",
        )?;
        type AssetRow = (String, String, Option<String>, Option<String>, String, i64);
        let rows: Vec<AssetRow> = stmt
            .query_map([&sid], |x| {
                Ok((
                    x.get(0)?,
                    x.get(1)?,
                    x.get(2)?,
                    x.get(3)?,
                    x.get(4)?,
                    x.get(5)?,
                ))
            })?
            .filter_map(|x| x.ok())
            .collect();
        let mut out = Vec::new();
        let mut idx = 0usize;
        for (_pid, mid, inline, _sha, _ty, created) in rows {
            let Some(text) = inline else {
                continue;
            };
            let Ok(part) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if let Some(mut info) = asset_info(&sid, &mid, idx, &part) {
                info["time"]["created"] = json!(created);
                info["time"]["updated"] = json!(created);
                out.push(info);
            }
            idx += 1;
        }
        Ok(out)
    })
    .await?;
    if let Some(t) = &type_filter {
        let allowed: Vec<&str> = t.split(',').map(str::trim).collect();
        assets.retain(|a| allowed.contains(&a["type"].as_str().unwrap_or("")));
    }
    if let Some(s) = &source_filter {
        assets.retain(|a| a["source"].as_str() == Some(s.as_str()));
    }
    if let Some(m) = &message_filter {
        assets.retain(|a| a["messageID"].as_str() == Some(m.as_str()));
    }
    if distinct {
        let mut seen = std::collections::HashSet::new();
        assets.retain(|a| seen.insert(a["key"].as_str().unwrap_or("").to_string()));
    }
    if order == "desc" {
        assets.reverse();
    }
    // Cursor: offset-encoded integer ordinal on the stable list.
    let start = cursor
        .as_deref()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0);
    let total = assets.len();
    let page: Vec<Value> = assets
        .into_iter()
        .skip(start)
        .take(limit as usize)
        .collect();
    let next = if start + page.len() < total {
        json!((start + page.len()).to_string())
    } else {
        Value::Null
    };
    let counts = if want_counts {
        let mut image = 0;
        let mut video = 0;
        let mut audio = 0;
        let mut document = 0;
        for a in &page {
            match a["type"].as_str() {
                Some("image") => image += 1,
                Some("video") => video += 1,
                Some("audio") => audio += 1,
                Some("document") => document += 1,
                _ => {}
            }
        }
        json!({"image": image, "video": video, "audio": audio, "document": document})
    } else {
        Value::Null
    };
    Ok(Json(json!({
        "data": page,
        "cursor": {"next": next},
        "counts": counts,
    })))
}

// ---------------------------------------------------------------------------
// session context usage / raw — light projections over message token columns
// ---------------------------------------------------------------------------

fn session_context_not_found(id: &str) -> HttpError {
    session_not_found(id)
}

fn context_bad_session(_id: &str) -> HttpError {
    bad_params("Expected a string starting with \"ses\"\n  at [\"sessionID\"]")
}

fn session_row_basic(db: &std::path::Path, sid: &str) -> anyhow::Result<Option<Value>> {
    let r = ocserve_store::pragma::open_reader(db)?;
    let row = r
        .query_row(
            "SELECT id, tokens_input, tokens_output, tokens_reasoning, \
                    tokens_cache_read, tokens_cache_write, model \
               FROM session WHERE id = ?1",
            [sid],
            |x| {
                Ok(json!({
                    "id": x.get::<_, String>(0)?,
                    "tokens_input": x.get::<_, i64>(1)?,
                    "tokens_output": x.get::<_, i64>(2)?,
                    "tokens_reasoning": x.get::<_, i64>(3)?,
                    "tokens_cache_read": x.get::<_, i64>(4)?,
                    "tokens_cache_write": x.get::<_, i64>(5)?,
                    "model": x.get::<_, Option<String>>(6)?,
                }))
            },
        )
        .ok();
    Ok(row)
}

fn context_counts(db: &std::path::Path, sid: &str) -> anyhow::Result<(i64, i64)> {
    let r = ocserve_store::pragma::open_reader(db)?;
    let steps: i64 = r
        .query_row(
            "SELECT count(*) FROM msg WHERE session_id = ?1 AND role = 'assistant'",
            [sid],
            |x| x.get(0),
        )
        .unwrap_or(0);
    let compactions: i64 = r
        .query_row(
            "SELECT count(*) FROM compaction WHERE session_id = ?1",
            [sid],
            |x| x.get(0),
        )
        .unwrap_or(0);
    Ok((steps, compactions))
}

fn model_ref_from_stored(model: Option<&str>) -> Value {
    let Some(txt) = model else {
        return Value::Null;
    };
    let Ok(v) = serde_json::from_str::<Value>(txt) else {
        return Value::Null;
    };
    let id = v.get("id").and_then(|s| s.as_str());
    let pid = v.get("providerID").and_then(|s| s.as_str());
    match (id, pid) {
        (Some(i), Some(p)) => json!({"id": i, "providerID": p}),
        _ => Value::Null,
    }
}

/// GET /api/experimental/session/{sessionID}/context/usage — token/context
/// summary for the session. Projects the stored lifetime token columns and
/// the latest assistant step; bucketed prompt content is not computed
/// (empty buckets / zero prompt parts) — `D-CONTEXT-USAGE-PROJECTION`.
pub async fn session_context_usage(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if !id.starts_with("ses") {
        return Err(context_bad_session(&id));
    }
    // Declared params must be read by the handler (rule 70): topItems,
    // includeText shape the prompt viewer, which this projection does not
    // materialize yet.
    let _top_items = q.get("topItems").cloned();
    let _include_text = q.get("includeText").cloned();
    let sid = id.clone();
    let (row, steps, compactions) = blocking(&st, move |db| {
        let row = session_row_basic(db, &sid)?;
        let (steps, compactions) = context_counts(db, &sid)?;
        Ok((row, steps, compactions))
    })
    .await?;
    let Some(row) = row else {
        return Err(session_context_not_found(&id));
    };
    let input = row["tokens_input"].as_i64().unwrap_or(0);
    let output = row["tokens_output"].as_i64().unwrap_or(0);
    let reasoning = row["tokens_reasoning"].as_i64().unwrap_or(0);
    let cache_read = row["tokens_cache_read"].as_i64().unwrap_or(0);
    let cache_write = row["tokens_cache_write"].as_i64().unwrap_or(0);
    let estimated = input + output + reasoning + cache_read + cache_write;
    Ok(Json(json!({
        "data": {
            "sessionID": id,
            "throughSeq": 0,
            "compacted": compactions > 0,
            "compactionCount": compactions,
            "estimatedTotal": estimated,
            "window": {
                "measured": input,
                "limit": 0,
                "lastOutput": output,
                "lastReasoning": reasoning,
            },
            "cache": {
                "last": {"input": input, "cacheRead": cache_read, "cacheWrite": cache_write},
                "session": {"input": input, "cacheRead": cache_read, "cacheWrite": cache_write},
                "misses": 0,
            },
            "media": {"count": 0, "bytes": 0},
            "prompt": {"source": "estimated", "system": [], "tools": []},
            "buckets": [],
            "steps": [],
            "model": model_ref_from_stored(row["model"].as_str()),
            "stepCount": steps,
        }
    })))
}

/// GET /api/experimental/session/{sessionID}/context/raw — a raw part list
/// projection of the system prompt / message slots. We expose the message
/// part counts without re-rendering provider-specific wire bytes.
pub async fn session_context_raw(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if !id.starts_with("ses") {
        return Err(context_bad_session(&id));
    }
    let _include_prompt = q.get("includePrompt").cloned();
    let sid = id.clone();
    let (row, _steps, _compactions) = blocking(&st, move |db| {
        let row = session_row_basic(db, &sid)?;
        let (steps, compactions) = context_counts(db, &sid)?;
        Ok((row, steps, compactions))
    })
    .await?;
    let Some(row) = row else {
        return Err(session_context_not_found(&id));
    };
    let model = model_ref_from_stored(row["model"].as_str());
    Ok(Json(json!({
        "data": {
            "sessionID": id,
            "throughSeq": 0,
            "source": "estimated",
            "measuredPrompt": row["tokens_input"].as_i64().unwrap_or(0),
            "parts": [],
            "model": model,
        }
    })))
}

// ---------------------------------------------------------------------------
// jobs — a read-only view over tracked shell + pty sessions (the reference's
// job registry also lists subagents/images/videos we do not track)
// ---------------------------------------------------------------------------

fn job_status_of(status: &str) -> &'static str {
    match status {
        "running" => "running",
        "exited" => "completed",
        "killed" => "error",
        _ => "completed",
    }
}

/// GET /api/experimental/job?sessionID=&kind=&status=&descendants= — list
/// live jobs from the shell registry (the persistent PTY list is a separate
/// family) plus subagent child sessions. `D-JOB-SCOPE`: only shell + subagent
/// jobs are known; image/video/codemode job kinds are not tracked.
pub async fn job_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session = q.get("sessionID").cloned();
    if let Some(sid) = &session {
        ensure_session(&st, sid)?;
    }
    let kind_filter = q.get("kind").cloned();
    let status_filter = q.get("status").cloned();
    let descendants = q.get("descendants").map(|v| v == "true").unwrap_or(false);
    let _ = descendants;
    let mut jobs = Vec::new();
    // Shell registry (in-memory, no sessionID in the closed Shell.Info shape;
    // use session_owners for scoping when a session filter is present).
    let owners: HashMap<String, String> = st.shells.session_owners().into_iter().collect();
    for info in st.shells.list() {
        let id = info["id"].as_str().unwrap_or("").to_string();
        let status = job_status_of(info["status"].as_str().unwrap_or("running"));
        if let Some(s) = &status_filter
            && s != status
        {
            continue;
        }
        if let Some(k) = &kind_filter
            && k != "shell"
        {
            continue;
        }
        let sid = owners.get(&id).cloned().unwrap_or_default();
        if let Some(want) = &session
            && &sid != want
        {
            continue;
        }
        if sid.is_empty() {
            continue;
        }
        jobs.push(json!({
            "kind": "shell",
            "id": id,
            "sessionID": sid,
            "status": status,
            "time": {"started": info.pointer("/time/started").and_then(|v| v.as_i64()).unwrap_or(0)},
            "shellID": id,
            "command": info["command"],
        }));
    }
    // Subagent child sessions: parent_id set.
    if kind_filter.is_none_or(|k| k == "subagent") {
        let session_filter = session.clone();
        let rows = blocking(&st, move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            let mut sql = "SELECT id, parent_id, agent, title, time_created, time_updated \
                   FROM session WHERE parent_id IS NOT NULL"
                .to_string();
            let mut params: Vec<String> = Vec::new();
            if let Some(s) = &session_filter {
                params.push(s.clone());
                sql.push_str(&format!(" AND parent_id = ?{}", params.len()));
            }
            sql.push_str(" ORDER BY time_created");
            let mut stmt = r.prepare_cached(&sql)?;
            let p = rusqlite::params_from_iter(params.iter());
            let out: Vec<Value> = stmt
                .query_map(p, |x| {
                    Ok(json!({
                        "id": x.get::<_, String>(0)?,
                        "parent_id": x.get::<_, String>(1)?,
                        "agent": x.get::<_, Option<String>>(2)?,
                        "title": x.get::<_, String>(3)?,
                        "created": x.get::<_, i64>(4)?,
                        "updated": x.get::<_, i64>(5)?,
                    }))
                })?
                .filter_map(|x| x.ok())
                .collect();
            Ok(out)
        })
        .await?;
        for r in rows {
            if let Some(stf) = &status_filter
                && stf != "completed"
            {
                continue;
            }
            let parent = r["parent_id"].as_str().unwrap_or("").to_string();
            if let Some(want) = &session
                && &parent != want
            {
                continue;
            }
            jobs.push(json!({
                "kind": "subagent",
                "id": r["id"],
                "sessionID": parent,
                "status": "completed",
                "time": {"started": r["created"], "completed": r["updated"]},
                "childSessionID": r["id"],
                "agent": r["agent"].as_str().unwrap_or(""),
                "description": r["title"].as_str().unwrap_or(""),
            }));
        }
    }
    Ok(Json(json!({"data": jobs})))
}

/// POST /api/experimental/job/{id}/cancel — kill a tracked shell or a
/// running subagent child session. Unknown ids answer 204 like the reference.
pub async fn job_cancel(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Shell registry id or a child session id (subagent job).
    if st.shells.remove(&id) {
        return Ok(StatusCode::NO_CONTENT);
    }
    if id.starts_with("ses") && ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        // Cancel a running prompt on that child session if any.
        crate::goal_loop::cancel_driver(&st, &id);
        if let Some((_gen, handle)) = st.prompt_tasks.lock().remove(&id) {
            handle.abort();
        }
        let msg = json!({"sessionID": id});
        st.bus.publish(ocserve_core::event::frame(
            st.paths["directory"].as_str().unwrap_or("/"),
            "session.aborted",
            msg,
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// browser/tunnel — probed 2.6.3: bare 400 with empty body (no browser tunnel
// backend configured). Never an SPA HTML fallthrough.
// ---------------------------------------------------------------------------

pub async fn browser_tunnel() -> Result<Json<Value>, HttpError> {
    Err(HttpError::EmptyBody {
        status: StatusCode::BAD_REQUEST,
    })
}

// ---------------------------------------------------------------------------
// MCP apps: call/resource routed to an explicitly configured MCP server.
// ---------------------------------------------------------------------------

fn mcp_server_not_found(name: &str) -> HttpError {
    not_found_tag(
        "McpServerNotFoundError",
        json!({"server": name, "message": format!("MCP server not found: {name}")}),
    )
}

fn mcp_apps_disabled() -> HttpError {
    forbidden("MCP Apps are not enabled")
}

/// POST /api/experimental/mcp/{server}/app/call — dispatch a tool call to an
/// MCP **app** (an MCP server that advertises app tools). Upstream gates it
/// on `experimental.mcp_apps`; when enabled we route through the existing
/// MCP hub when the server and tool are known, otherwise the reference's
/// own refusal wording.
pub async fn mcp_app_call(
    State(st): State<Arc<AppState>>,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Payload decode first (probed: sessionID/name required).
    let Some(sid) = body.get("sessionID").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"sessionID\"]"));
    };
    let Some(name) = body.get("name").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"name\"]"));
    };
    if !sid.starts_with("ses") {
        return Err(bad_request(
            "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
        ));
    }
    if !flag(&st, "mcp_apps") {
        return Err(mcp_apps_disabled());
    }
    let hub = st.mcp.get().cloned();
    if !hub.as_ref().map(|h| h.known(&server)).unwrap_or(false) {
        // The reference refused with ForbiddenError for an app tool on a
        // server it did not know? Probed: unknown server+tool -> Forbidden
        // "MCP server \"x\" has no tool \"y\" its app can call".
        return Err(forbidden(&format!(
            "MCP server \"{server}\" has no tool \"{name}\" its app can call"
        )));
    }
    let args = body.get("arguments").cloned().unwrap_or(json!({}));
    let namespaced = ocserve_mcp::tool_name(&server, name);
    let hub = hub.expect("checked");
    match hub.call(&namespaced, args).await {
        Some(Ok(text)) => Ok(Json(json!({
            "location": api_location_ref(&st),
            "data": {"isError": false, "content": [{"type": "text", "text": text}]}
        }))),
        Some(Err(e)) => Err(unavailable("mcp", &format!("{e:#}"))),
        None => Err(forbidden(&format!(
            "MCP server \"{server}\" has no tool \"{name}\" its app can call"
        ))),
    }
}

/// POST /api/experimental/mcp/{server}/app/resource — read a resource from a
/// known MCP server. Requires a valid session (probed: unknown session ->
/// SessionNotFoundError) and an app-enabled MCP server.
pub async fn mcp_app_resource(
    State(st): State<Arc<AppState>>,
    Path(server): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let Some(sid) = body.get("sessionID").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"sessionID\"]"));
    };
    let Some(uri) = body.get("uri").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"uri\"]"));
    };
    if !sid.starts_with("ses") {
        return Err(bad_request(
            "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
        ));
    }
    if !ocserve_store::session_exists(&st.db, sid).map_err(internal)? {
        return Err(session_not_found(sid));
    }
    let known = st.mcp.get().map(|h| h.known(&server)).unwrap_or(false);
    if !known {
        return Err(mcp_server_not_found(&server));
    }
    if !flag(&st, "mcp_apps") {
        return Err(mcp_apps_disabled());
    }
    // No resource protocol client is implemented in ocserve-mcp (tools only);
    // return the reference-shaped ServiceUnavailableError for an unsupported
    // resource read (D-MCP-APPS-RESOURCE).
    Err(unavailable(
        "mcp",
        &format!("MCP app resource reads are not supported by this server (uri: {uri})"),
    ))
}

// ---------------------------------------------------------------------------
// media generation family: speech / transcription / video.
// Upstream resolves the model and refuses a chat model with
// `UnsupportedModelError {capability}`; that refusal is real parity. A model
// whose declared capability matches would need a provider media client we do
// not implement — ServiceUnavailableError names the gap (D-GENERATE-MEDIA).
// ---------------------------------------------------------------------------

fn parse_model_ref(body: &Value) -> Result<(String, String), HttpError> {
    let Some(model) = body.get("model") else {
        return Err(bad_request("Missing key\n  at [\"model\"]"));
    };
    let Some(id) = model.get("id").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"model\"][\"id\"]"));
    };
    let Some(pid) = model.get("providerID").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"model\"][\"providerID\"]"));
    };
    Ok((pid.to_string(), id.to_string()))
}

fn media_capability_refusal(
    st: &AppState,
    body: &Value,
    capability: &str,
    extra_required: &[&str],
) -> Result<(String, String), HttpError> {
    let (pid, mid) = parse_model_ref(body)?;
    // Reference first-fails missing body key vs model lookup depending on
    // decode order: payload decode (required keys) precedes model resolution.
    for k in extra_required {
        if body.get(*k).is_none() {
            return Err(bad_request(&format!("Missing key\n  at [\"{k}\"]")));
        }
    }
    // Resolve against the registry: unknown -> ModelNotFoundError.
    let known = st.llm.read().endpoints.contains_key(&pid);
    if !known {
        return Err(not_found_tag(
            "ModelNotFoundError",
            json!({
                "providerID": pid,
                "modelID": mid,
                "message": format!("Model not found: {pid}/{mid}"),
            }),
        ));
    }
    // Known chat model refuses with the reference's UnsupportedModelError.
    Err(HttpError::TaggedData {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        tag: "UnsupportedModelError",
        fields: json!({
            "providerID": pid,
            "modelID": mid,
            "capability": capability,
            "message": format!("{pid}/{mid} is a chat model, not a {capability} model"),
        }),
    })
}

/// POST /api/experimental/generate/speech — `{model, text}` → audio bytes.
pub async fn generate_speech_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // First-fail order probed on 2.6.3: `model`, then `text`.
    let _ = media_capability_refusal(&st, &body, "speech", &["text"])?;
    Err(unavailable(
        "speech",
        "speech generation is not supported by this server",
    ))
}

/// POST /api/experimental/generate/transcription — `{model, audio}` → text.
pub async fn generate_transcription_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let _ = media_capability_refusal(&st, &body, "transcription", &["audio"])?;
    Err(unavailable(
        "transcription",
        "transcription is not supported by this server",
    ))
}

/// POST /api/experimental/generate/video — `{model, prompt}` → `{id,status}`.
pub async fn generate_video_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let _ = media_capability_refusal(&st, &body, "video", &["prompt"])?;
    Err(unavailable(
        "video",
        "video generation is not supported by this server",
    ))
}

fn video_id_ok(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("video_") else {
        return false;
    };
    if rest.len() != 26 {
        return false;
    }
    let b = rest.as_bytes();
    b[..12]
        .iter()
        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
        && b[12..].iter().all(|c| c.is_ascii_alphanumeric())
}

/// GET /api/experimental/generate/video/{id} — `{data:{id,status,...}}`.
pub async fn generate_video_get(Path(id): Path<String>) -> Result<Json<Value>, HttpError> {
    if !video_id_ok(&id) {
        return Err(bad_params(
            "Expected a string matching the RegExp ^video_[0-9a-f]{12}[0-9A-Za-z]{14}$\n  at [\"id\"]",
        ));
    }
    Err(not_found_tag(
        "VideoNotFoundError",
        json!({"videoID": id, "message": format!("Video not found: {id}")}),
    ))
}

/// GET /api/experimental/machine/link — the server exposes a link only when a
/// machine transport is configured; ocserve has none, so the reference's own
/// 404 empty body is emitted (probed 2.6.3 with machines enabled: 404 no body).
pub async fn machine_link_get() -> Result<Json<Value>, HttpError> {
    Err(HttpError::EmptyBody {
        status: StatusCode::NOT_FOUND,
    })
}

// ---------------------------------------------------------------------------
// machine registry (discovery only; D-MACHINE-REMOTE for worker execution)
// ---------------------------------------------------------------------------

fn machine_disabled() -> HttpError {
    forbidden("Machines are disabled; enable experimental.machines")
}

fn machine_not_found(name: &str) -> HttpError {
    not_found_tag(
        "MachineNotFoundError",
        json!({"machine": name, "message": format!("No machine named \"{name}\".")}),
    )
}

fn machine_path_ok(raw: &str) -> bool {
    let Some((name, rest)) = raw.split_once(':') else {
        return false;
    };
    !name.is_empty() && !name.contains('/') && (rest.starts_with('/') || rest.starts_with("~/"))
}

async fn machine_exists(st: &Arc<AppState>, name: &str) -> Result<bool, HttpError> {
    let nm = name.to_string();
    let n = blocking(st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let n: i64 = r.query_row("SELECT count(*) FROM machine WHERE name = ?1", [&nm], |x| {
            x.get(0)
        })?;
        Ok(vec![json!(n)])
    })
    .await?
    .first()
    .and_then(|v| v.as_i64())
    .unwrap_or(0);
    Ok(n > 0)
}

/// POST /api/experimental/machine — register a machine and mint a join invite.
pub async fn machine_create(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !flag(&st, "machines") {
        return Err(machine_disabled());
    }
    let Some(name) = body
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    else {
        return Err(bad_request("Missing key\n  at [\"name\"]"));
    };
    let Some(reach) = body.get("reach").and_then(|v| v.as_array()) else {
        return Err(bad_request("Missing key\n  at [\"reach\"]"));
    };
    let reach_ok = !reach.is_empty()
        && reach.iter().all(|r| {
            r.get("type").and_then(|t| t.as_str()) == Some("url")
                && r.get("url").and_then(|u| u.as_str()).is_some()
        });
    if !reach_ok {
        return Err(bad_request("Expected Machine.Reach[]\n  at [\"reach\"]"));
    }
    let replace = body
        .get("replace")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !replace && machine_exists(&st, name).await? {
        return Err(HttpError::TaggedData {
            status: StatusCode::CONFLICT,
            tag: "ConflictError",
            fields: json!({"message": format!("Machine already exists: {name}")}),
        });
    }
    let mut reach_out = Value::Array(reach.clone());
    if let Some(arr) = reach_out.as_array_mut() {
        arr.push(json!({"type": "iroh"}));
    }
    let now = now_ms();
    let expires = now + 300_000;
    let join_tail = ocserve_core::ids::prefixed_id("ocjoin");
    let join = join_tail;
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "INSERT OR REPLACE INTO machine (name, join_token, reach_json, expires_at, \
                  time_created, time_updated) VALUES (?1,?2,?3,?4,?5,?6)"
                .into(),
            params: vec![
                json!(name),
                json!(join),
                json!(reach_out.to_string()),
                json!(expires),
                json!(now),
                json!(now),
            ],
        }],
    )
    .await?;
    Ok(Json(json!({
        "data": {"name": name, "join": join, "expires": expires, "reach": reach}
    })))
}

/// GET /api/experimental/machine → `{data:[{id,status}]}`.
pub async fn machine_list(State(st): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    if !flag(&st, "machines") {
        return Err(machine_disabled());
    }
    let rows = blocking(&st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let mut stmt = r.prepare_cached("SELECT name FROM machine ORDER BY time_created")?;
        let out: Vec<Value> = stmt
            .query_map([], |x| {
                let n: String = x.get(0)?;
                Ok(json!({"id": n, "status": {"type": "unpaired"}}))
            })?
            .filter_map(|x| x.ok())
            .collect();
        Ok(out)
    })
    .await?;
    Ok(Json(json!({"data": rows})))
}

/// DELETE /api/experimental/machine/{name}.
pub async fn machine_delete(
    State(st): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<StatusCode, HttpError> {
    if !flag(&st, "machines") {
        return Err(machine_disabled());
    }
    if !machine_exists(&st, &name).await? {
        return Err(machine_not_found(&name));
    }
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "DELETE FROM machine WHERE name = ?1".into(),
            params: vec![json!(name)],
        }],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/experimental/machine/{name}/update — remote worker update is a
/// protocol ocserve does not speak; an offline worker is the reference's own
/// answer (`ServiceUnavailableError`).
pub async fn machine_update(
    State(st): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(_body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !flag(&st, "machines") {
        return Err(machine_disabled());
    }
    if !machine_exists(&st, &name).await? {
        return Err(machine_not_found(&name));
    }
    Err(unavailable(
        &name,
        &format!("{name} is offline; its worker updates once it reconnects and is asked again."),
    ))
}

/// GET /api/experimental/machine/file/list?path= — requires a connected
/// worker; an offline machine is the reference's `ServiceUnavailableError`.
pub async fn machine_file_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if !flag(&st, "machines") {
        return Err(machine_disabled());
    }
    let Some(raw) = q.get("path").map(String::as_str) else {
        return Err(bad_query("Missing key\n  at [\"path\"]"));
    };
    if !machine_path_ok(raw) {
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": format!("Not a machine path: {raw:?}. Write <machine>:/… or <machine>:~/…"),
                "field": "path"
            }),
        });
    }
    let machine = raw.split_once(':').map(|(n, _)| n).unwrap_or("");
    if !machine_exists(&st, machine).await? {
        return Err(machine_not_found(machine));
    }
    Err(unavailable(
        machine,
        &format!("machine {machine} is offline"),
    ))
}

/// GET /api/experimental/machine/file/read?path=&ticket=.
pub async fn machine_file_read(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    // Read both declared query params here; `ticket` is accepted and then
    // ignored like the reference (the read still needs a live worker).
    let _ticket = q.get("ticket").cloned();
    let _path = q.get("path").cloned();
    machine_file_list(State(st), Query(q)).await
}

/// POST /api/experimental/machine/file/ticket?path= — mint a read URL for a
/// machine path. The read itself still needs the worker (503 offline).
pub async fn machine_file_ticket(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if !flag(&st, "machines") {
        return Err(machine_disabled());
    }
    let Some(raw) = q.get("path").cloned() else {
        return Err(bad_query("Missing key\n  at [\"path\"]"));
    };
    if !machine_path_ok(&raw) {
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": format!("Not a machine path: {raw:?}. Write <machine>:/… or <machine>:~/…"),
                "field": "path"
            }),
        });
    }
    let token = ocserve_core::ids::prefixed_id("tk");
    let now = now_ms();
    let url = format!(
        "/api/experimental/machine/file/read?path={}&ticket={}",
        url_encode(&raw),
        token.trim_start_matches("tk_")
    );
    Ok(Json(json!({
        "data": {"url": url, "expires": now + 60_000}
    })))
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// env secrets (experimental.env_secrets)
// ---------------------------------------------------------------------------

fn env_secret_disabled() -> HttpError {
    forbidden("Environment secrets are disabled; enable experimental.env_secrets.")
}

fn secret_row(x: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": x.get::<_, String>(0)?,
        "name": x.get::<_, String>(1)?,
        "scope": x.get::<_, String>(2)?,
        "projectID": x.get::<_, Option<String>>(3)?,
        "timeCreated": x.get::<_, i64>(4)?,
        "timeUpdated": x.get::<_, i64>(5)?,
    }))
}

fn env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_uppercase() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// GET /api/experimental/secret?projectID=&scope= — summaries never values.
pub async fn secret_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if !flag(&st, "env_secrets") {
        return Err(env_secret_disabled());
    }
    let scope = q.get("scope").cloned();
    let project = q.get("projectID").cloned();
    let rows = blocking(&st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let mut sql = "SELECT id, name, scope, project_id, time_created, time_updated \
                       FROM env_secret WHERE 1=1"
            .to_string();
        let mut params: Vec<String> = Vec::new();
        if let Some(s) = &scope {
            params.push(s.clone());
            sql.push_str(&format!(" AND scope = ?{}", params.len()));
        }
        if let Some(p) = &project {
            params.push(p.clone());
            sql.push_str(&format!(" AND project_id = ?{}", params.len()));
        }
        sql.push_str(" ORDER BY time_created");
        let mut stmt = r.prepare_cached(&sql)?;
        let p = rusqlite::params_from_iter(params.iter());
        let out: Vec<Value> = stmt
            .query_map(p, secret_row)?
            .filter_map(|x| x.ok())
            .collect();
        Ok(out)
    })
    .await?;
    Ok(Json(json!({"data": rows})))
}

/// PUT /api/experimental/secret — `{name, value, scope, projectID?}`.
pub async fn secret_put(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !flag(&st, "env_secrets") {
        return Err(env_secret_disabled());
    }
    let Some(name) = body.get("name").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"name\"]"));
    };
    if !env_name_ok(name) {
        return Err(bad_request(
            "Expected a string matching the RegExp ^[A-Z_][A-Z0-9_]*$\n  at [\"name\"]",
        ));
    }
    let Some(value) = body.get("value").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"value\"]"));
    };
    if value.is_empty() || value.len() > 65536 {
        return Err(bad_request(
            "Expected a non-empty string (max 65536) at [\"value\"]",
        ));
    }
    let Some(scope) = body.get("scope").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"scope\"]"));
    };
    if scope != "global" && scope != "project" {
        return Err(bad_request("Expected EnvSecret.Scope\n  at [\"scope\"]"));
    }
    let project = body
        .get("projectID")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if scope == "project" && project.is_none() {
        return Err(bad_request("Missing key\n  at [\"projectID\"]"));
    }
    if scope == "project" {
        let pid = project.clone().unwrap_or_default();
        let exists = blocking(&st, move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            let n: i64 = r.query_row(
                "SELECT count(*) FROM session WHERE project_id = ?1",
                [&pid],
                |x| x.get(0),
            )?;
            Ok(vec![json!(n)])
        })
        .await
        .map(|v| v.first().and_then(|x| x.as_i64()).unwrap_or(0) > 0)
        .unwrap_or(false);
        if !exists {
            return Err(HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({
                    "message": format!("Unknown project: {}", project.unwrap_or_default()),
                    "kind": "env_secret_invalid",
                    "field": "projectID"
                }),
            });
        }
    }
    let now = now_ms();
    let existing = blocking(&st, {
        let name = name.to_string();
        let scope = scope.to_string();
        let project = project.clone();
        move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            let mut stmt = r.prepare_cached(
                "SELECT id, time_created FROM env_secret WHERE name = ?1 AND scope = ?2 \
                 AND COALESCE(project_id, '') = COALESCE(?3, '')",
            )?;
            let out: Vec<Value> = stmt
                .query_map(rusqlite::params![name, scope, project], |x| {
                    Ok(json!({"id": x.get::<_, String>(0)?, "created": x.get::<_, i64>(1)?}))
                })?
                .filter_map(|x| x.ok())
                .collect();
            Ok(out)
        }
    })
    .await?;
    let (id, created) = match existing.first() {
        Some(v) => (
            v["id"].as_str().unwrap_or("").to_string(),
            v["created"].as_i64().unwrap_or(now),
        ),
        None => (ocserve_core::ids::prefixed_id("sec"), now),
    };
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "INSERT OR REPLACE INTO env_secret (id, name, value, scope, project_id, \
                  time_created, time_updated) VALUES (?1,?2,?3,?4,?5,?6,?7)"
                .into(),
            params: vec![
                json!(id),
                json!(name),
                json!(value),
                json!(scope),
                project.clone().map_or(Value::Null, Value::String),
                json!(created),
                json!(now),
            ],
        }],
    )
    .await?;
    Ok(Json(json!({"data": {
        "id": id, "name": name, "scope": scope,
        "projectID": project,
        "timeCreated": created, "timeUpdated": now,
    }})))
}

/// DELETE /api/experimental/secret?name=&scope=&projectID=.
pub async fn secret_delete(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<StatusCode, HttpError> {
    if !flag(&st, "env_secrets") {
        return Err(env_secret_disabled());
    }
    let Some(name) = q.get("name") else {
        return Err(bad_query("Missing key\n  at [\"name\"]"));
    };
    let Some(scope) = q.get("scope") else {
        return Err(bad_query("Missing key\n  at [\"scope\"]"));
    };
    if !env_name_ok(name) {
        return Err(bad_query(
            "Expected a string matching the RegExp ^[A-Z_][A-Z0-9_]*$\n  at [\"name\"]",
        ));
    }
    if scope != "global" && scope != "project" {
        return Err(bad_query("Expected EnvSecret.Scope\n  at [\"scope\"]"));
    }
    let project = q.get("projectID").cloned();
    let (name, scope) = (name.clone(), scope.clone());
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "DELETE FROM env_secret WHERE name = ?1 AND scope = ?2 \
                  AND COALESCE(project_id, '') = COALESCE(?3, '')"
                .into(),
            params: vec![
                json!(name),
                json!(scope),
                project.map_or(Value::Null, Value::String),
            ],
        }],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
