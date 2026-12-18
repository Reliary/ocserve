//! v2 2.6.3 additions: the 54 operations added since the 2.2.5 pin, and the
//! `experimental.automation.*` family that replaced the deleted
//! `experimental.schedule.*` routes in 2.6.
//!
//! Shapes were probed against a live `@opencode/cli@2.6.3` binary. Success
//! envelopes are contract-valid; refusals use the reference's own tagged
//! errors. Service-bound behaviour (remote machines, remote space sync, push
//! delivery, native generation providers, code-mode actions) is never
//! fabricated: each names its divergence in PLAN §18.

mod automation;
mod blob;
mod files;
mod push;
mod space;

pub use automation::*;
pub use blob::*;
pub use files::*;
pub use push::*;
pub use space::*;

use crate::{AppState, HttpError, api_location_ref};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn bad_request(msg: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": msg.to_string(), "kind": "Payload"}),
    }
}

pub(crate) fn bad_query(msg: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": msg.to_string(), "kind": "Query"}),
    }
}

pub(crate) fn bad_params(msg: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": msg.to_string(), "kind": "Params"}),
    }
}

pub(crate) fn forbidden(msg: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::FORBIDDEN,
        tag: "ForbiddenError",
        fields: json!({"message": msg.to_string()}),
    }
}

pub(crate) fn not_found_tag(tag: &'static str, fields: Value) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::NOT_FOUND,
        tag,
        fields,
    }
}

pub(crate) fn unavailable(service: &str, msg: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({"message": msg.to_string(), "service": service}),
    }
}

pub(crate) fn internal(e: anyhow::Error) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        tag: "UnknownError",
        fields: json!({"message": format!("{e:#}")}),
    }
}

pub(crate) fn flag(st: &AppState, name: &str) -> bool {
    st.payloads
        .read()
        .config
        .pointer(&format!("/experimental/{name}"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

pub(crate) fn session_not_found(id: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::NOT_FOUND,
        tag: "SessionNotFoundError",
        fields: json!({"sessionID": id, "message": format!("Session not found: {id}")}),
    }
}

pub(crate) fn ensure_session(st: &Arc<AppState>, id: &str) -> Result<(), HttpError> {
    if !id.starts_with("ses") {
        return Err(bad_request(
            "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
        ));
    }
    if !ocserve_store::session_exists(&st.db, id).map_err(internal)? {
        return Err(session_not_found(id));
    }
    Ok(())
}

/// Run a blocking store read on the blocking pool (never on an async worker).
pub(crate) async fn blocking<T, F>(st: &Arc<AppState>, f: F) -> Result<T, HttpError>
where
    F: FnOnce(&Path) -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let db = st.db.clone();
    crate::run_blocking(&db, f).await.map_err(internal)
}

/// Run one writer batch on the blocking pool. `Writer::write` blocks on the
/// writer thread's ack, so it must never run inline on a tokio worker.
pub(crate) async fn write_ops(
    st: &Arc<AppState>,
    ops: Vec<ocserve_store::writer::WriteOp>,
) -> Result<(), HttpError> {
    let writer = st.writer.clone();
    tokio::task::spawn_blocking(move || writer.write(ops))
        .await
        .map_err(|e| internal(anyhow::anyhow!("writer worker: {e}")))?
        .map_err(|e| internal(anyhow::anyhow!(e)))?;
    Ok(())
}

/// Decode a JSON-typed column.
pub(crate) fn json_col(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<Value>> {
    let txt: Option<String> = row.get(idx)?;
    Ok(txt.and_then(|t| serde_json::from_str(&t).ok()))
}

// ---------------------------------------------------------------------------
// time parsing shared by automation triggers and spaces.
// ---------------------------------------------------------------------------

fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let s = s.trim_end_matches('Z');
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let (y, mo, dy): (i64, i64, i64) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    let mut t = time.split(':');
    let (h, mi, se): (i64, i64, i64) = (
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
        t.next().unwrap_or("0").split('.').next()?.parse().ok()?,
    );
    let y2 = y - i64::from(mo <= 2);
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + dy - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + h * 3_600 + mi * 60 + se) * 1000)
}

