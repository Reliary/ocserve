//! `experimental.space.*` — single-node durable key/value namespaces speaking
//! the reference's sync/epoch protocol. Every write bumps one space's
//! revision by 1 (per-change); `sync` returns a snapshot when no cursor is
//! given or the cursor's epoch differs, otherwise a delta of retained changes.
//!
//! `D-SPACE-REMOTE`: real-time `subscribe`/`unsubscribe` over an open event
//! stream is refused with the reference's own `stream_not_found` error until
//! a client opens the stream (the durable sync half is real; the streaming
//! push is not registered to SSE ids we do not expose).

use super::*;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;

fn space_name_ok(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn space_bad_name() -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({
            "message": "Expected Space.Name\\n  at [\\\"spaces\\\"][0][\\\"space\\\"]",
            "kind": "Payload"
        }),
    }
}

fn validate_name(s: &str) -> Result<(), HttpError> {
    if space_name_ok(s) {
        Ok(())
    } else {
        Err(space_bad_name())
    }
}

/// POST /api/experimental/space/sync — `{spaces:[{space,cursor?}]}`.
pub async fn space_sync(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let Some(spaces) = body.get("spaces").and_then(|v| v.as_array()) else {
        return Err(bad_request("Missing key\n  at [\"spaces\"]"));
    };
    if spaces.is_empty() || spaces.len() > 100 {
        return Err(bad_request("Expected 1..100 items\n  at [\"spaces\"]"));
    }
    let mut pages = Vec::new();
    for s in spaces {
        let Some(name) = s.get("space").and_then(|v| v.as_str()) else {
            return Err(bad_request("Missing key\n  at [\"spaces\"][0][\"space\"]"));
        };
        validate_name(name)?;
        let cursor = s.get("cursor").and_then(|v| v.as_str());
        let (epoch, rev) = space_head(&st, name).await?;
        let want = cursor
            .and_then(|c| c.rsplit_once('.'))
            .filter(|(e, _)| *e == epoch)
            .and_then(|(_, r)| r.parse::<i64>().ok());
        let name2 = name.to_string();
        let epoch2 = epoch.clone();
        let page = blocking(&st, move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            match want {
                None | Some(0) => {
                    let mut stmt = r.prepare_cached(
                        "SELECT key, value FROM space_entry WHERE space = ?1 ORDER BY key",
                    )?;
                    let entries: Vec<Value> = stmt
                        .query_map([&name2], |x| {
                            Ok(json!({
                                "key": x.get::<_, String>(0)?,
                                "value": x.get::<_, String>(1)?
                            }))
                        })?
                        .filter_map(|x| x.ok())
                        .collect();
                    Ok(vec![json!({
                        "type": "snapshot", "space": name2, "epoch": epoch2,
                        "revision": rev, "entries": entries,
                        "cursor": format!("{epoch2}.{rev}")
                    })])
                }
                Some(since) => {
                    let mut stmt = r.prepare_cached(
                        "SELECT key, value, revision FROM space_change \
                          WHERE space = ?1 AND revision > ?2 ORDER BY revision, key",
                    )?;
                    let rows: Vec<(String, Option<String>, i64)> = stmt
                        .query_map(rusqlite::params![name2, since], |x| {
                            Ok((x.get(0)?, x.get(1)?, x.get(2)?))
                        })?
                        .filter_map(|x| x.ok())
                        .collect();
                    let mut entries = Vec::new();
                    let mut deleted = Vec::new();
                    for (k, v, _rv) in rows {
                        match v {
                            Some(val) => entries.push(json!({"key": k, "value": val})),
                            None => deleted.push(json!(k)),
                        }
                    }
                    Ok(vec![json!({
                        "type": "delta", "space": name2, "epoch": epoch2,
                        "revision": rev, "entries": entries,
                        "cursor": format!("{epoch2}.{rev}"), "deleted": deleted
                    })])
                }
            }
        })
        .await?;
        pages.extend(page);
    }
    Ok(Json(json!({"pages": pages})))
}

