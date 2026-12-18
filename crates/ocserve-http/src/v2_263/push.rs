//! `experimental.push.*` — device registration, settings, and per-session
//! bells. Both registration state and the bell maps are persisted.
//!
//! `D-PUSH-DELIVERY`: ocserve records devices and their settings and answers
//! every management route with the reference's own shapes, but it never
//! pushes notifications to a registered callback (the reference's phone
//! delivery is a mobile-push service, not part of the local protocol).

use super::*;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;

fn level_ok(level: &str) -> bool {
    matches!(level, "all" | "attention" | "none")
}

fn settings_row(x: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let paused: i64 = x.get(1)?;
    let until: Option<i64> = x.get(2)?;
    let mut out = json!({"paused": paused != 0});
    if let Some(u) = until {
        out["until"] = json!(u);
    }
    Ok(out)
}

fn device_row(x: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let settings_json: String = x.get(5)?;
    let settings: Value =
        serde_json::from_str(&settings_json).unwrap_or_else(|_| json!({"default": "all"}));
    let paused: i64 = x.get(6)?;
    Ok(json!({
        "id": x.get::<_, String>(0)?,
        "name": x.get::<_, String>(1)?,
        "platform": x.get::<_, String>(2)?,
        "expiresAt": x.get::<_, i64>(3)?,
        "settings": settings,
        "paused": paused != 0,
        "sessions": {},
        "time": {
            "created": x.get::<_, i64>(7)?,
            "updated": x.get::<_, i64>(8)?,
        },
    }))
}

fn bell_json(level: &str, until: Option<i64>) -> Value {
    let mut b = json!({"level": level});
    if let Some(u) = until {
        b["until"] = json!(u);
    }
    b
}

/// Load the whole push snapshot from one connection.
fn push_snapshot(db: &std::path::Path) -> anyhow::Result<(Value, Vec<Value>, Value)> {
    let r = ocserve_store::pragma::open_reader(db)?;
    let settings = r
        .query_row(
            "SELECT id, paused, until, time_updated FROM push_settings WHERE id = 1",
            [],
            settings_row,
        )
        .unwrap_or_else(|_| json!({"paused": false}));
    let mut dstmt = r.prepare_cached(
        "SELECT id, name, platform, expires_at, public_key, settings_json, paused, \
                time_created, time_updated FROM push_device ORDER BY time_created",
    )?;
    let mut devices: Vec<Value> = dstmt
        .query_map([], device_row)?
        .filter_map(|x| x.ok())
        .collect();
    let mut bstmt = r.prepare_cached(
        "SELECT device_id, session_id, level, until FROM push_device_session_bell",
    )?;
    let bells: Vec<(String, String, Value)> = bstmt
        .query_map([], |x| {
            let did: String = x.get(0)?;
            let sid: String = x.get(1)?;
            let level: String = x.get(2)?;
            let until: Option<i64> = x.get(3)?;
            Ok((did, sid, bell_json(&level, until)))
        })?
        .filter_map(|x| x.ok())
        .collect();
    for d in &mut devices {
        let did = d["id"].as_str().unwrap_or("").to_string();
        let mut map = serde_json::Map::new();
        for (bdid, sid, bell) in &bells {
            if bdid == &did {
                map.insert(sid.clone(), bell.clone());
            }
        }
        d["sessions"] = Value::Object(map);
    }
    let mut sstmt = r.prepare_cached("SELECT session_id, level, until FROM push_session_bell")?;
    let mut smap = serde_json::Map::new();
    let srows: Vec<(String, String, Option<i64>)> = sstmt
        .query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)))?
        .filter_map(|x| x.ok())
        .collect();
    for (sid, level, until) in srows {
        smap.insert(sid, bell_json(&level, until));
    }
    Ok((settings, devices, Value::Object(smap)))
}

