//! `experimental.blob.*` — content-addressed media store with typed metadata.
//! The bytes live in the shared `BlobStore`; `blob_meta` holds the API row.

use super::*;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

/// Bound concurrent 64 MiB blob uploads to 4 in-flight requests. Applied as
/// a router-level middleware (the same pattern as `cors_gate`/`v2_gate`) so
/// the permit is held across body extraction, not just after the body is
/// already in memory. Other routes/methods pass straight through.
pub async fn upload_gate(
    State(_st): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if req.method() != axum::http::Method::POST || req.uri().path() != "/api/experimental/blob" {
        return next.run(req).await;
    }
    static GATE: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    let gate = GATE.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4)));
    let Ok(_permit) = gate.acquire().await else {
        return HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": "too many concurrent blob uploads"}),
        }
        .into_response();
    };
    next.run(req).await
}
use axum::response::IntoResponse as _;

fn blob_not_found(id: &str) -> HttpError {
    not_found_tag(
        "BlobNotFoundError",
        json!({"blobID": id, "message": format!("Blob not found: {id}")}),
    )
}

fn blob_bad_id(_id: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({
            "message": "Expected a string matching the RegExp ^blob_[0-9a-f]{12}[0-9A-Za-z]{14}$\n  at [\"blobID\"]",
            "kind": "Params"
        }),
    }
}

/// `blob_` + 12 lowercase hex + 14 base62.
pub(crate) fn blob_id_ok(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("blob_") else {
        return false;
    };
    if rest.len() != 26 {
        return false;
    }
    let b = rest.as_bytes();
    if !b[..12]
        .iter()
        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
    {
        return false;
    }
    b[12..].iter().all(|c| c.is_ascii_alphanumeric())
}

fn blob_type_for(mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        "image"
    } else if mime.starts_with("video/") {
        "video"
    } else if mime.starts_with("audio/") {
        "audio"
    } else {
        "file"
    }
}

fn blob_row(x: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": x.get::<_, String>(0)?,
        "sha": x.get::<_, String>(1)?,
        "session_id": x.get::<_, Option<String>>(2)?,
        "mime": x.get::<_, String>(3)?,
        "bytes": x.get::<_, i64>(4)?,
        "name": x.get::<_, Option<String>>(5)?,
        "metadata": json_col(x, 6)?,
        "time_created": x.get::<_, i64>(7)?,
        "time_updated": x.get::<_, i64>(8)?,
    }))
}

const BLOB_COLS: &str =
    "id, sha, session_id, mime, bytes, name, metadata, time_created, time_updated";

pub(crate) fn blob_info(row: &Value) -> Value {
    let mime = row["mime"].as_str().unwrap_or("application/octet-stream");
    let mut out = json!({
        "type": blob_type_for(mime),
        "id": row["id"],
        "mime": mime,
        "bytes": row["bytes"],
        "time": {"created": row["time_created"], "updated": row["time_updated"]},
    });
    let o = out.as_object_mut().expect("object");
    for (src, dst) in [
        ("session_id", "sessionID"),
        ("name", "name"),
        ("metadata", "metadata"),
    ] {
        let v = &row[src];
        if !v.is_null() {
            o.insert(dst.to_string(), v.clone());
        }
    }
    out
}

async fn load_blob(st: &Arc<AppState>, id: &str) -> Result<Option<Value>, HttpError> {
    let id = id.to_string();
    let rows = blocking(st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let sql = format!("SELECT {BLOB_COLS} FROM blob_meta WHERE id = ?1 AND deleted_at IS NULL");
        let mut stmt = r.prepare_cached(&sql)?;
        let out: Vec<Value> = stmt
            .query_map([&id], blob_row)?
            .filter_map(|x| x.ok())
            .collect();
        Ok(out)
    })
    .await?;
    Ok(rows.into_iter().next())
}

