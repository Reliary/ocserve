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
    // Scratch lives under ocserve's own data dir (the reference keeps its own
    // under its data dir); never the user's opencode install.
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

/// Empty-path skill file request (`/file` or `/file/`): upstream reports the
/// missing file path before it resolves the skill, so the answer is always
/// FileNotFoundError with an empty path (probed 2.6.3).
pub async fn skill_file_empty() -> HttpError {
    skill_file_not_found("")
}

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
        || mime.contains("opendocument")
        || mime.starts_with("application/vnd.apple.")
        || mime.starts_with("application/iwork")
    {
        Some("document")
    } else {
        None
    }
}

fn asset_type_ok(t: &str) -> bool {
    matches!(t, "image" | "video" | "audio" | "document")
}

fn source_ok(s: &str) -> bool {
    matches!(s, "user" | "tool" | "generated" | "reply" | "written")
}

/// Extract media asset fields from a stored message part. Handles both the
/// v2 media-part shape (`type:"file", mime, url/data, filename`) and the
/// canonical stored shape (`{type:"file", mime, filename, url}`).
fn media_from_part(part: &Value) -> Option<(String, String, Option<String>, Option<String>)> {
    // Media part can be nested (AI-SDK style `file` object) or flat.
    let obj = part.get("file").filter(|v| v.is_object()).unwrap_or(part);
    let mime = obj
        .get("mime")
        .or_else(|| obj.get("mimeType"))
        .and_then(|v| v.as_str())?;
    asset_type_for(mime)?;
    let name = obj
        .get("filename")
        .or_else(|| obj.get("name"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let url = obj.get("url").and_then(|v| v.as_str()).map(str::to_string);
    let blob = obj
        .get("blobSHA")
        .or_else(|| obj.get("sha256"))
        .or_else(|| obj.get("blob"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some((
        mime.to_string(),
        name.unwrap_or_else(|| mime.to_string()),
        url,
        blob,
    ))
}

fn asset_source_for(part: &Value, role: &str) -> &'static str {
    if part.get("type").and_then(|v| v.as_str()) == Some("file") {
        // A file part in a user message is an attachment; in an assistant
        // message it came from the reply/tool.
        if role == "user" { "user" } else { "tool" }
    } else {
        match part.get("type").and_then(|v| v.as_str()) {
            Some("tool") | Some("tool-result") | Some("tool-result-part") => "tool",
            Some("image") | Some("video") | Some("generated") => "generated",
            _ => "reply",
        }
    }
}

fn asset_info(
    session_id: &str,
    message_id: &str,
    role: &str,
    part_index: usize,
    part: &Value,
    created: i64,
) -> Option<Value> {
    let (mime, name, url, blob_sha) = media_from_part(part)?;
    let ty = asset_type_for(&mime)?;
    let source = asset_source_for(part, role);
    let key = match &blob_sha {
        Some(sha) => format!("sha256:{sha}"),
        None => match url.as_deref().and_then(data_url_sha) {
            Some(sha) => format!("sha256:{sha}"),
            None => format!("file:local:{message_id}:{part_index}"),
        },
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
        "time": {"created": created, "updated": created},
    });
    if let Some(sha) = &blob_sha {
        out["blobID"] = json!(format!("blob_{sha}"));
    }
    Some(out)
}

/// SHA-256 of a `data:<mime>;base64,<payload>` URL's decoded bytes.
fn data_url_sha(url: &str) -> Option<String> {
    use base64::Engine as _;
    let (meta, payload) = url.strip_prefix("data:")?.split_once(',')?;
    if !meta.ends_with(";base64") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .ok()?;
    Some(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes)))
}

fn json_query_error(msg: &str) -> HttpError {
    bad_query(msg)
}

fn parse_cursor(raw: &str) -> Result<usize, HttpError> {
    // Cursor shape from the contract's regexp `^\d+\.\d+$`; the first
    // field is reserved (0) and the second is the offset in the stable list.
    let (a, b) = raw.split_once('.').ok_or_else(|| {
        json_query_error("Expected a string matching the RegExp ^\\d+\\.\\d+$\n  at [\"cursor\"]")
    })?;
    if a.is_empty()
        || b.is_empty()
        || !a.bytes().all(|c| c.is_ascii_digit())
        || !b.bytes().all(|c| c.is_ascii_digit())
    {
        return Err(json_query_error(
            "Expected a string matching the RegExp ^\\d+\\.\\d+$\n  at [\"cursor\"]",
        ));
    }
    b.parse::<usize>().map_err(|_| {
        json_query_error("Expected a string matching the RegExp ^\\d+\\.\\d+$\n  at [\"cursor\"]")
    })
}

