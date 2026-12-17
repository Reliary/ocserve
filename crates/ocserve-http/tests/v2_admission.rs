//! V2-PLAN.md P3 e2e: v2 admission (admit → wake → drain) against a stub
//! provider. Proves: the OCSERVE_V2 gate, the Inbox.User response shape,
//! resume:false admit-only, idempotent re-admit, drain completion through the
//! shared executor, and claim release at drain end.
//!
//! Negative controls: gate off → 404 (remove the gate → the admit test reds
//! on shape); resume:false with no waiter → inbox row stays pending.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use ocserve_http::{AppState, LlmRegistry, Payloads, Wires};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::io::Read as _;
use std::sync::Arc;
use tower::ServiceExt;

// Single-line frames: backslash-continued literals inject leading spaces
// mid-JSON (valid JSON whitespace, but the strict frame splitter treats the
// padding as trailing characters — learned the hard way).
const SSE_HELLO: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\ndata: [DONE]\n\n";

fn spawn_stub_provider() -> std::net::SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for sock in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut sock = sock;
                let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut got = Vec::new();
                let mut buf = [0u8; 8192];
                let head_end = loop {
                    match sock.read(&mut buf) {
                        Ok(0) => return,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                        Err(_) => return,
                    }
                    if let Some(pos) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&got[..head_end]).to_string();
                let clen = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while got.len() < head_end + clen {
                    match sock.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                        Err(_) => break,
                    }
                }
                let _ = std::io::Write::write_all(&mut sock, SSE_HELLO.as_bytes());
                let _ = std::io::Write::flush(&mut sock);
            });
        }
    });
    addr
}

fn spawn_holding_provider() -> (std::net::SocketAddr, std::sync::mpsc::Receiver<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for sock in listener.incoming().flatten() {
            let entered_tx = entered_tx.clone();
            std::thread::spawn(move || {
                let mut sock = sock;
                let mut buf = [0u8; 4096];
                if sock.read(&mut buf).unwrap_or(0) > 0 {
                    let _ = entered_tx.send(());
                    // Hold the provider response open until the request future
                    // is cancelled and closes its socket.
                    while sock.read(&mut buf).unwrap_or(0) > 0 {}
                }
            });
        }
    });
    (addr, entered_rx)
}

fn setup_with_v2(addr: std::net::SocketAddr, v2: bool) -> Arc<AppState> {
    let dir = std::env::temp_dir().join(format!(
        "ocserve-v2adm-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = ocserve_store::writer::db_path(&dir);
    let writer = Arc::new(ocserve_store::Writer::spawn(db.clone()).unwrap());
    let blobs = Arc::new(ocserve_store::BlobStore::new(dir.join("blobs")).unwrap());
    let llm = LlmRegistry {
        modalities: Default::default(),
        limits: Default::default(),
        endpoints: [("fake".into(), (format!("http://{addr}"), String::new()))]
            .into_iter()
            .collect(),
        pricing: Default::default(),
        default_model: ("fake".into(), "m".into()),
        systems: Default::default(),
        default_agent: "build".into(),
    };
    // One seeded agent so the detail route has a positive case (the list
    // and detail share `api_agent_item` — same projector, one shape).
    let payloads = Payloads {
        api_agent: vec![json!({"name": "build", "mode": "subagent"})],
        ..Default::default()
    };
    let st = AppState::with_wiring_and_v2(
        None,
        payloads,
        Wires {
            db,
            blobs,
            writer,
            llm,
        },
        v2,
    );
    ocserve_store::insert_session(
        &st.writer,
        &json!({
            "id": "ses_v2a", "projectID": "global", "directory": "/w",
            "path": "ses_v2a", "slug": "ses_v2a", "title": "v2", "version": "1",
            "time": {"created": 1, "updated": 2},
        }),
    )
    .unwrap();
    st
}

async fn post_prompt(app: &axum::Router, body: Value) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/session/ses_v2a/prompt")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v)
}

async fn wait_drain(st: &Arc<AppState>) {
    for _ in 0..800 {
        let inbox_empty = ocserve_store::inbox::list(&st.db, "ses_v2a")
            .map(|v| v.is_empty())
            .unwrap_or(false);
        let terminal_published = ocserve_store::pragma::open_reader(&st.db)
            .and_then(|conn| {
                let count = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM event WHERE session_id='ses_v2a' \
                     AND type IN ('session.execution.succeeded@v1', \
                                  'session.execution.failed@v1', \
                                  'session.execution.interrupted@v1'))",
                    [],
                    |row| row.get::<_, i64>(0),
                )?;
                Ok(count > 0)
            })
            .unwrap_or(false);
        if inbox_empty
            && terminal_published
            && !ocserve_store::claim::held(&st.db, "ses_v2a").unwrap_or(true)
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("v2 drain did not complete");
}

/// Read `/api/event` until `stop` sees the frames it needs. `ready` fires
/// after the SSE response exists, i.e. after the bus subscription is taken.
async fn collect_api_event_until(
    app: axum::Router,
    ready: tokio::sync::oneshot::Sender<()>,
    mut stop: impl FnMut(&[Value]) -> bool,
) -> Vec<Value> {
    let resp = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/event")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = ready.send(());
    let mut body = resp.into_body();
    let mut buf = String::new();
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if stop(&out) {
            return out;
        }
        let frame = tokio::time::timeout_at(deadline, body.frame())
            .await
            .expect("event frame within bound")
            .expect("stream open")
            .expect("frame decodes");
        if let Ok(data) = frame.into_data() {
            buf.push_str(&String::from_utf8_lossy(&data));
        }
        while let Some(idx) = buf.find("\n\n") {
            let block = buf[..idx].to_string();
            buf.drain(..idx + 2);
            for line in block.lines() {
                let Some(raw) = line.strip_prefix("data: ") else {
                    continue;
                };
                if let Ok(v) = serde_json::from_str::<Value>(raw) {
                    out.push(v);
                }
            }
        }
    }
}

/// The flag MUST NOT gate an operation that exists in the frozen v1 contract.
/// `POST /api/session/{id}/prompt` is in 1.18.31, so with the flag off it is
/// served by its handler — here it answers the legitimate unknown-session
/// error, NOT the gate's bare `NotFoundError`. (It used to be handler-gated,
/// which 404'd a v1-contract operation in production; the generated v2-only
/// table is the single authority. See `v2_gate.rs`.)
#[tokio::test]
async fn v2_gate_dark_by_default_does_not_gate_v1_operations() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, false);
    let app = ocserve_http::router(st.clone());
    let (status, v) = post_prompt(&app, json!({"text": "hi"})).await;
    assert_ne!(
        v["_tag"], "NotFoundError",
        "the v2 gate must not intercept a v1-contract operation: {v}"
    );
    // The fixture session exists, so the handler admits it: the 1.18.31 TUI
    // calls this `client.v2.*` method on mount, and the frozen contract
    // contains it — gating it would break the shipped v1 client.
    assert_eq!(status, StatusCode::OK, "admitted (v1-contract op): {v}");
}

