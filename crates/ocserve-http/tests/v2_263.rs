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
                "publicKey": "pub",
                "platform": "android",
                "name": "phone"
            })),
        )
        .await,
    )
    .await;
    assert_eq!(reg["data"]["publicKey"], "pub");
    let got = json(req(&a, "GET", "/api/experimental/push", None).await).await;
    assert_eq!(got["data"]["devices"].as_array().unwrap().len(), 1);
    assert_eq!(got["data"]["sessions"][&sid]["level"], "attention");
    let bad = req(
        &a,
        "PUT",
        &format!("/api/experimental/push/device/{dev}"),
        Some(json!({
            "callbackURL": "http://insecure",
            "expiresAt": 1,
            "publicKey": "p",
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
    assert_eq!(w1["spaces"][0]["revision"], 2, "one revision per change");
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
    let w2 = json(
        req(
            &a,
            "POST",
            "/api/experimental/space/write",
            Some(json!({"changes": [
                {"space": "demo", "key": "a", "value": null},
                {"space": "demo", "key": "c", "value": "3"}
            ]})),
        )
        .await,
    )
    .await;
    assert_eq!(w2["spaces"][0]["revision"], 4);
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
    assert_eq!(delta["pages"][0]["deleted"][0], "a");
    assert_eq!(delta["pages"][0]["entries"][0]["key"], "c");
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
        limits: Default::default(),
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
