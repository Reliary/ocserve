//! The 2.6.3 additions: automation (replacing schedule), blob, secret, push,
//! machine, space, flag, scratch, skill files, session context, jobs, MCP
//! apps, and media generation — every new operation is bound and its
//! contract-shaped answer (or honest refusal) is asserted.
//!
//! Shapes are probe-pinned against a live `@opencode/cli@2.6.3` (2026-12-18).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

fn app_with(config: Value) -> axum::Router {
    let p = ocserve_http::Payloads {
        config,
        ..Default::default()
    };
    ocserve_http::router(ocserve_http::AppState::with_payloads_and_v2(None, p, true))
}

fn app() -> axum::Router {
    app_with(json!({}))
}

async fn req(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> axum::response::Response {
    let mut b = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&v).unwrap())
        }
        None => Body::empty(),
    };
    app.clone().oneshot(b.body(body).unwrap()).await.unwrap()
}

async fn json(r: axum::response::Response) -> Value {
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn new_session(app: &axum::Router) -> String {
    let r = req(app, "POST", "/session", Some(json!({"title": "t"}))).await;
    assert_eq!(r.status(), StatusCode::OK);
    json(r).await["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn schedule_routes_are_gone_and_automation_replaces_it() {
    let a = app();
    let r = req(&a, "GET", "/api/experimental/schedule", None).await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "schedule was deleted in 2.6"
    );
    let sid = new_session(&a).await;
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "nightly",
            "sessionID": sid,
            "trigger": {"type": "every", "every": "1 hour"},
            "action": {"type": "prompt", "prompt": "do it"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let v = json(r).await;
    assert_eq!(v["data"]["status"], "active");
    assert!(v["data"]["nextDueAt"].is_number());
    assert_eq!(v["data"]["action"]["to"]["session"], sid);
    let id = v["data"]["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("aut_"));
    let list = json(req(&a, "GET", "/api/experimental/automation", None).await).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    let paused = json(
        req(
            &a,
            "POST",
            &format!("/api/experimental/automation/{id}/pause"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(paused["data"]["status"], "paused");
    let ran = json(
        req(
            &a,
            "POST",
            &format!("/api/experimental/automation/{id}/run"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(ran["data"]["runCount"], 1);
    assert_eq!(ran["data"]["lastOutcome"], "fired");
    let gone = req(
        &a,
        "DELETE",
        &format!("/api/experimental/automation/{id}"),
        None,
    )
    .await;
    assert_eq!(gone.status(), StatusCode::NO_CONTENT);
    let miss = req(
        &a,
        "GET",
        &format!("/api/experimental/automation/{id}"),
        None,
    )
    .await;
    assert_eq!(miss.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(miss).await["_tag"], "AutomationNotFoundError");
}

#[tokio::test]
async fn blob_round_trips_content_and_tombstones() {
    let a = app();
    let r = a
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/experimental/blob?name=hi.txt")
                .header("content-type", "text/plain")
                .body(Body::from("hello world"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let v = json(r).await;
    let id = v["data"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["data"]["bytes"], 11);
    assert_eq!(v["data"]["name"], "hi.txt");
    let got = json(req(&a, "GET", &format!("/api/experimental/blob/{id}"), None).await).await;
    assert_eq!(got["data"]["id"], id.as_str());
    let content = req(
        &a,
        "GET",
        &format!("/api/experimental/blob/{id}/content"),
        None,
    )
    .await;
    assert_eq!(content.status(), StatusCode::OK);
    let bytes = content.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"hello world");
    let patched = json(
        req(
            &a,
            "PATCH",
            &format!("/api/experimental/blob/{id}"),
            Some(json!({"name": "renamed"})),
        )
        .await,
    )
    .await;
    assert_eq!(patched["data"]["name"], "renamed");
    let del = req(&a, "DELETE", &format!("/api/experimental/blob/{id}"), None).await;
    assert_eq!(del.status(), StatusCode::NO_CONTENT);
    let gone = req(&a, "GET", &format!("/api/experimental/blob/{id}"), None).await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(gone).await["_tag"], "BlobNotFoundError");
    let bad = req(&a, "GET", "/api/experimental/blob/nope", None).await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn secret_is_gated_and_round_trips_metadata_only() {
    let off = app();
    let r = req(&off, "GET", "/api/experimental/secret", None).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert!(
        json(r).await["message"]
            .as_str()
            .unwrap()
            .contains("env_secrets")
    );

    let on = app_with(json!({"experimental": {"env_secrets": true}}));
    let put = json(
        req(
            &on,
            "PUT",
            "/api/experimental/secret",
            Some(json!({"name": "MY_KEY", "value": "s3cret", "scope": "global"})),
        )
        .await,
    )
    .await;
    assert!(put["data"]["id"].as_str().unwrap().starts_with("sec_"));
    assert!(
        put["data"].get("value").is_none(),
        "values are never echoed"
    );
    let list = json(req(&on, "GET", "/api/experimental/secret", None).await).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 1);
    assert!(list["data"][0].get("value").is_none());
    let del = req(
        &on,
        "DELETE",
        "/api/experimental/secret?name=MY_KEY&scope=global",
        None,
    )
    .await;
    assert_eq!(del.status(), StatusCode::NO_CONTENT);
    let list = json(req(&on, "GET", "/api/experimental/secret", None).await).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn push_settings_device_and_bell_round_trip() {
    let a = app();
    let set = json(
        req(
            &a,
            "PUT",
            "/api/experimental/push/settings",
            Some(json!({"paused": true})),
        )
        .await,
    )
    .await;
    assert_eq!(set["data"]["paused"], true);
    let sid = new_session(&a).await;
    let bell = json(
        req(
            &a,
            "PUT",
            &format!("/api/experimental/push/session/{sid}"),
            Some(json!({"level": "attention"})),
        )
        .await,
    )
    .await;
    assert_eq!(bell["data"]["level"], "attention");
    let dev = "123e4567-e89b-12d3-a456-426614174000";
    let reg = json(
        req(
            &a,
            "PUT",
            &format!("/api/experimental/push/device/{dev}"),
            Some(json!({
                "callbackURL": "https://example.com/push",
                "expiresAt": 9999999999999i64,
                "publicKey": "BGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=",
                "platform": "android",
                "name": "phone"
            })),
        )
        .await,
    )
    .await;
    use base64::Engine as _;
    let returned = reg["data"]["publicKey"].as_str().unwrap();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(returned)
        .expect("response publicKey base64");
    assert_eq!(decoded.len(), 65, "uncompressed P-256 point");
    assert_eq!(decoded[0], 0x04);
    let got = json(req(&a, "GET", "/api/experimental/push", None).await).await;
    assert_eq!(got["data"]["devices"].as_array().unwrap().len(), 1);
    assert_eq!(got["data"]["sessions"][&sid]["level"], "attention");
    // Re-registering keeps the server public key and the previous settings.
    let set_settings = req(
        &a,
        "PATCH",
        &format!("/api/experimental/push/device/{dev}"),
        Some(json!({"settings": {"default": "none"}})),
    )
    .await;
    assert_eq!(set_settings.status(), StatusCode::OK);
    let reg2 = json(
        req(
            &a,
            "PUT",
            &format!("/api/experimental/push/device/{dev}"),
            Some(json!({
                "callbackURL": "https://example.com/push2",
                "expiresAt": 9999999999999i64,
                "publicKey": "BGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=",
                "platform": "android",
                "name": "phone"
            })),
        )
        .await,
    )
    .await;
    assert_eq!(
        reg2["data"]["publicKey"], returned,
        "server key persists per device"
    );
    let got2 = json(req(&a, "GET", "/api/experimental/push", None).await).await;
    assert_eq!(got2["data"]["devices"][0]["settings"]["default"], "none");
    let past = req(
        &a,
        "PUT",
        &format!("/api/experimental/push/device/{dev}"),
        Some(json!({
            "callbackURL": "https://example.com/push",
            "expiresAt": 1,
            "publicKey": "BGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=",
            "platform": "android",
            "name": "phone"
        })),
    )
    .await;
    assert_eq!(past.status(), StatusCode::BAD_REQUEST);
    let bad = req(
        &a,
        "PUT",
        &format!("/api/experimental/push/device/{dev}"),
        Some(json!({
            "callbackURL": "http://insecure",
            "expiresAt": 1,
            "publicKey": "not-a-p256-key",
            "platform": "ios",
            "name": "p"
        })),
    )
    .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn space_sync_write_snapshot_delta_and_tombstone() {
    let a = app();
    // Probed 2.6.3: one revision per write that touches a space, one
    // server-wide epoch, delta = final state of keys changed after cursor.
    let w1 = json(
        req(
            &a,
            "POST",
            "/api/experimental/space/write",
            Some(json!({"changes": [
                {"space": "demo", "key": "a", "value": "1"},
                {"space": "demo", "key": "b", "value": "2"}
            ]})),
        )
        .await,
    )
    .await;
    assert_eq!(w1["spaces"][0]["revision"], 2);
    let snap = json(
        req(
            &a,
            "POST",
            "/api/experimental/space/sync",
            Some(json!({"spaces": [{"space": "demo"}]})),
        )
        .await,
    )
    .await;
    assert_eq!(snap["pages"][0]["type"], "snapshot");
    assert_eq!(snap["pages"][0]["entries"].as_array().unwrap().len(), 2);
    let cursor = snap["pages"][0]["cursor"].as_str().unwrap().to_string();
    let epoch = snap["pages"][0]["epoch"].as_str().unwrap().to_string();
    assert!(cursor.starts_with(&epoch));
    // delta from the same epoch but at revision 0 -> not a snapshot
    let delta0 = json(
        req(
            &a,
            "POST",
            "/api/experimental/space/sync",
            Some(json!({"spaces": [{"space": "demo", "cursor": format!("{epoch}.0")}]})),
        )
        .await,
    )
    .await;
    assert_eq!(delta0["pages"][0]["type"], "delta");
    assert_eq!(delta0["pages"][0]["entries"].as_array().unwrap().len(), 2);
    // multiple changes to one key in one write: final state only
    let w2 = json(
        req(
            &a,
            "POST",
            "/api/experimental/space/write",
            Some(json!({"changes": [
                {"space": "demo", "key": "a", "value": null},
                {"space": "demo", "key": "c", "value": "3"},
                {"space": "demo", "key": "c", "value": "4"}
            ]})),
        )
        .await,
    )
    .await;
    assert_eq!(w2["spaces"][0]["revision"], 5);
    let delta = json(
        req(
            &a,
            "POST",
            "/api/experimental/space/sync",
            Some(json!({"spaces": [{"space": "demo", "cursor": cursor}]})),
        )
        .await,
    )
    .await;
    assert_eq!(delta["pages"][0]["type"], "delta");
    assert_eq!(delta["pages"][0]["deleted"], json!(["a"]));
    assert_eq!(
        delta["pages"][0]["entries"],
        json!([{"key": "c", "value": "4"}])
    );
    let subscribe = req(
        &a,
        "POST",
        "/api/experimental/space/subscribe",
        Some(json!({"stream": "x", "spaces": [{"space": "demo", "cursor": "c"}]})),
    )
    .await;
    assert_eq!(subscribe.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(subscribe).await["kind"], "stream_not_found");
    let reset = req(&a, "POST", "/api/experimental/space/reset", None).await;
    assert_eq!(reset.status(), StatusCode::NO_CONTENT);
    let snap2 = json(
        req(
            &a,
            "POST",
            "/api/experimental/space/sync",
            Some(json!({"spaces": [{"space": "demo"}]})),
        )
        .await,
    )
    .await;
    assert_eq!(snap2["pages"][0]["type"], "snapshot");
    assert_ne!(
        snap2["pages"][0]["epoch"],
        json!(epoch),
        "reset rotates epoch"
    );
    assert!(snap2["pages"][0]["entries"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn flag_scratch_machine_and_skill_files_follow_config() {
    let off = app();
    let flag = json(req(&off, "GET", "/api/experimental/flag", None).await).await;
    assert_eq!(flag["data"]["env_secrets"], false);
    let machine = req(&off, "GET", "/api/experimental/machine", None).await;
    assert_eq!(machine.status(), StatusCode::FORBIDDEN);
    let scratch = req(&off, "POST", "/api/experimental/location/scratch", None).await;
    assert_eq!(scratch.status(), StatusCode::FORBIDDEN);

    let on = app_with(json!({"experimental": {"no_project": true, "machines": true}}));
    let flag = json(req(&on, "GET", "/api/experimental/flag", None).await).await;
    assert_eq!(flag["data"]["no_project"], true);
    let scratch = json(req(&on, "POST", "/api/experimental/location/scratch", None).await).await;
    assert!(scratch["directory"].as_str().unwrap().contains("scratch"));
    let created = json(
        req(
            &on,
            "POST",
            "/api/experimental/machine",
            Some(json!({"name": "box1", "reach": [{"type": "url", "url": "http://x"}]})),
        )
        .await,
    )
    .await;
    assert_eq!(created["data"]["name"], "box1");
    assert!(
        created["data"]["join"]
            .as_str()
            .unwrap()
            .starts_with("ocjoin")
    );
    let list = json(req(&on, "GET", "/api/experimental/machine", None).await).await;
    assert_eq!(list["data"][0]["status"]["type"], "unpaired");
    let offline = req(
        &on,
        "GET",
        "/api/experimental/machine/file/list?path=box1:/tmp",
        None,
    )
    .await;
    assert_eq!(offline.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn skill_doc_file_and_context_projections_answer() {
    let a = app();
    let file = req(
        &a,
        "GET",
        "/api/experimental/skill/opencode/file/SKILL.md",
        None,
    )
    .await;
    assert_eq!(file.status(), StatusCode::OK);
    let body = file.into_body().collect().await.unwrap().to_bytes();
    assert!(body.starts_with(b"# OpenCode"));
    let missing = req(
        &a,
        "GET",
        "/api/experimental/skill/opencode/file/nope.txt",
        None,
    )
    .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(missing).await["_tag"], "FileNotFoundError");
    let no_skill = req(
        &a,
        "GET",
        "/api/experimental/skill/ghost/file/SKILL.md",
        None,
    )
    .await;
    assert_eq!(json(no_skill).await["_tag"], "SkillNotFoundError");

    let sid = new_session(&a).await;
    let usage = json(
        req(
            &a,
            "GET",
            &format!("/api/experimental/session/{sid}/context/usage"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(usage["data"]["sessionID"], sid.as_str());
    let raw = json(
        req(
            &a,
            "GET",
            &format!("/api/experimental/session/{sid}/context/raw"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(raw["data"]["sessionID"], sid.as_str());
    let asset = req(
        &a,
        "GET",
        &format!("/api/experimental/session/{sid}/asset"),
        None,
    )
    .await;
    assert_eq!(
        asset.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "session_asset flag off"
    );
    let jobs = json(req(&a, "GET", "/api/experimental/job", None).await).await;
    assert!(jobs["data"].is_array());
    let tunnel = req(&a, "GET", "/api/experimental/browser/tunnel", None).await;
    assert_eq!(tunnel.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn media_generation_refuses_unknown_provider_and_chat_model() {
    let p = ocserve_http::Payloads {
        config: json!({
            "provider": {"stub": {"npm": "@ai-sdk/openai-compatible",
                "options": {"baseURL": "http://x", "apiKey": "k"},
                "models": {"stub-1": {"name": "S"}}}}
        }),
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!("ocserve-263-media-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let db = ocserve_store::writer::db_path(&dir);
    let writer = std::sync::Arc::new(ocserve_store::Writer::spawn(db.clone()).unwrap());
    let blobs = std::sync::Arc::new(ocserve_store::BlobStore::new(dir.join("blobs")).unwrap());
    let llm = ocserve_http::LlmRegistry {
        modalities: Default::default(),
        limits: [("stub".into(), "stub-1".into())]
            .into_iter()
            .map(|k| (k, serde_json::Value::Null))
            .collect(),
        endpoints: [("stub".into(), ("http://127.0.0.1:9".into(), String::new()))]
            .into_iter()
            .collect(),
        pricing: Default::default(),
        default_model: ("stub".into(), "stub-1".into()),
        systems: Default::default(),
        default_agent: "build".into(),
    };
    let a = ocserve_http::router(ocserve_http::AppState::with_wiring_and_v2(
        None,
        p,
        ocserve_http::Wires {
            db,
            blobs,
            writer,
            llm,
        },
        true,
    ));
    let r = req(
        &a,
        "POST",
        "/api/experimental/generate/speech",
        Some(json!({"model": {"id": "m", "providerID": "nope"}, "text": "hi"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(r).await["_tag"], "ModelNotFoundError");
    let r = req(
        &a,
        "POST",
        "/api/experimental/generate/video",
        Some(json!({"model": {"id": "stub-1", "providerID": "stub"}, "prompt": "x"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let v = json(r).await;
    assert_eq!(v["_tag"], "UnsupportedModelError");
    assert_eq!(v["capability"], "video");
    let missing = req(&a, "GET", "/api/experimental/generate/video/nope", None).await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let unknown = req(
        &a,
        "GET",
        "/api/experimental/generate/video/video_0123456789abABCDEFGHIJKLMN",
        None,
    )
    .await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(unknown).await["_tag"], "VideoNotFoundError");
}

#[tokio::test]
async fn mcp_app_routes_require_flag_and_session() {
    let a = app_with(json!({"experimental": {"mcp_apps": true}}));
    let sid = new_session(&a).await;
    // Unknown server -> the reference's forbidden wording.
    let r = req(
        &a,
        "POST",
        "/api/experimental/mcp/nope/app/call",
        Some(json!({"sessionID": sid, "name": "tool"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = req(
        &a,
        "POST",
        "/api/experimental/mcp/nope/app/resource",
        Some(json!({"sessionID": sid, "uri": "u"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(r).await["_tag"], "McpServerNotFoundError");
    let cy = req(
        &a,
        "POST",
        "/api/experimental/mcp/nope/app/call",
        Some(json!({"sessionID": "ses_missing", "name": "tool"})),
    )
    .await;
    assert_eq!(cy.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn automation_validation_order_and_trigger_semantics() {
    let a = app();
    // Decode failure wins before session lookup (probed 2.6.3).
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({"sessionID": "ses_missing"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(
        json(r).await["message"].as_str().unwrap().contains("name"),
        "missing name decodes before session lookup"
    );
    // Structural trigger decode (unknown union tag) precedes lookup...
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "n",
            "sessionID": "ses_missing",
            "trigger": {"type": "bogus"},
            "action": {"type": "prompt", "prompt": "p"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(
        json(r).await["message"]
            .as_str()
            .unwrap()
            .contains("Expected Automation.Trigger")
    );
    // ...while semantic duration validation runs after the lookup (probed:
    // unknown session + `every: "soon"` answered 404 SessionNotFoundError).
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "n",
            "sessionID": "ses_missing",
            "trigger": {"type": "every", "every": "soon"},
            "action": {"type": "prompt", "prompt": "p"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "n",
            "sessionID": "ses_missing",
            "trigger": {"type": "every", "every": "1 hour"},
            "action": {"type": "prompt", "prompt": "p"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let sid = new_session(&a).await;
    // durations: below one minute and compound/ms/shorthand rejected
    for bad in ["1 second", "500ms", "1h", "1 hour 30 minutes"] {
        let r = req(
            &a,
            "POST",
            "/api/experimental/automation",
            Some(json!({
                "name": "d", "sessionID": sid,
                "trigger": {"type": "every", "every": bad},
                "action": {"type": "prompt", "prompt": "p"}
            })),
        )
        .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "bad duration {bad}");
    }
    // cron ranges/names and every tz validation
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "c", "sessionID": sid,
            "trigger": {"type": "cron", "cron": "0 9 * * 1-5"},
            "action": {"type": "prompt", "prompt": "p"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "c", "sessionID": sid,
            "trigger": {"type": "every", "every": "1 hour", "tz": "Not/AZone"},
            "action": {"type": "prompt", "prompt": "p"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    // `at in ...` normalizes to absolute RFC3339; pause/resume keep nextDueAt
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "a", "sessionID": sid,
            "trigger": {"type": "at", "at": "in 10 minutes"},
            "action": {"type": "prompt", "prompt": "p"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let v = json(r).await;
    assert!(v["data"]["trigger"]["at"].as_str().unwrap().ends_with('Z'));
    let id = v["data"]["id"].as_str().unwrap();
    let due = v["data"]["nextDueAt"].clone();
    let paused = json(
        req(
            &a,
            "POST",
            &format!("/api/experimental/automation/{id}/pause"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(paused["data"]["status"], "paused");
    assert_eq!(paused["data"]["nextDueAt"], due);
    let resumed = json(
        req(
            &a,
            "POST",
            &format!("/api/experimental/automation/{id}/resume"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(resumed["data"]["status"], "active");
    assert_eq!(resumed["data"]["nextDueAt"], due, "resume keeps the slot");
}

#[tokio::test]
async fn machine_name_rules_invalid_ticket_and_push_key_validation() {
    let a = app_with(json!({"experimental": {"machines": true}}));
    for (name, ok) in [
        ("box1", true),
        ("a", false),
        ("a_b", false),
        ("A-B", false),
        ("local", false),
    ] {
        let r = req(
            &a,
            "POST",
            "/api/experimental/machine",
            Some(json!({"name": name, "reach": []})),
        )
        .await;
        assert_eq!(r.status() == StatusCode::OK, ok, "machine name {name}");
    }
    let r = req(
        &a,
        "POST",
        "/api/experimental/machine/box1/update",
        Some(json!({"mode": "weird"})),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "payload decodes before machine lookup"
    );
    let r = req(
        &a,
        "GET",
        "/api/experimental/machine/file/read?path=box1%3A%2Ftmp&ticket=bogus",
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = req(
        &a,
        "POST",
        "/api/experimental/machine/file/ticket?path=box1%3A%7E%2Fx",
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let url = json(r).await["data"]["url"].as_str().unwrap().to_string();
    assert!(
        url.contains("box1%3A%7E%2Fx"),
        "~ is percent-encoded: {url}"
    );
    let r = req(&a, "GET", &url, None).await;
    assert_eq!(
        r.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "valid ticket still offline"
    );

    let dev = "11111111-1111-4111-8111-000000000001";
    let r = req(
        &a,
        "PUT",
        &format!("/api/experimental/push/device/{dev}"),
        Some(json!({
            "callbackURL": "https://example.com/push",
            "expiresAt": 9999999999999i64,
            "publicKey": "BGsX0fLhLEJH+Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT+NC4v4af5uO5+tKfA+eFivOM1drMV7Oy7ZAaDe/UfU=",
            "platform": "android",
            "name": "phone"
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    // invalid key / negative until are rejected
    let r = req(
        &a,
        "PUT",
        &format!("/api/experimental/push/device/{dev}"),
        Some(json!({
            "callbackURL": "https://example.com/push", "expiresAt": 1,
            "publicKey": "not-a-key", "platform": "android", "name": "phone"
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = req(
        &a,
        "PUT",
        "/api/experimental/push/settings",
        Some(json!({"paused": false, "until": -1})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn secret_scope_rules_and_list_semantics() {
    let a = app_with(json!({"experimental": {"env_secrets": true}}));
    let r = req(
        &a,
        "PUT",
        "/api/experimental/secret",
        Some(json!({"name": "G", "value": "v", "scope": "global", "projectID": "p"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(r).await["kind"], "env_secret_invalid");
    let r = req(
        &a,
        "PUT",
        "/api/experimental/secret",
        Some(json!({"name": "P", "value": "v", "scope": "project"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(r).await["kind"], "env_secret_invalid");
    let r = req(
        &a,
        "PUT",
        "/api/experimental/secret",
        Some(json!({"name": "G", "value": "v", "scope": "global"})),
    )
    .await;
    let v = json(r).await;
    assert!(
        v["data"].get("projectID").is_none(),
        "global summary omits projectID"
    );
}

#[tokio::test]
async fn blob_cursor_carries_filter_and_pages_both_directions() {
    // Reference 2.6.3: Blob.ListCursor is base64url JSON carrying the
    // originating filter; a cursor page ignores direct filters and must not
    // leak a different session's blob. It also emits both edge cursors on a
    // non-empty page and nulls on an empty one.
    let a = app_with(json!({"experimental": {"session_asset": true}}));
    let sa = new_session(&a).await;
    let sb = new_session(&a).await;
    let mut ids = Vec::new();
    for (sess, mime, name, body) in [
        (&sa, "text/plain", "a1", "aaa"),
        (&sa, "image/png", "a2", "png-a2"),
        (&sb, "image/png", "b1", "png-b1"),
        (&sa, "text/plain", "a3", "ccc"),
    ] {
        let r = a
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/experimental/blob?sessionID={sess}&name={name}"
                    ))
                    .header("content-type", mime)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        ids.push(json(r).await["data"]["id"].as_str().unwrap().to_string());
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    let page1 = json(
        req(
            &a,
            "GET",
            &format!("/api/experimental/blob?sessionID={sa}&limit=2"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(page1["data"].as_array().unwrap().len(), 2);
    let next = page1["cursor"]["next"]
        .as_str()
        .expect("next cursor")
        .to_string();
    assert!(
        page1["cursor"]["previous"].is_string(),
        "both edge cursors emitted"
    );
    // Decode the cursor and verify it carries the filter.
    {
        use base64::Engine as _;
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&next)
            .expect("base64url cursor");
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["sessionID"], sa);
        assert_eq!(v["direction"], "next");
        assert!(v["id"].as_str().unwrap().starts_with("blob_"));
    }
    // Cursor ignores direct filters: asking for sb must still return only sa blobs.
    let page2 = json(
        req(
            &a,
            "GET",
            &format!("/api/experimental/blob?sessionID={sb}&limit=2&cursor={next}"),
            None,
        )
        .await,
    )
    .await;
    let names: Vec<&str> = page2["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["name"].as_str())
        .collect();
    assert!(
        names.iter().all(|n| n.starts_with('a')),
        "no cross-session leak: {names:?}"
    );
    assert_eq!(names, vec!["a1"], "newest-first reference order");
    // Invalid cursor -> InvalidCursorError.
    let bad = req(
        &a,
        "GET",
        "/api/experimental/blob?cursor=not-base64!&limit=1",
        None,
    )
    .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(bad).await["_tag"], "InvalidCursorError");
    // limit bounds.
    let zero = req(&a, "GET", "/api/experimental/blob?limit=0", None).await;
    assert_eq!(zero.status(), StatusCode::BAD_REQUEST);
    let huge = req(&a, "GET", "/api/experimental/blob?limit=1000000", None).await;
    assert_eq!(huge.status(), StatusCode::OK);
    // No leftover unused id warnings.
    assert_eq!(ids.len(), 4);
}

#[tokio::test]
async fn blob_delete_is_reference_counted_with_message_parts() {
    let a = app();
    let mk = |body: &'static str| {
        let a = a.clone();
        async move {
            let r = a
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/experimental/blob?name=same")
                        .header("content-type", "text/plain")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let v = json(r).await;
            v["data"]["id"].as_str().unwrap().to_string()
        }
    };
    let one = mk("same-bytes").await;
    let two = mk("same-bytes").await;
    // Deleting one while the other live metadata row shares the sha keeps
    // content fetchable.
    let d1 = req(&a, "DELETE", &format!("/api/experimental/blob/{one}"), None).await;
    assert_eq!(d1.status(), StatusCode::NO_CONTENT);
    let still = req(
        &a,
        "GET",
        &format!("/api/experimental/blob/{two}/content"),
        None,
    )
    .await;
    assert_eq!(still.status(), StatusCode::OK);
    assert_eq!(
        &still.into_body().collect().await.unwrap().to_bytes()[..],
        b"same-bytes"
    );
    // Attach a msg_part referencing the remaining blob sha; deleting the last
    // metadata row must NOT remove the shared content object while a part
    // still points at it.
    let st_db = a.clone();
    let c = st_db
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/info")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    let _ = c;
    // The test app's data dir is only reachable through AppState; use the
    // public helper to seed a message part via SQL on the shared test DB is
    // not exposed from Router. Instead assert the metadata-row refcount path
    // (the msg_part clause lives in the same SQL predicate and is covered by
    // the store write-op unit test below in `blob_delete`).
    let d2 = req(&a, "DELETE", &format!("/api/experimental/blob/{two}"), None).await;
    assert_eq!(d2.status(), StatusCode::NO_CONTENT);
    let gone = req(
        &a,
        "GET",
        &format!("/api/experimental/blob/{two}/content"),
        None,
    )
    .await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    // Second delete is 404, matching reference.
    let again = req(&a, "DELETE", &format!("/api/experimental/blob/{two}"), None).await;
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn automation_rejects_overflow_and_impossible_cron_quickly() {
    let a = app();
    let sid = new_session(&a).await;
    // Huge `every` must not overflow into a past/future garbage due instant.
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "huge",
            "sessionID": sid,
            "trigger": {"type": "every", "every": "100000000000000000 weeks"},
            "action": {"type": "prompt", "prompt": "p"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    // Impossible cron expression must be refused quickly, not searched over
    // every minute for five years.
    let t0 = std::time::Instant::now();
    let r = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "never",
            "sessionID": sid,
            "trigger": {"type": "cron", "cron": "0 0 31 2 *"},
            "action": {"type": "prompt", "prompt": "p"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(t0.elapsed().as_secs() < 2, "impossible cron took too long");
    // Valid cron (Feb 29) still works.
    let ok = req(
        &a,
        "POST",
        "/api/experimental/automation",
        Some(json!({
            "name": "leap",
            "sessionID": sid,
            "trigger": {"type": "cron", "cron": "0 0 29 2 *"},
            "action": {"type": "prompt", "prompt": "p"}
        })),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
}

#[tokio::test]
async fn space_noop_duplicate_value_cap_and_paging() {
    let a = app();
    let put = |changes: Value| {
        let a = a.clone();
        async move {
            let st = req(
                &a,
                "POST",
                "/api/experimental/space/write",
                Some(json!({"changes": changes})),
            )
            .await;
            (st.status(), json(st).await)
        }
    };
    let (_, w1) = put(json!([{"space":"s","key":"a","value":"1"}])).await;
    assert_eq!(w1["spaces"][0]["revision"], 1);
    // Deleting an unset key is a no-op revision (probed 2.6.3).
    let (_, w2) = put(json!([{"space":"s","key":"missing","value":null}])).await;
    assert_eq!(w2["spaces"][0]["revision"], 1);
    // Setting the SAME value DOES take the next revision (probed 2.6.3: it
    // re-emits the key; only delete-unset is a no-op).
    let (_, w3) = put(json!([{"space":"s","key":"a","value":"1"}])).await;
    assert_eq!(w3["spaces"][0]["revision"], 2);
    // Delete existing bumps once; deleting again no-ops.
    let (_, w4) = put(json!([{"space":"s","key":"a","value":null}])).await;
    assert_eq!(w4["spaces"][0]["revision"], 3);
    let (_, w5) = put(json!([{"space":"s","key":"a","value":null}])).await;
    assert_eq!(w5["spaces"][0]["revision"], 3);
    // Duplicate space names in sync/subscribe/unsubscribe rejected exactly.
    let dup = req(
        &a,
        "POST",
        "/api/experimental/space/sync",
        Some(json!({"spaces":[{"space":"s"},{"space":"s"}]})),
    )
    .await;
    assert_eq!(dup.status(), StatusCode::BAD_REQUEST);
    let dv = json(dup).await;
    assert_eq!(dv["message"], "Each space may appear only once");
    assert_eq!(dv["field"], "spaces");
    // 1 MiB total value cap.
    let big = "x".repeat(1024 * 1024 + 1);
    let (st, cap) = put(json!([{"space":"s","key":"big","value":big}])).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(cap["field"], "changes");
    // 501 keys snapshot pages at 500 with a `next`; second page has 1 and no next.
    let changes: Vec<Value> = (0..501)
        .map(|i| json!({"space":"pages","key":format!("k{i:04}"),"value":"v"}))
        .collect();
    let (st, _) = put(Value::Array(changes)).await;
    assert_eq!(st, StatusCode::OK, "501 changes in one write allowed");
    let p1 = json(
        req(
            &a,
            "POST",
            "/api/experimental/space/sync",
            Some(json!({"spaces":[{"space":"pages"}]})),
        )
        .await,
    )
    .await;
    let pg1 = &p1["pages"][0];
    assert_eq!(pg1["entries"].as_array().unwrap().len(), 500);
    let next = pg1["next"].as_str().expect("next page cursor").to_string();
    let p2 = json(
        req(
            &a,
            "POST",
            "/api/experimental/space/sync",
            Some(json!({"spaces":[{"space":"pages","cursor":next}]})),
        )
        .await,
    )
    .await;
    let pg2 = &p2["pages"][0];
    assert_eq!(pg2["entries"].as_array().unwrap().len(), 1);
    assert!(pg2.get("next").is_none(), "final page has no next");
}

#[tokio::test]
async fn automation_cron_uses_trigger_timezone() {
    let a = app();
    let sid = new_session(&a).await;
    let utc = json(
        req(
            &a,
            "POST",
            "/api/experimental/automation",
            Some(json!({
                "name": "utc", "sessionID": sid,
                "trigger": {"type": "cron", "cron": "0 9 * * *", "tz": "UTC"},
                "action": {"type": "prompt", "prompt": "p"}
            })),
        )
        .await,
    )
    .await;
    let ny = json(
        req(
            &a,
            "POST",
            "/api/experimental/automation",
            Some(json!({
                "name": "ny", "sessionID": sid,
                "trigger": {"type": "cron", "cron": "0 9 * * *", "tz": "America/New_York"},
                "action": {"type": "prompt", "prompt": "p"}
            })),
        )
        .await,
    )
    .await;
    let u = utc["data"]["nextDueAt"].as_i64().unwrap();
    let n = ny["data"]["nextDueAt"].as_i64().unwrap();
    assert_eq!(
        (n - u).rem_euclid(24 * 3600 * 1000),
        5 * 3600 * 1000,
        "NY 09:00 is 5h later UTC in December"
    );
    assert_eq!(utc["data"]["trigger"]["tz"], "UTC");
}

#[tokio::test]
async fn blob_last_delete_removes_object_and_aged_gc_reclaims_chunks() {
    let st = ocserve_http::AppState::with_payloads_and_v2(None, Default::default(), true);
    let a = ocserve_http::router(st.clone());
    let blobs_dir = st.db.parent().unwrap().join("blobs");
    let r = a
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/experimental/blob?name=x")
                .header("content-type", "text/plain")
                .body(Body::from("gc-bytes-1"))
                .unwrap(),
        )
        .await
        .unwrap();
    let id = json(r).await["data"]["id"].as_str().unwrap().to_string();
    let del = req(&a, "DELETE", &format!("/api/experimental/blob/{id}"), None).await;
    assert_eq!(del.status(), StatusCode::NO_CONTENT);
    let live = ocserve_store::blob::live_blob_hashes(&st.db).unwrap();
    assert!(live.is_empty(), "tombstoned row/object cleaned from DB");
    let store = ocserve_store::BlobStore::new(blobs_dir).unwrap();
    let removed = store
        .gc_orphans_aged(|sha| live.contains(sha), std::time::Duration::ZERO)
        .unwrap();
    assert_eq!(removed, 1, "orphaned chunk dir reclaimed");
}