/// POST /api/experimental/blob?name=&sessionID= — store request body bytes
/// (content type from the request header).
pub async fn blob_create(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, HttpError> {
    const MAX: usize = 64 * 1024 * 1024;
    if body.len() > MAX {
        return Err(HttpError::TaggedData {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            tag: "InvalidRequestError",
            fields: json!({"message": "blob exceeds 64 MiB", "kind": "Payload"}),
        });
    }
    let session = q.get("sessionID").cloned();
    if let Some(sid) = &session {
        ensure_session_query(&st, sid).await?;
    }
    let name = q.get("name").cloned();
    let mime = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(';')
                .next()
                .unwrap_or("application/octet-stream")
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let len = body.len();
    let blobs = st.blobs.clone();
    let (sha, _, chunks) = tokio::task::spawn_blocking(move || blobs.put(&body))
        .await
        .map_err(|e| internal(anyhow::anyhow!("blob put worker: {e}")))?
        .map_err(|e| internal(anyhow::anyhow!(e)))?;
    let id = ocserve_core::ids::blob_id();
    let now = now_ms();
    let meta = json!({
        "id": id,
        "sha": sha,
        "session_id": session.clone(),
        "mime": mime,
        "bytes": len as i64,
        "name": name,
        "metadata": Value::Null,
        "time_created": now,
        "time_updated": now,
    });
    write_ops(
        &st,
        vec![
            ocserve_store::writer::WriteOp::Sql {
                sql: "INSERT INTO blob_meta (id, sha, session_id, mime, bytes, name, metadata, \
                      time_created, time_updated, deleted_at) \
                      VALUES (?1,?2,?3,?4,?5,?6,NULL,?7,?8,NULL)"
                    .into(),
                params: vec![
                    json!(meta["id"]),
                    json!(meta["sha"]),
                    meta["session_id"].clone(),
                    json!(meta["mime"]),
                    json!(meta["bytes"]),
                    meta["name"].clone(),
                    json!(now),
                    json!(now),
                ],
            },
            ocserve_store::writer::WriteOp::BlobPut {
                sha: meta["sha"].as_str().unwrap_or("").to_string(),
                byte_len: len as u64,
                chunk_cnt: chunks,
            },
        ],
    )
    .await?;
    Ok(Json(json!({"data": blob_info(&meta)})))
}

/// Decoded reference `Blob.ListCursor`: base64url JSON carrying the filter
/// that produced the page (`sessionID`/`mime` optional) and the anchor.
struct BlobCursor {
    session_id: Option<String>,
    mime: Option<String>,
    time: i64,
    id: String,
    direction: String,
}

fn decode_blob_cursor(raw: &str) -> Option<BlobCursor> {
    let b = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .ok()?;
    let v: Value = serde_json::from_slice(&b).ok()?;
    if !v.is_object() {
        return None;
    }
    // Only the five schema fields are allowed (schema is strict).
    if v.as_object()?.keys().any(|k| {
        !matches!(
            k.as_str(),
            "sessionID" | "mime" | "time" | "id" | "direction"
        )
    }) {
        return None;
    }
    let time = v.get("time")?.as_i64()?;
    let id = v.get("id")?.as_str()?.to_string();
    if !blob_id_ok(&id) {
        return None;
    }
    let direction = v.get("direction")?.as_str()?.to_string();
    if direction != "next" && direction != "previous" {
        return None;
    }
    let session_id = match v.get("sessionID") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.starts_with("ses") => Some(s.clone()),
        Some(_) => return None,
    };
    let mime = match v.get("mime") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return None,
    };
    Some(BlobCursor {
        session_id,
        mime,
        time,
        id,
        direction,
    })
}

