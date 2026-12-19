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
mod tz;

pub use automation::*;
pub use blob::*;
pub use files::*;
pub use push::*;
pub use space::*;
pub use tz::valid_tz;

use crate::{AppState, HttpError, api_location_ref};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

/// The Space protocol caps UTF-8 value bytes per write at 1 MiB total.
pub(crate) const SPACE_MAX_VALUE_BYTES: usize = 1024 * 1024;
/// Per-space page cap for a sync snapshot/delta (reference batch size).
/// Total keys across all pages in one sync response.
pub(crate) const SPACE_SYNC_KEYS: usize = 500;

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

/// Session existence lookup on the blocking pool (never a sync DB call on an
/// async worker — the F1 concurrency class).
pub(crate) async fn session_exists_async(st: &Arc<AppState>, id: &str) -> Result<bool, HttpError> {
    let id = id.to_string();
    let v = blocking(st, move |db| {
        Ok(vec![serde_json::json!(ocserve_store::session_exists(
            db, &id
        )?)])
    })
    .await?;
    Ok(v.into_iter()
        .next()
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

/// Query-parameter session ids decode with kind=Query upstream.
pub(crate) async fn ensure_session_query(st: &Arc<AppState>, id: &str) -> Result<(), HttpError> {
    if !id.starts_with("ses") {
        return Err(bad_query(
            "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
        ));
    }
    if !session_exists_async(st, id).await? {
        return Err(session_not_found(id));
    }
    Ok(())
}

/// Parse a raw query string into ordered pairs with percent/plus decoding.
pub(crate) fn query_pairs(raw: &str) -> Vec<(String, String)> {
    fn decode(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'+' => {
                    out.push(b' ');
                    i += 1;
                }
                b'%' if i + 2 < b.len() => {
                    let hi = (b[i + 1] as char).to_digit(16);
                    let lo = (b[i + 2] as char).to_digit(16);
                    if let (Some(h), Some(l)) = (hi, lo) {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    } else {
                        out.push(b'%');
                        i += 1;
                    }
                }
                c => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    raw.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (decode(k), decode(v)),
            None => (decode(p), String::new()),
        })
        .collect()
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

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days_full(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC) — the shape upstream normalizes `at` to.
pub(crate) fn format_rfc3339_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days_full(days);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// Parse RFC3339-ish instants upstream accepts: full date/time with optional
/// fractional seconds and numeric offset, or a bare date (`2026-12-19`).
/// A missing offset is interpreted in the caller's zone; without a tz
/// database parser that is UTC (documented in the ledger).
fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (main, offset_ms) = if let Some(rest) = s.strip_suffix('Z') {
        (rest, 0i64)
    } else if let Some((main, sign, hh, mm)) = parse_offset(s) {
        (main, sign * (hh * 3600 + mm * 60) * 1000)
    } else {
        (s, 0i64)
    };
    let (date, time) = match main.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (main, None),
    };
    let mut d = date.split('-');
    let (y, mo, dy): (i64, i64, i64) = (
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
        d.next()?.parse().ok()?,
    );
    if d.next().is_some()
        || !(1..=9999).contains(&y)
        || !(1..=12).contains(&mo)
        || !(1..=31).contains(&dy)
    {
        return None;
    }
    let (h, mi, se, frac) = match time {
        Some(t) => {
            let (clock, frac) = match t.split_once('.') {
                Some((c, f)) => (
                    c,
                    f.chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>(),
                ),
                None => (t, String::new()),
            };
            let mut tm = clock.split(':');
            let h: i64 = tm.next()?.parse().ok()?;
            let mi: i64 = tm.next()?.parse().ok()?;
            let se_str = tm.next().unwrap_or("0");
            let se: i64 = se_str.parse().ok()?;
            if tm.next().is_some() || h > 23 || mi > 59 || se > 60 {
                return None;
            }
            let frac_ms = if frac.is_empty() {
                0
            } else {
                let take = |n: usize| -> i64 {
                    let mut x = frac.clone();
                    x.truncate(n);
                    while x.len() < n {
                        x.push('0');
                    }
                    x.parse::<i64>().unwrap_or(0)
                };
                take(3)
            };
            (h, mi, se, frac_ms)
        }
        None => (0, 0, 0, 0),
    };
    let days = days_from_civil(y, mo, dy);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(h * 3600 + mi * 60 + se)?;
    secs.checked_mul(1000)?
        .checked_add(frac)?
        .checked_sub(offset_ms)
}

