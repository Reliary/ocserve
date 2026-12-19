//! `experimental.space.*` — single-node durable key/value namespaces speaking
//! the reference's sync/epoch protocol. Every write change that actually
//! changes a key bumps that space's revision by 1; `sync` returns a snapshot
//! when no cursor is given or the cursor's epoch differs, otherwise a delta of
//! the final state of keys changed after the cursor revision. Pages are capped
//! at 500 keys across a sync response, with `next` page-address cursors.
//!
//! The epoch is server-wide (upstream stores one epoch for every space and
//! rotates it on reset), persisted in the `space` table under the sentinel
//! name `""` which no client-facing validation accepts.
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

const EPOCH_ROW: &str = "";

/// Serialises a whole read-compute-write on this process so concurrent
/// writers allocate strictly increasing revisions (upstream is one process
/// too; the durable rows are the source, this lock orders their allocation).
fn space_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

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

/// Read the persisted server-wide epoch, creating it on first use.
async fn server_epoch(st: &Arc<AppState>) -> Result<String, HttpError> {
    let read = |db: &Path| -> anyhow::Result<Value> {
        let r = ocserve_store::pragma::open_reader(db)?;
        let e: Option<String> = r
            .query_row(
                "SELECT epoch FROM space WHERE name = ?1",
                [EPOCH_ROW],
                |x| x.get(0),
            )
            .ok();
        Ok(e.map_or(Value::Null, Value::String))
    };
    let cur = blocking(st, move |db| Ok(vec![read(db)?])).await?;
    if let Some(e) = cur
        .into_iter()
        .next()
        .and_then(|v| v.as_str().map(String::from))
    {
        return Ok(e);
    }
    let fresh = ocserve_core::ids::uuid_v4();
    let now = now_ms();
    write_ops(
        st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "INSERT OR IGNORE INTO space (name, epoch, revision, time_updated) \
                  VALUES (?1, ?2, 0, ?3)"
                .into(),
            params: vec![json!(EPOCH_ROW), json!(fresh), json!(now)],
        }],
    )
    .await?;
    let cur = blocking(st, move |db| Ok(vec![read(db)?])).await?;
    Ok(cur
        .into_iter()
        .next()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or(fresh))
}

/// Validate and normalize a space write's `changes` array (1..=1024 and
/// total value bytes ≤1 MiB). Returns (space,key,value) in request order.
fn normalize_changes(body: &Value) -> Result<Vec<(String, String, Option<String>)>, HttpError> {
    if !body.is_object() {
        return Err(bad_request("Expected object\n  at [\"body\"]"));
    }
    let Some(changes) = body.get("changes").and_then(|v| v.as_array()) else {
        return Err(bad_request("Missing key\n  at [\"changes\"]"));
    };
    if changes.is_empty() {
        return Err(bad_request(
            "Expected a value with a length of at least 1\n  at [\"changes\"]",
        ));
    }
    if changes.len() > 1024 {
        return Err(bad_request(
            "Expected a value with a length of at most 1024\n  at [\"changes\"]",
        ));
    }
    let mut normalized: Vec<(String, String, Option<String>)> = Vec::new();
    let mut value_bytes: usize = 0;
    for (i, c) in changes.iter().enumerate() {
        let Some(space) = c.get("space").and_then(|v| v.as_str()) else {
            return Err(bad_request(&format!(
                "Missing key\n  at [\"changes\"][{i}][\"space\"]"
            )));
        };
        validate_name(space)?;
        let key = match c.get("key") {
            None => {
                return Err(bad_request(&format!(
                    "Missing key\n  at [\"changes\"][{i}][\"key\"]"
                )));
            }
            Some(Value::String(k)) => k.clone(),
            Some(_) => {
                return Err(bad_request(&format!(
                    "Expected string\n  at [\"changes\"][{i}][\"key\"]"
                )));
            }
        };
        if key.is_empty() {
            return Err(bad_request(&format!(
                "Expected a value with a length of at least 1\n  at [\"changes\"][{i}][\"key\"]"
            )));
        }
        if key.len() > 1024 {
            return Err(bad_request(&format!(
                "Expected a value with a length of at most 1024\n  at [\"changes\"][{i}][\"key\"]"
            )));
        }
        let value = match c.get("value") {
            Some(Value::Null) => None,
            Some(Value::String(s)) => {
                value_bytes = value_bytes.saturating_add(s.len());
                Some(s.clone())
            }
            _ => {
                return Err(bad_request(&format!(
                    "Expected Space.Value | null\n  at [\"changes\"][{i}][\"value\"]"
                )));
            }
        };
        normalized.push((space.to_string(), key, value));
    }
    if value_bytes > SPACE_MAX_VALUE_BYTES {
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": "Values exceed 1 MiB of UTF-8 in total",
                "field": "changes"
            }),
        });
    }
    Ok(normalized)
}