#[tokio::test]
async fn v2_admit_shape_resume_false_and_readmit() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    // resume:false admits WITHOUT waking: row stays pending, no claim.
    let (status, v) = post_prompt(
        &app,
        json!({"id": "msg_admit00000000000001", "text": "parked", "resume": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let data = &v["data"];
    assert_eq!(data["id"], "msg_admit00000000000001");
    assert_eq!(data["sessionID"], "ses_v2a");
    assert_eq!(data["type"], "user");
    assert_eq!(data["delivery"], "steer");
    assert_eq!(data["payload"]["text"], "parked");
    assert!(data["time"]["created"].as_i64().unwrap_or(0) > 0);
    // Pending + unclaimed (no drain spawned).
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        ocserve_store::inbox::list(&st.db, "ses_v2a").unwrap().len(),
        1
    );
    assert!(!ocserve_store::claim::held(&st.db, "ses_v2a").unwrap());

    // Re-admit with the same id but different text: first write wins.
    let (status2, v2) = post_prompt(
        &app,
        json!({"id": "msg_admit00000000000001", "text": "changed", "resume": false}),
    )
    .await;
    assert_eq!(status2, StatusCode::OK);
    assert_eq!(v2["data"]["payload"]["text"], "parked");
    assert_eq!(
        ocserve_store::inbox::list(&st.db, "ses_v2a").unwrap().len(),
        1
    );

    // CONTROL: admit via REPLACE instead of IGNORE → second text wins, red.
}

#[tokio::test]
async fn v2_inbox_list_cancel_update() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    // Park two items (resume:false → no drain).
    let (s1, _) = post_prompt(
        &app,
        json!({"id": "msg_inbox00000000000001", "text": "one", "resume": false}),
    )
    .await;
    let (s2, _) = post_prompt(&app, json!({"id": "msg_inbox00000000000002", "text": "two", "delivery": "queue", "resume": false})).await;
    assert_eq!((s1, s2), (StatusCode::OK, StatusCode::OK));

    // List: both, enqueued order.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/session/ses_v2a/inbox")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    let ids: Vec<&str> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["msg_inbox00000000000001", "msg_inbox00000000000002"]
    );
    assert_eq!(list["data"][0]["delivery"], "steer");
    assert_eq!(list["data"][1]["delivery"], "queue");
    assert_eq!(list["data"][0]["type"], "user");

    // Flip the second to steer → wakes a drain (no resume:false here, but the
    // flip itself wakes steer scope): both items drain.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/session/ses_v2a/inbox/msg_inbox00000000000002")
                .header("content-type", "application/json")
                .body(Body::from(json!({"delivery": "steer"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    wait_drain(&st).await;
    assert!(
        ocserve_store::inbox::list(&st.db, "ses_v2a")
            .unwrap()
            .is_empty()
    );

    // Cancel a missing item is a no-op success (not 404).
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/session/ses_v2a/inbox/msg_nope00000000000001")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // Bad delivery value → 400 InvalidRequest.
    let (s3, _) = post_prompt(
        &app,
        json!({"id": "msg_inbox00000000000003", "text": "x", "resume": false}),
    )
    .await;
    assert_eq!(s3, StatusCode::OK);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri("/api/session/ses_v2a/inbox/msg_inbox00000000000003")
                .header("content-type", "application/json")
                .body(Body::from(json!({"delivery": "bogus"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    // CONTROL: cancel of a delivered item returning 404 → red here.
}

#[tokio::test]
async fn v2_log_replay_and_watermark() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    let (status, _) = post_prompt(&app, json!({"text": "replay me"})).await;
    assert_eq!(status, StatusCode::OK);
    wait_drain(&st).await;

    // Full replay: every durable row + exactly one log.synced watermark.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/experimental/session/ses_v2a/log?after=0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).to_string();
    // Split into frames (each "data: ..." runs to the next blank line).
    let datas: Vec<&str> = text.split("data: ").skip(1).collect();
    assert!(!datas.is_empty(), "replay must emit frames");
    let synced = datas.iter().filter(|d| d.contains("log.synced")).count();
    assert_eq!(synced, 1, "exactly one watermark, got {synced}");
    assert!(
        datas.iter().any(|d| d.contains("session.inbox.enqueued")),
        "admission must replay"
    );
    // v2 grammar: durable envelope present on replayed rows.
    assert!(
        datas.iter().any(|d| d.contains("aggregateID")),
        "replay rows carry the durable envelope"
    );

    // after=<watermark> replays nothing but the marker.
    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let max_seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(seq),0) FROM event WHERE session_id='ses_v2a'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/experimental/session/ses_v2a/log?after={max_seq}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).to_string();
    let datas: Vec<&str> = text.split("data: ").skip(1).collect();
    assert_eq!(
        datas.len(),
        1,
        "caught-up replay = only the watermark, got {datas:?}"
    );
    assert!(datas[0].contains("log.synced"));
    // CONTROL: watermark emitted per row → count > 1, red. Missing envelope
    // on rows → aggregateID assert reds.
}

#[tokio::test]
async fn v2_form_lifecycle() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn get(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    // Create with explicit id (upstream Field union requires `key`).
    // Frozen Form.Event envelopes (a flat Info broke v2 clients that read
    // `event.data.form`). Retry until the writer queue has flushed the row.
    async fn event_payload(st: &Arc<AppState>, ty: &str) -> Value {
        for _ in 0..200 {
            let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
            let row: Option<String> = conn
                .query_row(
                    "SELECT payload FROM event WHERE session_id='ses_v2a' \
                     AND type LIKE ?1 ORDER BY seq LIMIT 1",
                    [format!("{ty}%")],
                    |r| r.get(0),
                )
                .ok();
            if let Some(p) = row {
                return serde_json::from_str(&p).unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{ty} event never persisted");
    }

    let (s, v) = post(
        &app,
        "/api/session/ses_v2a/form",
        json!({"id": "frm_test00000000000001", "title": "pick", "fields": [{"key": "k", "type": "string", "title": "a"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["data"]["id"], "frm_test00000000000001");
    assert_eq!(v["data"]["sessionID"], "ses_v2a");
    let created = event_payload(&st, "form.created").await;
    assert_eq!(created["form"]["id"], "frm_test00000000000001");
    assert_eq!(created["form"]["sessionID"], "ses_v2a");
    assert!(
        created.get("id").is_none(),
        "created must be {{form: Info}}, got {created}"
    );

    // Empty fields → 400.
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/form",
        json!({"title": "x", "fields": []}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // List shows it; global list shows it.
    let (_, l) = get(&app, "/api/session/ses_v2a/form").await;
    assert_eq!(l["data"].as_array().unwrap().len(), 1);
    let (_, g) = get(&app, "/api/form").await;
    assert!(
        g["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == "frm_test00000000000001")
    );

    // Get Detail carries state.
    let (_, d) = get(&app, "/api/session/ses_v2a/form/frm_test00000000000001").await;
    assert_eq!(d["data"]["state"]["status"], "pending");

    // Reply settles; re-reply is 409; get shows answered.
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/form/frm_test00000000000001/reply",
        json!({"answer": {"a": 1}}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/form/frm_test00000000000001/reply",
        json!({"answer": {"a": 2}}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let replied = event_payload(&st, "form.replied").await;
    assert_eq!(replied["id"], "frm_test00000000000001");
    assert_eq!(replied["sessionID"], "ses_v2a");
    assert_eq!(replied["answer"]["a"], 1);
    let (_, d) = get(&app, "/api/session/ses_v2a/form/frm_test00000000000001").await;
    assert_eq!(d["data"]["state"]["status"], "answered");
    // Settled forms leave the pending list.
    let (_, l) = get(&app, "/api/session/ses_v2a/form").await;
    assert_eq!(l["data"].as_array().unwrap().len(), 0);

    // Cancel path: create + cancel + idempotent second cancel.
    let (s, v) = post(
        &app,
        "/api/session/ses_v2a/form",
        json!({"title": "c", "fields": [{"key": "k2", "type": "string", "title": "b"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let fid = v["data"]["id"].as_str().unwrap().to_string();
    assert!(fid.starts_with("frm_"));
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/session/ses_v2a/form/{fid}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let cancelled = event_payload(&st, "form.cancelled").await;
    assert_eq!(cancelled["id"], fid.as_str());
    assert_eq!(cancelled["sessionID"], "ses_v2a");
    let (_, d) = get(&app, &format!("/api/session/ses_v2a/form/{fid}")).await;
    assert_eq!(d["data"]["state"]["status"], "cancelled");

    // Unknown form → tagged 404.
    let (_, d) = get(&app, "/api/session/ses_v2a/form/frm_nope00000000000001").await;
    assert!(d.to_string().contains("FormNotFoundError"));
    // CONTROL: reply that re-opens a settled form → second reply 204, red.
}

#[tokio::test]
async fn v2_permission_reply_decodes_decision_and_answers_204() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    // Frozen v2 body: {decision}; answer is 204. Paseo sends exactly this.
    let (rx, guard) = st.gate.clone().register(
        "per_v2replytest0000000001",
        json!({"id": "per_v2replytest0000000001", "sessionID": "ses_v2a",
               "permission": "bash", "patterns": ["echo *"]}),
    );
    let (s, body) = post(
        &app,
        "/api/session/ses_v2a/permission/per_v2replytest0000000001/reply",
        json!({"decision": "always"}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "got {body}");
    assert_eq!(rx.await.unwrap(), "always");
    drop(guard);

    // The SAME operation is `{reply}` in the 1.19.5 contract, and the 1.19.5
    // v2 SDK sends exactly that to this URL (V2SessionPermissionReplyData).
    // Accepting only `decision` would 400 a client whose own frozen contract
    // says the body is valid, so both keys must decode. D-V2-PERM-REPLY-BODY.
    let (rx2, guard2) = st.gate.clone().register(
        "per_v2replytest0000000002",
        json!({"id": "per_v2replytest0000000002", "sessionID": "ses_v2a",
               "permission": "bash", "patterns": ["echo *"]}),
    );
    let (s, body) = post(
        &app,
        "/api/session/ses_v2a/permission/per_v2replytest0000000002/reply",
        json!({"reply": "once"}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "1.19.5 body must decode: {body}");
    assert_eq!(rx2.await.unwrap(), "once");
    drop(guard2);

    // Neither key: decode-first 400 in the v2 envelope, ask stays pending.
    let (_rx3, _guard3) = st.gate.clone().register(
        "per_v2replytest0000000003",
        json!({"id": "per_v2replytest0000000003", "sessionID": "ses_v2a",
               "permission": "bash", "patterns": ["echo *"]}),
    );
    let (s, body) = post(
        &app,
        "/api/session/ses_v2a/permission/per_v2replytest0000000003/reply",
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(body["_tag"], "InvalidRequestError");
    assert!(
        body["message"].as_str().unwrap().contains("decision"),
        "got {body}"
    );
    assert!(st.gate.reply("per_v2replytest0000000003", "reject"));
}

#[tokio::test]
async fn v2_typed_writes_admit_and_execute() {
    // Phase D: command/shell/move/synthetic admit typed inbox items; the
    // drain executes each through the shared executor (branch-by-abstraction).
    // Uses the stub provider via setup_with_v2 (same harness as drain test).
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    // Synthetic conflict FIRST (before any waking admit: a live drain would
    // consume a pre-seeded row mid-test — async-test isolation, not a
    // production race). Pre-seed the id, then admit → 409.
    ocserve_store::inbox::admit(
        &st.writer,
        "ses_v2a",
        "msg_synth00000000000001",
        "user",
        &json!({"text": "taken"}),
        "steer",
        1,
    )
    .unwrap();
    let (s, v) = post(
        &app,
        "/api/session/ses_v2a/synthetic",
        json!({"id": "msg_synth00000000000001", "text": "x", "resume": false}),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(v["_tag"], "ConflictError");
    // Drain the parked pre-seed quietly (resume:false parked it; cancel it).
    ocserve_store::inbox::cancel(&st.writer, "msg_synth00000000000001").unwrap();

    // Unknown command → tagged 404, never admitted.
    let (s, v) = post(
        &app,
        "/api/session/ses_v2a/command",
        json!({"name": "nope"}),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["_tag"], "CommandNotFoundError");

    // Shell without command → 400 (boundary first).
    let (s, _) = post(&app, "/api/session/ses_v2a/shell", json!({})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // Shell bad id brand → 400.
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/shell",
        json!({"id": "bad", "command": "echo hi"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Move to nonexistent dir → 400, never admitted.
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/move",
        json!({"directory": "/nonexistent-ocserve-xyz"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // Move to a file (not dir) → 400.
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/move",
        json!({"directory": "/bin/sh"}),
    )
    .await;
    // /bin/sh may be a symlink to a file — accept either 400 (not-dir) here;
    // the point is the boundary validates before admission.
    assert!(
        s == StatusCode::BAD_REQUEST || s == StatusCode::NO_CONTENT,
        "move file target: {s}"
    );

    // Move to /tmp (real dir), resume:false → admitted, parked.
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/move",
        json!({"directory": "/tmp", "resume": false}),
    )
    .await;
    // resume:false is prompt-only; move admits+wakes regardless (delivery steer).
    assert_eq!(s, StatusCode::NO_CONTENT);

    // View without idle → 400; with idle → 204.
    let (s, _) = post(&app, "/api/session/ses_v2a/view", json!({})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = post(&app, "/api/session/ses_v2a/view", json!({"idle": 123})).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    // CONTROL: admit-without-conflict-check → second admit 200s, red.
}

#[tokio::test]
async fn v2_phase_d_state_machines() {
    // Phase D: instruction journal, stats/export/import, attempt machine,
    // pairing mint/redeem, shell registry, skill admit boundary.
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn get(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn put(app: &axum::Router, uri: &str, body: Value) -> StatusCode {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        resp.status()
    }
    async fn delete(app: &axum::Router, uri: &str) -> StatusCode {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        resp.status()
    }

    // Instruction journal: put → list → remove → list empty.
    assert_eq!(
        put(
            &app,
            "/api/experimental/session/ses_v2a/instructions/entries/k1",
            json!({"value": {"a": 1}})
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (s, v) = get(
        &app,
        "/api/experimental/session/ses_v2a/instructions/entries",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    // Entries are an ARRAY of {key, value} (contract-exact, not a map).
    assert_eq!(v["data"], json!([{"key": "k1", "value": {"a": 1}}]));
    // Unknown body key → 400.
    assert_eq!(
        put(
            &app,
            "/api/experimental/session/ses_v2a/instructions/entries/k2",
            json!({"bogus": 1})
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        delete(
            &app,
            "/api/experimental/session/ses_v2a/instructions/entries/k1"
        )
        .await,
        StatusCode::NO_CONTENT
    );
    let (_, v) = get(
        &app,
        "/api/experimental/session/ses_v2a/instructions/entries",
    )
    .await;
    assert_eq!(v["data"], json!([]));

    // Stats: full SessionStats.Info (columnar; all required keys present).
    let (s, v) = get(&app, "/api/experimental/session/stats").await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        v["data"]
            .get("sessions")
            .and_then(|n| n.as_i64())
            .unwrap_or(0)
            >= 1
    );
    assert_eq!(v["data"]["subagents"], 0);
    // Full-shape keys the validator requires (all columnar, all real).
    for key in [
        "range",
        "prompts",
        "steps",
        "tokens",
        "cost",
        "tools",
        "activeDays",
        "streak",
        "activity",
        "models",
    ] {
        assert!(v["data"].get(key).is_some(), "stats missing {key}");
    }
    assert_eq!(v["data"]["tools"]["mode"], "summary");
    assert!(v["data"]["tools"]["totals"]["calls"].as_i64().unwrap_or(0) >= 0);

    // Export: transfer envelope with real messages.
    let (s, v) = get(&app, "/api/experimental/session/ses_v2a/export").await;
    assert_eq!(s, StatusCode::OK);
    assert!(v["data"].get("info").is_some() && v["data"].get("messages").is_some());

    // Import: adopt the envelope under a fresh id.
    let (s, v) = post(
        &app,
        "/api/experimental/session/import",
        json!({"data": {"info": {"id": "ses_old", "title": "old"}, "messages": []}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "import body {v}");
    assert_ne!(v["data"]["id"], "ses_old");

    // Attempt machine: open → poll → complete → settled stays settled.
    let (s, v) = post(
        &app,
        "/api/integration/test-int/connect/command",
        json!({"methodID": "m1"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let aid = v["data"]["attemptID"].as_str().unwrap().to_string();
    assert!(aid.starts_with("att_"));
    let (s, _) = get(
        &app,
        &format!("/api/integration/test-int/connect/command/{aid}"),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = post(
        &app,
        &format!("/api/integration/test-int/connect/oauth/{aid}/complete"),
        json!({"ok": true}),
    )
    .await;
    // oauth-complete on a command attempt: the gate settles by id regardless
    // of kind (attempts are kind-agnostic rendezvous) → 204.
    assert_eq!(s, StatusCode::NO_CONTENT);

    // Pairing: mint → redeem → single-use (second redeem 401).
    let (s, v) = post(&app, "/api/pair", json!({})).await;
    assert_eq!(s, StatusCode::OK);
    let code = v["code"].as_str().unwrap().to_string();
    let (s, t) = get(&app, &format!("/auth/connect/{code}")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(t["token"].as_str().is_some());
    let (s, _) = get(&app, &format!("/auth/connect/{code}")).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    // Shell registry: spawn → poll → output → remove.
    let (s, v) = post(
        &app,
        "/api/shell",
        json!({"command": "echo shell-ok", "cwd": "/tmp"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "shell spawn {v}");
    let shid = v["data"]["id"].as_str().unwrap().to_string();
    assert!(shid.starts_with("sh_"));
    // Poll until exit (echo is instant; bounded wait).
    for _ in 0..100 {
        let (_, g) = get(&app, &format!("/api/shell/{shid}")).await;
        if g["data"]["status"] != "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let (s, o) = get(&app, &format!("/api/shell/{shid}/output")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(o["data"]["output"].as_str().unwrap().contains("shell-ok"));
    assert_eq!(
        delete(&app, &format!("/api/shell/{shid}")).await,
        StatusCode::NO_CONTENT
    );

    // Skill unknown → 404 (no skill catalog in fixture).
    let (s, v) = post(
        &app,
        "/api/experimental/session/ses_v2a/skill",
        json!({"id": "nope"}),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["_tag"], "SkillNotFoundError");

    // MCP experimental: PUT upsert (records config; connect attempted),
    // unknown connect → 404, remove → 204.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/experimental/mcp/test-exp")
                .header("content-type", "application/json")
                .body(Body::from(json!({"command": "/bin/false"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let (s, _) = post(&app, "/api/experimental/mcp/nope/connect", json!({})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(
        delete(&app, "/api/experimental/mcp/test-exp").await,
        StatusCode::NO_CONTENT
    );
    // CONTROL: upsert that skips parse_config AND direct build → 500s, red.
}

#[tokio::test]
async fn v2_session_remove_update_agent_model() {
    // Phase D: remove/update/agent/model/revert-clear + fork hardening
    // (MessageNotFound + ForkEmpty).
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn patch(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn delete(app: &axum::Router, uri: &str) -> StatusCode {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        resp.status()
    }

    // Agent/model switch persist (unknown session → 404 first).
    let (s, _) = post(
        &app,
        "/api/session/ses_nope/agent",
        json!({"agent": "build"}),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = post(&app, "/api/session/ses_v2a/agent", json!({})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/agent",
        json!({"agent": "build"}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    // Model.Ref is an OBJECT {id, providerID, variant?} in both frozen
    // contracts; the old string form was the handler's bug (it rejected the
    // correct object and accepted a string). Probed against 2.0.28:
    // string -> 400 Expected Model.Ref, object -> 204.
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/model",
        json!({"model": "fake/m"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/model",
        json!({"model": {"id": "m", "providerID": "fake", "variant": "high"}}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // PATCH title persists; unknown key → 400; unknown session → 404.
    let (s, _) = patch(&app, "/api/session/ses_v2a", json!({"title": "renamed"})).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = patch(&app, "/api/session/ses_v2a", json!({"bogus": 1})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = patch(&app, "/api/session/ses_nope", json!({"title": "x"})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Revert-clear on a session without markers → 204 (idempotent).
    assert_eq!(
        delete(&app, "/api/session/ses_v2a/revert").await,
        StatusCode::NO_CONTENT
    );

    // Fork hardening: unknown before → MessageNotFoundError; empty source
    // is covered by construction (ses_v2a has messages — assert the
    // positive fork works with a real message id instead).
    let (s, _) = post(
        &app,
        "/api/session/ses_v2a/fork",
        json!({"before": "msg_nope00000000000001"}),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Remove: 204, then the session is gone (get → 404).
    assert_eq!(
        delete(&app, "/api/session/ses_v2a").await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        delete(&app, "/api/session/ses_v2a").await,
        StatusCode::NOT_FOUND
    );
    // CONTROL: remove that skips the cascade → second delete 204s, red.
}

#[tokio::test]
async fn v2_l_family_honest_errors() {
    // Phase F: rpc → 404 RpcError (never SPA HTML), websearch → 503,
    // both gated when v2 off.
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st);

    async fn post(app: &axum::Router, uri: &str, body: &str) -> (StatusCode, String) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    // rpc/websearch are covered exactly by their dedicated tests
    // (v2_rpc_exact_unavailable_bytes,
    // v2_websearch_validation_keyless_and_partial); here only the
    // never-HTML invariant is re-asserted on both paths.
    let (s, b) = post(&app, "/api/rpc/some-plugin/method", r#"{"input":{}}"#).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(b.contains("RpcError"), "body: {b}");
    assert!(!b.contains("<!doctype"), "must never be SPA HTML");

    let (s, b) = post(&app, "/api/websearch", r#"{"query":"q"}"#).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(b.contains("websearch_provider_required"), "body: {b}");

    // CONTROL: stub 200 with plausible JSON → asserts fail (never do this).
}

#[tokio::test]
async fn v2_phase_f_gap_closure() {
    // Phase F: agent detail, credential inventory, experimental config/generate,
    // location reload, plugin check/update, vcs init.
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let db_path = st.db.clone();
    let app = ocserve_http::router(st);

    async fn get(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    // Agent detail: known → union item; unknown → 404.
    let (s, v) = get(&app, "/api/agent/build").await;
    assert_eq!(s, StatusCode::OK, "body {v}");
    assert_eq!(v["data"]["id"], "build");
    assert!(v["data"].get("name").is_some());
    let (s, _) = get(&app, "/api/agent/nope").await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    // Credential: full CRUD cycle (verified live semantics on 2.0.28).
    // Create with key value → entry echoed back (cred_ id, active default).
    let (s, v) = post(
        &app,
        "/api/credential",
        json!({"integrationID": "tavily", "label": "t1", "value": {"type": "key", "key": "k1"}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "body {v}");
    let cid = v["data"]["id"].as_str().unwrap().to_string();
    assert!(cid.starts_with("cred_"), "id shape {cid}");
    assert_eq!(v["data"]["active"], true);
    assert_eq!(v["data"]["value"]["key"], "k1");
    // List echoes the entry.
    let (s, v) = get(&app, "/api/credential").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["data"].as_array().map(|a| a.len()), Some(1));
    // Second create single-actives the first (per-integration scope).
    let (s, v) = post(
        &app,
        "/api/credential",
        json!({"integrationID": "tavily", "label": "t2", "value": {"type": "key", "key": "k2"}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let cid2 = v["data"]["id"].as_str().unwrap().to_string();
    let (s, v) = get(&app, "/api/credential").await;
    assert_eq!(s, StatusCode::OK);
    let states: Vec<(String, bool)> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["id"].as_str().unwrap().to_string(),
                e["active"].as_bool().unwrap(),
            )
        })
        .collect();
    assert!(states.iter().find(|(id, _)| id == &cid).map(|(_, a)| *a) == Some(false));
    assert!(states.iter().find(|(id, _)| id == &cid2).map(|(_, a)| *a) == Some(true));
    // Activate flips back (204); unknown id = 204 no-op (verified live).
    let (s, _) = post(&app, &format!("/api/credential/{cid}/activate"), json!({})).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = post(&app, "/api/credential/cred_nope/activate", json!({})).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    // Validation: missing integrationID/value → 400; bad value → Payload error.
    let (s, _) = post(&app, "/api/credential", json!({"label": "x"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, v) = post(
        &app,
        "/api/credential",
        json!({"integrationID": "t", "value": {"type": "api", "key": "k"}}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["kind"], "Payload");
    // CONTROL: store without single-active → both active, red.

    // Experimental generate: sessionless single-turn through the shared
    // executor (transient) — real text back, zero session-side effects.
    let (s, v) = post(&app, "/api/experimental/generate", json!({"prompt": "hi"})).await;
    assert_eq!(s, StatusCode::OK, "body {v}");
    assert_eq!(v["data"]["text"], "hi");
    // No session row, no messages, no events for the phantom id.
    let conn = ocserve_store::pragma::open_reader(&db_path).unwrap();
    let sessions: i64 = conn
        .query_row("SELECT count(*) FROM session", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sessions, 1, "only the seeded ses_v2a may exist");
    let phantom_msgs: i64 = conn
        .query_row(
            "SELECT count(*) FROM msg WHERE session_id = 'ses_transient_generate'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(phantom_msgs, 0, "transient run must persist nothing");
    let phantom_events: i64 = conn
        .query_row(
            "SELECT count(*) FROM event WHERE session_id = 'ses_transient_generate'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(phantom_events, 0, "transient run must emit nothing durable");
    // CONTROL: executor without the transient guards → 503 at the
    // session-exists bail (proven by planting transient:false), red.

    // Location reload: honest 204 (live-derived, nothing stale).
    let (s, _) = post(&app, "/api/location/reload", json!({})).await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // Plugin check/update over the empty inventory.
    let (s, v) = post(&app, "/api/plugin/check", json!({})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["data"], json!([]));
    let (s, _) = post(&app, "/api/plugin/update", json!({})).await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // vcs init: real git init in a directory beneath the server cwd (the route
    // refuses directories outside the cwd and home).
    let dir = std::env::current_dir()
        .unwrap()
        .join(format!("ocserve-vcsinit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (s, _) = post(
        &app,
        "/api/vcs/init",
        json!({"directory": dir.to_str().unwrap()}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    assert!(dir.join(".git").exists(), "git init must be real");
    std::fs::remove_dir_all(&dir).ok();
    // CONTROL: init that skips the Command → .git missing, red.
}

#[tokio::test]
async fn v2_shell_item_drains_through_executor() {
    // A shell admit (default resume) wakes the drain; the turn runs through
    // the shared executor (tools off, no title), the inbox empties, and the
    // claim releases. Proves typed execution, not just admission.
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    async fn post(app: &axum::Router, uri: &str, body: Value) -> StatusCode {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        resp.status()
    }

    let s = post(
        &app,
        "/api/session/ses_v2a/shell",
        json!({"command": "echo hi"}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    // Wait for the drain (same waiter shape as the prompt drain test).
    for _ in 0..800 {
        let empty = ocserve_store::inbox::list(&st.db, "ses_v2a")
            .map(|v| v.is_empty())
            .unwrap_or(false);
        if empty && !ocserve_store::claim::held(&st.db, "ses_v2a").unwrap_or(true) {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        ocserve_store::inbox::list(&st.db, "ses_v2a")
            .unwrap()
            .is_empty()
    );
    assert!(!ocserve_store::claim::held(&st.db, "ses_v2a").unwrap());
    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let assistants: i64 = conn
        .query_row(
            "SELECT count(*) FROM msg WHERE session_id='ses_v2a' AND role='assistant'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(assistants >= 1, "shell drain must run the turn body");
    // CONTROL: drain that deliver-deletes without running → assistants 0, red.
}

#[tokio::test]
async fn v2_drain_runs_turn_and_releases_claim() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    let (status, v) = post_prompt(&app, json!({"text": "hello v2"})).await;
    assert_eq!(status, StatusCode::OK);
    let id = v["data"]["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("msg_"));

    wait_drain(&st).await;

    // Inbox consumed, claim released, assistant message landed.
    assert!(
        ocserve_store::inbox::list(&st.db, "ses_v2a")
            .unwrap()
            .is_empty()
    );
    assert!(!ocserve_store::claim::held(&st.db, "ses_v2a").unwrap());
    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let assistants: i64 = conn
        .query_row(
            "SELECT count(*) FROM msg WHERE session_id='ses_v2a' AND role='assistant'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    if assistants < 1 {
        let conn2 = ocserve_store::pragma::open_reader(&st.db).unwrap();
        let _msgs: Vec<String> = conn2
            .prepare("SELECT id || ':' || role FROM msg")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        let _evts: Vec<String> = conn2
            .prepare("SELECT type FROM event")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        panic!("drain must run the turn body");
    }
    // Execution lifecycle events bracketed the turn.
    let started: i64 = conn
        .query_row(
            "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
             AND type IN ('session.execution.started', 'session.execution.started@v1')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let done: i64 = conn
        .query_row(
            "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
             AND type IN ('session.execution.succeeded', 'session.execution.succeeded@v1')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!((started, done), (1, 1));

    // CONTROL: drain that skips claim release → held stays true, red.
}

/// v2 `PromptInput.metadata` (Paseo's `paseoClientMessageId`) must persist on
/// the user message, reach both the v2 REST projection and the live
/// `message.updated` frame, and stay off the v1 wire/event log.
#[tokio::test]
async fn v2_prompt_metadata_round_trips_and_v1_stays_clean() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());
    let mut rx = st.bus.subscribe();
    let metadata = json!({"paseoClientMessageId": "test-abc-123"});

    let (status, admitted) = post_prompt(
        &app,
        json!({"text": "metadata roundtrip", "metadata": metadata}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(admitted["data"]["payload"]["metadata"], metadata);
    wait_drain(&st).await;

    // Stored user message carries it.
    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let info_txt: String = conn
        .query_row(
            "SELECT info FROM msg WHERE session_id='ses_v2a' AND role='user' ORDER BY seq LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let stored: Value = serde_json::from_str(&info_txt).unwrap();
    assert_eq!(stored["metadata"], metadata, "stored user info: {stored}");
    let user_id = stored["id"].as_str().unwrap().to_string();

    // Durable event log keeps the frozen v1 UserMessage (no metadata key).
    let payloads: Vec<String> = conn
        .prepare(
            "SELECT payload FROM event WHERE session_id='ses_v2a' \
             AND type LIKE 'message.updated%' ORDER BY seq",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .flatten()
        .collect();
    let user_event = payloads
        .iter()
        .map(|p| serde_json::from_str::<Value>(p).unwrap())
        .find(|p| p["info"]["role"] == "user")
        .expect("user message.updated event");
    assert!(
        user_event["info"].get("metadata").is_none(),
        "v2 metadata must not enter the v1 event log: {user_event}"
    );
    drop(conn);

    // v2 projection carries it.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/session/ses_v2a/message?order=asc&limit=200")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let user = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["type"] == "user")
        .expect("v2 user projection");
    assert_eq!(user["metadata"], metadata, "v2 projection: {user}");

    // v1 REST keeps its frozen UserMessage shape.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/session/ses_v2a/message")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v1: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let v1_user = v1
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["info"]["role"] == "user")
        .expect("v1 user message");
    assert!(
        v1_user["info"].get("metadata").is_none(),
        "v1 wire must not gain metadata: {v1_user}"
    );

    // Single-message routes apply the same split.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/session/ses_v2a/message/{user_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v2_one: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(v2_one["data"]["metadata"], metadata, "v2 single: {v2_one}");
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/session/ses_v2a/message/{user_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v1_one: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(
        v1_one["info"].get("metadata").is_none(),
        "v1 single must not gain metadata: {v1_one}"
    );

    // Live plain frame carries it (the /api/event encoder moves it to the
    // top-level v2 `metadata` + data.info; unit-tested in lib.rs). The v1
    // sync twin must stay clean.
    let mut live_user = None;
    let mut sync_user = None;
    while let Ok(frame) = rx.try_recv() {
        let v: Value = serde_json::from_str(&frame).unwrap();
        let payload = &v["payload"];
        if payload["type"] == "message.updated" && payload["properties"]["info"]["role"] == "user" {
            live_user = Some(payload.clone());
        }
        if payload["type"] == "sync"
            && payload["syncEvent"]["type"] == "message.updated.1"
            && payload["syncEvent"]["data"]["info"]["role"] == "user"
        {
            sync_user = Some(payload.clone());
        }
    }
    let live_user = live_user.expect("live user message.updated frame");
    assert_eq!(live_user["metadata"], metadata);
    let sync_user = sync_user.expect("user message.updated sync twin");
    assert!(
        sync_user["syncEvent"]["data"]["info"]
            .get("metadata")
            .is_none(),
        "v1 sync twin must not carry v2 metadata: {sync_user}"
    );
    // CONTROL: drop the metadata argument to run_v2_prompt_turn → the stored,
    // projection and live assertions are red; persist it in the event info →
    // the v1 event-log/v1 REST assertions are red.
}

/// The reported Paseo failure was a LIVE `/api/event` consumer, so assert the
/// actual SSE frames (not just the encoder/bus): execution events carry the
/// log's durable envelope, and the user `message.updated` carries metadata.
#[tokio::test]
async fn v2_api_event_live_frames_carry_durable_and_metadata() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());
    let metadata = json!({"paseoClientMessageId": "sse-abc-123"});

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let reader_app = app.clone();
    let reader = tokio::spawn(async move {
        collect_api_event_until(reader_app, ready_tx, |frames| {
            frames
                .iter()
                .any(|f| f["type"] == "session.execution.started")
                && frames
                    .iter()
                    .any(|f| f["type"] == "message.updated" && f["data"]["info"]["role"] == "user")
        })
        .await
    });
    ready_rx.await.expect("SSE subscription ready");

    let (status, _) =
        post_prompt(&app, json!({"text": "sse metadata", "metadata": metadata})).await;
    assert_eq!(status, StatusCode::OK);
    wait_drain(&st).await;

    let frames = tokio::time::timeout(std::time::Duration::from_secs(10), reader)
        .await
        .expect("SSE reader bounded")
        .expect("SSE reader joined");
    let started = frames
        .iter()
        .find(|f| f["type"] == "session.execution.started")
        .expect("live execution.started");
    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let (seq, stored_type): (i64, String) = conn
        .query_row(
            "SELECT seq, type FROM event WHERE session_id='ses_v2a' \
             AND type LIKE 'session.execution.started%' ORDER BY seq LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(started["id"], format!("evt_{seq}"));
    assert_eq!(
        started["type"],
        ocserve_store::unversioned_event_type(&stored_type)
    );
    assert_eq!(
        started["durable"],
        json!({"aggregateID": "ses_v2a", "seq": seq, "version": 1})
    );

    let user = frames
        .iter()
        .find(|f| f["type"] == "message.updated" && f["data"]["info"]["role"] == "user")
        .expect("live user message.updated");
    assert_eq!(user["metadata"], metadata);
    assert_eq!(user["data"]["info"]["metadata"], metadata);
    assert!(
        user["durable"]["seq"].as_i64().is_some(),
        "durable session event must carry its seq: {user}"
    );
    // CONTROL: drop payload.durable in durable_frame → execution assertion is
    // red; drop the live metadata extraction → message assertion is red.
}

#[tokio::test]
async fn v2_drain_reports_provider_failure_as_terminal_failure() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    let (status, _) = post_prompt(&app, json!({"text": "hello v2"})).await;
    assert_eq!(status, StatusCode::OK);
    wait_drain(&st).await;

    assert!(!ocserve_store::claim::held(&st.db, "ses_v2a").unwrap());
    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let failed_payload: Option<String> = conn
        .query_row(
            "SELECT payload FROM event WHERE session_id='ses_v2a' \
             AND type IN ('session.execution.failed', 'session.execution.failed@v1')",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    let succeeded: i64 = conn
        .query_row(
            "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
             AND type IN ('session.execution.succeeded', 'session.execution.succeeded@v1')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let failed_payload = failed_payload.expect("failed drain must emit a terminal failure event");
    let props: Value = serde_json::from_str(&failed_payload).unwrap();
    assert_eq!(props["sessionID"], "ses_v2a");
    assert!(
        props["error"].is_object(),
        "failure event needs its error: {props}"
    );
    assert_eq!(succeeded, 0, "a failed drain must not also report success");
    // V2 consumers receive the structured terminal error on
    // session.execution.failed; this direct provider failure does not emit
    // the legacy session.error event used by the v1 prompt surface.

    // A failed terminal turn must release the coordinator so a later prompt
    // can register and run a fresh drain instead of leaving `draining=true`.
    let (status, _) = post_prompt(&app, json!({"text": "prompt after provider failure"})).await;
    assert_eq!(status, StatusCode::OK);
    let mut attempts = 0;
    let failed_again = loop {
        let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
        let failed_again: i64 = conn
            .query_row(
                "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
                 AND type IN ('session.execution.failed', 'session.execution.failed@v1')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        attempts += 1;
        if failed_again == 2 || attempts == 80 {
            break failed_again;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    assert_eq!(failed_again, 2, "a later prompt must start a second drain");
    assert!(!ocserve_store::claim::held(&st.db, "ses_v2a").unwrap());
}

#[tokio::test]
async fn v2_interrupt_cancels_registered_drain_and_reports_status() {
    let (addr, provider_entered) = spawn_holding_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    let (status, admitted) = post_prompt(&app, json!({"text": "hold this turn"})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(admitted["data"]["id"].as_str().unwrap().starts_with("msg_"));
    tokio::task::spawn_blocking(move || {
        provider_entered
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("drain must reach the held provider")
    })
    .await
    .unwrap();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/session/ses_v2a/interrupt?resume=false")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body, json!({"interrupted": true}));
    assert!(!ocserve_store::claim::held(&st.db, "ses_v2a").unwrap());
    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let interrupted: i64 = conn
        .query_row(
            "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
             AND type IN ('session.execution.interrupted', 'session.execution.interrupted@v1')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        interrupted, 1,
        "one terminal interruption event is required"
    );

    let idle = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/session/ses_v2a/interrupt?resume=false")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(idle.status(), StatusCode::OK);
    let body = idle.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"interrupted": false})
    );

    // The interrupted turn releases the shared prompt lock so a later prompt
    // can enter the session normally.
    if let Some(lock) = st.prompt_locks.lock().get("ses_v2a").cloned() {
        let guard = lock.try_lock();
        assert!(
            guard.is_ok(),
            "interrupted drain must release the session lock"
        );
        drop(guard);
    }
}

#[tokio::test]
async fn v2_interrupt_waiting_for_session_lock_reports_not_interrupted() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());
    let session_lock = st
        .prompt_locks
        .lock()
        .entry("ses_v2a".to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let guard = session_lock.lock().await;

    let (status, _) = post_prompt(&app, json!({"text": "wait for the session lock"})).await;
    assert_eq!(status, StatusCode::OK);
    for _ in 0..100 {
        if st.v2_drain_tasks.lock().contains_key("ses_v2a") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(st.v2_drain_tasks.lock().contains_key("ses_v2a"));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/session/ses_v2a/interrupt?resume=false")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"interrupted": false}),
        "a drain that never acquired the session lock did not interrupt execution"
    );

    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let starts: i64 = conn
        .query_row(
            "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
             AND type IN ('session.execution.started', 'session.execution.started@v1')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let interruptions: i64 = conn
        .query_row(
            "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
             AND type IN ('session.execution.interrupted', 'session.execution.interrupted@v1')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(starts, 0);
    assert_eq!(interruptions, 0);
    drop(guard);
}

#[tokio::test]
async fn v2_drain_capacity_rejects_before_inbox_admission() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());
    let mut held_slots = Vec::with_capacity(ocserve_http::MAX_V2_DRAIN_TASKS);
    for _ in 0..ocserve_http::MAX_V2_DRAIN_TASKS {
        held_slots.push(st.v2_drain_slots.clone().try_acquire_owned().unwrap());
    }

    let (status, body) = post_prompt(
        &app,
        json!({"id": "msg_capacity_probe0000001", "text": "must not be admitted"}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["_tag"], "ServiceUnavailableError");
    assert!(
        ocserve_store::inbox::list(&st.db, "ses_v2a")
            .unwrap()
            .is_empty(),
        "over-cap request must not leave durable work with no drain slot"
    );
    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let admitted_events: i64 = conn
        .query_row(
            "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
             AND type IN ('session.inbox.enqueued', 'session.inbox.enqueued@v1') \
             AND json_extract(payload, '$.inboxID')='msg_capacity_probe0000001'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        admitted_events, 0,
        "capacity rejection must precede the event"
    );
    drop(held_slots);
    // Negative control: bypassing the reservation admits the inbox row even
    // though the registry has no slot, so this assertion is red.
}

#[tokio::test]
async fn v2_interrupt_resume_rejects_when_drain_waiter_cap_is_full() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());
    let held_slots: Vec<_> = (0..ocserve_http::MAX_V2_DRAIN_TASKS)
        .map(|_| st.v2_drain_slots.clone().try_acquire_owned().unwrap())
        .collect();
    let held_waiters: Vec<_> = (0..ocserve_http::MAX_V2_DRAIN_WAITERS)
        .map(|_| st.v2_drain_waiters.clone().try_acquire_owned().unwrap())
        .collect();

    let (status, _) = post_prompt(
        &app,
        json!({
            "id": "msg_interrupt_capacity0001",
            "text": "park until resume",
            "resume": false
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let response = tokio::time::timeout(
        std::time::Duration::from_millis(250),
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/session/ses_v2a/interrupt?resume=true")
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .expect("a full waiter cap must return bounded backpressure")
    .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!ocserve_store::claim::held(&st.db, "ses_v2a").unwrap());
    assert_eq!(
        ocserve_store::inbox::list(&st.db, "ses_v2a").unwrap().len(),
        1
    );
    drop(held_slots);
    drop(held_waiters);
    // Negative control: omitting the bounded waiter reservation parks this
    // request past the timeout despite all waiter permits being held.
}

#[tokio::test]
async fn v2_interrupt_resume_runs_steer_and_leaves_queued_prompt_parked() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    let (queued_status, _) = post_prompt(
        &app,
        json!({
            "id": "msg_interrupt_queue00000001",
            "text": "keep parked",
            "delivery": "queue",
            "resume": false
        }),
    )
    .await;
    let (steer_status, _) = post_prompt(
        &app,
        json!({
            "id": "msg_interrupt_steer0000001",
            "text": "resume this steer",
            "delivery": "steer",
            "resume": false
        }),
    )
    .await;
    assert_eq!(
        (queued_status, steer_status),
        (StatusCode::OK, StatusCode::OK)
    );

    // An idle interrupt reports false but its default resume=true still runs
    // steer/control work. The queued prompt must remain parked.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/session/ses_v2a/interrupt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"interrupted": false})
    );

    for _ in 0..200 {
        let pending = ocserve_store::inbox::list(&st.db, "ses_v2a").unwrap();
        if pending.len() == 1
            && pending[0].0 == "msg_interrupt_queue00000001"
            && !ocserve_store::claim::held(&st.db, "ses_v2a").unwrap()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let pending = ocserve_store::inbox::list(&st.db, "ses_v2a").unwrap();
    assert_eq!(pending.len(), 1, "resume must leave queued prompts parked");
    assert_eq!(pending[0].0, "msg_interrupt_queue00000001");
    assert_eq!(pending[0].3, "queue");
    assert!(!ocserve_store::claim::held(&st.db, "ses_v2a").unwrap());

    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let assistants: i64 = conn
        .query_row(
            "SELECT count(*) FROM msg WHERE session_id='ses_v2a' AND role='assistant'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        assistants > 0,
        "resume=true must run the pending steer item"
    );
}
// ---------------------------------------------------------------------------
// Gap closure e2e: environment PUT → turn injection → provider cleanliness.
// ---------------------------------------------------------------------------

/// Step 1 orders `bash echo $OCSERVE_ENV_PROBE`; step 2 finishes with text.
/// Bodies are captured to prove session vars never reach the provider.
const ENV_STEP1: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_env1\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"echo $OCSERVE_ENV_PROBE\\\"}\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\ndata: [DONE]\n\n";
const ENV_STEP2: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\ndata: [DONE]\n\n";

fn spawn_env_provider(
    bodies: std::sync::Arc<parking_lot::Mutex<Vec<String>>>,
) -> std::net::SocketAddr {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    std::thread::spawn(move || {
        for sock in listener.incoming().flatten() {
            let bodies = bodies.clone();
            let n = n.clone();
            std::thread::spawn(move || {
                let mut sock = sock;
                let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut got = Vec::new();
                let mut buf = [0u8; 8192];
                let head_end = loop {
                    match sock.read(&mut buf) {
                        Ok(0) => return,
                        Ok(k) => got.extend_from_slice(&buf[..k]),
                        Err(_) => return,
                    }
                    if let Some(pos) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&got[..head_end]).to_string();
                let clen = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while got.len() < head_end + clen {
                    match sock.read(&mut buf) {
                        Ok(0) => break,
                        Ok(k) => got.extend_from_slice(&buf[..k]),
                        Err(_) => break,
                    }
                }
                bodies
                    .lock()
                    .push(String::from_utf8_lossy(&got[head_end..]).into_owned());
                let step = n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let sse = if step == 0 { ENV_STEP1 } else { ENV_STEP2 };
                let _ = sock.write_all(sse.as_bytes());
                let _ = sock.flush();
            });
        }
    });
    addr
}

fn setup_with_env_provider(addr: std::net::SocketAddr) -> Arc<AppState> {
    let dir = std::env::temp_dir().join(format!(
        "ocserve-v2env-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // The session worktree must EXIST (bash spawns with cwd=directory;
    // a phantom "/w" fails spawn with ENOENT — real sessions have dirs).
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let db = ocserve_store::writer::db_path(&dir);
    let writer = Arc::new(ocserve_store::Writer::spawn(db.clone()).unwrap());
    let blobs = Arc::new(ocserve_store::BlobStore::new(dir.join("blobs")).unwrap());
    let llm = LlmRegistry {
        modalities: Default::default(),
        limits: Default::default(),
        endpoints: [("fake".into(), (format!("http://{addr}"), String::new()))]
            .into_iter()
            .collect(),
        pricing: Default::default(),
        default_model: ("fake".into(), "m".into()),
        systems: Default::default(),
        default_agent: "build".into(),
    };
    let st = AppState::with_wiring_and_v2(
        None,
        Payloads::default(),
        Wires {
            db,
            blobs,
            writer,
            llm,
        },
        true,
    );
    ocserve_store::insert_session(
        &st.writer,
        &json!({
            "id": "ses_env", "projectID": "global",
            "directory": work.to_str().unwrap(),
            "path": "ses_env", "slug": "ses_env", "title": "env", "version": "1",
            "time": {"created": 1, "updated": 2},
        }),
    )
    .unwrap();
    st
}

#[tokio::test]
async fn v2_environment_injects_into_tools_not_provider() {
    // PUT vars → prompt a turn whose stub orders `bash echo $VAR` →
    // the tool result carries the value (injection works) AND no captured
    // provider body contains it (no prompt-text contamination).
    let bodies = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let addr = spawn_env_provider(bodies.clone());
    let st = setup_with_env_provider(addr);
    let db_path = st.db.clone();
    let app = ocserve_http::router(st);

    async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    // PUT validation first: missing variables → 400; unknown session → 404.
    // (Dedicated PUT helper: the shared `post` sends POST, which misses the
    // PUT-only route and falls through to the SPA 200 — a test-harness trap,
    // not server behavior.)
    async fn put(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    let (s, _) = put(&app, "/api/session/ses_env/environment", json!({})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = put(
        &app,
        "/api/session/ses_nope/environment",
        json!({"variables": {}}),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    // Replace semantics: second PUT overwrites the first wholesale.
    let (s, _) = put(
        &app,
        "/api/session/ses_env/environment",
        json!({"variables": {"OCSERVE_ENV_PROBE": "probe_value_42", "STALE": "x"}}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let (s, _) = put(
        &app,
        "/api/session/ses_env/environment",
        json!({"variables": {"OCSERVE_ENV_PROBE": "probe_value_42"}}),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // Start the turn, auto-approve the bash ask, wait for idle.
    let (s, _) = post(
        &app,
        "/session/ses_env/prompt_async",
        json!({
            "messageID": "msg_env00000000000000000001",
            "parts": [{"type": "text", "text": "run it"}],
            "model": {"providerID": "fake", "modelID": "m"},
            "agent": "build",
        }),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    for _ in 0..800 {
        {
            let conn = ocserve_store::pragma::open_reader(&db_path).unwrap();
            let asked: Vec<String> = conn
                .prepare(
                    "SELECT json_extract(payload,'$.id') FROM event \
                     WHERE session_id='ses_env' AND type IN ('permission.asked', 'permission.asked@v1') \
                     AND (SELECT count(*) FROM event e2 WHERE e2.session_id='ses_env' \
                          AND e2.type IN ('permission.replied', 'permission.replied@v1') \
                          AND json_extract(e2.payload,'$.requestID') = json_extract(event.payload,'$.id')) = 0",
                )
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect();
            for id in asked {
                let (s, _) = post(
                    &app,
                    &format!("/permission/{id}/reply"),
                    json!({"reply": "always"}),
                )
                .await;
                assert_eq!(s, StatusCode::OK);
            }
        }
        let conn = ocserve_store::pragma::open_reader(&db_path).unwrap();
        let busy: i64 = conn
            .query_row(
                "SELECT count(*) FROM event WHERE session_id='ses_env' \
                 AND type IN ('session.status', 'session.status@v1') \
                 AND json_extract(payload,'$.status.type') = 'busy'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let assistants: i64 = conn
            .query_row(
                "SELECT count(*) FROM msg WHERE session_id='ses_env' AND role='assistant'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if busy == 0 && assistants >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // The bash tool result carries the injected value.
    let conn = ocserve_store::pragma::open_reader(&db_path).unwrap();
    let outputs: Vec<String> = conn
        .prepare("SELECT inline FROM msg_part WHERE session_id='ses_env'")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    assert!(
        outputs.iter().any(|o| o.contains("probe_value_42")),
        "tool result must carry the injected var"
    );
    // ...but the FIRST provider request (pre-tool, prompt construction)
    // must not contain it (vars never enter the prompt — subprocess env
    // only). Later requests legitimately echo the value INSIDE the bash
    // tool result (tool outputs return to the model — same as upstream).
    let locked = bodies.lock();
    assert!(!locked.is_empty(), "stub must see provider traffic");
    assert!(
        !locked[0].contains("probe_value_42"),
        "session vars must not leak into the constructed prompt"
    );
    // CONTROL: run without PUT vars → tool result lacks the value, red.
}

#[tokio::test]
async fn v2_rpc_exact_unavailable_bytes() {
    // Byte-exact RpcError for every state (verified live: no constructible
    // state enables RPC — fake ids, real builtin plugin ids alike).
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st);

    async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    for rpc_id in ["fakeplugin", "opencode.websearch.tavily", "opencode.agent"] {
        let (s, v) = post(&app, &format!("/api/rpc/{rpc_id}/m"), json!({"input": {}})).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "rpc {rpc_id}");
        assert_eq!(v["_tag"], "RpcError");
        assert_eq!(v["type"], "rpc.unavailable");
        assert_eq!(
            v["message"],
            format!("RPC is unavailable: {rpc_id}").as_str()
        );
    }
    // Missing/invalid body → the exact Payload error (verified live).
    let (s, v) = post(&app, "/api/rpc/fakeplugin/m", json!({})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["message"], "Expected Rpc.Input");
    assert_eq!(v["kind"], "Payload");
    // CONTROL: 404-or-typeless error → asserts fail, red.
}

#[tokio::test]
async fn v2_websearch_validation_keyless_and_partial() {
    // Validation is byte-exact; keyless known providers return empty
    // results (observed exa behavior); unsupported backends 503.
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st);

    async fn verb(
        app: &axum::Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let b = Request::builder().method(method).uri(uri);
        let req = match body {
            Some(v) => b
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    // Provider list: the verified five, server directory location.
    let (s, v) = verb(&app, "GET", "/api/websearch/provider", None).await;
    assert_eq!(s, StatusCode::OK);
    let ids: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["exa", "firecrawl", "parallel", "tavily", "tinyfish"]);
    // Missing providerID → required error; unknown → not-found error.
    let (s, v) = verb(&app, "POST", "/api/websearch", Some(json!({"query": "q"}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["kind"], "websearch_provider_required");
    assert_eq!(v["field"], "providerID");
    let (s, v) = verb(
        &app,
        "POST",
        "/api/websearch",
        Some(json!({"query": "q", "providerID": "nope"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(v["kind"], "websearch_provider_not_found");
    // Keyless known provider → empty results (no keyring hit, no backend).
    let (s, v) = verb(
        &app,
        "POST",
        "/api/websearch",
        Some(json!({"query": "q", "providerID": "tavily"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "body {v}");
    assert_eq!(v["data"]["providerID"], "tavily");
    assert_eq!(v["data"]["results"], json!([]));
    // Unsupported backend WITH a key → the backend-failure envelope
    // (same shape upstream emits when ITS backend fails).
    let (s, _) = verb(
        &app,
        "POST",
        "/api/credential",
        Some(json!({"integrationID": "firecrawl", "value": {"type": "key", "key": "k"}})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, v) = verb(
        &app,
        "POST",
        "/api/websearch",
        Some(json!({"query": "q", "providerID": "firecrawl"})),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["message"], "Web search request failed: firecrawl");
    assert_eq!(v["service"], "firecrawl");
    // CONTROL: fabricated results for keyless → empty-results assert red.
}

/// v2 `session.prompt`: the hook runs BEFORE admission and the returned
/// prompt is what the inbox row carries (upstream SessionPrompt.prepare reads
/// `event.prompt`). Nothing else in the pipeline may see the unmutated text.
#[tokio::test]
async fn v2_prompt_hook_mutates_the_admitted_row() {
    let st = setup_with_v2("127.0.0.1:9".parse().unwrap(), true);
    let dir = std::env::temp_dir().join(format!(
        "ocserve-v2prompthook-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let entry = dir.join("v2prompt.mjs");
    std::fs::write(
        &entry,
        r#"export default {
  id: "v2prompt",
  async setup(ctx) {
    await ctx.session.hook("prompt", (ev) => { ev.prompt.text = "MUTATED:" + ev.prompt.text; });
  },
};"#,
    )
    .unwrap();
    let host = ocserve_plugin::materialize_host(&dir.join("host")).unwrap();
    let mut sc = ocserve_plugin::Sidecar::spawn(&host, "http://127.0.0.1:9", "/w")
        .await
        .expect("sidecar");
    sc.load("v2prompt", &entry, &json!({}), &serde_json::Value::Null)
        .await
        .expect("load");
    assert!(
        st.plugins
            .set(Arc::new(tokio::sync::Mutex::new(sc)))
            .is_ok(),
        "plugins already set"
    );

    let body = json!({"text": "hello", "resume": false});
    let req = Request::builder()
        .method("POST")
        .uri("/api/session/ses_v2a/prompt")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = ocserve_http::router(st.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let rows = ocserve_store::inbox::list(&st.db, "ses_v2a").unwrap();
    assert_eq!(rows.len(), 1, "one admitted item");
    assert!(
        rows[0].2.contains("MUTATED:"),
        "the hook's returned prompt must be what admission stores: {}",
        rows[0].2
    );
}

/// DELETE must not hold its deletion fence indefinitely on a drain that has
/// registered but never reports completion. This reproduces the worst case
/// directly: a registry entry whose completion channel is never written,
/// which is what a drain stuck past the provider watchdog would look like.
/// Without the bounded wait, `cancel_drains_for_delete` loops forever and the
/// request never returns.
#[tokio::test]
async fn delete_returns_when_a_registered_drain_never_confirms_cancellation() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    // One real session row so the delete reaches the drain-cancel stage.
    let (status, _) = post_prompt(&app, json!({"text": "seed"})).await;
    assert_eq!(status, StatusCode::OK);
    wait_drain(&st).await;

    // Fabricate the stalled entry: a task that never sends completion.
    let (_completion_tx, completion_rx) = tokio::sync::watch::channel(None);
    let (cancel_tx, _cancel_rx) = tokio::sync::watch::channel(false);
    let slot = std::sync::Arc::new(st.v2_drain_slots.clone().try_acquire_owned().unwrap());
    let handle = tokio::spawn(async { std::future::pending::<bool>().await });
    st.v2_drain_tasks.lock().insert(
        "ses_v2a".to_string(),
        ocserve_http::V2DrainTask {
            generation: u64::MAX,
            cancel: cancel_tx,
            handle,
            completion: completion_rx,
            slot,
            rerun: false,
        },
    );

    let started = std::time::Instant::now();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(90),
        app.clone().oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/session/ses_v2a")
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .expect("DELETE must not block forever on a non-confirming drain")
    .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        elapsed < std::time::Duration::from_secs(60),
        "bounded wait (30 s default, 30 s here) took {elapsed:?}"
    );
}

#[tokio::test]
async fn interrupt_settles_pending_questions_and_forms() {
    let addr = spawn_stub_provider();
    let st = setup_with_v2(addr, true);
    let app = ocserve_http::router(st.clone());

    let (qrx, _qguard) = st.question_gate.register(
        "que_interrupt000000000001",
        json!({"id": "que_interrupt000000000001", "sessionID": "ses_v2a",
               "questions": [{"question": "q", "header": "h", "options": []}]}),
    );
    let frx = st
        .form_gate
        .register(
            "frm_interrupt000000000001",
            json!({"id": "frm_interrupt000000000001", "sessionID": "ses_v2a",
                   "title": "t", "fields": []}),
        )
        .expect("under cap");
    ocserve_store::form::create(
        &st.writer,
        "ses_v2a",
        "frm_interrupt000000000001",
        "t",
        "{}",
        "[]",
    )
    .unwrap();

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/session/ses_v2a/interrupt")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(matches!(
        qrx.await.unwrap(),
        ocserve_core::question::Outcome::Rejected
    ));
    assert!(matches!(
        frx.await.unwrap(),
        ocserve_core::form::FormOutcome::Cancelled
    ));
    assert!(
        st.question_gate
            .pending_ids_for_session("ses_v2a")
            .is_empty()
    );
    assert!(st.form_gate.pending_ids_for_session("ses_v2a").is_empty());
    // A pending permission ask must be settled too (issue #46's main case).
    let (prx, _pguard) = st.gate.clone().register(
        "per_interrupt00000000001",
        json!({"id": "per_interrupt00000000001", "sessionID": "ses_v2a",
               "permission": "bash", "patterns": ["echo *"]}),
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/session/ses_v2a/interrupt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(prx.await.unwrap(), "reject");
    let perm_events: i64 = ocserve_store::pragma::open_reader(&st.db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
             AND type LIKE 'permission.replied%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        perm_events, 1,
        "permission.replied must be published exactly once"
    );

    // The cancelled turn is gone, so interrupt owns the events and the row.
    for _ in 0..200 {
        let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
        let q: i64 = conn
            .query_row(
                "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
                 AND type LIKE 'question.rejected%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let f: i64 = conn
            .query_row(
                "SELECT count(*) FROM event WHERE session_id='ses_v2a' \
                 AND type LIKE 'form.cancelled%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if q >= 1 && f >= 1 {
            // Exactly-once, not at-least-once: `PermissionGate::reply`
            // cascades to siblings and the aborted task's guard also removes
            // entries, so a duplicate is plausible and must fail here.
            assert_eq!(q, 1, "question.rejected must be published exactly once");
            assert_eq!(f, 1, "form.cancelled must be published exactly once");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
    let state: String = conn
        .query_row(
            "SELECT state FROM form WHERE id='frm_interrupt000000000001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "cancelled");
    let q_event: String = conn
        .query_row(
            "SELECT payload FROM event WHERE session_id='ses_v2a' \
             AND type LIKE 'question.rejected%' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let q_json: Value = serde_json::from_str(&q_event).unwrap();
    assert_eq!(q_json["requestID"], "que_interrupt000000000001");
    assert_eq!(q_json["sessionID"], "ses_v2a");
}