fn parse_offset(s: &str) -> Option<(&str, i64, i64, i64)> {
    // find a trailing ±HH:MM after the time part
    let tpos = s.find('T')?;
    let tail = &s[tpos..];
    let idx = tail.rfind(['+', '-'])?;
    let (main, off) = s.split_at(tpos + idx);
    let sign = if off.starts_with('+') { 1 } else { -1 };
    let (hh, mm) = off[1..].split_once(':')?;
    let hh: i64 = hh.parse().ok()?;
    let mm: i64 = mm.parse().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    Some((main, sign, hh, mm))
}

/// Strict duration parser matching the reference's automation durations:
/// one `<integer> <unit>` with unit second(s)/minute(s)/hour(s)/day(s)/week(s).
/// `ms`/`millisecond`/`month`/shorthand/compound durations are rejected.
pub(crate) fn parse_duration_ms(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let (neg, rest) = match t.strip_prefix('-') {
        Some(r) => (true, r.trim_start()),
        None => (false, t),
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = rest[digits.len()..].trim_start();
    let mut unit = String::new();
    let mut it = after.chars().peekable();
    while let Some(&c) = it.peek() {
        if c.is_ascii_alphabetic() {
            unit.push(c);
            it.next();
        } else {
            break;
        }
    }
    if unit.is_empty() || it.any(|c| !c.is_whitespace()) {
        return None;
    }
    let per: i64 = match unit.to_ascii_lowercase().as_str() {
        "second" | "seconds" => 1_000,
        "minute" | "minutes" => 60_000,
        "hour" | "hours" => 3_600_000,
        "day" | "days" => 86_400_000,
        "week" | "weeks" => 604_800_000,
        _ => return None,
    };
    let n: i64 = digits.parse().ok()?;
    let val = n.checked_mul(per)?;
    Some(if neg { -val } else { val })
}

/// Offset (seconds east of UTC) for a local wall time in `tz`, parsed from
/// the host's TZif zoneinfo file (v2/v3 second block when present).
fn tz_offset_secs(tz: &str, wall_secs: i64) -> Option<i64> {
    if matches!(tz, "" | "UTC" | "Etc/UTC" | "GMT" | "Z") {
        return Some(0);
    }
    // Cache parsed TZif headers/transition tables per zone name (bounded to
    // the zones a deployment uses); avoids re-reading and re-parsing on every
    // automation create/update and cron reschedule. Files live in a static
    // read-only tree on normal hosts; the valid path is canonicalized above.
    static ZONES: std::sync::OnceLock<
        parking_lot::Mutex<std::collections::HashMap<String, std::sync::Arc<Vec<u8>>>>,
    > = std::sync::OnceLock::new();
    let cache = ZONES.get_or_init(|| parking_lot::Mutex::new(std::collections::HashMap::new()));
    let bytes: std::sync::Arc<Vec<u8>> = {
        let mut map = cache.lock();
        if let Some(b) = map.get(tz) {
            b.clone()
        } else {
            let p = std::path::Path::new("/usr/share/zoneinfo").join(tz);
            let b = std::sync::Arc::new(std::fs::read(p).ok()?);
            if map.len() >= 128 {
                return None;
            }
            map.insert(tz.to_string(), b.clone());
            b
        }
    };
    let bytes = bytes.as_slice();
    if bytes.len() < 44 || &bytes[0..4] != b"TZif" {
        return None;
    }
    fn be_u32(b: &[u8], off: usize) -> Option<usize> {
        Some(u32::from_be_bytes(b.get(off..off + 4)?.try_into().ok()?) as usize)
    }
    struct Block {
        times: Vec<i64>,
        types: Vec<usize>,
        offsets: Vec<i64>,
        end: usize,
    }
    fn parse_block(bytes: &[u8], start: usize, wide: bool) -> Option<Block> {
        let base = start + 20;
        let ttisgmt = be_u32(bytes, base)?;
        let ttisstd = be_u32(bytes, base + 4)?;
        let leap = be_u32(bytes, base + 8)?;
        let timecnt = be_u32(bytes, base + 12)?;
        let typecnt = be_u32(bytes, base + 16)?;
        let charcnt = be_u32(bytes, base + 20)?;
        let mut off = start + 44;
        let tsz = if wide { 8 } else { 4 };
        let mut times = Vec::with_capacity(timecnt);
        for _ in 0..timecnt {
            let v = if wide {
                i64::from_be_bytes(bytes.get(off..off + 8)?.try_into().ok()?)
            } else {
                i32::from_be_bytes(bytes.get(off..off + 4)?.try_into().ok()?) as i64
            };
            times.push(v);
            off += tsz;
        }
        let mut types = Vec::with_capacity(timecnt);
        for _ in 0..timecnt {
            types.push(*bytes.get(off)? as usize);
            off += 1;
        }
        let mut offsets = Vec::with_capacity(typecnt);
        for _ in 0..typecnt {
            let o = i32::from_be_bytes(bytes.get(off..off + 4)?.try_into().ok()?);
            offsets.push(o as i64);
            off += 6;
        }
        off = off.checked_add(charcnt)?;
        off = off.checked_add(leap.checked_mul(if wide { 12 } else { 8 })?)?;
        off = off.checked_add(ttisstd)?;
        off = off.checked_add(ttisgmt)?;
        Some(Block {
            times,
            types,
            offsets,
            end: off,
        })
    }
    let version = bytes[4];
    let v1 = parse_block(bytes, 0, false)?;
    let chosen = if version == b'2' || version == b'3' || version == b'4' {
        parse_block(bytes, v1.end, true).unwrap_or(v1)
    } else {
        v1
    };
    let mut off = chosen.offsets.first().copied().unwrap_or(0);
    for (i, &tr) in chosen.times.iter().enumerate() {
        // A transition happens at UTC `tr`; at that moment the local wall
        // clock under the previous offset reads `tr + off`.
        if wall_secs >= tr.saturating_add(off) {
            off = chosen.offsets.get(chosen.types[i]).copied().unwrap_or(off);
        } else {
            break;
        }
    }
    Some(off)
}

pub(crate) fn parse_instant_tz(s: &str, tz: &str, now: i64) -> Option<i64> {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("in ") {
        let ms = parse_duration_ms(rest)?;
        if ms < 0 {
            return None;
        }
        return now.checked_add(ms);
    }
    // Explicit offset/Z on the input wins; a bare wall-clock time is in `tz`.
    let has_zone = t.ends_with('Z') || parse_offset(t).is_some();
    let ms = parse_rfc3339_ms(t)?;
    if has_zone {
        return Some(ms);
    }
    let off = tz_offset_secs(tz, ms.div_euclid(1000))?;
    ms.checked_sub(off.checked_mul(1000)?)
}

fn parse_cron_field(field: &str, idx: usize) -> Option<Vec<bool>> {
    let (lo, hi) = match idx {
        0 => (0i64, 59i64),
        1 => (0, 23),
        2 => (1, 31),
        3 => (1, 12),
        _ => (0, 7),
    };
    let size = (hi - lo + 1) as usize;
    let mut allowed = vec![false; size];
    let names: &[&str] = match idx {
        3 => &[
            "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
        ],
        4 => &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"],
        _ => &[],
    };
    let parse_val = |v: &str| -> Option<i64> {
        let v = v.trim();
        if let Ok(n) = v.parse::<i64>() {
            return (n >= lo && n <= hi).then_some(n);
        }
        let up = v.to_ascii_uppercase();
        names
            .iter()
            .position(|n| *n == up)
            .map(|i| if idx == 3 { i as i64 + 1 } else { i as i64 })
            .filter(|n| *n >= lo && *n <= hi)
    };
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => {
                let st: i64 = s.parse().ok()?;
                if st <= 0 {
                    return None;
                }
                (r, st)
            }
            None => (part, 1i64),
        };
        let (start, end) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (parse_val(a)?, parse_val(b)?)
        } else {
            let v = parse_val(range)?;
            if step > 1 { (v, hi) } else { (v, v) }
        };
        if start > end {
            return None;
        }
        let mut v = start;
        while v <= end {
            let mut v2 = v;
            if idx == 4 && v2 == 7 {
                v2 = 0;
            }
            if v2 >= lo && v2 <= hi {
                allowed[(v2 - lo) as usize] = true;
            }
            v += step;
        }
    }
    Some(allowed)
}