/// GET /api/experimental/push → `{data:{settings,devices,sessions}}`.
pub async fn push_get(State(st): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    let (settings, devices, sessions) = blocking(&st, push_snapshot).await?;
    Ok(Json(json!({
        "data": {"settings": settings, "devices": devices, "sessions": sessions}
    })))
}

/// PUT /api/experimental/push/settings — `{paused, until?}`.
pub async fn push_settings_put(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let Some(paused) = body.get("paused").and_then(|v| v.as_bool()) else {
        return Err(bad_request("Missing key\n  at [\"paused\"]"));
    };
    let until = match body.get("until") {
        Some(v) if v.is_i64() || v.is_u64() => v.as_i64(),
        Some(Value::Null) => None,
        Some(_) => return Err(bad_request("Expected an integer\n  at [\"until\"]")),
        None => None,
    };
    let now = now_ms();
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "INSERT OR REPLACE INTO push_settings (id, paused, until, time_updated) \
                  VALUES (1, ?1, ?2, ?3)"
                .into(),
            params: vec![
                json!(if paused { 1 } else { 0 }),
                until.map_or(Value::Null, |u| json!(u)),
                json!(now),
            ],
        }],
    )
    .await?;
    let mut data = json!({"paused": paused});
    if let Some(u) = until {
        data["until"] = json!(u);
    }
    Ok(Json(json!({"data": data})))
}

fn parse_bell(body: &Value) -> Result<Value, HttpError> {
    let Some(level) = body.get("level").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"level\"]"));
    };
    if !level_ok(level) {
        return Err(bad_request("Expected Push.Level\n  at [\"level\"]"));
    }
    let until = match body.get("until") {
        Some(v) if v.is_i64() || v.is_u64() => v.as_i64(),
        Some(Value::Null) => None,
        Some(_) => return Err(bad_request("Expected an integer\n  at [\"until\"]")),
        None => None,
    };
    Ok(bell_json(level, until))
}

/// PUT /api/experimental/push/session/{sessionID} — set a session bell.
pub async fn push_session_put(
    State(st): State<Arc<AppState>>,
    Path(sid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !sid.starts_with("ses") {
        return Err(bad_params(
            "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
        ));
    }
    let bell = parse_bell(&body)?;
    if !ocserve_store::session_exists(&st.db, &sid).map_err(internal)? {
        return Err(session_not_found(&sid));
    }
    let now = now_ms();
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "INSERT OR REPLACE INTO push_session_bell \
                  (session_id, level, until, time_updated) VALUES (?1, ?2, ?3, ?4)"
                .into(),
            params: vec![
                json!(sid),
                bell["level"].clone(),
                bell.get("until").cloned().unwrap_or(Value::Null),
                json!(now),
            ],
        }],
    )
    .await?;
    Ok(Json(json!({"data": bell})))
}

/// DELETE /api/experimental/push/session/{sessionID}.
pub async fn push_session_delete(
    State(st): State<Arc<AppState>>,
    Path(sid): Path<String>,
) -> Result<StatusCode, HttpError> {
    if !sid.starts_with("ses") {
        return Err(bad_params(
            "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
        ));
    }
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "DELETE FROM push_session_bell WHERE session_id = ?1".into(),
            params: vec![json!(sid)],
        }],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn device_id_ok(id: &str) -> bool {
    let b = id.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' {
                return false;
            }
        } else if !(c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
            return false;
        }
    }
    true
}

fn push_device_not_found(id: &str) -> HttpError {
    not_found_tag(
        "PushDeviceNotFoundError",
        json!({
            "deviceID": id,
            "message": format!("No phone registered with ID {id}.")
        }),
    )
}

fn push_device_bad_id(_id: &str) -> HttpError {
    bad_params(
        "Expected a string matching the RegExp ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$\n  at [\"deviceID\"]",
    )
}