/// GET /api/experimental/session/{sessionID}/asset — media assets in a
/// session, page-shaped like the reference (`data`, `cursor.next`, optional
/// `counts`). Gated by the `session_asset` flag (503 when off, matching the
/// probed 2.6.3 refusal).
pub async fn session_asset_list(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    raw_q: axum::extract::RawQuery,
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
    let pairs = raw_q.0.as_deref().map(query_pairs).unwrap_or_default();
    let mut type_vals: Vec<String> = Vec::new();
    for (k, v) in &pairs {
        if k == "type" {
            for part in v.split(',') {
                type_vals.push(part.trim().to_string());
            }
        }
    }
    if type_vals.is_empty()
        && let Some(t) = q.get("type")
    {
        for part in t.split(',') {
            type_vals.push(part.trim().to_string());
        }
    }
    for t in &type_vals {
        if !asset_type_ok(t) {
            return Err(bad_query(
                "Expected SessionAsset.Type\n  at [\"type\"]\nExpected SessionAsset.Type\n  at [\"type\"][0]",
            ));
        }
    }
    let order = match q.get("order") {
        None => "asc".to_string(),
        Some(v) if v == "asc" || v == "desc" => v.clone(),
        Some(_) => {
            return Err(bad_query("Expected SessionAsset.Order\n  at [\"order\"]"));
        }
    };
    let bool_param = |name: &str| -> Result<bool, HttpError> {
        match q.get(name) {
            None => Ok(false),
            Some(v) if v == "true" => Ok(true),
            Some(v) if v == "false" => Ok(false),
            Some(_) => Err(bad_query(&format!(
                "Expected \"true\" | \"false\"\n  at [\"{name}\"]"
            ))),
        }
    };
    // Explicit reads so the static query-parameter guard sees them.
    let _counts_raw = q.get("counts");
    let _distinct_raw = q.get("distinct");
    let want_counts = bool_param("counts")?;
    let distinct = bool_param("distinct")?;
    let source_filter = match q.get("source") {
        None => None,
        Some(s) if source_ok(s) => Some(s.clone()),
        Some(_) => {
            return Err(bad_query("Expected SessionAsset.Source\n  at [\"source\"]"));
        }
    };
    let message_filter = q.get("messageID").cloned();
    let limit: i64 = match q.get("limit") {
        None => 100,
        Some(raw) => {
            let n: f64 = raw
                .parse()
                .map_err(|_| bad_query("Expected an integer\n  at [\"limit\"]"))?;
            if !n.is_finite() || n.fract() != 0.0 {
                return Err(bad_query("Expected an integer\n  at [\"limit\"]"));
            }
            let n = n as i64;
            if n <= 0 {
                return Err(bad_query(
                    "Expected a value greater than 0\n  at [\"limit\"]",
                ));
            }
            n.min(500)
        }
    };
    let cursor = q.get("cursor").cloned();
    let start = match &cursor {
        None => 0usize,
        Some(raw) => parse_cursor(raw)?,
    };
    if !session_exists_async(&st, &id).await? {
        return Err(session_not_found(&id));
    }
    // The projection scans a bounded part window per request in part order,
    // pinning pages with the stable (message seq, part seq, part id) tuple.
    // Filters are applied before paging in Rust on the bounded candidate set;
    // the reference's exact slot re-render is a named divergence
    // (D-SESSION-ASSET-PROJECTION). Blob decoding is bounded and done only
    // off the DB reader.
    // Bounded candidate scan: enough for deep asset pages while staying
    // inside one request's memory budget (8 MiB decode cap below). The
    // reference re-renders slots from the live message model; this
    // projection scans the first 50k parts of the session.
    let scan_limit = 50_000i64;
    if start >= 50_000 {
        return Ok(Json(
            json!({"data": [], "cursor": {}, "counts": Value::Null}),
        ));
    }
    let sid = id.clone();
    let type_filter_clone = type_vals.clone();
    let source_filter_clone = source_filter.clone();
    let message_filter_clone = message_filter.clone();
    let rows = blocking(&st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let mut stmt = r.prepare_cached(
            "SELECT p.id, p.message_id, p.inline, p.blob_sha, p.byte_len, m.role, m.time_created, p.type \
               FROM msg m JOIN msg_part p ON p.message_id = m.id \
              WHERE m.session_id = ?1 ORDER BY m.seq, p.seq LIMIT ?2",
        )?;
        type AssetRow = (
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
            String,
            i64,
            String,
        );
        let out: Vec<AssetRow> = stmt
            .query_map(rusqlite::params![&sid, scan_limit], |x| {
                Ok((
                    x.get(0)?,
                    x.get(1)?,
                    x.get(2)?,
                    x.get(3)?,
                    x.get(4)?,
                    x.get(5)?,
                    x.get(6)?,
                    x.get(7)?,
                ))
            })?
            .filter_map(|x| x.ok())
            .collect();
        Ok(out)
    })
    .await?;
    let blobs = st.blobs.clone();
    let sid2 = id.clone();
    let mut assets = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut idx = 0usize;
        let mut decoded_bytes = 0usize;
        const MAX_DECODE_BYTES: usize = 8 * 1024 * 1024;
        for (_pid, mid, inline, sha, byte_len, role, created, ptype) in rows {
            let likely_media = matches!(
                ptype.as_str(),
                "file" | "image" | "video" | "audio" | "document" | "tool" | "tool-result"
            ) || inline
                .as_deref()
                .is_some_and(|t| t.contains("mime") || t.contains("filename"));
            if !likely_media && sha.is_none() {
                idx += 1;
                continue;
            }
            let text: Option<String> = match inline {
                Some(t) => {
                    if decoded_bytes.saturating_add(t.len()) > MAX_DECODE_BYTES {
                        None
                    } else {
                        decoded_bytes += t.len();
                        Some(t)
                    }
                }
                None => match &sha {
                    Some(s) => {
                        let len = byte_len.max(0) as usize;
                        if decoded_bytes.saturating_add(len) > MAX_DECODE_BYTES {
                            None
                        } else {
                            let got = blobs.get(s, len as u64).ok();
                            if let Some(b) = &got {
                                decoded_bytes += b.len();
                            }
                            got.map(|b| String::from_utf8_lossy(&b).into_owned())
                        }
                    }
                    None => None,
                },
            };
            let Some(text) = text else {
                idx += 1;
                continue;
            };
            let Ok(part) = serde_json::from_str::<Value>(&text) else {
                idx += 1;
                continue;
            };
            if let Some(info) = asset_info(&sid2, &mid, &role, idx, &part, created) {
                out.push(info);
            }
            idx += 1;
        }
        out
    })
    .await
    .map_err(|e| internal(anyhow::anyhow!("asset worker: {e}")))?;
    if !type_filter_clone.is_empty() {
        assets.retain(|a| {
            let ty = a["type"].as_str().unwrap_or("");
            type_filter_clone.iter().any(|t| t == ty)
        });
    }
    if let Some(s) = &source_filter_clone {
        assets.retain(|a| a["source"].as_str() == Some(s.as_str()));
    }
    if let Some(m) = &message_filter_clone {
        assets.retain(|a| a["messageID"].as_str() == Some(m.as_str()));
    }
    if order == "desc" {
        assets.reverse();
    }
    if distinct {
        let mut seen = std::collections::HashSet::new();
        assets.retain(|a| seen.insert(a["key"].as_str().unwrap_or("").to_string()));
    }
    let counts = if want_counts {
        let mut image = 0;
        let mut video = 0;
        let mut audio = 0;
        let mut document = 0;
        for a in &assets {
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
    let total = assets.len();
    let page: Vec<Value> = assets
        .into_iter()
        .skip(start)
        .take(limit as usize)
        .collect();
    let next = if start.saturating_add(page.len()) < total {
        json!(format!("0.{}", start.saturating_add(page.len())))
    } else {
        Value::Null
    };
    let cursor_out = if next.is_null() {
        json!({})
    } else {
        json!({"next": next})
    };
    Ok(Json(json!({
        "data": page,
        "cursor": cursor_out,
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

fn context_counts(db: &std::path::Path, sid: &str) -> anyhow::Result<(i64, i64, i64)> {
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
    let through_seq: i64 = r
        .query_row(
            "SELECT COALESCE(max(seq), 0) FROM msg WHERE session_id = ?1",
            [sid],
            |x| x.get(0),
        )
        .unwrap_or(0);
    Ok((steps, compactions, through_seq))
}

fn bool_query(q: &HashMap<String, String>, name: &str) -> Result<Option<bool>, HttpError> {
    match q.get(name) {
        None => Ok(None),
        Some(v) if v == "true" => Ok(Some(true)),
        Some(v) if v == "false" => Ok(Some(false)),
        Some(_) => Err(bad_query(&format!(
            "Expected \"true\" | \"false\"\n  at [\"{name}\"]"
        ))),
    }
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
    // Declared params validated even though the projection does not use the
    // top-items/text flags (D-CONTEXT-USAGE-PROJECTION).
    if let Some(raw) = q.get("topItems") {
        let n: i64 = raw
            .parse()
            .map_err(|_| bad_query("Expected an integer\n  at [\"topItems\"]"))?;
        if n < 1 {
            return Err(bad_query(
                "Expected a value greater than or equal to 1\n  at [\"topItems\"]",
            ));
        }
        if n > 50 {
            return Err(bad_query(
                "Expected a value less than or equal to 50\n  at [\"topItems\"]",
            ));
        }
    }
    let _include_text_raw = q.get("includeText");
    let _include_text = bool_query(&q, "includeText")?;
    let sid = id.clone();
    let (row, steps, compactions, through_seq) = blocking(&st, move |db| {
        let row = session_row_basic(db, &sid)?;
        let (steps, compactions, through_seq) = context_counts(db, &sid)?;
        Ok((row, steps, compactions, through_seq))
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
    let model = model_ref_from_stored(row["model"].as_str());
    let mut window = json!({
        "measured": input,
        "limit": 0,
        "lastOutput": output,
        "lastReasoning": reasoning,
    });
    if !model.is_null() {
        window["model"] = model;
    }
    let _ = steps;
    Ok(Json(json!({
        "data": {
            "sessionID": id,
            "throughSeq": through_seq,
            "compacted": compactions > 0,
            "compactionCount": compactions,
            "estimatedTotal": estimated,
            "window": window,
            "cache": {
                "last": {"input": input, "cacheRead": cache_read, "cacheWrite": cache_write},
                "session": {"input": input, "cacheRead": cache_read, "cacheWrite": cache_write},
                "misses": 0,
            },
            "media": {"count": 0, "bytes": 0},
            "prompt": {"source": "estimated", "system": [], "tools": []},
            "buckets": [],
            "steps": [],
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
    let _include_prompt_raw = q.get("includePrompt");
    let _include_prompt = bool_query(&q, "includePrompt")?;
    let sid = id.clone();
    let (row, through_seq) = blocking(&st, move |db| {
        let row = session_row_basic(db, &sid)?;
        let (_, _, through_seq) = context_counts(db, &sid)?;
        Ok((row, through_seq))
    })
    .await?;
    let Some(row) = row else {
        return Err(session_context_not_found(&id));
    };
    let mut data = json!({
        "sessionID": id,
        "throughSeq": through_seq,
        "source": "estimated",
        "measuredPrompt": row["tokens_input"].as_i64().unwrap_or(0),
        "parts": [],
    });
    let model = model_ref_from_stored(row["model"].as_str());
    if !model.is_null() {
        data["model"] = model;
    }
    Ok(Json(json!({"data": data})))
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
        ensure_session_query(&st, sid).await?;
    }
    let kind_filter = q.get("kind").cloned();
    if let Some(k) = &kind_filter
        && !matches!(
            k.as_str(),
            "shell" | "subagent" | "image" | "video" | "codemode"
        )
    {
        return Err(bad_query("Expected Job.Kind\n  at [\"kind\"]"));
    }
    let status_filter = q.get("status").cloned();
    if let Some(s) = &status_filter
        && !matches!(s.as_str(), "running" | "completed" | "error" | "cancelled")
    {
        return Err(bad_query("Expected Job.Status\n  at [\"status\"]"));
    }
    let descendants = match q.get("descendants") {
        None => false,
        Some(v) if v == "true" => true,
        Some(v) if v == "false" => false,
        Some(_) => {
            return Err(bad_query(
                "Expected \"true\" | \"false\"\n  at [\"descendants\"]",
            ));
        }
    };
    // With descendants=true, jobs owned by child sessions count as belonging
    // to the requested session's tree.
    let allowed_sessions: Option<std::collections::HashSet<String>> = if descendants {
        if let Some(root) = &session {
            let root_id = root.clone();
            let ids = blocking(&st, move |db| {
                let r = ocserve_store::pragma::open_reader(db)?;
                let mut stmt = r.prepare_cached(
                    "WITH RECURSIVE tree(id) AS ( \
                        SELECT id FROM session WHERE parent_id = ?1 \
                        UNION SELECT s.id FROM session s JOIN tree t ON s.parent_id = t.id \
                     ) SELECT id FROM tree",
                )?;
                let out: Vec<Value> = stmt
                    .query_map([&root_id], |x| Ok(json!(x.get::<_, String>(0)?)))?
                    .filter_map(|x| x.ok())
                    .collect();
                Ok(out)
            })
            .await?;
            let mut set = std::collections::HashSet::new();
            set.insert(root.clone());
            for v in ids {
                if let Some(s) = v.as_str() {
                    set.insert(s.to_string());
                }
            }
            Some(set)
        } else {
            None
        }
    } else {
        None
    };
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
        if let Some(set) = &allowed_sessions {
            if !set.contains(&sid) {
                continue;
            }
        } else if let Some(want) = &session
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
    // Subagent child sessions: parent_id set. `descendants=true` follows the
    // parent chain under the requested session; otherwise direct children.
    if kind_filter.is_none_or(|k| k == "subagent") {
        let session_filter = session.clone();
        let rows = blocking(&st, move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            let mut out: Vec<Value> = Vec::new();
            if let (Some(root), true) = (&session_filter, descendants) {
                let mut stmt = r.prepare_cached(
                    "WITH RECURSIVE tree(id) AS ( \
                        SELECT id FROM session WHERE parent_id = ?1 \
                        UNION SELECT s.id FROM session s JOIN tree t ON s.parent_id = t.id \
                     ) SELECT s.id, s.parent_id, s.agent, s.title, s.time_created, s.time_updated \
                       FROM session s JOIN tree t ON t.id = s.id ORDER BY s.time_created",
                )?;
                for x in stmt
                    .query_map([root], |x| {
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
                {
                    out.push(x);
                }
            } else {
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
                for x in stmt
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
                {
                    out.push(x);
                }
            }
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
            if let Some(set) = &allowed_sessions {
                // The subagent's owning session is the parent row itself.
                if !set.contains(&parent) && !set.contains(r["id"].as_str().unwrap_or("")) {
                    continue;
                }
            } else if let Some(want) = &session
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
    if id.starts_with("ses") && session_exists_async(&st, &id).await? {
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
    // A known server still needs a real session to attribute the call.
    if !session_exists_async(&st, sid).await? {
        return Err(session_not_found(sid));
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
    // Probed order: the feature gate answers before session/server lookup.
    if !flag(&st, "mcp_apps") {
        return Err(mcp_apps_disabled());
    }
    if !session_exists_async(&st, sid).await? {
        return Err(session_not_found(sid));
    }
    let known = st.mcp.get().map(|h| h.known(&server)).unwrap_or(false);
    if !known {
        return Err(mcp_server_not_found(&server));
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
    if !model.is_object() {
        return Err(bad_request("Expected object\n  at [\"model\"]"));
    }
    let id = match model.get("id") {
        None => return Err(bad_request("Missing key\n  at [\"model\"][\"id\"]")),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Err(bad_request("Expected string\n  at [\"model\"][\"id\"]"));
        }
    };
    let pid = match model.get("providerID") {
        None => {
            return Err(bad_request("Missing key\n  at [\"model\"][\"providerID\"]"));
        }
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Err(bad_request(
                "Expected string\n  at [\"model\"][\"providerID\"]",
            ));
        }
    };
    Ok((pid, id))
}

fn validate_media_input(capability: &str, body: &Value) -> Result<(), HttpError> {
    fn bad(path: &str, expected: &str) -> HttpError {
        bad_request(&format!("{expected}\n  at [\"{path}\"]"))
    }
    let str_field = |key: &str, required: bool| -> Result<Option<String>, HttpError> {
        match body.get(key) {
            None if required => Err(bad(key, "Missing key")),
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(bad(key, "Expected string")),
        }
    };
    match capability {
        "speech" => {
            let text = str_field("text", true)?.unwrap_or_default();
            if text.is_empty() {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"text\"]",
                ));
            }
            for k in ["voice", "format", "language", "instructions"] {
                let _ = str_field(k, false)?;
            }
            if let Some(v) = body.get("speed") {
                let n = v.as_f64().ok_or_else(|| bad("speed", "Expected number"))?;
                if n <= 0.0 {
                    return Err(bad_request(
                        "Expected a value greater than 0\n  at [\"speed\"]",
                    ));
                }
            }
        }
        "transcription" => {
            let Some(audio) = body.get("audio") else {
                return Err(bad("audio", "Missing key"));
            };
            if !audio.is_object() {
                return Err(bad("audio", "Expected object"));
            }
            let re = "Expected a string matching the RegExp ^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$";
            match audio.get("data") {
                None => {
                    return Err(bad_request("Missing key\n  at [\"audio\"][\"data\"]"));
                }
                Some(Value::String(d)) => {
                    use base64::Engine as _;
                    if base64::engine::general_purpose::STANDARD.decode(d).is_err() {
                        return Err(bad_request(&format!("{re}\n  at [\"audio\"][\"data\"]")));
                    }
                }
                Some(_) => {
                    return Err(bad_request(&format!("{re}\n  at [\"audio\"][\"data\"]")));
                }
            }
            match audio.get("mime") {
                None => {
                    return Err(bad_request("Missing key\n  at [\"audio\"][\"mime\"]"));
                }
                Some(Value::String(_)) => {}
                Some(_) => {
                    return Err(bad_request("Expected string\n  at [\"audio\"][\"mime\"]"));
                }
            }
            if let Some(v) = audio.get("name")
                && !v.is_string()
            {
                return Err(bad("audio.name", "Expected string"));
            }
            for k in ["language", "prompt"] {
                let _ = str_field(k, false)?;
            }
            if let Some(t) = body.get("timestamps") {
                match t.as_str() {
                    Some("segment") | Some("word") => {}
                    _ => {
                        return Err(bad("timestamps", "Expected \"segment\" | \"word\""));
                    }
                }
            }
        }
        "video" => {
            let prompt = str_field("prompt", true)?.unwrap_or_default();
            if prompt.is_empty() {
                return Err(bad_request(
                    "Expected a value with a length of at least 1\n  at [\"prompt\"]",
                ));
            }
            if let Some(d) = body.get("duration") {
                let n = d
                    .as_f64()
                    .ok_or_else(|| bad("duration", "Expected number"))?;
                if n.fract() != 0.0 {
                    return Err(bad("duration", "Expected an integer"));
                }
                if n <= 0.0 {
                    return Err(bad_request(
                        "Expected a value greater than 0\n  at [\"duration\"]",
                    ));
                }
            }
            if let Some(start) = body.get("start") {
                validate_gen_file(start, "start")?;
            }
            if let Some(end) = body.get("end") {
                validate_gen_file(end, "end")?;
            }
            if let Some(refs) = body.get("references") {
                let Some(arr) = refs.as_array() else {
                    return Err(bad("references", "Expected array"));
                };
                for (i, r) in arr.iter().enumerate() {
                    validate_gen_file(r, &format!("references[{i}]"))?;
                }
            }
            if let Some(a) = body.get("aspect") {
                let ok = match a.as_str() {
                    Some("auto") => true,
                    Some(s) => s
                        .split_once(':')
                        .is_some_and(|(x, y)| x.parse::<f64>().is_ok() && y.parse::<f64>().is_ok()),
                    None => false,
                };
                if !ok {
                    return Err(bad_request(
                        "Expected a string matching template literal parts\n  at [\"aspect\"]",
                    ));
                }
            }
            if let Some(r) = body.get("resolution")
                && r.as_str().is_none()
            {
                return Err(bad("resolution", "Expected string"));
            }
            if let Some(s) = body.get("sound")
                && !s.is_boolean()
            {
                return Err(bad("sound", "Expected boolean"));
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_gen_file(v: &Value, key: &str) -> Result<(), HttpError> {
    let at = path_suffix(key);
    if !v.is_object() {
        return Err(bad_request(&format!("Expected Generate.File\n  at {at}")));
    }
    let re = "Expected a string matching the RegExp ^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$";
    match v.get("data") {
        None => {
            return Err(bad_request(&format!("Missing key\n  at {at}[\"data\"]")));
        }
        Some(Value::String(d)) => {
            use base64::Engine as _;
            if base64::engine::general_purpose::STANDARD.decode(d).is_err() {
                return Err(bad_request(&format!("{re}\n  at {at}[\"data\"]")));
            }
        }
        Some(_) => {
            return Err(bad_request(&format!("{re}\n  at {at}[\"data\"]")));
        }
    }
    match v.get("mime") {
        None => {
            return Err(bad_request(&format!("Missing key\n  at {at}[\"mime\"]")));
        }
        Some(Value::String(_)) => {}
        Some(_) => {
            return Err(bad_request(&format!(
                "Expected string\n  at {at}[\"mime\"]"
            )));
        }
    }
    Ok(())
}

fn path_suffix(key: &str) -> String {
    if let Some((name, rest)) = key.split_once('[')
        && let Some(idx) = rest.strip_suffix(']')
    {
        return format!("[\"{name}\"][{idx}]");
    }
    format!("[\"{key}\"]")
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
    validate_media_input(capability, body)?;
    // Resolve against the registry: unknown provider OR model -> ModelNotFoundError.
    let llm = st.llm.read();
    let known =
        llm.endpoints.contains_key(&pid) && llm.limits.contains_key(&(pid.clone(), mid.clone()));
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

/// `Machine.Name` contract: lower-case letters/digits/hyphens, starts with a
/// letter, 2..=63 chars, and not the reserved `local` name.
fn machine_name_ok(name: &str) -> bool {
    let len = name.len();
    if !(2..=63).contains(&len) || name == "local" {
        return false;
    }
    let b = name.as_bytes();
    b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn machine_name_invalid(name: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({
            "message": format!(
                "\"{name}\" is not a machine name. Use lowercase letters, digits and hyphens, starting with a letter, 2 to 63 characters, and not \"local\"."
            ),
            "kind": "invalid_name",
            "field": "name"
        }),
    }
}

fn machine_path_ok(raw: &str) -> bool {
    let Some((name, rest)) = raw.split_once(':') else {
        return false;
    };
    machine_name_ok(name) && (rest.starts_with('/') || rest.starts_with("~/"))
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
    if !body.is_object() {
        return Err(bad_request("Expected Machine.CreateInput\n  at [\"body\"]"));
    }
    let Some(name) = body.get("name") else {
        return Err(bad_request("Missing key\n  at [\"name\"]"));
    };
    let Some(name) = name.as_str() else {
        return Err(bad_request("Expected string\n  at [\"name\"]"));
    };
    if !machine_name_ok(name) {
        return Err(machine_name_invalid(name));
    }
    let Some(reach) = body.get("reach") else {
        return Err(bad_request("Missing key\n  at [\"reach\"]"));
    };
    let Some(reach) = reach.as_array() else {
        return Err(bad_request("Expected array\n  at [\"reach\"]"));
    };
    for r in reach {
        let Some(ty) = r.get("type").and_then(|v| v.as_str()) else {
            return Err(bad_request("Missing key\n  at [\"reach\"][0][\"type\"]"));
        };
        if ty != "url" {
            return Err(bad_request(
                "Expected \"url\"\n  at [\"reach\"][0][\"type\"]",
            ));
        }
        if !matches!(r.get("url"), Some(Value::String(_))) {
            return Err(bad_request("Expected string\n  at [\"reach\"][0][\"url\"]"));
        }
    }
    let replace = match body.get("replace") {
        None => false,
        Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(bad_request("Expected boolean | null\n  at [\"replace\"]"));
        }
    };
    let _ = replace;
    // The reference replaces the registry entry on every create (probed:
    // duplicate name with replace false answered 200).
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
        "data": {"name": name, "join": join, "expires": expires, "reach": reach_out}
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
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !flag(&st, "machines") {
        return Err(machine_disabled());
    }
    // Payload schema decodes before the registry lookup (probed 2.6.3:
    // unknown machine + invalid mode answered the mode error, not 404).
    if !body.is_object() {
        return Err(bad_request(
            "Expected Machine.UpdatePayload\n  at [\"body\"]",
        ));
    }
    if let Some(version) = body.get("version")
        && !version.is_string()
    {
        return Err(bad_request("Expected string\n  at [\"version\"]"));
    }
    if let Some(mode) = body.get("mode") {
        match mode.as_str() {
            Some("drain") | Some("force") => {}
            Some(_) => {
                return Err(bad_request("Expected Machine.UpdateMode\n  at [\"mode\"]"));
            }
            None => {
                return Err(bad_request("Expected Machine.UpdateMode\n  at [\"mode\"]"));
            }
        }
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
    // A supplied ticket is validated before the registry lookup; an absent
    // one is allowed for an authenticated caller (probed 2.6.3).
    if let Some(ticket) = q.get("ticket") {
        let now = now_ms();
        let ok = issued_ticket_valid(ticket, raw, now);
        if !ok {
            return Err(HttpError::TaggedData {
                status: StatusCode::UNAUTHORIZED,
                tag: "UnauthorizedError",
                fields: json!({"message": "File ticket is invalid, expired or for another path"}),
            });
        }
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

// Issued file tickets: bounded in-memory map ticket -> (path, expires_ms).
fn ticket_map() -> &'static parking_lot::Mutex<std::collections::HashMap<String, (String, i64)>> {
    static MAP: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<String, (String, i64)>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()))
}

fn issue_ticket(path: &str, token: &str, expires: i64) {
    let mut m = ticket_map().lock();
    let now = now_ms();
    m.retain(|_, (_, e)| *e > now);
    if m.len() >= 1024
        && let Some(k) = m.keys().next().cloned()
    {
        m.remove(&k);
    }
    m.insert(token.to_string(), (path.to_string(), expires));
}

fn issued_ticket_valid(ticket: &str, path: &str, now: i64) -> bool {
    let m = ticket_map().lock();
    m.get(ticket).is_some_and(|(p, e)| p == path && *e > now)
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
    let expires = now + 60_000;
    let ticket = token.trim_start_matches("tk_").to_string();
    issue_ticket(&raw, &ticket, expires);
    let url = format!(
        "/api/experimental/machine/file/read?path={}&ticket={}",
        url_encode(&raw),
        ticket
    );
    Ok(Json(json!({
        "data": {"url": url, "expires": expires}
    })))
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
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
    let mut v = json!({
        "id": x.get::<_, String>(0)?,
        "name": x.get::<_, String>(1)?,
        "scope": x.get::<_, String>(2)?,
        "timeCreated": x.get::<_, i64>(4)?,
        "timeUpdated": x.get::<_, i64>(5)?,
    });
    if let Some(p) = x.get::<_, Option<String>>(3)? {
        v["projectID"] = json!(p);
    }
    Ok(v)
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
    let scope = match q.get("scope") {
        None => None,
        Some(v) if v == "global" || v == "project" => Some(v.clone()),
        Some(_) => {
            return Err(bad_query("Expected EnvSecret.Scope\n  at [\"scope\"]"));
        }
    };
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
        // projectID includes the project's secrets alongside globals unless
        // scope narrows the answer (probed list with projectID returned both).
        if let Some(p) = &project
            && scope.as_deref() != Some("global")
        {
            params.push(p.clone());
            let i = params.len();
            sql.push_str(&format!(
                " AND (scope = 'global' OR (scope = 'project' AND project_id = ?{i}))"
            ));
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
    if name.len() > 128 {
        return Err(bad_request(
            "Expected a value with a length of at most 128\n  at [\"name\"]",
        ));
    }
    if !env_name_ok(name) {
        return Err(bad_request(
            "Expected a string matching the RegExp ^[A-Z_][A-Z0-9_]*$\n  at [\"name\"]",
        ));
    }
    let Some(value) = body.get("value").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"value\"]"));
    };
    if value.is_empty() {
        return Err(bad_request(
            "Expected a value with a length of at least 1\n  at [\"value\"]",
        ));
    }
    if value.len() > 65536 {
        return Err(bad_request(
            "Expected a value with a length of at most 65536\n  at [\"value\"]",
        ));
    }
    let Some(scope) = body.get("scope").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"scope\"]"));
    };
    if scope != "global" && scope != "project" {
        return Err(bad_request("Expected EnvSecret.Scope\n  at [\"scope\"]"));
    }
    let project = match body.get("projectID") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(bad_request("Expected string\n  at [\"projectID\"]"));
        }
    };
    if scope == "global" && project.is_some() {
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": "projectID must be omitted for global secrets",
                "kind": "env_secret_invalid",
                "field": "projectID"
            }),
        });
    }
    if scope == "project" && project.is_none() {
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": "projectID is required for project-scoped secrets",
                "kind": "env_secret_invalid",
                "field": "projectID"
            }),
        });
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
    let mut data = json!({
        "id": id, "name": name, "scope": scope,
        "timeCreated": created, "timeUpdated": now,
    });
    if let Some(p) = &project {
        data["projectID"] = json!(p);
    }
    Ok(Json(json!({"data": data})))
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
    if scope == "global" && project.is_some() {
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": "projectID must be omitted for global secrets",
                "kind": "env_secret_invalid",
                "field": "projectID"
            }),
        });
    }
    if scope == "project" && project.is_none() {
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": "projectID is required for project-scoped secrets",
                "kind": "env_secret_invalid",
                "field": "projectID"
            }),
        });
    }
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