/// Next cron instant (5 whitespace fields) after `now_ms` (minute granularity).
/// Supports `*`, `*/n`, lists, ranges, ranges with steps, and JAN-DEC/SUN-SAT
/// names (7 = Sunday).
pub(crate) fn next_cron_ms(expr: &str, now_ms: i64) -> Option<i64> {
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 {
        return None;
    }
    let mins = parse_cron_field(f[0], 0)?;
    let hours = parse_cron_field(f[1], 1)?;
    let dom = parse_cron_field(f[2], 2)?;
    let months = parse_cron_field(f[3], 3)?;
    let dows = parse_cron_field(f[4], 4)?;
    let dom_restricted = f[2] != "*";
    let dow_restricted = f[4] != "*";
    // Iterate days/hours/minutes from the allowed sets instead of every
    // minute for five years: an impossible expression (0 0 31 2 *) costs
    // ~1.8k day checks, not ~2.6M minute checks on a worker.
    let start_min = now_ms.div_euclid(60_000).checked_add(1)?;
    let start_day = start_min.div_euclid(1440);
    let start_mod = start_min.rem_euclid(1440) as usize;
    let start_dow = (start_day + 4).rem_euclid(7) as usize;
    for d in 0..(366 * 5) {
        let days = start_day.checked_add(d)?;
        let (y, month, day) = civil_from_days_full(days);
        // civil_from_days_full's first return component is the day-of-week
        // offset for its calendar, not the year? It returns (year, month, day).
        let _ = y;
        let dow = (start_dow + d as usize) % 7;
        let day_ok = match (dom_restricted, dow_restricted) {
            (true, true) => dom[(day - 1) as usize] || dows[dow],
            _ => dom[(day - 1) as usize] && dows[dow],
        };
        if !months[(month - 1) as usize] || !day_ok {
            continue;
        }
        let first_hour = if d == 0 { start_mod / 60 } else { 0 };
        let first_minute = if d == 0 { start_mod % 60 } else { 0 };
        for (h, &hour_ok) in hours.iter().enumerate().skip(first_hour).take(24) {
            if !hour_ok {
                continue;
            }
            let m0 = if h == first_hour { first_minute } else { 0 };
            if let Some(m) = mins
                .iter()
                .enumerate()
                .skip(m0)
                .take(60)
                .find_map(|(i, &ok)| ok.then_some(i))
            {
                return days
                    .checked_mul(86_400)?
                    .checked_add(h as i64 * 3600 + m as i64 * 60)?
                    .checked_mul(1000);
            }
        }
    }
    None
}

