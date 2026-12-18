//! `experimental.blob.*` — content-addressed media store with typed metadata.
//! The bytes live in the shared `BlobStore`; `blob_meta` holds the API row.

use super::*;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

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
        ensure_session(&st, sid)?;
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
    let bytes = body.to_vec();
    let len = bytes.len();
    let blobs = st.blobs.clone();
    let (sha, _, chunks) = tokio::task::spawn_blocking(move || blobs.put(&bytes))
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

/// GET /api/experimental/blob?sessionID=&mime=&limit=&cursor= → paged list.
pub async fn blob_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let session = q.get("sessionID").cloned();
    if let Some(sid) = &session
        && !sid.starts_with("ses")
    {
        return Err(bad_query(
            "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
        ));
    }
    let mime = q.get("mime").cloned();
    let limit: i64 = match q.get("limit") {
        None => 100,
        Some(raw) => {
            let n: f64 = raw.parse().map_err(|_| {
                bad_query(&format!("Expected an integer, got {raw}\n  at [\"limit\"]"))
            })?;
            if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
                return Err(bad_query(&format!(
                    "Expected an integer, got {raw}\n  at [\"limit\"]"
                )));
            }
            (n as i64).clamp(1, 200)
        }
    };
    let cursor = q.get("cursor").cloned();
    let rows = blocking(&st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let mut sql = format!("SELECT {BLOB_COLS} FROM blob_meta WHERE deleted_at IS NULL");
        let mut params: Vec<String> = Vec::new();
        if let Some(s) = &session {
            params.push(s.clone());
            sql.push_str(&format!(" AND session_id = ?{}", params.len()));
        }
        if let Some(m) = &mime {
            params.push(format!("{m}%"));
            sql.push_str(&format!(" AND mime LIKE ?{}", params.len()));
        }
        if let Some(c) = &cursor {
            params.push(c.clone());
            sql.push_str(&format!(
                " AND time_created < CAST(?{} AS INTEGER)",
                params.len()
            ));
        }
        sql.push_str(&format!(
            " ORDER BY time_created DESC, id DESC LIMIT {}",
            limit + 1
        ));
        let mut stmt = r.prepare_cached(&sql)?;
        let p = rusqlite::params_from_iter(params.iter());
        let out: Vec<Value> = stmt
            .query_map(p, blob_row)?
            .filter_map(|x| x.ok())
            .collect();
        Ok(out)
    })
    .await?;
    let has_more = rows.len() as i64 > limit;
    let page: Vec<Value> = rows.into_iter().take(limit as usize).collect();
    let next = if has_more {
        page.last()
            .map(|r| json!(r["time_created"].as_i64().unwrap_or(0)))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    Ok(Json(json!({
        "data": page.iter().map(blob_info).collect::<Vec<_>>(),
        "cursor": {"previous": Value::Null, "next": next},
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
    let Some(row) = load_blob(&st, &id).await? else {
        return Err(blob_not_found(&id));
    };
    let name = match body.get("name") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(bad_request("Expected string | null, at [\"name\"]")),
        None => row["name"].as_str().map(str::to_string),
    };
    let metadata = match body.get("metadata") {
        Some(Value::Null) => None,
        Some(v) if v.is_object() => Some(v.clone()),
        Some(_) => return Err(bad_request("Expected an object or null, at [\"metadata\"]")),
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

/// DELETE /api/experimental/blob/{blobID} — tombstone the metadata row.
pub async fn blob_delete(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    if !blob_id_ok(&id) {
        return Err(blob_bad_id(&id));
    }
    if load_blob(&st, &id).await?.is_none() {
        return Err(blob_not_found(&id));
    }
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "UPDATE blob_meta SET deleted_at = ?1 WHERE id = ?2".into(),
            params: vec![json!(now_ms()), json!(id)],
        }],
    )
    .await?;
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
        ],
        bytes,
    )
        .into_response())
}
