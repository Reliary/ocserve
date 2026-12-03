//! Event bus: byte- AND count-bounded ring with cursor receivers.
//!
//! Contract (captured live, PLAN §3/§4):
//! - frames: {directory, project, payload:{id,type,properties}}
//! - durable types (session.updated, message.updated, message.part.updated)
//!   also get a sync twin {payload:{type:"sync", syncEvent:{id,type:"<t>.1",
//!   seq, aggregateID, data}}}; seq is per-session monotonic
//! - overflow policy: a receiver is told how many frames were evicted and its
//!   cursor advances to the oldest resident frame; stream clients disconnect
//!   and recover via REST snapshot, while fire-and-forget consumers may resume
//!   from the retained ring (bounded by construction — no unbounded queues,
//!   AGENTS §2.3; PLAN §4 divergence note)
//!
//! Why not `tokio::sync::broadcast` (the obvious choice): broadcast is
//! **count**-bounded only. Every `message.part.updated` carries the full part
//! (text included — oc-remote's EventReducer stores these snapshots as the
//! rendered chat, so event text cannot be truncated: audit 2026-10-02), and
//! durable emits publish TWO frames (plain + sync twin). A ring of
//! 1024 × multi-MB frames is a GB-class worst case — the exact unbounded-
//! growth class that OOMs upstream opencode (its per-subscriber
//! `Queue.unbounded` + `offerUnsafe`, event.ts:25). This ring is bounded by
//! **bytes as well as count**, stores each frame serialized ONCE (Arc<str>,
//! instead of a Value clone per receiver), and never blocks the publisher:
//! publish = lock + push + evict + watch notify.
//!
//! Per-connection memory stays O(1 frame in flight): the SSE task holds at
//! most one frame while writing to a stalled TCP socket; when a receiver
//! falls behind the ring, it sees `Lagged` and may disconnect. SSE clients
//! keep the captured disconnect behavior and REST-snapshot on reconnect;
//! fire-and-forget consumers can resume at the oldest retained frame.

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Count bound of the shared ring (was the broadcast cap; kept).
const BUS_CAPACITY: usize = 1024;
/// Byte bound of the shared ring (new). Sized against MEMORY §1's
/// unallocated headroom (~146 MB): ring ≤32 MB + transient per-connection
/// write copies stay inside it. A SINGLE frame larger than the budget is
/// still admitted (content is contract-critical; the ring sheds everything
/// else instead) — worst case = max(BUDGET, largest frame).
pub const RING_BYTE_BUDGET: usize = 32 * 1024 * 1024;

/// Effective byte budget: `OCSERVE_EVENT_RING_MB` (env, SRE tunability) with
/// the documented default above. Read once (poison-free pattern like the
/// stall watchdog).
fn ring_byte_budget() -> usize {
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        std::env::var("OCSERVE_EVENT_RING_MB")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|mb| *mb >= 1)
            .map(|mb| mb * 1024 * 1024)
            .unwrap_or(RING_BYTE_BUDGET)
    })
}

struct RingState {
    /// (seq, serialized frame)
    items: VecDeque<(u64, Arc<str>)>,
    /// last issued seq (0 = none yet)
    next_seq: u64,
    total_bytes: usize,
}