/// Current `(epoch, revision)` for a space, creating the epoch on first use.
async fn space_head(st: &Arc<AppState>, space: &str) -> Result<(String, i64), HttpError> {
    let name = space.to_string();
    let cur = blocking(st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let row: Option<(String, i64)> = r
            .query_row(
                "SELECT epoch, revision FROM space WHERE name = ?1",
                [&name],
                |x| Ok((x.get(0)?, x.get(1)?)),
            )
            .ok();
        Ok(vec![row.map_or(
            Value::Null,
            |(e, rv)| json!({"epoch": e, "revision": rv}),
        )])
    })
    .await?
    .into_iter()
    .next()
    .unwrap_or(Value::Null);
    if cur.is_null() {
        Ok((ocserve_core::ids::uuid_v4(), 0))
    } else {
        Ok((
            cur["epoch"].as_str().unwrap_or("").to_string(),
            cur["revision"].as_i64().unwrap_or(0),
        ))
    }
}

/// POST /api/experimental/space/write — `{changes:[{space,key,value|null}]}`.
/// Probed 2.6.3: every CHANGE bumps its space's revision by one (3 changes
/// in one request -> revision +3), each carrying its own change row for
/// delta replay.
pub async fn space_write(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let Some(changes) = body.get("changes").and_then(|v| v.as_array()) else {
        return Err(bad_request("Missing key\n  at [\"changes\"]"));
    };
    if changes.is_empty() || changes.len() > 1024 {
        return Err(bad_request("Expected 1..1024 items\n  at [\"changes\"]"));
    }
    let mut normalized: Vec<(String, String, Option<String>)> = Vec::new();
    for c in changes {
        let Some(space) = c.get("space").and_then(|v| v.as_str()) else {
            return Err(bad_request("Missing key\n  at [\"changes\"][0][\"space\"]"));
        };
        validate_name(space)?;
        let Some(key) = c
            .get("key")
            .and_then(|v| v.as_str())
            .filter(|k| !k.is_empty() && k.len() <= 1024)
        else {
            return Err(bad_request(
                "Expected Space.Key\n  at [\"changes\"][0][\"key\"]",
            ));
        };
        let value = match c.get("value") {
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => {
                return Err(bad_request(
                    "Expected string or null\n  at [\"changes\"][0][\"value\"]",
                ));
            }
        };
        normalized.push((space.to_string(), key.to_string(), value));
    }
    let now = now_ms();
    let (ops, heads) = blocking(&st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let mut touched: Vec<String> = Vec::new();
        for (s, _, _) in &normalized {
            if !touched.contains(s) {
                touched.push(s.clone());
            }
        }
        let mut heads: Vec<(String, String, i64)> = Vec::new();
        for s in &touched {
            let cur = r
                .query_row(
                    "SELECT epoch, revision FROM space WHERE name = ?1",
                    [s],
                    |x| Ok((x.get::<_, String>(0)?, x.get::<_, i64>(1)?)),
                )
                .ok();
            heads.push(match cur {
                Some((e, rv)) => (s.clone(), e, rv),
                None => (s.clone(), ocserve_core::ids::uuid_v4(), 0),
            });
        }
        drop(r);
        let mut ops: Vec<ocserve_store::writer::WriteOp> = Vec::new();
        // Parent `space` rows first: `space_entry`/`space_change` carry a
        // foreign key to `space(name)`, so a first write into a new space
        // must create its parent in the same batch before the children.
        let mut seen_parents: Vec<String> = Vec::new();
        for (s, e, rv) in &heads {
            if seen_parents.contains(s) {
                continue;
            }
            seen_parents.push(s.clone());
            // `INSERT OR REPLACE` on the parent would DELETE+INSERT and trip
            // the children's ON DELETE CASCADE (wiping entries written later
            // in this same batch). A plain insert seeds the FK target.
            ops.push(ocserve_store::writer::WriteOp::Sql {
                sql: "INSERT OR IGNORE INTO space (name, epoch, revision, time_updated) \
                      VALUES (?1, ?2, 0, ?4)"
                    .into(),
                params: vec![json!(s), json!(e), json!(rv), json!(now)],
            });
        }
        for (s, k, v) in &normalized {
            let h = heads.iter_mut().find(|(n, _, _)| n == s).expect("touched");
            h.2 += 1;
            let rev = h.2;
            ops.push(ocserve_store::writer::WriteOp::Sql {
                sql: "INSERT OR REPLACE INTO space_change (space, revision, key, value) \
                      VALUES (?1, ?2, ?3, ?4)"
                    .into(),
                params: vec![
                    json!(s),
                    json!(rev),
                    json!(k),
                    v.clone().map_or(Value::Null, Value::String),
                ],
            });
            match v {
                Some(val) => ops.push(ocserve_store::writer::WriteOp::Sql {
                    sql: "INSERT OR REPLACE INTO space_entry (space, key, value, revision) \
                          VALUES (?1, ?2, ?3, ?4)"
                        .into(),
                    params: vec![json!(s), json!(k), json!(val), json!(rev)],
                }),
                None => ops.push(ocserve_store::writer::WriteOp::Sql {
                    sql: "DELETE FROM space_entry WHERE space = ?1 AND key = ?2".into(),
                    params: vec![json!(s), json!(k)],
                }),
            }
        }
        // Update the parent revision to the final per-space value after all
        // changes (the early insert established FK order; this keeps the head
        // row equal to the last change revision).
        for (s, e, rv) in &heads {
            ops.push(ocserve_store::writer::WriteOp::Sql {
                sql: "INSERT INTO space (name, epoch, revision, time_updated) \
                      VALUES (?1, ?2, ?3, ?4) \
                      ON CONFLICT(name) DO UPDATE SET epoch = excluded.epoch, \
                      revision = excluded.revision, time_updated = excluded.time_updated"
                    .into(),
                params: vec![json!(s), json!(e), json!(rv), json!(now)],
            });
        }
        Ok((ops, heads))
    })
    .await?;
    write_ops(&st, ops).await?;
    let data: Vec<Value> = heads
        .into_iter()
        .map(|(s, e, r)| json!({"space": s, "revision": r, "cursor": format!("{e}.{r}")}))
        .collect();
    Ok(Json(json!({"spaces": data})))
}