/// PUT /api/experimental/push/device/{deviceID} — register a device.
pub async fn push_device_put(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !device_id_ok(&id) {
        return Err(push_device_bad_id(&id));
    }
    let Some(callback) = body.get("callbackURL").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"callbackURL\"]"));
    };
    if !callback.starts_with("https://") || callback[8..].is_empty() || callback[8..].contains('@')
    {
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": "callbackURL must be an https URL with no username or password",
                "kind": "Payload"
            }),
        });
    }
    let Some(expires) = body.get("expiresAt").and_then(|v| v.as_i64()) else {
        return Err(bad_request("Missing key\n  at [\"expiresAt\"]"));
    };
    let Some(public_key) = body.get("publicKey").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"publicKey\"]"));
    };
    let Some(platform) = body.get("platform").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"platform\"]"));
    };
    if platform != "android" && platform != "ios" {
        return Err(bad_request("Expected Push.Platform\n  at [\"platform\"]"));
    }
    let Some(name) = body.get("name").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"name\"]"));
    };
    let settings = match body.get("settings") {
        Some(s) => {
            let Some(d) = s.get("default").and_then(|v| v.as_str()) else {
                return Err(bad_request("Missing key\n  at [\"settings\"][\"default\"]"));
            };
            if !level_ok(d) {
                return Err(bad_request(
                    "Expected Push.Level\n  at [\"settings\"][\"default\"]",
                ));
            }
            json!({"default": d})
        }
        None => json!({"default": "all"}),
    };
    let now = now_ms();
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "INSERT INTO push_device (id, name, platform, callback_url, public_key, \
                  expires_at, settings_json, paused, time_created, time_updated) \
                  VALUES (?1,?2,?3,?4,?5,?6,?7, COALESCE((SELECT paused FROM push_device WHERE id=?1), 0), \
                          COALESCE((SELECT time_created FROM push_device WHERE id=?1), ?8), ?9) \
                  ON CONFLICT(id) DO UPDATE SET name=excluded.name, platform=excluded.platform, \
                  callback_url=excluded.callback_url, public_key=excluded.public_key, \
                  expires_at=excluded.expires_at, settings_json=excluded.settings_json, \
                  time_updated=excluded.time_updated"
                .into(),
            params: vec![
                json!(id),
                json!(name),
                json!(platform),
                json!(callback),
                json!(public_key),
                json!(expires),
                json!(settings.to_string()),
                json!(now),
                json!(now),
            ],
        }],
    )
    .await?;
    Ok(Json(json!({"data": {"publicKey": public_key}})))
}

/// PATCH /api/experimental/push/device/{deviceID} — `{paused?, settings?}`.
pub async fn push_device_patch(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !device_id_ok(&id) {
        return Err(push_device_bad_id(&id));
    }
    let found = blocking(&st, {
        let id = id.clone();
        move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            let mut stmt = r.prepare_cached(
                "SELECT id, name, platform, expires_at, public_key, settings_json, paused, \
                        time_created, time_updated FROM push_device WHERE id = ?1",
            )?;
            let out: Vec<Value> = stmt
                .query_map([&id], device_row)?
                .filter_map(|x| x.ok())
                .collect();
            Ok(out)
        }
    })
    .await?;
    let Some(row) = found.into_iter().next() else {
        return Err(push_device_not_found(&id));
    };
    let paused = match body.get("paused") {
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err(bad_request("Expected a boolean\n  at [\"paused\"]")),
        None => None,
    };
    let settings = match body.get("settings") {
        Some(s) => {
            let Some(d) = s.get("default").and_then(|v| v.as_str()) else {
                return Err(bad_request("Missing key\n  at [\"settings\"][\"default\"]"));
            };
            if !level_ok(d) {
                return Err(bad_request(
                    "Expected Push.Level\n  at [\"settings\"][\"default\"]",
                ));
            }
            Some(json!({"default": d}))
        }
        None => None,
    };
    let new_paused = paused.unwrap_or_else(|| row["paused"].as_bool().unwrap_or(false));
    let new_settings = settings.unwrap_or_else(|| row["settings"].clone());
    let now = now_ms();
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "UPDATE push_device SET paused = ?1, settings_json = ?2, time_updated = ?3 \
                  WHERE id = ?4"
                .into(),
            params: vec![
                json!(if new_paused { 1 } else { 0 }),
                json!(new_settings.to_string()),
                json!(now),
                json!(id),
            ],
        }],
    )
    .await?;
    let updated = blocking(&st, {
        let id = id.clone();
        move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            let mut stmt = r.prepare_cached(
                "SELECT id, name, platform, expires_at, public_key, settings_json, paused, \
                        time_created, time_updated FROM push_device WHERE id = ?1",
            )?;
            let out: Vec<Value> = stmt
                .query_map([&id], device_row)?
                .filter_map(|x| x.ok())
                .collect();
            Ok(out)
        }
    })
    .await?;
    let row = updated
        .into_iter()
        .next()
        .ok_or_else(|| push_device_not_found(&id))?;
    Ok(Json(json!({"data": row})))
}

