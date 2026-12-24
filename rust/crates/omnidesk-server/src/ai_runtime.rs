//! Rust ports of the gateway-backed internal AI runtime endpoints
//! (apps/ai-engine/app/main.py):
//! - POST /v1/runtime/cache/invalidate
//! - POST /v1/runtime/test-provider
//! - POST /v1/runtime/fetch-models
//! - POST /v1/runtime/test-embedding
//! - POST /v1/embeddings

use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use std::sync::Arc;

pub(crate) fn verify_internal_token(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let expected = &state.cfg.internal_api_token;
    if expected.is_empty() {
        return Ok(());
    }
    let provided = headers
        .get("x-internal-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if provided != expected {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "detail": "Invalid X-Internal-Token" })),
        )
            .into_response());
    }
    Ok(())
}

fn parse_body(body: &Bytes) -> Result<Map<String, Value>, Response> {
    let invalid = || {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "detail": "Invalid request payload" })),
        )
            .into_response()
    };
    let v: Value = serde_json::from_slice(body).map_err(|_| invalid())?;
    v.as_object().cloned().ok_or_else(invalid)
}

fn req_string(obj: &Map<String, Value>, key: &str) -> Result<String, Response> {
    match obj.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        _ => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "detail": format!("Field required: {key}") })),
        )
            .into_response()),
    }
}

fn opt_string(obj: &Map<String, Value>, key: &str) -> Result<Option<String>, Response> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "detail": format!("Invalid field: {key}") })),
        )
            .into_response()),
    }
}

pub async fn invalidate_cache(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let obj = match parse_body(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tenant_id = match opt_string(&obj, "tenantId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    state.ai.resolver.invalidate(tenant_id.as_deref());
    Json(json!({ "ok": true })).into_response()
}

pub async fn test_provider(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let obj = match parse_body(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tenant_id = match req_string(&obj, "tenantId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let provider_id = match req_string(&obj, "providerId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let test_model = match opt_string(&obj, "testModel") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let res = state
        .ai
        .test_provider(&tenant_id, &provider_id, test_model.as_deref())
        .await;
    Json(res).into_response()
}

pub async fn fetch_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let obj = match parse_body(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tenant_id = match req_string(&obj, "tenantId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let provider_id = match req_string(&obj, "providerId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let res = state.ai.fetch_models(&tenant_id, &provider_id).await;
    Json(res).into_response()
}

pub async fn test_embedding(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let obj = match parse_body(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tenant_id = match req_string(&obj, "tenantId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let provider_id = match opt_string(&obj, "providerId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let model = match opt_string(&obj, "model") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let site_id = match opt_string(&obj, "siteId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let res = state
        .ai
        .test_embedding(&tenant_id, provider_id.as_deref(), model.as_deref(), site_id.as_deref())
        .await;
    Json(res).into_response()
}

pub async fn create_embeddings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let obj = match parse_body(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tenant_id = match req_string(&obj, "tenantId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let texts: Vec<String> = match obj.get("texts") {
        Some(Value::Array(arr)) => {
            let mut out = Vec::new();
            for item in arr {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    _ => {
                        return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            Json(json!({ "detail": "Invalid field: texts" })),
                        )
                            .into_response()
                    }
                }
            }
            out
        }
        _ => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "detail": "Field required: texts" })),
            )
                .into_response()
        }
    };
    let site_id = match opt_string(&obj, "siteId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let res = state
        .ai
        .embed_texts(&tenant_id, &texts, site_id.as_deref())
        .await;
    match res {
        None => Json(json!({
            "configured": false,
            "vectors": [],
            "model": null,
            "origDim": 0,
        }))
        .into_response(),
        Some(v) => {
            let mut out = Map::new();
            out.insert("configured".into(), json!(true));
            if let Value::Object(map) = v {
                for (k, val) in map {
                    out.insert(k, val);
                }
            }
            Json(Value::Object(out)).into_response()
        }
    }
}


pub async fn rag_search(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let obj = match parse_body(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tenant_id = match req_string(&obj, "tenantId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let query = match req_string(&obj, "query") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let site_id = match opt_string(&obj, "siteId") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let audience = match opt_string(&obj, "audience") {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let top_k = match obj.get("topK") {
        None | Some(Value::Null) => 5i64,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(5),
        _ => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "detail": "Invalid field: topK" })),
            )
                .into_response()
        }
    };
    let (items, engine) = crate::ai_rag::hybrid_search_chunks(
        &state.ai,
        &state.db,
        &tenant_id,
        &query,
        site_id.as_deref(),
        audience.as_deref(),
        top_k,
        true,
    )
    .await;
    Json(json!({
        "query": query,
        "engine": engine,
        "items": items,
    }))
    .into_response()
}


/// Local AI runtime health report matching Python GET /health.
pub async fn ai_health_value(
    gateway: &crate::ai_gateway::ProviderGateway,
    pool: &sqlx::PgPool,
) -> Value {
    let db_ok = sqlx::query("SELECT 1").fetch_optional(pool).await.is_ok();
    let llm_ready = if db_ok {
        gateway
            .resolver
            .has_any_configured_chat_provider(crate::migrate::DEFAULT_TENANT_ID, None)
            .await
    } else {
        false
    };
    json!({
        "status": if db_ok { "ok" } else { "degraded" },
        "service": "omnidesk-ai-engine",
        "version": "0.3.0",
        "mode": if llm_ready { "unified-llm+hybrid-rag" } else { "hybrid-rag-deterministic" },
        "postgres": if db_ok { "ok" } else { "error" },
    })
}

pub async fn ai_engine_health(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(ai_health_value(&state.ai, &state.db).await)
}

/// Port of POST /internal/reload from ai-engine main.py.
pub async fn internal_reload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let mut restart_process = false;
    if !body.is_empty() {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Null) => {}
            Ok(Value::Object(obj)) => {
                restart_process = obj
                    .get("restartProcess")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            }
            Ok(_) => {}
            Err(_) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": "Invalid request payload"})),
                )
                    .into_response()
            }
        }
    }
    state.ai.resolver.invalidate(None);
    let supervised_env = std::env::var("OMNIDESK_SUPERVISED")
        .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    let invocation_id = std::env::var("INVOCATION_ID")
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let supervised = supervised_env || invocation_id || std::path::Path::new("/.dockerenv").exists();
    let will_restart = restart_process && supervised;
    if will_restart {
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            std::process::exit(0);
        });
    }
    Json(json!({
        "ok": true,
        "cacheInvalidated": true,
        "supervised": supervised,
        "restarting": will_restart,
        "pid": std::process::id(),
    }))
    .into_response()
}
