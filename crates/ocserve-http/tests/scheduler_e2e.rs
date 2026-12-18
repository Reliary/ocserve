//! K-SCHEDULE -> automation: a due automation actually fires.
//!
//! 2.6.3 deleted `/api/experimental/schedule` and added `automation` (probed
//! live). These tests drive the real automation runner (`scheduler::pass_for_test`)
//! against a real store and assert durable rows: an inbox item admitted with
//! the deterministic id, the automation's own state transition, and the "does
//! not fire twice" property on a second pass.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ocserve_http::AppState;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

fn app() -> Arc<AppState> {
    AppState::with_payloads_and_v2(
        None,
        ocserve_http::Payloads {
            config: json!({}),
            ..Default::default()
        },
        true,
    )
}

async fn post(app: &Arc<AppState>, uri: &str, body: Value) -> (StatusCode, Value) {
    let resp = ocserve_http::router(app.clone())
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
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get(app: &Arc<AppState>, uri: &str) -> Value {
    let resp = ocserve_http::router(app.clone())
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn session(app: &Arc<AppState>) -> String {
    let (st, v) = post(app, "/session", json!({"title": "autom"})).await;
    assert_eq!(st, StatusCode::OK);
    v["id"].as_str().expect("session id").to_string()
}

async fn create(app: &Arc<AppState>, sid: &str, trigger: Value, extra: Value) -> Value {
    let mut body = json!({
        "name": "wake",
        "sessionID": sid,
        "trigger": trigger,
        "action": {"type": "prompt", "prompt": "WAKE"}
    });
    if let Some(o) = extra.as_object() {
        for (k, v) in o {
            body[k] = v.clone();
        }
    }
    let (st, v) = post(app, "/api/experimental/automation", body).await;
    assert_eq!(st, StatusCode::OK, "create failed: {v}");
    v["data"].clone()
}

async fn pass(app: &Arc<AppState>) -> i64 {
    ocserve_http::scheduler::pass_for_test(app).await
}

/// Count durable `session.inbox.enqueued` events for a session. The drain
/// task may consume the inbox row immediately (a turn with no provider then
/// fails), so the durable admission event is the evidence the automation
/// actually fired.
fn enqueued_count(app: &Arc<AppState>, sid: &str) -> i64 {
    let r = ocserve_store::pragma::open_reader(&app.db).unwrap();
    r.query_row(
        "SELECT count(*) FROM event WHERE session_id = ?1 AND type LIKE 'session.inbox.enqueued%'",
        [sid],
        |x| x.get::<_, i64>(0),
    )
    .unwrap_or(-1)
}

#[tokio::test]
async fn a_due_automation_admits_a_prompt_and_marks_the_run() {
    let app = app();
    let sid = session(&app).await;
    let s = create(
        &app,
        &sid,
        json!({"type": "at", "at": "in 1 second"}),
        json!({}),
    )
    .await;
    let id = s["id"].as_str().unwrap().to_string();
    assert_eq!(s["status"], "active");
    assert_eq!(s["runCount"], 0);

    pass(&app).await;
    assert_eq!(enqueued_count(&app, &sid), 0, "must not fire early");

    // Move it due now, then run the same pass the loop uses.
    ocserve_http::v2_263::force_due_for_test(&app, &id, 0)
        .await
        .expect("force due");
    pass(&app).await;

    assert_eq!(enqueued_count(&app, &sid), 1, "the wake must be admitted");

    let listed = get(&app, "/api/experimental/automation").await;
    let row = &listed["data"][0];
    assert_eq!(row["runCount"], 1);
    assert_eq!(
        row["status"], "done",
        "a one-shot `at` is done after firing"
    );
    assert!(row["nextDueAt"].is_null(), "no next slot after a one-shot");
    assert!(row["time"]["created"].as_i64().unwrap_or(0) > 0);
    assert!(row["lastRunAt"].as_i64().unwrap_or(0) > 0);
    assert!(
        matches!(row["lastOutcome"].as_str(), Some("fired" | "late")),
        "fired outcome: {row}"
    );

    pass(&app).await;
    assert_eq!(enqueued_count(&app, &sid), 1, "must not fire twice");
}

#[tokio::test]
async fn an_every_automation_advances_instead_of_repeating() {
    let app = app();
    let sid = session(&app).await;
    let s = create(
        &app,
        &sid,
        json!({"type": "every", "every": "1 hour"}),
        json!({}),
    )
    .await;
    let id = s["id"].as_str().unwrap().to_string();
    assert!(s["nextDueAt"].is_number());
    ocserve_http::v2_263::force_due_for_test(&app, &id, 0)
        .await
        .expect("force due");
    pass(&app).await;
    // Move it due again: the automation advances to run 2.
    ocserve_http::v2_263::force_due_for_test(&app, &id, 0)
        .await
        .expect("force due 2");
    pass(&app).await;
    let listed = get(&app, "/api/experimental/automation").await;
    assert_eq!(listed["data"][0]["runCount"], 2);
    assert_eq!(enqueued_count(&app, &sid), 2);
}

#[tokio::test]
async fn a_paused_automation_never_fires() {
    let app = app();
    let sid = session(&app).await;
    let s = create(
        &app,
        &sid,
        json!({"type": "at", "at": "in 1 second"}),
        json!({}),
    )
    .await;
    let id = s["id"].as_str().unwrap().to_string();
    let (st, _) = post(
        &app,
        &format!("/api/experimental/automation/{id}/pause"),
        json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    ocserve_http::v2_263::force_due_for_test(&app, &id, 0)
        .await
        .expect("force due");
    pass(&app).await;
    assert_eq!(
        enqueued_count(&app, &sid),
        0,
        "a paused automation must not fire"
    );
}

#[tokio::test]
async fn a_code_action_records_failure_without_running() {
    let app = app();
    let sid = session(&app).await;
    let s = create(
        &app,
        &sid,
        json!({"type": "at", "at": "in 1 second"}),
        json!({
            "name": "code",
            "action": {"type": "code", "code": "1+1"}
        }),
    )
    .await;
    let id = s["id"].as_str().unwrap().to_string();
    ocserve_http::v2_263::force_due_for_test(&app, &id, 0)
        .await
        .expect("force due");
    pass(&app).await;
    let listed = get(&app, "/api/experimental/automation").await;
    let row = &listed["data"][0];
    assert_eq!(row["runCount"], 1);
    assert_eq!(row["lastOutcome"], "failed");
    assert!(
        row["lastOutput"]
            .as_str()
            .unwrap_or("")
            .contains("D-AUTOMATION-CODE"),
        "honest refusal text: {row}"
    );
}