fn encode_blob_cursor(
    session_id: Option<&str>,
    mime: Option<&str>,
    time: i64,
    id: &str,
    direction: &str,
) -> String {
    let mut o = serde_json::Map::new();
    if let Some(s) = session_id {
        o.insert("sessionID".into(), json!(s));
    }
    if let Some(m) = mime {
        o.insert("mime".into(), json!(m));
    }
    o.insert("time".into(), json!(time));
    o.insert("id".into(), json!(id));
    o.insert("direction".into(), json!(direction));
    let raw = Value::Object(o).to_string();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw.as_bytes())
}

/// GET /api/experimental/blob?sessionID=&mime=&limit=&cursor= → paged list.
pub async fn blob_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session = q.get("sessionID").cloned();
    let mime = q.get("mime").cloned();
    let limit: i64 = match q.get("limit") {
        None => 50,
        Some(raw) => {
            let n: i64 = raw.parse().map_err(|_| {
                bad_query(&format!("Expected an integer, got {raw}\n  at [\"limit\"]"))
            })?;
            if n <= 0 {
                return Err(bad_query(
                    "Expected a value greater than 0\n  at [\"limit\"]",
                ));
            }
            // The contract only says PositiveInt; keep the response bounded
            // by capping the page size (the reference also tops out at its
            // internal batch budget). No caller needs > 200 per page.
            n.min(500)
        }
    };
    let cursor = match q.get("cursor") {
        Some(raw) => Some(
            decode_blob_cursor(raw).ok_or_else(|| HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidCursorError",
                fields: json!({"message": "Invalid cursor"}),
            })?,
        ),
        None => None,
    };
    // A cursor carries its own filter; direct sessionID/mime are ignored
    // (probed 2.6.3). Without one, a direct session filter must name an
    // existing session.
    let (filter_session, filter_mime) = match &cursor {
        Some(c) => (c.session_id.clone(), c.mime.clone()),
        None => {
            if let Some(sid) = &session {
                if !sid.starts_with("ses") {
                    return Err(bad_query(
                        "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
                    ));
                }
                ensure_session_query(&st, sid).await?;
            }
            (session.clone(), mime.clone())
        }
    };
    let cursor_pos = cursor
        .as_ref()
        .map(|c| (c.time, c.id.clone(), c.direction.clone()));
    let build_cursor = |time: i64, id: &str, direction: &str| {
        encode_blob_cursor(
            filter_session.as_deref(),
            filter_mime.as_deref(),
            time,
            id,
            direction,
        )
    };
    let rows = blocking(&st, {
        let filter_session = filter_session.clone();
        let filter_mime = filter_mime.clone();
        move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            let mut sql = format!("SELECT {BLOB_COLS} FROM blob_meta WHERE deleted_at IS NULL");
            let mut params: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(s) = &filter_session {
                params.push(rusqlite::types::Value::Text(s.clone()));
                sql.push_str(&format!(" AND session_id = ?{}", params.len()));
            }
            if let Some(m) = &filter_mime {
                params.push(rusqlite::types::Value::Text(m.clone()));
                let i = params.len();
                sql.push_str(&format!(" AND substr(mime, 1, length(?{i})) = ?{i}"));
            }
            let (ord, cmp) = match cursor_pos.as_ref().map(|(_, _, d)| d.as_str()) {
                Some("previous") => ("ASC", ">"),
                _ => ("DESC", "<"),
            };
            if let Some((time, id, _)) = &cursor_pos {
                let ti = params.len() + 1;
                let ii = params.len() + 2;
                params.push(rusqlite::types::Value::Integer(*time));
                params.push(rusqlite::types::Value::Text(id.clone()));
                sql.push_str(&format!(
                    " AND (time_created {cmp} ?{ti} OR (time_created = ?{ti} AND id {cmp} ?{ii}))"
                ));
            }
            sql.push_str(&format!(
                " ORDER BY time_created {ord}, id {ord} LIMIT {}",
                limit.saturating_add(1)
            ));
            let mut stmt = r.prepare_cached(&sql)?;
            let p = rusqlite::params_from_iter(params.iter());
            let mut out: Vec<Value> = stmt
                .query_map(p, blob_row)?
                .filter_map(|x| x.ok())
                .collect();
            let has_more = out.len() as i64 > limit;
            if has_more {
                out.truncate(limit as usize);
            }
            Ok(vec![json!({"rows": out, "has_more": has_more})])
        }
    })
    .await?;
    let page_val = rows.into_iter().next().unwrap_or(Value::Null);
    let mut page: Vec<Value> = page_val["rows"].as_array().cloned().unwrap_or_default();
    let has_more = page_val["has_more"].as_bool().unwrap_or(false);
    if cursor.as_ref().map(|c| c.direction.as_str()) == Some("previous") {
        page.reverse();
    }
    // Reference edge semantics: a non-empty page always carries both cursors
    // (even at the first/last page); an empty page carries both nulls.
    let cursor_out = if page.is_empty() {
        json!({"previous": Value::Null, "next": Value::Null})
    } else {
        let first = &page[0];
        let last = &page[page.len() - 1];
        let prev = build_cursor(
            first["time_created"].as_i64().unwrap_or(0),
            first["id"].as_str().unwrap_or(""),
            "previous",
        );
        let next = build_cursor(
            last["time_created"].as_i64().unwrap_or(0),
            last["id"].as_str().unwrap_or(""),
            "next",
        );
        json!({"previous": prev, "next": next})
    };
    let _ = has_more;
    Ok(Json(json!({
        "data": page.iter().map(blob_info).collect::<Vec<_>>(),
        "cursor": cursor_out,
    })))
}