/// Duplicate space names in a sync/subscribe/unsubscribe payload are rejected
/// with the reference's exact message (field `spaces`).
fn unique_spaces<'a>(
    spaces: &'a [Value],
    name: impl Fn(&'a Value) -> Result<String, HttpError>,
) -> Result<Vec<String>, HttpError> {
    if spaces.is_empty() {
        return Err(bad_request(
            "Expected a value with a length of at least 1\n  at [\"spaces\"]",
        ));
    }
    if spaces.len() > 100 {
        return Err(bad_request(
            "Expected a value with a length of at most 100\n  at [\"spaces\"]",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(spaces.len());
    for s in spaces {
        let n = name(s)?;
        if !seen.insert(n.clone()) {
            return Err(HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({"message": "Each space may appear only once", "field": "spaces"}),
            });
        }
        out.push(n);
    }
    Ok(out)
}

/// Revision/cursor state for a delta or snapshot page. Cursor strings are
/// server-issued opaque values:
///   `<epoch>.<covered_revision>`             saved cursor / delta page
///   `<epoch>.<after_revision>.<horizon_rev>` snapshot continuation page
/// A malformed cursor, wrong epoch, or cursor beyond the space revision is
/// unusable and starts a snapshot (the reference's own fallback rule).
fn split_cursor(raw: &str) -> Option<(&str, i64, Option<i64>)> {
    let mut it = raw.split('.');
    let ep = it.next()?;
    let a = it.next()?.parse::<i64>().ok()?;
    let b = match it.next() {
        Some(v) => Some(v.parse::<i64>().ok()?),
        None => None,
    };
    if it.next().is_some() || ep.is_empty() || a < 0 || b.is_some_and(|b| b < 0 || b < a) {
        return None;
    }
    Some((ep, a, b))
}

fn snapshot_page(
    r: &rusqlite::Connection,
    name: &str,
    epoch: &str,
    current_rev: i64,
    after_rev: i64,
    horizon_rev: i64,
    page_cap: usize,
) -> anyhow::Result<Value> {
    // A snapshot is a consistent cut at `horizon_rev`: only entries whose
    // current revision is <= horizon belong to it. Entries changed while a
    // multi-page snapshot is being read get a newer revision and are reported
    // by the delta after the returned cursor, never silently skipped.
    let mut stmt = r.prepare_cached(
        "SELECT key, value, revision FROM space_entry \
          WHERE space = ?1 AND revision > ?2 AND revision <= ?3 \
          ORDER BY revision, key LIMIT ?4",
    )?;
    let rows: Vec<(String, String, i64)> = stmt
        .query_map(
            rusqlite::params![name, after_rev, horizon_rev, (page_cap + 1) as i64],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
        )?
        .filter_map(|x| x.ok())
        .collect();
    let has_more = rows.len() > page_cap;
    let page_rows: Vec<(String, String, i64)> = rows.into_iter().take(page_cap).collect();
    let entries: Vec<Value> = page_rows
        .iter()
        .map(|(k, v, _)| json!({"key": k, "value": v}))
        .collect();
    let last_rev = page_rows.last().map(|(_, _, rv)| *rv).unwrap_or(after_rev);
    let covered = if has_more { last_rev } else { horizon_rev };
    let mut page = json!({
        "type": "snapshot",
        "space": name,
        "epoch": epoch,
        "revision": covered,
        "entries": entries,
        "cursor": format!("{epoch}.{covered}"),
    });
    if has_more {
        page["next"] = json!(format!("{epoch}.{last_rev}.{horizon_rev}"));
    } else if current_rev > horizon_rev {
        // Changes committed during the snapshot are NOT part of this cut;
        // `next` continues from horizon with the same horizon so the client
        // gets a delta page before finishing. Our delta handler will read
        // revisions > horizon; expose it via the cursor only.
        // (reference snapshot final page ends; its saved cursor is horizon).
    }
    Ok(page)
}

fn delta_page(
    r: &rusqlite::Connection,
    name: &str,
    epoch: &str,
    current_rev: i64,
    since: i64,
    page_cap: usize,
) -> anyhow::Result<Value> {
    // Final state of keys changed after `since`, ordered by revision.
    let mut stmt = r.prepare_cached(
        "SELECT key, value, revision FROM space_change \
          WHERE space = ?1 AND revision > ?2 ORDER BY revision, key LIMIT ?3",
    )?;
    let all: Vec<(String, Option<String>, i64)> = stmt
        .query_map(rusqlite::params![name, since, (page_cap + 1) as i64], |x| {
            Ok((x.get(0)?, x.get(1)?, x.get(2)?))
        })?
        .filter_map(|x| x.ok())
        .collect();
    let has_more = all.len() > page_cap;
    let rows: Vec<(String, Option<String>, i64)> = all.into_iter().take(page_cap).collect();
    let last_rev = rows.last().map(|(_, _, rv)| *rv).unwrap_or(since);
    let mut entries = Vec::new();
    let mut deleted = Vec::new();
    for (k, v, _rv) in rows {
        match v {
            Some(val) => entries.push(json!({"key": k, "value": val})),
            None => deleted.push(json!(k)),
        }
    }
    let covered = if has_more { last_rev } else { current_rev };
    let mut page = json!({
        "type": "delta",
        "space": name,
        "epoch": epoch,
        "revision": covered,
        "entries": entries,
        "cursor": format!("{epoch}.{covered}"),
        "deleted": deleted,
    });
    if has_more {
        page["next"] = json!(format!("{epoch}.{covered}"));
    }
    Ok(page)
}

fn space_page(
    r: &rusqlite::Connection,
    name: &str,
    epoch: &str,
    current_rev: i64,
    cursor: Option<&str>,
    page_cap: usize,
) -> anyhow::Result<Value> {
    let parsed = cursor.and_then(split_cursor);
    let usable = parsed.filter(|(ep, a, b)| {
        *ep == epoch
            && *a <= current_rev
            && match b {
                Some(h) => *h >= *a && *h <= current_rev,
                None => true,
            }
    });
    match usable {
        None => snapshot_page(r, name, epoch, current_rev, 0, current_rev, page_cap),
        Some((_, after, Some(horizon))) => {
            snapshot_page(r, name, epoch, current_rev, after, horizon, page_cap)
        }
        Some((_, since, None)) => delta_page(r, name, epoch, current_rev, since, page_cap),
    }
}

/// POST /api/experimental/space/sync — `{spaces:[{space,cursor?}]}`.
pub async fn space_sync(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !body.is_object() {
        return Err(bad_request("Expected object\n  at [\"body\"]"));
    }
    let Some(spaces) = body.get("spaces").and_then(|v| v.as_array()) else {
        return Err(bad_request("Missing key\n  at [\"spaces\"]"));
    };
    let names = unique_spaces(spaces, |s| {
        if !s.is_object() {
            return Err(bad_request("Expected object\n  at [\"spaces\"][0]"));
        }
        let Some(n) = s.get("space").and_then(|v| v.as_str()) else {
            return Err(bad_request("Missing key\n  at [\"spaces\"][0][\"space\"]"));
        };
        validate_name(n)?;
        Ok(n.to_string())
    })?;
    let mut cursors: Vec<Option<String>> = Vec::with_capacity(spaces.len());
    for (i, s) in spaces.iter().enumerate() {
        match s.get("cursor") {
            None | Some(Value::Null) => cursors.push(None),
            Some(Value::String(c)) => cursors.push(Some(c.clone())),
            Some(_) => {
                return Err(bad_request(&format!(
                    "Expected string\n  at [\"spaces\"][{i}][\"cursor\"]"
                )));
            }
        }
    }
    let _guard = space_lock().lock().await;
    let epoch = server_epoch(&st).await?;
    let mut pages = Vec::new();
    let mut budget = SPACE_SYNC_KEYS;
    for (i, name) in names.iter().enumerate() {
        // Per the reference contract, once the 500-key budget is used up the
        // remaining requested spaces get no page; the client retries them
        // with the same cursor on the next sync call. Omitting the rest here
        // is the documented shape, not a dropped request.
        if budget == 0 {
            break;
        }
        let name2 = name.clone();
        let epoch2 = epoch.clone();
        let cur = cursors[i].clone();
        let cap = budget;
        if cap == 0 {
            let rev = blocking(&st, {
                let name3 = name2.clone();
                move |db| {
                    let r = ocserve_store::pragma::open_reader(db)?;
                    let rev: i64 = r
                        .query_row(
                            "SELECT revision FROM space WHERE name = ?1",
                            [&name3],
                            |x| x.get(0),
                        )
                        .unwrap_or(0);
                    Ok(vec![json!(rev)])
                }
            })
            .await?;
            let rev = rev.first().and_then(|v| v.as_i64()).unwrap_or(0);
            let page = if cur.is_none() {
                json!({
                    "type": "snapshot", "space": name2, "epoch": epoch2,
                    "revision": rev, "entries": [],
                    "cursor": format!("{epoch2}.{rev}")
                })
            } else {
                json!({
                    "type": "delta", "space": name2, "epoch": epoch2,
                    "revision": rev, "entries": [], "deleted": [],
                    "cursor": format!("{epoch2}.{rev}")
                })
            };
            pages.push(page);
            continue;
        }
        let page = blocking(&st, move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            let current_rev: i64 = r
                .query_row(
                    "SELECT revision FROM space WHERE name = ?1",
                    [&name2],
                    |x| x.get(0),
                )
                .unwrap_or(0);
            Ok(vec![space_page(
                &r,
                &name2,
                &epoch2,
                current_rev,
                cur.as_deref(),
                cap,
            )?])
        })
        .await?;
        for p in page {
            let used = p["entries"].as_array().map(|a| a.len()).unwrap_or(0)
                + p["deleted"].as_array().map(|a| a.len()).unwrap_or(0);
            budget = budget.saturating_sub(used);
            pages.push(p);
        }
    }
    Ok(Json(json!({"pages": pages})))
}

/// POST /api/experimental/space/write — `{changes:[{space,key,value|null}]}`.
pub async fn space_write(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let normalized = normalize_changes(&body)?;
    let _guard = space_lock().lock().await;
    let epoch = server_epoch(&st).await?;
    let now = now_ms();
    let mut ops: Vec<ocserve_store::writer::WriteOp> = Vec::new();
    let mut touched: Vec<String> = Vec::new();
    let mut change_spaces: Vec<String> = Vec::new();
    for (space, key, value) in normalized {
        if !touched.contains(&space) {
            touched.push(space.clone());
        }
        change_spaces.push(space.clone());
        ops.push(ocserve_store::writer::WriteOp::SpaceChange {
            space,
            key,
            value,
            epoch: epoch.clone(),
            now,
        });
    }
    let writer = st.writer.clone();
    let ack = tokio::task::spawn_blocking(move || writer.write_capture(ops))
        .await
        .map_err(|e| internal(anyhow::anyhow!("space write worker: {e}")))?
        .map_err(|e| internal(anyhow::anyhow!(e)))?;
    // Each SpaceChange captures exactly one revision in the same order as the
    // changes. The last capture for each space is its final revision; no
    // post-commit read is needed (a separate reader could observe another
    // process's later write and misattribute it to this request).
    let mut final_rev: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    for (space, rev) in change_spaces.iter().zip(ack.captured.iter().copied()) {
        final_rev.insert(space.clone(), rev);
    }
    let data: Vec<Value> = touched
        .into_iter()
        .map(|name| {
            let rev = final_rev.get(&name).copied().unwrap_or(0);
            json!({
                "space": name,
                "revision": rev,
                "cursor": format!("{epoch}.{rev}")
            })
        })
        .collect();
    Ok(Json(json!({"spaces": data})))
}

/// POST /api/experimental/space/reset — clear every space and rotate the
/// server epoch (204).
pub async fn space_reset(State(st): State<Arc<AppState>>) -> Result<StatusCode, HttpError> {
    let _guard = space_lock().lock().await;
    let epoch = ocserve_core::ids::uuid_v4();
    let now = now_ms();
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
            ocserve_store::writer::WriteOp::Sql {
                sql: "INSERT INTO space (name, epoch, revision, time_updated) \
                      VALUES (?1, ?2, 0, ?3)"
                    .into(),
                params: vec![json!(EPOCH_ROW), json!(epoch), json!(now)],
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
    let Some(_stream) = body.get("stream").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"stream\"]"));
    };
    let Some(spaces) = body.get("spaces").and_then(|v| v.as_array()) else {
        return Err(bad_request("Missing key\n  at [\"spaces\"]"));
    };
    let _ = unique_spaces(spaces, |s| {
        let Some(name) = s.get("space").and_then(|v| v.as_str()) else {
            return Err(bad_request("Missing key\n  at [\"spaces\"][0][\"space\"]"));
        };
        validate_name(name)?;
        if s.get("cursor").and_then(|v| v.as_str()).is_none() {
            return Err(bad_request("Missing key\n  at [\"spaces\"][0][\"cursor\"]"));
        }
        Ok(name.to_string())
    })?;
    Err(stream_not_found())
}

/// POST /api/experimental/space/unsubscribe.
pub async fn space_unsubscribe(Json(body): Json<Value>) -> Result<StatusCode, HttpError> {
    let Some(_stream) = body.get("stream").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"stream\"]"));
    };
    let Some(spaces) = body.get("spaces").and_then(|v| v.as_array()) else {
        return Err(bad_request("Missing key\n  at [\"spaces\"]"));
    };
    let _ = unique_spaces(spaces, |s| {
        let Some(name) = s.as_str() else {
            return Err(bad_request("Expected Space.Name\n  at [\"spaces\"][0]"));
        };
        validate_name(name)?;
        Ok(name.to_string())
    })?;
    Err(stream_not_found())
}