/// Next cron instant in `tz` wall-clock time, returned as UTC epoch ms.
/// The 5-field expression is interpreted against the zone's offset at the
/// candidate instant (handles DST offsets, including the zone's DST jump:
/// the returned instant is the true UTC instant, never the wall clock as if
/// it were UTC). Unknown zone falls back to UTC (probed reference defaults a
/// missing/unknown tz to the configured server zone).
pub(crate) fn next_cron_ms_tz(expr: &str, now_ms: i64, tz: &str) -> Option<i64> {
    next_cron_ms(expr, now_ms)?;
    // Fast path: UTC/empty/unknown offset 0.
    let off_init = if tz.is_empty() {
        0
    } else {
        let z = std::path::Path::new("/usr/share/zoneinfo").join(tz);
        if !z.exists() {
            0
        } else {
            tz_offset_secs(tz, now_ms.div_euclid(1000)).unwrap_or(0)
        }
    };
    // Search in local wall time: start one minute before local now.
    let local_now = now_ms.checked_add(off_init.checked_mul(1000)?)?;
    let mut cursor = local_now;
    // Each candidate is a wall-clock minute match; convert to UTC using the
    // zone offset at that wall instant. A match that is already past in UTC
    // (offset changed across DST) gets skipped by the strict > now rule.
    for _ in 0..8 {
        let wall = next_cron_ms(expr, cursor)?;
        let off = if tz.is_empty() {
            0
        } else {
            tz_offset_secs(tz, wall.div_euclid(1000)).unwrap_or(0)
        };
        let utc = wall.checked_sub(off.checked_mul(1000)?)?;
        if utc > now_ms {
            return Some(utc);
        }
        // DST adjust: advance wall cursor beyond the matched wall instant.
        cursor = wall.checked_add(60_000)?;
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parser_matches_reference_units() {
        assert_eq!(parse_duration_ms("1 minute"), Some(60_000));
        assert_eq!(parse_duration_ms("2 hours"), Some(7_200_000));
        assert_eq!(parse_duration_ms("1 day"), Some(86_400_000));
        assert_eq!(parse_duration_ms("2 weeks"), Some(1_209_600_000));
        assert_eq!(parse_duration_ms("1 second"), Some(1_000));
        assert_eq!(parse_duration_ms("-1 seconds"), Some(-1_000));
        assert_eq!(parse_duration_ms("0 seconds"), Some(0));
        for bad in [
            "soon",
            "1h",
            "500ms",
            "1 millisecond",
            "1 month",
            "1 year",
            "1 hour 30 minutes",
        ] {
            assert_eq!(parse_duration_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn cron_field_sets_support_ranges_lists_and_names() {
        let t0 = 1_797_672_000_000i64; // 2026-12-19T00:00Z (Saturday)
        let next = next_cron_ms("0 9 * * 1-5", t0).expect("weekday 09:00");
        let tm = next / 1000;
        let local = tm.div_euclid(86_400);
        let (y, mo, d) = civil_from_days_full(local);
        assert_eq!((y, mo, d), (2026, 12, 21), "next weekday after Saturday");
        assert_eq!(tm.rem_euclid(86_400), 9 * 3600);
        assert!(next_cron_ms("0 9 * * MON", t0).is_some());
        assert!(next_cron_ms("0 9 * JAN *", t0).is_some());
        assert_eq!(next_cron_ms("0 9 * *", t0), None);
        assert_eq!(next_cron_ms("0 9 L * *", t0), None);
    }

    #[test]
    fn timezone_offsets_and_wall_clock_conversion() {
        // 2026-12-19 09:00 local
        let wall = 1_797_670_800_000i64; // 2026-12-19T09:00Z if offset 0
        assert_eq!(tz_offset_secs("UTC", wall / 1000), Some(0));
        assert_eq!(
            tz_offset_secs("America/New_York", wall / 1000),
            Some(-5 * 3600)
        );
        assert_eq!(tz_offset_secs("Europe/Dublin", wall / 1000), Some(0));
        // Summer time: 2026-07-19 09:00 local
        let summer = 1_784_451_600_000i64;
        assert_eq!(
            tz_offset_secs("America/New_York", summer / 1000),
            Some(-4 * 3600)
        );
        assert_eq!(tz_offset_secs("Europe/Dublin", summer / 1000), Some(3600));
        let ms = parse_instant_tz("2026-12-19T09:00", "America/New_York", 0).unwrap();
        assert_eq!(ms, wall + 5 * 3600 * 1000);
        // explicit offsets are exact regardless of tz
        let explicit =
            parse_instant_tz("2026-12-19T09:00:00+02:00", "America/New_York", 0).unwrap();
        assert_eq!(explicit, wall - 2 * 3600 * 1000);
        // date-only midnight in the zone
        let date = parse_instant_tz("2026-12-19", "America/New_York", 0).unwrap();
        assert_eq!(date, 1_797_638_400_000i64 + 5 * 3600 * 1000);
        assert_eq!(parse_instant_tz("nonsense", "UTC", 0), None);
        assert_eq!(format_rfc3339_ms(ms), "2026-12-19T14:00:00.000Z");
    }
}