/// DELETE /api/experimental/push/device/{deviceID} — idempotent.
pub async fn push_device_delete(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    if !device_id_ok(&id) {
        return Err(push_device_bad_id(&id));
    }
    write_ops(
        &st,
        vec![
            ocserve_store::writer::WriteOp::Sql {
                sql: "DELETE FROM push_device_session_bell WHERE device_id = ?1".into(),
                params: vec![json!(id)],
            },
            ocserve_store::writer::WriteOp::Sql {
                sql: "DELETE FROM push_device WHERE id = ?1".into(),
                params: vec![json!(id)],
            },
        ],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// PUT /api/experimental/push/device/{deviceID}/session/{sessionID}.
pub async fn push_device_session_put(
    State(st): State<Arc<AppState>>,
    Path((did, sid)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if !device_id_ok(&did) {
        return Err(push_device_bad_id(&did));
    }
    if !sid.starts_with("ses") {
        return Err(bad_params(
            "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
        ));
    }
    let bell = parse_bell(&body)?;
    let known = blocking(&st, {
        let did = did.clone();
        move |db| {
            let r = ocserve_store::pragma::open_reader(db)?;
            let n: i64 = r.query_row(
                "SELECT count(*) FROM push_device WHERE id = ?1",
                [&did],
                |x| x.get(0),
            )?;
            Ok(vec![json!(n)])
        }
    })
    .await?
    .first()
    .and_then(|v| v.as_i64())
    .unwrap_or(0)
        > 0;
    if !known {
        return Err(push_device_not_found(&did));
    }
    let now = now_ms();
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "INSERT OR REPLACE INTO push_device_session_bell \
                  (device_id, session_id, level, until, time_updated) VALUES (?1, ?2, ?3, ?4, ?5)"
                .into(),
            params: vec![
                json!(did),
                json!(sid),
                bell["level"].clone(),
                bell.get("until").cloned().unwrap_or(Value::Null),
                json!(now),
            ],
        }],
    )
    .await?;
    Ok(Json(json!({"data": bell})))
}

/// DELETE /api/experimental/push/device/{deviceID}/session/{sessionID}.
pub async fn push_device_session_delete(
    State(st): State<Arc<AppState>>,
    Path((did, sid)): Path<(String, String)>,
) -> Result<StatusCode, HttpError> {
    if !device_id_ok(&did) {
        return Err(push_device_bad_id(&did));
    }
    if !sid.starts_with("ses") {
        return Err(bad_params(
            "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
        ));
    }
    write_ops(
        &st,
        vec![ocserve_store::writer::WriteOp::Sql {
            sql: "DELETE FROM push_device_session_bell WHERE device_id = ?1 AND session_id = ?2"
                .into(),
            params: vec![json!(did), json!(sid)],
        }],
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
