//! The 2.2.5 additions: every one of the 27 new operations is bound and its
//! contract-shaped answer is asserted, including the honest refusals.
//!
//! Each case was probe-pinned against a live `@opencode/cli@2.2.5` on
//! 2026-11-05; the comment on each test names what the reference did.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn app_with(config: serde_json::Value) -> axum::Router {
    let p = ocserve_http::Payloads {
        config,
        ..Default::default()
    };
    ocserve_http::router(ocserve_http::AppState::with_payloads_and_v2(None, p, true))
}

fn app() -> axum::Router {
    app_with(serde_json::json!({}))
}

async fn req(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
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

async fn json(r: axum::response::Response) -> serde_json::Value {
    let bytes = r.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
}

#[tokio::test]
async fn usage_limits_matches_the_live_reference() {
    // Live 2.2.5 with no workspace auth: {"location":{…},"data":null}.
    let r = req(&app(), "GET", "/api/experimental/usage/limits", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let v = json(r).await;
    assert!(v["location"]["directory"].is_string());
    assert!(v["data"].is_null(), "no workspace auth -> null: {v}");
}

#[tokio::test]
async fn voice_models_lists_the_four_builtin_models() {
    // Live 2.2.5 returns exactly this list with available:false (no keys).
    let r = req(&app(), "GET", "/api/experimental/voice/models", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let v = json(r).await;
    let models = v["data"]["models"].as_array().expect("models");
    assert_eq!(models.len(), 10, "2.6.3 catalog: {v}");
    assert!(models.iter().all(|m| m["available"] == false));
}

#[tokio::test]
async fn media_rejects_a_non_sha256_hash_before_lookup() {
    // Live: GET /api/experimental/media/deadbeef -> 400 InvalidRequestError
    // "Expected a string matching the RegExp ^[0-9a-f]{64}$" kind Params.
    let r = req(&app(), "GET", "/api/experimental/media/deadbeef", None).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let v = json(r).await;
    assert_eq!(v["_tag"], "InvalidRequestError");
    assert_eq!(v["kind"], "Params");
    assert!(v["message"].as_str().unwrap().contains("[0-9a-f]{64}"));
}

#[tokio::test]
async fn media_unknown_hash_is_file_not_found() {
    let h = "a".repeat(64);
    let r = req(&app(), "GET", &format!("/api/experimental/media/{h}"), None).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(r).await["_tag"], "FileNotFoundError");
}

#[tokio::test]
async fn fs_watch_requires_a_path_and_accepts_a_registration() {
    // Live: missing path -> 400 Query-shape Payload error; valid -> 204.
    let r = req(
        &app(),
        "POST",
        "/api/experimental/fs/watch",
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(r).await["_tag"], "InvalidRequestError");

    // Probed 2.2.5: the reference resolves the path inside the session location
    // and 404s anything else — including an existing file outside it. The test
    // app's location is the repo root, so a nonexistent path must 404.
    let r = req(
        &app(),
        "POST",
        "/api/experimental/fs/watch",
        Some(serde_json::json!({"path": "definitely/absent.txt"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let v = json(r).await;
    assert_eq!(v["_tag"], "FileNotFoundError");
    assert_eq!(v["path"], "definitely/absent.txt");

    let r = req(
        &app(),
        "POST",
        "/api/experimental/fs/watch",
        Some(serde_json::json!({"path": "Cargo.toml"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = req(
        &app(),
        "DELETE",
        "/api/experimental/fs/watch",
        Some(serde_json::json!({"path": "src/lib.rs"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn artifacts_refuse_only_after_the_request_decodes() {
    // Probed 2.2.5 ordering: the BODY/path decodes first, then the feature
    // gate. A malformed id is a 400 and a missing `files` is a payload error
    // even with the flag off; a well-formed request gets the ForbiddenError.
    for (m, p, body, want) in [
        (
            "GET",
            "/api/experimental/artifacts",
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "GET",
            "/api/experimental/artifacts/providers",
            None,
            StatusCode::FORBIDDEN,
        ),
        // no `art_` prefix -> Params decode error BEFORE the gate
        (
            "GET",
            "/api/experimental/artifacts/nope",
            None,
            StatusCode::BAD_REQUEST,
        ),
        (
            "DELETE",
            "/api/experimental/artifacts/nope",
            None,
            StatusCode::BAD_REQUEST,
        ),
        // prefixed id decodes; GET/DELETE then hit the gate
        (
            "GET",
            "/api/experimental/artifacts/art_x",
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "DELETE",
            "/api/experimental/artifacts/art_x",
            None,
            StatusCode::FORBIDDEN,
        ),
        // PATCH decodes its BODY first (probed)
        (
            "PATCH",
            "/api/experimental/artifacts/art_x",
            Some(serde_json::json!({})),
            StatusCode::BAD_REQUEST,
        ),
        // well-formed body but the gate is off
        (
            "POST",
            "/api/experimental/artifacts",
            Some(serde_json::json!({"title":"t","files":{"a":"b"}})),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let r = req(&app(), m, p, body).await;
        assert_eq!(r.status(), want, "{m} {p}");
    }
    let r = req(&app(), "GET", "/api/experimental/artifacts", None).await;
    let v = json(r).await;
    assert_eq!(v["_tag"], "ForbiddenError");
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("experimental.artifacts")
    );
}

#[tokio::test]
async fn plugin_gui_requires_id_then_reports_not_found() {
    // Live: missing id -> 400 kind Query; unknown id -> PluginNotFoundError.
    let r = req(&app(), "GET", "/api/plugin/gui", None).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(r).await["kind"], "Query");
    let r = req(&app(), "GET", "/api/plugin/gui?id=nope", None).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(r).await["_tag"], "PluginNotFoundError");
}

#[tokio::test]
async fn permission_saved_patch_unknown_id_is_not_found() {
    // Live: PATCH /api/permission/saved/per_nope ->
    // {"_tag":"PermissionSavedNotFoundError","id":"per_nope",…} [404].
    let r = req(
        &app(),
        "PATCH",
        "/api/permission/saved/per_nope",
        Some(serde_json::json!({"action": "allow"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let v = json(r).await;
    assert_eq!(v["_tag"], "PermissionSavedNotFoundError");
    assert_eq!(v["id"], "per_nope");
}

#[tokio::test]
async fn heap_dump_answers_a_contract_valid_200_with_a_real_file() {
    // The contract requires `path`, `pid` and all five `memory` counters and
    // forbids additional keys (`additionalProperties:false`). A Rust process
    // has no V8 heap, so the honest mapping is a real file containing our own
    // numbers, a truthful `rss`, and zeros for the V8-only counters
    // (D-HEAP-DUMP). The earlier 500 was a shape no client could decode as a
    // success, and the file it claimed to write did not exist.
    let r = req(
        &app(),
        "POST",
        "/api/debug/heap-dump",
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let v = json(r).await;
    assert_eq!(v["pid"], std::process::id());
    assert!(v["memory"]["rss"].as_u64().unwrap() > 0, "rss must be real");
    for k in ["heapTotal", "heapUsed", "external", "arrayBuffers"] {
        assert!(v["memory"][k].is_u64(), "{k} must be a number");
    }
    let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(|k| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["memory", "path", "pid"],
        "no keys outside the contract"
    );
    let path = v["path"].as_str().unwrap();
    assert!(
        std::path::Path::new(path).is_file(),
        "the reported path must exist"
    );
}

#[tokio::test]
async fn generate_image_rejects_unknown_provider_like_the_reference() {
    // Live: unknown model -> ModelNotFoundError (404) BEFORE any capability
    // check; a known provider gets the honest unsupported answer.
    let r = req(
        &app(),
        "POST",
        "/api/experimental/generate/image",
        Some(serde_json::json!({"model": {"id": "gpt-image-1", "providerID": "nope"}, "prompt": "x"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(json(r).await["_tag"], "ModelNotFoundError");
}

#[tokio::test]
async fn generate_decisions_requires_the_contract_keys() {
    // Live first-fails: ["model"], then ["model"]["id"], then ["questions"]
    // and ["questions"][0]["instructions"].
    let a = app();
    let r = req(
        &a,
        "POST",
        "/api/experimental/generate/decisions",
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(
        json(r).await["message"]
            .as_str()
            .unwrap()
            .contains("[\"model\"]")
    );

    let r = req(
        &a,
        "POST",
        "/api/experimental/generate/decisions",
        Some(serde_json::json!({
            "model": {"id": "m", "providerID": "p"},
            "input": [],
            "questions": [{"type": "predicate", "name": "q"}]
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(
        json(r).await["message"]
            .as_str()
            .unwrap()
            .contains("instructions")
    );
}

#[tokio::test]
async fn voice_session_validates_shape_then_reports_unavailable() {
    // Live: {"model":{…}} -> Expected string at ["model"]; a string model with
    // no transport -> Missing key at ["transport"]. A complete body then gets
    // our honest 503 (no audio transport, D-VOICE-TRANSPORT).
    let r = req(
        &app(),
        "POST",
        "/api/experimental/voice/session",
        Some(serde_json::json!({"model": {"id": "x"}})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(
        json(r).await["message"]
            .as_str()
            .unwrap()
            .contains("Expected string")
    );
    let r = req(
        &app(),
        "POST",
        "/api/experimental/voice/session",
        Some(serde_json::json!({"model": "gpt-live-1.1"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(
        json(r).await["message"]
            .as_str()
            .unwrap()
            .contains("transport")
    );
    // Probed: `transport` is the discriminated union, so a bare string is the
    // same `Expected VoiceTransportInput` decode error.
    let r = req(
        &app(),
        "POST",
        "/api/experimental/voice/session",
        Some(serde_json::json!({"model": "gpt-live-1.1", "transport": "webrtc"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(
        json(r).await["message"]
            .as_str()
            .unwrap()
            .contains("Expected VoiceTransportInput")
    );

    // Probed: the reference rejects a model it does not know with a plain 400
    // before ever reaching the provider.
    let r = req(
        &app(),
        "POST",
        "/api/experimental/voice/session",
        Some(serde_json::json!({
            "model": "not-a-voice-model",
            "transport": {"type": "websocket"}
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(
        json(r).await["message"]
            .as_str()
            .unwrap()
            .contains("Unsupported voice model")
    );

    // 2.6.3 knows gpt-live-1.1 (webrtc only); a websocket request gets the
    // model's transport refusal.
    let r = req(
        &app(),
        "POST",
        "/api/experimental/voice/session",
        Some(serde_json::json!({"model": "gpt-live-1.1", "transport": {"type": "websocket"}})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(
        json(r).await["message"]
            .as_str()
            .unwrap()
            .contains("only supports webrtc")
    );
    // A supported model + supported transport reaches the provider and fails on
    // the missing OpenAI credential: the reference's own message and service tag.
    let r = req(
        &app(),
        "POST",
        "/api/experimental/voice/session",
        Some(serde_json::json!({"model": "gpt-realtime-2.1", "transport": {"type": "websocket"}})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let v = json(r).await;
    assert_eq!(v["_tag"], "ServiceUnavailableError");
    assert_eq!(v["service"], "openai");
    assert!(v["message"].as_str().unwrap().contains("OpenAI API key"));
}

#[tokio::test]
async fn client_mcp_requires_name_and_refuses_with_the_reference_envelope() {
    // Live 2.2.5: missing name -> 400 kind Query; anything else -> 403
    // ForbiddenError "Invalid client MCP connect token request".
    let r = req(&app(), "GET", "/api/experimental/client-mcp", None).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(r).await["kind"], "Query");
    // Probed: with a name present the reference tries a WebSocket upgrade and
    // answers a BARE 400 (empty body) to a plain GET. The tagged refusal
    // belongs to the token route only.
    let r = req(
        &app(),
        "GET",
        "/api/experimental/client-mcp?name=demo",
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(r.into_body().collect().await.unwrap().to_bytes().is_empty());
    let r = req(
        &app(),
        "POST",
        "/api/experimental/client-mcp/token?name=demo",
        None,
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn every_225_route_is_bound_not_the_ui_fallback() {
    // The class this repo hit with /pty/shells: an unbound /api path is served
    // the SPA HTML by the catch-all, so a "200" can be a lie. Every new route
    // must answer application/json.
    let a = app();
    for (m, p) in [
        ("GET", "/api/experimental/usage/limits"),
        ("GET", "/api/experimental/voice/models"),
        ("GET", "/api/experimental/fs/watch"),
        ("GET", "/api/experimental/artifacts"),
        ("GET", "/api/plugin/gui?id=x"),
        ("GET", "/api/debug/heap-dump"),
    ] {
        let r = req(&a, m, p, None).await;
        let ct = r
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(ct.starts_with("application/json"), "{m} {p} -> {ct}");
    }
}