pub struct EventBusInner {
    ring: Mutex<RingState>,
    /// watch channel carrying the latest seq (one slot — never grows)
    head: tokio::sync::watch::Sender<u64>,
    receivers: AtomicUsize,
    /// Set on graceful shutdown so SSE readers end instead of holding the
    /// connection open forever. `axum::serve` waits for every connection, and
    /// an SSE stream never returns on its own; without this a single tailnet
    /// client could push every restart into systemd's 90 s SIGKILL.
    closing: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
pub struct EventBus {
    inner: Arc<EventBusInner>,
}

/// Why `recv()` ended: the receiver fell behind (ring evicted its next
/// frame) or the bus was dropped. Mirrors `broadcast::error::RecvError`
/// so SSE code treats lag the same way it did before (disconnect).
#[derive(Debug, PartialEq, Eq)]
pub enum RecvError {
    Lagged(u64),
    Closed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TryRecvError {
    Empty,
    Lagged(u64),
    Closed,
}

/// Cursor receiver: starts at the head AT SUBSCRIBE TIME (future events
/// only — same semantics as `broadcast::subscribe`). Not `Clone`.
pub struct EventBusReceiver {
    inner: Arc<EventBusInner>,
    last_seq: u64,
    /// already-delivered items spilling out of one ring drain
    pending: VecDeque<String>,
    head_rx: tokio::sync::watch::Receiver<u64>,
}

impl EventBus {
    pub fn new() -> Self {
        let (head, _) = tokio::sync::watch::channel(0u64);
        Self {
            inner: Arc::new(EventBusInner {
                ring: Mutex::new(RingState {
                    items: VecDeque::new(),
                    next_seq: 0,
                    total_bytes: 0,
                }),
                head,
                receivers: AtomicUsize::new(0),
                closing: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    /// Ask every subscriber to end. Idempotent; new subscribers also close
    /// immediately (they see the flag at the top of `recv`).
    pub fn close(&self) {
        self.inner
            .closing
            .store(true, std::sync::atomic::Ordering::Release);
        // Wake receivers parked in `changed()`.
        let seq = self
            .inner
            .ring
            .lock()
            .expect("event ring poisoned")
            .next_seq;
        let _ = self.inner.head.send(seq);
    }

    pub fn is_closing(&self) -> bool {
        self.inner
            .closing
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Live subscriber count (SSE client gauge, SRE §2).
    pub fn subscriber_count(&self) -> usize {
        self.inner.receivers.load(Ordering::Relaxed)
    }

    /// Publish a fully-encoded global-event frame (payload already wrapped).
    /// Never blocks on subscribers: evicts OLDEST frames when the ring
    /// exceeds count or byte bounds (lagging receivers get `Lagged` and may
    /// disconnect — backpressure → disconnect, not stall, not growth).
    pub fn publish(&self, frame: Value) {
        self.publish_str(frame.to_string());
    }

    /// Publish an already-serialized frame (perf dive 2026-10-11): the
    /// prompt path serializes the same props three times per event (persist,
    /// plain frame, sync twin) and the two SSE formats re-parse + re-encode
    /// per subscriber. Keeping the ring items as strings lets every reader
    /// derive its wire format without a Value round-trip.
    pub fn publish_str(&self, bytes: String) {
        let len = bytes.len();
        let mut ring = self.inner.ring.lock().expect("event ring poisoned");
        ring.next_seq += 1;
        let seq = ring.next_seq;
        ring.total_bytes += len;
        ring.items.push_back((seq, Arc::from(bytes)));
        // evict oldest until BOTH bounds hold — but never the sole item
        // (an oversize frame must still reach clients; content is contract)
        while ring.items.len() > 1
            && (ring.items.len() > BUS_CAPACITY || ring.total_bytes > ring_byte_budget())
        {
            let (_, evicted) = ring.items.pop_front().expect("non-empty");
            ring.total_bytes = ring.total_bytes.saturating_sub(evicted.len());
            ocserve_metrics::counter("ocserve_event_ring_evicted_total", 1);
        }
        let depth = ring.items.len() as i64;
        let bytes_now = ring.total_bytes as i64;
        drop(ring);
        ocserve_metrics::gauge("ocserve_event_ring_depth", depth);
        ocserve_metrics::gauge("ocserve_event_ring_bytes", bytes_now);
        let _ = self.inner.head.send(seq);
    }

    /// New receiver for events published AFTER this call.
    pub fn subscribe(&self) -> EventBusReceiver {
        let last_seq = self
            .inner
            .ring
            .lock()
            .expect("event ring poisoned")
            .next_seq;
        let head_rx = self.inner.head.subscribe();
        self.inner.receivers.fetch_add(1, Ordering::Relaxed);
        EventBusReceiver {
            inner: self.inner.clone(),
            last_seq,
            pending: VecDeque::new(),
            head_rx,
        }
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBusReceiver {
    /// Move ring items into `pending` (or report lag). Returns false when
    /// caught up.
    fn drain(&mut self) -> Result<bool, RecvError> {
        let (front, next) = {
            let ring = self.inner.ring.lock().expect("event ring poisoned");
            (
                ring.items.front().map(|(s, _)| *s),
                ring.items
                    .iter()
                    .find(|(s, _)| *s > self.last_seq)
                    .map(|(s, a)| (*s, a.clone())),
            )
        };
        // A gap between the cursor and oldest resident frame means frames
        // were evicted. Report that loss once and move the cursor just before
        // the oldest retained frame, matching broadcast receiver semantics.
        // A caller may disconnect (SSE) or call recv again to resume (plugin
        // event pump); leaving the cursor unchanged makes retrying callers
        // spin on the same Lagged error indefinitely.
        if let Some(front) = front
            && front > self.last_seq + 1
        {
            let skipped = front - self.last_seq - 1;
            self.last_seq = front - 1;
            return Err(RecvError::Lagged(skipped));
        }
        match next {
            Some((s, frame)) => {
                self.last_seq = s;
                // deliver-one-at-a-time like broadcast: exactly one frame per
                // drain so heartbeat fairness is unchanged
                self.pending.push_back(frame.to_string());
                Ok(true)
            }
            None => Ok(false),
        }
    }

    pub async fn recv(&mut self) -> Result<String, RecvError> {
        loop {
            if self
                .inner
                .closing
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(RecvError::Closed);
            }
            if let Some(f) = self.pending.pop_front() {
                return Ok(f);
            }
            match self.drain() {
                Ok(true) => continue, // got the next frame into pending
                Err(e) => return Err(e),
                Ok(false) => {}
            }
            // `changed()` MARKS the value seen when it returns — never call
            // has_changed() in this loop (it doesn't mark → busy spin).
            // A publish between drain-empty and changed() returns instantly.
            if self.head_rx.changed().await.is_err() {
                if let Ok(true) = self.drain() {
                    continue;
                }
                if let Some(f) = self.pending.pop_front() {
                    return Ok(f);
                }
                return Err(RecvError::Closed);
            }
        }
    }

    pub fn try_recv(&mut self) -> Result<String, TryRecvError> {
        if let Some(f) = self.pending.pop_front() {
            return Ok(f);
        }
        match self.drain() {
            Ok(true) => Ok(self.pending.pop_front().expect("drained one")),
            // Closed is unreachable here: the receiver holds an Arc to the
            // inner (sender) for its own lifetime — same practical reality
            // as broadcast with the SSE keepalive holding the bus.
            Ok(false) => Err(TryRecvError::Empty),
            Err(RecvError::Lagged(n)) => Err(TryRecvError::Lagged(n)),
            Err(RecvError::Closed) => Err(TryRecvError::Closed),
        }
    }
}

impl Drop for EventBusReceiver {
    fn drop(&mut self) {
        self.inner.receivers.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Encode a plain domain event frame.
pub fn frame(directory: &str, event_type: &str, properties: Value) -> Value {
    json!({
        "directory": directory,
        "project": "global",
        "payload": {
            "id": crate::ids::evt_id(),
            "type": event_type,
            "properties": normalize_props(event_type, properties)
        }
    })
}

/// Encode a durable domain event frame: the v1 `{directory,project,payload}`
/// envelope plus the v2 durability coordinates inside `payload` (the `/event`
/// and `/global/event` encoders strip them; `/api/event` moves them to the
/// top-level v2 `durable` field).
///
/// Upstream's v2 live events carry `{durable:{aggregateID,seq,version}}`; the
/// durable log carries the same envelope. Our v1 plain frame had no seq (it
/// lived only in the sync twin, which `/api/event` drops), so a v2 client that
/// reads `event.durable.seq` (Paseo does for `session.execution.*`) crashed on
/// the live frame. Emitting the coordinates on the plain frame keeps ONE live
/// v2 event per durable event (no duplicate plain + sync frames) and makes the
/// live id/seq equal to the log row.
pub fn durable_frame(
    directory: &str,
    event_type: &str,
    properties: Value,
    seq: i64,
    session_id: &str,
) -> Value {
    json!({
        "directory": directory,
        "project": "global",
        "payload": {
            "id": format!("evt_{seq}"),
            "type": event_type,
            "properties": normalize_props(event_type, properties),
            "durable": {
                "aggregateID": session_id,
                "seq": seq,
                "version": 1
            }
        }
    })
}

/// Normalize event `properties` to satisfy the frozen contract's required
/// fields for the event type — a single choke point so no emitter can ship a
/// spec-violating payload (the 2026-10-09 TUI crash class: `part.updated`
/// omitted the required `time`). Idempotent: existing values win.
///
/// Only fields the spec marks required but that ocserve does not otherwise
/// carry are injected here; everything else is the emitter's responsibility
/// (and is checked by `bench/events/event-validate.py`, guard rule 19).
pub fn normalize_props(event_type: &str, mut props: Value) -> Value {
    let base = event_type.strip_suffix(".1").unwrap_or(event_type);
    // v1 `message.part.updated` requires {sessionID, part, time}.
    if base == "message.part.updated"
        && props.get("time").is_none()
        && let Value::Object(m) = &mut props
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        m.insert("time".into(), json!(now));
    }
    props
}

/// v2-grammar twin of a v1 live event (V2-PLAN.md P4, L3-lite).
///
/// The v2 client dispatches on `event.type` strings and ignores unknowns, so
/// a v1-only turn is a silent dead UI. This table maps the turn-lifecycle v1
/// events to their v2 grammar equivalents (shapes from
/// `packages/schema/src/session-event.ts`, verified 2026-10-16):
/// - `message.part.updated` text/reasoning/tool → `session.text|reasoning|
///   tool.input` started/delta + `session.tool.called`
/// - `message.updated` (assistant) → `session.step.started`
/// - `session.status` busy/idle → `session.status` (v2 shape)
///
/// `permission.asked` is NOT here: it is durable-only and is projected at the
/// `/api/event` encoder instead (see the note in the body).
///
/// Returns `None` for events with no v2 twin. Deltas are ephemeral
/// (live-only, never persisted — matches upstream's ephemeral Delta defs);
/// lifecycle boundaries are durable (the choke persists them).
/// Unmapped events stay v1-only (the client ignores them, no lie).
pub fn v2_twin(event_type: &str, properties: &Value) -> Option<(String, Value, bool)> {
    // NOTE: no `permission.asked` arm here on purpose. That event is emitted
    // only through `emit_durable`/`emit_durable_http`, and neither calls
    // v2_twin; a twin added here would be unreachable code whose test could
    // never exercise production. The v2 permission *payload* is projected at
    // the `/api/event` encoder (`encode_event_frame` -> permission_request_v2),
    // which is the path the envelope unit test covers.
    let part = properties.get("part")?;
    match event_type {
        "message.part.updated" => {
            let ptype = part.get("type").and_then(|t| t.as_str())?;
            let session_id = properties
                .get("sessionID")
                .or_else(|| part.get("sessionID"))
                .cloned()
                .unwrap_or(json!(""));
            let message_id = part.get("messageID").cloned().unwrap_or(json!(""));
            let text = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
            match ptype {
                "text" if text.is_empty() => Some((
                    "session.text.started".into(),
                    json!({"sessionID": session_id, "assistantMessageID": message_id, "ordinal": 0}),
                    true,
                )),
                "text" => Some((
                    "session.text.delta".into(),
                    json!({"sessionID": session_id, "assistantMessageID": message_id, "ordinal": 0, "delta": text}),
                    false,
                )),
                "reasoning" if text.is_empty() => Some((
                    "session.reasoning.started".into(),
                    json!({"sessionID": session_id, "assistantMessageID": message_id, "ordinal": 0}),
                    true,
                )),
                "reasoning" => Some((
                    "session.reasoning.delta".into(),
                    json!({"sessionID": session_id, "assistantMessageID": message_id, "ordinal": 0, "delta": text}),
                    false,
                )),
                "tool" => {
                    let state = part.get("state").cloned().unwrap_or(json!({}));
                    let status = state
                        .get("status")
                        .and_then(|s| s.as_str())
                        .unwrap_or("running");
                    if status == "running" {
                        Some((
                            "session.tool.called".into(),
                            json!({"sessionID": session_id, "assistantMessageID": message_id,
                                   "id": part.get("callID").cloned().unwrap_or(json!("")),
                                   "name": part.get("tool").cloned().unwrap_or(json!(""))}),
                            true,
                        ))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Project ocserve's v1 permission-gate value into the frozen v2
/// `Permission.Request` shape. The gate is shared by both API families, so
/// keep its stored request untouched and apply this only at v2 boundaries.
pub fn permission_request_v2(request: &Value) -> Value {
    let mut projected = serde_json::Map::new();
    projected.insert(
        "id".into(),
        request
            .get("id")
            .and_then(Value::as_str)
            .map(Value::from)
            .unwrap_or_else(|| json!("")),
    );
    projected.insert(
        "sessionID".into(),
        request
            .get("sessionID")
            .and_then(Value::as_str)
            .map(Value::from)
            .unwrap_or_else(|| json!("")),
    );
    projected.insert(
        "action".into(),
        request
            .get("action")
            .filter(|value| value.is_string())
            .or_else(|| request.get("permission"))
            .and_then(Value::as_str)
            .map(Value::from)
            .unwrap_or_else(|| json!("")),
    );
    projected.insert(
        "resources".into(),
        request
            .get("resources")
            .or_else(|| request.get("patterns"))
            .and_then(project_permission_strings)
            .unwrap_or_else(|| json!([])),
    );

    if let Some(save) = request
        .get("save")
        .or_else(|| request.get("always"))
        .and_then(project_permission_strings)
    {
        projected.insert("save".into(), save);
    }
    if let Some(metadata) = request.get("metadata").filter(|value| value.is_object()) {
        projected.insert("metadata".into(), metadata.clone());
    }
    if let Some(message) = request.get("message").filter(|value| value.is_string()) {
        projected.insert("message".into(), message.clone());
    }
    if let Some(source) = request
        .get("source")
        .filter(|value| value.get("type").and_then(Value::as_str) == Some("tool"))
    {
        let mut source_out = serde_json::Map::new();
        source_out.insert("type".into(), json!("tool"));
        for key in ["messageID", "id"] {
            if let Some(value) = source.get(key).filter(|value| value.is_string()) {
                source_out.insert(key.into(), value.clone());
            }
        }
        if source_out.len() == 3 {
            projected.insert("source".into(), Value::Object(source_out));
        }
    } else if let Some(tool) = request.get("tool").filter(|value| value.is_object()) {
        let message_id = tool.get("messageID").and_then(Value::as_str);
        let call_id = tool.get("callID").and_then(Value::as_str);
        if let (Some(message_id), Some(call_id)) = (message_id, call_id) {
            projected.insert(
                "source".into(),
                json!({"type": "tool", "messageID": message_id, "id": call_id}),
            );
        }
    }
    Value::Object(projected)
}

/// Project a shared gate value into the frozen v1 `PermissionRequest` shape.
/// V2 creates can share the gate with v1 callers, so v1 reads must translate
/// action/resources/save back and strip v2-only fields before serialization.
pub fn permission_request_v1(request: &Value) -> Value {
    let mut projected = serde_json::Map::new();
    for key in ["id", "sessionID"] {
        projected.insert(
            key.into(),
            request
                .get(key)
                .filter(|value| value.is_string())
                .cloned()
                .unwrap_or_else(|| json!("")),
        );
    }
    projected.insert(
        "permission".into(),
        request
            .get("permission")
            .filter(|value| value.is_string())
            .or_else(|| request.get("action"))
            .filter(|value| value.is_string())
            .cloned()
            .unwrap_or_else(|| json!("")),
    );
    for (output, sources) in [
        ("patterns", ["patterns", "resources"]),
        ("always", ["always", "save"]),
    ] {
        let value = sources
            .iter()
            .find_map(|key| request.get(*key).and_then(project_permission_strings))
            .unwrap_or_else(|| json!([]));
        projected.insert(output.into(), value);
    }
    projected.insert(
        "metadata".into(),
        request
            .get("metadata")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| json!({})),
    );

    let tool = request
        .get("tool")
        .filter(|value| value.is_object())
        .cloned()
        .or_else(|| {
            let source = request.get("source").filter(|value| value.is_object())?;
            if source.get("type")?.as_str()? != "tool" {
                return None;
            }
            let message_id = source.get("messageID").and_then(Value::as_str)?;
            let call_id = source.get("id").and_then(Value::as_str)?;
            Some(json!({
                "messageID": message_id,
                "callID": call_id,
            }))
        });
    if let Some(tool) = tool {
        let mut tool_out = serde_json::Map::new();
        for key in ["messageID", "callID"] {
            if let Some(value) = tool.get(key).filter(|value| value.is_string()) {
                tool_out.insert(key.into(), value.clone());
            }
        }
        if tool_out.len() == 2 {
            projected.insert("tool".into(), Value::Object(tool_out));
        }
    }
    Value::Object(projected)
}

/// Keep permission string-array fields wire-valid even if a legacy or
/// malformed gate value reaches a projector.
fn project_permission_strings(value: &Value) -> Option<Value> {
    let values = value.as_array()?;
    Some(Value::Array(
        values
            .iter()
            .filter_map(Value::as_str)
            .map(Value::from)
            .collect(),
    ))
}

/// Encode a v2-grammar live frame (`{id,type,data}` — the `/api/event`
/// envelope; `data` is the frozen V2 field name).
pub fn frame_v2(event_type: &str, data: Value) -> Value {
    json!({
        "id": crate::ids::evt_id(),
        "type": event_type,
        "data": data,
    })
}

/// Encode a sync-twin frame (EventReducer consumption): the payload is a
/// `sync` envelope wrapping the original event with a per-session seq.
pub fn sync_frame(
    directory: &str,
    event_type: &str,
    properties: Value,
    seq: u64,
    session_id: &str,
) -> Value {
    json!({
        "directory": directory,
        "project": "global",
        "payload": {
            "type": "sync",
            "syncEvent": {
                "id": crate::ids::evt_id(),
                "type": format!("{event_type}.1"),
                "seq": seq,
                "aggregateID": session_id,
                "data": properties
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn frame_shape_matches_capture() {
        let f = frame("/x", "session.idle", json!({"sessionID": "ses_1"}));
        assert_eq!(f["directory"], "/x");
        assert_eq!(f["project"], "global");
        assert_eq!(f["payload"]["type"], "session.idle");
        assert_eq!(f["payload"]["properties"]["sessionID"], "ses_1");
        assert!(f["payload"]["id"].as_str().unwrap().starts_with("evt_"));
    }

    /// v2 twins (V2-PLAN.md P4): v1 part events map to v2 grammar; unmapped
    /// events stay None (v1-only, client-ignored — never a fabricated twin).
    #[test]
    fn v2_twin_maps_lifecycle_and_nothing_else() {
        let part = |t: &str, text: &str| {
            json!({"sessionID": "s", "part": {
                "type": t, "id": "p", "text": text,
                "sessionID": "s", "messageID": "m",
            }})
        };
        // empty text = started (durable), non-empty = delta (ephemeral).
        let (ty, data, durable) = v2_twin("message.part.updated", &part("text", "")).unwrap();
        assert_eq!((ty.as_str(), durable), ("session.text.started", true));
        assert_eq!(data["assistantMessageID"], "m");
        let (ty, data, durable) = v2_twin("message.part.updated", &part("text", "hi")).unwrap();
        assert_eq!((ty.as_str(), durable), ("session.text.delta", false));
        assert_eq!(data["delta"], "hi");
        let (ty, _, _) = v2_twin("message.part.updated", &part("reasoning", "")).unwrap();
        assert_eq!(ty, "session.reasoning.started");
        let (ty, _, _) = v2_twin("message.part.updated", &part("reasoning", "h")).unwrap();
        assert_eq!(ty, "session.reasoning.delta");
        // running tool → called (durable); completed tool → None (its
        // completion lands via step.ended, not a twin).
        let (ty, data, durable) = v2_twin(
            "message.part.updated",
            &json!({"sessionID": "s", "part": {
                "type": "tool", "callID": "c", "tool": "read",
                "sessionID": "s", "messageID": "m",
                "state": {"status": "running", "input": {}},
            }}),
        )
        .unwrap();
        assert_eq!((ty.as_str(), durable), ("session.tool.called", true));
        assert_eq!(data["name"], "read");
        // unmapped: no twin, never fabricated.
        assert!(v2_twin("session.updated", &json!({})).is_none());
        // permission.asked is durable-only (emit_durable/emit_durable_http never
        // call v2_twin); its v2 shape is projected by the /api/event encoder.
        // Asserting None here keeps a dead arm from being re-added: if someone
        // maps it here again, this reds and the encoder test is the real proof.
        assert!(v2_twin("permission.asked", &json!({"id": "per_1"})).is_none());
        assert!(v2_twin("message.part.updated", &json!({"part": {"type": "patch"}})).is_none());
        // CONTROL: map patch parts to a twin → the last assertion reds.
    }

    #[test]
    fn permission_request_projects_v2_gate_values_into_the_v1_schema() {
        let request = json!({
            "id": "per_v2",
            "sessionID": "ses_v2",
            "action": "webfetch",
            "resources": ["https://example.test"],
            "save": ["https://example.test"],
            "metadata": {"url": "https://example.test"},
            "source": {"type": "tool", "messageID": "msg_1", "id": "call_1"},
            "agent": "private-agent",
        });
        let projected = permission_request_v1(&request);
        assert_eq!(
            projected,
            json!({
                "id": "per_v2",
                "sessionID": "ses_v2",
                "permission": "webfetch",
                "patterns": ["https://example.test"],
                "always": ["https://example.test"],
                "metadata": {"url": "https://example.test"},
                "tool": {"messageID": "msg_1", "callID": "call_1"},
            })
        );
        // Negative control: passing the stored value through leaks `action`,
        // `resources`, and `source` and omits required v1 `permission`.
    }

    #[test]
    fn v2_permission_projection_drops_malformed_fields_and_source_types() {
        let request = json!({
            "id": "per_v2",
            "sessionID": "ses_v2",
            "action": "webfetch",
            "resources": ["https://example.test", 7],
            "save": [false],
            "metadata": "not-an-object",
            "source": {"type": "user", "messageID": "msg_1", "id": "call_1"},
            "message": 3,
        });

        let projected = permission_request_v2(&request);
        assert_eq!(projected["resources"], json!(["https://example.test"]));
        assert_eq!(projected["save"], json!([]));
        assert!(projected.get("metadata").is_none());
        assert!(projected.get("source").is_none());
        assert!(projected.get("message").is_none());
        // Negative control: passing array elements through and copying any
        // string source.type makes these assertions violate Permission.Request.
    }

    /// normalize_props injects the required `time` on message.part.updated
    /// (spec Event.message.part.updated requires {sessionID, part, time});
    /// ocserve omitted it → the 2026-10-09 TUI crash class. Idempotent.
    #[test]
    fn normalize_injects_part_time() {
        let p = normalize_props(
            "message.part.updated",
            json!({"sessionID": "ses_1", "part": {"id": "prt_1"}}),
        );
        assert!(p["time"].is_number(), "time injected: {p}");
        // idempotent: an existing time wins
        let p2 = normalize_props(
            "message.part.updated",
            json!({"sessionID": "ses_1", "part": {}, "time": 7}),
        );
        assert_eq!(p2["time"], 7);
        // sync twin suffix resolves to the same base type
        let p3 = normalize_props("message.part.updated.1", json!({"part": {}}));
        assert!(p3["time"].is_number());
        // other types untouched
        let p4 = normalize_props("session.idle", json!({"sessionID": "ses_1"}));
        assert!(p4.get("time").is_none());
    }

    #[test]
    fn sync_frame_shape_matches_capture() {
        let f = sync_frame(
            "/x",
            "message.updated",
            json!({"sessionID": "ses_1"}),
            7,
            "ses_1",
        );
        let se = &f["payload"]["syncEvent"];
        assert_eq!(se["type"], "message.updated.1");
        assert_eq!(se["seq"], 7);
        assert_eq!(se["aggregateID"], "ses_1");
        assert_eq!(se["data"]["sessionID"], "ses_1");
    }

    #[tokio::test]
    async fn bus_delivers_and_bounds_by_count() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        bus.publish(frame("/x", "session.idle", json!({})));
        let got = rx.recv().await.unwrap();
        let v: Value = serde_json::from_str(&got).unwrap();
        assert_eq!(v["payload"]["type"], "session.idle");
        // Overflow is reported, and retrying consumers resume from the oldest
        // retained frame; SSE callers still choose to disconnect.
        for _ in 0..2000 {
            bus.publish(frame("/x", "session.status", json!({})));
        }
        match rx.recv().await {
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            e => panic!("unexpected bus result: {e:?}"),
        }
    }

    #[tokio::test]
    async fn lagged_receiver_advances_to_oldest_retained_frame() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let burst = BUS_CAPACITY + 64;
        for index in 0..burst {
            bus.publish(frame("/x", "session.status", json!({"index": index})));
        }

        assert_eq!(rx.recv().await, Err(RecvError::Lagged(64)));

        let oldest = rx
            .recv()
            .await
            .expect("receiver should resume at the oldest retained frame");
        let oldest: Value = serde_json::from_str(&oldest).expect("frame JSON");
        assert_eq!(oldest["payload"]["properties"]["index"], json!(64));
    }

    /// NEGATIVE-CONTROL pair for the byte bound: publishing frames that
    /// would blow the count bound's byte budget must evict (depth AND bytes
    /// stay ≤ budget) — remove the eviction condition and this fails.
    #[tokio::test]
    async fn ring_is_byte_bounded_not_just_count_bounded() {
        let bus = EventBus::new();
        // one 16 MB frame ×4 = 64 MB > 32 MB budget (count stays under1024)
        let big = "x".repeat(16 * 1024 * 1024);
        for i in 0..4 {
            bus.publish(frame(
                "/x",
                "message.part.updated",
                json!({"i": i, "big": big}),
            ));
        }
        let ring = bus.inner.ring.lock().unwrap();
        assert!(
            ring.total_bytes <= RING_BYTE_BUDGET,
            "ring bytes {} exceeded budget",
            ring.total_bytes
        );
        assert!(
            ring.items.len() < 4,
            "oversize frames must evict: depth {}",
            ring.items.len()
        );
        // newest frame survives
        let last = ring.items.back().unwrap();
        assert_eq!(last.0, ring.next_seq, "newest frame kept");
    }

    /// An oversize frame (larger than the whole budget) is still admitted
    /// (content contract) and evicts everything else — bounded BY it.
    #[tokio::test]
    async fn single_oversize_frame_admitted_alone() {
        let bus = EventBus::new();
        for i in 0..5 {
            bus.publish(frame("/x", "t", json!({"i": i})));
        }
        let huge = "y".repeat(RING_BYTE_BUDGET + 1024);
        bus.publish(frame("/x", "message.part.updated", json!({"big": huge})));
        let ring = bus.inner.ring.lock().unwrap();
        assert_eq!(
            ring.items.len(),
            1,
            "everything else shed for the oversize frame"
        );
        assert!(ring.total_bytes > RING_BYTE_BUDGET);
    }

    /// The publisher never blocks on slow subscribers: no receiver drains
    /// anything and publishes still complete promptly (the upstream OOM
    /// pattern is offering into unbounded per-subscriber queues instead).
    #[tokio::test]
    async fn publisher_never_blocks_on_stalled_receivers() {
        let bus = EventBus::new();
        let _slow: Vec<_> = (0..8).map(|_| bus.subscribe()).collect();
        let t0 = std::time::Instant::now();
        for _ in 0..5000 {
            bus.publish(frame(
                "/x",
                "message.part.updated",
                json!({"pad": "z".repeat(1024)}),
            ));
        }
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "publish loop took {:?}",
            t0.elapsed()
        );
        // stalled receivers are lagging, not growing: ring stays bounded
        let ring = bus.inner.ring.lock().unwrap();
        assert!(ring.items.len() <= BUS_CAPACITY);
        assert!(ring.total_bytes <= RING_BYTE_BUDGET);
    }

    #[tokio::test]
    async fn close_ends_a_live_subscriber() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        assert!(!bus.is_closing());
        // A subscriber parked waiting for the next frame must wake on close:
        // otherwise `axum::serve` waits forever for the SSE connection and a
        // single client can force a SIGKILL at systemd's 90 s timeout.
        let waiter = tokio::spawn(async move { rx.recv().await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        bus.close();
        let out = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("recv did not wake on close")
            .expect("join");
        assert_eq!(out, Err(RecvError::Closed));
        // Idempotent, and new subscribers close immediately.
        bus.close();
        let mut late = bus.subscribe();
        assert_eq!(late.recv().await, Err(RecvError::Closed));
    }

    #[tokio::test]
    async fn subscribe_only_sees_future_and_try_recv_roundtrips() {
        let bus = EventBus::new();
        bus.publish(frame("/x", "old", json!({})));
        let mut rx = bus.subscribe();
        assert!(
            matches!(rx.try_recv(), Err(TryRecvError::Empty)),
            "subscribe is future-only (broadcast parity)"
        );
        bus.publish(frame("/x", "new", json!({})));
        let got = rx.try_recv().unwrap();
        assert!(got.contains("\"type\": \"new\"") || got.contains("\"type\":\"new\""));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(bus.subscriber_count(), 1);
        drop(rx);
        assert_eq!(bus.subscriber_count(), 0);
    }
}

#[cfg(test)]
mod unfold_tests {
    use super::*;
    use std::time::Duration;

    /// Replicates ocserve-http's SSE merge loop under paused time.
    #[tokio::test(start_paused = true)]
    async fn heartbeat_emits_at_10s_and_stream_stays_open() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let mut next_hb = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut got_hb = false;
        for _ in 0..3 {
            let dur = next_hb.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(dur.max(Duration::from_millis(1)), rx.recv()).await {
                Ok(Ok(_frame)) => panic!("unexpected frame"),
                Ok(Err(e)) => panic!("recv errored: {e:?}"),
                Err(_elapsed) => {
                    got_hb = true;
                    next_hb += Duration::from_secs(10);
                }
            }
        }
        assert!(got_hb, "heartbeat fired");
        // frames still flow after the heartbeats
        bus.publish(frame("/x", "after", json!({})));
        let got = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("frame arrives")
            .expect("not lagged");
        assert!(got.contains("after"));
    }
}