/// POST /api/experimental/space/reset — clear every space (204).
pub async fn space_reset(State(st): State<Arc<AppState>>) -> Result<StatusCode, HttpError> {
    write_ops(
        &st,
        vec![
            ocserve_store::writer::WriteOp::Sql {
                sql: "DELETE FROM space_entry".into(),
                params: vec![],
            },
            ocserve_store::writer::WriteOp::Sql {
                sql: "DELETE FROM space_change".into(),
                params: vec![],
            },
            ocserve_store::writer::WriteOp::Sql {
                sql: "DELETE FROM space".into(),
                params: vec![],
            },
        ],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn stream_not_found() -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({
            "message": "No open event stream has this ID",
            "kind": "stream_not_found",
            "field": "stream"
        }),
    }
}

/// POST /api/experimental/space/subscribe — the reference only subscribes an
/// OPEN SSE stream id; ocserve does not expose an open-stream registry here,
/// so this is its `stream_not_found` refusal (D-SPACE-REMOTE).
pub async fn space_subscribe(Json(body): Json<Value>) -> Result<StatusCode, HttpError> {
    let Some(stream) = body.get("stream").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"stream\"]"));
    };
    let Some(spaces) = body.get("spaces").and_then(|v| v.as_array()) else {
        return Err(bad_request("Missing key\n  at [\"spaces\"]"));
    };
    if spaces.is_empty() || spaces.len() > 100 {
        return Err(bad_request("Expected 1..100 items\n  at [\"spaces\"]"));
    }
    for s in spaces {
        let Some(name) = s.get("space").and_then(|v| v.as_str()) else {
            return Err(bad_request("Missing key\n  at [\"spaces\"][0][\"space\"]"));
        };
        validate_name(name)?;
    }
    let _ = stream;
    Err(stream_not_found())
}

/// POST /api/experimental/space/unsubscribe.
pub async fn space_unsubscribe(Json(body): Json<Value>) -> Result<StatusCode, HttpError> {
    let Some(stream) = body.get("stream").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"stream\"]"));
    };
    let Some(spaces) = body.get("spaces").and_then(|v| v.as_array()) else {
        return Err(bad_request("Missing key\n  at [\"spaces\"]"));
    };
    if spaces.is_empty() || spaces.len() > 100 {
        return Err(bad_request("Expected 1..100 items\n  at [\"spaces\"]"));
    }
    for s in spaces {
        let Some(name) = s.as_str() else {
            return Err(bad_request("Expected Space.Name\n  at [\"spaces\"][0]"));
        };
        validate_name(name)?;
    }
    let _ = stream;
    Err(stream_not_found())
}