pub(crate) fn parse_duration_ms(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let mut total: i64 = 0;
    let mut rest = t;
    let mut any = false;
    while !rest.trim().is_empty() {
        rest = rest.trim_start();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            return None;
        }
        rest = &rest[digits.len()..];
        rest = rest.trim_start();
        let unit: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect();
        if unit.is_empty() {
            total = total.saturating_add(digits.parse::<i64>().ok()?.saturating_mul(1_000));
            any = true;
            rest = rest.trim_start();
            continue;
        }
        rest = &rest[unit.len()..];
        let per: i64 = match unit.to_ascii_lowercase().trim_end_matches('s') {
            "ms" | "millisecond" => 1,
            "second" | "sec" => 1_000,
            "minute" | "min" => 60_000,
            "hour" | "hr" => 3_600_000,
            "day" => 86_400_000,
            "week" => 604_800_000,
            _ => return None,
        };
        total = total.saturating_add(digits.parse::<i64>().ok()?.saturating_mul(per));
        any = true;
    }
    any.then_some(total)
}

pub(crate) fn next_cron_ms(expr: &str, now_ms: i64) -> Option<i64> {
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 {
        return None;
    }
    let bounds = [(0i64, 59i64), (0, 23), (1, 31), (1, 12), (0, 7)];
    let mut fixed = [None::<i64>; 5];
    let mut step = [1i64; 5];
    for i in 0..5 {
        let (lo, hi) = bounds[i];
        if let Some(n) = f[i].strip_prefix("*/") {
            step[i] = n
                .parse()
                .ok()
                .filter(|n: &i64| *n > 0 && *n <= hi - lo + 1)?;
        } else if f[i] != "*" {
            fixed[i] = Some(f[i].parse().ok().filter(|n: &i64| *n >= lo && *n <= hi)?);
        }
    }
    if fixed[4] == Some(7) {
        fixed[4] = Some(0);
    }
    let start = now_ms / 60_000 + 1;
    for m in start..start + 60 * 24 * 366 * 2 {
        let minute = m % 60;
        let hour = (m / 60) % 24;
        let days = m.div_euclid(1440);
        let (day, month) = civil_from_days(days);
        let dow = (days + 4).rem_euclid(7);
        let hit =
            |i: usize, v: i64| fixed[i].is_none_or(|x| x == v) && (v - bounds[i].0) % step[i] == 0;
        if hit(0, minute) && hit(1, hour) && hit(2, day) && hit(3, month) && hit(4, dow) {
            return Some(m * 60_000);
        }
    }
    None
}

fn civil_from_days(z: i64) -> (i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let _y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (d, m)
}

pub(crate) fn parse_instant(s: &str) -> Option<i64> {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("in ") {
        return parse_duration_ms(rest).map(|ms| now_ms() + ms);
    }
    parse_rfc3339_ms(t)
}

pub(crate) fn default_tz() -> String {
    if let Ok(t) = std::env::var("TZ")
        && !t.is_empty()
    {
        return t;
    }
    if let Ok(link) = std::fs::read_link("/etc/localtime")
        && let Some(name) = link
            .to_str()
            .and_then(|p| p.split("zoneinfo/").nth(1))
            .filter(|n| !n.is_empty())
    {
        return name.to_string();
    }
    if let Ok(s) = std::fs::read_to_string("/etc/timezone") {
        let t = s.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    "UTC".to_string()
}

/// Automation tick wrapper used by the scheduler loop.
pub(crate) async fn tick_automations(st: &Arc<AppState>, now: i64) -> anyhow::Result<usize> {
    automation::tick(st, now).await
}

/// Next due automation instant for scheduling the loop's sleep.
pub(crate) async fn next_automation_wake(
    st: &Arc<AppState>,
    now: i64,
) -> anyhow::Result<Option<i64>> {
    let next = blocking(st, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let at: Option<i64> = r
            .query_row(
                "SELECT min(next_due_ms) FROM automation \
                  WHERE status = 'active' AND next_due_ms IS NOT NULL AND next_due_ms > ?1",
                [now],
                |x| x.get(0),
            )
            .ok()
            .flatten();
        Ok(vec![at.map_or(Value::Null, |v| json!(v))])
    })
    .await
    .map_err(|_| anyhow::anyhow!("blocking read failed"))?;
    Ok(next.into_iter().next().and_then(|v| v.as_i64()))
}

/// Test seam: move an automation's due time so the real tick can run it
/// without sleeping for the real interval.
#[doc(hidden)]
pub async fn force_due_for_test(st: &Arc<AppState>, id: &str, at: i64) -> anyhow::Result<()> {
    let id = id.to_string();
    let ops = blocking(st, move |_db| {
        Ok(vec![ocserve_store::writer::WriteOp::Sql {
            sql: "UPDATE automation SET next_due_ms = ?1 WHERE id = ?2".into(),
            params: vec![json!(at), json!(id)],
        }])
    })
    .await
    .map_err(|_| anyhow::anyhow!("force due read failed"))?;
    write_ops(st, ops)
        .await
        .map_err(|_| anyhow::anyhow!("force due write failed"))
}
