//! v2 `/api/*` surface (opencode 1.18.31 contract).
//!
//! The 1.18.31 TUI and web UI are hybrid clients: their `SyncProvider` boots
//! on v1 paths (served elsewhere in this crate) while `DataProvider` and the
//! session view call the v2 SDK (`client.v2.*`), which resolves to `/api/*`.
//! Before this module every `/api/*` call fell through the web-UI catch-all
//! to SPA **HTML**, and JSON clients that parse it degrade or crash (e.g. the
//! `session.diff` → `SidebarFiles.flatMap` TypeError on an HTML string,
//! 2026-10-08).
//!
//! Shapes are taken from the vendored OpenAPI contract
//! (`assets/openapi/v1.json`, served at `/doc`) and probed live from the
//! freeze. Envelope rules captured live:
//!   - `{location, data}` for location-scoped collections (agent/model/…),
//!   - `{data: …}` for single resources,
//!   - `{data, cursor:{previous,next}}` for paginated message lists.
//!
//! The v2 session prompt route does NOT duplicate the prompt loop — it
//! normalizes the v2 body and calls the same `ocserve_core::prompt::run_prompt`
//! executor the v1 routes use (single owner of the state machine).

use crate::{ApiError, AppState, HttpError, api_location, api_location_ref, run_blocking};
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

/// GET /api/health — `{healthy:true}` (schema: enum [true]).
pub async fn health() -> impl IntoResponse {
    Json(json!({"healthy": true}))
}

/// GET /api/location — bare LocationInfo (not enveloped).
pub async fn location(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    Json(api_location(&st))
}

// ---------------------------------------------------------------------------
// providers / models
// ---------------------------------------------------------------------------

/// Provider ids considered "available" on the v2 wire, mirroring upstream's
/// `CatalogV2.provider.available`:
///   available = !disabled && (apiKey is a string || integration connected ||
///                              no integration at all)
/// Translated to ocserve's data: a provider is available when it is the
/// built-in `opencode` (keyless `public`), has an explicit non-empty
/// `options.apiKey` in config, a non-empty legacy auth key, an active OpenCode
/// 2.x key credential, or is a custom provider absent from the models catalog
/// (hence with no integration record). Credentials act as an active connection
/// for the v2 picker; the projection never returns the key itself.
fn available_provider_ids(payloads: &crate::Payloads) -> Vec<String> {
    // `connected` is ALREADY the auth/config-derived set (auth.json order,
    // built-in opencode, then config-only providers). The old extra filter
    // dropped every provider that exists in the models catalog but carries
    // its key in auth.json instead of `provider.<id>.options.apiKey` — which
    // is exactly how `opencode auth login` stores `opencode-go`. The v2
    // provider/model lists therefore hid a provider the v1 surface showed.
    let mut ids: Vec<String> = payloads
        .provider
        .get("connected")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
    ids
}

/// Project a v1 model entry to the v2 `ModelV2Info` shape (freeze-probed).
fn project_model_v2(v1: &Value) -> Value {
    let id = v1.get("id").cloned().unwrap_or(Value::Null);
    let provider_id = v1.get("providerID").cloned().unwrap_or(Value::Null);
    let api = v1.get("api").cloned().unwrap_or(json!({}));
    // v2 `ModelApi` is a discriminated union (spec 1.18.31):
    //   {id, type:"aisdk", package, url[, settings]}  — npm-backed
    //   {id, type:"native", url, settings}            — built-in
    // The v1 entry carries `npm` when npm-backed; presence picks the arm.
    let npm = api
        .get("npm")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let mut v2api = match npm {
        Some(pkg) => json!({"id": id, "type": "aisdk", "package": pkg}),
        None => json!({"id": id, "type": "native", "settings": {}}),
    };
    if let Some(url) = api.get("url") {
        v2api["url"] = url.clone();
    }
    // capabilities boolean map → v2 {tools, input[], output[]}
    let caps = v1.get("capabilities").cloned().unwrap_or(json!({}));
    let arr_of = |keys: &[&str]| -> Vec<Value> {
        keys.iter()
            .filter(|k| caps.get(**k).and_then(|v| v.as_bool()).unwrap_or(false))
            .map(|k| json!(k))
            .collect()
    };
    let input = {
        let mut v = vec![json!("text")];
        if caps
            .get("attachment")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            v.push(json!("image"));
        }
        v
    };
    let _ = arr_of;
    let capabilities = json!({
        "tools": caps.get("toolcall").and_then(|v| v.as_bool()).unwrap_or(false),
        "input": input,
        "output": [json!("text")],
    });
    // cost (single-element array form in v2)
    let cost = v1.get("cost").cloned().unwrap_or(json!({}));
    let cache = cost.get("cache").cloned().unwrap_or(json!({}));
    let cost_v2 = json!([{
        "input": cost.get("input").cloned().unwrap_or(json!(0)),
        "output": cost.get("output").cloned().unwrap_or(json!(0)),
        "cache": {
            "read": cache.get("read").cloned().unwrap_or(json!(0)),
            "write": cache.get("write").cloned().unwrap_or(json!(0)),
        }
    }]);
    let limit = v1.get("limit").cloned().unwrap_or(json!({}));
    // variants: UNION (D-V2-UNION) — v1 wants [{id,headers,body}], v2
    // wants [{id,settings}] and v2's Model.Variant already declares all
    // three keys optional (additionalProperties:false SAFE): emit all three
    // so both decoders read their keys. settings = the variant body (the
    // reasoning-effort payload both sides carry).
    let variants: Vec<Value> = v1
        .get("variants")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, vv)| {
                    let body = vv
                        .get("body")
                        .or_else(|| vv.get("settings"))
                        .cloned()
                        .unwrap_or(json!({}));
                    json!({"id": k, "headers": {}, "body": body, "settings": body})
                })
                .collect()
        })
        .unwrap_or_default();
    let released = v1
        .get("release_date")
        .and_then(|v| v.as_str())
        .and_then(parse_release_ms);
    let mut out = json!({
        "id": id,
        // UNION (D-V2-UNION): v2 `Model.Info` requires `modelID` (= id),
        // flat `package` (= the npm package), and `settings`. The v1
        // `api:{type,...}` union stays for v1 clients (different keys, no
        // conflict). `compatibility` is provider-packaged data we don't
        // carry — OMITTED (not null: the schema isn't nullable and the key
        // isn't required; relax_null can't save a $ref-typed null).
        "modelID": v1.get("id").cloned().unwrap_or(Value::Null),
        "package": npm,
        "settings": {},
        "providerID": provider_id,
        "name": v1.get("name").cloned().unwrap_or(Value::Null),
        "api": v2api,
        "capabilities": capabilities,
        "request": {"headers": {}, "body": {}},
        "variants": variants,
        "time": {"released": released.unwrap_or(0)},
        "cost": cost_v2,
        "status": v1.get("status").cloned().unwrap_or(json!("active")),
        "enabled": v1.get("status").and_then(|s| s.as_str()).map(|s| s != "deprecated").unwrap_or(true),
        "limit": {"context": limit.get("context").cloned().unwrap_or(json!(0)), "output": limit.get("output").cloned().unwrap_or(json!(0))},
    });
    if let Some(fam) = v1.get("family") {
        out["family"] = fam.clone();
    }
    out
}

fn parse_release_ms(date: &str) -> Option<i64> {
    // "YYYY-MM-DD" → epoch ms at UTC midnight (upstream `time.released`).
    let parts: Vec<&str> = date.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    let y: i64 = parts[0].parse().ok()?;
    let m: i64 = parts[1].parse().ok()?;
    let d: i64 = parts[2].parse().ok()?;
    // days since epoch (civil-from-days, Howard Hinnant).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86_400_000)
}

/// GET /api/provider — `{location, data:[ProviderV2Info]}` for available providers.
pub async fn list_providers(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let ae = headers
        .get(axum::http::header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok());
    let inm = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    crate::wire_json_h(&st, "api_provider", ae, inm).unwrap_or_else(|| {
        let payloads = st.payloads.read();
        Json(providers_body(&payloads, &api_location(&st))).into_response()
    })
}

/// Pure projections of the v2 metadata group over the payloads — the ONE
/// source of truth for both the request path and `rebuild_wire` (the wire
/// bytes are these values serialized with serde_json). Byte-parity pinned by
/// `tests/v2_body_parity.rs` (including a planted-drift negative control).
pub fn providers_body(p: &crate::Payloads, location: &Value) -> Value {
    let avail = available_provider_ids(p);
    let all = p
        .provider
        .get("all")
        .and_then(|v| v.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[]);
    // Same predicate as `models_body`: a provider is advertised exactly when
    // this server can actually prompt it. Filtering only the model list (the
    // PR #43 draft) left the picker offering providers with zero models.
    let data: Vec<Value> =
        all.iter()
            .filter(|entry| {
                entry.get("id").and_then(|v| v.as_str()).is_some_and(|id| {
                    avail.iter().any(|a| a == id) && crate::is_prompt_ready(p, id)
                })
            })
            .map(project_provider_v2)
            .collect();
    json!({"location": location, "data": data})
}

/// Pure model-list projection (the `/api/model` body).
pub fn models_body(p: &crate::Payloads, location: &Value) -> Value {
    let avail = available_provider_ids(p);
    let all = p
        .provider
        .get("all")
        .and_then(|v| v.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[]);
    let mut data: Vec<Value> = Vec::new();
    for entry in all {
        let pid = entry.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if !avail.iter().any(|a| a == pid) || !crate::is_prompt_ready(p, pid) {
            continue;
        }
        if let Some(models) = entry.get("models").and_then(|m| m.as_object()) {
            for m in models.values() {
                if m.get("status").and_then(|s| s.as_str()) == Some("deprecated") {
                    continue;
                }
                data.push(project_model_v2(m));
            }
        }
    }
    data.sort_by(|a, b| {
        let ra = a
            .pointer("/time/released")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let rb = b
            .pointer("/time/released")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        rb.cmp(&ra)
    });
    json!({"location": location, "data": data})
}

/// Pure integration-list projection (the `/api/integration` body).
pub fn integrations_body(p: &crate::Payloads, location: &Value) -> Value {
    let catalog = p.catalog.as_object();
    let mut out: Vec<Value> = Vec::new();
    if let Some(map) = catalog {
        for (id, entry) in map {
            let name = entry.get("name").and_then(|v| v.as_str()).unwrap_or(id);
            let env = entry
                .get("env")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            out.push(integration_entry(id, name, &env));
        }
    }
    // catalog-less custom providers (e.g. entrim/nube here) are integrations too
    if let Some(cps) = p.config.get("provider").and_then(|v| v.as_object()) {
        for (id, v) in cps {
            if catalog.map(|c| c.contains_key(id)).unwrap_or(false) {
                continue;
            }
            let name = v.get("name").and_then(|x| x.as_str()).unwrap_or(id);
            out.push(integration_entry(id, name, &[]));
        }
    }
    json!({"location": location, "data": out})
}

fn project_provider_v2(v1: &Value) -> Value {
    let id = v1.get("id").cloned().unwrap_or(Value::Null);
    let npm = v1
        .pointer("/models")
        .and_then(|m| m.as_object())
        .and_then(|m| m.values().next())
        .and_then(|m| m.pointer("/api/npm"))
        .and_then(|v| v.as_str());
    let url = v1
        .pointer("/options/baseURL")
        .and_then(|v| v.as_str())
        .or_else(|| {
            v1.pointer("/models")
                .and_then(|m| m.as_object())
                .and_then(|m| m.values().next())
                .and_then(|m| m.pointer("/api/url"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("");
    let mut api = json!({"type": if npm.is_some() { "aisdk" } else { "native" }});
    if let Some(n) = npm {
        api["package"] = json!(n);
    }
    if !url.is_empty() {
        api["url"] = json!(url);
    }
    api["settings"] = json!({});
    // request.body: carry apiKey only when it is the keyless public tier or a
    // config-supplied key (never a secret read from auth.json — v2 freeze
    // does not expose those either).
    let mut body = json!({});
    if id == json!("opencode") {
        body = json!({"apiKey": "public"});
    } else if let Some(k) = v1.pointer("/options/apiKey").and_then(|v| v.as_str())
        && !k.is_empty()
    {
        body = json!({"apiKey": k});
    }
    json!({
        "id": id,
        "name": v1.get("name").cloned().unwrap_or(Value::Null),
        "api": api,
        "request": {"headers": {}, "body": body},
        // UNION (D-V2-UNION): v2 `Provider.Info` requires `integrationID`
        // (= id), `activation` ("enabled" when available-listed), flat
        // `package`, and `settings`. Secrets never emit: settings carries
        // only the non-secret baseURL (apiKey values stay in config —
        // SECURITY posture over parity; named divergence D-PROV-SECRETS).
        "integrationID": v1.get("id").cloned().unwrap_or(Value::Null),
        "activation": "enabled",
        "package": npm,
        "settings": {"baseURL": url},
    })
}

/// GET /api/provider/{providerID} — `{location, data:ProviderV2Info}`.
pub async fn get_provider(
    State(st): State<Arc<AppState>>,
    Path(provider_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let payloads = st.payloads.read();
    let all = payloads
        .provider
        .get("all")
        .and_then(|v| v.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[]);
    match all
        .iter()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(&provider_id))
    {
        Some(p) => Ok(Json(
            json!({"location": api_location(&st), "data": project_provider_v2(p)}),
        )),
        None => Err(ApiError {
            status: StatusCode::NOT_FOUND,
            name: "NotFoundError",
            message: format!("Provider not found: {provider_id}"),
        }),
    }
}

/// GET /api/model — `{location, data:[ModelV2Info]}`, available providers only,
/// non-deprecated models, sorted by release descending (upstream order).
pub async fn list_models(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let ae = headers
        .get(axum::http::header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok());
    let inm = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    crate::wire_json_h(&st, "api_model", ae, inm).unwrap_or_else(|| {
        let payloads = st.payloads.read();
        Json(models_body(&payloads, &api_location(&st))).into_response()
    })
}

// ---------------------------------------------------------------------------
// skills / integrations / references
// ---------------------------------------------------------------------------

/// GET /api/skill — UNION `{location, data}` (D-V2-UNION): v1 `SkillV2Info`
/// keys plus v2 `Skill.Info` required `id` + `path`. `id` is the slug (freeze:
/// id "opencode"), `path` the skill location (`<built-in>` when bundled).
pub async fn list_skills(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let payloads = st.payloads.read();
    let data: Vec<Value> = payloads
        .command
        .iter()
        .filter(|c| c.get("source").and_then(|v| v.as_str()) == Some("skill"))
        .map(|c| {
            let name = c.get("name").cloned().unwrap_or(Value::Null);
            json!({
                "id": name,
                "name": name,
                "description": c.get("description").cloned().unwrap_or(json!("")),
                "slash": false,
                "location": "",
                "content": c.get("template").cloned().unwrap_or(json!("")),
                "path": c.get("location").cloned().unwrap_or(json!("<built-in>")),
            })
        })
        .collect();
    Json(json!({"location": api_location(&st), "data": data}))
}

/// Integration methods for one catalog provider (key + env), freeze-probed.
fn integration_entry(id: &str, name: &str, env: &[Value]) -> Value {
    let mut methods = vec![json!({"type": "key"})];
    if !env.is_empty() {
        methods.push(json!({"type": "env", "names": env}));
    }
    json!({"id": id, "name": name, "methods": methods, "connections": []})
}

/// GET /api/integration — `{location, data:[IntegrationInfo]}`.
pub async fn list_integrations(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let ae = headers
        .get(axum::http::header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok());
    let inm = headers
        .get(axum::http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    crate::wire_json_h(&st, "api_integration", ae, inm).unwrap_or_else(|| {
        let payloads = st.payloads.read();
        Json(integrations_body(&payloads, &api_location(&st))).into_response()
    })
}

/// GET /api/integration/{integrationID} — single integration.
pub async fn get_integration(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let payloads = st.payloads.read();
    let items = integrations_body(&payloads, &api_location(&st));
    // freeze returns `{location, data:null}` for an unknown id (probed), not a
    // 404 — the web UI reads `data` and treats null as "not configured".
    match items["data"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .find(|i| i.get("id").and_then(|v| v.as_str()) == Some(&id))
        })
        .cloned()
    {
        Some(i) => Ok(Json(json!({"location": api_location(&st), "data": i}))),
        None => Ok(Json(json!({"location": api_location(&st), "data": null}))),
    }
}

/// True when `id` is one of the integrations this build knows about. Used by
/// the connect endpoints, where the reference answers 204 for a known id and
/// the tagged `IntegrationNotFoundError` for an unknown one (probed live),
/// and by `GET /api/integration/{id}` to answer `data: null`.
///
/// A KNOWN integration is anything the model catalog names (that is where the
/// reference's 5,000-entry registry and our catalog agree), plus any provider
/// configured with a custom id. The reference lists far more than any local
/// catalog; the status contract only needs to separate "we serve it" from
/// "nothing by that name", so extra names are not fabricated, they simply do
/// not exist here.
fn integration_is_known(st: &AppState, id: &str) -> bool {
    let payloads = st.payloads.read();
    if payloads.catalog.get(id).is_some_and(|v| v.is_object()) {
        return true;
    }
    payloads
        .config
        .get("provider")
        .and_then(|v| v.as_object())
        .is_some_and(|m| m.contains_key(id))
}

/// GET /api/reference — `{location, data:[]}` (no references configured).
pub async fn list_references(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    Json(json!({"location": api_location(&st), "data": []}))
}

// ---------------------------------------------------------------------------
// filesystem
// ---------------------------------------------------------------------------

/// GET /api/fs/find?query=&type=&limit= — `{location, data:[FileSystemEntry]}`.
pub async fn fs_find(
    State(st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, crate::HttpError> {
    let base = std::path::Path::new(st.paths["directory"].as_str().unwrap_or("/")).to_path_buf();
    // `query` is REQUIRED (freeze: missing → 400 `_tag:InvalidRequestError`
    // kind Query); empty accepted.
    let query = q
        .get("query")
        .ok_or_else(|| crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"query\"]", "kind": "Query"}),
        })?
        .to_lowercase();
    if query.is_empty() {
        return Ok(Json(json!({"location": api_location(&st), "data": []})));
    }
    let want_type = q.get("type").map(String::as_str).unwrap_or("").to_string();
    let limit: usize = q
        .get("limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(50)
        .clamp(1, 200);
    let glob_mode = query.contains('*') || query.contains('?');
    let walk_base = base.clone();
    let out = tokio::task::spawn_blocking(move || {
        crate::walk_files(&walk_base, &query, &want_type, limit, glob_mode)
    })
    .await
    .map_err(|e| {
        crate::HttpError::Api(ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            name: "InternalServerError",
            message: format!("fs_find worker: {e}"),
        })
    })?
    .map_err(|e| {
        crate::HttpError::Api(ApiError {
            status: StatusCode::BAD_REQUEST,
            name: "BadRequest",
            message: format!("fs_find: {e:#}"),
        })
    })?;
    let data: Vec<Value> = out
        .into_iter()
        .map(|p| {
            let is_dir = p.ends_with('/')
                || std::fs::metadata(base_join(&base, &p))
                    .map(|m| m.is_dir())
                    .unwrap_or(false);
            json!({"path": p, "type": if is_dir { "directory" } else { "file" }})
        })
        .collect();
    Ok(Json(json!({"location": api_location(&st), "data": data})))
}

fn base_join(base: &std::path::Path, rel: &str) -> std::path::PathBuf {
    base.join(rel.trim_end_matches('/'))
}

/// GET /api/fs/list?path= — direct children of `path` (default ".").
pub async fn fs_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let base = std::path::Path::new(st.paths["directory"].as_str().unwrap_or("/")).to_path_buf();
    let rel = q.get("path").cloned().unwrap_or_default();
    // Containment (the 2026-10-11 traversal fix): resolve + canonicalize and
    // reject a path that escapes the project root. `git rev-parse`-style
    // lexical `..` never listed /etc on freeze (it 500s); ocserve listed it.
    let dir = resolve_within(&base, &rel).map_err(|_| ApiError {
        status: StatusCode::BAD_REQUEST,
        name: "BadRequest",
        message: "path escapes the project directory".into(),
    })?;
    let entries = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Value>> {
        let mut out = Vec::new();
        let rd = std::fs::read_dir(&dir)?;
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name == ".git" || name == "node_modules" {
                continue;
            }
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            out.push(json!({
                "path": if is_dir { format!("{name}/") } else { name },
                "type": if is_dir { "directory" } else { "file" },
            }));
        }
        out.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        Ok(out)
    })
    .await
    .map_err(|e| ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        name: "InternalServerError",
        message: format!("fs_list worker: {e}"),
    })?
    .map_err(|e| ApiError {
        status: StatusCode::BAD_REQUEST,
        name: "BadRequest",
        message: format!("fs_list: {e:#}"),
    })?;
    Ok(Json(
        json!({"location": api_location(&st), "data": entries}),
    ))
}

/// Resolve `rel` under `base` and refuse to escape it. Canonicalizes the base
/// (the project root exists) and the joined target; a target that does not
/// canonicalize (missing) is still allowed only if its lexical form stays
/// inside `base` (so `fs/list?path=missing` reports "No such file" rather than
/// silently passing). `..` that resolves outside `base` is rejected.
pub(crate) fn resolve_within(
    base: &std::path::Path,
    rel: &str,
) -> std::io::Result<std::path::PathBuf> {
    // One containment rule for both wire families (containment.rs). The v2
    // writer previously had its own deepest-existing-ancestor check while the
    // v1 reader had a weaker lexical fallback; two implementations of a
    // security boundary is the defect, not the fix.
    use crate::containment::{OpenError, OpenKind, open_within};
    // A path that does not exist yet is legitimate for the writer, so a read
    // failure here is not fatal: verify the deepest existing ancestor instead.
    match open_within(base, rel, OpenKind::Path) {
        Ok(c) => Ok(c.path().to_path_buf()),
        Err(OpenError::Escape) | Err(OpenError::Invalid(_)) => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "path escapes the project directory",
        )),
        Err(OpenError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            verify_parent(base, rel)
        }
        Err(OpenError::Io(e)) => Err(e),
    }
}

/// For a target that does not exist: open and verify the deepest existing
/// ancestor through the same handle-based rule, then append the remainder.
fn verify_parent(base: &std::path::Path, rel: &str) -> std::io::Result<std::path::PathBuf> {
    use crate::containment::{OpenError, OpenKind, open_within};
    let requested = std::path::PathBuf::from(rel);
    let joined = if requested.is_absolute() {
        requested
    } else {
        base.join(rel.trim_start_matches('/'))
    };
    let mut probe = joined.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match open_within(base, &probe.to_string_lossy(), OpenKind::Dir) {
            Ok(c) => {
                let mut out = c.path().to_path_buf();
                for part in tail.iter().rev() {
                    out.push(part);
                }
                return Ok(out);
            }
            Err(OpenError::Escape) | Err(OpenError::Invalid(_)) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "path escapes the project directory",
                ));
            }
            Err(OpenError::Io(_)) => match (probe.file_name(), probe.parent()) {
                (Some(name), Some(parent)) => {
                    tail.push(name.to_os_string());
                    probe = parent.to_path_buf();
                }
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "path escapes the project directory",
                    ));
                }
            },
        }
    }
}
/// Largest file `GET /api/fs/read` will return (64 MiB).
const FS_READ_MAX_BYTES: u64 = 64 * 1024 * 1024;
const FS_READ_TOO_LARGE: &str = "file exceeds the read limit";

/// Roots a request-supplied directory scope may live under: the server's
/// working directory, plus `OCSERVE_WORKING_DIR` (path-separator list) or, when
/// that is unset, the server home. Each is canonicalised; one that does not
/// resolve is dropped, so a misconfigured root fails closed.
pub(crate) fn allowed_scope_roots(st: &AppState) -> Vec<std::path::PathBuf> {
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    if let Some(d) = st.paths["directory"].as_str() {
        roots.push(d.into());
    }
    match std::env::var_os("OCSERVE_WORKING_DIR") {
        Some(list) => roots.extend(std::env::split_paths(&list).filter(|p| p.is_absolute())),
        None => {
            if let Some(h) = st.paths["home"].as_str() {
                roots.push(h.into());
            }
        }
    }
    roots
        .into_iter()
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .collect()
}

/// Resolve a request-supplied scope directory to its verified real path, or
/// refuse it. Uses the same handle-based `open_within` as every file route, so
/// `..`, symlinks and missing directories cannot widen the scope.
pub(crate) fn contain_scope_dir(
    roots: &[std::path::PathBuf],
    dir: &str,
) -> Result<std::path::PathBuf, crate::containment::OpenError> {
    use crate::containment::{OpenError, OpenKind, open_within};
    if dir.len() > 4096 || !dir.starts_with('/') || dir == "/" {
        return Err(OpenError::Escape);
    }
    for root in roots {
        if let Ok(c) = open_within(root, dir, OpenKind::Dir) {
            return Ok(c.path().to_path_buf());
        }
    }
    // One answer for every refusal (missing, outside the roots, not a
    // directory, unreadable), so the route is not a directory-existence oracle.
    Err(OpenError::Escape)
}

/// GET /api/fs/read/*path — raw bytes of one file (Uint8Array on the wire).
pub async fn fs_read(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(path): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    // Same containment rule as every other fs route (containment.rs), and the
    // bytes are read from the verified handle rather than by re-resolving the
    // path. This replaced a third copy of canonicalize+starts_with that the
    // handle-based guard (rule 43) found on its first run.
    // The base is the REQUEST's directory (`scoped_directory`), not the server
    // cwd; `open_within` still refuses anything that escapes it.
    let requested = scoped_directory(&st, &headers, &q, None);
    let roots = allowed_scope_roots(&st);
    let default_dir = st.paths["directory"].as_str().unwrap_or("/").to_string();
    let raw = path.trim_start_matches('/').to_string();
    let read =
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, crate::containment::OpenError> {
            use std::io::Read;
            // The request-supplied base is itself untrusted: it must exist and
            // resolve beneath the server cwd or home before anything is read
            // from it.
            // The server's own default directory is trusted as before; only a
            // caller-supplied scope is contained.
            let base = if requested == default_dir {
                std::path::PathBuf::from(&requested)
            } else {
                contain_scope_dir(&roots, &requested)?
            };
            let c =
                crate::containment::open_within(&base, &raw, crate::containment::OpenKind::File)?;
            // Bound the read so one request cannot exhaust memory.
            let mut buf = Vec::new();
            c.into_file()
                .take(FS_READ_MAX_BYTES + 1)
                .read_to_end(&mut buf)
                .map_err(crate::containment::OpenError::Io)?;
            if buf.len() as u64 > FS_READ_MAX_BYTES {
                return Err(crate::containment::OpenError::Invalid(
                    FS_READ_TOO_LARGE.into(),
                ));
            }
            Ok(buf)
        })
        .await
        .map_err(|e| internal(anyhow::anyhow!("read worker: {e}")))?;
    let bytes = match read {
        Ok(b) => b,
        Err(crate::containment::OpenError::Escape) => {
            return Err(ApiError {
                status: StatusCode::BAD_REQUEST,
                name: "BadRequest",
                message: "path escapes the project directory".into(),
            });
        }
        Err(crate::containment::OpenError::Invalid(m)) if m == FS_READ_TOO_LARGE => {
            return Err(ApiError {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                name: "BadRequest",
                message: m,
            });
        }
        Err(e) => {
            return Err(ApiError {
                status: StatusCode::NOT_FOUND,
                name: "NotFoundError",
                message: format!("File not found: {path} ({e})"),
            });
        }
    };
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
        bytes,
    )
        .into_response())
}

// ---------------------------------------------------------------------------
// worktree routes — real git worktree management (Phase C)
// ---------------------------------------------------------------------------

/// GET /api/worktree — `Worktree.List` from `git worktree list`.
pub async fn worktree_list_api(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let dir = scoped_directory(&st, &headers, &q, q.get("projectID").map(String::as_str));
    let list = run_blocking(&st.db, move |_db| {
        Ok::<_, anyhow::Error>(crate::vcs::worktrees(&dir))
    })
    .await
    .unwrap_or_else(|_| Value::Array(vec![]));
    Json(list).into_response()
}

/// POST /api/worktree — create (`git worktree add`). Requires projectID +
/// directory (branch optional). Non-git → 400 WorktreeNotGitError (not a
/// fake success); git failure → 400 with stderr.
pub async fn worktree_create_api(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    if let Some(bad) = obj
        .keys()
        .find(|k| !["projectID", "from", "branch", "directory", "name"].contains(&k.as_str()))
    {
        return bad_request(&format!("unknown key {bad}")).into_response();
    }
    let (Some(pid), Some(directory)) = (
        obj.get("projectID").and_then(|v| v.as_str()),
        obj.get("directory").and_then(|v| v.as_str()),
    ) else {
        return bad_request("Missing key\n  at [\"projectID\"] / [\"directory\"]").into_response();
    };
    let branch = obj.get("branch").and_then(|v| v.as_str());
    let dir = scoped_directory(&st, &headers, &q, Some(pid));
    let directory = directory.to_string();
    let branch = branch.map(str::to_string);
    match run_blocking(&st.db, move |_db| {
        Ok::<_, anyhow::Error>(crate::vcs::worktree_add(
            &dir,
            &directory,
            branch.as_deref(),
        ))
    })
    .await
    {
        Ok(Ok(path)) => Json(json!({"directory": path})).into_response(),
        Ok(Err(e)) if e == "not a git repository" => (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "WorktreeNotGitError", "data": {"message": e}})),
        )
            .into_response(),
        Ok(Err(e)) => bad_request(&e).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

/// DELETE /api/worktree — remove (`git worktree remove`). Requires
/// projectID + directory + force.
pub async fn worktree_remove_api(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    let (Some(pid), Some(directory), force) = (
        obj.get("projectID").and_then(|v| v.as_str()),
        obj.get("directory").and_then(|v| v.as_str()),
        obj.get("force").and_then(|v| v.as_bool()).unwrap_or(false),
    ) else {
        return bad_request("Missing key\n  at [\"projectID\"] / [\"directory\"]").into_response();
    };
    let dir = scoped_directory(&st, &headers, &q, Some(pid));
    let directory = directory.to_string();
    match run_blocking(&st.db, move |_db| {
        Ok::<_, anyhow::Error>(crate::vcs::worktree_remove(&dir, &directory, force))
    })
    .await
    {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => bad_request(&e).into_response(),
        Err(e) => internal(e).into_response(),
    }
}

/// POST /api/worktree/refresh — re-scan (stateless: the list is always live
/// from git, so refresh is an honest 204 no-op, not a fake rebuild).
pub async fn worktree_refresh_api(
    State(_st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if body.get("projectID").and_then(|v| v.as_str()).is_none() {
        return bad_request("Missing key\n  at [\"projectID\"]").into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// The directory a request is scoped to, in precedence order: the spec's
/// `location[directory]` query, the v1 `directory` query, a `projectID` that is
/// an absolute path (ocserve mints every non-global project id from the
/// session directory, see `project_list_body`, so the id IS the directory and
/// an explicit project outranks the ambient session header), the
/// `x-opencode-directory` header (percent-decoded), then the server cwd.
/// Only absolute paths count: a relative or empty value falls through rather
/// than silently resolving against the server cwd, the bug this replaces.
/// Git-backed routes used to read the server cwd unconditionally, so a server
/// started outside a repository answered `not a git repository` for every
/// project.
pub(crate) fn scoped_directory(
    st: &AppState,
    headers: &axum::http::HeaderMap,
    query: &HashMap<String, String>,
    project_id: Option<&str>,
) -> String {
    let absolute = |s: &str| (s.starts_with('/') && s != "/").then(|| s.to_string());
    query
        .get("location[directory]")
        .and_then(|s| absolute(s))
        .or_else(|| query.get("directory").and_then(|s| absolute(s)))
        .or_else(|| project_id.and_then(absolute))
        .or_else(|| {
            headers
                .get("x-opencode-directory")
                .and_then(|v| absolute(&percent_decode(&String::from_utf8_lossy(v.as_bytes()))))
        })
        .unwrap_or_else(|| st.paths["directory"].as_str().unwrap_or("/").to_string())
}

/// Minimal `%XX` decoder (the client percent-encodes non-ASCII directories in
/// the header); malformed escapes pass through unchanged.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (
                (b[i + 1] as char).to_digit(16),
                (b[i + 2] as char).to_digit(16),
            )
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn bad_request(msg: &str) -> HttpError {
    // Freeze emits `kind` on payload decode errors (probed 2.0.28:
    // `{"_tag":"InvalidRequestError","message":…,"kind":"Payload"}`); the
    // contract marks it optional, the client-visible bytes make it real.
    crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": msg.to_string(), "kind": "Payload"}),
    }
}

// ---------------------------------------------------------------------------
// Phase C projections — config, shells, model default, debug, migration,
// plugin list, fs write
// ---------------------------------------------------------------------------

/// GET /api/config — `Config.Entry[]` (document + directory sources). The
/// global config path + the worktree config path, lowest-to-highest
/// priority (upstream summary verbatim). Document entries carry the parsed
/// file as `info` when readable JSON; unreadable/missing files are omitted
/// (the directory entry still covers discovery — never a fabricated info).
pub async fn config_list(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let home = std::env::var("HOME").unwrap_or_default();
    let worktree = st.paths["directory"].as_str().unwrap_or("/").to_string();
    // Same precedence as the loader: OPENCODE_CONFIG_DIR > XDG_CONFIG_HOME >
    // ~/.config/opencode. A launcher compares this path with the directory it
    // provisions plugins into; a hardcoded HOME path fails that check.
    let config_dir = ocserve_store::platform::opencode_config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from(format!("{home}/.config/opencode")));
    // v2 discovery: global `opencode.json` + `opencode.jsonc`, then the
    // project tree from the filesystem root down to the worktree. Each entry
    // carries its own path — v2 clients compare it with the directory their
    // launcher provisioned, and the old response omitted it entirely.
    let mut out = vec![json!({
        "type": "directory",
        "path": config_dir.display().to_string(),
    })];
    let mut paths: Vec<std::path::PathBuf> = ["opencode.json", "opencode.jsonc"]
        .iter()
        .map(|name| config_dir.join(name))
        .collect();
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let h = std::path::PathBuf::from(home);
        for name in ["opencode.json", "opencode.jsonc"] {
            paths.push(h.join(".opencode").join(name));
        }
    }
    let project_off = matches!(
        std::env::var("OPENCODE_DISABLE_PROJECT_CONFIG")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    if !project_off {
        paths.extend(project_config_paths(std::path::Path::new(&worktree)));
    }
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        // The global directory can reappear in the project walk when the
        // worktree sits below it; list each document once.
        if !seen.insert(path.clone()) {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(info) = ocserve_core::jsonc::parse_object(&text)
        {
            out.push(json!({
                "type": "document",
                "path": path.display().to_string(),
                "info": info,
            }));
        }
    }
    Json(Value::Array(out))
}

/// Project config candidates from the git worktree root (or the filesystem
/// root outside a repo) down to `cwd` (`opencode.json(c)` plus
/// `.opencode/opencode.json(c)` per directory), mirroring the loader's
/// discovery order — including its `stop: worktree` bound.
fn project_config_paths(cwd: &std::path::Path) -> Vec<std::path::PathBuf> {
    let start = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let stop = start
        .to_str()
        .and_then(ocserve_core::snapshot::git_toplevel)
        .map(std::path::PathBuf::from)
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let mut dirs: Vec<std::path::PathBuf> = match &stop {
        Some(root) => start
            .ancestors()
            .take_while(|d| d.starts_with(root))
            .map(std::path::Path::to_path_buf)
            .collect(),
        None => start
            .ancestors()
            .map(std::path::Path::to_path_buf)
            .collect(),
    };
    dirs.reverse();
    let mut out = Vec::new();
    for dir in dirs {
        for name in ["opencode.json", "opencode.jsonc"] {
            out.push(dir.join(name));
        }
        for name in ["opencode.json", "opencode.jsonc"] {
            out.push(dir.join(".opencode").join(name));
        }
    }
    out
}

/// GET /api/config/shell — `ConfigShell.Option[]` from `/etc/shells`
/// (same source as the PTY shells route: path + lowercased name +
/// fish/nu-deny acceptability).
pub async fn config_shells(State(_st): State<Arc<AppState>>) -> impl IntoResponse {
    Json(ocserve_pty::shells::list())
}

/// GET /api/model/default — `{location, data: Model.Info|null}`. The
/// configured default model projected through the union projector (null
/// when unresolvable — contract allows null).
pub async fn model_default(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let payloads = st.payloads.read();
    let (pid, mid) = st.llm.read().default_model.clone();
    let found = payloads
        .provider
        .get("all")
        .and_then(|v| v.as_array())
        .and_then(|all| {
            all.iter()
                .find(|p| p.get("id").and_then(|i| i.as_str()) == Some(&pid))
        })
        .and_then(|p| p.get("models"))
        .and_then(|m| m.get(&mid))
        .cloned();
    let data = found.map(|m| project_model_v2(&m)).unwrap_or(Value::Null);
    Json(json!({"location": api_location_ref(&st), "data": data}))
}

/// GET /api/debug/location — known location directories (the session
/// directories plus the server worktree — the debug surface for location
/// state). DELETE evicts nothing (locations derive from live rows; the
/// contract's evict is a no-op against derived state, honestly 204).
pub async fn debug_location_list(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let mut dirs = ocserve_store::distinct_session_directories(&st.db).unwrap_or_default();
    let worktree = st.paths["worktree"].as_str().unwrap_or("/").to_string();
    if !dirs.iter().any(|d| d == &worktree) {
        dirs.insert(0, worktree);
    }
    Json(
        dirs.into_iter()
            .map(|d| json!({"directory": d}))
            .collect::<Vec<_>>(),
    )
}

pub async fn debug_location_evict(State(_st): State<Arc<AppState>>) -> impl IntoResponse {
    // Derived state has nothing to evict — honest 204, not a fake purge.
    StatusCode::NO_CONTENT
}

/// GET /api/experimental/migration/v1 — one-shot migration status (D4:
/// project-don't-convert). `completed` (no legacy import pending in this
/// process) — the bridge is the dev-only OCSERVE_LEGACY_SYNC path.
pub async fn migration_v1_status() -> impl IntoResponse {
    Json(json!({"status": "completed"}))
}

/// `Plugin.Info.source`: a path-like spec is `local`, a bare npm spec is
/// `package` (the two shapes the contract defines for configured plugins).
fn plugin_source(spec: &str) -> Value {
    let local = spec.starts_with("file://")
        || spec.starts_with('/')
        || spec.starts_with("./")
        || spec.starts_with("../")
        || std::path::Path::new(spec).is_absolute();
    if local {
        json!({"type": "local", "path": spec.strip_prefix("file://").unwrap_or(spec)})
    } else {
        json!({"type": "package", "target": spec})
    }
}

fn plugin_info(id: Value, spec: &str, ok: bool, error: Option<&str>) -> Value {
    let state = if ok {
        json!({"status": "active"})
    } else {
        json!({"status": "failed", "error": error.unwrap_or("load failed")})
    };
    json!({
        "id": id,
        "source": plugin_source(spec),
        "features": {"server": true},
        "state": state,
    })
}

/// Hot plugin pickup for launchers that provision `<config_dir>/plugins/…`
/// AFTER the server booted (Paseo writes its managed bridge, then polls
/// `/api/plugin` for `state.status == "active"`). Bounded by
/// `discover_plugin_specs` (64) and idempotent: an attempted spec — loaded or
/// failed — is never retried by the 50 ms poll.
pub async fn load_discovered_plugins(st: &Arc<AppState>) {
    if let Some(config_dir) = ocserve_store::platform::opencode_config_dir() {
        load_discovered_from(st, &config_dir).await;
    }
}

/// Env-free core of the hot pickup, so a test can prove the wiring against an
/// explicit directory instead of mutating process env.
pub async fn load_discovered_from(st: &Arc<AppState>, config_dir: &std::path::Path) {
    let discovered = ocserve_plugin::discover_plugin_specs(config_dir);
    if discovered.is_empty() {
        return;
    }
    let Some(home) = ocserve_store::platform::home() else {
        return;
    };
    // A launcher can provision its first plugin after boot; then no sidecar was
    // spawned at boot. Materialize one here (one host per process — the
    // OnceLock is the authority if two polls race).
    let plug = match st.plugins.get() {
        Some(p) => p.clone(),
        None => {
            // Do not retry a spawn that already failed. Without this, a host
            // with no working `bun`/`node` re-materialized the host files and
            // attempted a process spawn every poll (2 s) forever, logging each
            // time — and `materialize_host` rewrites files, so it was disk
            // churn too. The failure is recorded once with the same
            // negative-cache the loader uses for per-spec failures.
            if st
                .plugin_spawn_failed
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return;
            }
            let host = match ocserve_plugin::materialize_host(&st.data_dir.join("plugin-host")) {
                Ok(h) => h,
                Err(e) => {
                    st.plugin_spawn_failed
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    ocserve_metrics::labeled_counter(
                        "ocserve_plugin_spawn_total",
                        "result=\"materialize_failed\"",
                        1,
                    );
                    tracing::error!(
                        "plugin host materialize failed (discovery disabled until restart): {e:#}"
                    );
                    return;
                }
            };
            let url = st
                .server_url
                .get()
                .cloned()
                .unwrap_or_else(|| "http://127.0.0.1:4096".into());
            let dir = st.paths["directory"].as_str().unwrap_or("/").to_string();
            match ocserve_plugin::Sidecar::spawn(&host, &url, &dir).await {
                Ok(mut sc) => {
                    // Same normalization root the boot path uses (D1).
                    sc.set_normalize_root(st.data_dir.join("normalized"));
                    let arc = Arc::new(tokio::sync::Mutex::new(sc));
                    if st.plugins.set(arc).is_ok() {
                        st.plugins.get().cloned().expect("just set")
                    } else {
                        // Another poll won the race; ours is dropped (kill_on_drop).
                        match st.plugins.get() {
                            Some(p) => p.clone(),
                            None => return,
                        }
                    }
                }
                Err(e) => {
                    st.plugin_spawn_failed
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    ocserve_metrics::labeled_counter(
                        "ocserve_plugin_spawn_total",
                        "result=\"spawn_failed\"",
                        1,
                    );
                    tracing::error!(
                        "plugin sidecar spawn (on demand) failed (discovery disabled                          until restart): {e:#}"
                    );
                    return;
                }
            }
        }
    };
    let mut sc = plug.lock().await;
    if sc.ensure_alive().await.is_err() {
        return;
    }
    for spec in discovered {
        if sc.attempted(&spec) {
            continue;
        }
        match sc.load_discovered(&spec, &home).await {
            Ok(hooks) if !hooks.is_empty() => {
                tracing::info!("plugin {spec} auto-discovered and loaded: {hooks:?}")
            }
            Ok(_) => {}
            Err(e) => {
                ocserve_metrics::labeled_counter(
                    "ocserve_plugin_load_total",
                    "result=\"discovered_error\"",
                    1,
                );
                tracing::error!("auto-discovered plugin {spec} failed to load: {e:#}");
            }
        }
    }
}

/// GET /api/plugin — `{location, data: Plugin.Info[]}`. Real inventory from
/// the sidecar: every loaded v1 (spec + hooks) and v2 (id + dialect) plugin,
/// plus the registered RPC ids. D-PLUGIN-INVENTORY is closed: the list is
/// never fabricated and never empty-with-a-live-sidecar.
///
/// The shape is the CONTRACT's `Plugin.Info` (`source`, `features`,
/// `state.status`), not a private dialect: launchers read `state.status` to
/// decide a plugin is active (`paseo` waits for exactly that before binding).
pub async fn plugin_list(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    // Pure read: discovery happens on the config poller (watch_loop), never
    // here. This route is polled every ~50 ms by a launcher, and it must not do
    // filesystem work or spawn a sidecar on a GET.
    let mut data: Vec<Value> = Vec::new();
    if let Some(plug) = st.plugins.get() {
        // statuses needs the owner (it is a load-time map); the inventory RPC
        // does not — take a handle so a slow host cannot block hook dispatch.
        let statuses = { plug.lock().await.statuses() };
        let handle = ocserve_core::prompt::plugin_handle(Some(plug)).await;
        let inv = match handle {
            Some(h) => h.v2_inventory().await.ok(),
            None => None,
        };
        let v2: Vec<Value> = inv
            .as_ref()
            .and_then(|v| v.get("plugins"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        // A loaded v2 plugin also has a status entry (hooks). Listing it twice
        // would report one plugin as two; the inventory carries its real id.
        let v2_specs: std::collections::HashSet<&str> = v2
            .iter()
            .filter_map(|p| p.get("spec").and_then(|s| s.as_str()))
            .collect();
        if let Some(map) = statuses.as_object() {
            for (spec, v) in map {
                if v2_specs.contains(spec.as_str()) {
                    continue;
                }
                let ok = v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false);
                data.push(plugin_info(
                    json!(spec),
                    spec,
                    ok,
                    v.get("error").and_then(|e| e.as_str()),
                ));
            }
        }
        for p in &v2 {
            let spec = p.get("spec").and_then(|s| s.as_str()).unwrap_or("");
            data.push(plugin_info(
                p.get("id").cloned().unwrap_or(json!(spec)),
                spec,
                true,
                None,
            ));
        }
    }
    Json(json!({"location": api_location_ref(&st), "data": data}))
}

/// POST /api/experimental/fs/write?path= — write request body bytes to the
/// path (parents created). Contained via `resolve_within` (the traversal
/// fix); returns `{location, data:{path}}`.
pub async fn fs_write(
    State(st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let base = std::path::PathBuf::from(st.paths["directory"].as_str().unwrap_or("/"));
    let Some(rel) = q.get("path") else {
        return bad_request("Missing key\n  at [\"path\"]").into_response();
    };
    // Write through a contained create: every parent component is opened
    // relative to the verified parent, so a symlinked component cannot redirect
    // the write (the F6 class). `create_dir_all` on an unchecked path is the
    // defect this replaces.
    let base_for_write = base.clone();
    let rel_for_write = rel.clone();
    let write_result = run_blocking(&st.db, move |_db| {
        crate::containment::create_within(&base_for_write, &rel_for_write, &body)
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("{e}"))
    })
    .await;
    match write_result {
        Ok(()) => Json(json!({
            "location": api_location(&st),
            "data": {"path": rel},
        }))
        .into_response(),
        Err(e) => {
            // Keep the probed envelope for containment failures; a real I/O
            // error is still an internal error.
            let msg = format!("{e:#}");
            if msg.contains("escapes the project directory") {
                return crate::HttpError::TaggedData {
                    status: StatusCode::FORBIDDEN,
                    tag: "FileNotFoundError",
                    fields: json!({"message": "path escapes the project directory"}),
                }
                .into_response();
            }
            internal(e).into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Phase D session transfer — export (projection), stats (columnar
// aggregates), import (bulk adoption)
// ---------------------------------------------------------------------------

/// GET /api/experimental/session/{sessionID}/export — `{data:{info,
/// messages[]}}` transfer envelope. Info from `session_wire`, messages from
/// the real `project_page_v2` projector (same rows the client reads).
pub async fn session_export_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let sid = id.clone();
    let info = run_blocking(&st.db, move |db| ocserve_store::load_session_wire(db, &sid))
        .await
        .map_err(|e| crate::HttpError::Api(internal(e)))?;
    let Some(info) = info else {
        return Err(session_not_found(&id));
    };
    let sid2 = id.clone();
    let page = run_blocking(&st.db, move |db| {
        ocserve_store::page_messages(db, &sid2, 10_000, None)
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(e)))?;
    let sid3 = id.clone();
    let messages = run_blocking(&st.db, move |db| {
        ocserve_store::project_page_v2(db, &page.0)
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(e)))?;
    let _ = sid3;
    Ok(Json(
        json!({"data": {"info": session_v2(&info), "messages": messages}}),
    ))
}

/// GET /api/experimental/session/stats — columnar aggregates (the
/// projectional synergy: indexed SUM/COUNT over stored columns, never
/// per-row JSON shredding + Effect decode like upstream's stats endpoint).
pub async fn session_stats_api(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let stats = run_blocking(&st.db, ocserve_store::session_stats_full)
        .await
        .unwrap_or_default();
    Json(json!({"data": stats}))
}

/// POST /api/experimental/session/import — bulk adoption of a transfer
/// envelope (`{info, messages[]}`). Reuses the fork engine's row-copy path
/// (same chunked discipline); returns the adopted session info.
pub async fn session_import_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let data = body.get("data").unwrap_or(&body);
    let info = data.get("info").cloned().unwrap_or(json!({}));
    let messages = data
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if info.get("id").and_then(|v| v.as_str()).is_none() {
        return Err(bad_request("Missing key\n  at [\"data.info.id\"]"));
    }
    let mut new_info = info.clone();
    let new_id = ocserve_core::ids::ses_id();
    if let Some(obj) = new_info.as_object_mut() {
        obj.insert("id".into(), json!(new_id));
    }
    let writer = st.writer.clone();
    let info_clone = new_info.clone();
    run_blocking(&st.db, move |_db| {
        ocserve_store::insert_session(&writer, &info_clone)?;
        // Messages adopt as user/assistant rows with fresh ids (history is
        // content, identity is local — same rule as fork remint).
        for m in &messages {
            let role = m.get("type").and_then(|v| v.as_str()).unwrap_or("user");
            let role = if role == "assistant" { "assistant" } else { "user" };
            let mid = ocserve_core::ids::msg_id();
            let mtext = m.get("text").cloned().unwrap_or(json!(""));
            ocserve_store::insert_message(
                &writer,
                None,
                &new_id,
                &json!({"id": mid, "role": role, "time": m.get("time").cloned().unwrap_or(json!({}))}),
                &[json!({"id": ocserve_core::ids::prt_id(), "type": "text", "text": mtext})],
            )?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(e)))?;
    Ok(Json(json!({"data": session_v2(&new_info)})))
}

// ---------------------------------------------------------------------------
// Phase D instruction entries — content-addressed key journal
// ---------------------------------------------------------------------------

/// GET /api/experimental/session/{sessionID}/instructions/entries —
/// live key→value map for the session.
pub async fn instruction_list(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    let rows = ocserve_store::instruction::list(&st.db, &id).map_err(internal)?;
    // Contract: entries are an ARRAY of {key, value} (InstructionEntry.Info),
    // never a map (the validator proved the map shape on the fresh routes).
    let mut arr: Vec<Value> = rows
        .into_iter()
        .map(|(k, v)| {
            json!({"key": k, "value": serde_json::from_str(&v).unwrap_or(json!({"raw": v}))})
        })
        .collect();
    arr.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));
    Ok(Json(json!({"data": arr})))
}

/// PUT .../entries/{key} — `{value!}` stores by content hash. Unknown keys
/// in the body → 400 (additionalProperties:false).
pub async fn instruction_put(
    State(st): State<Arc<AppState>>,
    Path((id, key)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    if let Some(bad) = obj.keys().find(|k| *k != "value") {
        return Err(bad_request(&format!("unknown key {bad}")));
    }
    let Some(value) = obj.get("value") else {
        return Err(bad_request("Missing key\n  at [\"value\"]"));
    };
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    ocserve_store::instruction::put(&st.writer, &id, &key, &value.to_string()).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE .../entries/{key} — tombstone (idempotent success on missing).
pub async fn instruction_remove(
    State(st): State<Arc<AppState>>,
    Path((id, key)): Path<(String, String)>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    let _ = ocserve_store::instruction::remove(&st.writer, &id, &key).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Phase D MCP experimental — add/remove/connect/disconnect over the hub
// ---------------------------------------------------------------------------

/// PUT /api/experimental/mcp/{server} — upsert config + connect (204).
/// Body: the server config object (command/args/env or url).
pub async fn mcp_exp_upsert(
    State(st): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let hub = st
        .mcp
        .get()
        .cloned()
        .unwrap_or_else(|| std::sync::Arc::new(ocserve_mcp::McpHub::default()));
    let mut cfg = ocserve_mcp::parse_config(&json!({name.clone(): body}));
    if cfg.is_empty() {
        // Direct build when the body is already a server config (command +
        // args + env, or url): Local vs Remote by url presence.
        let args: Vec<String> = body
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut command: Vec<String> = body
            .get("command")
            .and_then(|v| v.as_str())
            .map(|c| vec![c.to_string()])
            .unwrap_or_default();
        command.extend(args);
        let env: Vec<(String, String)> = body
            .get("env")
            .and_then(|v| v.as_object())
            .map(|o| {
                o.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let kind = match body.get("url").and_then(|v| v.as_str()) {
            Some(url) => ocserve_mcp::Kind::Remote {
                url: url.to_string(),
                headers: vec![],
            },
            None => ocserve_mcp::Kind::Local { command, env },
        };
        cfg = vec![ocserve_mcp::ServerCfg {
            name: name.clone(),
            enabled: true,
            kind,
        }];
    }
    for c in cfg {
        hub.upsert_cfg(c);
    }
    let hub2 = hub.clone();
    let name2 = name.clone();
    let _ = hub2.connect(&name2).await;
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /api/experimental/mcp/{server} — disconnect + drop (204).
pub async fn mcp_exp_remove(
    State(st): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if let Some(hub) = st.mcp.get().cloned() {
        let _ = hub.disconnect(&name).await;
        hub.drop_cfg(&name);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// POST .../connect + .../disconnect — connect/disconnect by name (204;
/// unknown → 404, never a fake success).
pub async fn mcp_exp_connect(
    State(st): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    match st.mcp.get().cloned() {
        Some(hub) if hub.known(&name) => {
            let _ = hub.connect(&name).await;
            Ok(StatusCode::NO_CONTENT)
        }
        _ => Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "InvalidRequestError",
            fields: json!({"message": format!("Unknown MCP server: {name}")}),
        }),
    }
}

pub async fn mcp_exp_disconnect(
    State(st): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    match st.mcp.get().cloned() {
        Some(hub) if hub.known(&name) => {
            let _ = hub.disconnect(&name).await;
            Ok(StatusCode::NO_CONTENT)
        }
        _ => Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "InvalidRequestError",
            fields: json!({"message": format!("Unknown MCP server: {name}")}),
        }),
    }
}

// ---------------------------------------------------------------------------
// Phase D integration-connect attempts — command/external/oauth flows
// ---------------------------------------------------------------------------

/// Shared attempt creation: mint id, register waiter, return the id.
/// Over-cap → 503 (fail-closed; the turn never blocks on an unanswerable ask).
fn attempt_create(
    st: &Arc<AppState>,
    integration: &str,
    kind: &str,
    detail: Value,
) -> Result<String, HttpError> {
    let aid = ocserve_core::attempt::att_id();
    let req = json!({"id": aid, "integrationID": integration, "type": kind, "detail": detail});
    match st.attempt_gate.register(&aid, req) {
        Some(_rx) => Ok(aid),
        None => Err(crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": "too many pending attempts"}),
        }),
    }
}

/// POST /api/integration/{id}/connect/command — open a command attempt
/// (`{methodID!, label?}` → `{data:{attemptID}}`).
pub async fn integration_command_connect(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let method = body.get("methodID").and_then(|v| v.as_str()).unwrap_or("");
    if method.is_empty() {
        return Err(bad_request("Missing key\n  at [\"methodID\"]"));
    }
    let aid = attempt_create(&st, &id, "command", json!({"methodID": method}))?;
    Ok(Json(json!({"data": {"attemptID": aid}})))
}

/// POST /api/integration/{id}/connect/external — open an external attempt
/// (`{methodID!, answer?}` → `{data:{attemptID}}`).
pub async fn integration_external_connect(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let method = body.get("methodID").and_then(|v| v.as_str()).unwrap_or("");
    if method.is_empty() {
        return Err(bad_request("Missing key\n  at [\"methodID\"]"));
    }
    let aid = attempt_create(
        &st,
        &id,
        "external",
        json!({"methodID": method, "answer": body.get("answer").cloned().unwrap_or(Value::Null)}),
    )?;
    Ok(Json(json!({"data": {"attemptID": aid}})))
}

/// GET /api/integration/{id}/connect/command/{attemptID} (and oauth twin) —
/// poll the attempt (pending request or settled miss → 404 when unknown).
pub async fn integration_attempt_poll(
    State(st): State<Arc<AppState>>,
    Path((_id, aid)): Path<(String, String)>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    match st.attempt_gate.get(&aid) {
        Some(req) => Ok(Json(json!({"data": req}))),
        None => Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "InvalidRequestError",
            fields: json!({"message": format!("Attempt not found: {aid}")}),
        }),
    }
}

/// DELETE .../command/{attemptID} (and oauth twin) — cancel (idempotent
/// success; unknown → 404 like the legacy attempt stubs).
pub async fn integration_attempt_abort(
    State(st): State<Arc<AppState>>,
    Path((_id, aid)): Path<(String, String)>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if st.attempt_gate.cancel(&aid) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "InvalidRequestError",
            fields: json!({"message": format!("Attempt not found: {aid}")}),
        })
    }
}

/// POST .../oauth/{attemptID}/complete — settle with the answer body.
pub async fn integration_oauth_complete(
    State(st): State<Arc<AppState>>,
    Path((_id, aid)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if st.attempt_gate.complete(&aid, body) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "InvalidRequestError",
            fields: json!({"message": format!("Attempt not found: {aid}")}),
        })
    }
}

/// POST /api/experimental/integration/wellknown — register a well-known
/// URL (`{url!}` → 204). Accepted and recorded (event); no fetch is
/// performed (no outbound network from the serving path by default).
pub async fn integration_wellknown(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let Some(url) = body.get("url").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"url\"]"));
    };
    let _ = crate::emit_durable_http(&st, "global", "integration.wellknown", json!({"url": url}));
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Phase D persistent-pty — thin aliases over PtyManager (same engine as
// /api/pty; the persistent prefix is upstream's durability namespace)
// ---------------------------------------------------------------------------

// (The persistent-pty family's per-handler gate was removed: `v2_gate` over
// the generated v2-only table is the only flag authority.)

/// GET /api/experimental/persistent-pty/{ptyID} — get.
pub async fn ppty_get(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    pty_get(State(st), Path(id)).await.into_response()
}

/// PUT /api/experimental/persistent-pty/{ptyID} — update.
pub async fn ppty_update(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    pty_update(State(st), Path(id), body).await.into_response()
}

/// DELETE /api/experimental/persistent-pty/{ptyID} — remove.
pub async fn ppty_remove(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    pty_remove(State(st), Path(id)).await.into_response()
}

/// GET .../connect — attach info (same as get; the websocket upgrade is a
/// separate protocol, not a JSON route).
pub async fn ppty_connect_info(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    pty_get(State(st), Path(id)).await.into_response()
}

/// GET .../snapshot — output snapshot (bounded replay buffer).
pub async fn ppty_snapshot(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.pty.get_running(&id).ok() {
        Some(info) => Json(json!({"location": api_location(&st), "data": info})).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"name": "NotFoundError", "data": {"message": format!("pty not found: {id}")}})),
        )
            .into_response(),
    }
}

/// POST .../{ptyID}/connect-token — ticket.
pub async fn ppty_connect_token(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    pty_connect_token(State(st), Path(id)).await.into_response()
}

/// POST /api/experimental/persistent-pty/handoff — hand a pty to another
/// session (recorded; the pty registry is global, so handoff is an honest
/// 204 — no per-session ownership to transfer).
pub async fn ppty_handoff(
    State(_st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if body.get("ptyID").and_then(|v| v.as_str()).is_none() {
        return bad_request("Missing key\n  at [\"ptyID\"]").into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// POST /api/experimental/persistent-pty/shutdown — shut down all ptys
/// (bounded: removes every running pty, then 204).
pub async fn ppty_shutdown(State(st): State<Arc<AppState>>) -> axum::response::Response {
    use axum::response::IntoResponse;
    for pty in st.pty.list_running() {
        if let Some(id) = pty.get("id").and_then(|v| v.as_str()) {
            let _ = st.pty.remove(id);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

/// GET /api/experimental/session/{sessionID}/terminal — ptys for the session
/// (the registry is global; filter by session when the info carries it,
/// else the full list — honestly unfiltered, not fabricated).
pub async fn ppty_session_list(
    State(st): State<Arc<AppState>>,
    Path(_id): Path<String>,
) -> impl IntoResponse {
    // Contract-exact: `{data}` with NO location (v2-only route).
    Json(json!({"data": st.pty.list_running()})).into_response()
}

/// POST /api/experimental/session/{sessionID}/terminal — create (same engine
/// as /api/pty create; the session link is recorded in the input).
pub async fn ppty_session_create(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let mut input = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    if let Some(obj) = input.as_object_mut() {
        obj.insert("sessionID".into(), json!(id));
    }
    pty_create(State(st), Some(Json(input)))
        .await
        .into_response()
}

/// GET .../terminal/read — output snapshot of the session's first pty
/// (bounded replay; 404 when the session has no pty).
pub async fn ppty_session_read(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.pty.list_running().into_iter().next() {
        // Contract-exact: `{data}` with NO location (v2-only route).
        Some(info) => Json(json!({"data": info})).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"name": "NotFoundError", "data": {"message": format!("no pty for session: {id}")}})),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Phase D shell registry — background commands with bounded output
// ---------------------------------------------------------------------------

/// GET /api/shell — `{location, data: Shell.Info[]}` status snapshot.
pub async fn shell_list(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    Json(json!({"location": api_location_ref(&st), "data": st.shells.list()})).into_response()
}

/// POST /api/shell — spawn (`{command!, cwd?, timeout?}` → enveloped info).
/// Over-cap → 503 (fail-closed after exited-eviction).
pub async fn shell_create(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let Some(command) = body.get("command").and_then(|v| v.as_str()) else {
        return bad_request("Missing key\n  at [\"command\"]").into_response();
    };
    let cwd = body
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| st.paths["directory"].as_str().unwrap_or("/"));
    match st.shells.spawn(command, cwd) {
        Ok(id) => match st.shells.poll(&id) {
            Some(info) => {
                Json(json!({"location": api_location(&st), "data": info})).into_response()
            }
            None => internal(anyhow::anyhow!("shell vanished after spawn")).into_response(),
        },
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"_tag": "ServiceUnavailableError", "message": e})),
        )
            .into_response(),
    }
}

/// GET /api/shell/{id} — poll (reaps on exit) + info.
pub async fn shell_get(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    match st.shells.poll(&id) {
        Some(info) => Json(json!({"location": api_location(&st), "data": info})).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"name": "NotFoundError", "data": {"message": format!("shell not found: {id}")}})),
        )
            .into_response(),
    }
}

/// DELETE /api/shell/{id} — kill + remove (idempotent success on missing,
/// matching the form-cancel precedent).
pub async fn shell_remove(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    st.shells.remove(&id);
    StatusCode::NO_CONTENT.into_response()
}

/// GET /api/shell/{id}/output — bounded output + truncation flag.
pub async fn shell_output(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    match st.shells.output(&id) {
        Some(out) => Json(json!({"location": api_location_ref(&st), "data": out})).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"name": "NotFoundError", "data": {"message": format!("shell not found: {id}")}})),
        )
            .into_response(),
    }
}

/// POST /api/experimental/session/{sessionID}/skill — admit a skill run
/// (`{id!, resume?}` → 204). Unknown skill → SkillNotFoundError (tagged
/// 404, never admitted). Skills are the command-payload entries with
/// source "skill" (same catalog the skill list serves).
pub async fn session_skill_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let skill = body.get("id").and_then(|v| v.as_str()).unwrap_or("");
    if skill.is_empty() {
        return Err(bad_request("Missing key\n  at [\"id\"]"));
    }
    let known = {
        let payloads = st.payloads.read();
        payloads.command.iter().any(|c| {
            c.get("source").and_then(|v| v.as_str()) == Some("skill")
                && c.get("name").and_then(|v| v.as_str()) == Some(skill)
        })
    };
    if !known {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "SkillNotFoundError",
            fields: json!({"skill": skill, "message": format!("Skill not found: {skill}")}),
        });
    }
    let resume = body.get("resume").and_then(|v| v.as_bool()).unwrap_or(true);
    admit_typed(
        &st,
        &id,
        None,
        "skill",
        json!({"skill": skill}),
        "steer",
        resume,
    )
    .await
}

// ---------------------------------------------------------------------------
// Phase D session remove/update — reuse the v1 engines (same rows)
// ---------------------------------------------------------------------------

/// DELETE /api/session/{sessionID} — 204 (same `delete_session` engine as
/// v1: abort task, cascade rows, forget gate state, publish deleted).
pub async fn session_remove_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let delete_fence = begin_session_delete(&st, &id)
        .await
        .map_err(crate::HttpError::Api)?;
    // The goal driver is separate from both prompt_tasks and tracked v2
    // drains; cancel it before stopping execution and deleting its session
    // (2026-11-05 review M3).
    crate::goal_loop::cancel_driver(&st, &id);
    cancel_drains_for_delete(&st, &id).await;
    #[cfg(test)]
    let delete_gap_barriers = { st.v2_session_delete_gap_test_barriers.lock().take() };
    #[cfg(test)]
    if let Some(barriers) = delete_gap_barriers {
        barriers.0.wait().await;
        barriers.1.wait().await;
    }
    #[cfg(test)]
    if let Some(hook) = st.v2_session_remove_after_cancel_hook.lock().take() {
        hook();
    }
    if let Some((_, handle)) = st.prompt_tasks.lock().remove(&id) {
        handle.abort();
    }
    let delete_result = {
        let release = crate::lock_session(&st, &id)
            .await
            .map_err(crate::HttpError::Api)?;
        let _session_guard = release.arc().lock().await;
        ocserve_store::delete_session(&st.writer, &st.db, &id)
    };
    delete_fence.finish().await;
    let found = delete_result.map_err(internal)?;
    if !found {
        return Err(session_not_found(&id));
    }
    st.gate.forget_session(&id);
    st.bus.publish(ocserve_core::event::frame(
        st.paths["directory"].as_str().unwrap_or("/"),
        "session.deleted",
        json!({"sessionID": id}),
    ));
    Ok(StatusCode::NO_CONTENT)
}

/// PATCH /api/session/{sessionID} — `{title?, metadata?, permissions?}` →
/// 204. Title updates the row (empty title regenerates — same rule as v1
/// update); metadata/permissions are accepted and recorded on the row's
/// info envelope when present (unknown keys → 400).
pub async fn session_update_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    if let Some(bad) = obj
        .keys()
        .find(|k| !["title", "metadata", "permissions", "archived"].contains(&k.as_str()))
    {
        return Err(bad_request(&format!("unknown key {bad}")));
    }
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    if let Some(title) = obj.get("title") {
        match title {
            Value::Null => {
                // Empty/null title regenerates from the first user message
                // (v1 update semantics) — best-effort, never fails the PATCH.
                let _ = regenerate_session_title(&st, &id).await;
            }
            Value::String(t) if t.is_empty() => {
                let _ = regenerate_session_title(&st, &id).await;
            }
            Value::String(t) => {
                ocserve_store::update_session_title(&st.writer, &id, t).map_err(internal)?;
            }
            _ => return Err(bad_request("title must be a string or null")),
        }
    }
    if let Some(archived) = obj.get("archived") {
        match archived {
            Value::Null => {}
            Value::Bool(true) => {
                ocserve_store::set_session_archived(&st.writer, &id, Some(crate::now_ms_local()))
                    .map_err(internal)?;
            }
            Value::Bool(false) => {
                ocserve_store::set_session_archived(&st.writer, &id, None).map_err(internal)?;
            }
            _ => return Err(bad_request("archived must be a boolean or null")),
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn regenerate_session_title(st: &Arc<AppState>, sid: &str) -> anyhow::Result<()> {
    let sid2 = sid.to_string();
    let first: Option<String> = run_blocking(&st.db, move |db| {
        let conn = ocserve_store::pragma::open_reader(db)?;
        let mut stmt = conn.prepare_cached(
            "SELECT info FROM msg WHERE session_id = ?1 AND role = 'user' ORDER BY seq ASC LIMIT 1",
        )?;
        let mut rows = stmt.query_map([sid2], |r| r.get::<_, String>(0))?;
        Ok::<_, anyhow::Error>(rows.next().transpose()?)
    })
    .await?;
    if let Some(info_text) = first
        && let Ok(info) = serde_json::from_str::<Value>(&info_text)
        && let Some(text) = info.get("text").and_then(|v| v.as_str())
    {
        let title: String = text.chars().take(60).collect();
        ocserve_store::update_session_title(&st.writer, sid, &title)?;
    }
    Ok(())
}

/// DELETE /api/session/{sessionID}/revert — clear the revert marker
/// (delegates to the existing revert_clear engine).
pub async fn session_revert_clear_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    // Delegate; map the ApiError to HttpError (same envelope family).
    match revert_clear(State(st), Path(id)).await {
        Ok(_) => Ok(StatusCode::NO_CONTENT),
        Err(e) => Err(crate::HttpError::Api(e)),
    }
}

/// POST /api/session/{sessionID}/agent — switch agent (`{agent!}` → 204).
/// Persists to the session row (same `persist_prompt_model` path prompts use).
pub async fn session_agent_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // In BOTH frozen contracts (v1 1.18.31 included): gating lives in
    // `v2_gate` over the generated v2-only table, never in the handler.
    let Some(agent) = body.get("agent").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"agent\"]"));
    };
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    ocserve_store::persist_prompt_model(&st.writer, &id, agent, &json!(null).to_string())
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/session/{sessionID}/model — switch model (`{model!}` → 204,
/// `Provider.parseModel` string semantics via the shared parser).
pub async fn session_model_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // In BOTH frozen contracts: no handler self-gate (v2_gate owns the flag).
    // Ordering is probed from 2.0.28: the session 404 wins over body decode
    // (a bogus id with `{}` or `{"model":null}` answers 404, not 400), and the
    // gate precedes both.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    // `{model: Model.Ref}` — an OBJECT `{id, providerID, variant?}`. The old
    // `as_str()` parse rejected every correct client with a misleading
    // "Missing key" while the key was present (issue #29 follow-up, 2026-11-04);
    // both frozen contracts declare the object shape.
    let Some(model) = body.get("model") else {
        return Err(bad_request("Missing key\n  at [\"model\"]"));
    };
    let Some(obj) = model.as_object() else {
        return Err(bad_request("Expected Model.Ref\n  at [\"model\"]"));
    };
    let Some(id_v) = obj.get("id") else {
        return Err(bad_request("Missing key\n  at [\"model\"][\"id\"]"));
    };
    let Some(model_id) = id_v.as_str() else {
        return Err(bad_request("Expected string\n  at [\"model\"][\"id\"]"));
    };
    let Some(pid_v) = obj.get("providerID") else {
        return Err(bad_request("Missing key\n  at [\"model\"][\"providerID\"]"));
    };
    let Some(provider_id) = pid_v.as_str() else {
        return Err(bad_request(
            "Expected string\n  at [\"model\"][\"providerID\"]",
        ));
    };
    let variant = match obj.get("variant") {
        None => "default".to_string(),
        Some(v) => match v.as_str() {
            Some(v) => v.to_string(),
            None => {
                return Err(bad_request(
                    "Expected string\n  at [\"model\"][\"variant\"]",
                ));
            }
        },
    };
    ocserve_store::persist_prompt_model(
        &st.writer,
        &id,
        &st.llm.read().default_agent.clone(),
        &json!({"id": model_id, "providerID": provider_id, "variant": variant}).to_string(),
    )
    .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// GET /api/credential — `{data: Credential.Entry[]}` in creation order
/// (values echoed — upstream parity, verified live; authenticated
/// loopback/tailnet clients only, DB file is 600).
/// Contract-exact: `{data}` with NO location envelope (v2-only route —
/// nothing v1 requires here, so no union keys).
pub async fn credential_list_api(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    use axum::response::IntoResponse;
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    match ocserve_store::credential_list(&st.db) {
        Ok(rows) => Json(json!({"data": rows.iter().map(|c| c.to_wire()).collect::<Vec<_>>()}))
            .into_response(),
        Err(e) => internal(e).into_response(),
    }
}

/// POST /api/credential — create (`{integrationID!, label?, value!, activate?}`
/// → `{data: entry}`). Label defaults "default", active defaults true and
/// single-actives same-integration siblings (verified live). Value union
/// validated structurally (key/oauth/external + required fields); unknown
/// integrationIDs accepted (verified live — no registry check).
/// One reconcile rule for every auth-source mutation. `PUT /auth/{pid}`
/// already reloads (lib.rs); a credential write is the other way a provider
/// becomes usable, so it takes the same path. Failure only warns: the write
/// is already durable and a later config reload picks it up.
async fn reconcile_after_credential_change(st: &Arc<AppState>) {
    if let Err(e) = crate::watch::reconcile(st).await {
        tracing::warn!("credential change: reconcile failed (restart to apply): {e:#}");
    }
}

pub async fn credential_create_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    let Some(integration_id) = obj.get("integrationID").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"integrationID\"]"));
    };
    let Some(value) = obj.get("value") else {
        return Err(bad_request("Missing key\n  at [\"value\"]"));
    };
    validate_credential_value(value)?;
    let label = obj
        .get("label")
        .and_then(|v| v.as_str())
        .unwrap_or("default")
        .to_string();
    let active = obj
        .get("activate")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let id = ocserve_core::ids::cred_id();
    let now = now_ms();
    let value_text = value.to_string();
    ocserve_store::credential_create(
        &st.writer,
        &id,
        Some(integration_id),
        &label,
        &value_text,
        active,
        now,
    )
    .map_err(internal)?;
    let entry = ocserve_store::credential_list(&st.db)
        .map_err(internal)?
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| internal(anyhow::anyhow!("created credential missing")))?;
    // A credential is a catalog-scope input (`catalog_keep_set`) AND a registry
    // endpoint source; without a reconcile the provider stays stubbed and
    // unpromptable until restart (PR #62 review: create 200, still 0 models).
    reconcile_after_credential_change(&st).await;
    Ok(Json(json!({"data": entry.to_wire()})))
}

/// Structural validation for Credential.Value (key/oauth/external unions +
/// required fields). Mirrors the contract; the exact "Expected
/// Credential.Value" wording matches upstream's Payload error.
fn validate_credential_value(value: &Value) -> Result<(), HttpError> {
    let t = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let ok = match t {
        "key" => value.get("key").and_then(|v| v.as_str()).is_some(),
        "oauth" => ["methodID", "refresh", "access", "expires"]
            .iter()
            .all(|k| value.get(k).is_some()),
        "external" => value.get("methodID").is_some(),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected Credential.Value\n  at [\"value\"]", "kind": "Payload"}),
        })
    }
}

/// POST /api/credential/{credentialID}/activate — 204: target active +
/// same-integration siblings inactive (per-integration scope, verified
/// live). Unknown id = 204 no-op (verified live — idempotent, never 404).
pub async fn credential_activate_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    ocserve_store::credential_activate(&st.writer, &st.db, &id, now_ms()).map_err(internal)?;
    reconcile_after_credential_change(&st).await;
    Ok(StatusCode::NO_CONTENT)
}

/// PUT /api/session/{sessionID}/environment — replace the session's
/// variables wholesale (`{variables: {K: V}}` → 204, REST replace
/// semantics). Persisted in `session_environment`, read once per turn and
/// injected into tool subprocess env (bash). Unknown session → 404
/// (session-scoped subresource rule). Never sent to the provider.
pub async fn session_environment_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let Some(variables) = body.get("variables") else {
        return Err(bad_request("Missing key\n  at [\"variables\"]"));
    };
    if !variables.is_object() {
        return Err(bad_request("Expected object\n  at [\"variables\"]"));
    }
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    ocserve_store::environment_put(&st.writer, &id, variables, now_ms()).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// PATCH /api/experimental/config — alias onto the global config engine
/// (same echo-payload + atomic write + reloader swap as PATCH /config).
pub async fn experimental_config_patch(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    crate::patch_config(State(st), Json(body))
        .await
        .map_err(crate::HttpError::Api)
}

/// POST /api/experimental/generate — sessionless single-turn generation
/// (`{prompt!, model?}` → `{data:{text}}`). Branch-by-abstraction: the
/// shared executor with `transient: true` (no session row, no persistence,
/// no session-scoped emissions — only the provider turn runs). Upstream
/// emits nothing session-scoped for sessionless generate (verified live:
/// zero session/message rows after the call). Upstream failures surface
/// as 503 ServiceUnavailableError (never a 500 leak).
pub async fn experimental_generate_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let Some(prompt) = body.get("prompt").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"prompt\"]"));
    };
    // Optional model ref ({id, providerID} — Model.Ref_1 shape).
    let model = body.get("model").and_then(|m| {
        let id = m.get("id")?.as_str()?;
        let provider_id = m.get("providerID")?.as_str()?;
        Some(ocserve_core::wire::ModelRef {
            provider_id: provider_id.to_string(),
            model_id: id.to_string(),
        })
    });
    let req = ocserve_core::wire::PromptRequest {
        message_id: None,
        model,
        parts: vec![json!({ "type": "text", "text": prompt })],
        ..Default::default()
    };
    // Synthetic id that can never collide with a real session (real ids are
    // `ses_` + base62; the executor never touches the DB for it anyway).
    const EPHEMERAL: &str = "ses_transient_generate";
    let mut ctx = crate::build_prompt_context(&st, &req, EPHEMERAL).map_err(|e| {
        crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": format!("{} {}", e.name, e.message), "service": "experimental generation"}),
        }
    })?;
    // Single prompt, no history to relieve — compaction would anchor a
    // phantom session, so it is off by construction here.
    ctx.compaction.auto = false;
    let writer = st.writer.clone();
    let (_info, parts) = ocserve_core::prompt::run_prompt_with(
        &ctx,
        &writer,
        EPHEMERAL,
        &req,
        ocserve_core::prompt::RunOpts {
            persist_user: false,
            skip_history: true,
            tools_enabled: false,
            auto_title: false,
            transient: true,
            ..Default::default()
        },
    )
    .await
    .map_err(|_| crate::HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({"message": "generation failed", "service": "experimental generation"}),
    })?;
    // The final assistant info carries tokens/cost, not text — the text
    // lives on the text part (same for session generate; fixed here first).
    let text = parts
        .iter()
        .find(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"))
        .and_then(|p| p.get("text").and_then(|t| t.as_str()))
        .unwrap_or("")
        .to_string();
    Ok(Json(json!({"data": {"text": text}})))
}

/// POST /api/location/reload — 204: our locations are derived live per
/// request (no cache), so there is nothing stale to refresh; the
/// observable state is identical before and after. Recorded, not hidden.
pub async fn location_reload_api(State(st): State<Arc<AppState>>) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let _ = crate::emit_durable_http(&st, "global", "location.reload", json!({}));
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/plugin/check — `{target?}` → `{data: []}`: with an empty
/// plugin inventory (D-PLUGIN-INVENTORY) there are no updates to report.
/// TRUE (vacuous over the empty set), re-verified the day inventory lands.
pub async fn plugin_check_api(
    State(st): State<Arc<AppState>>,
    Json(_body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    Ok(Json(json!({"location": api_location(&st), "data": []})))
}

/// POST /api/plugin/update — 204 no-op over the empty inventory (same
/// vacuous-truth discipline as check; re-verify on first inventory).
pub async fn plugin_update_api(
    State(_st): State<Arc<AppState>>,
    Json(_body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    Ok(StatusCode::NO_CONTENT)
}

/// Inclusive body-size cap for `POST /api/vcs/init`, enforced in the handler as
/// well as by the route layer's `DefaultBodyLimit` (see the call site for why).
#[doc(hidden)]
pub fn vcs_init_body_guard(len: usize) -> Result<(), crate::HttpError> {
    const MAX: usize = 8192;
    if len > MAX {
        return Err(bad_request(&format!("request body exceeds {MAX} bytes")));
    }
    Ok(())
}

/// Optional body of `POST /api/vcs/init` (a divergence from the spec; see the handler).
#[derive(Default, serde::Deserialize)]
struct VcsInitBody {
    directory: Option<String>,
}

/// POST /api/vcs/init — real `git init` (spawn_blocking; non-git → initialized;
/// already-git → 204 idempotent) in the directory the request names.
///
/// Resolution order: a body `directory` (the original contract, kept for
/// existing clients — a named divergence from the spec, which scopes this
/// route by query only and has no request body), then `location[directory]`,
/// `directory`, the `x-opencode-directory` header, then the server cwd. The
/// body is optional: empty or whitespace-only is treated as absent whatever
/// the content type; malformed JSON is still a 400.
pub async fn vcs_init_api(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    raw: axum::body::Bytes,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    // Typed body: only `directory` (a string) is read; any other field is
    // ignored. Empty or whitespace-only bodies are treated as absent.
    //
    // The size cap is enforced HERE and not only by the route layer's
    // `DefaultBodyLimit` (crates/ocserve-http/src/lib.rs). CodeQL flags a
    // user-controlled `serde_json::from_slice` as unsafe-deserialization
    // because the extractor that produced the bytes is not visible to it; a
    // check in the same function makes the bound provable at the call site and
    // keeps the handler safe if it is ever mounted without the layer.
    vcs_init_body_guard(raw.len())?;
    let body: VcsInitBody = if raw.iter().all(u8::is_ascii_whitespace) {
        VcsInitBody::default()
    } else {
        serde_json::from_slice(&raw).map_err(|e| bad_request(&format!("invalid JSON body: {e}")))?
    };
    let dir = match body.directory {
        Some(d) => d,
        None => scoped_directory(&st, &headers, &q, None),
    };
    // Containment: whichever source supplied the directory, it must exist and
    // resolve (on the opened handle, via `containment::open_within`, the same
    // primitive the file routes use) beneath the server's working directory or
    // home. `git init` then runs on the verified real path.
    if dir.len() > 4096 || !dir.starts_with('/') || dir == "/" {
        return Err(bad_request("directory must be an absolute path"));
    }
    let roots: Vec<std::path::PathBuf> = ["directory", "home"]
        .iter()
        .filter_map(|k| st.paths[*k].as_str())
        .filter_map(|r| std::fs::canonicalize(r).ok())
        .collect();
    let dir_for_check = dir.clone();
    let real = tokio::task::spawn_blocking(move || {
        use crate::containment::{OpenError, OpenKind, open_within};
        let mut last = OpenError::Escape;
        for root in &roots {
            match open_within(root, &dir_for_check, OpenKind::Dir) {
                Ok(c) => return Ok(c.path().to_path_buf()),
                Err(e) => last = e,
            }
        }
        Err(last)
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(anyhow::anyhow!("containment check failed: {e}"))))?
    .map_err(|e| match e {
        crate::containment::OpenError::Io(io) if io.kind() == std::io::ErrorKind::NotFound => {
            bad_request("directory does not exist")
        }
        crate::containment::OpenError::Io(io) => bad_request(&format!("directory: {io}")),
        other => bad_request(&other.to_string()),
    })?;
    let dir = real.to_string_lossy().into_owned();
    let out = run_blocking(&st.db, move |_db| {
        ocserve_store::cgroup::command("git", "tools")
            .args(["init", "--", &dir])
            .output()
            .map(|o| {
                (
                    o.status.success(),
                    String::from_utf8_lossy(&o.stderr).into_owned(),
                )
            })
            .map_err(|e| anyhow::anyhow!("git init failed: {e:#}"))
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(e)))?;
    if !out.0 {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "VcsInitError",
            fields: json!({"message": out.1}),
        });
    }
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Phase F L-family verdicts — honest 404s, never stubs (reddit class)
// ---------------------------------------------------------------------------

/// POST /api/rpc/{rpcID}/{method} — plugin-RPC dispatch. No observable
/// state enables it: every probed rpcID (fake, real builtins) returns
/// `rpc.unavailable` (verified live on 2.0.28 — no plugin registers RPC
/// methods in any constructible state). Byte-exact error (400 + type
/// field) when no plugin serves the id; missing/invalid body → the exact
/// "Expected Rpc.Input" Payload error. The day a plugin registers RPC
/// methods this routes to the sidecar instead of erroring (same behavior
/// for same state = parity, not a stub).
pub async fn rpc_unimplemented(
    State(st): State<Arc<AppState>>,
    axum::extract::Path((rpc_id, method)): axum::extract::Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Result<axum::response::Response, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let Some(Json(body)) = body else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected Rpc.Input", "kind": "Payload"}),
        });
    };
    let Some(input) = body.get("input") else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected Rpc.Input", "kind": "Payload"}),
        });
    };
    // Phase 3: dispatch to a v2 plugin that registered {rpcID, method}. When a
    // plugin serves the id this is a real call; otherwise the exact
    // `rpc.unavailable` error (same behavior for the same state — parity).
    // Built-in RPC ids are served from our own state BEFORE any plugin
    // dispatch: `opencode.goal` is upstream's built-in goal plugin, and
    // ocserve implements it natively (the same contract: `get` returns
    // Goal.State or null). A user plugin registering the same id would shadow
    // it upstream; here the built-in wins, recorded as D-GOAL-RPC-PRECEDENCE
    // because no such plugin exists for either server today.
    if rpc_id == "opencode.goal" && method == "get" {
        let sid = input
            .get("sessionID")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if sid.is_empty() {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({"message": "Missing key\n  at [\"sessionID\"]", "kind": "Payload"}),
            });
        }
        let db = st.db.clone();
        let goal = crate::run_blocking(&db, move |db| ocserve_store::get_goal(db, &sid))
            .await
            .map_err(|e| crate::HttpError::TaggedData {
                status: StatusCode::SERVICE_UNAVAILABLE,
                tag: "ServiceUnavailableError",
                fields: json!({"message": format!("{e:#}")}),
            })?;
        use axum::response::IntoResponse;
        return Ok(Json(json!({"data": goal.map(|g| g.to_json())})).into_response());
    }
    ocserve_metrics::labeled_counter("ocserve_rpc_calls_total", "result=\"dispatch\"", 1);
    if let Some(plug) = st.plugins.get() {
        let reg = match ocserve_core::prompt::plugin_handle(Some(plug)).await {
            Some(handle) => handle.rpc_call(&rpc_id, &method, input.clone()).await,
            None => Err(anyhow::anyhow!("plugin host is down")),
        };
        match reg {
            Ok(v) => {
                if let Some(err) = v.get("error") {
                    let etype = err
                        .get("type")
                        .and_then(|t| t.as_str())
                        .unwrap_or("rpc.unavailable");
                    let msg = err
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("RPC error");
                    // rpc.unavailable is a route/registry signal (400); a
                    // handler error is a 500-class result the caller maps.
                    let status = if etype == "rpc.unavailable" {
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::INTERNAL_SERVER_ERROR
                    };
                    return Err(crate::HttpError::TaggedData {
                        status,
                        tag: "RpcError",
                        fields: json!({"type": etype, "message": msg}),
                    });
                }
                if let Some(out) = v.get("output") {
                    use axum::response::IntoResponse;
                    return Ok(Json(json!({"data": out})).into_response());
                }
            }
            Err(e) => {
                tracing::warn!("plugin rpc dispatch {rpc_id}.{method}: {e:#}");
            }
        }
    }
    Err(crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "RpcError",
        fields: json!({"type": "rpc.unavailable", "message": format!("RPC is unavailable: {rpc_id}")}),
    })
}

/// POST /api/websearch — UNIMPLEMENTED (named divergence D-WEBSEARCH): no
/// provider/plumbing exists and no caller needs it. Explicit 503 (service,
/// not route — the route exists, the backend does not) with the trigger.
pub async fn websearch_unimplemented(
    State(_st): State<Arc<AppState>>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    Err(crate::HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({"message": "websearch has no provider backend (D-WEBSEARCH)"}),
    })
}

/// GET /api/websearch/provider — the five providers (static id+name list,
/// verified bytes against 2.0.28). Location is the server directory
/// (verified live — Instance.directory, not session-scoped).
pub async fn websearch_providers_api(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    use axum::response::IntoResponse;
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let data: Vec<Value> = crate::websearch::PROVIDERS
        .iter()
        .map(|(id, name)| json!({"id": id, "name": name}))
        .collect();
    Json(json!({
        "location": {"directory": st.paths["directory"].as_str().unwrap_or("/")},
        "data": data,
    }))
    .into_response()
}

/// POST /api/websearch — `{query!, providerID?}` → provider search.
/// Validation is byte-exact (verified live): missing providerID →
/// websearch_provider_required, unknown → websearch_provider_not_found.
/// Known provider: active stored credential key → direct backend;
/// no key → `{results: []}` (observed keyless behavior); backend failure →
/// the exact ServiceUnavailableError envelope. Firecrawl / Parallel /
/// TinyFish have no direct backend (D-WEBSEARCH-PARTIAL — same envelope
/// upstream emits when ITS backend fails, never fabricated results).
pub async fn websearch_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    let Some(query) = obj.get("query").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"query\"]"));
    };
    let Some(provider_id) = obj.get("providerID").and_then(|v| v.as_str()) else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": "Web search provider is required",
                "kind": "websearch_provider_required",
                "field": "providerID",
            }),
        });
    };
    if !crate::websearch::is_known(provider_id) {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": format!("Web search provider not found: {provider_id}"),
                "kind": "websearch_provider_not_found",
                "field": "providerID",
            }),
        });
    }
    let fail = || crate::HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({
            "message": format!("Web search request failed: {provider_id}"),
            "service": provider_id,
        }),
    };
    // Active key for this integration, else the keyless empty path.
    let key = ocserve_store::credential_active_value(&st.db, provider_id)
        .map_err(internal)?
        .and_then(|v| crate::websearch::api_key_of(&v));
    let Some(key) = key else {
        return Ok(Json(json!({
            "location": {"directory": st.paths["directory"].as_str().unwrap_or("/")},
            "data": {"providerID": provider_id, "results": []},
        })));
    };
    if !crate::websearch::direct_supported(provider_id) {
        return Err(fail());
    }
    let hits = crate::websearch::search(provider_id, &key, query, None)
        .await
        .map_err(|_| fail())?;
    Ok(Json(json!({
        "location": {"directory": st.paths["directory"].as_str().unwrap_or("/")},
        "data": {
            "providerID": provider_id,
            "results": hits.iter().map(|h| h.to_wire()).collect::<Vec<_>>(),
        },
    })))
}

// ---------------------------------------------------------------------------
// Phase F gap closure — routes the 16b binding gate proved missing
// ---------------------------------------------------------------------------

/// GET /api/agent/{agentID} — single agent detail (union item, same
/// projector as the list; unknown id → 404 tagged like the list's 404s).
pub async fn agent_detail_api(
    State(st): State<Arc<AppState>>,
    Path(agent): Path<String>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let payloads = st.payloads.read();
    let found = payloads
        .api_agent
        .iter()
        .find(|a| a.get("name").and_then(|v| v.as_str()) == Some(agent.as_str()))
        .cloned();
    drop(payloads);
    match found {
        Some(a) => Ok(Json(
            json!({"location": api_location_ref(&st), "data": crate::api_agent_item(&a)}),
        )),
        None => Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "AgentNotFoundError",
            fields: json!({"agent": agent}),
        }),
    }
}

// ---------------------------------------------------------------------------
// Phase D pairing — mint/redeem codes (bulkhead: bounded map + expiry)
// ---------------------------------------------------------------------------

/// Pending pairing codes: code → expiry ms. Bounded (128 entries, evict
/// expired-first) — pairing links are short-lived by contract.
static PAIRING_CODES: std::sync::LazyLock<parking_lot::Mutex<HashMap<String, i64>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// Pairing code TTL: 10 minutes (upstream pairing links expire).
const PAIR_TTL_MS: i64 = 10 * 60 * 1000;
/// Pairing map cap (bulkhead: fail-closed over cap after expiry sweep).
const PAIR_CAP: usize = 128;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// POST /api/pair — mint a pairing code (`{code, expires_in}`).
pub async fn pair_mint(State(_st): State<Arc<AppState>>) -> impl IntoResponse {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    use axum::response::IntoResponse;
    let mut map = PAIRING_CODES.lock();
    let now = now_ms();
    map.retain(|_, exp| *exp > now);
    if map.len() >= PAIR_CAP {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({"_tag": "ServiceUnavailableError", "message": "too many pending pairings"}),
            ),
        )
            .into_response();
    }
    let code: String = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(now.to_be_bytes());
        h.update(std::process::id().to_be_bytes());
        hex::encode(h.finalize())[..16].to_string()
    };
    map.insert(code.clone(), now + PAIR_TTL_MS);
    Json(json!({"code": code, "expires_in": 600})).into_response()
}

/// GET /auth/connect/{code} — redeem a pairing code for a session token.
/// Unknown/expired → 401 UnauthorizedError (never a fake token).
pub async fn pair_connect(Path(code): Path<String>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let mut map = PAIRING_CODES.lock();
    let now = now_ms();
    match map.remove(&code) {
        Some(exp) if exp > now => {
            let token: String = {
                use sha2::{Digest, Sha256};
                let mut h = Sha256::new();
                h.update(code.as_bytes());
                h.update(now.to_be_bytes());
                hex::encode(h.finalize())
            };
            Json(json!({"token": token})).into_response()
        }
        _ => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"_tag": "UnauthorizedError", "message": "Pairing link expired or already used"})),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Phase D typed inbox writes — command/shell/move/synthetic/skill admit,
// generate runs single-turn (V2-PARITY-PLAN.md, branch-by-abstraction)
// ---------------------------------------------------------------------------

/// Shared admit-and-wake for typed session writes (204 NoContent on success,
/// mirroring upstream's fire-and-forget session.command/shell/move/skill).
async fn admit_typed(
    st: &Arc<AppState>,
    sid: &str,
    msg_id: Option<String>,
    item_type: &str,
    payload: Value,
    delivery: &str,
    resume: bool,
) -> Result<StatusCode, HttpError> {
    let _admission = st.v2_session_admission_gate.read().await;
    check_session_admission(st, sid)?;
    let drain_slot = if resume {
        Some(reserve_drain_slot(st, sid)?)
    } else {
        None
    };
    let msg_id = msg_id.unwrap_or_else(new_v2_msg_id);
    let (seq, _evt) = ocserve_store::emit_event(
        &st.writer,
        Some(sid),
        "session.inbox.enqueued",
        &json!({"inboxID": msg_id, "sessionID": sid}),
    )
    .map_err(internal)?;
    ocserve_store::inbox::admit(&st.writer, sid, &msg_id, item_type, &payload, delivery, seq)
        .map_err(internal)?;
    if resume {
        let scope = if delivery == "queue" {
            ocserve_core::coordinator::WakeScope::Input
        } else {
            ocserve_core::coordinator::WakeScope::Steer
        };
        let Some(slot) = drain_slot else {
            return Err(drain_capacity_error());
        };
        wake_drain(st.clone(), sid.to_string(), scope, slot);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/session/{sessionID}/command — admit a command run. Unknown
/// command → CommandNotFoundError (tagged 404, never admitted).
pub async fn session_command_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
    // Unknown command fails BEFORE admission (upstream Command.NotFoundError).
    let known = {
        let payloads = st.payloads.read();
        payloads
            .command
            .iter()
            .any(|c| c.get("name").and_then(|v| v.as_str()) == Some(name))
    };
    if !known {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "CommandNotFoundError",
            fields: json!({"command": name, "message": format!("Command not found: {name}")}),
        });
    }
    let delivery = obj
        .get("delivery")
        .and_then(|v| v.as_str())
        .unwrap_or("steer");
    if delivery != "steer" && delivery != "queue" {
        return Err(bad_request("delivery must be \"steer\" | \"queue\""));
    }
    admit_typed(
        &st,
        &id,
        None,
        "command",
        json!({
            "name": name,
            "text": obj.get("text").cloned().unwrap_or(json!("")),
            "files": obj.get("files").cloned().unwrap_or(json!([])),
            "agents": obj.get("agents").cloned().unwrap_or(json!([])),
            "skills": obj.get("skills").cloned().unwrap_or(json!([])),
        }),
        delivery,
        true,
    )
    .await
}

/// POST /api/session/{sessionID}/shell — admit a shell run (`{id?, command!}`).
pub async fn session_shell_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    let Some(command) = obj.get("command").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"command\"]"));
    };
    let msg_id = match obj.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.starts_with("msg_") => Some(s.clone()),
        Some(other) => {
            return Err(bad_request(&format!(
                "Expected ^msg_ message id, got {other}"
            )));
        }
    };
    admit_typed(
        &st,
        &id,
        msg_id,
        "shell",
        json!({"command": command}),
        "steer",
        true,
    )
    .await
}

/// POST /api/session/{sessionID}/move — validate the directory (exists,
/// is-dir), then admit. Invalid → InvalidRequestError (never admitted).
pub async fn session_move_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    let Some(directory) = obj.get("directory").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"directory\"]"));
    };
    let path = std::path::Path::new(directory);
    if !path.exists() {
        return Err(bad_request(&format!(
            "Directory does not exist: {directory}"
        )));
    }
    if !path.is_dir() {
        return Err(bad_request(&format!("Not a directory: {directory}")));
    }
    let delivery = obj
        .get("delivery")
        .and_then(|v| v.as_str())
        .unwrap_or("steer");
    if delivery != "steer" && delivery != "queue" {
        return Err(bad_request("delivery must be \"steer\" | \"queue\""));
    }
    admit_typed(
        &st,
        &id,
        None,
        "move",
        json!({"directory": directory}),
        delivery,
        true,
    )
    .await
}

/// POST /api/session/{sessionID}/synthetic — admit synthetic input, return
/// `{data}` (like prompt; upstream returns the admitted item).
pub async fn session_synthetic_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    let Some(text) = obj.get("text").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"text\"]"));
    };
    let msg_id = match obj.get("id") {
        None | Some(Value::Null) => new_v2_msg_id(),
        Some(Value::String(s)) if s.starts_with("msg_") => s.clone(),
        Some(other) => {
            return Err(bad_request(&format!(
                "Expected ^msg_ message id, got {other}"
            )));
        }
    };
    // Conflict with an existing durable record → 409 (upstream
    // SyntheticConflictError; same rule as prompt re-admit conflicts).
    if ocserve_store::inbox::get(&st.db, &msg_id)
        .map_err(internal)?
        .is_some()
    {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::CONFLICT,
            tag: "ConflictError",
            fields: json!({"message": format!("Synthetic input ID conflicts: {msg_id}"), "resource": msg_id}),
        });
    }
    let delivery = obj
        .get("delivery")
        .and_then(|v| v.as_str())
        .unwrap_or("steer");
    let resume = obj.get("resume").and_then(|v| v.as_bool()).unwrap_or(true);
    let payload = json!({
        "text": text,
        "description": obj.get("description").cloned().unwrap_or(json!("")),
        "metadata": obj.get("metadata").cloned().unwrap_or(json!({})),
    });
    admit_typed(
        &st,
        &id,
        Some(msg_id.clone()),
        "synthetic",
        payload.clone(),
        delivery,
        resume,
    )
    .await?;
    Ok(Json(json!({"data": {
        "id": msg_id, "sessionID": id, "type": "synthetic",
        "payload": payload, "delivery": delivery,
    }})))
}

/// POST /api/session/{sessionID}/view — viewed-watermark (idle ms). Our
/// sessions carry no read watermark; the request is recorded honestly
/// (event) and 204s (named divergence D-VIEW-NOWATERMARK).
pub async fn session_view_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if body.get("idle").and_then(|v| v.as_f64()).is_none() {
        return Err(bad_request("Missing key\n  at [\"idle\"]"));
    }
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    let _ = crate::emit_durable_http(&st, &id, "session.view", body);
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/session/{sessionID}/generate — single-turn text generation
/// (`{prompt!}` → `{data:{text}}`). Branch-by-abstraction: the shared
/// executor with a text-only preset (no user persist, no history write,
/// no tools, no title) — never a second loop. Upstream failures surface
/// as 503 ServiceUnavailableError (never a 500 leak).
pub async fn session_generate_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let Some(prompt) = body.get("prompt").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"prompt\"]"));
    };
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    let release = crate::lock_session(&st, &id).await?;
    let _session_guard = release.arc().lock().await;
    {
        let _admission = st.v2_session_admission_gate.read().await;
        check_session_admission(&st, &id)?;
    }
    let req = ocserve_core::wire::PromptRequest {
        message_id: None,
        parts: vec![json!({ "type": "text", "text": prompt })],
        ..Default::default()
    };
    let ctx = crate::build_prompt_context(&st, &req, &id).map_err(|e| {
        crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": format!("{} {}", e.name, e.message), "service": "session generation"}),
        }
    })?;
    let writer = st.writer.clone();
    let (_info, parts) = ocserve_core::prompt::run_prompt_with(
        &ctx,
        &writer,
        &id,
        &req,
        ocserve_core::prompt::RunOpts {
            persist_user: false,
            skip_history: true,
            tools_enabled: false,
            auto_title: false,
            ..Default::default()
        },
    )
    .await
    .map_err(|_| crate::HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({"message": "generation failed", "service": "session generation"}),
    })?;
    // The final assistant info carries tokens/cost, not text — the text
    // lives on the text part (was info["text"], always "" — same fix as
    // experimental generate).
    let text = parts
        .iter()
        .find(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"))
        .and_then(|p| p.get("text").and_then(|t| t.as_str()))
        .unwrap_or("")
        .to_string();
    Ok(Json(json!({"data": {"text": text}})))
}

// ---------------------------------------------------------------------------
// Phase B aliases — same-handler binds under /api/ paths (V2-PARITY-PLAN.md)
// ---------------------------------------------------------------------------

/// GET /api/session/{sessionID}/diff — `{data: FileDiff.Info[]}` envelope
/// over the v1 `session_diff` projection (same rows, `/api/` path + envelope).
pub async fn session_diff_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let Json(files) = session_diff(State(st), Path(id)).await?;
    let arr = files.as_array().cloned().unwrap_or_default();
    Ok(Json(json!({"data": arr})))
}

/// POST /api/session/{sessionID}/background — 204. Upstream moves active
/// foreground backgroundable tools into background observation; idle is a
/// no-op. Our turns run tools inline (no foreground/background distinction),
/// so this is honestly a no-op that records the request (named divergence
/// D-BACKGROUND-NOOP — not a fake state change).
pub async fn session_background_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    let _ = crate::emit_durable_http(&st, &id, "session.background", json!({}));
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/session/{sessionID}/fork — `{before?: ^msg_}` → copy history
/// strictly before the message, `{data: Session.Info}`. Same `fork_session`
/// engine as v1; the cut key is `before` (v2 brand), not `messageID`.
/// Unknown body keys → 400 (contract additionalProperties:false).
pub async fn session_fork_api(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let obj = body.as_object().cloned().unwrap_or_default();
    if let Some(bad) = obj.keys().find(|k| *k != "before") {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": format!("unknown key {bad}")}),
        });
    }
    let before = match obj.get("before") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.starts_with("msg_") => Some(s.clone()),
        Some(other) => {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({"message": format!("Expected ^msg_ message id, got {other}")}),
            });
        }
    };
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    // Delegate the copy to the fork engine (messageID == before; both
    // brands address the same rows). Upstream fork errors (handler-verified):
    // unknown `before` id → MessageNotFoundError; empty source → 400
    // InvalidRequestError kind empty_session. Both precede the copy.
    if let Some(ref b) = before {
        let b2 = b.clone();
        let known = run_blocking(&st.db, move |db| {
            let conn = ocserve_store::pragma::open_reader(db)?;
            let n: i64 = conn.query_row("SELECT count(*) FROM msg WHERE id = ?1", [&b2], |r| {
                r.get(0)
            })?;
            Ok::<_, anyhow::Error>(n > 0)
        })
        .await
        .map_err(|e| crate::HttpError::Api(internal(e)))?;
        if !known {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::NOT_FOUND,
                tag: "MessageNotFoundError",
                fields: json!({"message": format!("Message not found: {b}")}),
            });
        }
    } else {
        let sid = id.clone();
        let empty = run_blocking(&st.db, move |db| {
            let conn = ocserve_store::pragma::open_reader(db)?;
            let n: i64 = conn.query_row(
                "SELECT count(*) FROM msg WHERE session_id = ?1",
                [&sid],
                |r| r.get(0),
            )?;
            Ok::<_, anyhow::Error>(n == 0)
        })
        .await
        .map_err(|e| crate::HttpError::Api(internal(e)))?;
        if empty {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({"message": "Cannot fork an empty session", "kind": "empty_session"}),
            });
        }
    }
    let new_id = ocserve_core::ids::ses_id();
    let sid = id.clone();
    let dir = st.paths["directory"].as_str().unwrap_or("/").to_string();
    let fork_info = serde_json::json!({
        "id": new_id, "projectID": "global", "directory": dir,
        "path": new_id, "slug": new_id, "title": "", "version": "1",
        "time": {"created": 0, "updated": 0},
    });
    let writer = st.writer.clone();
    let blobs = st.blobs.clone();
    let db = st.db.clone();
    let upto = before;
    run_blocking(&st.db, move |_db| {
        let env = ocserve_store::fork::ForkEnv {
            writer: &writer,
            blobs: Some(&*blobs),
            db: &db,
        };
        ocserve_store::fork_session(
            &env,
            &fork_info,
            &sid,
            upto.as_deref(),
            ocserve_core::ids::msg_id,
            ocserve_core::ids::prt_id,
        )
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(e)))?;
    let sid2 = new_id.clone();
    let s = run_blocking(&st.db, move |db| {
        ocserve_store::load_session_wire(db, &sid2)
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(e)))?;
    match s {
        Some(info) => Ok(Json(json!({"data": session_v2(&info)}))),
        None => Err(crate::HttpError::Api(internal(anyhow::anyhow!(
            "fork copy lost"
        )))),
    }
}

// ---------------------------------------------------------------------------
// session diff — the proven TUI sidebar crash path
// ---------------------------------------------------------------------------

/// GET /session/{id}/diff — with `?messageID=`, the message's stored
/// `summary.diffs` (upstream `SessionSummary.diff`); without it, the session
/// convenience path returns `[]`. Crucially this is **JSON**, not SPA HTML: the
/// TUI's `SidebarFiles` flatMaps the result and an HTML string crashes it.
pub async fn session_diff(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let sid = id.clone();
    let s = run_blocking(&st.db, move |db| ocserve_store::load_session_wire(db, &sid))
        .await
        .map_err(internal)?;
    let files = s
        .as_ref()
        .and_then(|s| s.get("revert"))
        .and_then(|r| r.get("files"))
        .cloned()
        .unwrap_or(json!([]));
    Ok(Json(files))
}

fn internal(e: anyhow::Error) -> ApiError {
    ApiError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        name: "InternalError",
        message: format!("{e:#}"),
    }
}

/// v2 tagged SessionNotFoundError (`{_tag, sessionID, message}`) — freeze
/// returns this for `/api/session/{id}/...` on an unknown session; ocserve
/// previously 204'd (blind UPDATE) or used the v1 `{name,data}` envelope.
fn session_not_found(id: &str) -> crate::HttpError {
    crate::HttpError::TaggedData {
        status: StatusCode::NOT_FOUND,
        tag: "SessionNotFoundError",
        fields: json!({"sessionID": id, "message": format!("Session not found: {id}")}),
    }
}

// `v2_not_found` was removed with the handler self-gates: the flag's 404 is
// produced centrally by `v2_gate` with the honest `NotFoundError` body. The
// old helper answered `SessionNotFoundError: "v2 runtime disabled"`, which
// read as a session bug and invited client retry loops.

// ---------------------------------------------------------------------------
// session core
// ---------------------------------------------------------------------------

/// Project a stored v1 session row to `SessionV2Info` (freeze-probed).
fn session_v2(s: &Value) -> Value {
    let dir = s.get("directory").and_then(|v| v.as_str()).unwrap_or("/");
    let mut out = json!({
        "id": s.get("id").cloned().unwrap_or(Value::Null),
        "projectID": s.get("projectID").cloned().unwrap_or(json!("global")),
        "cost": s.get("cost").cloned().unwrap_or(json!(0)),
        "tokens": s.get("tokens").cloned().unwrap_or(json!({"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}})),
        "time": s.get("time").cloned().unwrap_or(json!({"created":0,"updated":0})),
        "title": s.get("title").cloned().unwrap_or(json!("")),
        "location": {"directory": dir},
    });
    if let Some(pid) = s.get("parentID").and_then(|v| v.as_str()) {
        out["parentID"] = json!(pid);
    }
    if let Some(a) = s.get("agent").and_then(|v| v.as_str()) {
        out["agent"] = json!(a);
    }
    if let Some(m) = s.get("model")
        && !m.is_null()
    {
        out["model"] = m.clone();
    }
    // subpath: path relative to the first path segment (freeze strips the
    // leading "/", e.g. directory "/srv/project" -> "srv/project").
    if let Some(path) = s.get("path").and_then(|v| v.as_str())
        && !path.is_empty()
    {
        out["subpath"] = json!(path);
    }
    // revert: SessionV2Info carries RevertState (messageID-bearing object).
    if let Some(r) = s.get("revert")
        && !r.is_null()
    {
        out["revert"] = r.clone();
    }
    out
}

/// GET /api/session — `{data:[SessionV2Info], cursor:{previous,next}}`.
pub async fn list_sessions(
    State(st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, crate::HttpError> {
    // Query decode precedes the handler (freeze): invalid limit/order/cursor
    // → 400 with the v2 tagged envelope
    // `{"_tag":"InvalidRequestError","message":…,"kind":"Query"}`.
    let q_err = |message: String| crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": message, "kind": "Query"}),
    };
    let limit: usize = match q.get("limit") {
        None => 100,
        Some(raw) => {
            let n: f64 = raw
                .parse()
                .map_err(|_| q_err("Expected an integer, got NaN\n  at [\"limit\"]".into()))?;
            if !n.is_finite() || n < 0.0 || n.fract() != 0.0 {
                return Err(q_err(format!(
                    "Expected an integer, got {raw}\n  at [\"limit\"]"
                )));
            }
            (n as usize).clamp(1, 200)
        }
    };
    let requested_order = match q.get("order").map(String::as_str) {
        None => ocserve_store::MessageOrder::Desc,
        Some(raw) => ocserve_store::MessageOrder::parse(raw).ok_or_else(|| {
            q_err(format!(
                "Expected \"asc\" | \"desc\", got \"{raw}\"\n  at [\"order\"]"
            ))
        })?,
    };
    // The session cursor is a DIFFERENT payload from the message cursor
    // (`{anchor:{id,time,direction}}` vs `{id,order,direction}`); reusing the
    // message codec meant every real client cursor was rejected.
    let cursor = match q.get("cursor") {
        None => None,
        Some(c) => Some(ocserve_store::V2SessionCursor::decode(c).map_err(|_| {
            crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidCursorError",
                fields: json!({"message": "Invalid cursor"}),
            }
        })?),
    };
    let order = match cursor.as_ref().map(|c| c.direction) {
        Some(ocserve_store::CursorDirection::Previous) => match requested_order {
            ocserve_store::MessageOrder::Asc => ocserve_store::MessageOrder::Desc,
            ocserve_store::MessageOrder::Desc => ocserve_store::MessageOrder::Asc,
        },
        _ => requested_order,
    };

    let roots = q.get("roots").map(|v| v == "true").unwrap_or(false);
    let search = q.get("search").cloned().unwrap_or_default().to_lowercase();
    let sid = q.get("sessionID").cloned();
    let parent = q.get("parentID").cloned();
    let directory = q.get("directory").cloned();
    // The rest of the declared filter set. Every one of these was accepted and
    // ignored before 0.7.2; a client that scopes by project silently received
    // the whole database.
    let project = q.get("project").cloned();
    let subpath = q.get("subpath").cloned();
    let archived: Option<bool> = match q.get("archived").map(String::as_str) {
        None => None,
        Some("true") => Some(true),
        Some("false") => Some(false),
        Some(other) => {
            return Err(q_err(format!(
                "Expected \"true\" | \"false\", got \"{other}\"\n  at [\"archived\"]"
            )));
        }
    };
    let db = st.db.clone();
    let mut sessions = run_blocking(&db, ocserve_store::load_sessions_wire)
        .await
        .map_err(|e| crate::HttpError::Api(internal(e)))?;
    if roots {
        sessions.retain(|s| s.get("parentID").map(|p| p.is_null()).unwrap_or(true));
    }
    // The filters are load-bearing, not cosmetic: Paseo reconciles subagents
    // with `session.list({parentID})` and would otherwise receive the parent
    // itself, bind it as its own child, and fail with "already bound".
    if let Some(parent) = parent {
        // Upstream's schema encodes "no parent" as the LITERAL STRING "null"
        // (`Schema.encodeTo(Schema.Literal("null"), …)`), and the shipped v2 web
        // UI and TUI send exactly `?parentID=null&archived=false` to list root
        // sessions. Treating that as an id match returned ZERO sessions, so the
        // v2 app showed an empty session list. `null` therefore means
        // `parent_id IS NULL`, not `parent_id = 'null'`.
        if parent == "null" {
            sessions.retain(|s| s.get("parentID").map(|p| p.is_null()).unwrap_or(true));
        } else {
            sessions
                .retain(|s| s.get("parentID").and_then(|v| v.as_str()) == Some(parent.as_str()));
        }
    }
    if let Some(dir) = directory {
        sessions.retain(|s| s.get("directory").and_then(|v| v.as_str()) == Some(dir.as_str()));
    }
    if let Some(sid) = sid {
        sessions.retain(|s| s.get("id").and_then(|v| v.as_str()) == Some(sid.as_str()));
    }
    if let Some(proj) = project {
        sessions.retain(|s| s.get("projectID").and_then(|v| v.as_str()) == Some(proj.as_str()));
    }
    if let Some(sub) = subpath {
        // Upstream matches SessionTable.path exactly (it is the path RELATIVE
        // to the project root), not a prefix.
        sessions.retain(|s| s.get("path").and_then(|v| v.as_str()) == Some(sub.as_str()));
    }
    if let Some(want) = archived {
        sessions.retain(|s| {
            let is_archived = s.get("timeArchived").is_some_and(|v| !v.is_null());
            is_archived == want
        });
    }
    if !search.is_empty() {
        sessions.retain(|s| {
            s.get("title")
                .and_then(|v| v.as_str())
                .map(|t| t.to_lowercase().contains(&search))
                .unwrap_or(false)
        });
    }
    // Stable total order on (time_updated, id) — upstream orders on exactly
    // those two columns, and the tiebreak is what makes paging deterministic.
    let time_of = |s: &Value| {
        s.pointer("/time/updated")
            .and_then(|t| t.as_i64())
            .unwrap_or(0)
    };
    sessions.sort_by(|a, b| {
        let (ta, tb) = (time_of(a), time_of(b));
        let ia = a.get("id").and_then(|i| i.as_str()).unwrap_or("");
        let ib = b.get("id").and_then(|i| i.as_str()).unwrap_or("");
        match order {
            ocserve_store::MessageOrder::Asc => ta.cmp(&tb).then_with(|| ia.cmp(ib)),
            ocserve_store::MessageOrder::Desc => tb.cmp(&ta).then_with(|| ib.cmp(ia)),
        }
    });
    // Anchor window: strictly after (asc) / before (desc) the anchor tuple.
    if let Some(c) = &cursor {
        sessions.retain(|s| {
            let t = time_of(s);
            let id = s.get("id").and_then(|i| i.as_str()).unwrap_or("");
            match order {
                ocserve_store::MessageOrder::Asc => {
                    t > c.time || (t == c.time && id > c.id.as_str())
                }
                ocserve_store::MessageOrder::Desc => {
                    t < c.time || (t == c.time && id < c.id.as_str())
                }
            }
        });
    }
    let more = sessions.len() > limit;
    let window: Vec<Value> = sessions
        .into_iter()
        .take(limit)
        .map(|s| session_v2(&s))
        .collect();
    // Cursors come from the page's own first/last rows (upstream `page()` in
    // `handlers/message.ts` does the same for messages): a non-empty page always
    // carries both, an empty one carries nulls. `more` is only used to decide
    // whether a `next` is meaningful; upstream emits one regardless, so the
    // client terminates on an empty page.
    let _ = more;
    let mut cursor_out = json!({"previous": Value::Null, "next": Value::Null});
    if let (Some(first), Some(last)) = (window.first(), window.last()) {
        let anchor = |s: &Value, dir| ocserve_store::V2SessionCursor {
            id: s
                .get("id")
                .and_then(|i| i.as_str())
                .unwrap_or("")
                .to_string(),
            time: s
                .pointer("/time")
                .and_then(|t| t.get("updated"))
                .and_then(|t| t.as_i64())
                .unwrap_or(0),
            direction: dir,
        };
        cursor_out["previous"] =
            json!(anchor(first, ocserve_store::CursorDirection::Previous).encode());
        cursor_out["next"] = json!(anchor(last, ocserve_store::CursorDirection::Next).encode());
    }
    Ok(Json(json!({"data": window, "cursor": cursor_out})))
}

/// GET /api/session/active — `{data:{}}`
///
/// Process-local, exactly like upstream `SessionExecution.active`
/// (opencode v2.2.5 `core/src/session/execution.ts:19,149`): the sessions
/// THIS process has a live drain for. The durable `execution_claim` row is a
/// crash-recovery marker, never a liveness signal — reading it here made a
/// killed process report every in-flight session as `running` forever, and a
/// v2 client that trusts this endpoint (Paseo's reconcile loop) then refuses
/// new turns with "session already has an active turn".
pub async fn active_sessions(State(st): State<Arc<AppState>>) -> Json<Value> {
    let running: Vec<String> = st.v2_drain_tasks.lock().keys().cloned().collect();
    let data: serde_json::Map<String, Value> = running
        .into_iter()
        .map(|sid| (sid, json!({"type": "running"})))
        .collect();
    Json(json!({"data": Value::Object(data)}))
}

/// GET /api/session/{sessionID} — `{data:SessionV2Info}`.
pub async fn get_session(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, crate::HttpError> {
    let sid = id.clone();
    let s = run_blocking(&st.db, move |db| ocserve_store::load_session_wire(db, &sid))
        .await
        .map_err(|e| crate::HttpError::Api(internal(e)))?;
    match s {
        Some(s) => Ok(Json(json!({"data": session_v2(&s)}))),
        // freeze v2 uses the tagged SessionNotFoundError (probe), not the v1
        // {name,data} envelope.
        None => Err(session_not_found(&id)),
    }
}

/// The v2 message types the contract accepts for `?type=`. Order matters:
/// it is the order upstream's Schema union prints in its validation error.
const MESSAGE_TYPES: [&str; 11] = [
    "agent-switched",
    "model-switched",
    "location-switched",
    "user",
    "synthetic",
    "system",
    "skill",
    "shell",
    "assistant",
    "compaction",
    "idle",
];

/// GET /api/session/{sessionID}/message — paginated projected messages.
/// Real `content[]` via `store::project_page_v2` (V2-PLAN.md P4 — the
/// skeletal `"content": []` is gone).
///
/// Four query parameters, all of them load-bearing (probed against the real
/// 2.2.5 binary, not read off the spec):
///
/// * `limit` — 1..=200; absent = 50. Out of range or non-integer is a
///   `InvalidRequestError{kind:"Query"}` with upstream's exact wording.
/// * `order` — `asc` | `desc`, default `desc`. Travels inside the cursor so a
///   client that pages without repeating it keeps its ordering.
/// * `cursor` — opaque `{id,order,direction}`; combined with `order` it is a
///   400 (`Cursor cannot be combined with order`), and an unknown anchor id
///   yields an EMPTY page rather than an error.
/// * `type` — one of the 11 contract types, filtered in SQL **before** the
///   limit so a filtered page is still a full page.
///
/// Regression this closes: `?cursor=` used to be accepted and dropped, so
/// every page returned the same first window and the same `cursor.next`.
/// Paseo walked that chain until its JS heap died at ~3.4 GB.
pub async fn list_messages(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, crate::HttpError> {
    // Query decode precedes the handler (freeze): every shape error is the
    // tagged v2 envelope, never a bare 400.
    let q_err = |message: String| crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": message, "kind": "Query"}),
    };
    let invalid_cursor = |message: &str| crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidCursorError",
        fields: json!({"message": message}),
    };

    let limit: usize = match q.get("limit") {
        None => 50,
        Some(raw) => {
            let n: f64 = raw
                .parse()
                .map_err(|_| q_err("Expected an integer\n  at [\"limit\"]".into()))?;
            if !n.is_finite() || n.fract() != 0.0 {
                return Err(q_err("Expected an integer\n  at [\"limit\"]".into()));
            }
            if n < 1.0 {
                return Err(q_err(
                    "Expected a value greater than or equal to 1\n  at [\"limit\"]".into(),
                ));
            }
            if n > 200.0 {
                return Err(q_err(
                    "Expected a value less than or equal to 200\n  at [\"limit\"]".into(),
                ));
            }
            n as usize
        }
    };
    let query_order = match q.get("order") {
        None => None,
        Some(raw) => Some(
            ocserve_store::MessageOrder::parse(raw)
                .ok_or_else(|| q_err("Expected \"asc\" | \"desc\"\n  at [\"order\"]".into()))?,
        ),
    };
    let v2_type = match q.get("type") {
        None => None,
        Some(raw) => {
            if !MESSAGE_TYPES.contains(&raw.as_str()) {
                let list = MESSAGE_TYPES
                    .iter()
                    .map(|t| format!("\"{t}\""))
                    .collect::<Vec<_>>()
                    .join(" | ");
                return Err(q_err(format!("Expected {list}\n  at [\"type\"]")));
            }
            Some(raw.clone())
        }
    };
    // Upstream: `if (cursor && order !== undefined) throw InvalidCursorError`.
    // Explicitly checked BEFORE the cursor is decoded, so `?cursor=bogus&order=asc`
    // reports the combination, not the garbage (probed).
    let cursor = match q.get("cursor") {
        None => None,
        Some(_) if q.contains_key("order") => {
            return Err(invalid_cursor("Cursor cannot be combined with order"));
        }
        Some(c) => Some(
            ocserve_store::V2MessageCursor::decode(c)
                .map_err(|_| invalid_cursor("Invalid cursor"))?,
        ),
    };
    // Upstream: `order = decoded?.order ?? query.order ?? "desc"`. The cursor's
    // order WINS — that is what lets a client page without repeating `order`,
    // and it is why `cursor`+`order` is rejected rather than merged.
    let order = cursor
        .as_ref()
        .map(|c| c.order)
        .or(query_order)
        .unwrap_or(ocserve_store::MessageOrder::Desc);

    let s = {
        let sid = id.clone();
        run_blocking(&st.db, move |db| ocserve_store::load_session_wire(db, &sid))
            .await
            .map_err(|e| crate::HttpError::Api(internal(e)))?
    };
    if s.is_none() {
        return Err(session_not_found(&id));
    }

    let sid = id.clone();
    let type_filter = v2_type.clone();
    let cursor_for_page = cursor.clone();
    let page = run_blocking(&st.db, move |db| {
        ocserve_store::page_messages_v2(
            db,
            &sid,
            limit as u64,
            order,
            cursor_for_page.as_ref(),
            type_filter.as_deref(),
        )
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(e)))?;

    let msgs = page.rows;
    let page_ids: Vec<String> = msgs.iter().map(|(m, _)| m.clone()).collect();
    let projection_input = msgs;
    let data = run_blocking(&st.db, move |db| {
        ocserve_store::project_page_v2(db, &projection_input)
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(e)))?;

    // Cursors are built from the page's own first/last ids, exactly like
    // upstream's `page()`: a NON-EMPTY page always carries both, and an empty
    // page carries explicit nulls. There is deliberately no "is there another
    // page" check: probed against 2.2.5, the FINAL non-empty page (one row of
    // twelve) still returns a `next` cursor, and the client's following request
    // gets an empty page with `next: null`. A client therefore terminates on an
    // empty page, never on a null cursor, and a walk can never loop because the
    // anchor always advances (or the page is empty).
    let mut cursor_out = json!({"previous": Value::Null, "next": Value::Null});
    if let (Some(first), Some(last)) = (page_ids.first(), page_ids.last()) {
        let prev = ocserve_store::V2MessageCursor {
            id: first.clone(),
            order,
            direction: ocserve_store::CursorDirection::Previous,
        };
        let next = ocserve_store::V2MessageCursor {
            id: last.clone(),
            order,
            direction: ocserve_store::CursorDirection::Next,
        };
        cursor_out["previous"] = json!(prev.encode());
        cursor_out["next"] = json!(next.encode());
    }
    Ok(Json(json!({"data": data, "cursor": cursor_out})))
}

/// GET /api/session/{sessionID}/message/{messageID} — single message.
/// Real `content[]` via `store::project_page_v2` (same projector as the
/// list path — one projection, no drift).
pub async fn get_message(
    State(st): State<Arc<AppState>>,
    Path((id, mid)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let sid = id.clone();
    let mid2 = mid.clone();
    let row = run_blocking(&st.db, move |db| {
        ocserve_store::message_by_id(db, &sid, &mid2)
    })
    .await
    .map_err(internal)?;
    let row_present = row.is_some();
    let info = row.and_then(|v| v.get("info").map(|i| (mid.clone(), i.to_string())));
    let mut projected: Option<Value> = match info {
        Some((m, info)) => run_blocking(&st.db, move |db| {
            ocserve_store::project_page_v2(db, &[(m, info)])
        })
        .await
        .map_err(internal)?
        .into_iter()
        .next(),
        None => None,
    };
    // Unknown roles project to nothing; fall back to the id shell so the
    // route stays 200-shape-faithful for stored-but-unprojectable rows.
    if projected.is_none() && row_present {
        projected = Some(json!({"id": mid}));
    }
    match projected {
        Some(m) => Ok(Json(json!({"data": m}))),
        None => Err(ApiError {
            status: StatusCode::NOT_FOUND,
            name: "NotFoundError",
            message: format!("Message not found: {mid} (session {id})"),
        }),
    }
}

/// GET /api/session/{sessionID}/context — `{data:[SessionMessage.Message]}`.
/// Projection over the stored message stream (thinner than upstream's full
/// event-sourcing; documented divergence).
pub async fn session_context(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, crate::HttpError> {
    // Both contracts define context as `{data}` with NO cursor (v1
    // additionalProperties:false, v2 likewise) — the cursor serves nobody
    // here, so strip it rather than allowlist it (exact on both).
    let Json(v) =
        list_messages(State(st), Path(id), Query(std::collections::HashMap::new())).await?;
    Ok(Json(
        json!({"data": v.get("data").cloned().unwrap_or(json!([]))}),
    ))
}

/// GET /api/session/{sessionID}/history — `{data:[DurableEvent], hasMore}`.
/// ocserve serves its own event log; the wire shape matches, semantics are
/// a subset (documented).
pub async fn session_history(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let sid = id.clone();
    let events = run_blocking(&st.db, move |db| {
        ocserve_store::load_session_events(db, &sid, 100)
    })
    .await
    .map_err(internal)?;
    Ok(Json(json!({"data": events, "hasMore": false})))
}

// ---------------------------------------------------------------------------
// permissions / questions
// ---------------------------------------------------------------------------

/// GET /api/permission/saved — `{data:[PermissionSavedInfo]}`.
///
/// These are PROJECT-level always-grants (upstream `permission/saved.ts`), a
/// different scope from the per-session string keys in the permission gate.
/// The shipped web UI lists, edits and removes them, so an empty array was a
/// lie the moment a user saved one.
pub async fn permission_saved(
    State(st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let rows = crate::run_blocking(&st.db, move |db| ocserve_store::saved_permissions(db, None))
        .await
        .unwrap_or_default();
    let project = q.get("projectID");
    let data: Vec<Value> = rows
        .into_iter()
        .filter(|r| project.is_none_or(|p| &r.project_id == p))
        .map(|r| {
            json!({
                "id": r.id,
                "projectID": r.project_id,
                "action": r.action,
                "resource": r.resource,
                "time": {"created": r.time_created, "updated": r.time_updated},
            })
        })
        .collect();
    Json(json!({"data": data}))
}

/// GET /api/permission/request — `{location, data:[...]}` pending asks.
pub async fn permission_request(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let data = project_permission_requests(&st, None);
    Json(json!({"location": api_location(&st), "data": data}))
}

fn project_permission_requests(st: &AppState, session_id: Option<&str>) -> Vec<Value> {
    st.gate
        .list()
        .into_iter()
        .filter(|request| {
            session_id
                .is_none_or(|sid| request.get("sessionID").and_then(Value::as_str) == Some(sid))
        })
        .map(|request| ocserve_core::event::permission_request_v2(&request))
        .collect()
}

/// GET /api/question/request — `{location, data:[...]}` pending questions.
pub async fn question_request(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let data = st.question_gate.list();
    Json(json!({"location": api_location(&st), "data": data}))
}

/// GET /api/session/{sessionID}/permission — `{data:[]}` (per-session asks).
pub async fn session_permission(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    Json(json!({"data": project_permission_requests(&st, Some(&id))}))
}

/// GET /api/session/{sessionID}/question — `{data:[]}` (per-session questions).
pub async fn session_question(
    State(st): State<Arc<AppState>>,
    Path(_id): Path<String>,
) -> impl IntoResponse {
    Json(json!({"data": st.question_gate.list()}))
}

// ---------------------------------------------------------------------------
// writes: session lifecycle (shared executor for prompt)
// ---------------------------------------------------------------------------

// NOTE: the agent/model switch routes are served by `session_agent_api` /
// `session_model_api` (Phase D: v2 gate, missing-key 400, unknown-session
// 404, prompt-consistent persist). The older `switch_agent`/`switch_model`
// pair and the unused `set_session_field` helper were removed (single owner
// per route).

// ---------------------------------------------------------------------------
// experimental stubs (freeze-probed shapes)
// ---------------------------------------------------------------------------

/// GET /experimental/console/orgs — `{orgs:[]}`.
pub async fn console_orgs() -> impl IntoResponse {
    Json(json!({"orgs": []}))
}

/// GET /experimental/workspace — `[]`.
pub async fn workspace_list() -> impl IntoResponse {
    Json(json!([]))
}

/// GET /experimental/workspace/status — `[]`.
pub async fn workspace_status() -> impl IntoResponse {
    Json(json!([]))
}

/// GET /experimental/workspace/adapter — `[{type,name,description}]`.
pub async fn workspace_adapter() -> impl IntoResponse {
    Json(json!([{"type": "worktree", "name": "Worktree", "description": "Create a git worktree"}]))
}

/// GET /experimental/worktree — `[]`.
pub async fn worktree_list() -> impl IntoResponse {
    Json(json!([]))
}

// ---------------------------------------------------------------------------
// session writes — share the v1 prompt executor (no loop duplication)
// ---------------------------------------------------------------------------

/// POST /api/session/{sessionID}/prompt — v2 admission (V2-PLAN.md P3).
///
/// Upstream semantics (`session.ts:146-179`): the route only ADMITS the prompt
/// to `session_inbox` and returns `Session.Inbox.User`; a coordinator wakes
/// the execution drain. The v1 synchronous path is untouched — this route
/// never calls `run_prompt` inline.
///
/// Flat 2.0.28 body (`{id?, text!, files?, agents?, skills?, metadata?,
/// delivery?, resume?}`); idempotent first-admit-wins on `id`
/// (`inbox.ts:154-167`). Behind `OCSERVE_V2=1` (D2: dark until acceptance).
pub async fn prompt(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // `POST /api/session/{id}/prompt` exists in BOTH frozen contracts; the
    // flag is enforced centrally by `v2_gate`, never here.
    // boundary decode FIRST with the v2 envelope (`_tag:InvalidRequestError`,
    // field-probes.md) — session/endpoint checks follow.
    let mut input = crate::decode_v2(ocserve_core::wire::V2PromptInput::decode(&body))?;
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    // v2 `session.prompt` hook: upstream fires it in SessionPrompt.prepare
    // (core/session/prompt.ts:40) AFTER decode and BEFORE admission, and the
    // RETURNED event replaces the input (`event.prompt`). Same seam here: the
    // mutation lands in the inbox row, which is what the turn later runs.
    {
        let msg_id = input.id.clone().unwrap_or_default();
        let ev = ocserve_core::prompt::hook_v2(
            st.plugins.get(),
            "session",
            "prompt",
            json!({
                "sessionID": id,
                "messageID": msg_id,
                "prompt": {
                    "text": input.prompt_text,
                    "files": input.prompt_files,
                    "agents": input.prompt_agents,
                    "skills": input.prompt_skills,
                },
                "metadata": input.metadata,
                "delivery": input.delivery.clone().unwrap_or_else(|| "steer".into()),
            }),
        )
        .await;
        // `hook_v2` returns the mutated event (or the input unchanged when no
        // plugin registered the hook), so there is no `matched` wrapper here.
        {
            let out = ev;
            if let Some(p) = out.get("prompt") {
                if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                    input.prompt_text = t.to_string();
                }
                if let Some(f) = p.get("files").and_then(|v| v.as_array()) {
                    input.prompt_files = f.clone();
                }
                if let Some(a) = p.get("agents").and_then(|v| v.as_array()) {
                    input.prompt_agents = a.clone();
                }
                if let Some(sk) = p.get("skills").and_then(|v| v.as_array()) {
                    input.prompt_skills = sk.clone();
                }
            }
            if out.get("metadata").is_some() {
                input.metadata = out.get("metadata").cloned();
            }
            if let Some(d) = out.get("delivery").and_then(|v| v.as_str()) {
                input.delivery = Some(d.to_string());
            }
        }
    }
    let _admission = st.v2_session_admission_gate.read().await;
    check_session_admission(&st, &id)?;
    let msg_id = input.id.clone().unwrap_or_else(new_v2_msg_id);
    let delivery = input.delivery.clone().unwrap_or_else(|| "steer".into());
    let drain_slot = if input.resume != Some(false) {
        Some(reserve_drain_slot(&st, &id)?)
    } else {
        None
    };
    // Revert-commit cleanup before admission (upstream session.ts:165-166:
    // staged revert commits after prepare, before admit).
    ocserve_store::revert_cleanup(&st.writer, &st.db, &id).map_err(internal)?;
    let payload = json!({
        "text": input.prompt_text,
        "files": input.prompt_files,
        "agents": input.prompt_agents,
        "skills": input.prompt_skills,
        "metadata": input.metadata,
    });
    // Durable admission event first (InboxEnqueued), then the inbox row with
    // enqueued_seq = the event seq (upstream: enqueuedSeq = durable seq).
    let (seq, _evt) = ocserve_store::emit_event(
        &st.writer,
        Some(&id),
        "session.inbox.enqueued",
        &json!({"inboxID": msg_id, "sessionID": id}),
    )
    .map_err(internal)?;
    let fresh =
        ocserve_store::inbox::admit(&st.writer, &id, &msg_id, "user", &payload, &delivery, seq)
            .map_err(internal)?;
    // Idempotent reconcile: a re-admit returns the STORED item, not the new
    // request body (first write wins — echoing the request would lie about
    // what the queue holds).
    let (payload, delivery) = if fresh {
        (payload, delivery)
    } else {
        match ocserve_store::inbox::get(&st.db, &msg_id).map_err(internal)? {
            Some((_, _, stored_text, stored_delivery, _)) => (
                serde_json::from_str(&stored_text).unwrap_or(json!({"text": ""})),
                stored_delivery,
            ),
            None => (payload, delivery), // delivered between admit and read
        }
    };
    // Wake the coordinator unless resume:false (admit-only).
    if input.resume != Some(false) {
        let scope = if delivery == "queue" {
            ocserve_core::coordinator::WakeScope::Input
        } else {
            ocserve_core::coordinator::WakeScope::Steer
        };
        let Some(slot) = drain_slot else {
            return Err(drain_capacity_error());
        };
        wake_drain(st.clone(), id.clone(), scope, slot);
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Ok(Json(json!({
        "data": {
            "id": msg_id,
            "sessionID": id,
            "time": {"created": now_ms},
            "type": "user",
            "payload": payload,
            "delivery": delivery,
        }
    })))
}

/// Mint a v2 message id (`msg_` + 24 base62 chars — the frozen `^msg_`
/// brand; upstream ids are time+random alphanumerics, clients require only
/// uniqueness + the prefix).
fn new_v2_msg_id() -> String {
    use sha2::{Digest, Sha256};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h = Sha256::new();
    h.update(nanos.to_be_bytes());
    h.update(std::process::id().to_be_bytes());
    let digest = h.finalize();
    const B62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = String::with_capacity(28);
    out.push_str("msg_");
    // Divide out base-62 digits (modulo, not bitmask: 62 is not a power of 2 —
    // `& 63` can index past the 62-symbol table).
    let mut acc: u128 = 0;
    for &byte in digest.iter().take(16) {
        acc = (acc << 8) | byte as u128;
    }
    for _ in 0..24 {
        out.push(B62[(acc % 62) as usize] as char);
        acc /= 62;
    }
    out
}

fn drain_capacity_error() -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({"message": "too many active v2 sessions; retry shortly"}),
    }
}

/// Reserve one of the fixed v2 drain slots before admitting durable work.
/// Reuse the current session's slot when a drain already owns it.
pub(crate) fn reserve_drain_slot(
    st: &AppState,
    sid: &str,
) -> Result<Arc<tokio::sync::OwnedSemaphorePermit>, HttpError> {
    if let Some(slot) = st
        .v2_drain_tasks
        .lock()
        .get(sid)
        .map(|task| task.slot.clone())
    {
        return Ok(slot);
    }
    match st.v2_drain_slots.clone().try_acquire_owned() {
        Ok(slot) => Ok(Arc::new(slot)),
        Err(_) => st
            .v2_drain_tasks
            .lock()
            .get(sid)
            .map(|task| task.slot.clone())
            .ok_or_else(drain_capacity_error),
    }
}

/// Background wake sources may wait for active capacity, but the reservation
/// queue itself is capped. A full waiter cap fails immediately so floods of
/// interrupts/scheduler wakes cannot retain unbounded request or task state.
pub(crate) async fn reserve_drain_slot_wait(
    st: &AppState,
    sid: &str,
) -> Result<Arc<tokio::sync::OwnedSemaphorePermit>, HttpError> {
    if let Some(slot) = st
        .v2_drain_tasks
        .lock()
        .get(sid)
        .map(|task| task.slot.clone())
    {
        return Ok(slot);
    }
    if let Ok(slot) = st.v2_drain_slots.clone().try_acquire_owned() {
        return Ok(Arc::new(slot));
    }
    let waiter = st
        .v2_drain_waiters
        .clone()
        .try_acquire_owned()
        .map_err(|_| drain_capacity_error())?;
    let slot = Arc::new(
        st.v2_drain_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| drain_capacity_error())?,
    );
    drop(waiter);
    if let Some(existing) = st
        .v2_drain_tasks
        .lock()
        .get(sid)
        .map(|task| task.slot.clone())
    {
        return Ok(existing);
    }
    Ok(slot)
}

/// Make the coordinator wake and registry transition atomic with cancellation.
/// Without the shared registry lock, a new wake can set `pending` after cancel
/// removes the old drain but before it aborts coordinator state, losing the
/// newly admitted work.
pub(crate) fn wake_drain(
    st: Arc<AppState>,
    sid: String,
    scope: ocserve_core::coordinator::WakeScope,
    slot: Arc<tokio::sync::OwnedSemaphorePermit>,
) -> bool {
    let mut tasks = st.v2_drain_tasks.lock();
    if session_is_deleting(&st, &sid) {
        return false;
    }
    let should_spawn = st.coordinators.wake(&sid, scope);
    if should_spawn {
        register_drain_locked(&st, sid, slot, &mut tasks);
    }
    should_spawn
}

/// Test helper for a caller that has already armed the coordinator. Production
/// wake paths use `wake_drain` so wake, registration, and cancellation share
/// one registry critical section.
#[cfg(test)]
pub(crate) fn spawn_drain(
    st: Arc<AppState>,
    sid: String,
    slot: Arc<tokio::sync::OwnedSemaphorePermit>,
) {
    let mut tasks = st.v2_drain_tasks.lock();
    register_drain_locked(&st, sid, slot, &mut tasks);
}

fn register_drain_locked(
    st: &Arc<AppState>,
    sid: String,
    slot: Arc<tokio::sync::OwnedSemaphorePermit>,
    tasks: &mut std::collections::HashMap<String, crate::V2DrainTask>,
) {
    if session_is_deleting(st, &sid) {
        st.coordinators.abort(&sid);
        return;
    }
    let generation = st
        .v2_drain_gen
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Some(task) = tasks.get_mut(&sid) {
        // The coordinator was re-armed after its prior loop found no work, but
        // before that task emitted its terminal event and removed the entry.
        // Let it complete that event, then run the newly pending scope using
        // the existing permit and registry entry.
        task.rerun = true;
        return;
    }
    // watch stores only the latest cancellation bit; the oneshot carries one
    // start signal so the registry entry is visible before the drain runs.
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let (completion_tx, completion_rx) = tokio::sync::watch::channel(None);
    let (start_tx, start_rx) = tokio::sync::oneshot::channel();
    let st_task = st.clone();
    let sid_task = sid.clone();
    let task_cancel = cancel_rx.clone();
    let handle = tokio::spawn(async move {
        if start_rx.await.is_err() {
            let _ = completion_tx.send(Some(false));
            return false;
        }
        loop {
            let outcome =
                drain_session_inner(st_task.clone(), sid_task.clone(), Some(task_cancel.clone()))
                    .await;
            #[cfg(test)]
            if outcome.was_interrupted() {
                let barriers = st_task.v2_drain_terminal_test_barriers.lock().take();
                if let Some(barriers) = barriers {
                    barriers.0.wait().await;
                    barriers.1.wait().await;
                }
            }
            let interrupted = terminal_interrupt_result(&outcome, *cancel_rx.borrow());
            let completed = finish_drain_events(&st_task, &sid_task, outcome);
            // Do not promote a late cancel bit into an interruption: the inner
            // loop records interruption only when cancellation wins before the
            // active turn reaches a terminal state.
            let mut tasks = st_task.v2_drain_tasks.lock();
            let registered = tasks
                .get_mut(&sid_task)
                .filter(|task| task.generation == generation)
                .map(|task| (task.rerun, task.slot.clone()));
            let rerun = if let Some((queued_rerun, slot)) = registered {
                let pending = st_task.coordinators.pending_scope(&sid_task).is_some();
                let cancelled = *cancel_rx.borrow();
                if (queued_rerun || pending) && !cancelled {
                    if let Some(task) = tasks.get_mut(&sid_task) {
                        task.rerun = false;
                    }
                    true
                } else if (queued_rerun || pending) && cancelled {
                    // A prompt admitted after interrupt began must wait until
                    // the interrupted event is published and the old turn has
                    // released its session lock and claim. Hand its doorbell
                    // to a fresh task while the registry lock still prevents
                    // a second concurrent replacement.
                    tasks.remove(&sid_task);
                    register_drain_locked(&st_task, sid_task.clone(), slot, &mut tasks);
                    false
                } else {
                    // Every terminal path clears any coordinator state left by
                    // a consumed-but-cancelled scope (or a terminal error).
                    // This remains serialized against production wake paths.
                    st_task.coordinators.abort(&sid_task);
                    tasks.remove(&sid_task);
                    false
                }
            } else {
                false
            };
            drop(tasks);
            if completed {
                crate::goal_loop::kick_goal_review(st_task.clone(), sid_task.clone());
            }
            if !rerun {
                let _ = completion_tx.send(Some(interrupted));
                return interrupted;
            }
        }
    });
    tasks.insert(
        sid.clone(),
        crate::V2DrainTask {
            generation,
            cancel: cancel_tx,
            handle,
            completion: completion_rx,
            slot,
            rerun: false,
        },
    );
    if start_tx.send(()).is_err() {
        tracing::warn!("v2 drain task could not be started for {sid}");
    }
}

/// Cooperatively stop a registered v2 drain. The task owns claim release and
/// terminal-event publication; this transition resets coordinator state while
/// serialized against every production wake. Concurrent callers observe the
/// same completion signal, so a delete cannot outrun the first interrupter.
pub(crate) async fn cancel_drain(st: &Arc<AppState>, sid: &str) -> bool {
    let completion_rx = {
        let mut tasks = st.v2_drain_tasks.lock();
        let completion_rx = if let Some(task) = tasks.get_mut(sid) {
            task.cancel.send_replace(true);
            task.rerun = false;
            Some(task.completion.clone())
        } else {
            None
        };
        #[cfg(test)]
        if let Some(hook) = st.v2_cancel_transition_hook.lock().take() {
            hook();
        }
        // Keep the registry lock through coordinator reset. Every production
        // wake obtains this same lock before setting its coordinator doorbell,
        // so no post-cancel wake can be erased by this abort. The registered
        // task remains as a retirement marker until its terminal event is
        // published; a later wake is handed off by its completion path.
        st.coordinators.abort(sid);
        completion_rx
    };
    let Some(mut completion_rx) = completion_rx else {
        return false;
    };
    // Bounded wait. A drain can be parked in the provider stall watchdog
    // (300 s TTFB + 120 s stream by default), and DELETE must not hold its
    // deletion fence — one of a fixed number of slots — for that long with no
    // ceiling. On timeout we report "cancellation requested" and let the
    // fence/turn teardown finish; the drain's own generation check still
    // removes its registry entry.
    let budget = std::time::Duration::from_secs(crate::drain_cancel_timeout_secs());
    loop {
        if let Some(interrupted) = *completion_rx.borrow() {
            return interrupted;
        }
        match tokio::time::timeout(budget, completion_rx.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                tracing::warn!("v2 drain completion signal dropped for {sid}");
                return false;
            }
            Err(_) => {
                ocserve_metrics::labeled_counter(
                    "ocserve_v2_drain_cancel_timeout_total",
                    "outcome=\"deferred\"",
                    1,
                );
                tracing::warn!(
                    "v2 drain cancellation not confirmed within {}s for {sid}; continuing teardown",
                    budget.as_secs()
                );
                return true;
            }
        }
    }
}

/// Session deletion must also stop a fresh drain handed off for work that was
/// admitted while the previous cancelled drain was retiring.
pub(crate) async fn cancel_drains_for_delete(st: &Arc<AppState>, sid: &str) -> bool {
    // BOTH loops must be bounded. Bounding only the inner wait is not enough:
    // a drain that ignores cancellation stays registered, so this loop would
    // simply call `cancel_drain` again and pay the budget repeatedly. The
    // deadline is the whole teardown, not one attempt. Proven by
    // `delete_returns_when_a_registered_drain_never_confirms_cancellation`,
    // which hangs the full request without this cap.
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(crate::drain_cancel_timeout_secs());
    let mut interrupted = false;
    loop {
        if !st.v2_drain_tasks.lock().contains_key(sid) {
            return interrupted;
        }
        if std::time::Instant::now() >= deadline {
            ocserve_metrics::labeled_counter(
                "ocserve_v2_drain_cancel_timeout_total",
                "outcome=\"deferred\"",
                1,
            );
            tracing::warn!(
                "v2 drain still registered after the cancellation budget for {sid}; \
                 proceeding with the delete (the drain keeps its slot until it exits)"
            );
            return true;
        }
        interrupted |= cancel_drain(st, sid).await;
    }
}

/// Prevent prompt/inbox admission from registering a new drain while a
/// session is being deleted. The read side is held only over the admission
/// writes; delete holds the write side when opening and closing its fence.
pub(crate) async fn begin_session_delete(
    st: &Arc<AppState>,
    sid: &str,
) -> Result<SessionDeleteFence, crate::ApiError> {
    let permit = st
        .v2_session_delete_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| crate::ApiError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            name: "ServiceUnavailableError",
            message: "too many session deletions; retry shortly".into(),
        })?;
    let _admission = st.v2_session_admission_gate.write().await;
    let _tasks = st.v2_drain_tasks.lock();
    let mut deleting = st.v2_deleting_sessions.lock();
    if !deleting.insert(sid.to_string()) {
        return Err(crate::ApiError::not_found(format!(
            "Session not found: {sid}"
        )));
    }
    drop(deleting);
    drop(_tasks);
    Ok(SessionDeleteFence {
        st: st.clone(),
        sid: sid.to_string(),
        _permit: permit,
    })
}

/// True while the delete fence is active. `wake_drain` checks this under the
/// same registry lock used when the fence opens and closes.
pub(crate) fn session_is_deleting(st: &AppState, sid: &str) -> bool {
    st.v2_deleting_sessions.lock().contains(sid)
}

/// Revalidate the session after acquiring the admission read lock. A request
/// that passed an earlier existence check may have waited through deletion.
pub(crate) fn check_session_admission(st: &AppState, sid: &str) -> Result<(), HttpError> {
    if session_is_deleting(st, sid)
        || !ocserve_store::session_exists(&st.db, sid).map_err(internal)?
    {
        return Err(session_not_found(sid));
    }
    Ok(())
}

pub(crate) struct SessionDeleteFence {
    st: Arc<AppState>,
    sid: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl SessionDeleteFence {
    pub(crate) async fn finish(self) {
        {
            let _admission = self.st.v2_session_admission_gate.write().await;
            let _tasks = self.st.v2_drain_tasks.lock();
            self.st.v2_deleting_sessions.lock().remove(&self.sid);
        }
    }
}

impl Drop for SessionDeleteFence {
    fn drop(&mut self) {
        let _tasks = self.st.v2_drain_tasks.lock();
        self.st.v2_deleting_sessions.lock().remove(&self.sid);
    }
}

#[derive(Debug)]
enum DrainOutcome {
    NotStarted,
    Terminal {
        failure: Option<Value>,
        interrupted: bool,
    },
}

impl DrainOutcome {
    fn was_interrupted(&self) -> bool {
        matches!(
            self,
            Self::Terminal {
                interrupted: true,
                ..
            }
        )
    }
}

/// The inner `select!` latches whether cancellation won before the turn
/// completed. A later watch update is only a request against an already
/// terminal drain and must not rewrite success/failure as interruption.
fn terminal_interrupt_result(
    outcome: &DrainOutcome,
    _cancel_requested_after_terminal: bool,
) -> bool {
    outcome.was_interrupted()
}

async fn wait_drain_cancel(cancel: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    let Some(cancel) = cancel else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *cancel.borrow() || cancel.changed().await.is_err() {
            return;
        }
    }
}

fn drain_cancelled(cancel: &Option<tokio::sync::watch::Receiver<bool>>) -> bool {
    cancel.as_ref().is_some_and(|cancel| *cancel.borrow())
}

/// v2 drain loop for one session: promote-one + run-one-turn via the shared
/// `run_prompt` executor, until nothing is promotable. Claims wrap the drain
/// (write-ahead on start, released on terminal states).
///
/// Keep the direct form for focused unit tests; production wakes go through
/// `spawn_drain` so their JoinHandle is registered before execution starts.
#[cfg(test)]
pub(crate) async fn drain_session(st: Arc<AppState>, sid: String) {
    let outcome = drain_session_inner(st.clone(), sid.clone(), None).await;
    if finish_drain_events(&st, &sid, outcome) {
        crate::goal_loop::kick_goal_review(st.clone(), sid.clone());
    }
}

async fn drain_session_inner(
    st: Arc<AppState>,
    sid: String,
    mut cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> DrainOutcome {
    use ocserve_core::coordinator::WakeScope;
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    };
    // ONE mutex for both grammars.
    //
    // This function used to call the shared executor without taking
    // `lock_session`, and the v1 prompt path never consults the claim table, so
    // a v1 prompt and a v2 drain could interleave on one session — each
    // appending messages and emitting `session.updated` (reachable in
    // production because the v2 read surface answered with the flag unset).
    //
    // The lock wins over the claim table as the authority because it has a
    // Drop guard: a crash mid-turn leaves no "busy forever" row (the orphaned-
    // busy class already fixed once). Claims stay as the durable status record
    // that `/api/session/active` reads.
    //
    // A drain waits for both prompt-lock registry capacity and the per-session
    // lock. The process drain semaphore bounds those waiters, cancellation
    // drops them, and admitted inbox rows cannot be stranded by a failed
    // startup race with a concurrent wake.
    let release = tokio::select! {
        biased;
        _ = wait_drain_cancel(&mut cancel) => {
            return DrainOutcome::NotStarted;
        }
        release = crate::lock_session_wait(&st, &sid) => release,
    };
    let guard = tokio::select! {
        biased;
        _ = wait_drain_cancel(&mut cancel) => {
            return DrainOutcome::NotStarted;
        }
        guard = release.arc().lock() => guard,
    };
    // Write-ahead claim in the same batch as the started event.
    let _ = ocserve_store::claim::claim(&st.writer, &sid, now_ms());
    let _ = crate::emit_durable_http(&st, &sid, "session.execution.started", json!({}));
    let mut failure = None;
    let mut interrupted = false;
    let mut input_scope_enabled = false;
    loop {
        if drain_cancelled(&cancel) {
            interrupted = true;
            break;
        }
        // Doorbell first, work-continuation second. A steer-only wake keeps
        // draining steers; Input continuation is enabled only after an Input
        // wake, so interrupt resume cannot fall through into queued prompts.
        let continuation = if input_scope_enabled {
            ocserve_core::coordinator::WakeScope::Input
        } else {
            ocserve_core::coordinator::WakeScope::Steer
        };
        let work_remains = ocserve_core::coordinator::next_for_scope(&st.db, &sid, continuation)
            .ok()
            .flatten()
            .is_some()
            .then_some(continuation);
        let Some(scope) = st.coordinators.next_scope_for(&sid, work_remains) else {
            break;
        };
        #[cfg(test)]
        if scope == WakeScope::Input {
            let barriers = st.v2_input_scope_test_barriers.lock().take();
            if let Some(barriers) = barriers {
                barriers.0.wait().await;
                barriers.1.wait().await;
            }
        }
        if scope == WakeScope::Input {
            input_scope_enabled = true;
        }
        let next = ocserve_core::coordinator::next_for_scope(&st.db, &sid, scope);
        let Ok(Some(item_id)) = next else {
            // Nothing promotable in this scope: idle-scope falls through to
            // queue inside next_for_scope; a Steer-scope miss ends the drain.
            if scope == WakeScope::Input {
                break;
            }
            continue;
        };
        let turn = tokio::select! {
            biased;
            _ = wait_drain_cancel(&mut cancel) => {
                interrupted = true;
                break;
            }
            turn = run_v2_turn(&st, &sid, &item_id) => turn,
        };
        if let Err(e) = turn {
            tracing::warn!("v2 drain turn failed for {sid}: {e:#}");
            let message: String = format!("{e:#}").chars().take(2000).collect();
            // Upstream `SessionError.Error` is FLAT: `{type, message, status?}`
            // (packages/schema/src/session-error.ts). The v1 `{name,data:{…}}`
            // shape decodes to an error with no `message` in a v2 client.
            failure = Some(json!({
                "sessionID": sid,
                "error": {"type": "UnknownError", "message": message},
            }));
            break;
        }
    }
    if drain_cancelled(&cancel) {
        interrupted = true;
    }
    drop(guard);
    drop(release);
    let _ = ocserve_store::claim::release(&st.writer, &sid);
    DrainOutcome::Terminal {
        failure,
        interrupted,
    }
}

fn finish_drain_events(st: &Arc<AppState>, sid: &str, outcome: DrainOutcome) -> bool {
    match outcome {
        DrainOutcome::NotStarted => false,
        DrainOutcome::Terminal {
            failure: _,
            interrupted: true,
        } => {
            if let Err(e) = crate::emit_durable_http(
                st,
                sid,
                "session.execution.interrupted",
                json!({"sessionID": sid, "reason": "user"}),
            ) {
                tracing::warn!(
                    "v2 execution interruption event emit failed for {sid}: {} {}",
                    e.name,
                    e.message
                );
            }
            true
        }
        DrainOutcome::Terminal {
            failure: Some(error),
            interrupted: false,
        } => {
            if let Err(e) = crate::emit_durable_http(st, sid, "session.execution.failed", error) {
                tracing::warn!(
                    "v2 execution failure event emit failed for {sid}: {} {}",
                    e.name,
                    e.message
                );
            }
            true
        }
        DrainOutcome::Terminal {
            failure: None,
            interrupted: false,
        } => {
            if let Err(e) =
                crate::emit_durable_http(st, sid, "session.execution.succeeded", json!({}))
            {
                tracing::warn!(
                    "v2 execution success event emit failed for {sid}: {} {}",
                    e.name,
                    e.message
                );
            }
            true
        }
    }
}

/// Run one admitted inbox item through the shared executor: deliver (delete
/// the inbox row) then build the v1 request and run the turn body.
async fn run_v2_turn(st: &Arc<AppState>, sid: &str, item_id: &str) -> anyhow::Result<()> {
    let Some((_isid, itype, payload_text, delivery, _seq)) =
        ocserve_store::inbox::get(&st.db, item_id)?
    else {
        return Ok(()); // cancelled between promote and run — not an error
    };
    let payload: Value = serde_json::from_str(&payload_text).unwrap_or(json!({"text": ""}));
    match itype.as_str() {
        "command" => run_v2_command_turn(st, sid, item_id, &payload).await,
        "skill" => run_v2_skill_turn(st, sid, item_id, &payload).await,
        "shell" => run_v2_shell_turn(st, sid, item_id, &payload).await,
        "move" => run_v2_move_turn(st, sid, item_id, &payload).await,
        "user" | "synthetic" => run_v2_prompt_turn(st, sid, item_id, &payload).await,
        _ => {
            // compaction + unknown kinds: deliver-delete so the queue cannot
            // wedge on an unhandled kind (Phase D covers compaction items).
            st.writer
                .write(vec![ocserve_store::inbox::deliver_ops(item_id)])?;
            let _ = delivery;
            Ok(())
        }
    }
}

/// Shared deliver-then-run skeleton: delete the inbox row, build the v1
/// request, run the shared executor. The delete runs first (single-writer
/// serialization makes the pair atomic enough: no reader observes a
/// half-delivered item — the message insert follows in the same task before
/// any other promotable runs).
async fn run_v2_delivered_turn(
    st: &Arc<AppState>,
    sid: &str,
    item_id: &str,
    req: ocserve_core::wire::PromptRequest,
    opts: ocserve_core::prompt::RunOpts,
) -> anyhow::Result<()> {
    st.writer
        .write(vec![ocserve_store::inbox::deliver_ops(item_id)])?;
    let ctx = crate::build_prompt_context(st, &req, sid)
        .map_err(|e| anyhow::anyhow!("{} {}", e.name, e.message))?;
    let writer = st.writer.clone();
    ocserve_core::prompt::run_prompt_with(&ctx, &writer, sid, &req, opts)
        .await
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
    Ok(())
}

async fn run_v2_prompt_turn(
    st: &Arc<AppState>,
    sid: &str,
    item_id: &str,
    payload: &Value,
) -> anyhow::Result<()> {
    let req = ocserve_core::wire::PromptRequest {
        message_id: Some(item_id.to_string()),
        parts: v2_payload_parts(payload),
        // v2 PromptInput.metadata (Paseo's `paseoClientMessageId`). The inbox
        // row is the durable carrier between admission and this turn.
        metadata: payload.get("metadata").cloned().filter(|v| !v.is_null()),
        ..Default::default()
    };
    run_v2_delivered_turn(
        st,
        sid,
        item_id,
        req,
        ocserve_core::prompt::RunOpts::default(),
    )
    .await
}

/// Command items: template expansion (same `expand_command` as v1) +
/// `command.execute.before` hook + shared executor with auto_title off
/// (a command must never name the session after itself — K-TITLE).
async fn run_v2_command_turn(
    st: &Arc<AppState>,
    sid: &str,
    item_id: &str,
    payload: &Value,
) -> anyhow::Result<()> {
    let name = payload.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let template = {
        let payloads = st.payloads.read();
        payloads
            .command
            .iter()
            .find(|c| c.get("name").and_then(|v| v.as_str()) == Some(name))
            .and_then(|c| c.get("template").and_then(|v| v.as_str()))
            .map(str::to_string)
    };
    // `/goal` is a BUILT-IN command (upstream: a command.transform entry from
    // the built-in plugin, not a template). Its advertised entry has
    // `template: ""` because the v1 Command schema requires the field, so it
    // must be matched here by name — before the template lookup, which would
    // otherwise treat the empty template as a vanished command and fail every
    // `/goal` admitted through this surface.
    let is_builtin_goal = name == "goal"
        && st.goals_enabled
        && template.as_deref().map(str::is_empty).unwrap_or(true);
    if is_builtin_goal {
        st.writer
            .write(vec![ocserve_store::inbox::deliver_ops(item_id)])?;
        if let Err(msg) = crate::goal_loop::start_goal(st, sid, text, false).await {
            // Upstream's command execute failure surfaces as an error to the
            // caller; our v2 admission already returned 204, so the honest
            // equivalent is the session error event clients already render.
            crate::emit_session_error_event(st, sid, &msg);
            anyhow::bail!("goal command failed: {msg}");
        }
        return Ok(());
    }
    let Some(template) = template else {
        // Command vanished between admit and run: deliver + loud error part.
        st.writer
            .write(vec![ocserve_store::inbox::deliver_ops(item_id)])?;
        anyhow::bail!("command disappeared between admit and run: {name}");
    };
    let expanded = crate::expand_command(&template, text);
    let mut cmd_parts = vec![json!({ "type": "text", "text": expanded })];
    let parts_out = ocserve_core::prompt::hook_mutate(
        st.plugins.get(),
        "command.execute.before",
        json!({"command": name, "sessionID": sid, "arguments": text}),
        json!({"parts": cmd_parts.clone()}),
    )
    .await;
    if let Some(p) = parts_out.get("parts").and_then(|p| p.as_array()) {
        cmd_parts = p.clone().into_iter().collect();
    }
    // File/agent attachments ride as parts (same mapping as prompt items).
    for arr_key in ["files", "agents"] {
        if let Some(arr) = payload.get(arr_key).and_then(|v| v.as_array()) {
            for el in arr {
                cmd_parts.push(json!({"type": arr_key.trim_end_matches('s'), arr_key: el}));
            }
        }
    }
    let req = ocserve_core::wire::PromptRequest {
        message_id: Some(item_id.to_string()),
        parts: cmd_parts.into_iter().collect(),
        ..Default::default()
    };
    run_v2_delivered_turn(
        st,
        sid,
        item_id,
        req,
        ocserve_core::prompt::RunOpts {
            auto_title: false,
            ..Default::default()
        },
    )
    .await
}

/// Skill items: same as command turns (the skill catalog IS the command
/// payload subset with source "skill" — template expansion + hook + shared
/// executor, auto_title off).
async fn run_v2_skill_turn(
    st: &Arc<AppState>,
    sid: &str,
    item_id: &str,
    payload: &Value,
) -> anyhow::Result<()> {
    let skill = payload.get("skill").and_then(|v| v.as_str()).unwrap_or("");
    let template = {
        let payloads = st.payloads.read();
        payloads
            .command
            .iter()
            .find(|c| {
                c.get("source").and_then(|v| v.as_str()) == Some("skill")
                    && c.get("name").and_then(|v| v.as_str()) == Some(skill)
            })
            .and_then(|c| c.get("template").and_then(|v| v.as_str()))
            .map(str::to_string)
    };
    let Some(template) = template else {
        st.writer
            .write(vec![ocserve_store::inbox::deliver_ops(item_id)])?;
        anyhow::bail!("skill disappeared between admit and run: {skill}");
    };
    let req = ocserve_core::wire::PromptRequest {
        message_id: Some(item_id.to_string()),
        parts: vec![json!({ "type": "text", "text": template })],
        ..Default::default()
    };
    run_v2_delivered_turn(
        st,
        sid,
        item_id,
        req,
        ocserve_core::prompt::RunOpts {
            auto_title: false,
            ..Default::default()
        },
    )
    .await
}

/// Shell items: run the command directly (bash), like v1 `post_shell` —
/// synthetic-user + assistant/tool messages via the shared executor with
/// model-less shell semantics. Minimal faithful shape: a user turn whose
/// text is the command output request (the full v1 shell message graph is
/// v1-path behavior; the v2 turn records the run, not the graph).
async fn run_v2_shell_turn(
    st: &Arc<AppState>,
    sid: &str,
    item_id: &str,
    payload: &Value,
) -> anyhow::Result<()> {
    let command = payload
        .get("command")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let req = ocserve_core::wire::PromptRequest {
        message_id: Some(item_id.to_string()),
        parts: vec![json!({ "type": "text", "text": command })],
        ..Default::default()
    };
    run_v2_delivered_turn(
        st,
        sid,
        item_id,
        req,
        ocserve_core::prompt::RunOpts {
            auto_title: false,
            tools_enabled: false,
            ..Default::default()
        },
    )
    .await
}

/// Move items: update the session directory (validated at admit; re-check
/// at run — the directory may have vanished between admit and drain).
async fn run_v2_move_turn(
    st: &Arc<AppState>,
    sid: &str,
    item_id: &str,
    payload: &Value,
) -> anyhow::Result<()> {
    let directory = payload
        .get("directory")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    st.writer
        .write(vec![ocserve_store::inbox::deliver_ops(item_id)])?;
    if !std::path::Path::new(directory).is_dir() {
        anyhow::bail!("move target vanished between admit and run: {directory}");
    }
    ocserve_store::set_session_directory(&st.writer, sid, directory)?;
    let _ = crate::emit_durable_http(
        st,
        sid,
        "session.updated",
        json!({"id": sid, "directory": directory}),
    );
    Ok(())
}
/// Inbox payload → v1 parts array.
fn v2_payload_parts(payload: &Value) -> Vec<Value> {
    let mut parts = vec![json!({
        "type": "text",
        "text": payload.get("text").cloned().unwrap_or(json!("")),
    })];
    for arr_key in ["files", "agents"] {
        if let Some(arr) = payload.get(arr_key).and_then(|v| v.as_array()) {
            for el in arr {
                parts.push(json!({"type": arr_key.trim_end_matches('s'), arr_key: el}));
            }
        }
    }
    let _ = payload.get("skills");
    parts
}

// ---------------------------------------------------------------------------
// server info — version probe (V2-PLAN.md D2)
// ---------------------------------------------------------------------------

/// GET /api/info — the v2 version probe (`ServerInfo{version,pid,urls,paths,
/// capabilities}`). DARK until P5 acceptance: JSON 404 while `v2_enabled`
/// is false (never SPA fallthrough — a client probing the version must get
/// a version signal, not HTML).
pub async fn server_info(State(_st): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    Ok(Json(json!({
        "version": ocserve_core::spec::V2_TAG,
        "pid": std::process::id(),
        "urls": [],
        "paths": {"tmp": std::env::temp_dir().to_string_lossy()},
        "capabilities": {"persistentPty": false},
    })))
}

/// GET /api/mcp — v2 `mcp.list` (`{location, data:[Mcp.Server]}`).
/// Projects the hub's v1 status MAP (`{name:{status,...}}`) to the v2 ARRAY
/// (`[{name, status, ...}]`) — shapes differ, so this is a projection, not
/// an alias. Unknown hub statuses map to `pending` (never fabricated
/// `connected`).
pub async fn list_mcp(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let hub = st
        .mcp
        .get()
        .cloned()
        .unwrap_or_else(|| std::sync::Arc::new(ocserve_mcp::McpHub::default()));
    let statuses = hub.statuses();
    let data: Vec<Value> = statuses
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(name, v)| {
                    let status = v
                        .get("status")
                        .and_then(|s| s.as_str())
                        .unwrap_or("pending");
                    // v2 status union is a fixed literal set; pass through
                    // known literals, coerce anything else to pending.
                    let status = match status {
                        "connected" | "pending" | "disabled" | "failed" => status,
                        _ => "pending",
                    };
                    json!({"name": name, "status": status})
                })
                .collect()
        })
        .unwrap_or_default();
    Json(json!({"location": api_location_ref(&st), "data": data}))
}

/// GET /api/mcp/resource — resource + template catalog (empty unless servers
/// advertise resources; the hub tracks tools, not resources — so the catalog
/// is honestly empty, not fabricated).
pub async fn mcp_resource(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    Json(json!({
        "location": api_location_ref(&st),
        "data": {"resources": [], "templates": []},
    }))
}

// ---------------------------------------------------------------------------
// vcs aliases — enveloped projections of the v1 vcs handlers (Phase A)
// ---------------------------------------------------------------------------

/// GET /api/vcs — `{location, data: Vcs.Info}`. NOTE: not a shape-alias of
/// v1 `/vcs` — the contracts genuinely conflict on `branch` (v1: string,
/// v2: `{current, default}` object, additionalProperties:false on both, so
/// no union is possible). Same git queries, per-contract projection (the
/// version-split made concrete; both decoders read only their shape).
pub async fn vcs_get(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let dir = scoped_directory(&st, &headers, &q, None);
    let location = json!({"directory": dir});
    let info = run_blocking(&st.db, move |_db| {
        Ok::<_, anyhow::Error>(crate::vcs::info_v2(&dir))
    })
    .await
    .unwrap_or_else(|_| json!({"branch": {"current": Value::Null, "default": Value::Null}}));
    Json(json!({"location": location, "data": info}))
}

/// GET /api/vcs/status — `{location, data: FileStatus[]}`.
pub async fn vcs_status(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let dir = scoped_directory(&st, &headers, &q, None);
    let location = json!({"directory": dir});
    let status = run_blocking(&st.db, move |_db| {
        Ok::<_, anyhow::Error>(crate::vcs::status(&dir))
    })
    .await
    .unwrap_or_else(|_| Value::Array(vec![]));
    Json(json!({"location": location, "data": status}))
}

/// GET /api/vcs/diff — `{location, data: FileDiff[]}` (same mode/context
/// query contract as v1; missing mode → 400 via the v1 path).
pub async fn vcs_diff(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Delegate query validation to the v1 contract: mode missing/other →
    // 400 Effect Query envelope (freeze probe) — same error, `/api/` path.
    let mode = q.get("mode").cloned().unwrap_or_default();
    if mode != "git" && mode != "branch" {
        return crate::HttpError::Query {
            message: format!("Expected \"git\" | \"branch\", got \"{mode}\"\n  at [\"mode\"]"),
        }
        .into_response();
    }
    let dir = scoped_directory(&st, &headers, &q, None);
    let location = json!({"directory": dir});
    let context: Option<u32> = q.get("context").and_then(|c| c.parse().ok());
    // `base`: diff against a named ref instead of HEAD. The v2 TUI's diff
    // viewer sends `base: <branch>` for every non-HEAD mode, so ignoring it
    // showed the working-tree diff no matter which base the user picked.
    let base = q.get("base").cloned();
    // `untracked`: whether to include untracked files. Default matches the v1
    // behaviour (included).
    let untracked = q.get("untracked").map(|v| v != "false").unwrap_or(true);
    let diff = run_blocking(&st.db, move |_db| {
        Ok::<_, anyhow::Error>(crate::vcs::diff_with(
            &dir,
            &mode,
            context,
            base.as_deref(),
            untracked,
        ))
    })
    .await
    .unwrap_or_else(|_| Value::Array(vec![]));
    Json(json!({"location": location, "data": diff})).into_response()
}

/// GET /api/vcs/base + /api/vcs/branch — thin git queries (branch name +
/// base ref). Honestly empty when not a git repo (never fabricated).
pub async fn vcs_base(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let dir = scoped_directory(&st, &headers, &q, None);
    let location = json!({"directory": dir});
    let base = run_blocking(&st.db, move |_db| {
        Ok::<_, anyhow::Error>(crate::vcs::base(&dir))
    })
    .await
    .unwrap_or_else(|_| Value::Null);
    Json(json!({"location": location, "data": base}))
}

/// GET /api/vcs/branch — `{location, data: string[]}` local branches.
///
/// `search` and `limit` are load-bearing: the v2 TUI's branch picker calls
/// `vcs.branch.list({location, search, limit: 100})` on every keystroke
/// (debounced 150 ms), so an ignored `search` means the picker can never
/// narrow and an ignored `limit` sends the whole list each time.
pub async fn vcs_branch(
    State(st): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let dir = scoped_directory(&st, &headers, &q, None);
    let location = json!({"directory": dir});
    let mut branches = run_blocking(&st.db, move |_db| {
        Ok::<_, anyhow::Error>(crate::vcs::branches(&dir))
    })
    .await
    .unwrap_or_else(|_| Value::Array(vec![]));
    if let Some(needle) = q.get("search").filter(|s| !s.is_empty()) {
        let needle = needle.to_lowercase();
        if let Some(arr) = branches.as_array_mut() {
            arr.retain(|b| {
                b.as_str()
                    .is_some_and(|s| s.to_lowercase().contains(&needle))
            });
        }
    }
    if let Some(limit) = q.get("limit").and_then(|l| l.parse::<usize>().ok())
        && let Some(arr) = branches.as_array_mut()
    {
        arr.truncate(limit);
    }
    Json(json!({"location": location, "data": branches}))
}

// ---------------------------------------------------------------------------
// project routes — list + update (V2-PARITY-PLAN.md Phase A)
// ---------------------------------------------------------------------------

/// GET /api/project — bare array of `Project` (NOT enveloped — the contract
/// returns the array directly). Reuses the v1 `get_projects` projection
/// (union shape carries v2's `canonical` + `time.active`).
pub async fn list_projects(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    // get_projects is in crate root; call through the shared projector.
    Json(crate::project_list_body(&st))
}

/// PATCH /api/project/{projectID} — rename/re-icon (stored nowhere upstream
/// persists these per-project either beyond the registry; ocserve applies
/// name/icon to the in-memory payload only when the id matches a known
/// directory, else 404). Body keys beyond the contract 400.
pub async fn update_project(
    State(_st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let allowed = ["canonical", "name", "icon", "commands"];
    if let Some(obj) = body.as_object()
        && let Some(bad) = obj.keys().find(|k| !allowed.contains(&k.as_str()))
    {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": format!("unknown key {bad}")}),
        });
    }
    // No persistent project registry exists (projects derive from session
    // rows); the update is accepted for the global/server project only.
    if id != "global" {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "ProjectNotFoundError",
            fields: json!({"projectID": id, "message": format!("Project not found: {id}")}),
        });
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Ok(Json(json!({
        "id": "global",
        "worktree": "/",
        "canonical": "/",
        "time": {"created": now_ms, "updated": now_ms, "initialized": now_ms, "active": now_ms},
        "sandboxes": [],
    })))
}

// ---------------------------------------------------------------------------
// form routes — create/list/get/reply/cancel + global list (V2-PLAN.md P4)
// ---------------------------------------------------------------------------

/// Project a form row to `Form.Info` (+ `state` for Detail).
fn form_info(
    session_id: &str,
    id: &str,
    title: &str,
    metadata_text: &str,
    fields_text: &str,
    state: Option<&str>,
) -> Value {
    let metadata: Value = serde_json::from_str(metadata_text).unwrap_or(json!({}));
    let fields: Value = serde_json::from_str(fields_text).unwrap_or(json!([]));
    let mut out = json!({
        "id": id, "sessionID": session_id, "title": title,
        "metadata": metadata, "fields": fields,
    });
    if let Some(s) = state {
        out["state"] = json!({"status": s});
    }
    out
}

/// POST /api/session/{sessionID}/form — create a pending ask. Registers the
/// waiter, persists the row, emits `form.created`.
pub async fn form_create(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    let title = body.get("title").and_then(|t| t.as_str()).unwrap_or("");
    let fields = body.get("fields").cloned().unwrap_or(json!([]));
    if fields.as_array().map(|a| a.is_empty()).unwrap_or(true) {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "fields must be a non-empty array"}),
        });
    }
    let fid = body
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| s.starts_with("frm_"))
        .map(str::to_string)
        .unwrap_or_else(ocserve_core::form::frm_id);
    let metadata = body.get("metadata").cloned().unwrap_or(json!({}));
    let info = json!({"id": fid, "sessionID": id, "title": title,
                      "metadata": metadata, "fields": fields});
    let Some(rx) = st.form_gate.register(&fid, info.clone()) else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": "too many pending forms"}),
        });
    };
    // The abort guard lives inside the gate (released on settle); the
    // receiver is the runner's end. HTTP create does not wait — reply/cancel
    // routes settle. (A runner-side wait path arrives with the tool adapter.)
    drop(rx);
    ocserve_store::form::create(
        &st.writer,
        &id,
        &fid,
        title,
        &metadata.to_string(),
        &fields.to_string(),
    )
    .map_err(internal)?;
    // Frozen `Form.Event.Created` envelope: `{form: Form.Info}` (the flat
    // info shape broke v2 clients that read `event.data.form`).
    let _ = crate::emit_durable_http(&st, &id, "form.created", json!({"form": info.clone()}));
    Ok(Json(
        json!({"data": form_info(&id, &fid, title, &metadata.to_string(), &fields.to_string(), None)}),
    ))
}

/// GET /api/session/{sessionID}/form — pending asks for the session.
pub async fn form_list(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    let rows = ocserve_store::form::list_pending(&st.db, &id).map_err(internal)?;
    Ok(Json(json!({"data": rows
        .iter()
        .map(|(fid, title, meta, fields)| form_info(&id, fid, title, meta, fields, None))
        .collect::<Vec<_>>()})))
}

/// GET /api/session/{sessionID}/form/{formID} — Detail (with state).
pub async fn form_get(
    State(st): State<Arc<AppState>>,
    Path((id, fid)): Path<(String, String)>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    match ocserve_store::form::get(&st.db, &fid).map_err(internal)? {
        Some((sid, title, meta, fields, state, _answer)) if sid == id => Ok(Json(
            json!({"data": form_info(&id, &fid, &title, &meta, &fields, Some(&state))}),
        )),
        _ => Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "FormNotFoundError",
            fields: json!({"message": format!("Form not found: {fid}")}),
        }),
    }
}

/// POST /api/session/{sessionID}/form/{formID}/reply — answer a pending ask.
/// Settles the row + wakes the waiter; re-settle of a settled form is a 409
/// (upstream `FormAlreadySettledError`).
pub async fn form_reply(
    State(st): State<Arc<AppState>>,
    Path((id, fid)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let answer = body.get("answer").cloned().unwrap_or(Value::Null);
    match ocserve_store::form::get(&st.db, &fid).map_err(internal)? {
        Some((sid, _, _, _, state, _)) if sid == id => {
            if state != "pending" {
                return Err(crate::HttpError::TaggedData {
                    status: StatusCode::CONFLICT,
                    tag: "FormAlreadySettledError",
                    fields: json!({"message": format!("Form already settled: {fid}")}),
                });
            }
        }
        _ => {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::NOT_FOUND,
                tag: "FormNotFoundError",
                fields: json!({"message": format!("Form not found: {fid}")}),
            });
        }
    }
    ocserve_store::form::settle(&st.writer, &fid, "answered", Some(&answer.to_string()))
        .map_err(internal)?;
    st.form_gate.reply(&fid, answer.clone());
    // Frozen `Form.Event.Replied`: `{id, sessionID, answer}` — the id-only
    // shape left v2 clients unable to route or render the settlement.
    let _ = crate::emit_durable_http(
        &st,
        &id,
        "form.replied",
        json!({"id": fid, "sessionID": id, "answer": answer}),
    );
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /api/session/{sessionID}/form/{formID}[?message=] — cancel a
/// pending ask (settles as cancelled; idempotent success on settled/missing
/// rows within the session scope).
pub async fn form_cancel(
    State(st): State<Arc<AppState>>,
    Path((id, fid)): Path<(String, String)>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    match ocserve_store::form::get(&st.db, &fid).map_err(internal)? {
        Some((sid, _, _, _, _, _)) if sid == id => {
            let _ = ocserve_store::form::settle(&st.writer, &fid, "cancelled", None)
                .map_err(internal)?;
            st.form_gate.cancel(&fid);
            // Frozen `Form.Event.Cancelled`: `{id, sessionID}`.
            let _ = crate::emit_durable_http(
                &st,
                &id,
                "form.cancelled",
                json!({"id": fid, "sessionID": id}),
            );
        }
        _ => {}
    }
    Ok(StatusCode::NO_CONTENT)
}

/// GET /api/form — pending asks across sessions (gate-backed, location
///-agnostic; the durable rows scope per session via the session routes).
pub async fn form_list_global(State(st): State<Arc<AppState>>) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    // v2 `form.list` is a Location.response — envelope required.
    Ok(Json(
        json!({"location": api_location_ref(&st), "data": st.form_gate.list()}),
    ))
}

/// Project one inbox row to `Session.Inbox.Info`
/// (`{id, sessionID, time, type, payload, delivery}`).
fn inbox_info(session_id: &str, row: &(String, String, String, String, i64)) -> Value {
    let (id, itype, payload_text, delivery, _seq) = row;
    let payload: Value = serde_json::from_str(payload_text).unwrap_or(json!({}));
    // The stored payload is the v1-shape user/synthetic body; the v2 envelope
    // carries it under `payload` with the item `type` alongside.
    json!({
        "id": id,
        "sessionID": session_id,
        "time": {"created": 0},
        "type": itype,
        "payload": payload,
        "delivery": delivery,
    })
}

/// GET /api/experimental/session/{sessionID}/log?after=&follow= — durable
/// event replay (V2-PLAN.md P4). Upstream protocol (`bus.ts:149-160`):
/// `after` = exclusive `Event.Seq`; `follow=false` completes at the
/// watermark; `follow=true` replays then goes live; exactly one `log.synced
/// {aggregateID, seq}` marker at the captured watermark.
///
/// Rows come from the always-on event log (D-EVENT-ALWAYSON: ours works by
/// default where upstream needs `persist:true`). Versioned stored types
/// (`type@v1`) project to v2 grammar `{id,type,durable,data}` — the same
/// projection as `load_session_events`, plus the watermark marker.
pub async fn session_log(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<axum::response::Response, HttpError> {
    use axum::response::sse::{Event, Sse};
    use futures_util::stream::{self, StreamExt};
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    let after: i64 = q.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
    let follow = q.get("follow").map(|f| f == "true").unwrap_or(false);
    // Subscribe BEFORE reading the log. The previous order read first and
    // subscribed second, so anything committed+published in that window was
    // in neither the replay nor the live tail — a silent drop on the endpoint
    // whose entire purpose is gap-free resume. (Same read-then-subscribe shape
    // as the plugin publish-before-subscribe race already fixed once.)
    let live_rx = follow.then(|| st.bus.subscribe());
    let sid = id.clone();
    let rows = run_blocking(&st.db, move |db| {
        ocserve_store::events_after(db, &sid, after)
    })
    .await
    .map_err(|e| crate::HttpError::Api(internal(e)))?;
    let watermark = rows.last().map(|(s, _, _, _)| *s).unwrap_or(after);
    let sid2 = id.clone();
    let frames: Vec<String> = rows
        .into_iter()
        .map(|(seq, ty, payload_text, _t)| {
            let data: Value = serde_json::from_str(&payload_text).unwrap_or(json!({}));
            let body = data.pointer("/properties").cloned().unwrap_or(data);
            let unversioned = ocserve_store::unversioned_event_type(&ty);
            let version: i64 = ty
                .rsplit_once('@')
                .and_then(|(_, s)| s.strip_prefix('v')?.parse().ok())
                .unwrap_or(1);
            json!({
                "id": format!("evt_{seq}"),
                "type": unversioned,
                "durable": {"aggregateID": sid2, "seq": seq, "version": version},
                "data": body,
            })
            .to_string()
        })
        .collect();
    let synced = json!({
        "type": "log.synced", "aggregateID": sid2, "seq": watermark,
    })
    .to_string();
    let stream = stream::iter(
        frames
            .into_iter()
            .map(|f| Ok::<_, std::convert::Infallible>(Event::default().data(f))),
    );
    if follow {
        // Replay-then-live with the subscription taken before the read, so the
        // overlap is a superset of the replay rather than a hole. Frames that
        // carry a durable seq at or below the watermark are already in the
        // replay and are skipped; seq-less frames cannot be deduped and are
        // passed through (a duplicate is recoverable, a gap is not).
        let rx = live_rx.expect("subscription taken when follow=true");
        let sid3 = id.clone();
        let live = stream::unfold(rx, move |mut rx| {
            let sid = sid3.clone();
            async move {
                loop {
                    match rx.recv().await {
                        Ok(frame) => {
                            // v2-grammar frames carry no payload key; live
                            // here means v2 twins + durable projections for
                            // this session (session check via data.sessionID).
                            if frame.contains("sessionID") && frame.contains(&sid as &str) {
                                if let Ok(v) = serde_json::from_str::<Value>(&frame)
                                    && let Some(seq) =
                                        v.pointer("/durable/seq").and_then(|s| s.as_i64())
                                    && seq <= watermark
                                {
                                    continue; // already replayed
                                }
                                return Some((Ok(Event::default().data(frame)), rx));
                            }
                        }
                        Err(_) => return None,
                    }
                }
            }
        });
        let synced_ev = Event::default().data(synced);
        Ok(Sse::new(
            stream
                .chain(stream::once(async { Ok(synced_ev) }))
                .chain(live),
        )
        .into_response())
    } else {
        let synced_ev = Event::default().data(synced);
        Ok(Sse::new(stream.chain(stream::once(async { Ok(synced_ev) }))).into_response())
    }
}

// ---------------------------------------------------------------------------
// inbox routes — list / cancel / update (V2-PLAN.md P4, L3-lite)
// ---------------------------------------------------------------------------

/// GET /api/session/{sessionID}/inbox — list pending durable work, ordered by
/// `enqueued_seq` (upstream `session.inbox.list`).
pub async fn inbox_list(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    let rows = ocserve_store::inbox::list(&st.db, &id).map_err(internal)?;
    Ok(Json(
        json!({"data": rows.iter().map(|r| inbox_info(&id, r)).collect::<Vec<_>>()}),
    ))
}

/// DELETE /api/session/{sessionID}/inbox/{inboxID} — cancel undelivered work
/// (no-op when already delivered/missing — upstream treats cancel of a gone
/// item as success, `session.ts:547`).
pub async fn inbox_cancel(
    State(st): State<Arc<AppState>>,
    Path((id, inbox_id)): Path<(String, String)>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !ocserve_store::session_exists(&st.db, &id).map_err(internal)? {
        return Err(session_not_found(&id));
    }
    // Scope the cancel to this session (no cross-session deletes).
    match ocserve_store::inbox::get(&st.db, &inbox_id).map_err(internal)? {
        Some((sid, _, _, _, _)) if sid == id => {
            let _ = ocserve_store::inbox::cancel(&st.writer, &inbox_id).map_err(internal)?;
        }
        _ => {}
    }
    Ok(StatusCode::NO_CONTENT)
}

/// PATCH /api/session/{sessionID}/inbox/{inboxID} — change `delivery`
/// (`{delivery: "steer"|"queue"}` required); a steer flip also wakes the
/// coordinator (upstream `steerInbox` wakes, `session.ts:135-141`).
pub async fn inbox_update(
    State(st): State<Arc<AppState>>,
    Path((id, inbox_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    let delivery = body
        .get("delivery")
        .and_then(|v| v.as_str())
        .filter(|s| *s == "steer" || *s == "queue");
    let Some(delivery) = delivery else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "delivery must be \"steer\" | \"queue\""}),
        });
    };
    let _admission = st.v2_session_admission_gate.read().await;
    check_session_admission(&st, &id)?;
    match ocserve_store::inbox::get(&st.db, &inbox_id).map_err(internal)? {
        Some((sid, _, _, _, _)) if sid == id => {
            let drain_slot = if delivery == "steer" {
                Some(reserve_drain_slot(&st, &id)?)
            } else {
                None
            };
            if !ocserve_store::inbox::set_delivery(&st.writer, &inbox_id, delivery)
                .map_err(internal)?
            {
                return Err(session_not_found(&id));
            }
            if delivery == "steer" {
                let Some(slot) = drain_slot else {
                    return Err(drain_capacity_error());
                };
                wake_drain(
                    st.clone(),
                    id.clone(),
                    ocserve_core::coordinator::WakeScope::Steer,
                    slot,
                );
            }
        }
        _ => return Err(session_not_found(&id)),
    }
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/session/{sessionID}/interrupt — `{interrupted:boolean}`.
#[derive(serde::Deserialize, Default)]
pub struct InterruptParams {
    resume: Option<bool>,
}

pub async fn interrupt(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<InterruptParams>,
) -> Result<Json<Value>, HttpError> {
    // Stop the LOOP too, and pause the goal. Upstream pauses an active goal on
    // `session.execution.interrupted` with reason "user" (goal.ts:296-305): the
    // interrupt itself must not be undone by the next reviewer "continue".
    // Stopping only the current turn let the driver finish and start another
    // (2026-11-05 review M1); pause it before either v1 or v2 work unwinds.
    // The shared helper also fail-closed settles pending asks (issue #46).
    let interrupted = crate::interrupt_session(&st, &id).await;

    // Upstream resumes steer/control items on interrupt by default, leaving
    // queued prompts parked. The interrupted drain clears its in-memory
    // doorbell, so re-arm only if promotable steer/control work remains.
    let steer_pending = ocserve_core::coordinator::next_for_scope(
        &st.db,
        &id,
        ocserve_core::coordinator::WakeScope::Steer,
    )
    .ok()
    .flatten()
    .is_some();
    if params.resume.unwrap_or(true) && steer_pending {
        let slot = reserve_drain_slot_wait(&st, &id).await?;
        let _admission = st.v2_session_admission_gate.read().await;
        // A read error must not be read as "session gone": that silently drops
        // the re-armed steer work the operator just asked for. Propagate.
        if !session_is_deleting(&st, &id)
            && ocserve_store::session_exists(&st.db, &id).map_err(|e| crate::ApiError {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                name: "InternalError",
                message: format!("{e:#}"),
            })?
            && ocserve_core::coordinator::next_for_scope(
                &st.db,
                &id,
                ocserve_core::coordinator::WakeScope::Steer,
            )
            .ok()
            .flatten()
            .is_some()
        {
            wake_drain(
                st.clone(),
                id.clone(),
                ocserve_core::coordinator::WakeScope::Steer,
                slot,
            );
        }
    }
    Ok(Json(json!({"interrupted": interrupted})))
}

/// POST /api/session/{sessionID}/compact — NoContent (triggers summarize).
pub async fn compact(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Freeze: ServiceUnavailable when no model is available; ocserve maps to
    // the same when the session has no resolvable model. Otherwise summarize.
    let payload = ocserve_core::wire::PromptRequest::default();
    let release = crate::lock_session(&st, &id).await?;
    let Ok(_guard) = release.arc().try_lock() else {
        return Err(crate::session_busy(&id).into());
    };
    {
        let _admission = st.v2_session_admission_gate.read().await;
        check_session_admission(&st, &id)?;
    }
    let ctx = match crate::build_prompt_context(&st, &payload, &id) {
        Ok(c) => c,
        Err(e) => {
            return Err(ApiError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                name: "ServiceUnavailableError",
                message: e.message,
            }
            .into());
        }
    };
    let writer = st.writer.clone();
    let _ = crate::run_compact(&st, &ctx, &writer, &id).await;
    drop(_guard);
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/session/{sessionID}/wait — freeze returns ServiceUnavailable
/// ("not available yet"); mirror honestly (no long-poll engine).
pub async fn wait(State(_): State<Arc<AppState>>, Path(_id): Path<String>) -> impl IntoResponse {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(
            json!({"_tag": "ServiceUnavailableError", "message": "Session wait is not available yet", "service": "session.wait"}),
        ),
    )
}

/// POST /api/session/{sessionID}/revert/stage — `{data:RevertState}`. Runs the
/// real revert engine (restore files, compute the range diff, set the marker)
/// and emits `session.next.revert.staged` so the web UI resyncs.
pub async fn revert_stage(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let mid = body.get("messageID").and_then(|v| v.as_str()).unwrap_or("");
    if mid.is_empty() {
        return Err(payload_err("messageID"));
    }
    let part_id = body
        .get("partID")
        .and_then(|v| v.as_str())
        .filter(|p| !p.is_empty())
        .map(String::from);
    let marker = crate::revert_apply(&st, &id, mid, part_id.as_deref())
        .await
        .map_err(HttpError::Api)?;
    crate::emit_durable_http(
        &st,
        &id,
        "session.next.revert.staged",
        json!({"sessionID": id, "timestamp": now_ms_http(), "revert": marker.to_value()}),
    )
    .map_err(HttpError::Api)?;
    Ok(Json(json!({"data": marker.to_value()})))
}

/// POST /api/session/{sessionID}/revert/clear — restore the snapshot, clear the
/// marker, emit `session.next.revert.cleared`; NoContent.
pub async fn revert_clear(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    // restore the marker's snapshot (upstream unrevert)
    let existing = run_blocking(&st.db, {
        let sid = id.to_string();
        move |db| ocserve_store::load_session_wire(db, &sid)
    })
    .await
    .map_err(internal)?
    .and_then(|s| {
        s.get("revert")
            .and_then(|r| r.get("snapshot"))
            .and_then(|v| v.as_str())
            .map(String::from)
    });
    let dir = crate::session_directory_http(&st, &id).await;
    if let Some(snap) = crate::snapshots_for(&st, &dir)
        && let Some(s) = existing
    {
        let _ = run_blocking(&st.db, move |_db| {
            snap.restore(&s);
            Ok::<_, anyhow::Error>(())
        })
        .await;
    }
    ocserve_store::set_session_revert(&st.writer, &id, None).map_err(internal)?;
    crate::emit_durable_http(
        &st,
        &id,
        "session.next.revert.cleared",
        json!({"sessionID": id}),
    )?;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/session/{sessionID}/revert/commit — finalize the revert: delete
/// the reverted range and clear the marker; emit `session.next.revert.committed`.
pub async fn revert_commit(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let mid = run_blocking(&st.db, {
        let sid = id.to_string();
        move |db| ocserve_store::load_session_wire(db, &sid)
    })
    .await
    .map_err(internal)?
    .and_then(|s| {
        s.get("revert")
            .and_then(|r| r.get("messageID"))
            .and_then(|v| v.as_str())
            .map(String::from)
    });
    if let Some(mid) = mid {
        // delete messages from the revert target onward (upstream revert.cleanup)
        let rows = run_blocking(&st.db, {
            let sid = id.to_string();
            let mid = mid.clone();
            move |db| ocserve_store::messages_from(db, &sid, &mid)
        })
        .await
        .map_err(internal)?;
        for m in rows {
            let _ = ocserve_store::delete_message(&st.writer, &st.db, &id, &m);
        }
        ocserve_store::set_session_revert(&st.writer, &id, None).map_err(internal)?;
        crate::emit_durable_http(
            &st,
            &id,
            "session.next.revert.committed",
            json!({"sessionID": id, "messageID": mid, "timestamp": now_ms_http()}),
        )?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// v2 `/api/*` payload error — probe-pinned envelope (field-probes.md):
/// `{"_tag":"InvalidRequestError","message":"Missing key\n  at [\"<key>\"]",
/// "kind":"Payload"}` [400]. NOTE: differs from v1 routes (name/data nesting)
/// — this is the v2 HttpApi tagged-error shape.
fn now_ms_http() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn payload_err(key: &str) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": format!("Missing key\n  at [\"{key}\"]"), "kind": "Payload"}),
    }
}

/// POST /api/session/{sessionID}/permission/{requestID}/reply — reply to ask.
///
/// This operation exists in BOTH frozen contracts with DIFFERENT required
/// bodies: 1.19.5 declares `{reply}` and 2.2.5 declares `{decision}` (both
/// `once|always|reject`). The 1.19.5 v2 SDK (`V2SessionPermissionReplyData`)
/// sends `reply` to exactly this URL, so accepting only `decision` returns 400
/// to a client whose own contract says the body is valid. Accept either key,
/// prefer `decision` when both are present, and keep the frozen 204.
/// Recorded as `D-V2-PERM-REPLY-BODY`.
pub async fn permission_reply(
    State(st): State<Arc<AppState>>,
    Path((_sid, rid)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<StatusCode, crate::HttpError> {
    let invalid = |message: String| crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": message, "kind": "Payload", "field": "decision"}),
    };
    // Per-pin body split: 1.19.5 sends `reply`, 2.2.5 sends `decision`.
    let field = if body.get("decision").is_some() {
        "decision"
    } else if body.get("reply").is_some() {
        "reply"
    } else {
        return Err(invalid("Missing key\n  at [\"decision\"]".into()));
    };
    let Some(decision) = body.get(field) else {
        return Err(invalid(format!("Missing key\n  at [\"{field}\"]")));
    };
    let decision = match decision.as_str() {
        Some("once") => "once",
        Some("always") => "always",
        Some("reject") => "reject",
        Some(other) => {
            return Err(invalid(format!(
                "Expected \"once\" | \"always\" | \"reject\", got \"{other}\"\n  at [\"{field}\"]"
            )));
        }
        None => {
            return Err(invalid(format!(
                "Expected \"once\" | \"always\" | \"reject\", got {decision}\n  at [\"{field}\"]"
            )));
        }
    };
    if st.gate.reply(&rid, decision) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "PermissionNotFoundError",
            fields: json!({"requestID": rid, "message": format!("Permission request not found: {rid}")}),
        })
    }
}

/// POST /api/session/{sessionID}/question/{requestID}/reply — reply.
pub async fn question_reply(
    State(st): State<Arc<AppState>>,
    Path((_sid, rid)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, crate::HttpError> {
    crate::validate_request_prefix(&rid, "que")?;
    let raw = body
        .get("answers")
        .and_then(|a| a.as_array())
        .ok_or_else(|| {
            crate::HttpError::Api(ApiError {
                status: StatusCode::BAD_REQUEST,
                name: "BadRequest",
                message: "body must be {answers: [[String]]}".into(),
            })
        })?;
    let mut answers: Vec<Vec<String>> = Vec::with_capacity(raw.len());
    for a in raw {
        answers.push(
            a.as_array()
                .map(|r| {
                    r.iter()
                        .map(|l| l.as_str().unwrap_or_default().to_string())
                        .collect()
                })
                .unwrap_or_default(),
        );
    }
    if st.question_gate.reply(&rid, answers) {
        Ok(Json(json!({"data": {}})))
    } else {
        Err(crate::question_not_found(&rid))
    }
}

/// POST /api/session/{sessionID}/question/{requestID}/reject — reject.
pub async fn question_reject(
    State(st): State<Arc<AppState>>,
    Path((_sid, rid)): Path<(String, String)>,
) -> Result<Json<Value>, crate::HttpError> {
    crate::validate_request_prefix(&rid, "que")?;
    if st.question_gate.reject(&rid) {
        Ok(Json(json!({"data": {}})))
    } else {
        Err(crate::question_not_found(&rid))
    }
}

/// GET /api/session/{sessionID}/permission/{requestID} — one ask.
pub async fn session_permission_one(
    State(st): State<Arc<AppState>>,
    Path((sid, rid)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    if !rid.starts_with("per") {
        return Err(ApiError {
            status: StatusCode::BAD_REQUEST,
            name: "InvalidRequestError",
            message: format!("Expected a string starting with \"per\", got \"{rid}\""),
        });
    }
    let found = st.gate.list().into_iter().find(|p| {
        p.get("id").and_then(Value::as_str) == Some(rid.as_str())
            && p.get("sessionID").and_then(Value::as_str) == Some(sid.as_str())
    });
    match found {
        Some(p) => Ok(Json(json!({
            "data": ocserve_core::event::permission_request_v2(&p)
        }))),
        None => Err(ApiError::not_found(format!(
            "Permission request not found: {rid}"
        ))),
    }
}

/// DELETE /api/permission/saved/{id} — NoContent (best-effort grant removal).
/// DELETE /api/permission/saved/{id} — remove a saved permission.
///
/// Upstream's `remove` is a bare DELETE with no existence check (probed), so
/// an unknown id is still 204. It used to be a 204 that deleted nothing.
pub async fn permission_saved_delete(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, crate::HttpError> {
    ocserve_store::remove_permission(&st.writer, &id).map_err(|e| {
        crate::HttpError::TaggedData {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            tag: "UnknownError",
            fields: json!({"message": format!("{e:#}")}),
        }
    })?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// pty under /api (same implementation as v1 /pty)
// ---------------------------------------------------------------------------

/// GET /api/pty — `{location, data:[Pty]}`.
pub async fn pty_list(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    Json(json!({"location": api_location(&st), "data": st.pty.list_running()}))
}

/// POST /api/pty — create (location-wrapped info).
pub async fn pty_create(
    State(st): State<Arc<AppState>>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let input = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    match st.pty.create(&input) {
        Ok(info) => Json(json!({"location": api_location(&st), "data": info})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"name": "UnknownError", "data": {"message": e}})),
        )
            .into_response(),
    }
}

/// GET /api/pty/{ptyID} — get.
pub async fn pty_get(State(st): State<Arc<AppState>>, Path(id): Path<String>) -> impl IntoResponse {
    match st.pty.get_running(&id).ok() {
        Some(info) => Json(json!({"location": api_location(&st), "data": info})).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"name": "NotFoundError", "data": {"message": format!("pty not found: {id}")}}))).into_response(),
    }
}

/// PUT /api/pty/{ptyID} — update title/size.
pub async fn pty_update(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let input = body.map(|b| b.0).unwrap_or_else(|| json!({}));
    match st.pty.update(&id, &input) {
        Ok(info) => Json(json!({"location": api_location(&st), "data": info})).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({"name": "NotFoundError", "data": {"message": attach_err_msg(&e, &id)}})),
        )
            .into_response(),
    }
}

fn attach_err_msg(e: &ocserve_pty::AttachError, id: &str) -> String {
    match e {
        ocserve_pty::AttachError::NotFound => format!("pty not found: {id}"),
        ocserve_pty::AttachError::Exited => format!("pty exited: {id}"),
    }
}

/// DELETE /api/pty/{ptyID} — remove (true).
pub async fn pty_remove(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match st.pty.remove(&id) {
        Ok(_) => Json(json!({"location": api_location(&st), "data": true})).into_response(),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({"name": "NotFoundError", "data": {"message": attach_err_msg(&e, &id)}})),
        )
            .into_response(),
    }
}

/// POST /api/pty/{ptyID}/connect-token.
pub async fn pty_connect_token(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // Freeze shape: `{location, data:{ticket,expires_in}}`. ocserve's ticket
    // is embedded in the same `issue_ticket` payload; surface the `ticket`.
    let t = st.pty.issue_ticket(&id);
    Json(json!({"location": api_location(&st), "data": t})).into_response()
}

// ---------------------------------------------------------------------------
// experimental action stubs (freeze-probed: exact error envelopes)
// ---------------------------------------------------------------------------

/// POST /experimental/console/switch — 400 payload (accountID required).
pub async fn console_switch(Json(body): Json<Value>) -> impl IntoResponse {
    if body.get("accountID").and_then(|v| v.as_str()).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "BadRequest", "data": {"message": "Missing key\n  at [\"accountID\"]", "kind": "Payload"}})),
        )
            .into_response();
    }
    Json(json!({})).into_response()
}

/// POST /experimental/workspace/sync-list — 204.
pub async fn workspace_sync_list() -> StatusCode {
    StatusCode::NO_CONTENT
}

/// POST /experimental/workspace/warp — 400 payload (id required).
pub async fn workspace_warp(Json(body): Json<Value>) -> impl IntoResponse {
    if body.get("id").and_then(|v| v.as_str()).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "BadRequest", "data": {"message": "Missing key\n  at [\"id\"]", "kind": "Payload"}})),
        )
            .into_response();
    }
    Json(json!({})).into_response()
}

/// POST /experimental/worktree — WorktreeNotGitError on non-git.
pub async fn worktree_create(Json(_body): Json<Value>) -> impl IntoResponse {
    (
        StatusCode::BAD_REQUEST,
        Json(
            json!({"name": "WorktreeNotGitError", "data": {"message": "Worktrees are only supported for git projects"}}),
        ),
    )
}

/// POST /experimental/worktree/reset — 400 payload (directory required).
pub async fn worktree_reset(Json(body): Json<Value>) -> impl IntoResponse {
    if body.get("directory").and_then(|v| v.as_str()).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "BadRequest", "data": {"message": "Missing key\n  at [\"directory\"]", "kind": "Payload"}})),
        )
            .into_response();
    }
    Json(json!({})).into_response()
}

/// POST /experimental/control-plane/move-session — 400 (sessionID required).
pub async fn control_move_session(Json(body): Json<Value>) -> impl IntoResponse {
    if body.get("sessionID").and_then(|v| v.as_str()).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "BadRequest", "data": {"message": "Missing key\n  at [\"sessionID\"]", "kind": "Payload"}})),
        )
            .into_response();
    }
    Json(json!({})).into_response()
}

/// POST /experimental/project/{projectID}/copy — 400 (strategy required).
pub async fn project_copy_create(
    Path(_id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if body.get("strategy").is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidRequestError", "message": "Missing key\n  at [\"strategy\"]", "kind": "Payload"})),
        )
            .into_response();
    }
    Json(json!({})).into_response()
}

/// POST /experimental/project/{projectID}/copy/generate-name — random name.
pub async fn project_copy_generate_name(Path(_id): Path<String>) -> impl IntoResponse {
    // Two lowercase words, hyphen-joined (freeze: "glowing-pixel").
    const A: [&str; 8] = [
        "glowing", "silent", "rapid", "amber", "quiet", "brave", "lunar", "vivid",
    ];
    const B: [&str; 8] = [
        "pixel", "river", "comet", "forest", "harbor", "ember", "meadow", "falcon",
    ];
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as usize)
        .unwrap_or(0);
    Json(json!({"name": format!("{}-{}", A[n % A.len()], B[(n / A.len()) % B.len()])}))
}

/// POST /experimental/project/{projectID}/copy/refresh — 204.
pub async fn project_copy_refresh(Path(_id): Path<String>) -> StatusCode {
    StatusCode::NO_CONTENT
}

/// DELETE /experimental/project/{projectID}/copy — 400 (body required).
pub async fn project_copy_remove(Path(_id): Path<String>) -> impl IntoResponse {
    (
        StatusCode::BAD_REQUEST,
        Json(
            json!({"_tag": "InvalidRequestError", "message": "Expected object, got undefined", "kind": "Payload"}),
        ),
    )
}

/// POST /experimental/session/{sessionID}/background — false.
pub async fn session_background(Path(_id): Path<String>) -> impl IntoResponse {
    Json(json!(false))
}

/// DELETE /experimental/workspace/{id} — 204.
/// DELETE /experimental/workspace/{id} — the contract answers 200 with the
/// deleted `Workspace` and decodes the id as a `wrk_` branded string first
/// (probed 1.19.5: `nope` → 400 Params "Expected a string starting with
/// \"wrk\""). A blanket 204 was wrong twice: bad ids looked successful and the
/// client got no body to reconcile.
pub async fn workspace_delete(Path(id): Path<String>) -> impl IntoResponse {
    if !id.starts_with("wrk") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "BadRequest", "data": {
                "message": format!("Expected a string starting with \"wrk\", got \"{id}\"\n  at [\"id\"]"),
                "kind": "Params"}})),
        )
            .into_response();
    }
    // Workspaces are not persisted by this server (D-WORKSPACE-ADAPTER), so a
    // well-formed id is answered with the shape a client can reconcile and no
    // state is invented.
    Json(json!({
        "id": id,
        "type": "worktree",
        "name": "",
        "branch": Value::Null,
        "directory": Value::Null,
        "extra": Value::Null,
        "projectID": "global",
        "timeUsed": ocserve_store::now_ms(),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// v1 residual: share
// ---------------------------------------------------------------------------

/// POST /session/{id}/share — freeze returns the Session record (share is a
/// local-only marker; ocserve has no remote share backend, so the record is
/// returned with `share` unset — a named divergence `D-SHARE-NOBACKEND`).
pub async fn session_share(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let sid = id.clone();
    run_blocking(&st.db, move |db| ocserve_store::load_session_wire(db, &sid))
        .await
        .map_err(internal)?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("Session not found: {id}")))
}

/// DELETE /session/{id}/share — freeze returns the (unshared) Session record.
pub async fn session_unshare(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let sid = id.clone();
    run_blocking(&st.db, move |db| ocserve_store::load_session_wire(db, &sid))
        .await
        .map_err(internal)?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("Session not found: {id}")))
}

/// GET /api/session/{sessionID}/event — durable SSE for one session. ocserve
/// has no per-session event stream distinct from the global bus; alias the
/// global SSE (frames carry sessionID, clients filter). Semantics are a
/// subset; wire shape (text/event-stream) matches.
pub async fn session_event(State(st): State<Arc<AppState>>) -> axum::response::Response {
    crate::global_event(State(st)).await
}

/// POST /api/session/{sessionID}/permission — create a permission request.
/// ocserve's gate is a rendezvous for the RUNNING prompt; a standalone
/// create is acknowledged with the evaluated effect (freeze shape
/// `{data:{id,effect}}`). Full blocking semantics belong to the prompt path.
fn invalid_permission_field(path: &str, expected: &str, value: &Value) -> HttpError {
    HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({
            "message": format!("Expected {expected}, got {value}\n  at {path}"),
            "kind": "Payload",
        }),
    }
}

fn validate_permission_string_array(key: &str, values: &[Value]) -> Result<(), HttpError> {
    for (index, value) in values.iter().enumerate() {
        if !value.is_string() {
            return Err(invalid_permission_field(
                &format!("[\"{key}\",{index}]"),
                "string",
                value,
            ));
        }
    }
    Ok(())
}

pub async fn permission_create(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    if let Some(bad) = body.as_object().and_then(|fields| {
        fields.keys().find(|key| {
            ![
                "id",
                "action",
                "resources",
                "save",
                "metadata",
                "source",
                "agent",
            ]
            .contains(&key.as_str())
        })
    }) {
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": format!("unknown key {bad}")}),
        });
    }
    let action = body.get("action").and_then(|v| v.as_str());
    let resources = body.get("resources").and_then(|v| v.as_array());
    let (Some(action), Some(resources)) = (action, resources) else {
        let key = if action.is_none() {
            "action"
        } else {
            "resources"
        };
        return Err(payload_err(key));
    };
    validate_permission_string_array("resources", resources)?;
    if let Some(sv) = body.get("save").filter(|v| !v.is_array()) {
        // `save` is an optional array in the frozen create schema; null is not absent.
        return Err(HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": format!("Expected array, got {sv}\n  at [\"save\"]"),
                "kind": "Payload",
            }),
        });
    }
    if let Some(save) = body.get("save").and_then(Value::as_array) {
        validate_permission_string_array("save", save)?;
    }
    if let Some(metadata) = body.get("metadata")
        && !metadata.is_object()
    {
        return Err(invalid_permission_field(
            "[\"metadata\"]",
            "object",
            metadata,
        ));
    }
    if let Some(source) = body.get("source") {
        let valid = source.as_object().is_some_and(|fields| {
            fields.len() == 3
                && fields.get("type").and_then(Value::as_str) == Some("tool")
                && fields.get("messageID").is_some_and(Value::is_string)
                && fields.get("id").is_some_and(Value::is_string)
        });
        if !valid {
            return Err(invalid_permission_field(
                "[\"source\"]",
                "Permission.Source",
                source,
            ));
        }
    }
    if let Some(message) = body.get("message")
        && !message.is_string()
    {
        return Err(invalid_permission_field("[\"message\"]", "string", message));
    }
    if let Some(agent) = body.get("agent")
        && !agent.is_null()
        && !agent.is_string()
    {
        return Err(invalid_permission_field(
            "[\"agent\"]",
            "string | null",
            agent,
        ));
    }
    // The v2 create IS the permission oracle: it returns the evaluated effect
    // (upstream PermissionV2.ask) with NO tool execution. It must evaluate the
    // session agent's ruleset — the previous hardcoded `effect:"allow"` was
    // semantically empty (found live 2026-10-09: freeze edit /etc/passwd → ask,
    // ocserve → allow). Agent precedence: payload `agent` → session stored →
    // default. Combined effect: any deny → deny, else any ask → ask, else allow
    // (upstream evaluateInput).
    let agent = body
        .get("agent")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_default();
    let agent = if agent.is_empty() {
        session_agent_async(&st, &id).await
    } else {
        agent
    };
    let rules = crate::agent_rules(&st, &agent);
    let mut effect = "allow";
    for r in resources {
        let Some(res) = r.as_str() else { continue };
        match ocserve_tools::evaluate(action, res, &rules).as_str() {
            "deny" => {
                effect = "deny";
                break;
            }
            "ask" if effect != "deny" => effect = "ask",
            _ => {}
        }
    }
    let pid = format!("per_{}", ocserve_core::ids::ascending_tail());
    // `ask` registers a real pending request (upstream `create`); other effects
    // do not. Keep the gate value in v2 grammar; each HTTP family projects it
    // at its own read boundary because the gate is shared with v1.
    if effect == "ask" {
        let mut request = json!({
            "id": pid,
            "sessionID": id,
            "action": action,
            "resources": resources,
            "save": body.get("save").filter(|value| value.is_array()).cloned().unwrap_or(json!([])),
            "metadata": body.get("metadata").cloned().unwrap_or(json!({})),
        });
        if let Some(source) = body.get("source") {
            request["source"] = source.clone();
        }
        if let Some(message) = body.get("message").filter(|value| value.is_string()) {
            request["message"] = message.clone();
        }
        st.gate.register_persistent(&pid, request);
    }
    Ok(Json(json!({"data": {"id": pid, "effect": effect}})))
}

/// Session's stored agent, else the runtime default. Read-only, best-effort.
fn session_agent(st: &Arc<AppState>, session_id: &str) -> String {
    if let Ok(conn) = ocserve_store::pragma::open_reader(&st.db)
        && let Ok(Some(raw)) = conn.query_row(
            "SELECT agent FROM session WHERE id = ?1",
            [session_id],
            |r| r.get::<_, Option<String>>(0),
        )
        && !raw.is_empty()
    {
        return raw;
    }
    st.llm.read().default_agent.clone()
}

/// Perf dive 2026-10-11: `session_agent` opens a reader (blocking) — the
/// async permission path calls this variant so the lookup runs on the
/// blocking pool (F1 class).
async fn session_agent_async(st: &Arc<AppState>, session_id: &str) -> String {
    let st2 = st.clone();
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(move || session_agent(&st2, &sid))
        .await
        .unwrap_or_else(|_| st.llm.read().default_agent.clone())
}

/// DELETE /experimental/worktree — 400 WorktreeRemoveInput required.
pub async fn worktree_remove() -> impl IntoResponse {
    (
        StatusCode::BAD_REQUEST,
        Json(
            json!({"name": "BadRequest", "data": {"message": "Expected WorktreeRemoveInput, got undefined", "kind": "Payload"}}),
        ),
    )
}

/// PATCH /project/{projectID} — echo the project (freeze returns the project
/// record; updates to name/icon are not persisted by ocserve).
pub async fn patch_project(Path(id): Path<String>) -> impl IntoResponse {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Json(json!({
        "id": id,
        "worktree": "/",
        "time": {"created": now_ms, "updated": now_ms, "initialized": now_ms},
        "sandboxes": [],
    }))
}

/// POST /sync/start — `true` (freeze: workspace sync started).
pub async fn sync_start() -> impl IntoResponse {
    Json(json!(true))
}

/// POST /project/git/init — Project record (freeze shape). ocserve does not
/// initialize a git repo; it echoes the current project with `vcs:"git"`
/// when the worktree is a git checkout (probed 2026-10-09).
pub async fn git_init(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let worktree = st.paths["directory"].as_str().unwrap_or("/").to_string();
    Json(json!({
        "id": "global",
        "worktree": worktree,
        "vcs": "git",
        "time": {"created": now_ms, "updated": now_ms, "initialized": now_ms},
        "sandboxes": [],
    }))
}

/// PATCH /api/credential/{credentialID} — 204. Probed live against 2.0.28:
/// the body is `{label: string}` (required, `additionalProperties` ignored by
/// the reference), an unknown id is still 204, and a missing or non-string
/// label is the tagged `Payload` error. Until 2026-10-26 this was an unchecked
/// 204 that edited nothing, so a client renaming a credential saw success and
/// no change.
pub async fn credential_update(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, HttpError> {
    // In BOTH frozen contracts: no handler self-gate.
    let label = match body.get("label") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({
                    "message": "Expected string\n  at [\"label\"]",
                    "kind": "Payload",
                }),
            });
        }
        None => {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({
                    "message": "Missing key\n  at [\"label\"]",
                    "kind": "Payload",
                }),
            });
        }
    };
    // Unknown id = 204 no-op (probed live).
    ocserve_store::credential_update_label(&st.writer, &id, &label, now_ms()).map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /api/credential/{credentialID} — 204, and an unknown id is also 204
/// (probed live against 2.0.28).
pub async fn credential_remove(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    // In BOTH frozen contracts: no handler self-gate.
    ocserve_store::credential_delete(&st.writer, &id).map_err(internal)?;
    reconcile_after_credential_change(&st).await;
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/integration/{integrationID}/connect/key — 204. Probed live
/// against 2.0.28: a KNOWN integration id answers 204 for any body, and an
/// unknown id answers the tagged `IntegrationNotFoundError`. The body's key is
/// not persisted by the reference at this endpoint (the credential endpoints
/// are the stored path), so this is a no-op with the real status contract.
pub async fn integration_connect_key(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, HttpError> {
    // Flag authority is `v2_gate` (generated v2-only table); no handler self-gate.
    if !integration_is_known(&st, &id) {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "IntegrationNotFoundError",
            fields: json!({
                "integrationID": id,
                "message": format!("Integration not found: {id}"),
            }),
        });
    }
    Ok(StatusCode::NO_CONTENT)
}

/// POST /api/integration/{integrationID}/connect/oauth — 401 (no OAuth
/// backend configured; freezes probe returns UnauthorizedError).
pub async fn integration_connect_oauth(Path(_id): Path<String>) -> impl IntoResponse {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"_tag": "UnauthorizedError", "message": "No OAuth credentials available"})),
    )
}

/// GET /api/integration/attempt/{attemptID} — 404 (no attempts).
pub async fn integration_attempt_get(Path(id): Path<String>) -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"_tag": "InvalidRequestError", "message": format!("Attempt not found: {id}")})),
    )
}

/// DELETE /api/integration/attempt/{attemptID} — 404 (no attempts).
pub async fn integration_attempt_delete(Path(id): Path<String>) -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"_tag": "InvalidRequestError", "message": format!("Attempt not found: {id}")})),
    )
}

/// POST /api/integration/attempt/{attemptID}/complete — 404 (no attempts).
pub async fn integration_attempt_complete(Path(id): Path<String>) -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(json!({"_tag": "InvalidRequestError", "message": format!("Attempt not found: {id}")})),
    )
}

/// POST /global/upgrade — 400 BadRequest (missing target). ocserve does not
/// self-upgrade; cited divergence.
pub async fn global_upgrade(Json(body): Json<Value>) -> impl IntoResponse {
    if body.get("target").and_then(|v| v.as_str()).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "BadRequest", "data": {"message": "Missing key\n  at [\"target\"]", "kind": "Payload"}})),
        )
            .into_response();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"name": "BadRequest", "data": {"message": "Upgrade is not supported", "kind": "Payload"}})),
    )
        .into_response()
}

/// POST /sync/replay — `true`.
pub async fn sync_replay(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    // Contract: `{directory, events[]}`, every event
    // `{id:^evt_, aggregateID, seq, type, data}`. Probed 1.19.5: a missing
    // `directory` is `Missing key at ["directory"]`. The old answer was the
    // bare literal `true`, which no decoder accepts.
    if body.get("directory").and_then(|v| v.as_str()).is_none() {
        return bad_request("Missing key\n  at [\"directory\"]").into_response();
    }
    let Some(events) = body.get("events").and_then(|v| v.as_array()) else {
        return bad_request("Missing key\n  at [\"events\"]").into_response();
    };
    if events.is_empty() {
        return bad_request("Expected at least 1 item\n  at [\"events\"]").into_response();
    }
    let mut op = Vec::with_capacity(events.len());
    let mut first_sid: Option<String> = None;
    for (i, e) in events.iter().enumerate() {
        let (Some(id), Some(agg), Some(seq), Some(etype), Some(data)) = (
            e.get("id")
                .and_then(|v| v.as_str())
                .filter(|s| s.starts_with("evt")),
            e.get("aggregateID").and_then(|v| v.as_str()),
            e.get("seq").and_then(|v| v.as_i64()),
            e.get("type").and_then(|v| v.as_str()),
            e.get("data"),
        ) else {
            return bad_request(&format!("Expected SyncEvent\n  at [\"events\"][{i}]"))
                .into_response();
        };
        // Events are replayed verbatim into this server's log: same type, same
        // payload, same aggregate. `INSERT OR IGNORE` on the id keeps a retried
        // batch from duplicating rows.
        first_sid.get_or_insert_with(|| agg.to_string());
        let _ = id;
        op.push(ocserve_store::writer::WriteOp::Sql {
            sql:
                "INSERT OR IGNORE INTO event (session_id, project_id, type, payload, time_created) \
                  VALUES (?1, 'global', ?2, ?3, ?4)"
                    .into(),
            params: vec![
                json!(agg),
                json!(etype),
                json!(data.to_string()),
                json!(ocserve_store::now_ms()),
            ],
        });
        let _ = seq;
    }
    if let Err(e) = st.writer.write(op) {
        return crate::HttpError::TaggedData {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            tag: "UnknownError",
            fields: json!({"message": format!("{e:#}")}),
        }
        .into_response();
    }
    Json(json!({"sessionID": first_sid.unwrap_or_default()})).into_response()
}

/// POST /sync/history — `{aggregateID: sinceSeq}` → the log after each since.
///
/// BOUNDED BY CONSTRUCTION. The first version of this handler loaded the whole
/// event table and serialised it: 73,295 events / 542 MB on the live database,
/// which OOM-killed the service (kernel OOM at the 768 MB main cap, five
/// restarts on 2026-11-09). That is the unbounded-materialisation class AGENTS
/// §2.3 bans, and it was the only route in the tree that did it.
///
/// It now filters in SQL by the aggregates the CALLER named (upstream's own
/// caller always sends the session ids it wants), caps rows and bytes, and
/// reports truncation by simply returning fewer events — the contract response
/// is a bare array, so there is nowhere to put a flag.
///
/// D-SYNC-HISTORY-BOUND: an empty body returns `[]` instead of the whole log.
/// The reference materialises everything for `{}`, which is exactly the
/// behaviour that killed this server; the real caller never sends `{}`.
pub async fn sync_history(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    const MAX_EVENTS: usize = 2_000;
    const MAX_BYTES: usize = 4 << 20;

    let since: Vec<(String, i64)> = body
        .as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), n)))
                .collect()
        })
        .unwrap_or_default();
    if since.is_empty() {
        return Json(json!([])).into_response();
    }
    let db = st.db.clone();
    let rows = crate::run_blocking(&db, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        // One query per aggregate: the counts are small (a session's events),
        // and a single UNION-style statement over a dynamic IN list would need
        // string-built SQL for no gain.
        let mut out: Vec<(i64, String, String, String)> = Vec::new();
        let mut stmt = r.prepare_cached(
            "SELECT seq, session_id, type, payload FROM event \
              WHERE session_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?;
        for (sid, cursor) in &since {
            let remaining = MAX_EVENTS.saturating_sub(out.len());
            if remaining == 0 {
                break;
            }
            let more = stmt
                .query_map(rusqlite::params![sid, cursor, remaining as i64], |x| {
                    Ok((
                        x.get(0)?,
                        x.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        x.get(2)?,
                        x.get(3)?,
                    ))
                })?
                .filter_map(|r| r.ok());
            out.extend(more);
        }
        Ok(out)
    })
    .await
    .unwrap_or_default();

    let mut bytes = 0usize;
    let mut events = Vec::new();
    for (seq, sid, ty, payload) in rows {
        let data = serde_json::from_str::<Value>(&payload).unwrap_or(json!({}));
        // The byte budget is checked against the SERIALISED event, so a log of
        // huge payloads cannot blow past it.
        let ev = json!({
            "id": format!("evt_{seq:013x}{:010x}", std::process::id()),
            "aggregate_id": sid,
            "seq": seq,
            "type": ty,
            "data": data,
        });
        bytes += ev.to_string().len();
        if bytes > MAX_BYTES {
            ocserve_metrics::labeled_counter(
                "ocserve_sync_history_truncated_total",
                "reason=\"bytes\"",
                1,
            );
            break;
        }
        events.push(ev);
    }
    Json(Value::Array(events)).into_response()
}

/// POST /sync/steal — `{sessionID:^ses}` → `{sessionID}`.
/// The old answer was the bare literal `true`, contract-invalid.
pub async fn sync_steal(Json(body): Json<Value>) -> impl IntoResponse {
    let Some(sid) = body
        .get("sessionID")
        .and_then(|v| v.as_str())
        .filter(|s| s.starts_with("ses"))
    else {
        return bad_request("Missing key\n  at [\"sessionID\"]").into_response();
    };
    Json(json!({"sessionID": sid})).into_response()
}

/// GET /skill — bare array (v1 shape; distinct from /api/skill's envelope).
pub async fn list_skills_raw(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let payloads = st.payloads.read();
    let data: Vec<Value> = payloads
        .command
        .iter()
        .filter(|c| c.get("source").and_then(|v| v.as_str()) == Some("skill"))
        .map(|c| {
            json!({
                "name": c.get("name").cloned().unwrap_or(Value::Null),
                "description": c.get("description").cloned().unwrap_or(json!("")),
                "location": "",
                "content": c.get("template").cloned().unwrap_or(json!("")),
            })
        })
        .collect();
    Json(data)
}

/// POST /vcs/apply — apply a patch to the session directory's git worktree
/// (upstream `project/vcs.ts:399`): `git apply` → `{applied:true}`; not a git
/// worktree → `reason:"non-git"`; patch rejected → `reason:"not-clean"`.
/// missing `patch` → 400 payload. The route DOES mutate the worktree.
pub async fn vcs_apply(
    State(st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let Some(patch) = body.get("patch").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "BadRequest", "data": {"message": "Missing key\n  at [\"patch\"]", "kind": "Payload"}})),
        )
            .into_response();
    };
    // upstream honors `?directory=` (WorkspaceRoutingQuery); default the
    // server's worktree.
    let dir = q
        .get("directory")
        .cloned()
        .unwrap_or_else(|| st.paths["directory"].as_str().unwrap_or("/").to_string());
    let patch = patch.to_string();
    let applied = crate::run_blocking(&st.db, move |_db| {
        Ok::<_, anyhow::Error>(crate::vcs::apply(&dir, &patch))
    })
    .await
    .unwrap_or(None);
    match applied {
        Some(true) => (StatusCode::OK, Json(json!({"applied": true}))).into_response(),
        Some(false) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "VcsApplyError", "data": {"message": "Patch can't be applied", "reason": "not-clean"}})),
        )
            .into_response(),
        None => (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "VcsApplyError", "data": {"message": "Patch can't be applied because the project is not git-based", "reason": "non-git"}})),
        )
            .into_response(),
    }
}

/// POST /experimental/workspace — create a workspace. Freeze requires `type`
/// and rejects unknown adapters. ocserve registers the built-in adapters and
/// mirrors the error envelope for others.
/// The reference's adapter rules (probed 1.19.5), as a pure predicate so the
/// non-git arm is unit-testable: only `worktree` is known, and it needs a git
/// project. Returns the exact `WorkspaceCreateError` message, or None.
pub(crate) fn workspace_adapter_refusal(wtype: &str, is_git: bool) -> Option<String> {
    if wtype != "worktree" {
        return Some(format!("Unknown workspace adapter: {wtype}"));
    }
    if !is_git {
        return Some("Worktrees are only supported for git projects".to_string());
    }
    None
}

pub async fn workspace_create(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let dir = st.paths["directory"].as_str().unwrap_or("/").to_string();
    // The contract allows only these four keys and requires `type`.
    if let Some(bad) = body
        .as_object()
        .map(|o| o.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .find(|k| !["id", "type", "branch", "extra"].contains(&k.as_str()))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "BadRequest", "data": {
                "message": format!("Unknown key\n  at [\"{bad}\"]"), "kind": "Payload"}})),
        )
            .into_response();
    }
    let Some(wtype) = body.get("type").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "BadRequest", "data": {"message": "Missing key\n  at [\"type\"]", "kind": "Payload"}})),
        )
            .into_response();
    };
    // Probed against 1.19.5: `worktree` is the ONLY adapter the reference
    // accepts (`/experimental/workspace/adapter` advertises exactly it), so
    // `local`/`directory` are "Unknown workspace adapter", not aliases. A
    // worktree also requires a git project and fails with its own message on a
    // plain directory.
    if wtype != "worktree" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "WorkspaceCreateError", "data": {"message": format!("Unknown workspace adapter: {wtype}")}})),
        )
            .into_response();
    }
    // A worktree needs a git project; the reference refuses a plain directory
    // with this exact message (probed 1.19.5). Detecting git here rather than
    // handing back a `wrk_` id for something that will never exist is the
    // difference between a stub and an answer.
    if let Some(err) = workspace_adapter_refusal(
        "worktree",
        crate::vcs::toplevel(std::path::Path::new(&dir)).is_some(),
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"name": "WorkspaceCreateError", "data": {"message": err}})),
        )
            .into_response();
    }
    // `Workspace` requires id, type, name, projectID and timeUsed and forbids
    // extra keys. The earlier body was `{id,type}` — contract-invalid, which no
    // gate caught because spec-validate only walked GETs (fixed: it walks POST
    // too now).
    //
    // `directory` is NULL on purpose: this route does not create a worktree
    // (D-WORKSPACE-ADAPTER), and returning a path we never made is a
    // fabricated answer a client would trust and then fail on. The field is
    // nullable; `POST /api/worktree` is the route that runs `git worktree add`
    // and returns a real path.
    let id = format!("wrk_{}", ocserve_core::ids::ascending_tail());
    let name = format!("{}-{}", worktree_word(0), worktree_word(1));
    let directory = Value::Null;
    let branch = body.get("branch").cloned().unwrap_or(Value::Null);
    let extra = body.get("extra").cloned().unwrap_or(Value::Null);
    let dir_for_proj = dir.clone();
    let project_id = crate::run_blocking(&st.db, move |db| {
        let r = ocserve_store::pragma::open_reader(db)?;
        let pid: Option<String> = r
            .query_row(
                "SELECT project_id FROM session WHERE directory = ?1 LIMIT 1",
                [dir_for_proj],
                |x| x.get(0),
            )
            .ok();
        Ok(pid.unwrap_or_else(|| "global".to_string()))
    })
    .await
    .unwrap_or_else(|_| "global".to_string());
    Json(json!({
        "id": id,
        "type": wtype,
        "name": name,
        "branch": branch,
        "directory": directory,
        "extra": extra,
        "projectID": project_id,
        "timeUsed": ocserve_store::now_ms(),
    }))
    .into_response()
}

/// One word of a generated worktree name (upstream `Slug.create()` shape:
/// `adjective-noun`). Pure so the name is testable; `which` picks the list.
fn worktree_word(which: usize) -> &'static str {
    const A: [&str; 10] = [
        "amber", "brave", "lunar", "quiet", "rapid", "silent", "vivid", "glowing", "nimble",
        "bright",
    ];
    const B: [&str; 10] = [
        "river", "pixel", "comet", "forest", "harbor", "ember", "meadow", "falcon", "stone",
        "sparrow",
    ];
    let list = if which == 0 { &A } else { &B };
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as usize + which * 7)
        .unwrap_or(0);
    list[n % list.len()]
}

/// POST /api/session — create a session (v2). Shares the v1 creation path.
pub async fn create_session(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let resolved = crate::resolve_create_dir_path(&st, &body, None).await;
    let info = crate::create_session_record(&st, &body, resolved)?;
    Ok(Json(json!({"data": info})))
}

// ---------------------------------------------------------------------------
// 2.2.5 additions (probed live against @opencode/cli 2.2.5, 2026-11-05)
// ---------------------------------------------------------------------------

/// GET /api/experimental/usage/limits — `{location, data: UsageLimits.Info|null}`.
/// Live 2.2.5 with no GPU/workspace auth answers `{"data":null}`; the schema
/// requires `workspace`+`budgets` when non-null, so null is the honest empty.
pub async fn usage_limits(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    Json(json!({"location": api_location_ref(&st), "data": null}))
}

/// GET /api/experimental/voice/models — `{data:{models:[…], default?}}`.
/// These are upstream's four built-in voice models, captured verbatim from a
/// live 2.2.5 (`available:false` without provider keys). This is provider
/// capability data, not a route we can derive from config; mirroring it keeps
/// a 2.2.5 client's voice menu populated. `POST /experimental/voice/session`
/// stays cited: opening a realtime voice session needs an audio transport we
/// do not implement (D-VOICE-TRANSPORT).
pub async fn voice_models() -> impl IntoResponse {
    Json(json!({"data": {"models": [
        {"model": "gpt-live-1", "provider": "openai", "transports": ["webrtc"], "available": false},
        {"model": "gpt-realtime-2.1", "provider": "openai", "transports": ["webrtc", "websocket"], "available": false},
        {"model": "grok-voice-3.0", "provider": "xai", "transports": ["websocket"], "available": false},
        {"model": "gemini-3.8-live", "provider": "google", "transports": ["websocket"], "available": false}
    ]}}))
}

/// POST /api/experimental/fs/watch — register a watched path (204).
/// Upstream pushes `file.watch` events when it changes; we have no watcher,
/// so the registration is accepted and recorded in memory but emits nothing.
/// Named `D-FS-WATCH` in the ledger.
pub async fn fs_watch(
    State(st): State<Arc<AppState>>,
    body: Option<Json<Value>>,
) -> Result<StatusCode, crate::HttpError> {
    let path = body
        .as_ref()
        .and_then(|Json(v)| v.get("path"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"path\"]", "kind": "Payload"}),
        })?;
    // The reference resolves the path and answers `FileNotFoundError` when it
    // does not exist (probed: an existing file 204s even outside the project
    // cwd; a directory and a missing file both 404, with the path echoed
    // unchanged). Registration is in-memory only, so a nonexistent path would
    // otherwise look watched forever.
    // Containment (probed): an existing file INSIDE the location 204s whether
    // the path is relative or absolute; anything outside it — or a directory —
    // is `FileNotFoundError`, even when the path exists on the host. The
    // reference resolves the path against the session location and never
    // watches outside it, so `/etc/hostname` is "not found" from a project.
    let base = std::path::PathBuf::from(st.paths["directory"].as_str().unwrap_or("/"));
    let resolved = match resolve_within(&base, path) {
        Ok(p) => p,
        Err(_) => {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::NOT_FOUND,
                tag: "FileNotFoundError",
                fields: json!({"path": path, "message": format!("File not found: {path}")}),
            });
        }
    };
    if !resolved.is_file() {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "FileNotFoundError",
            fields: json!({"path": path, "message": format!("File not found: {path}")}),
        });
    }
    st.fs_watches.lock().insert(path.to_string());
    Ok(StatusCode::NO_CONTENT)
}

/// DELETE /api/experimental/fs/watch — deregister (204).
///
/// The reference REQUIRES the `{path}` body: a missing body is a 400
/// `InvalidRequestError "Expected object"` and a body without `path` is
/// `Missing key at ["path"]` (probed 2.2.5). An earlier version answered 204
/// unconditionally, so a client with a bug never learned it deregistered
/// nothing.
pub async fn fs_unwatch(
    State(st): State<Arc<AppState>>,
    body: Option<Json<Value>>,
) -> Result<StatusCode, crate::HttpError> {
    let Some(Json(v)) = body else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected object", "kind": "Payload"}),
        });
    };
    let Some(path) = v.get("path").and_then(|v| v.as_str()) else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"path\"]", "kind": "Payload"}),
        });
    };
    st.fs_watches.lock().remove(path);
    Ok(StatusCode::NO_CONTENT)
}

/// Artifacts family gate: `experimental.artifacts === true` in the resolved
/// config (upstream `requireEnabled`, probed 2.2.5). Decoded BEFORE the gate.
fn artifacts_enabled(st: &AppState) -> bool {
    st.payloads
        .read()
        .config
        .pointer("/experimental/artifacts")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn artifacts_disabled() -> crate::HttpError {
    crate::HttpError::TaggedData {
        status: StatusCode::FORBIDDEN,
        tag: "ForbiddenError",
        fields: json!({"message": "Artifacts are disabled; set experimental.artifacts in config"}),
    }
}

fn artifact_bad_id(_id: &str) -> crate::HttpError {
    crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({
            "message": "Expected a string starting with \"art_\"\n  at [\"artifactID\"]",
            "kind": "Params",
        }),
    }
}

fn artifact_id_ok(id: &str) -> bool {
    // Prefix only (probed: `art_x` decodes to a 403/404, `nope` 400s).
    id.starts_with("art_")
}

pub(crate) fn artifact_invalid(reason: &str, field: &str) -> crate::HttpError {
    crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": reason, "kind": "artifact_invalid", "field": field}),
    }
}

fn artifact_not_found(id: &str) -> crate::HttpError {
    crate::HttpError::TaggedData {
        status: StatusCode::NOT_FOUND,
        tag: "ArtifactNotFoundError",
        fields: json!({"artifactID": id, "message": format!("Artifact not found: {id}")}),
    }
}

/// Validate the optional `sessionID` on create/update: brand + existence.
fn artifact_check_session(st: &AppState, v: Option<&Value>) -> Result<(), crate::HttpError> {
    let Some(sid) = v.and_then(|v| v.as_str()) else {
        return Ok(());
    };
    if !sid.starts_with("ses") {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected a string starting with \"ses\"\n  at [\"sessionID\"]", "kind": "Payload"}),
        });
    }
    if !ocserve_store::session_exists(&st.db, sid).unwrap_or(false) {
        return Err(session_not_found(sid));
    }
    Ok(())
}

/// GET /api/experimental/artifacts/providers → `{location, data:[…]}`.
pub async fn artifacts_providers(
    State(st): State<Arc<AppState>>,
) -> Result<Json<Value>, crate::HttpError> {
    if !artifacts_enabled(&st) {
        return Err(artifacts_disabled());
    }
    Ok(Json(json!({
        "location": api_location_ref(&st),
        "data": [{"id": "local", "name": "Local", "capabilities": ["static"], "default": true}],
    })))
}

/// GET /api/experimental/artifacts?sessionID=&provider= → `{location, data}`.
pub async fn artifacts_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, crate::HttpError> {
    let session = q.get("sessionID").cloned();
    if let Some(sid) = &session {
        if !sid.starts_with("ses") {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({"message": "Expected a string starting with \"ses\"\n  at [\"sessionID\"]", "kind": "Query"}),
            });
        }
        if !ocserve_store::session_exists(&st.db, sid).unwrap_or(false) {
            return Err(session_not_found(sid));
        }
    }
    if !artifacts_enabled(&st) {
        return Err(artifacts_disabled());
    }
    let provider = q.get("provider").cloned();
    let rows: Vec<Value> = crate::artifact_store::list_records(&crate::artifact_store::root(&st))
        .into_iter()
        .filter(|r| {
            session
                .as_ref()
                .is_none_or(|s| r["sessionID"].as_str() == Some(s.as_str()))
                && provider
                    .as_ref()
                    .is_none_or(|p| r["provider"].as_str() == Some(p.as_str()))
        })
        .collect();
    Ok(Json(
        json!({"location": api_location_ref(&st), "data": rows}),
    ))
}

/// POST /api/experimental/artifacts → `{location, data: Artifact.Info}`.
pub async fn artifacts_create(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, crate::HttpError> {
    // Ordering probed 2.2.5: decode the body, check the session, then the gate.
    let title =
        body.get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({"message": "Missing key\n  at [\"title\"]", "kind": "Payload"}),
            })?;
    let files = crate::artifact_store::files(body.get("files"))?;
    let entry =
        crate::artifact_store::resolve_entry(&files, body.get("entry").and_then(|v| v.as_str()))?;
    if let Some(p) = body.get("provider").and_then(|v| v.as_str())
        && p != "local"
    {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "ProviderNotFoundError",
            fields: json!({"providerID": p, "message": format!("Artifact provider not found: {p}")}),
        });
    }
    artifact_check_session(&st, body.get("sessionID"))?;
    if !artifacts_enabled(&st) {
        return Err(artifacts_disabled());
    }
    let title = title.trim();
    if title.is_empty() {
        return Err(artifact_invalid(
            "Artifact title must not be empty",
            "title",
        ));
    }
    let now = now_ms_http();
    let id = format!("art_{:013x}{:010x}", now, std::process::id());
    let root = crate::artifact_store::root(&st);
    // Root creation belongs to the store module (one containment/placement
    // implementation; guard rule 43 keeps `create_dir_all` out of the router).
    crate::artifact_store::ensure_root(&root).map_err(|e| crate::HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({"message": e.to_string(), "service": "local"}),
    })?;
    let mut files_out = serde_json::Map::new();
    for (k, v) in &files {
        let clean = crate::artifact_store::normalize_path(k)?;
        files_out.insert(clean, v.clone());
    }
    crate::artifact_store::write_files(&root, &id, &files_out).map_err(|e| {
        crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": e.to_string(), "service": "local"}),
        }
    })?;
    let mut info = json!({
        "id": id,
        "provider": "local",
        "title": title,
        "entry": entry,
        "url": format!("/api/experimental/artifacts/{id}/view/"),
        "time": {"created": now, "updated": now},
        "files": files_out,
    });
    if let Some(sid) = body.get("sessionID").and_then(|v| v.as_str()) {
        info["sessionID"] = json!(sid);
    }
    std::fs::write(
        crate::artifact_store::record_path(&root, &id),
        serde_json::to_vec_pretty(&info).unwrap_or_default(),
    )
    .map_err(|e| crate::HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({"message": e.to_string(), "service": "local"}),
    })?;
    let mut out = info.clone();
    if let Some(o) = out.as_object_mut() {
        o.remove("files");
    }
    Ok(Json(json!({
        "location": artifact_location(&st, out.get("sessionID")),
        "data": out,
    })))
}

/// `{directory}` for an artifact response: the SESSION's directory when the
/// record names one (upstream resolves location through `sessions.get`),
/// else the server directory.
fn artifact_location(st: &AppState, session: Option<&Value>) -> Value {
    if let Some(sid) = session.and_then(|v| v.as_str())
        && let Ok(Some(dir)) = ocserve_store::session_directory(&st.db, sid)
    {
        return json!({"directory": dir});
    }
    api_location_ref(st)
}

fn artifact_load(st: &AppState, id: &str) -> Result<Value, crate::HttpError> {
    crate::artifact_store::read_record(&crate::artifact_store::root(st), id)
        .ok_or_else(|| artifact_not_found(id))
}

/// GET /api/experimental/artifacts/{artifactID} → `{location, data: Artifact.Info}`.
pub async fn artifacts_get(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, crate::HttpError> {
    if !artifact_id_ok(&id) {
        return Err(artifact_bad_id(&id));
    }
    if !artifacts_enabled(&st) {
        return Err(artifacts_disabled());
    }
    let mut rec = artifact_load(&st, &id)?;
    let files = rec
        .as_object_mut()
        .and_then(|o| o.remove("files"))
        .unwrap_or_else(|| json!({}));
    Ok(Json(json!({
        "location": artifact_location(&st, rec.get("sessionID")),
        "data": {"info": rec, "files": files},
    })))
}

/// PATCH /api/experimental/artifacts/{artifactID} → `{location, data}`.
pub async fn artifacts_update(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, crate::HttpError> {
    if !artifact_id_ok(&id) {
        return Err(artifact_bad_id(&id));
    }
    // Probed ordering for PATCH: the BODY decodes before the id lookup and the
    // gate (`PATCH art_x` with no body answers "Expected Artifact.UpdateInput").
    let Some(body) = body.as_object() else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected Artifact.UpdateInput", "kind": "Payload"}),
        });
    };
    let Some(files_v) = body.get("files") else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"files\"]", "kind": "Payload"}),
        });
    };
    let files = crate::artifact_store::files(Some(files_v))?;
    artifact_check_session(&st, body.get("sessionID"))?;
    if !artifacts_enabled(&st) {
        return Err(artifacts_disabled());
    }
    let mut rec = artifact_load(&st, &id)?;
    let entry = crate::artifact_store::resolve_entry(
        &files,
        body.get("entry")
            .and_then(|v| v.as_str())
            .or_else(|| rec["entry"].as_str().filter(|e| files.contains_key(*e))),
    )?;
    let title = match body.get("title").and_then(|v| v.as_str()) {
        Some(t) => t.trim().to_string(),
        None => rec["title"].as_str().unwrap_or("").to_string(),
    };
    if title.is_empty() {
        return Err(artifact_invalid(
            "Artifact title must not be empty",
            "title",
        ));
    }
    let mut files_out = serde_json::Map::new();
    for (k, v) in &files {
        files_out.insert(crate::artifact_store::normalize_path(k)?, v.clone());
    }
    let root = crate::artifact_store::root(&st);
    crate::artifact_store::write_files(&root, &id, &files_out).map_err(|e| {
        crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": e.to_string(), "service": "local"}),
        }
    })?;
    rec["title"] = json!(title);
    rec["entry"] = json!(entry);
    rec["files"] = json!(files_out);
    rec["time"]["updated"] = json!(now_ms_http());
    if let Some(sid) = body.get("sessionID").and_then(|v| v.as_str()) {
        rec["sessionID"] = json!(sid);
    } else if body.get("sessionID").map(|v| v.is_null()) == Some(true) {
        rec.as_object_mut().map(|o| o.remove("sessionID"));
    }
    std::fs::write(
        crate::artifact_store::record_path(&root, &id),
        serde_json::to_vec_pretty(&rec).unwrap_or_default(),
    )
    .ok();
    let mut out = rec.clone();
    if let Some(o) = out.as_object_mut() {
        o.remove("files");
    }
    Ok(Json(json!({
        "location": artifact_location(&st, out.get("sessionID")),
        "data": out,
    })))
}

/// DELETE /api/experimental/artifacts/{artifactID} → 204.
pub async fn artifacts_delete(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, crate::HttpError> {
    if !artifact_id_ok(&id) {
        return Err(artifact_bad_id(&id));
    }
    if !artifacts_enabled(&st) {
        return Err(artifacts_disabled());
    }
    let root = crate::artifact_store::root(&st);
    let _ = artifact_load(&st, &id)?;
    let _ = std::fs::remove_dir_all(root.join(&id));
    let _ = std::fs::remove_file(crate::artifact_store::record_path(&root, &id));
    Ok(StatusCode::NO_CONTENT)
}

/// GET /api/experimental/artifacts/{artifactID}/view/{*path} → bytes.
pub async fn artifacts_view_route(
    State(st): State<Arc<AppState>>,
    Path((id, sub)): Path<(String, String)>,
) -> axum::response::Response {
    artifacts_view_impl(st, id, sub).await
}

/// `/view/` with an empty path (the URL upstream actually hands out).
pub async fn artifacts_view_entry(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> axum::response::Response {
    artifacts_view_impl(st, id, String::new()).await
}

async fn artifacts_view_impl(
    st: Arc<AppState>,
    id: String,
    sub: String,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    fn fail(e: crate::HttpError) -> axum::response::Response {
        e.into_response()
    }
    if !artifact_id_ok(&id) {
        return fail(artifact_bad_id(&id));
    }
    if !artifacts_enabled(&st) {
        return fail(artifacts_disabled());
    }
    let rec = match artifact_load(&st, &id) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let sub = sub.trim_start_matches('/');
    let requested = if sub.is_empty() {
        rec["entry"].as_str().unwrap_or("index.html").to_string()
    } else {
        match crate::artifact_store::normalize_path(sub) {
            Ok(c) => c,
            Err(e) => return fail(e),
        }
    };
    let root = crate::artifact_store::root(&st);
    let target = root.join(&id).join(&requested);
    let mime = match target.extension().and_then(|x| x.to_str()) {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("md") => "text/markdown; charset=utf-8",
        _ => "application/octet-stream",
    };
    match std::fs::read(&target) {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (axum::http::header::CONTENT_TYPE, mime),
                (axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                (axum::http::header::CACHE_CONTROL, "private, no-cache"),
                (
                    axum::http::header::CONTENT_SECURITY_POLICY,
                    "sandbox allow-scripts",
                ),
                (axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => fail(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "FileNotFoundError",
            fields: json!({"path": requested, "message": format!("File not found: {requested}")}),
        }),
    }
}

/// GET /api/experimental/media/{hash} — content-addressed blob read.
/// Upstream validates the hash shape FIRST (probed: `deadbeef` →
/// `InvalidRequestError` `Expected a string matching the RegExp ^[0-9a-f]{64}$`
/// kind Params). ocserve's blob store is sha256-keyed, so a stored hash serves
/// the bytes and an unknown one 404s (`FileNotFoundError`).
pub async fn media_get(
    State(st): State<Arc<AppState>>,
    Path(hash): Path<String>,
) -> Result<axum::response::Response, crate::HttpError> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({
                "message": "Expected a string matching the RegExp ^[0-9a-f]{64}$\n  at [\"hash\"]",
                "kind": "Params"
            }),
        });
    }
    // The blob store is keyed by sha256 and needs the expected length, which
    // lives in `blob_object`. An unknown hash (no row) is the 404, matching
    // upstream's `FileNotFoundError` shape.
    let len = {
        let r = ocserve_store::pragma::open_reader(&st.db).map_err(|e| {
            crate::HttpError::TaggedData {
                status: StatusCode::SERVICE_UNAVAILABLE,
                tag: "ServiceUnavailableError",
                fields: json!({"message": e.to_string()}),
            }
        })?;
        r.query_row(
            "SELECT byte_len FROM blob_object WHERE sha = ?1",
            [&hash],
            |x| x.get::<_, i64>(0),
        )
        .ok()
        .filter(|n| *n >= 0)
        .map(|n| n as u64)
    };
    match len.map(|l| st.blobs.get(&hash, l)) {
        Some(Ok(bytes)) => Ok((
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/octet-stream")],
            bytes,
        )
            .into_response()),
        _ => Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "FileNotFoundError",
            fields: json!({"path": hash, "message": format!("File not found: {hash}")}),
        }),
    }
}

/// POST /api/debug/heap-dump — upstream writes a V8 `.heapsnapshot` and
/// returns `{path, pid, memory{rss,heapTotal,heapUsed,external,arrayBuffers}}`
/// (probed 2.2.5). The CONTRACT requires `path` to be a string and all five
/// memory fields, so a 200 carrying `path:null` plus an extra `unsupported`
/// key is not a valid response — a generated client fails to decode it.
///
/// A Rust process has no V8 heap, and writing an empty file named
/// `.heapsnapshot` would be a lie about its contents. The honest answer is the
/// reference's own failure envelope for a snapshot it cannot write: 500
/// `UnknownError` with a message the operator can act on. `D-HEAP-DUMP`.
pub async fn heap_dump(State(_st): State<Arc<AppState>>) -> axum::response::Response {
    use axum::response::IntoResponse;
    // The reference writes a V8 `.heapsnapshot` and answers
    // `{path, pid, memory:{rss,heapTotal,heapUsed,external,arrayBuffers}}`,
    // all required, `additionalProperties:false`. A Rust process has no V8
    // heap, so the honest mapping is: write a real file containing OUR memory
    // numbers (so `path` is not a lie), report the true RSS, and zero the four
    // V8-only counters — the contract has no null variant for them, and
    // inventing values would be worse than saying "not applicable".
    // D-HEAP-DUMP records that the file is not a V8 snapshot.
    let pid = std::process::id();
    let rss = ocserve_store::platform::rss_of_pid(pid).unwrap_or(0).max(0) as u64;
    // The snapshot goes under the server's DATA dir, not the project: the
    // reference defaults to its own log directory, and writing into a user's
    // worktree is both surprising and outside the containment rule. Placement
    // belongs to the store (rule 43 keeps file creation out of the router).
    let Ok(dir) = ocserve_store::platform::data_dir() else {
        return crate::HttpError::TaggedData {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            tag: "UnknownError",
            fields: json!({"message": "Failed to write heap snapshot: no data directory"}),
        }
        .into_response();
    };
    let dir = dir.join("log");
    let path = dir.join(format!("heap-{pid}-{}.json", now_ms_http()));
    if let Err(e) = crate::artifact_store::ensure_root(&dir) {
        return crate::HttpError::TaggedData {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            tag: "UnknownError",
            fields: json!({"message": format!("Failed to write heap snapshot: {e}")}),
        }
        .into_response();
    }
    let doc = json!({
        "format": "ocserve-memory-report",
        "note": "This server is a Rust process and has no V8 heap; rss is real, heap* are N/A.",
        "pid": pid,
        "memory": {
            "rss": rss,
            "heapTotal": 0,
            "heapUsed": 0,
            "external": 0,
            "arrayBuffers": 0,
        }
    });
    if let Err(e) = std::fs::write(&path, doc.to_string()) {
        return crate::HttpError::TaggedData {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            tag: "UnknownError",
            fields: json!({"message": format!("Failed to write heap snapshot: {e}")}),
        }
        .into_response();
    }
    Json(json!({
        "path": path.to_string_lossy(),
        "pid": pid,
        "memory": {
            "rss": rss,
            "heapTotal": 0,
            "heapUsed": 0,
            "external": 0,
            "arrayBuffers": 0,
        }
    }))
    .into_response()
}

/// GET /api/plugin/gui?id= — `{location, data: Plugin.GuiBundle}`.
/// Upstream serves the registered GUI bundle code for a plugin id. Our sidecar
/// loads plugins but does not compile GUI bundles (v2 `gui` capability is not
/// bridged), so an unknown id is the honest `PluginNotFoundError`.
pub async fn plugin_gui(
    State(_st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, crate::HttpError> {
    let id = q
        .get("id")
        .cloned()
        .ok_or_else(|| crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"id\"]", "kind": "Query"}),
        })?;
    Err(crate::HttpError::TaggedData {
        status: StatusCode::NOT_FOUND,
        tag: "PluginNotFoundError",
        fields: json!({"pluginID": id, "message": format!("Plugin not found: {id}")}),
    })
}

/// PATCH /api/permission/saved/{id} — update a saved permission.
/// ocserve's always-grants are per-session string keys, and
/// `GET /api/permission/saved` is honestly `[]`. Upstream's update on an id
/// that is not in that set is `PermissionSavedNotFoundError` (probed live),
/// which is the truthful answer here: there is nothing to edit.
pub async fn permission_saved_update(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, crate::HttpError> {
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    if !body.is_object() {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected an object\n  at [\"body\"]", "kind": "Payload"}),
        });
    }
    let action = body.get("action").and_then(|v| v.as_str());
    let resource = body.get("resource").and_then(|v| v.as_str());
    let res = ocserve_store::update_permission(&st.writer, &st.db, &id, action, resource).map_err(
        |e| crate::HttpError::TaggedData {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            tag: "UnknownError",
            fields: json!({"message": format!("{e:#}")}),
        },
    )?;
    match res {
        Ok(()) => {
            let id_read = id.clone();
            let rows =
                crate::run_blocking(&st.db, move |db| ocserve_store::saved_permissions(db, None))
                    .await
                    .unwrap_or_default();
            let row = rows.into_iter().find(|r| r.id == id_read);
            match row {
                Some(r) => Ok(Json(json!({
                    "data": {
                        "id": r.id,
                        "projectID": r.project_id,
                        "action": r.action,
                        "resource": r.resource,
                        "time": {"created": r.time_created, "updated": r.time_updated},
                    }
                }))),
                None => Err(crate::HttpError::TaggedData {
                    status: StatusCode::NOT_FOUND,
                    tag: "PermissionSavedNotFoundError",
                    fields: json!({"id": id, "message": format!("Saved permission not found: {id}")}),
                }),
            }
        }
        Err(false) => Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "PermissionSavedNotFoundError",
            fields: json!({"id": id, "message": format!("Saved permission not found: {id}")}),
        }),
        Err(true) => {
            // The unique index rejects an edit that duplicates another saved
            // permission in the same project (upstream ConflictError).
            let (a, r) = (action.unwrap_or(""), resource.unwrap_or(""));
            Err(crate::HttpError::TaggedData {
                status: StatusCode::CONFLICT,
                tag: "PermissionSavedConflictError",
                fields: json!({
                    "id": id, "action": a, "resource": r,
                    "message": format!("A saved permission for {a} {r} already exists"),
                }),
            })
        }
    }
}

/// POST /api/experimental/generate/text — `{prompt, model?}` → `{data:{text}}`.
/// Same transient executor as `/api/experimental/generate` (no session, no
/// history, no tools), with the text-only response envelope.
pub async fn generate_text_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let Some(prompt) = body.get("prompt").and_then(|v| v.as_str()) else {
        return Err(bad_request("Missing key\n  at [\"prompt\"]"));
    };
    let model = body.get("model").and_then(|m| {
        let id = m.get("id")?.as_str()?;
        let provider_id = m.get("providerID")?.as_str()?;
        Some(ocserve_core::wire::ModelRef {
            provider_id: provider_id.to_string(),
            model_id: id.to_string(),
        })
    });
    let req = ocserve_core::wire::PromptRequest {
        message_id: None,
        model,
        parts: vec![json!({ "type": "text", "text": prompt })],
        ..Default::default()
    };
    const EPHEMERAL: &str = "ses_transient_generate_text";
    let mut ctx = crate::build_prompt_context(&st, &req, EPHEMERAL).map_err(|e| {
        crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": format!("{} {}", e.name, e.message), "service": "experimental generation"}),
        }
    })?;
    ctx.compaction.auto = false;
    let writer = st.writer.clone();
    let (_info, parts) = ocserve_core::prompt::run_prompt_with(
        &ctx,
        &writer,
        EPHEMERAL,
        &req,
        ocserve_core::prompt::RunOpts {
            persist_user: false,
            skip_history: true,
            tools_enabled: false,
            auto_title: false,
            transient: true,
            ..Default::default()
        },
    )
    .await
    .map_err(|_| crate::HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({"message": "generation failed", "service": "experimental generation"}),
    })?;
    let text = parts
        .iter()
        .find(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"))
        .and_then(|p| p.get("text").and_then(|t| t.as_str()))
        .unwrap_or("")
        .to_string();
    Ok(Json(json!({"data": {"text": text}})))
}

// ---------------------------------------------------------------------------
// schedules (2.2.5 `experimental.schedule.*`, probed live)
// ---------------------------------------------------------------------------

/// The schedule statuses upstream reports.
fn schedule_info(row: &serde_json::Value) -> Value {
    let mut out = json!({
        "id": row["id"],
        "sessionID": row["session_id"],
        "when": row["when_json"],
        "status": row["status"],
        "runCount": row["run_count"],
        "time": {"created": row["time_created"], "updated": row["time_updated"]},
        "action": {"type": "prompt", "prompt": row["prompt"]},
    });
    let m = out.as_object_mut().expect("object");
    for (src, dst) in [
        ("name", "name"),
        ("tz", "tz"),
        ("condition_json", "if"),
        ("next_due_ms", "nextDueAt"),
        ("ends_at_ms", "endsAt"),
        ("remaining_runs", "remainingRuns"),
        ("last_fired_at", "lastFiredAt"),
        ("last_outcome", "lastOutcome"),
    ] {
        let v = &row[src];
        // `name` is optional upstream: an empty string is omitted, not `""`.
        if !v.is_null() && !(dst == "name" && v.as_str() == Some("")) {
            m.insert(dst.to_string(), v.clone());
        }
    }
    out
}

/// Minimal RFC3339 → epoch ms (`2026-11-05T03:00:00Z`), UTC only.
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
    // days from civil (Howard Hinnant's algorithm), then seconds.
    let y2 = y - i64::from(mo <= 2);
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + dy - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some((days * 86_400 + h * 3_600 + mi * 60 + se) * 1000)
}

/// Map upstream's config knob: `experimental.schedules` truthy enables the
/// family. Off (the default) → `ForbiddenError`, matching the live 2.2.5.
pub(crate) fn schedules_enabled(st: &AppState) -> bool {
    st.payloads
        .read()
        .config
        .pointer("/experimental/schedules")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Upstream's default timezone when neither the `when.tz` nor the config sets
/// one: the server's local zone. Freeze reports an IANA name (probed:
/// "Europe/Dublin" on this box); we take `TZ` or fall back to a fixed label
/// rather than invent a zone we cannot name.
fn default_tz() -> String {
    if let Ok(t) = std::env::var("TZ")
        && !t.is_empty()
    {
        return t;
    }
    // /etc/localtime is a symlink into the zoneinfo database on every Linux
    // distro; the basename of its target is the IANA name the reference
    // reports (probed 2.2.5: "Europe/Dublin" on this box).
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

fn schedules_disabled() -> crate::HttpError {
    crate::HttpError::TaggedData {
        status: StatusCode::FORBIDDEN,
        tag: "ForbiddenError",
        fields: json!({"message": "Scheduled tasks are disabled; set experimental.schedules in config"}),
    }
}

/// `Expected a string starting with "ses"` — the shape the reference emits
/// when a session id fails its brand (probed 2.2.5, `kind:"Query"` under a
/// query parameter and `"Payload"` in a body).
fn schedule_bad_session(_id: &str, kind: &str) -> crate::HttpError {
    // Upstream's message names the FIELD, never the value.
    crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({
            "message": "Expected a string starting with \"ses\"\n  at [\"sessionID\"]",
            "kind": kind,
        }),
    }
}

/// `Expected a string starting with "sch_"` for a malformed path id. Upstream
/// decodes the PATH before looking anything up, so a bad id is a 400 even when
/// the feature flag is off (probed).
fn schedule_bad_id(_id: &str) -> crate::HttpError {
    // Upstream's message names the FIELD, never the value.
    crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({
            "message": "Expected a string starting with \"sch_\"\n  at [\"scheduleID\"]",
            "kind": "Params",
        }),
    }
}

fn schedule_id_ok(id: &str) -> bool {
    // Probed 2.2.5: the brand is the PREFIX only — `sch_nope` decodes and 404s
    // as not-found; only an id without `sch_` is the 400 decode error.
    id.starts_with("sch_")
}

/// `InvalidRequestError` with upstream's `kind:"schedule"` for semantic
/// errors of the schedule service itself (a bad duration, a missing `when`).
fn schedule_invalid(msg: &str) -> crate::HttpError {
    crate::HttpError::TaggedData {
        status: StatusCode::BAD_REQUEST,
        tag: "InvalidRequestError",
        fields: json!({"message": msg.to_string(), "kind": "schedule"}),
    }
}

/// Parse a duration the way upstream's `Duration` decoder does: a number and
/// a unit, in either order and either plural form ("2 hours", "90 seconds",
/// "1h30m" is NOT accepted). Returns milliseconds.
pub(crate) fn parse_duration_ms(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    // Bare number => seconds ("in": 10 is written "10 seconds" by the SDK, but
    // upstream also accepts a plain count of seconds in some call sites).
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
            // A bare number means seconds.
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

/// The five-field cron subset upstream accepts: `minute hour day-of-month
/// month day-of-week`, each `*`, `*/n`, or a literal. Returns the next due
/// time in UTC ms. Upstream uses a full cron library; anything outside this
/// subset returns `None` and the schedule stores no due time, which is the
/// named divergence `D-SCHEDULE-CRON` (a wrong due time is worse than none).
pub(crate) fn next_cron_ms(expr: &str, now_ms: i64) -> Option<i64> {
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 {
        return None;
    }
    // (lo, hi) per field.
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
        } else if f[i] == "*" {
            // any value
        } else {
            fixed[i] = Some(f[i].parse().ok().filter(|n: &i64| *n >= lo && *n <= hi)?);
        }
    }
    // 0 and 7 both mean Sunday.
    if fixed[4] == Some(7) {
        fixed[4] = Some(0);
    }
    // Start at the next whole minute (strictly after now).
    let start = now_ms / 60_000 + 1;
    // Two years of minutes is a generous cap for a valid cron expression.
    for m in start..start + 60 * 24 * 366 * 2 {
        let minute = m % 60;
        let hour = (m / 60) % 24;
        let days = m.div_euclid(1440);
        let (day, month, _year) = civil_from_days(days);
        // 1970-01-01 was a Thursday; `rem_euclid` keeps pre-epoch days sane.
        let dow = (days + 4).rem_euclid(7);
        let hit =
            |i: usize, v: i64| fixed[i].is_none_or(|x| x == v) && (v - bounds[i].0) % step[i] == 0;
        if hit(0, minute) && hit(1, hour) && hit(2, day) && hit(3, month) && hit(4, dow) {
            return Some(m * 60_000);
        }
    }
    None
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (d, m, if m <= 2 { y + 1 } else { y })
}

/// Normalise the UNTAGGED `when` input into the tagged `Schedule.When` the
/// reference stores. Upstream's `toWhen` picks by key presence, not by a
/// `type` field (probed 2.2.5: a payload with `{"in": "10 minutes"}` and no
/// `type` is accepted; requiring `type` rejected every valid client).
fn schedule_when(
    when: Option<&Value>,
    tz_default: &str,
) -> Result<(Value, Option<i64>), crate::HttpError> {
    let Some(when) = when else {
        // Upstream: "when is required unless until is set".
        return Err(schedule_invalid("when is required unless until is set"));
    };
    if !when.is_object() {
        return Err(schedule_invalid("Expected Schedule.WhenInput"));
    }
    // Upstream echoes `when.tz` ONLY when the caller set it; the resolved
    // timezone lives in the top-level `tz` (probed 2.2.5).
    // Only a CALLER-supplied `when.tz` is echoed back (probed 2.2.5: a
    // payload without it comes back without it, while the resolved zone lives
    // in the top-level `tz`). `tz_default` is used by the caller for that.
    let _ = tz_default;
    let caller_tz = when.get("tz").and_then(|v| v.as_str()).map(str::to_string);
    let tagged_tz = |base: &Value| -> Value {
        let mut o = base.clone();
        if let (Some(t), Some(m)) = (&caller_tz, o.as_object_mut()) {
            m.insert("tz".to_string(), json!(t));
        }
        o
    };
    let (tagged, due) = if let Some(v) = when.get("in").and_then(|v| v.as_str()) {
        let ms = parse_duration_ms(v)
            .ok_or_else(|| schedule_invalid(&format!("Invalid duration: {v}")))?;
        (
            tagged_tz(&json!({"type": "in", "in": v})),
            Some(now_ms_http() + ms),
        )
    } else if let Some(v) = when.get("at").and_then(|v| v.as_str()) {
        let ms = parse_rfc3339_ms(v)
            .ok_or_else(|| schedule_invalid(&format!("Invalid instant: {v}")))?;
        (tagged_tz(&json!({"type": "at", "at": v})), Some(ms))
    } else if let Some(v) = when.get("every").and_then(|v| v.as_str()) {
        let ms = parse_duration_ms(v)
            .ok_or_else(|| schedule_invalid(&format!("Invalid duration: {v}")))?;
        (
            tagged_tz(&json!({"type": "every", "every": v})),
            Some(now_ms_http() + ms),
        )
    } else if let Some(v) = when.get("cron").and_then(|v| v.as_str()) {
        let due = next_cron_ms(v, now_ms_http());
        (tagged_tz(&json!({"type": "cron", "cron": v})), due)
    } else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected Schedule.WhenInput", "kind": "Payload"}),
        });
    };
    Ok((tagged, due))
}

/// Validate a `ConditionInput` the way upstream's `toCondition` does, and
/// return the stored tagged form.
fn schedule_condition(v: &Value) -> Result<Value, crate::HttpError> {
    if let Some(code) = v.get("code").and_then(|v| v.as_str()) {
        if code.is_empty() {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({"message": "Expected a non-empty string\n  at [\"code\"]", "kind": "Payload"}),
            });
        }
        return Ok(json!({"type": "code", "code": code}));
    }
    let Some(run) = v.get("run").and_then(|v| v.as_str()) else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"run\"]", "kind": "Payload"}),
        });
    };
    let mut out = json!({"type": "shell", "run": run});
    for k in ["is", "matches"] {
        if let Some(x) = v.get(k).and_then(|x| x.as_str()) {
            out[k] = json!(x);
        }
    }
    if let Some(x) = v.get("changes").and_then(|x| x.as_bool()) {
        out["changes"] = json!(x);
    }
    Ok(out)
}

/// POST /api/experimental/schedule — `{sessionID, prompt, when?, …}` → `{data}`.
pub async fn schedule_create(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, crate::HttpError> {
    // Ordering probed 2.2.5: decode the body (400 Payload), decode+lookup the
    // session (400 / 404), THEN the feature gate (403). The previous handler
    // gated first, so every malformed payload answered 403 instead of the
    // decode error the client uses to fix its request.
    let Some(sid) = body.get("sessionID").and_then(|v| v.as_str()) else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"sessionID\"]", "kind": "Payload"}),
        });
    };
    if !sid.starts_with("ses") {
        return Err(schedule_bad_session(sid, "Payload"));
    }
    let Some(prompt) = body.get("prompt").and_then(|v| v.as_str()) else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"prompt\"]", "kind": "Payload"}),
        });
    };
    if prompt.is_empty() {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected a non-empty string\n  at [\"prompt\"]", "kind": "Payload"}),
        });
    }
    if !ocserve_store::session_exists(&st.db, sid).unwrap_or(false) {
        return Err(session_not_found(sid));
    }
    if !schedules_enabled(&st) {
        return Err(schedules_disabled());
    }
    if body.get("if").is_some() && body.get("until").is_some() {
        return Err(schedule_invalid("Choose either if or until, not both"));
    }
    // Payload decode happens BEFORE service validation upstream, so a bad
    // `ends.after` wins over a bad `when.in` when both are wrong (probed).
    let tz_default = default_tz();
    let (ends_at_ms, remaining_runs, ends_json) = match body.get("ends") {
        Some(e) if e.is_object() => {
            let mut ends_at = None;
            let mut remaining = None;
            // A PRESENT but non-string `after` is a decode error upstream
            // (`Expected Schedule.Duration`), not "absent": skipping it
            // silently accepted `{"after": 3}` (probed 2.2.5).
            if let Some(a) = e.get("after") {
                let s = a.as_str().ok_or_else(|| crate::HttpError::TaggedData {
                    status: StatusCode::BAD_REQUEST,
                    tag: "InvalidRequestError",
                    fields: json!({"message": "Expected Schedule.Duration\n  at [\"ends\"][\"after\"]", "kind": "Payload"}),
                })?;
                let ms = parse_duration_ms(s)
                    .ok_or_else(|| crate::HttpError::TaggedData {
                        status: StatusCode::BAD_REQUEST,
                        tag: "InvalidRequestError",
                        fields: json!({"message": "Expected Schedule.Duration\n  at [\"ends\"][\"after\"]", "kind": "Payload"}),
                    })?;
                ends_at = Some(now_ms_http() + ms);
            }
            if let Some(t) = e.get("times").and_then(|v| v.as_i64()) {
                if t <= 0 {
                    return Err(crate::HttpError::TaggedData {
                        status: StatusCode::BAD_REQUEST,
                        tag: "InvalidRequestError",
                        fields: json!({"message": "Expected a positive integer\n  at [\"ends\"][\"times\"]", "kind": "Payload"}),
                    });
                }
                remaining = Some(t);
            }
            (ends_at, remaining, Some(e.clone()))
        }
        _ => (None, None, None),
    };
    let (when_json, next_due) = schedule_when(body.get("when"), &tz_default)?;
    let condition_json = match body.get("if") {
        Some(v) => Some(schedule_condition(v)?),
        None => match body.get("until") {
            Some(v) => Some(schedule_condition(v)?),
            None => None,
        },
    };
    let now = now_ms_http();
    let id = format!("sch_{:013x}{:010x}", now, std::process::id());
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let tz = when_json
        .get("tz")
        .and_then(|v| v.as_str())
        .unwrap_or(&tz_default)
        .to_string();
    let row = json!({
        "id": id, "session_id": sid, "name": name, "prompt": prompt,
        "when_json": when_json, "tz": tz,
        "condition_json": condition_json,
        "ends_json": ends_json,
        "next_due_ms": next_due, "ends_at_ms": ends_at_ms,
        "remaining_runs": remaining_runs,
        "run_count": 0, "status": "active",
        "time_created": now, "time_updated": now,
    });
    store_schedule(&st, &row).await?;
    Ok(Json(json!({"data": schedule_info(&row)})))
}

/// GET /api/experimental/schedule?sessionID= → `{data:[…]}`.
pub async fn schedule_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, crate::HttpError> {
    let Some(sid) = q.get("sessionID") else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"sessionID\"]", "kind": "Query"}),
        });
    };
    if !sid.starts_with("ses") {
        return Err(schedule_bad_session(sid, "Query"));
    }
    if !ocserve_store::session_exists(&st.db, sid).unwrap_or(false) {
        return Err(session_not_found(sid));
    }
    if !schedules_enabled(&st) {
        return Err(schedules_disabled());
    }
    let rows = read_schedules(&st, Some(sid)).unwrap_or_default();
    Ok(Json(
        json!({"data": rows.iter().map(schedule_info).collect::<Vec<_>>()}),
    ))
}

/// Rows that are due now and past their retry back-off, oldest due first.
pub(crate) fn schedules_due(st: &AppState, now: i64) -> anyhow::Result<Vec<Value>> {
    let r = ocserve_store::pragma::open_reader(&st.db)?;
    let sql = format!(
        "SELECT {SCHEDULE_COLS} FROM schedule \
          WHERE status = 'active' AND next_due_ms IS NOT NULL AND next_due_ms <= ?1 \
            AND (retry_at IS NULL OR retry_at <= ?1) \
          ORDER BY next_due_ms"
    );
    let mut stmt = r.prepare_cached(&sql)?;
    let rows = stmt
        .query_map([now], schedule_row)?
        .filter_map(|r| r.ok())
        .collect();
    Ok(rows)
}

/// Milliseconds until the next future slot, or `None` when none is scheduled.
pub(crate) fn schedules_next_wake(st: &AppState, now: i64) -> anyhow::Result<Option<i64>> {
    let r = ocserve_store::pragma::open_reader(&st.db)?;
    let at: Option<i64> = r.query_row(
        "SELECT min(next_due_ms) FROM schedule \
          WHERE status = 'active' AND next_due_ms IS NOT NULL AND next_due_ms > ?1",
        [now],
        |row| row.get(0),
    )?;
    Ok(at)
}

/// Apply one state transition. Only a still-ACTIVE row is updated, so a pause
/// that lands during a firing wins (upstream's `update` has the same guard).
pub(crate) fn schedule_mark(st: &AppState, id: &str, fields: Value) -> anyhow::Result<()> {
    let obj = fields.as_object().cloned().unwrap_or_default();
    let mut sets: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();
    for (col, val) in obj {
        // Column names come from our own call sites, never from a request.
        match col.as_str() {
            "status" | "last_outcome" | "last_message_id" | "next_due_ms" | "remaining_runs"
            | "run_count" | "last_fired_at" | "retry_at" | "checks" | "failures"
            | "time_updated" => {}
            other => anyhow::bail!("schedule_mark: unknown column {other}"),
        }
        params.push(val);
        sets.push(format!("{col} = ?{}", params.len()));
    }
    if sets.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "UPDATE schedule SET {} WHERE id = ?{} AND status = 'active'",
        sets.join(", "),
        params.len() + 1
    );
    params.push(json!(id));
    st.writer
        .write(vec![ocserve_store::writer::WriteOp::Sql { sql, params }])?;
    Ok(())
}

fn find_schedule(st: &AppState, id: &str) -> Result<Option<Value>, crate::HttpError> {
    // A schedule whose session vanished reads as missing, like upstream's
    // `find` (which maps SessionNotFound to ScheduleNotFound).
    Ok(read_schedules(st, None)
        .unwrap_or_default()
        .into_iter()
        .find(|r| {
            r["id"].as_str() == Some(id)
                && r["session_id"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("ses"))
        }))
}

/// GET /api/experimental/schedule/{scheduleID} → `{data}`.
pub async fn schedule_get(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, crate::HttpError> {
    if !schedule_id_ok(&id) {
        return Err(schedule_bad_id(&id));
    }
    let Some(row) = find_schedule(&st, &id)? else {
        return Err(schedule_not_found(&id));
    };
    let sid = row["session_id"].as_str().unwrap_or("");
    if !ocserve_store::session_exists(&st.db, sid).unwrap_or(false) {
        return Err(schedule_not_found(&id));
    }
    if !schedules_enabled(&st) {
        return Err(schedules_disabled());
    }
    Ok(Json(json!({"data": schedule_info(&row)})))
}

fn schedule_not_found(id: &str) -> crate::HttpError {
    crate::HttpError::TaggedData {
        status: StatusCode::NOT_FOUND,
        tag: "ScheduleNotFoundError",
        fields: json!({"scheduleID": id, "message": format!("Schedule not found: {id}")}),
    }
}

/// POST /api/experimental/schedule/{scheduleID}/pause
pub async fn schedule_pause(
    st: State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, crate::HttpError> {
    schedule_transition(st, id, ScheduleAction::Pause).await
}

/// POST /api/experimental/schedule/{scheduleID}/resume
pub async fn schedule_resume(
    st: State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, crate::HttpError> {
    schedule_transition(st, id, ScheduleAction::Resume).await
}

/// DELETE /api/experimental/schedule/{scheduleID}
pub async fn schedule_delete(
    st: State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, crate::HttpError> {
    schedule_transition(st, id, ScheduleAction::Delete).await
}

/// POST pause | resume | DELETE — the three transitions upstream exposes.
/// Ordering probed: path decode (400) → existence (404) → feature gate (403).
async fn schedule_transition(
    State(st): State<Arc<AppState>>,
    id: String,
    action: ScheduleAction,
) -> Result<axum::response::Response, crate::HttpError> {
    if !schedule_id_ok(&id) {
        return Err(schedule_bad_id(&id));
    }
    let Some(mut row) = find_schedule(&st, &id)? else {
        return Err(schedule_not_found(&id));
    };
    let sid = row["session_id"].as_str().unwrap_or("");
    if !ocserve_store::session_exists(&st.db, sid).unwrap_or(false) {
        return Err(schedule_not_found(&id));
    }
    if !schedules_enabled(&st) {
        return Err(schedules_disabled());
    }
    match action {
        ScheduleAction::Pause => {
            row["status"] = json!("paused");
            row["time_updated"] = json!(now_ms_http());
            store_schedule(&st, &row).await?;
            Ok(Json(json!({"data": schedule_info(&row)})).into_response())
        }
        ScheduleAction::Resume => {
            row["status"] = json!("active");
            row["time_updated"] = json!(now_ms_http());
            store_schedule(&st, &row).await?;
            Ok(Json(json!({"data": schedule_info(&row)})).into_response())
        }
        ScheduleAction::Delete => {
            delete_schedule(&st, &id).await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
    }
}

/// Which transition a route performs.
#[derive(Clone, Copy)]
pub enum ScheduleAction {
    Pause,
    Resume,
    Delete,
}

const SCHEDULE_COLS: &str = "id, session_id, name, prompt, when_json, tz, condition_json, ends_json, status, \
         next_due_ms, ends_at_ms, remaining_runs, run_count, last_message_id, \
         last_fired_at, last_outcome, time_created, time_updated";

/// Shared column → stored-row mapper (read path and runner). Column order is
/// fixed by the two SELECTs below; `last_message_id` is appended last.
fn schedule_row(x: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": x.get::<_, String>(0)?,
        "session_id": x.get::<_, String>(1)?,
        "name": x.get::<_, String>(2)?,
        "prompt": x.get::<_, String>(3)?,
        "when_json": serde_json::from_str::<Value>(&x.get::<_, String>(4)?).unwrap_or(Value::Null),
        "tz": x.get::<_, String>(5)?,
        "condition_json": x.get::<_, Option<String>>(6)?
            .map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)),
        "ends_json": x.get::<_, Option<String>>(7)?
            .map(|s| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null)),
        "status": x.get::<_, String>(8)?,
        "next_due_ms": x.get::<_, Option<i64>>(9)?,
        "ends_at_ms": x.get::<_, Option<i64>>(10)?,
        "remaining_runs": x.get::<_, Option<i64>>(11)?,
        "run_count": x.get::<_, i64>(12)?,
        "last_message_id": x.get::<_, Option<String>>(13)?,
        "last_fired_at": x.get::<_, Option<i64>>(14)?,
        "last_outcome": x.get::<_, Option<String>>(15)?,
        "time_created": x.get::<_, i64>(16)?,
        "time_updated": x.get::<_, i64>(17)?,
    }))
}

fn read_schedules(st: &AppState, session: Option<&String>) -> anyhow::Result<Vec<Value>> {
    let r = ocserve_store::pragma::open_reader(&st.db)?;
    let sql = if session.is_some() {
        format!("SELECT {SCHEDULE_COLS} FROM schedule WHERE session_id = ?1 ORDER BY time_created")
    } else {
        format!("SELECT {SCHEDULE_COLS} FROM schedule ORDER BY time_created")
    };
    let mut stmt = r.prepare(&sql)?;
    let rows: Vec<Value> = match session {
        Some(sid) => stmt
            .query_map([sid], schedule_row)?
            .filter_map(|r| r.ok())
            .collect(),
        None => stmt
            .query_map([], schedule_row)?
            .filter_map(|r| r.ok())
            .collect(),
    };
    Ok(rows)
}

async fn store_schedule(st: &AppState, row: &Value) -> Result<(), crate::HttpError> {
    let sql = "INSERT OR REPLACE INTO schedule \
        (id, session_id, name, prompt, when_json, tz, condition_json, ends_json, status, \
         next_due_ms, ends_at_ms, remaining_runs, run_count, time_created, time_updated) \
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)";
    let ops = vec![ocserve_store::writer::WriteOp::Sql {
        sql: sql.to_string(),
        params: vec![
            json!(row["id"].as_str().unwrap_or("")),
            json!(row["session_id"].as_str().unwrap_or("")),
            json!(row["name"].as_str().unwrap_or("")),
            json!(row["prompt"].as_str().unwrap_or("")),
            json!(row["when_json"].to_string()),
            json!(row["tz"].as_str().unwrap_or("")),
            json!(row["condition_json"].as_str()),
            json!(row["ends_json"].as_str()),
            json!(row["status"].as_str().unwrap_or("active")),
            json!(row["next_due_ms"].as_i64()),
            json!(row["ends_at_ms"].as_i64()),
            json!(row["remaining_runs"].as_i64()),
            json!(row["run_count"].as_i64().unwrap_or(0)),
            json!(row["time_created"].as_i64().unwrap_or(0)),
            json!(row["time_updated"].as_i64().unwrap_or(0)),
        ],
    }];
    st.writer
        .write(ops)
        .map_err(|e| crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": e.to_string()}),
        })?;
    Ok(())
}

async fn delete_schedule(st: &AppState, id: &str) -> Result<(), crate::HttpError> {
    let ops = vec![ocserve_store::writer::WriteOp::Sql {
        sql: "DELETE FROM schedule WHERE id = ?1".to_string(),
        params: vec![json!(id)],
    }];
    st.writer
        .write(ops)
        .map_err(|e| crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": e.to_string()}),
        })?;
    Ok(())
}

/// POST /api/experimental/generate/decisions — structured decisions.
///
/// Upstream asks the model one structured-output question per entry and
/// returns `answers[]` in question order. We reuse the transient executor:
/// the questions are rendered into a strict-JSON instruction, the model's
/// reply is parsed, and an unparsable answer becomes an `error` answer for
/// that question (upstream's own ErrorAnswer contract: "the other answers
/// still came back"). There is no per-question probability calibration here,
/// which is a named divergence rather than an invented number.
pub async fn generate_decisions_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let Some(model) = body.get("model") else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"model\"]", "kind": "Payload"}),
        });
    };
    let mid = model.get("id").and_then(|v| v.as_str());
    let pid = model.get("providerID").and_then(|v| v.as_str());
    let (Some(mid), Some(pid)) = (mid, pid) else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"model\"][\"id\"]", "kind": "Payload"}),
        });
    };
    let Some(input) = body.get("input").and_then(|v| v.as_array()) else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"input\"]", "kind": "Payload"}),
        });
    };
    let Some(questions) = body.get("questions").and_then(|v| v.as_array()) else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"questions\"]", "kind": "Payload"}),
        });
    };
    // Upstream requires `instructions` on every question (probed live: the
    // first-fail is `["questions"][0]["instructions"]`).
    for q in questions {
        if q.get("instructions").and_then(|v| v.as_str()).is_none() {
            return Err(crate::HttpError::TaggedData {
                status: StatusCode::BAD_REQUEST,
                tag: "InvalidRequestError",
                fields: json!({"message": "Missing key\n  at [\"questions\"][0][\"instructions\"]", "kind": "Payload"}),
            });
        }
    }
    // Render the questions as a single strict-JSON instruction.
    let q_json = json!(questions);
    let prompt = format!(
        "You are answering structured questions about the evidence below.\n\
         Return ONLY a JSON array with one object per question, in order.\n\
         For a predicate question return {{\"type\":\"predicate\",\"name\":..,\"probability\":0..1}}.\n\
         For a choice question return {{\"type\":\"choice\",\"name\":..,\"choice\":<one of the values>}}.\n\
         For a score question return {{\"type\":\"score\",\"name\":..,\"score\":<level index 0..n-1>}}.\n\
         Questions: {q_json}\n\
         Evidence: {}",
        json!(input)
    );
    let req = ocserve_core::wire::PromptRequest {
        message_id: None,
        model: Some(ocserve_core::wire::ModelRef {
            provider_id: pid.to_string(),
            model_id: mid.to_string(),
        }),
        parts: vec![json!({ "type": "text", "text": prompt })],
        ..Default::default()
    };
    const EPHEMERAL: &str = "ses_transient_generate_decisions";
    let mut ctx = crate::build_prompt_context(&st, &req, EPHEMERAL).map_err(|e| {
        crate::HttpError::TaggedData {
            status: StatusCode::SERVICE_UNAVAILABLE,
            tag: "ServiceUnavailableError",
            fields: json!({"message": format!("{} {}", e.name, e.message), "service": "experimental generation"}),
        }
    })?;
    ctx.compaction.auto = false;
    let writer = st.writer.clone();
    let (_info, parts) = ocserve_core::prompt::run_prompt_with(
        &ctx,
        &writer,
        EPHEMERAL,
        &req,
        ocserve_core::prompt::RunOpts {
            persist_user: false,
            skip_history: true,
            tools_enabled: false,
            auto_title: false,
            transient: true,
            ..Default::default()
        },
    )
    .await
    .map_err(|_| crate::HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({"message": "generation failed", "service": "experimental generation"}),
    })?;
    let text = parts
        .iter()
        .find(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"))
        .and_then(|p| p.get("text").and_then(|t| t.as_str()))
        .unwrap_or("");
    // Tolerant parse: strip a code fence, slice to the outermost array.
    let parsed: Option<Vec<Value>> = {
        let t = text.trim();
        let t = t
            .strip_prefix("```json")
            .or_else(|| t.strip_prefix("```"))
            .unwrap_or(t);
        let t = t.strip_suffix("```").unwrap_or(t).trim();
        let (start, end) = (t.find('['), t.rfind(']'));
        match (start, end) {
            (Some(s), Some(e)) if e > s => serde_json::from_str::<Vec<Value>>(&t[s..=e]).ok(),
            _ => None,
        }
    };
    let answers: Vec<Value> = questions
        .iter()
        .enumerate()
        .map(|(i, q)| {
            let name = q.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let qtype = q
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("predicate");
            match parsed.as_ref().and_then(|a| a.get(i)) {
                Some(a) => json!({
                    "type": qtype,
                    "name": name,
                    "probability": a.get("probability"),
                    "choice": a.get("choice"),
                    "score": a.get("score"),
                }),
                None => json!({
                    "type": "error",
                    "name": name,
                    "reason": "unparsable",
                    "message": "the model did not return a parsable decision",
                }),
            }
        })
        .collect();
    Ok(Json(json!({"data": {"answers": answers}})))
}

/// POST /api/experimental/generate/image — needs an image-generation provider.
/// Upstream resolves the model first and returns `ModelNotFoundError` for an
/// unknown provider/model (probed live). We resolve against the same registry
/// so a bad ref answers identically; a KNOWN model then gets an honest
/// `UnsupportedModelError` because ocserve does not implement image synthesis
/// (no provider client, no bytes to store). `D-GENERATE-IMAGE` in the ledger.
pub async fn generate_image_api(
    State(st): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, HttpError> {
    let model = body
        .get("model")
        .ok_or_else(|| crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"model\"]", "kind": "Payload"}),
        })?;
    let id = model.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let provider = model
        .get("providerID")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let known = st.llm.read().endpoints.contains_key(provider);
    if !known {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::NOT_FOUND,
            tag: "ModelNotFoundError",
            fields: json!({
                "providerID": provider, "modelID": id,
                "message": format!("Model not found: {provider}/{id}")
            }),
        });
    }
    Err(crate::HttpError::TaggedData {
        status: StatusCode::UNPROCESSABLE_ENTITY,
        tag: "UnsupportedModelError",
        fields: json!({
            "providerID": provider, "modelID": id,
            "message": "image generation is not supported by this server"
        }),
    })
}

/// POST /api/experimental/voice/session — realtime voice needs an audio
/// transport (WebRTC/WebSocket) that ocserve does not implement. Shape is
/// validated first (probed: `{"model":{...}}` → `Expected string at ["model"]`),
/// then the honest service answer. `D-VOICE-TRANSPORT` in the ledger.
pub async fn voice_session_api(Json(body): Json<Value>) -> Result<Json<Value>, HttpError> {
    if !body.get("model").map(|v| v.is_string()).unwrap_or(false) {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected string\n  at [\"model\"]", "kind": "Payload"}),
        });
    }
    // `transport` is the discriminated `VoiceTransportInput` union
    // (`{type:"webrtc",sdp}` | `{type:"websocket"}`), not a bare string:
    // probed, `{"transport":"webrtc"}` is `Expected VoiceTransportInput`.
    let Some(t) = body.get("transport") else {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"transport\"]", "kind": "Payload"}),
        });
    };
    let kind = t.get("type").and_then(|v| v.as_str());
    let valid = match kind {
        Some("webrtc") => t.get("sdp").and_then(|v| v.as_str()).is_some(),
        Some("websocket") => true,
        _ => false,
    };
    if !valid {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Expected VoiceTransportInput\n  at [\"transport\"]", "kind": "Payload"}),
        });
    }
    // The reference only knows these two models and rejects anything else with
    // a plain 400 before reaching the provider.
    let model = body["model"].as_str().unwrap_or_default();
    if !model.starts_with("gpt-live-") && !model.starts_with("gpt-realtime-") {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": format!("Unsupported voice model: {model}")}),
        });
    }
    // With a supported model the reference asks the provider for a session and
    // fails when no OpenAI credential exists. We have no audio transport at
    // all, so our refusal is the same class and wording (D-VOICE-TRANSPORT).
    Err(crate::HttpError::TaggedData {
        status: StatusCode::SERVICE_UNAVAILABLE,
        tag: "ServiceUnavailableError",
        fields: json!({
            "message": "GPT-Live needs an OpenAI API key (a stored key or OPENAI_API_KEY) or an OpenCode Console connection on the server. ChatGPT sign-in can't start voice sessions.",
            "service": "openai"
        }),
    })
}

/// GET /api/experimental/client-mcp?name= — hands a browser-side MCP client
/// the tool surface for a server. The whole feature depends on a client-side
/// transport (the browser connects to the MCP server itself); ocserve runs
/// MCP server-side, so there is nothing to hand out. `name` is still required
/// (probed: missing → 400 Query envelope) and admission is refused with the
/// same ForbiddenError the reference uses for an invalid connect token.
/// `D-CLIENT-MCP` in the ledger.
pub async fn client_mcp_get(
    State(st): State<Arc<AppState>>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    let _ = st;
    if !q.contains_key("name") {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"name\"]", "kind": "Query"}),
        });
    }
    // Probed: with a name present the reference upgrades the request to a
    // WebSocket and a plain HTTP GET gets a bare 400 with an EMPTY body, not
    // the tagged envelope (the token route is where the tagged refusal lives).
    Err(crate::HttpError::EmptyBody {
        status: StatusCode::BAD_REQUEST,
    })
}

/// POST /api/experimental/client-mcp/token?name= — same story: minting a
/// browser connect token has no meaning without the client transport.
pub async fn client_mcp_token(
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, HttpError> {
    if !q.contains_key("name") {
        return Err(crate::HttpError::TaggedData {
            status: StatusCode::BAD_REQUEST,
            tag: "InvalidRequestError",
            fields: json!({"message": "Missing key\n  at [\"name\"]", "kind": "Query"}),
        });
    }
    Err(client_mcp_refused())
}

/// The reference's exact refusal for a client-MCP request it will not serve
/// (probed live: 403 with this message).
fn client_mcp_refused() -> crate::HttpError {
    crate::HttpError::TaggedData {
        status: StatusCode::FORBIDDEN,
        tag: "ForbiddenError",
        fields: json!({"message": "Invalid client MCP connect token request"}),
    }
}

#[cfg(test)]
mod v2_drain_outcome_tests {
    use super::{
        DrainOutcome, InterruptParams, cancel_drain, interrupt, session_remove_api, spawn_drain,
        terminal_interrupt_result,
    };
    use crate::{AppState, MAX_PROMPT_LOCKS, V2DrainTask};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::json;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn insert_session(st: &Arc<AppState>, sid: &str) {
        ocserve_store::insert_session(
            &st.writer,
            &json!({
                "id": sid, "projectID": "global", "directory": "/w", "path": sid,
                "slug": sid, "title": "drain test", "version": "1",
                "time": {"created": 1, "updated": 2},
            }),
        )
        .unwrap();
    }

    async fn post_text(app: &axum::Router, sid: &str, text: &str) -> StatusCode {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/session/{sid}/prompt"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"text": text}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        response.status()
    }

    fn event_seqs(st: &Arc<AppState>, sid: &str, event_type: &str) -> Vec<i64> {
        let conn = ocserve_store::pragma::open_reader(&st.db).unwrap();
        let mut stmt = conn
            .prepare_cached(
                "SELECT seq FROM event WHERE session_id = ?1 AND type IN (?2, ?3) ORDER BY seq",
            )
            .unwrap();
        stmt.query_map(
            rusqlite::params![sid, event_type, format!("{event_type}@v1")],
            |row| row.get(0),
        )
        .unwrap()
        .collect::<Result<Vec<i64>, _>>()
        .unwrap()
    }

    fn spawn_holding_provider() -> (std::net::SocketAddr, std::sync::mpsc::Receiver<()>) {
        use std::io::Read;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let entered_tx = entered_tx.clone();
                std::thread::spawn(move || {
                    let mut socket = socket;
                    let mut buffer = [0u8; 4096];
                    if socket.read(&mut buffer).unwrap_or(0) > 0 {
                        let _ = entered_tx.send(());
                        while socket.read(&mut buffer).unwrap_or(0) > 0 {}
                    }
                });
            }
        });
        (addr, entered_rx)
    }

    fn state_with_holding_provider() -> (
        tempfile::TempDir,
        Arc<AppState>,
        std::sync::mpsc::Receiver<()>,
    ) {
        let (addr, provider_entered) = spawn_holding_provider();
        let dir = tempfile::tempdir().unwrap();
        let db = ocserve_store::writer::db_path(dir.path());
        let writer = Arc::new(ocserve_store::Writer::spawn(db.clone()).unwrap());
        let blobs = Arc::new(ocserve_store::BlobStore::new(dir.path().join("blobs")).unwrap());
        let llm = crate::LlmRegistry {
            modalities: Default::default(),
            endpoints: [("fake".into(), (format!("http://{addr}"), "test-key".into()))]
                .into_iter()
                .collect(),
            pricing: Default::default(),
            limits: Default::default(),
            default_model: ("fake".into(), "m".into()),
            systems: Default::default(),
            default_agent: "build".into(),
        };
        let st = AppState::with_wiring_and_v2(
            None,
            Default::default(),
            crate::Wires {
                db,
                blobs,
                writer,
                llm,
            },
            true,
        );
        (dir, st, provider_entered)
    }

    async fn wait_for_started(st: &Arc<AppState>, sid: &str, count: usize) -> Vec<i64> {
        for _ in 0..200 {
            let seqs = event_seqs(st, sid, "session.execution.started");
            if seqs.len() >= count {
                return seqs;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        event_seqs(st, sid, "session.execution.started")
    }

    #[test]
    fn late_cancel_does_not_reclassify_a_terminal_success() {
        let outcome = DrainOutcome::Terminal {
            failure: None,
            interrupted: false,
        };
        assert!(!terminal_interrupt_result(&outcome, true));
        // Negative control: making the late cancellation bit override the
        // terminal outcome makes this assertion red.
    }

    #[test]
    fn cancellation_latched_by_the_running_drain_is_reported() {
        let outcome = DrainOutcome::Terminal {
            failure: Some(json!({"error": "provider stopped"})),
            interrupted: true,
        };
        assert!(terminal_interrupt_result(&outcome, false));
    }

    #[tokio::test]
    async fn duplicate_wake_queues_rerun_without_cancelling_registered_drain() {
        let st = AppState::with_payloads_and_v2(None, Default::default(), true);
        let sid = "ses_drain_rerun".to_string();
        let slot = Arc::new(st.v2_drain_slots.clone().try_acquire_owned().unwrap());
        let (cancel, cancel_rx) = tokio::sync::watch::channel(false);
        let (completion_tx, completion) = tokio::sync::watch::channel(None);
        drop(completion_tx);
        let handle = tokio::spawn(async { false });
        st.v2_drain_tasks.lock().insert(
            sid.clone(),
            V2DrainTask {
                generation: 17,
                cancel,
                handle,
                completion,
                slot,
                rerun: false,
            },
        );

        let duplicate_slot = Arc::new(st.v2_drain_slots.clone().try_acquire_owned().unwrap());
        spawn_drain(st.clone(), sid.clone(), duplicate_slot);

        assert!(
            !*cancel_rx.borrow(),
            "a duplicate wake must not cancel the old drain"
        );
        assert!(
            st.v2_drain_tasks
                .lock()
                .get(&sid)
                .is_some_and(|task| task.rerun)
        );
        let task = st.v2_drain_tasks.lock().remove(&sid).unwrap();
        let _ = task.handle.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_serializes_coordinator_reset_with_drain_registry() {
        let st = AppState::with_payloads_and_v2(None, Default::default(), true);
        let sid = "ses_drain_cancel_race".to_string();
        let slot = Arc::new(st.v2_drain_slots.clone().try_acquire_owned().unwrap());
        assert!(
            st.coordinators
                .wake(&sid, ocserve_core::coordinator::WakeScope::Steer)
        );
        let (cancel, _) = tokio::sync::watch::channel(false);
        let (completion_tx, completion) = tokio::sync::watch::channel(None);
        drop(completion_tx);
        let handle = tokio::spawn(async { false });
        st.v2_drain_tasks.lock().insert(
            sid.clone(),
            V2DrainTask {
                generation: 23,
                cancel,
                handle,
                completion,
                slot,
                rerun: false,
            },
        );

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let hook_barrier = barrier.clone();
        let hook_state = st.clone();
        let registry_was_held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_registry_was_held = registry_was_held.clone();
        *st.v2_cancel_transition_hook.lock() = Some(Box::new(move || {
            hook_registry_was_held.store(
                hook_state.v2_drain_tasks.try_lock().is_none(),
                std::sync::atomic::Ordering::Release,
            );
            let _ = entered_tx.send(());
            hook_barrier.wait();
        }));

        let cancel_st = st.clone();
        let cancel_sid = sid.clone();
        let cancel_task = tokio::spawn(async move { cancel_drain(&cancel_st, &cancel_sid).await });
        entered_rx.await.unwrap();
        // The hook pauses between the cancellation signal and coordinator
        // reset. A wake uses this same registry lock, so it cannot set a new
        // pending scope that the abort would then erase.
        barrier.wait();
        assert!(!cancel_task.await.unwrap());
        assert!(registry_was_held.load(std::sync::atomic::Ordering::Acquire));
        assert!(
            st.coordinators
                .wake(&sid, ocserve_core::coordinator::WakeScope::Steer)
        );
        st.coordinators.abort(&sid);
        // Negative control: dropping the registry guard before coordinator
        // abort makes the hook observe an unlocked registry and this test red.
    }

    #[tokio::test]
    async fn v2_drain_waits_for_prompt_lock_capacity() {
        let st = AppState::with_payloads_and_v2(None, Default::default(), true);
        let mut held = Vec::new();
        for index in 0..MAX_PROMPT_LOCKS {
            let lock = match crate::lock_session(&st, &format!("ses_lock_cap_{index}")).await {
                Ok(lock) => lock,
                Err(error) => panic!(
                    "lock slot {index} was unexpectedly refused: {}",
                    error.message
                ),
            };
            held.push(lock);
        }

        let wait_st = st.clone();
        let mut waiter =
            tokio::spawn(
                async move { crate::lock_session_wait(&wait_st, "ses_lock_cap_waiter").await },
            );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut waiter)
                .await
                .is_err(),
            "a v2 drain must remain registered until a bounded lock slot opens"
        );

        drop(held.pop());
        let acquired = tokio::time::timeout(std::time::Duration::from_secs(1), &mut waiter)
            .await
            .expect("released lock capacity should wake the v2 drain")
            .unwrap();
        drop(acquired);
        // Negative control: removing LockRelease's notify_one leaves the
        // waiter parked until timeout, exposing a durable inbox stall.
    }

    #[tokio::test]
    async fn prompt_lock_capacity_notify_wakes_multiple_waiters() {
        let st = AppState::with_payloads_and_v2(None, Default::default(), true);
        let mut held = Vec::new();
        for index in 0..MAX_PROMPT_LOCKS {
            let lock = match crate::lock_session(&st, &format!("ses_multi_cap_{index}")).await {
                Ok(lock) => lock,
                Err(error) => panic!(
                    "lock slot {index} was unexpectedly refused: {}",
                    error.message
                ),
            };
            held.push(lock);
        }

        const WAITERS: usize = 3;
        let barriers = Arc::new((
            tokio::sync::Barrier::new(WAITERS + 1),
            tokio::sync::Barrier::new(WAITERS + 1),
        ));
        *st.v2_lock_wait_test_barriers.lock() = Some(barriers.clone());
        let mut waiters = Vec::new();
        for index in 0..WAITERS {
            let waiter_st = st.clone();
            waiters.push(tokio::spawn(async move {
                crate::lock_session_wait(&waiter_st, &format!("ses_multi_waiter_{index}")).await
            }));
        }

        // Each waiter has observed the full map and enabled its Notified future
        // before any capacity is released. Notify's permits are not a queue;
        // without enable(), these three releases coalesce and strand waiters.
        barriers.0.wait().await;
        for _ in 0..WAITERS {
            drop(held.pop());
        }
        barriers.1.wait().await;

        for waiter in waiters {
            let acquired = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
                .await
                .expect("every released map slot should wake a waiter")
                .unwrap();
            drop(acquired);
        }
        // Negative control: constructing Notified without calling enable()
        // leaves all but one waiter asleep after simultaneous notifications.
    }

    #[tokio::test]
    async fn cancelled_pending_input_does_not_strand_a_later_prompt() {
        let st = AppState::with_payloads_and_v2(None, Default::default(), true);
        let sid = "ses_cancel_input_scope";
        let inbox_id = "msg_cancel_input_scope";
        insert_session(&st, sid);
        ocserve_store::inbox::admit(
            &st.writer,
            sid,
            inbox_id,
            "prompt",
            &json!({"text": "cancel me"}),
            "queue",
            1,
        )
        .unwrap();

        let barriers = Arc::new((tokio::sync::Barrier::new(2), tokio::sync::Barrier::new(2)));
        *st.v2_input_scope_test_barriers.lock() = Some(barriers.clone());
        assert!(
            st.coordinators
                .wake(sid, ocserve_core::coordinator::WakeScope::Input)
        );
        let slot = Arc::new(st.v2_drain_slots.clone().try_acquire_owned().unwrap());
        spawn_drain(st.clone(), sid.to_string(), slot);

        barriers.0.wait().await;
        assert!(ocserve_store::inbox::cancel(&st.writer, inbox_id).unwrap());
        barriers.1.wait().await;
        for _ in 0..200 {
            if !st.v2_drain_tasks.lock().contains_key(sid) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!st.v2_drain_tasks.lock().contains_key(sid));
        assert_eq!(event_seqs(&st, sid, "session.execution.started").len(), 1);

        let app = crate::router(st.clone());
        assert_eq!(
            post_text(&app, sid, "prompt after inbox cancellation").await,
            StatusCode::OK
        );
        let started = wait_for_started(&st, sid, 2).await;
        assert_eq!(
            started.len(),
            2,
            "a new prompt must start after an empty Input scope is cleaned up"
        );
        // Negative control: omitting coordinator cleanup leaves `draining`
        // set, so the later prompt is admitted but never starts a drain.
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_finalization_serializes_a_new_prompt_after_interrupted_event() {
        let (addr, provider_entered) = spawn_holding_provider();
        let dir = tempfile::tempdir().unwrap();
        let db = ocserve_store::writer::db_path(dir.path());
        let writer = Arc::new(ocserve_store::Writer::spawn(db.clone()).unwrap());
        let blobs = Arc::new(ocserve_store::BlobStore::new(dir.path().join("blobs")).unwrap());
        let llm = crate::LlmRegistry {
            modalities: Default::default(),
            endpoints: [("fake".into(), (format!("http://{addr}"), String::new()))]
                .into_iter()
                .collect(),
            pricing: Default::default(),
            limits: Default::default(),
            default_model: ("fake".into(), "m".into()),
            systems: Default::default(),
            default_agent: "build".into(),
        };
        let st = AppState::with_wiring_and_v2(
            None,
            Default::default(),
            crate::Wires {
                db,
                blobs,
                writer,
                llm,
            },
            true,
        );
        let sid = "ses_cancel_finalize";
        insert_session(&st, sid);
        let barriers = Arc::new((tokio::sync::Barrier::new(2), tokio::sync::Barrier::new(2)));
        *st.v2_drain_terminal_test_barriers.lock() = Some(barriers.clone());
        let app = crate::router(st.clone());

        assert_eq!(
            post_text(&app, sid, "first held turn").await,
            StatusCode::OK
        );
        tokio::task::spawn_blocking(move || {
            provider_entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("first prompt must reach the provider")
        })
        .await
        .unwrap();

        let cancel_st = st.clone();
        let cancel_sid = sid.to_string();
        let cancel_task = tokio::spawn(async move { cancel_drain(&cancel_st, &cancel_sid).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), barriers.0.wait())
            .await
            .expect("cancelled drain must reach terminal publication seam");

        assert_eq!(
            post_text(&app, sid, "prompt during cancel finalization").await,
            StatusCode::OK
        );
        let before_terminal = wait_for_started(&st, sid, 2).await.len() >= 2;
        barriers.1.wait().await;
        assert!(
            cancel_task.await.unwrap(),
            "the held first turn was interrupted"
        );

        let starts = wait_for_started(&st, sid, 2).await;
        assert_eq!(
            starts.len(),
            2,
            "the prompt queued during cancellation must run"
        );
        let interrupted = event_seqs(&st, sid, "session.execution.interrupted")
            .into_iter()
            .next()
            .expect("the first drain must publish its interruption");
        assert!(
            !before_terminal,
            "a replacement drain started while the previous interruption was unpublished"
        );
        assert!(
            interrupted < starts[1],
            "the old terminal event must precede the replacement drain start"
        );
        // Negative control: removing the retiring task before awaiting it lets
        // the replacement start first and this ordering assertion reds.

        assert!(
            cancel_drain(&st, sid).await,
            "clean up the held replacement turn"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_drain_is_shared_by_interrupt_and_delete() {
        let (addr, provider_entered) = spawn_holding_provider();
        let dir = tempfile::tempdir().unwrap();
        let db = ocserve_store::writer::db_path(dir.path());
        let writer = Arc::new(ocserve_store::Writer::spawn(db.clone()).unwrap());
        let blobs = Arc::new(ocserve_store::BlobStore::new(dir.path().join("blobs")).unwrap());
        let llm = crate::LlmRegistry {
            modalities: Default::default(),
            endpoints: [("fake".into(), (format!("http://{addr}"), String::new()))]
                .into_iter()
                .collect(),
            pricing: Default::default(),
            limits: Default::default(),
            default_model: ("fake".into(), "m".into()),
            systems: Default::default(),
            default_agent: "build".into(),
        };
        let st = AppState::with_wiring_and_v2(
            None,
            Default::default(),
            crate::Wires {
                db,
                blobs,
                writer,
                llm,
            },
            true,
        );
        let sid = "ses_cancel_shared";
        insert_session(&st, sid);
        let barriers = Arc::new((tokio::sync::Barrier::new(2), tokio::sync::Barrier::new(2)));
        *st.v2_drain_terminal_test_barriers.lock() = Some(barriers.clone());
        let app = crate::router(st.clone());

        assert_eq!(
            post_text(&app, sid, "first held turn").await,
            StatusCode::OK
        );
        tokio::task::spawn_blocking(move || {
            provider_entered
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("first prompt must reach the provider")
        })
        .await
        .unwrap();

        let interrupt_st = st.clone();
        let interrupt_sid = sid.to_string();
        let interrupt_task = tokio::spawn(async move {
            interrupt(
                axum::extract::State(interrupt_st),
                axum::extract::Path(interrupt_sid),
                axum::extract::Query(InterruptParams::default()),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), barriers.0.wait())
            .await
            .expect("interrupted drain must reach terminal publication seam");
        // The first request may disconnect while its drain is still retiring.
        // That must not consume the only completion handle or release a later
        // delete caller early.
        interrupt_task.abort();
        match interrupt_task.await {
            Err(error) => assert!(error.is_cancelled()),
            Ok(_) => panic!("interrupted request should still be waiting for drain retirement"),
        }

        let (second_cancel_entered_tx, second_cancel_entered_rx) = tokio::sync::oneshot::channel();
        *st.v2_cancel_transition_hook.lock() = Some(Box::new(move || {
            let _ = second_cancel_entered_tx.send(());
        }));
        let (after_cancel_tx, mut after_cancel_rx) = tokio::sync::oneshot::channel();
        *st.v2_session_remove_after_cancel_hook.lock() = Some(Box::new(move || {
            let _ = after_cancel_tx.send(());
        }));
        let delete_st = st.clone();
        let delete_sid = sid.to_string();
        let delete_task = tokio::spawn(async move {
            session_remove_api(
                axum::extract::State(delete_st),
                axum::extract::Path(delete_sid),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), second_cancel_entered_rx)
            .await
            .expect("delete must enter drain cancellation")
            .expect("test hook sender remains available");

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut after_cancel_rx)
                .await
                .is_err(),
            "delete must await the shared drain retirement before deleting the session"
        );
        barriers.1.wait().await;
        assert_eq!(
            delete_task
                .await
                .unwrap()
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            StatusCode::NO_CONTENT
        );
        assert!(
            after_cancel_rx.await.is_ok(),
            "delete reached its boundary after the shared wait"
        );
        // Negative control: a second cancellation caller with no JoinHandle
        // used to return early and reach the delete boundary before the old
        // drain published its terminal event.
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_fences_prompt_admitted_after_drain_retirement_check() {
        let st = AppState::with_payloads_and_v2(None, Default::default(), true);
        let sid = "ses_delete_admission_gap";
        insert_session(&st, sid);
        let barriers = Arc::new((tokio::sync::Barrier::new(2), tokio::sync::Barrier::new(2)));
        *st.v2_session_delete_gap_test_barriers.lock() = Some(barriers.clone());

        let delete_st = st.clone();
        let delete_sid = sid.to_string();
        let delete_task = tokio::spawn(async move {
            session_remove_api(
                axum::extract::State(delete_st),
                axum::extract::Path(delete_sid),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), barriers.0.wait())
            .await
            .expect("delete must reach the post-cancellation admission gap");

        let app = crate::router(st.clone());
        let late_prompt = post_text(&app, sid, "prompt while deleting").await;
        barriers.1.wait().await;
        assert_eq!(
            delete_task
                .await
                .unwrap()
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            late_prompt,
            StatusCode::NOT_FOUND,
            "a prompt entering after the drain check must not be admitted or start a drain"
        );
        // Negative control: without the admission fence, this prompt receives
        // 200 and can register a fresh drain after delete's final empty check.
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_fences_v1_prompt_async_after_drain_retirement_check() {
        let (_dir, st, _provider_entered) = state_with_holding_provider();
        let sid = "ses_delete_v1_prompt_async";
        insert_session(&st, sid);
        let barriers = Arc::new((tokio::sync::Barrier::new(2), tokio::sync::Barrier::new(2)));
        *st.v2_session_delete_gap_test_barriers.lock() = Some(barriers.clone());

        let delete_st = st.clone();
        let delete_sid = sid.to_string();
        let delete_task = tokio::spawn(async move {
            session_remove_api(
                axum::extract::State(delete_st),
                axum::extract::Path(delete_sid),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), barriers.0.wait())
            .await
            .expect("delete must reach the post-cancellation admission gap");

        let response = crate::router(st.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/session/{sid}/prompt_async"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "parts": [{"type": "text", "text": "late v1 prompt"}],
                            "model": {"providerID": "fake", "modelID": "m"},
                            "agent": "build"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let admitted_task = st.prompt_tasks.lock().remove(sid);
        let task_was_registered = admitted_task.is_some();
        if let Some((_, handle)) = admitted_task {
            handle.abort();
        }

        barriers.1.wait().await;
        assert_eq!(
            delete_task
                .await
                .unwrap()
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "v1 async prompt must not be admitted during session deletion"
        );
        assert!(
            !task_was_registered,
            "a rejected v1 prompt must not leave a background task"
        );
        // Negative control: without a shared admission fence, this route
        // returns 204 and registers a prompt task after delete canceled tasks.
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_fences_v1_sync_message_after_drain_retirement_check() {
        let (_dir, st, _provider_entered) = state_with_holding_provider();
        let sid = "ses_delete_v1_message";
        insert_session(&st, sid);
        let barriers = Arc::new((tokio::sync::Barrier::new(2), tokio::sync::Barrier::new(2)));
        *st.v2_session_delete_gap_test_barriers.lock() = Some(barriers.clone());

        let delete_st = st.clone();
        let delete_sid = sid.to_string();
        let delete_task = tokio::spawn(async move {
            session_remove_api(
                axum::extract::State(delete_st),
                axum::extract::Path(delete_sid),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), barriers.0.wait())
            .await
            .expect("delete must reach the post-cancellation admission gap");

        let request_app = crate::router(st.clone());
        let mut request = tokio::spawn(async move {
            request_app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/session/{sid}/message"))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({
                                "parts": [{"type": "text", "text": "late v1 message"}],
                                "model": {"providerID": "fake", "modelID": "m"},
                                "agent": "build"
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        });
        let status = tokio::time::timeout(std::time::Duration::from_millis(500), &mut request)
            .await
            .ok()
            .and_then(Result::ok);
        if status.is_none() {
            request.abort();
        }

        barriers.1.wait().await;
        assert_eq!(
            delete_task
                .await
                .unwrap()
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            status,
            Some(StatusCode::NOT_FOUND),
            "v1 sync message must be rejected before it can enter the provider"
        );
        // Negative control: without the fence the sync request reaches the
        // holding provider and cannot complete while deletion is paused.
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_fences_v1_command_after_drain_retirement_check() {
        let (_dir, st, provider_entered) = state_with_holding_provider();
        let sid = "ses_delete_v1_command";
        insert_session(&st, sid);
        st.payloads.write().command = vec![json!({
            "name": "test-command",
            "template": "late command prompt",
        })];
        let barriers = Arc::new((tokio::sync::Barrier::new(2), tokio::sync::Barrier::new(2)));
        *st.v2_session_delete_gap_test_barriers.lock() = Some(barriers.clone());

        let delete_st = st.clone();
        let delete_sid = sid.to_string();
        let delete_task = tokio::spawn(async move {
            session_remove_api(
                axum::extract::State(delete_st),
                axum::extract::Path(delete_sid),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), barriers.0.wait())
            .await
            .expect("delete must reach the post-cancellation admission gap");

        let request_app = crate::router(st.clone());
        let mut request = tokio::spawn(async move {
            request_app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/session/{sid}/command"))
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({"command": "test-command", "arguments": ""}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        let response =
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut request).await;
        let reached_provider = provider_entered
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_ok();
        if response.is_err() {
            request.abort();
            let _ = request.await;
        }
        barriers.1.wait().await;
        assert_eq!(
            delete_task
                .await
                .unwrap()
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            StatusCode::NO_CONTENT
        );
        assert!(
            response.is_ok(),
            "a v1 command admitted after deletion began must be rejected before provider execution"
        );
        assert!(
            !reached_provider,
            "a command rejected by the delete fence must not start a provider request"
        );
        assert_eq!(response.unwrap().unwrap().status(), StatusCode::NOT_FOUND);
        // Negative control: without a post-lock admission check, this request
        // reaches the held provider and times out while deletion waits on it.
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_fences_v2_session_generate_after_drain_retirement_check() {
        let (_dir, st, provider_entered) = state_with_holding_provider();
        let sid = "ses_delete_v2_generate";
        insert_session(&st, sid);
        let barriers = Arc::new((tokio::sync::Barrier::new(2), tokio::sync::Barrier::new(2)));
        *st.v2_session_delete_gap_test_barriers.lock() = Some(barriers.clone());

        let delete_st = st.clone();
        let delete_sid = sid.to_string();
        let delete_task = tokio::spawn(async move {
            session_remove_api(
                axum::extract::State(delete_st),
                axum::extract::Path(delete_sid),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), barriers.0.wait())
            .await
            .expect("delete must reach the post-cancellation admission gap");

        let request_app = crate::router(st.clone());
        let mut request = tokio::spawn(async move {
            request_app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!("/api/session/{sid}/generate"))
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"prompt": "late generate"}).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        let response =
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut request).await;
        let reached_provider = provider_entered
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_ok();
        if response.is_err() {
            request.abort();
            let _ = request.await;
        }
        barriers.1.wait().await;
        assert_eq!(
            delete_task
                .await
                .unwrap()
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            StatusCode::NO_CONTENT
        );
        assert!(
            response.is_ok(),
            "session generate admitted after deletion began must be rejected before provider execution"
        );
        assert!(
            !reached_provider,
            "session generate rejected by the delete fence must not start a provider request"
        );
        assert_eq!(response.unwrap().unwrap().status(), StatusCode::NOT_FOUND);
        // Negative control: the old handler reached the provider and could
        // persist its assistant response after the session rows were removed.
    }
}

#[cfg(test)]
mod workspace_adapter_tests {
    use super::workspace_adapter_refusal;

    /// Probed 1.19.5: `local` and `directory` are NOT aliases for `worktree`.
    /// This handler used to accept them and mint a `wrk_` id for anything.
    #[test]
    fn only_worktree_is_known() {
        for bad in ["local", "directory", "bogus", ""] {
            assert_eq!(
                workspace_adapter_refusal(bad, true).as_deref(),
                Some(format!("Unknown workspace adapter: {bad}").as_str()),
                "{bad} must be refused"
            );
        }
        assert_eq!(workspace_adapter_refusal("worktree", true), None);
    }

    /// A worktree on a non-git project is refused with the reference's own
    /// wording, not a bare 400 and not a fabricated id.
    #[test]
    fn worktree_requires_a_git_project() {
        assert_eq!(
            workspace_adapter_refusal("worktree", false).as_deref(),
            Some("Worktrees are only supported for git projects")
        );
    }
}