/// GET /api/experimental/blob/{blobID}.
pub async fn blob_get(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    if !blob_id_ok(&id) {
        return Err(blob_bad_id(&id));
    }
    let Some(row) = load_blob(&st, &id).await? else {
        return Err(blob_not_found(&id));
    };
    Ok(Json(json!({"data": blob_info(&row)})))
}

/// PATCH /api/experimental/blob/{blobID} — `{name?, metadata?}`.
pub async fn blob_update(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !blob_id_ok(&id) {
        return Err(blob_bad_id(&id));
    }
    if !body.is_object() {
        return Err(bad_request("Expected an object\n  at [\"body\"]"));
    }
    // Decode the payload before the blob lookup (reference order).
    if let Some(n) = body.get("name")
        && !n.is_null()
        && !n.is_string()
    {
        return Err(bad_request("Expected string | null at [\"name\"]"));
    }
    if let Some(m) = body.get("metadata") {
        if !m.is_null() && !m.is_object() {
            return Err(bad_request(
                "Expected Blob.Metadata | null\n  at [\"metadata\"]",
            ));
        }
        if m.is_object() && m.to_string().len() > 102_400 {
            return Err(HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({"message": "metadata must be at most 102400 bytes as JSON", "field": "metadata"}),
            });
        }
    }
    let Some(row) = load_blob(&st, &id).await? else {
        return Err(blob_not_found(&id));
    };
    let name = match body.get("name") {
        Some(Value::Null) => row["name"].as_str().map(str::to_string),
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(bad_request("Expected string | null at [\"name\"]")),
        None => row["name"].as_str().map(str::to_string),
    };
    let metadata = match body.get("metadata") {
        Some(Value::Null) => None,
        Some(v) if v.is_object() => {
            if v.to_string().len() > 102_400 {
                return Err(HttpError::TaggedData {
                    status: StatusCode::BAD_REQUEST,
                    tag: "InvalidRequestError",
                    fields: json!({"message": "metadata must be at most 102400 bytes as JSON", "field": "metadata"}),
                });
            }
            Some(v.clone())
        }
        Some(_) => {
            return Err(bad_request(
                "Expected Blob.Metadata | null\n  at [\"metadata\"]",
            ));
        }
        None => Some(row["metadata"].clone()).filter(|v| !v.is_null()),
    };
    let meta_txt = metadata.filter(|v| !v.is_null()).map(|v| v.to_string());
    let now = now_ms();
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "UPDATE blob_meta SET name = ?1, metadata = ?2, time_updated = ?3 WHERE id = ?4"
                .into(),
            params: vec![
                name.map_or(Value::Null, Value::String),
                meta_txt.map_or(Value::Null, Value::String),
                json!(now),
                json!(id),
            ],
        }],
    )
    .await?;
    let row = load_blob(&st, &id)
        .await?
        .ok_or_else(|| blob_not_found(&id))?;
    Ok(Json(json!({"data": blob_info(&row)})))
}

/// DELETE /api/experimental/blob/{blobID} — tombstone the metadata row and
/// reclaim the shared content object only when no other live metadata row or
/// message part still references its `sha`.
///
/// Live-row check, tombstone, refcount check and `blob_object` delete are one
/// typed writer transaction (`WriteOp::BlobDelete`); a concurrent identical
/// create can no longer race a check-then-delete. Outcome capture: 0 missing,
/// 1 tombstoned but content still referenced, 2 tombstoned last owner.
pub async fn blob_delete(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    if !blob_id_ok(&id) {
        return Err(blob_bad_id(&id));
    }
    let id2 = id.clone();
    let now = now_ms();
    let writer = st.writer.clone();
    let ack = tokio::task::spawn_blocking(move || {
        writer.write_capture(vec![ocserve_store::writer::WriteOp::BlobDelete {
            id: id2,
            now,
        }])
    })
    .await
    .map_err(|e| internal(anyhow::anyhow!("blob delete worker: {e}")))?
    .map_err(|e| internal(anyhow::anyhow!(e)))?;
    let outcome = ack.captured.last().copied().unwrap_or(0);
    if outcome == 0 {
        return Err(blob_not_found(&id));
    }
    // Do NOT unlink chunk directories from this request path. The
    // `blob_object` row removal is atomic with the tombstone/refcount check,
    // but unlinking files after the transaction could race a concurrent
    // identical-content `BlobStore::put` (which reuses the content-addressed
    // chunk dir before its DB row commits). Orphan chunks without a
    // `blob_object` row are reclaimed by the boot GC sweep, which runs with
    // no concurrent writers.
    let _ = outcome;
    Ok(StatusCode::NO_CONTENT)
}

/// GET /api/experimental/blob/{blobID}/content — raw bytes.
pub async fn blob_content(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, HttpError> {
    use axum::response::IntoResponse;
    if !blob_id_ok(&id) {
        return Err(blob_bad_id(&id));
    }
    let Some(row) = load_blob(&st, &id).await? else {
        return Err(blob_not_found(&id));
    };
    let sha = row["sha"].as_str().unwrap_or("").to_string();
    let len = row["bytes"].as_u64().unwrap_or(0);
    let mime = row["mime"]
        .as_str()
        .unwrap_or("application/octet-stream")
        .to_string();
    let blobs = st.blobs.clone();
    let bytes = tokio::task::spawn_blocking(move || blobs.get(&sha, len))
        .await
        .map_err(|e| internal(anyhow::anyhow!("blob read worker: {e}")))?
        .map_err(|_| blob_not_found(&id))?;
    Ok((
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, mime),
            (axum::http::header::CONTENT_LENGTH, bytes.len().to_string()),
            (
                axum::http::header::CONTENT_DISPOSITION,
                "attachment".to_string(),
            ),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; img-src 'self'; media-src 'self'; sandbox".to_string(),
            ),
            (
                axum::http::header::REFERRER_POLICY,
                "no-referrer".to_string(),
            ),
            (
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                "nosniff".to_string(),
            ),
            (
                axum::http::header::CACHE_CONTROL,
                "private, max-age=31536000, immutable".to_string(),
            ),
            (axum::http::header::ETAG, format!("\"{id}\"")),
        ],
        bytes,
    )
        .into_response())
}
