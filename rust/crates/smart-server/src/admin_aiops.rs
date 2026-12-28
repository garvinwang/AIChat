//! Admin console controller port: AI ops, AI providers, and CLI skill packaging.
//!
//! Ports:
//! - apps/api/src/modules/ai-ops.controller.ts
//! - apps/api/src/modules/ai-providers.controller.ts
//! - apps/api/src/modules/cli.controller.ts (GET /skill-meta, GET /skill-package)

use crate::audit::{self, AuditActor};
use crate::auth::{client_ip, require_auth, state_crypto, Actor};
use crate::crypto::sha256_hex;
use crate::error::ApiError;
use crate::state::AppState;
use crate::util::{
    iso_utc, js_encode_uri_component, js_len, js_number, js_num_value, js_slice, js_string,
    js_truthy,
};
use crate::validation::{parse_object, type_name, ZodErrors};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::Row;
use std::collections::HashMap;
use std::io::{Cursor, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const SKILL_VERSION: &str = "1.4.0";
const MIN_COMPATIBLE_CLI_VERSION: &str = "1.4.0";

const SCENE_LIST: [&str; 8] = [
    "intent_router",
    "chat_reply",
    "agent_copilot",
    "embedding",
    "rerank",
    "auto_analysis",
    "faq_generation",
    "lead_extraction",
];

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/ai/policy", get(get_policy).patch(update_policy))
        .route("/api/v1/procedures", get(list_procedures).post(create_procedure))
        .route(
            "/api/v1/procedures/{id}",
            patch(update_procedure).delete(delete_procedure),
        )
        .route(
            "/api/v1/connectors",
            get(list_connectors).post(create_connector),
        )
        .route(
            "/api/v1/connectors/{id}",
            patch(update_connector).delete(delete_connector),
        )
        .route("/api/v1/connectors/{id}/test", post(test_connector))
        .route(
            "/api/v1/ai/providers",
            get(list_providers).post(create_provider),
        )
        .route(
            "/api/v1/ai/providers/{id}",
            patch(update_provider).delete(delete_provider),
        )
        .route(
            "/api/v1/ai/providers/{id}/bind-default",
            post(bind_provider_as_default),
        )
        .route("/api/v1/ai/providers/{id}/test", post(test_provider))
        .route(
            "/api/v1/ai/providers/{id}/fetch-models",
            post(fetch_provider_models),
        )
        .route("/api/v1/ai/routes", get(list_routes))
        .route(
            "/api/v1/ai/routes/{scene}",
            delete(delete_site_route_override).put(upsert_route),
        )
        .route("/api/v1/ai/usage", get(get_usage))
}

// ---------------------------------------------------------------------------
// Common helpers
// ---------------------------------------------------------------------------

fn parse_json_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

fn flatten_error(errs: ZodErrors) -> ApiError {
    ApiError::Raw {
        status: StatusCode::BAD_REQUEST,
        body: errs.flatten(),
    }
}

async fn auth_req(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    peer: &SocketAddr,
    scopes: &[&str],
) -> Result<Actor, ApiError> {
    let ip = client_ip(headers, peer);
    require_auth(state, headers, scopes, &ip).await
}

async fn auth_platform(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    peer: &SocketAddr,
    scopes: &[&str],
) -> Result<Actor, ApiError> {
    let ip = client_ip(headers, peer);
    crate::auth::require_platform_ops(state, headers, scopes, &ip).await
}

async fn audit_log(
    state: &Arc<AppState>,
    actor: &Actor,
    action: &str,
    resource_type: &str,
    resource_id: Option<&str>,
    summary: &str,
    meta: Option<&Value>,
) {
    let audit_actor = AuditActor::from_actor(actor);
    audit::log(
        &state.db,
        Some(&audit_actor),
        action,
        resource_type,
        resource_id,
        summary,
        meta,
        None,
    )
    .await;
}

fn db_err(e: sqlx::Error) -> ApiError {
    ApiError::Internal(e.to_string())
}

fn iso_opt(v: Option<DateTime<Utc>>) -> Value {
    match v {
        Some(d) => Value::String(iso_utc(d)),
        None => Value::Null,
    }
}

fn opt_str_value(v: Option<String>) -> Value {
    match v {
        Some(s) => Value::String(s),
        None => Value::Null,
    }
}

fn opt_uuid_string(row: &PgRow, col: &str) -> Option<String> {
    row.try_get::<Option<Uuid>, _>(col)
        .ok()
        .flatten()
        .map(|u| u.to_string())
}

fn uuid_string(row: &PgRow, col: &str) -> String {
    row.try_get::<Uuid, _>(col)
        .map(|u| u.to_string())
        .unwrap_or_default()
}

fn opt_string_col(row: &PgRow, col: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(col).ok().flatten()
}

fn string_col(row: &PgRow, col: &str) -> String {
    row.try_get::<String, _>(col).unwrap_or_default()
}

fn bool_col(row: &PgRow, col: &str) -> bool {
    row.try_get::<bool, _>(col).unwrap_or(false)
}

fn mask_secret(secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let units: Vec<u16> = trimmed.encode_utf16().collect();
    if units.len() <= 8 {
        let prefix = String::from_utf16_lossy(&units[..2.min(units.len())]);
        format!("{prefix}****")
    } else {
        let prefix = String::from_utf16_lossy(&units[..5]);
        let suffix = String::from_utf16_lossy(&units[units.len() - 4..]);
        format!("{prefix}****{suffix}")
    }
}

fn validate_external_url(raw_url: &str) -> Result<String, String> {
    let parsed = url::Url::parse(raw_url.trim())
        .map_err(|_| "URL 格式无效，请填写完整的 http(s) 地址".to_string())?;
    let protocol = parsed.scheme();
    if protocol != "http" && protocol != "https" {
        return Err("仅支持 http:// 或 https:// 协议".into());
    }
    let allow_private = std::env::var("ALLOW_PRIVATE_AI_ENDPOINTS")
        .map(|v| v == "true")
        .unwrap_or(false);
    let raw_host = parsed.host_str().unwrap_or("").to_lowercase();
    let host = match parsed.host() {
        Some(url::Host::Ipv6(_)) => format!("[{}]", raw_host.trim_matches(|c| c == '[' || c == ']')),
        _ => raw_host.clone(),
    };
    if host == "169.254.169.254" || host == "metadata.google.internal" {
        return Err("安全策略禁止访问云元数据地址".into());
    }
    let normalized_candidate = parsed.to_string().trim_end_matches('/').to_string();
    let mut allowlist: Vec<String> = Vec::new();
    if let Ok(v) = std::env::var("SELF_HEALTH_URL") {
        if !v.trim().is_empty() {
            allowlist.push(v.trim().trim_end_matches('/').to_string());
        }
    }
    if let Ok(v) = std::env::var("PUBLIC_BASE_URL") {
        if !v.is_empty() {
            let candidate = format!("{}/healthz", v.trim_end_matches('/'));
            if !candidate.trim().is_empty() {
                allowlist.push(candidate.trim().trim_end_matches('/').to_string());
            }
        }
    }
    allowlist.push("http://127.0.0.1:8788/healthz".to_string());
    allowlist.push("http://localhost:8788/healthz".to_string());
    if allowlist.iter().any(|u| u == &normalized_candidate) {
        return Ok(normalized_candidate);
    }
    if !allow_private {
        if host == "localhost"
            || host.ends_with(".local")
            || host.ends_with(".internal")
            || host == "::1"
        {
            return Err(
                "默认安全策略禁止内网地址（如需连接本地 Ollama/vLLM，请开启 ALLOW_PRIVATE_AI_ENDPOINTS=true）"
                    .into(),
            );
        }
        if Ipv4Addr::from_str(&host).is_ok() {
            let parts: Vec<u32> = host.split('.').filter_map(|p| p.parse().ok()).collect();
            if parts.len() == 4 {
                let is_priv = parts[0] == 10
                    || parts[0] == 127
                    || (parts[0] == 172 && (16..=31).contains(&parts[1]))
                    || (parts[0] == 192 && parts[1] == 168)
                    || (parts[0] == 169 && parts[1] == 254);
                if is_priv {
                    return Err(
                        "默认安全策略禁止访问私有网段 IP（可开启 ALLOW_PRIVATE_AI_ENDPOINTS=true）"
                            .into(),
                    );
                }
            }
        }
    }
    Ok(normalized_candidate)
}

fn is_uuid_re(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let expected = [8usize, 4, 4, 4, 12];
    for (part, len) in parts.iter().zip(expected.iter()) {
        if part.len() != *len || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    true
}

fn js_number_json(n: f64) -> Value {
    if !n.is_finite() {
        Value::Null
    } else {
        js_num_value(n)
    }
}

fn number_from_value(v: &Value) -> Value {
    js_number_json(js_number(Some(v)))
}

fn js_prop_string(obj: &Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        None => "undefined".to_string(),
        Some(v) => js_string(Some(v)),
    }
}

fn truthy_string(v: Option<&Value>, fallback: &str) -> String {
    if js_truthy(v) {
        js_string(v)
    } else {
        fallback.to_string()
    }
}

// ---------------------------------------------------------------------------
// Zod-like validation helpers
// ---------------------------------------------------------------------------

const PROVIDER_TYPES: [&str; 3] = ["openai_compatible", "anthropic", "gemini"];
const CAPABILITIES: [&str; 3] = ["chat", "embedding", "rerank"];

fn v_string(v: &Value, min: Option<usize>, max: Option<usize>) -> Result<String, String> {
    let Value::String(s) = v else {
        return Err(format!("Expected string, received {}", type_name(v)));
    };
    let len = js_len(s);
    if let Some(n) = min {
        if len < n {
            return Err(format!("String must contain at least {n} character(s)"));
        }
    }
    if let Some(n) = max {
        if len > n {
            return Err(format!("String must contain at most {n} character(s)"));
        }
    }
    Ok(s.clone())
}

fn v_bool(v: &Value) -> Result<bool, String> {
    match v {
        Value::Bool(b) => Ok(*b),
        other => Err(format!("Expected boolean, received {}", type_name(other))),
    }
}

fn v_number(
    v: &Value,
    int: bool,
    min: Option<f64>,
    max: Option<f64>,
) -> Result<f64, Vec<String>> {
    let n = match v {
        Value::Number(n) => match n.as_f64() {
            Some(f) => f,
            None => return Err(vec![format!("Expected number, received {}", type_name(v))]),
        },
        other => return Err(vec![format!("Expected number, received {}", type_name(other))]),
    };
    let mut errs: Vec<String> = Vec::new();
    if int && n.fract() != 0.0 {
        errs.push("Expected integer, received float".to_string());
    }
    if let Some(m) = min {
        if n < m {
            errs.push(format!(
                "Number must be greater than or equal to {}",
                crate::util::js_number_to_string(m)
            ));
        }
    }
    if let Some(m) = max {
        if n > m {
            errs.push(format!(
                "Number must be less than or equal to {}",
                crate::util::js_number_to_string(m)
            ));
        }
    }
    if errs.is_empty() {
        Ok(n)
    } else {
        Err(errs)
    }
}

fn v_enum(v: &Value, options: &[&str], expected: &str) -> Result<String, String> {
    let Value::String(s) = v else {
        return Err(format!("Expected {expected}, received {}", type_name(v)));
    };
    if options.iter().any(|o| o == s) {
        Ok(s.clone())
    } else {
        Err(format!(
            "Invalid enum value. Expected {expected}, received '{s}'"
        ))
    }
}

fn v_uuid_string(v: &Value) -> Result<String, String> {
    let s = v_string(v, None, None)?;
    if is_uuid_re(&s) {
        Ok(s)
    } else {
        Err("Invalid uuid".to_string())
    }
}

fn parse_req_string(
    obj: &Map<String, Value>,
    field: &str,
    min: Option<usize>,
    max: Option<usize>,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => {
            errs.add_field(field, "Required");
            None
        }
        Some(v) => match v_string(v, min, max) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn parse_opt_string(
    obj: &Map<String, Value>,
    field: &str,
    min: Option<usize>,
    max: Option<usize>,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => None,
        Some(v) => match v_string(v, min, max) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn parse_nullable_opt_string(
    obj: &Map<String, Value>,
    field: &str,
    min: Option<usize>,
    max: Option<usize>,
    errs: &mut ZodErrors,
) -> Option<Option<String>> {
    match obj.get(field) {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => match v_string(v, min, max) {
            Ok(s) => Some(Some(s)),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn parse_string_default(
    obj: &Map<String, Value>,
    field: &str,
    default: &str,
    max: Option<usize>,
    errs: &mut ZodErrors,
) -> String {
    match obj.get(field) {
        None => default.to_string(),
        Some(v) => match v_string(v, None, max) {
            Ok(s) => s,
            Err(e) => {
                errs.add_field(field, e);
                default.to_string()
            }
        },
    }
}

fn parse_req_bool(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<bool> {
    match obj.get(field) {
        None => {
            errs.add_field(field, "Required");
            None
        }
        Some(v) => match v_bool(v) {
            Ok(b) => Some(b),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn parse_opt_bool(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<bool> {
    match obj.get(field) {
        None => None,
        Some(v) => match v_bool(v) {
            Ok(b) => Some(b),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn parse_bool_default(
    obj: &Map<String, Value>,
    field: &str,
    default: bool,
    errs: &mut ZodErrors,
) -> bool {
    match obj.get(field) {
        None => default,
        Some(v) => match v_bool(v) {
            Ok(b) => b,
            Err(e) => {
                errs.add_field(field, e);
                default
            }
        },
    }
}

fn parse_req_number(
    obj: &Map<String, Value>,
    field: &str,
    int: bool,
    min: Option<f64>,
    max: Option<f64>,
    errs: &mut ZodErrors,
) -> Option<f64> {
    match obj.get(field) {
        None => {
            errs.add_field(field, "Required");
            None
        }
        Some(v) => match v_number(v, int, min, max) {
            Ok(n) => Some(n),
            Err(msgs) => {
                for m in msgs {
                    errs.add_field(field, m);
                }
                None
            }
        },
    }
}

fn parse_opt_number(
    obj: &Map<String, Value>,
    field: &str,
    int: bool,
    min: Option<f64>,
    max: Option<f64>,
    errs: &mut ZodErrors,
) -> Option<f64> {
    match obj.get(field) {
        None => None,
        Some(v) => match v_number(v, int, min, max) {
            Ok(n) => Some(n),
            Err(msgs) => {
                for m in msgs {
                    errs.add_field(field, m);
                }
                None
            }
        },
    }
}

fn parse_number_default(
    obj: &Map<String, Value>,
    field: &str,
    default: f64,
    int: bool,
    min: Option<f64>,
    max: Option<f64>,
    errs: &mut ZodErrors,
) -> f64 {
    match obj.get(field) {
        None => default,
        Some(v) => match v_number(v, int, min, max) {
            Ok(n) => n,
            Err(msgs) => {
                for m in msgs {
                    errs.add_field(field, m);
                }
                default
            }
        },
    }
}

fn parse_req_enum(
    obj: &Map<String, Value>,
    field: &str,
    options: &[&str],
    expected: &str,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => {
            errs.add_field(field, "Required");
            None
        }
        Some(v) => match v_enum(v, options, expected) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn parse_opt_enum(
    obj: &Map<String, Value>,
    field: &str,
    options: &[&str],
    expected: &str,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => None,
        Some(v) => match v_enum(v, options, expected) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn parse_enum_default(
    obj: &Map<String, Value>,
    field: &str,
    default: &str,
    options: &[&str],
    expected: &str,
    errs: &mut ZodErrors,
) -> String {
    match obj.get(field) {
        None => default.to_string(),
        Some(v) => match v_enum(v, options, expected) {
            Ok(s) => s,
            Err(e) => {
                errs.add_field(field, e);
                default.to_string()
            }
        },
    }
}

fn validate_uuid_array(v: &Value) -> Result<Vec<String>, Vec<String>> {
    let Value::Array(arr) = v else {
        return Err(vec![format!("Expected array, received {}", type_name(v))]);
    };
    let mut out = Vec::new();
    let mut msgs = Vec::new();
    for item in arr {
        match item {
            Value::String(s) => {
                if is_uuid_re(s) {
                    out.push(s.clone());
                } else {
                    msgs.push("Invalid uuid".to_string());
                }
            }
            other => msgs.push(format!("Expected string, received {}", type_name(other))),
        }
    }
    if msgs.is_empty() {
        Ok(out)
    } else {
        Err(msgs)
    }
}

fn parse_uuid_array_default(
    obj: &Map<String, Value>,
    field: &str,
    default: Vec<String>,
    errs: &mut ZodErrors,
) -> Vec<String> {
    match obj.get(field) {
        None => default,
        Some(v) => match validate_uuid_array(v) {
            Ok(a) => a,
            Err(msgs) => {
                for m in msgs {
                    errs.add_field(field, m);
                }
                Vec::new()
            }
        },
    }
}

fn parse_uuid_array_opt(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<Vec<String>> {
    match obj.get(field) {
        None => None,
        Some(v) => match validate_uuid_array(v) {
            Ok(a) => Some(a),
            Err(msgs) => {
                for m in msgs {
                    errs.add_field(field, m);
                }
                None
            }
        },
    }
}

fn validate_string_array(v: &Value) -> Result<Vec<String>, Vec<String>> {
    let Value::Array(arr) = v else {
        return Err(vec![format!("Expected array, received {}", type_name(v))]);
    };
    let mut out = Vec::new();
    let mut msgs = Vec::new();
    for item in arr {
        match item {
            Value::String(s) => out.push(s.clone()),
            other => msgs.push(format!("Expected string, received {}", type_name(other))),
        }
    }
    if msgs.is_empty() {
        Ok(out)
    } else {
        Err(msgs)
    }
}

fn parse_string_array_default(
    obj: &Map<String, Value>,
    field: &str,
    default: Vec<String>,
    errs: &mut ZodErrors,
) -> Vec<String> {
    match obj.get(field) {
        None => default,
        Some(v) => match validate_string_array(v) {
            Ok(a) => a,
            Err(msgs) => {
                for m in msgs {
                    errs.add_field(field, m);
                }
                Vec::new()
            }
        },
    }
}

fn parse_record_string_opt(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<Map<String, Value>> {
    match obj.get(field) {
        None => None,
        Some(Value::Object(map)) => {
            let mut out = Map::new();
            let mut bad = false;
            for (k, v) in map {
                match v {
                    Value::String(s) => {
                        out.insert(k.clone(), Value::String(s.clone()));
                    }
                    other => {
                        bad = true;
                        errs.add_field(
                            field,
                            format!("Expected string, received {}", type_name(other)),
                        );
                    }
                }
            }
            if bad {
                None
            } else {
                Some(out)
            }
        }
        Some(v) => {
            errs.add_field(field, format!("Expected object, received {}", type_name(v)));
            None
        }
    }
}

#[derive(Clone, Debug)]
struct ModelItem {
    id: String,
    label: Option<String>,
    capabilities: Vec<String>,
}

impl ModelItem {
    fn normalize(&self) -> Value {
        let id = self.id.trim().to_string();
        let label = self
            .label
            .as_ref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.clone());
        json!({
            "id": id,
            "label": label,
            "capabilities": self.capabilities,
        })
    }
}

fn validate_models(v: &Value) -> Result<Vec<ModelItem>, Vec<String>> {
    let Value::Array(arr) = v else {
        return Err(vec![format!("Expected array, received {}", type_name(v))]);
    };
    let mut out = Vec::new();
    let mut msgs = Vec::new();
    for item in arr {
        let Some(o) = item.as_object() else {
            msgs.push(format!("Expected object, received {}", type_name(item)));
            continue;
        };
        let mut item_msgs: Vec<String> = Vec::new();
        let id = match o.get("id") {
            None => {
                item_msgs.push("Required".to_string());
                None
            }
            Some(v) => match v_string(v, Some(1), None) {
                Ok(s) => Some(s),
                Err(e) => {
                    item_msgs.push(e);
                    None
                }
            },
        };
        let label = match o.get("label") {
            None => Some(None),
            Some(v) => match v_string(v, Some(1), None) {
                Ok(s) => Some(Some(s)),
                Err(e) => {
                    item_msgs.push(e);
                    Some(None)
                }
            },
        };
        let capabilities = match o.get("capabilities") {
            None => Some(vec!["chat".to_string()]),
            Some(Value::Array(arr)) => {
                let mut caps = Vec::new();
                let mut bad = false;
                for it in arr {
                    match it {
                        Value::String(s) => {
                            if CAPABILITIES.contains(&s.as_str()) {
                                caps.push(s.clone());
                            } else {
                                bad = true;
                                item_msgs.push(format!(
                                    "Invalid enum value. Expected 'chat' | 'embedding' | 'rerank', received '{s}'"
                                ));
                            }
                        }
                        other => {
                            bad = true;
                            item_msgs.push(format!(
                                "Expected 'chat' | 'embedding' | 'rerank', received {}",
                                type_name(other)
                            ));
                        }
                    }
                }
                if bad {
                    None
                } else {
                    Some(caps)
                }
            }
            Some(v) => {
                item_msgs.push(format!("Expected array, received {}", type_name(v)));
                None
            }
        };
        if item_msgs.is_empty() {
            if let (Some(id), Some(label), Some(capabilities)) = (id, label, capabilities) {
                out.push(ModelItem {
                    id,
                    label,
                    capabilities,
                });
            }
        } else {
            msgs.extend(item_msgs);
        }
    }
    if msgs.is_empty() {
        Ok(out)
    } else {
        Err(msgs)
    }
}

fn parse_models_default(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Vec<ModelItem> {
    match obj.get(field) {
        None => Vec::new(),
        Some(v) => match validate_models(v) {
            Ok(a) => a,
            Err(msgs) => {
                for m in msgs {
                    errs.add_field(field, m);
                }
                Vec::new()
            }
        },
    }
}

fn parse_models_opt(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<Vec<ModelItem>> {
    match obj.get(field) {
        None => None,
        Some(v) => match validate_models(v) {
            Ok(a) => Some(a),
            Err(msgs) => {
                for m in msgs {
                    errs.add_field(field, m);
                }
                None
            }
        },
    }
}

// ---------------------------------------------------------------------------
// AI policy
// ---------------------------------------------------------------------------

fn parse_policy_body(v: &Value, errs: &mut ZodErrors) -> Option<Map<String, Value>> {
    let obj = parse_object(v, errs)?;
    let router_model = parse_opt_string(obj, "routerModel", Some(1), None, errs);
    let reasoner_model = parse_opt_string(obj, "reasonerModel", Some(1), None, errs);
    let confidence = parse_opt_number(obj, "confidenceThreshold", false, Some(30.0), Some(99.0), errs);
    let refund_cap = parse_opt_number(obj, "refundCapCny", false, Some(0.0), Some(100000.0), errs);
    let supervisor = parse_opt_bool(obj, "supervisorEnabled", errs);
    if !errs.ok() {
        return None;
    }
    let mut out = Map::new();
    if let Some(v) = router_model {
        out.insert("routerModel".into(), Value::String(v));
    }
    if let Some(v) = reasoner_model {
        out.insert("reasonerModel".into(), Value::String(v));
    }
    if let Some(v) = confidence {
        out.insert("confidenceThreshold".into(), js_num_value(v));
    }
    if let Some(v) = refund_cap {
        out.insert("refundCapCny".into(), js_num_value(v));
    }
    if let Some(v) = supervisor {
        out.insert("supervisorEnabled".into(), Value::Bool(v));
    }
    Some(out)
}

async fn get_policy(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_platform(&state, &headers, &peer, &["read"]).await?;
    let row = sqlx::query(
        "SELECT id, name, plan, model_policy_json FROM tenants WHERE id = $1::uuid",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let tenant_id = row
        .as_ref()
        .and_then(|r| r.try_get::<Option<Uuid>, _>("id").ok().flatten())
        .map(|u| u.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| _actor.tenant_id.as_str().to_string());
    let tenant_name = row
        .as_ref()
        .and_then(|r| r.try_get::<Option<String>, _>("name").ok().flatten())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "客服系统 (AIChat)".to_string());
    let plan = row
        .as_ref()
        .and_then(|r| r.try_get::<Option<String>, _>("plan").ok().flatten())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "enterprise".to_string());
    let policy_map: Map<String, Value> = row
        .as_ref()
        .and_then(|r| r.try_get::<Option<Value>, _>("model_policy_json").ok().flatten())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();

    let router_model = if js_truthy(policy_map.get("routerModel")) {
        js_string(policy_map.get("routerModel"))
    } else {
        "gemini-2.5-flash / qwen-turbo (Router <300ms)".to_string()
    };
    let reasoner_model = if js_truthy(policy_map.get("reasonerModel")) {
        js_string(policy_map.get("reasonerModel"))
    } else {
        "claude-3.7-sonnet / gpt-4.1 (Reasoner)".to_string()
    };
    let confidence = match policy_map.get("confidenceThreshold") {
        None | Some(Value::Null) => 72.0,
        Some(v) => js_number(Some(v)),
    };
    let refund_cap = match policy_map.get("refundCapCny") {
        None | Some(Value::Null) => 500.0,
        Some(v) => js_number(Some(v)),
    };
    let supervisor_enabled = !matches!(policy_map.get("supervisorEnabled"), Some(Value::Bool(false)));

    Ok(Json(json!({
        "tenantId": tenant_id,
        "tenantName": tenant_name,
        "plan": plan,
        "policy": {
            "routerModel": router_model,
            "reasonerModel": reasoner_model,
            "confidenceThreshold": js_number_json(confidence),
            "refundCapCny": js_number_json(refund_cap),
            "supervisorEnabled": supervisor_enabled,
        }
    })))
}

async fn update_policy(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_platform(&state, &headers, &peer, &["ops:write"]).await?;
    let value = parse_json_body(&body)?;
    let mut errs = ZodErrors::default();
    let parsed = parse_policy_body(&value, &mut errs);
    if !errs.ok() {
        return Err(flatten_error(errs));
    }
    let parsed = parsed.unwrap_or_default();

    let cur = sqlx::query("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    let mut merged: Map<String, Value> = cur
        .as_ref()
        .and_then(|r| {
            r.try_get::<Option<Value>, _>("model_policy_json")
                .ok()
                .flatten()
        })
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();
    for (k, v) in parsed {
        merged.insert(k, v);
    }
    let merged_val = Value::Object(merged.clone());
    let merged_str = serde_json::to_string(&merged_val)
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    sqlx::query("UPDATE tenants SET model_policy_json = $1::jsonb WHERE id = $2::uuid")
        .bind(&merged_str)
        .bind(actor.tenant_id.as_str())
        .execute(&state.db)
        .await
        .map_err(db_err)?;

    let summary = format!(
        "更新全局模型路由与安全护栏策略（置信度阈值 {}%，退款上限 ¥{}）",
        js_prop_string(&merged, "confidenceThreshold"),
        js_prop_string(&merged, "refundCapCny")
    );
    audit_log(
        &state,
        &actor,
        "ai.policy.update",
        "tenant_policy",
        None,
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({ "policy": merged_val })))
}

// ---------------------------------------------------------------------------
// Procedures
// ---------------------------------------------------------------------------

struct ProcedureCreateInput {
    name: String,
    site_ids: Vec<String>,
    require_auth: bool,
    trigger_desc: String,
    steps_md: String,
    guardrail_summary: String,
    tool_names: Vec<String>,
}

fn parse_procedure_create(v: &Value) -> Result<ProcedureCreateInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let name = parse_req_string(obj, "name", Some(1), Some(120), &mut errs);
    let site_ids = parse_uuid_array_default(obj, "siteIds", Vec::new(), &mut errs);
    let require_auth = parse_bool_default(obj, "requireAuth", false, &mut errs);
    let trigger_desc = parse_req_string(obj, "triggerDesc", Some(1), None, &mut errs);
    let steps_md = parse_req_string(obj, "stepsMd", Some(1), None, &mut errs);
    let guardrail_summary = parse_string_default(
        obj,
        "guardrailSummary",
        "高危动作或低置信度强制人工转审批",
        None,
        &mut errs,
    );
    let tool_names = parse_string_array_default(obj, "toolNames", Vec::new(), &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(ProcedureCreateInput {
        name: name.unwrap_or_default(),
        site_ids,
        require_auth,
        trigger_desc: trigger_desc.unwrap_or_default(),
        steps_md: steps_md.unwrap_or_default(),
        guardrail_summary,
        tool_names,
    })
}

struct ProcedureUpdateInput {
    name: Option<String>,
    site_ids: Option<Vec<String>>,
    require_auth: Option<bool>,
    trigger_desc: Option<String>,
    steps_md: Option<String>,
    enabled: Option<bool>,
    guardrail_summary: Option<String>,
}

fn parse_procedure_update(v: &Value) -> Result<ProcedureUpdateInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let name = parse_opt_string(obj, "name", Some(1), Some(120), &mut errs);
    let site_ids = parse_uuid_array_opt(obj, "siteIds", &mut errs);
    let require_auth = parse_opt_bool(obj, "requireAuth", &mut errs);
    let trigger_desc = parse_opt_string(obj, "triggerDesc", Some(1), None, &mut errs);
    let steps_md = parse_opt_string(obj, "stepsMd", Some(1), None, &mut errs);
    let enabled = parse_opt_bool(obj, "enabled", &mut errs);
    let guardrail_summary = parse_opt_string(obj, "guardrailSummary", None, None, &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(ProcedureUpdateInput {
        name,
        site_ids,
        require_auth,
        trigger_desc,
        steps_md,
        enabled,
        guardrail_summary,
    })
}

fn procedure_row_to_json(row: &PgRow) -> Value {
    let id = uuid_string(row, "id");
    let tenant_id = uuid_string(row, "tenant_id");
    let site_ids: Vec<String> = row
        .try_get::<Option<Vec<Uuid>>, _>("site_ids")
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|u| u.to_string())
        .collect();
    let tool_ids: Vec<String> = row
        .try_get::<Option<Vec<Uuid>>, _>("tool_ids")
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|u| u.to_string())
        .collect();
    let guardrails = row
        .try_get::<Option<Value>, _>("guardrails_json")
        .ok()
        .flatten()
        .unwrap_or(Value::Null);
    json!({
        "id": id,
        "tenant_id": tenant_id,
        "name": string_col(row, "name"),
        "site_ids": site_ids,
        "require_auth": bool_col(row, "require_auth"),
        "trigger_desc": string_col(row, "trigger_desc"),
        "steps_md": string_col(row, "steps_md"),
        "tool_ids": tool_ids,
        "guardrails_json": guardrails,
        "enabled": bool_col(row, "enabled"),
        "created_at": iso_opt(row.try_get::<Option<DateTime<Utc>>, _>("created_at").ok().flatten()),
        "updated_at": iso_opt(row.try_get::<Option<DateTime<Utc>>, _>("updated_at").ok().flatten()),
    })
}

async fn fetch_site_name_map(state: &Arc<AppState>, tenant_id: &str) -> Result<HashMap<String, String>, ApiError> {
    let rows = sqlx::query("SELECT id, name, theme_json FROM sites WHERE tenant_id = $1::uuid")
        .bind(tenant_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;
    let mut map = HashMap::new();
    for s in rows {
        let id = uuid_string(&s, "id");
        let name = string_col(&s, "name");
        let short = s
            .try_get::<Option<Value>, _>("theme_json")
            .ok()
            .flatten()
            .and_then(|t| match t {
                Value::Object(m) => m.get("shortName").cloned(),
                _ => None,
            });
        let display = if js_truthy(short.as_ref()) {
            js_string(short.as_ref())
        } else {
            name
        };
        map.insert(id, display);
    }
    Ok(map)
}

async fn list_procedures(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_req(&state, &headers, &peer, &["read"]).await?;
    let raw_site_id = q.get("siteId").cloned();
    let scope_mode = q
        .get("scopeMode")
        .cloned()
        .unwrap_or_else(|| "effective".to_string());
    let site_id = match raw_site_id.as_deref() {
        Some("global") => Some("global".to_string()),
        Some(raw) if raw != "all" && is_uuid_re(raw) => Some(raw.to_string()),
        _ => None,
    };

    let mut proc_where = "tenant_id = $1::uuid".to_string();
    let mut bind_site: Option<String> = None;
    if site_id.as_deref() == Some("global")
        || (site_id.is_some() && scope_mode == "global")
    {
        proc_where.push_str(" AND cardinality(site_ids) = 0");
    } else if let Some(sid) = &site_id {
        if scope_mode == "exclusive" {
            bind_site = Some(sid.clone());
            proc_where.push_str(" AND $2::uuid = ANY(site_ids)");
        } else {
            bind_site = Some(sid.clone());
            proc_where
                .push_str(" AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)");
        }
    }
    let sql = format!(
        "SELECT * FROM procedures WHERE {} ORDER BY created_at ASC",
        proc_where
    );
    let mut query = sqlx::query(&sql).bind(_actor.tenant_id.as_str());
    if let Some(sid) = &bind_site {
        let uuid = Uuid::parse_str(sid).map_err(|e| ApiError::Internal(e.to_string()))?;
        query = query.bind(uuid);
    }
    let rows = query.fetch_all(&state.db).await.map_err(db_err)?;
    let site_map = fetch_site_name_map(&state, &_actor.tenant_id).await?;

    let mut items = Vec::new();
    for p in rows {
        let g = p
            .try_get::<Option<Value>, _>("guardrails_json")
            .ok()
            .flatten()
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let site_ids: Vec<String> = p
            .try_get::<Option<Vec<Uuid>>, _>("site_ids")
            .ok()
            .flatten()
            .unwrap_or_default()
            .into_iter()
            .map(|u| u.to_string())
            .collect();
        let is_global = site_ids.is_empty();
        let site_names: Vec<String> = if is_global {
            vec!["全局通用".to_string()]
        } else {
            site_ids
                .iter()
                .map(|id| match site_map.get(id) {
                    Some(v) if !v.is_empty() => v.clone(),
                    _ => id.clone(),
                })
                .collect()
        };
        let guardrail_summary = truthy_string(g.get("summary"), "");
        let hit_count = match g.get("hitCount") {
            None | Some(Value::Null) => json!(0),
            Some(v) => number_from_value(v),
        };
        let tool_names = match g.get("toolNames") {
            Some(Value::Array(arr)) => Value::Array(arr.clone()),
            _ => json!([]),
        };
        items.push(json!({
            "id": uuid_string(&p, "id"),
            "name": string_col(&p, "name"),
            "siteIds": site_ids,
            "isGlobal": is_global,
            "siteNames": site_names,
            "requireAuth": bool_col(&p, "require_auth"),
            "triggerDesc": string_col(&p, "trigger_desc"),
            "stepsMd": string_col(&p, "steps_md"),
            "enabled": bool_col(&p, "enabled"),
            "guardrailSummary": guardrail_summary,
            "hitCount": hit_count,
            "toolNames": tool_names,
            "updatedAt": iso_opt(p.try_get::<Option<DateTime<Utc>>, _>("updated_at").ok().flatten()),
        }));
    }
    Ok(Json(json!({ "items": items })))
}

async fn create_procedure(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_req(&state, &headers, &peer, &["ops:write"]).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_procedure_create(&value) {
        Ok(d) => d,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let guardrails = json!({
        "summary": d.guardrail_summary,
        "hitCount": 0,
        "toolNames": d.tool_names,
    });
    let guardrails_str = serde_json::to_string(&guardrails)
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let site_ids: Vec<Uuid> = d
        .site_ids
        .iter()
        .map(|s| Uuid::parse_str(s).unwrap_or(nil_uuid()))
        .collect();
    let row = sqlx::query(
        "INSERT INTO procedures (tenant_id, name, site_ids, require_auth, trigger_desc, steps_md, guardrails_json, enabled)
         VALUES ($1::uuid, $2, $3, $4, $5, $6, $7::jsonb, TRUE)
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&d.name)
    .bind(&site_ids)
    .bind(d.require_auth)
    .bind(&d.trigger_desc)
    .bind(&d.steps_md)
    .bind(&guardrails_str)
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;
    let item = procedure_row_to_json(&row);
    let new_id = uuid_string(&row, "id");
    audit_log(
        &state,
        &actor,
        "procedures.create",
        "procedure",
        Some(&new_id),
        &format!("新增 AOP 业务流程「{}」", d.name),
        None,
    )
    .await;
    Ok(Json(json!({ "item": item })))
}

fn nil_uuid() -> Uuid {
    Uuid::nil()
}

async fn update_procedure(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_req(&state, &headers, &peer, &["ops:write"]).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_procedure_update(&value) {
        Ok(d) => d,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let cur = sqlx::query("SELECT * FROM procedures WHERE id = $1 AND tenant_id = $2::uuid")
        .bind(id_uuid)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    let Some(row) = cur else {
        return Err(ApiError::NotFound("Procedure not found".into()));
    };
    let mut next_guardrails: Map<String, Value> = row
        .try_get::<Option<Value>, _>("guardrails_json")
        .ok()
        .flatten()
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();
    if let Some(gs) = &d.guardrail_summary {
        if !gs.is_empty() {
            next_guardrails.insert("summary".to_string(), Value::String(gs.clone()));
        }
    }
    let next_guardrails_val = Value::Object(next_guardrails);
    let next_guardrails_str = serde_json::to_string(&next_guardrails_val)
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    let row_name = string_col(&row, "name");
    let row_site_ids: Vec<String> = row
        .try_get::<Option<Vec<Uuid>>, _>("site_ids")
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|u| u.to_string())
        .collect();
    let row_require_auth = bool_col(&row, "require_auth");
    let row_trigger = string_col(&row, "trigger_desc");
    let row_steps = string_col(&row, "steps_md");
    let row_enabled = bool_col(&row, "enabled");

    let next_name = d.name.unwrap_or(row_name);
    let next_site_ids_str = d.site_ids.unwrap_or(row_site_ids);
    let next_site_ids: Vec<Uuid> = next_site_ids_str
        .iter()
        .map(|s| Uuid::parse_str(s).unwrap_or(nil_uuid()))
        .collect();
    let next_require_auth = d.require_auth.unwrap_or(row_require_auth);
    let next_trigger = d.trigger_desc.unwrap_or(row_trigger);
    let next_steps = d.steps_md.unwrap_or(row_steps);
    let next_enabled = d.enabled.unwrap_or(row_enabled);

    let updated = sqlx::query(
        "UPDATE procedures
         SET name = $1, site_ids = $2::uuid[], require_auth = $3, trigger_desc = $4, steps_md = $5, enabled = $6, guardrails_json = $7::jsonb, updated_at = NOW()
         WHERE id = $8 AND tenant_id = $9::uuid
         RETURNING *",
    )
    .bind(&next_name)
    .bind(&next_site_ids)
    .bind(next_require_auth)
    .bind(&next_trigger)
    .bind(&next_steps)
    .bind(next_enabled)
    .bind(&next_guardrails_str)
    .bind(id_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;
    let item = procedure_row_to_json(&updated);
    let updated_name = string_col(&updated, "name");
    audit_log(
        &state,
        &actor,
        "procedures.update",
        "procedure",
        Some(&id),
        &format!("更新 AOP 流程「{updated_name}」"),
        None,
    )
    .await;
    Ok(Json(json!({ "item": item })))
}

async fn delete_procedure(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_req(&state, &headers, &peer, &["ops:write"]).await?;
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let row = sqlx::query(
        "DELETE FROM procedures WHERE id = $1 AND tenant_id = $2::uuid RETURNING id, name",
    )
    .bind(id_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Procedure not found".into()));
    };
    let name = string_col(&row, "name");
    audit_log(
        &state,
        &actor,
        "procedures.delete",
        "procedure",
        Some(&id),
        &format!("删除 AOP 流程「{name}」"),
        None,
    )
    .await;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

// ---------------------------------------------------------------------------
// Connectors
// ---------------------------------------------------------------------------

struct ConnectorCreateInput {
    name: String,
    conn_type: String,
    endpoint: String,
    auth_config: String,
    description: String,
    timeout_ms: f64,
    site_ids: Vec<String>,
}

fn parse_connector_create(v: &Value) -> Result<ConnectorCreateInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let name = parse_req_string(obj, "name", Some(1), Some(120), &mut errs);
    let conn_type = parse_req_enum(obj, "type", &["mcp", "rest"], "'mcp' | 'rest'", &mut errs);
    let endpoint = parse_req_string(obj, "endpoint", Some(1), Some(500), &mut errs);
    let auth_config = parse_string_default(obj, "authConfig", "API Key", None, &mut errs);
    let description = parse_string_default(obj, "description", "", None, &mut errs);
    let timeout_ms = parse_number_default(
        obj,
        "timeoutMs",
        10000.0,
        false,
        Some(500.0),
        Some(60000.0),
        &mut errs,
    );
    let site_ids = parse_uuid_array_default(obj, "siteIds", Vec::new(), &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(ConnectorCreateInput {
        name: name.unwrap_or_default(),
        conn_type: conn_type.unwrap_or_default(),
        endpoint: endpoint.unwrap_or_default(),
        auth_config,
        description,
        timeout_ms,
        site_ids,
    })
}

struct ConnectorUpdateInput {
    name: Option<String>,
    endpoint: Option<String>,
    auth_config: Option<String>,
    description: Option<String>,
    timeout_ms: Option<f64>,
    enabled: Option<bool>,
    site_ids: Option<Vec<String>>,
}

fn parse_connector_update(v: &Value) -> Result<ConnectorUpdateInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let name = parse_opt_string(obj, "name", Some(1), Some(120), &mut errs);
    let endpoint = parse_opt_string(obj, "endpoint", Some(1), Some(500), &mut errs);
    let auth_config = parse_opt_string(obj, "authConfig", None, None, &mut errs);
    let description = parse_opt_string(obj, "description", None, None, &mut errs);
    let timeout_ms = parse_opt_number(obj, "timeoutMs", false, Some(500.0), Some(60000.0), &mut errs);
    let enabled = parse_opt_bool(obj, "enabled", &mut errs);
    let site_ids = parse_uuid_array_opt(obj, "siteIds", &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(ConnectorUpdateInput {
        name,
        endpoint,
        auth_config,
        description,
        timeout_ms,
        enabled,
        site_ids,
    })
}

fn connector_row_to_json(row: &PgRow) -> Value {
    let site_ids: Vec<String> = row
        .try_get::<Option<Vec<Uuid>>, _>("site_ids")
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|u| u.to_string())
        .collect();
    json!({
        "id": uuid_string(row, "id"),
        "tenant_id": uuid_string(row, "tenant_id"),
        "type": string_col(row, "type"),
        "name": string_col(row, "name"),
        "endpoint": string_col(row, "endpoint"),
        "auth_config_enc": opt_str_value(opt_string_col(row, "auth_config_enc")),
        "schema_json": row.try_get::<Option<Value>, _>("schema_json").ok().flatten().unwrap_or(Value::Null),
        "timeout_ms": row.try_get::<Option<i32>, _>("timeout_ms").ok().flatten().map(|v| json!(v)).unwrap_or(Value::Null),
        "enabled": bool_col(row, "enabled"),
        "created_at": iso_opt(row.try_get::<Option<DateTime<Utc>>, _>("created_at").ok().flatten()),
        "updated_at": iso_opt(row.try_get::<Option<DateTime<Utc>>, _>("updated_at").ok().flatten()),
        "site_ids": site_ids,
    })
}

async fn list_connectors(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_req(&state, &headers, &peer, &["read"]).await?;
    let raw_site_id = q.get("siteId").cloned();
    let scope_mode = q
        .get("scopeMode")
        .cloned()
        .unwrap_or_else(|| "effective".to_string());
    let site_id = match raw_site_id.as_deref() {
        Some("global") => Some("global".to_string()),
        Some(raw) if raw != "all" && is_uuid_re(raw) => Some(raw.to_string()),
        _ => None,
    };

    let mut conn_where = "tenant_id = $1::uuid".to_string();
    let mut bind_site: Option<String> = None;
    if site_id.as_deref() == Some("global")
        || (site_id.is_some() && scope_mode == "global")
    {
        conn_where.push_str(" AND cardinality(site_ids) = 0");
    } else if let Some(sid) = &site_id {
        if scope_mode == "exclusive" {
            bind_site = Some(sid.clone());
            conn_where.push_str(" AND $2::uuid = ANY(site_ids)");
        } else {
            bind_site = Some(sid.clone());
            conn_where
                .push_str(" AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)");
        }
    }
    let sql = format!(
        "SELECT * FROM connectors WHERE {} ORDER BY created_at ASC",
        conn_where
    );
    let mut query = sqlx::query(&sql).bind(_actor.tenant_id.as_str());
    if let Some(sid) = &bind_site {
        let uuid = Uuid::parse_str(sid).map_err(|e| ApiError::Internal(e.to_string()))?;
        query = query.bind(uuid);
    }
    let rows = query.fetch_all(&state.db).await.map_err(db_err)?;
    let site_map = fetch_site_name_map(&state, &_actor.tenant_id).await?;

    let mut items = Vec::new();
    for c in rows {
        let s: Map<String, Value> = c
            .try_get::<Option<Value>, _>("schema_json")
            .ok()
            .flatten()
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let site_ids: Vec<String> = c
            .try_get::<Option<Vec<Uuid>>, _>("site_ids")
            .ok()
            .flatten()
            .unwrap_or_default()
            .into_iter()
            .map(|u| u.to_string())
            .collect();
        let is_global = site_ids.is_empty();
        let site_names: Vec<String> = if is_global {
            vec!["全局通用".to_string()]
        } else {
            site_ids
                .iter()
                .map(|id| match site_map.get(id) {
                    Some(v) if !v.is_empty() => v.clone(),
                    _ => id.clone(),
                })
                .collect()
        };
        let ctype = string_col(&c, "type");
        let protocol_label = if ctype == "mcp" { "MCP Server" } else { "REST API" };
        let auth_config = match opt_string_col(&c, "auth_config_enc") {
            Some(s) if !s.is_empty() => s,
            _ => "API Key".to_string(),
        };
        let latency_ms = match s.get("latencyMs") {
            None => Value::Null,
            Some(v) => number_from_value(v),
        };
        let calls_today = match s.get("callsToday") {
            None | Some(Value::Null) => json!(0),
            Some(v) => number_from_value(v),
        };
        let health = truthy_string(s.get("health"), "untested");
        let last_http_status = match s.get("lastHttpStatus") {
            None => Value::Null,
            Some(v) => number_from_value(v),
        };
        let last_error = match s.get("lastError") {
            Some(v) if js_truthy(Some(v)) => Value::String(js_string(Some(v))),
            _ => Value::Null,
        };
        let description = truthy_string(s.get("description"), "");
        items.push(json!({
            "id": uuid_string(&c, "id"),
            "name": string_col(&c, "name"),
            "type": ctype,
            "protocolLabel": protocol_label,
            "endpoint": string_col(&c, "endpoint"),
            "authConfig": auth_config,
            "timeoutMs": c.try_get::<Option<i32>, _>("timeout_ms").ok().flatten().unwrap_or(0),
            "enabled": bool_col(&c, "enabled"),
            "siteIds": site_ids,
            "isGlobal": is_global,
            "siteNames": site_names,
            "latencyMs": latency_ms,
            "callsToday": calls_today,
            "health": health,
            "lastHttpStatus": last_http_status,
            "lastError": last_error,
            "description": description,
            "updatedAt": iso_opt(c.try_get::<Option<DateTime<Utc>>, _>("updated_at").ok().flatten()),
        }));
    }
    Ok(Json(json!({ "items": items })))
}

async fn create_connector(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_req(&state, &headers, &peer, &["ops:write"]).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_connector_create(&value) {
        Ok(d) => d,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let normalized = match validate_external_url(&d.endpoint) {
        Ok(n) => n,
        Err(reason) => return Err(ApiError::BadRequest(reason)),
    };
    let _ = normalized;
    let schema_json = json!({
        "latencyMs": null,
        "callsToday": 0,
        "health": "untested",
        "description": d.description,
    });
    let schema_str = serde_json::to_string(&schema_json)
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let site_ids: Vec<Uuid> = d
        .site_ids
        .iter()
        .map(|s| Uuid::parse_str(s).unwrap_or(nil_uuid()))
        .collect();
    let row = sqlx::query(
        "INSERT INTO connectors (tenant_id, type, name, endpoint, auth_config_enc, schema_json, timeout_ms, enabled, site_ids)
         VALUES ($1::uuid, $2, $3, $4, $5, $6::jsonb, $7, TRUE, $8::uuid[])
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&d.conn_type)
    .bind(&d.name)
    .bind(&d.endpoint)
    .bind(&d.auth_config)
    .bind(&schema_str)
    .bind(d.timeout_ms as i32)
    .bind(&site_ids)
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;
    let item = connector_row_to_json(&row);
    let new_id = uuid_string(&row, "id");
    audit_log(
        &state,
        &actor,
        "connectors.create",
        "connector",
        Some(&new_id),
        &format!(
            "注册外部工具连接器「{}」({})",
            d.name,
            d.conn_type.to_uppercase()
        ),
        None,
    )
    .await;
    Ok(Json(json!({ "item": item })))
}

async fn update_connector(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_req(&state, &headers, &peer, &["ops:write"]).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_connector_update(&value) {
        Ok(d) => d,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let cur = sqlx::query("SELECT * FROM connectors WHERE id = $1 AND tenant_id = $2::uuid")
        .bind(id_uuid)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    let Some(row) = cur else {
        return Err(ApiError::NotFound("Connector not found".into()));
    };
    let mut next_endpoint = string_col(&row, "endpoint");
    if let Some(ep) = &d.endpoint {
        match validate_external_url(ep) {
            Ok(n) => next_endpoint = n,
            Err(reason) => return Err(ApiError::BadRequest(reason)),
        }
    }
    let mut next_schema: Map<String, Value> = row
        .try_get::<Option<Value>, _>("schema_json")
        .ok()
        .flatten()
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();
    if let Some(desc) = &d.description {
        next_schema.insert("description".to_string(), Value::String(desc.clone()));
    }
    let next_schema_val = Value::Object(next_schema);
    let next_schema_str = serde_json::to_string(&next_schema_val)
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    let row_name = string_col(&row, "name");
    let row_auth = opt_string_col(&row, "auth_config_enc");
    let row_timeout = row.try_get::<Option<i32>, _>("timeout_ms").ok().flatten().unwrap_or(0);
    let row_enabled = bool_col(&row, "enabled");
    let row_site_ids: Vec<String> = row
        .try_get::<Option<Vec<Uuid>>, _>("site_ids")
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .map(|u| u.to_string())
        .collect();

    let next_name = d.name.unwrap_or(row_name);
    let next_auth = d.auth_config.or(row_auth);
    let next_timeout = d.timeout_ms.map(|v| v as i32).unwrap_or(row_timeout);
    let next_enabled = d.enabled.unwrap_or(row_enabled);
    let next_site_ids_str = d.site_ids.unwrap_or(row_site_ids);
    let next_site_ids: Vec<Uuid> = next_site_ids_str
        .iter()
        .map(|s| Uuid::parse_str(s).unwrap_or(nil_uuid()))
        .collect();

    let updated = sqlx::query(
        "UPDATE connectors
         SET name = $1, endpoint = $2, auth_config_enc = $3, schema_json = $4::jsonb,
             timeout_ms = $5, enabled = $6, site_ids = $7::uuid[], updated_at = NOW()
         WHERE id = $8 AND tenant_id = $9::uuid
         RETURNING *",
    )
    .bind(&next_name)
    .bind(&next_endpoint)
    .bind(next_auth)
    .bind(&next_schema_str)
    .bind(next_timeout)
    .bind(next_enabled)
    .bind(&next_site_ids)
    .bind(id_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;
    let item = connector_row_to_json(&updated);
    let updated_name = string_col(&updated, "name");
    audit_log(
        &state,
        &actor,
        "connectors.update",
        "connector",
        Some(&id),
        &format!("更新外部连接器「{updated_name}」配置"),
        None,
    )
    .await;
    Ok(Json(json!({ "item": item })))
}

async fn test_connector(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_req(&state, &headers, &peer, &["ops:write"]).await?;
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let cur = sqlx::query("SELECT * FROM connectors WHERE id = $1 AND tenant_id = $2::uuid")
        .bind(id_uuid)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    let Some(row) = cur else {
        return Err(ApiError::NotFound("Connector not found".into()));
    };
    let name = string_col(&row, "name");
    let endpoint = string_col(&row, "endpoint");
    let normalized = match validate_external_url(&endpoint) {
        Ok(n) => n,
        Err(reason) => return Err(ApiError::BadRequest(reason)),
    };
    let raw_timeout = row
        .try_get::<Option<i32>, _>("timeout_ms")
        .ok()
        .flatten()
        .filter(|v| *v != 0)
        .unwrap_or(10000) as i64;
    let timeout_ms = raw_timeout.min(8000);
    let start = Instant::now();
    let mut ok = false;
    let mut health = "unreachable";
    let mut http_status: Option<i32> = None;
    let mut error_msg: Option<String> = None;
    let resp = state
        .http
        .get(&normalized)
        .timeout(Duration::from_millis(timeout_ms.max(1) as u64))
        .send()
        .await;
    match resp {
        Ok(r) => {
            let status = r.status().as_u16() as i32;
            http_status = Some(status);
            if (200..400).contains(&status) {
                ok = true;
                health = "healthy";
            } else if (400..500).contains(&status) {
                ok = true;
                health = "degraded";
                error_msg = Some(format!(
                    "HTTP {status}（服务可达，可能需要业务鉴权或 POST 方法）"
                ));
            } else {
                ok = false;
                health = "degraded";
                error_msg = Some(format!("上游返回 HTTP {status}"));
            }
        }
        Err(err) => {
            ok = false;
            health = "unreachable";
            error_msg = Some(if err.is_timeout() {
                "The operation was aborted due to timeout".to_string()
            } else {
                "fetch failed".to_string()
            });
        }
    }
    let latency_ms = (start.elapsed().as_millis() as i64).max(1);
    let checked_at = iso_utc(Utc::now());
    let mut next_schema: Map<String, Value> = row
        .try_get::<Option<Value>, _>("schema_json")
        .ok()
        .flatten()
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();
    next_schema.insert("latencyMs".into(), json!(latency_ms));
    next_schema.insert("health".into(), Value::String(health.to_string()));
    next_schema.insert(
        "lastHttpStatus".into(),
        match http_status {
            Some(s) => json!(s),
            None => Value::Null,
        },
    );
    next_schema.insert(
        "lastError".into(),
        match &error_msg {
            Some(s) => Value::String(s.clone()),
            None => Value::Null,
        },
    );
    next_schema.insert("lastTestedAt".into(), Value::String(checked_at.clone()));
    let next_schema_str = serde_json::to_string(&Value::Object(next_schema))
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    sqlx::query("UPDATE connectors SET schema_json = $1::jsonb, updated_at = NOW() WHERE id = $2")
        .bind(&next_schema_str)
        .bind(id_uuid)
        .execute(&state.db)
        .await
        .map_err(db_err)?;

    let http_part = match http_status {
        Some(s) if s != 0 => format!(", HTTP {s}"),
        _ => String::new(),
    };
    audit_log(
        &state,
        &actor,
        "connector.test",
        "connector",
        Some(&id),
        &format!("探活连接器「{name}」：{health} ({latency_ms}ms{http_part})"),
        None,
    )
    .await;
    Ok(Json(json!({
        "ok": ok,
        "id": id,
        "name": name,
        "endpoint": endpoint,
        "latencyMs": latency_ms,
        "httpStatus": match http_status { Some(s) => json!(s), None => Value::Null },
        "health": health,
        "error": match error_msg { Some(s) => Value::String(s), None => Value::Null },
        "checkedAt": checked_at,
    })))
}

async fn delete_connector(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_req(&state, &headers, &peer, &["ops:write"]).await?;
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let row = sqlx::query(
        "DELETE FROM connectors WHERE id = $1 AND tenant_id = $2::uuid RETURNING id, name",
    )
    .bind(id_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Connector not found".into()));
    };
    let name = string_col(&row, "name");
    audit_log(
        &state,
        &actor,
        "connectors.delete",
        "connector",
        Some(&id),
        &format!("删除外部连接器「{name}」"),
        None,
    )
    .await;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

// ---------------------------------------------------------------------------
// AI providers
// ---------------------------------------------------------------------------

struct ProviderCreateInput {
    name: String,
    provider_type: String,
    base_url: String,
    api_key: String,
    models: Vec<ModelItem>,
    extra_headers: Option<Map<String, Value>>,
    timeout_ms: f64,
    max_retries: f64,
    enabled: bool,
}

fn parse_provider_create(v: &Value) -> Result<ProviderCreateInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let name = parse_req_string(obj, "name", Some(1), Some(100), &mut errs);
    let provider_type = parse_enum_default(
        obj,
        "providerType",
        "openai_compatible",
        &PROVIDER_TYPES,
        "'openai_compatible' | 'anthropic' | 'gemini'",
        &mut errs,
    );
    let base_url = parse_req_string(obj, "baseUrl", Some(1), Some(500), &mut errs);
    let api_key = parse_string_default(obj, "apiKey", "", Some(500), &mut errs);
    let models = parse_models_default(obj, "models", &mut errs);
    let extra_headers = parse_record_string_opt(obj, "extraHeaders", &mut errs);
    let timeout_ms = parse_number_default(
        obj,
        "timeoutMs",
        20000.0,
        false,
        Some(2000.0),
        Some(120000.0),
        &mut errs,
    );
    let max_retries = parse_number_default(
        obj,
        "maxRetries",
        1.0,
        false,
        Some(0.0),
        Some(5.0),
        &mut errs,
    );
    let enabled = parse_bool_default(obj, "enabled", true, &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(ProviderCreateInput {
        name: name.unwrap_or_default(),
        provider_type,
        base_url: base_url.unwrap_or_default(),
        api_key,
        models,
        extra_headers,
        timeout_ms,
        max_retries,
        enabled,
    })
}

struct ProviderUpdateInput {
    name: Option<String>,
    provider_type: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    models: Option<Vec<ModelItem>>,
    extra_headers: Option<Map<String, Value>>,
    timeout_ms: Option<f64>,
    max_retries: Option<f64>,
    enabled: Option<bool>,
}

fn parse_provider_update(v: &Value) -> Result<ProviderUpdateInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let name = parse_opt_string(obj, "name", Some(1), Some(100), &mut errs);
    let provider_type = parse_opt_enum(
        obj,
        "providerType",
        &PROVIDER_TYPES,
        "'openai_compatible' | 'anthropic' | 'gemini'",
        &mut errs,
    );
    let base_url = parse_opt_string(obj, "baseUrl", Some(1), Some(500), &mut errs);
    let api_key = parse_opt_string(obj, "apiKey", Some(1), Some(500), &mut errs);
    let models = parse_models_opt(obj, "models", &mut errs);
    let extra_headers = parse_record_string_opt(obj, "extraHeaders", &mut errs);
    let timeout_ms = parse_opt_number(obj, "timeoutMs", false, Some(2000.0), Some(120000.0), &mut errs);
    let max_retries = parse_opt_number(obj, "maxRetries", false, Some(0.0), Some(5.0), &mut errs);
    let enabled = parse_opt_bool(obj, "enabled", &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(ProviderUpdateInput {
        name,
        provider_type,
        base_url,
        api_key,
        models,
        extra_headers,
        timeout_ms,
        max_retries,
        enabled,
    })
}

fn provider_row_to_json(row: &PgRow) -> Value {
    let id = uuid_string(row, "id");
    let name = string_col(row, "name");
    let provider_type = string_col(row, "provider_type");
    let base_url = string_col(row, "base_url");
    let api_key_masked = string_col(row, "api_key_masked");
    let models = row
        .try_get::<Option<Value>, _>("models_json")
        .ok()
        .flatten()
        .and_then(|v| match v {
            Value::Array(a) => Some(Value::Array(a)),
            _ => None,
        })
        .unwrap_or_else(|| json!([]));
    let timeout_ms = row
        .try_get::<Option<i32>, _>("timeout_ms")
        .ok()
        .flatten()
        .unwrap_or(20000);
    let max_retries = row
        .try_get::<Option<i32>, _>("max_retries")
        .ok()
        .flatten()
        .unwrap_or(1);
    let enabled = bool_col(row, "enabled");
    let health_status = string_col(row, "health_status");
    let last_latency = row
        .try_get::<Option<i32>, _>("last_latency_ms")
        .ok()
        .flatten()
        .map(|v| json!(v))
        .unwrap_or(Value::Null);
    let last_error = opt_string_col(row, "last_error")
        .filter(|s| !s.is_empty())
        .map(Value::String)
        .unwrap_or(Value::Null);
    let last_tested = iso_opt(
        row.try_get::<Option<DateTime<Utc>>, _>("last_tested_at")
            .ok()
            .flatten(),
    );
    let updated_at = iso_opt(
        row.try_get::<Option<DateTime<Utc>>, _>("updated_at")
            .ok()
            .flatten(),
    );
    json!({
        "id": id,
        "name": name,
        "providerType": provider_type,
        "baseUrl": base_url,
        "apiKeyMasked": api_key_masked,
        "models": models,
        "timeoutMs": timeout_ms,
        "maxRetries": max_retries,
        "enabled": enabled,
        "healthStatus": health_status,
        "lastLatencyMs": last_latency,
        "lastError": last_error,
        "lastTestedAt": last_tested,
        "updatedAt": updated_at,
    })
}

async fn invalidate_ai_cache(state: &Arc<AppState>, tenant_id: &str) {
    state.ai.resolver.invalidate(Some(tenant_id));
}

fn pick_model_by_cap(models: &[Value], cap: &str) -> Option<String> {
    for m in models {
        let Some(obj) = m.as_object() else { continue };
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .unwrap_or("");
        if id.is_empty() {
            continue;
        }
        let caps: Vec<String> = match obj.get("capabilities") {
            Some(Value::Array(a)) if !a.is_empty() => {
                a.iter().map(|x| js_string(Some(x))).collect()
            }
            _ => vec!["chat".to_string()],
        };
        if caps.iter().any(|c| c == cap) {
            return Some(id.to_string());
        }
    }
    None
}

async fn auto_bind_unbound_routes(
    state: &Arc<AppState>,
    tenant_id: &str,
    provider_id: &str,
    models: &[Value],
    force_overwrite_chat_reply: bool,
) -> Result<Vec<String>, ApiError> {
    let chat_model = pick_model_by_cap(models, "chat");
    let embed_model = pick_model_by_cap(models, "embedding");
    let rerank_model = pick_model_by_cap(models, "rerank");

    let target_pairs: Vec<(&str, Option<String>, bool)> = vec![
        ("chat_reply", chat_model.clone(), force_overwrite_chat_reply),
        ("intent_router", chat_model.clone(), force_overwrite_chat_reply),
        ("agent_copilot", chat_model.clone(), false),
        ("auto_analysis", chat_model.clone(), false),
        ("faq_generation", chat_model.clone(), false),
        ("lead_extraction", chat_model.clone(), false),
        ("embedding", embed_model, false),
        ("rerank", rerank_model, false),
    ];
    let provider_uuid =
        Uuid::parse_str(provider_id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let mut bound_scenes: Vec<String> = Vec::new();
    for (scene, model, force) in target_pairs {
        let Some(model) = model else { continue };
        if model.is_empty() {
            continue;
        }
        let existing = sqlx::query(
            "SELECT id, primary_provider_id, primary_model, enabled
             FROM ai_scene_routes
             WHERE tenant_id = $1::uuid AND site_id IS NULL AND scene = $2
             LIMIT 1",
        )
        .bind(tenant_id)
        .bind(scene)
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
        let Some(row) = existing else {
            sqlx::query(
                "INSERT INTO ai_scene_routes (
                   tenant_id, site_id, scene, primary_provider_id, primary_model, enabled
                 ) VALUES ($1::uuid, NULL, $2, $3::uuid, $4, TRUE)",
            )
            .bind(tenant_id)
            .bind(scene)
            .bind(provider_uuid)
            .bind(&model)
            .execute(&state.db)
            .await
            .map_err(db_err)?;
            bound_scenes.push(scene.to_string());
            continue;
        };
        let row_id = row
            .try_get::<Uuid, _>("id")
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        let primary_provider_id = row
            .try_get::<Option<Uuid>, _>("primary_provider_id")
            .ok()
            .flatten();
        let primary_model = row
            .try_get::<Option<String>, _>("primary_model")
            .ok()
            .flatten();
        let enabled = bool_col(&row, "enabled");
        let is_unbound = primary_provider_id.is_none()
            || match &primary_model {
                None => true,
                Some(s) => s.trim().is_empty(),
            };
        if force || (enabled && is_unbound) {
            sqlx::query(
                "UPDATE ai_scene_routes
                 SET primary_provider_id = $1::uuid, primary_model = $2,
                     enabled = CASE WHEN $3 THEN TRUE ELSE enabled END,
                     updated_at = NOW()
                 WHERE id = $4",
            )
            .bind(provider_uuid)
            .bind(&model)
            .bind(force)
            .bind(row_id)
            .execute(&state.db)
            .await
            .map_err(db_err)?;
            bound_scenes.push(scene.to_string());
        }
    }
    Ok(bound_scenes)
}

async fn list_providers(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_platform(&state, &headers, &peer, &["read"]).await?;
    let rows = sqlx::query("SELECT * FROM ai_providers WHERE tenant_id = $1::uuid ORDER BY created_at ASC")
        .bind(_actor.tenant_id.as_str())
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;
    let items: Vec<Value> = rows.iter().map(provider_row_to_json).collect();
    Ok(Json(json!({ "items": items })))
}

async fn create_provider(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_platform(&state, &headers, &peer, &["ops:write"]).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_provider_create(&value) {
        Ok(d) => d,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let normalized_url = match validate_external_url(&d.base_url) {
        Ok(n) => n,
        Err(reason) => return Err(ApiError::BadRequest(reason)),
    };
    let crypto = state_crypto(&state);
    let trimmed_key = d.api_key.trim().to_string();
    let enc_key = if !trimmed_key.is_empty() {
        crypto.encrypt(&trimmed_key)
    } else {
        String::new()
    };
    let masked_key = if !trimmed_key.is_empty() {
        mask_secret(&trimmed_key)
    } else {
        "未设置(免密钥)".to_string()
    };
    let enc_headers = match &d.extra_headers {
        Some(map) => {
            let s = serde_json::to_string(&Value::Object(map.clone()))
                .map_err(|e| ApiError::Internal(e.to_string()))?;
            Some(crypto.encrypt(&s))
        }
        None => None,
    };
    let normalized_models: Vec<Value> = d.models.iter().map(|m| m.normalize()).collect();
    let models_str = serde_json::to_string(&Value::Array(normalized_models.clone()))
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let row = sqlx::query(
        "INSERT INTO ai_providers (
           tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked,
           models_json, extra_headers_enc, timeout_ms, max_retries, enabled
         ) VALUES ($1::uuid, $2, $3, $4, $5, $6, $7::jsonb, $8, $9, $10, $11)
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(d.name.trim())
    .bind(&d.provider_type)
    .bind(&normalized_url)
    .bind(&enc_key)
    .bind(&masked_key)
    .bind(&models_str)
    .bind(enc_headers)
    .bind(d.timeout_ms as i32)
    .bind(d.max_retries as i32)
    .bind(d.enabled)
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;

    let provider_id = uuid_string(&row, "id");
    let provider_callable = d.enabled
        && (d.provider_type == "openai_compatible" || !trimmed_key.is_empty());
    let auto_bound = if provider_callable {
        auto_bind_unbound_routes(&state, &actor.tenant_id, &provider_id, &normalized_models, false).await?
    } else {
        Vec::new()
    };
    invalidate_ai_cache(&state, &actor.tenant_id).await;
    let suffix = if auto_bound.is_empty() {
        String::new()
    } else {
        format!(" · 已自动绑定 {}", auto_bound.join(", "))
    };
    audit_log(
        &state,
        &actor,
        "ai.provider.create",
        "ai_provider",
        Some(&provider_id),
        &format!(
            "新增 AI 供应商「{}」({}){}",
            d.name, d.provider_type, suffix
        ),
        None,
    )
    .await;
    let item = provider_row_to_json(&row);
    Ok(Json(json!({ "item": item, "autoBoundScenes": auto_bound })))
}

async fn update_provider(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_platform(&state, &headers, &peer, &["ops:write"]).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_provider_update(&value) {
        Ok(d) => d,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let cur = sqlx::query("SELECT * FROM ai_providers WHERE id = $1 AND tenant_id = $2::uuid")
        .bind(id_uuid)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    let Some(row) = cur else {
        return Err(ApiError::NotFound("AI provider not found".into()));
    };
    let mut next_base_url = string_col(&row, "base_url");
    if let Some(bu) = &d.base_url {
        match validate_external_url(bu) {
            Ok(n) => next_base_url = n,
            Err(reason) => return Err(ApiError::BadRequest(reason)),
        }
    }
    let crypto = state_crypto(&state);
    let mut next_enc_key = string_col(&row, "api_key_enc");
    let mut next_masked = string_col(&row, "api_key_masked");
    if let Some(k) = &d.api_key {
        if !k.is_empty() && !k.contains("****") {
            let trimmed = k.trim().to_string();
            next_enc_key = crypto.encrypt(&trimmed);
            next_masked = mask_secret(&trimmed);
        }
    }
    let row_headers = opt_string_col(&row, "extra_headers_enc");
    let next_headers = match &d.extra_headers {
        Some(map) => {
            let s = serde_json::to_string(&Value::Object(map.clone()))
                .map_err(|e| ApiError::Internal(e.to_string()))?;
            Some(crypto.encrypt(&s))
        }
        None => row_headers,
    };
    let row_models = row
        .try_get::<Option<Value>, _>("models_json")
        .ok()
        .flatten()
        .unwrap_or(Value::Null);
    let next_models = match &d.models {
        Some(models) => Value::Array(models.iter().map(|m| m.normalize()).collect()),
        None => row_models.clone(),
    };
    let next_models_str = serde_json::to_string(&next_models)
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    let row_name = string_col(&row, "name");
    let row_type = string_col(&row, "provider_type");
    let row_timeout = row.try_get::<Option<i32>, _>("timeout_ms").ok().flatten().unwrap_or(0);
    let row_retries = row
        .try_get::<Option<i32>, _>("max_retries")
        .ok()
        .flatten()
        .unwrap_or(0);
    let row_enabled = bool_col(&row, "enabled");

    let next_name = d
        .name
        .as_ref()
        .map(|s| s.trim().to_string())
        .unwrap_or(row_name);
    let next_type = d.provider_type.unwrap_or(row_type);
    let next_timeout = d.timeout_ms.map(|v| v as i32).unwrap_or(row_timeout);
    let next_retries = d.max_retries.map(|v| v as i32).unwrap_or(row_retries);
    let next_enabled = d.enabled.unwrap_or(row_enabled);

    let updated = sqlx::query(
        "UPDATE ai_providers
         SET name = $1, provider_type = $2, base_url = $3, api_key_enc = $4, api_key_masked = $5,
             models_json = $6::jsonb, extra_headers_enc = $7, timeout_ms = $8, max_retries = $9,
             enabled = $10, updated_at = NOW()
         WHERE id = $11 AND tenant_id = $12::uuid
         RETURNING *",
    )
    .bind(&next_name)
    .bind(&next_type)
    .bind(&next_base_url)
    .bind(&next_enc_key)
    .bind(&next_masked)
    .bind(&next_models_str)
    .bind(next_headers)
    .bind(next_timeout)
    .bind(next_retries)
    .bind(next_enabled)
    .bind(id_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;

    let effective_models: Vec<Value> = match &next_models {
        Value::Array(arr) => arr.clone(),
        _ => Vec::new(),
    };
    let updated_enabled = bool_col(&updated, "enabled");
    let updated_type = string_col(&updated, "provider_type");
    let updated_key = string_col(&updated, "api_key_enc");
    let updated_callable =
        updated_enabled && (updated_type == "openai_compatible" || !updated_key.is_empty());
    let auto_bound = if updated_callable {
        auto_bind_unbound_routes(&state, &actor.tenant_id, &id, &effective_models, false).await?
    } else {
        Vec::new()
    };
    invalidate_ai_cache(&state, &actor.tenant_id).await;
    let updated_name = string_col(&updated, "name");
    audit_log(
        &state,
        &actor,
        "ai.provider.update",
        "ai_provider",
        Some(&id),
        &format!("更新 AI 供应商「{updated_name}」配置"),
        None,
    )
    .await;
    let item = provider_row_to_json(&updated);
    Ok(Json(json!({ "item": item, "autoBoundScenes": auto_bound })))
}

async fn bind_provider_as_default(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_platform(&state, &headers, &peer, &["ops:write"]).await?;
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let cur = sqlx::query(
        "SELECT id, name, provider_type, api_key_enc, models_json, enabled
         FROM ai_providers WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(id_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(row) = cur else {
        return Err(ApiError::NotFound("AI provider not found".into()));
    };
    let name = string_col(&row, "name");
    let provider_type = string_col(&row, "provider_type");
    let api_key_enc = string_col(&row, "api_key_enc");
    let enabled = bool_col(&row, "enabled");
    if !enabled {
        return Err(ApiError::BadRequest(
            "该供应商当前已停用，请先启用后再设为默认对话模型".into(),
        ));
    }
    if provider_type != "openai_compatible" && api_key_enc.trim().is_empty() {
        return Err(ApiError::BadRequest(
            "该供应商尚未配置 API Key，请先填写密钥后再设为默认对话模型".into(),
        ));
    }
    let raw_models: Vec<Value> = row
        .try_get::<Option<Value>, _>("models_json")
        .ok()
        .flatten()
        .and_then(|v| match v {
            Value::Array(a) => Some(a),
            _ => None,
        })
        .unwrap_or_default();
    let body_val = parse_json_body(&body)?;
    let requested = body_val
        .as_object()
        .and_then(|o| o.get("model"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let fallback = pick_model_by_cap(&raw_models, "chat");
    let chosen_model = requested.or(fallback);
    let Some(chosen_model) = chosen_model else {
        return Err(ApiError::BadRequest(
            "该供应商尚未配置支持「对话 (chat)」能力的模型，请先添加或拉取对话模型".into(),
        ));
    };
    let mut models_with_chosen_first: Vec<Value> = Vec::new();
    models_with_chosen_first.push(json!({
        "id": chosen_model,
        "capabilities": ["chat"],
    }));
    let chosen_val = Value::String(chosen_model.clone());
    for m in &raw_models {
        if m.get("id") != Some(&chosen_val) {
            models_with_chosen_first.push(m.clone());
        }
    }
    let bound_scenes =
        auto_bind_unbound_routes(&state, &actor.tenant_id, &id, &models_with_chosen_first, true).await?;
    invalidate_ai_cache(&state, &actor.tenant_id).await;
    audit_log(
        &state,
        &actor,
        "ai.provider.bind_default",
        "ai_provider",
        Some(&id),
        &format!("将「{name} / {chosen_model}」设为在线 Agent 客服默认主模型"),
        None,
    )
    .await;
    Ok(Json(json!({
        "ok": true,
        "providerName": name,
        "model": chosen_model,
        "boundScenes": bound_scenes,
    })))
}

async fn delete_provider(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_platform(&state, &headers, &peer, &["ops:write"]).await?;
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let row = sqlx::query(
        "DELETE FROM ai_providers WHERE id = $1 AND tenant_id = $2::uuid RETURNING id, name",
    )
    .bind(id_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("AI provider not found".into()));
    };
    let name = string_col(&row, "name");
    invalidate_ai_cache(&state, &actor.tenant_id).await;
    audit_log(
        &state,
        &actor,
        "ai.provider.delete",
        "ai_provider",
        Some(&id),
        &format!("删除 AI 供应商「{name}」"),
        None,
    )
    .await;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

async fn test_provider(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_platform(&state, &headers, &peer, &["ops:write"]).await?;
    let value = parse_json_body(&body)?;
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let cur = sqlx::query(
        "SELECT id, name, models_json FROM ai_providers WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(id_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(row) = cur else {
        return Err(ApiError::NotFound("AI provider not found".into()));
    };
    let name = string_col(&row, "name");
    let models: Vec<Value> = row
        .try_get::<Option<Value>, _>("models_json")
        .ok()
        .flatten()
        .and_then(|v| match v {
            Value::Array(a) => Some(a),
            _ => None,
        })
        .unwrap_or_default();
    let requested = value
        .as_object()
        .and_then(|o| o.get("testModel"))
        .and_then(|v| {
            if js_truthy(Some(v)) {
                Some(js_string(Some(v)))
            } else {
                None
            }
        })
        .filter(|s| !s.is_empty());
    let default_chat_model = requested.or_else(|| {
        for m in &models {
            let caps = m
                .get("capabilities")
                .and_then(|c| match c {
                    Value::Array(a) => Some(a),
                    _ => None,
                })
                .cloned()
                .unwrap_or_default();
            if caps.iter().any(|c| c.as_str() == Some("chat")) {
                if let Some(idv) = m.get("id") {
                    return Some(js_string(Some(idv)));
                }
            }
        }
        None
    });
    let provider_id_canon = id_uuid.to_string();
    let result = state
        .ai
        .test_provider(
            actor.tenant_id.as_str(),
            &provider_id_canon,
            default_chat_model.as_deref().filter(|s| !s.is_empty()),
        )
        .await;
    let ok = result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let latency_i32: Option<i32> = result
        .get("latencyMs")
        .filter(|v| !v.is_null())
        .and_then(|v| v.as_f64())
        .map(|f| f as i32);
    let last_error: Option<String> = if ok {
        None
    } else {
        let err = truthy_string(result.get("error"), "Unknown error");
        Some(js_slice(&err, 400))
    };
    sqlx::query(
        "UPDATE ai_providers
         SET health_status = $1, last_latency_ms = $2, last_error = $3, last_tested_at = NOW(), updated_at = NOW()
         WHERE id = $4",
    )
    .bind(if ok { "healthy" } else { "error" })
    .bind(latency_i32)
    .bind(last_error)
    .bind(id_uuid)
    .execute(&state.db)
    .await
    .map_err(db_err)?;

    let mut meta = Map::new();
    if let Some(v) = result.get("latencyMs") {
        if v.is_null() {
            meta.insert("latencyMs".to_string(), Value::Null);
        } else if let Some(f) = v.as_f64() {
            meta.insert("latencyMs".to_string(), js_number_json(f));
        } else {
            meta.insert("latencyMs".to_string(), v.clone());
        }
    }
    meta.insert("ok".to_string(), Value::Bool(ok));
    let meta_val = Value::Object(meta);
    audit_log(
        &state,
        &actor,
        "ai.provider.test",
        "ai_provider",
        Some(&id),
        &format!(
            "探活 AI 供应商「{name}」：{}",
            if ok { "成功" } else { "失败" }
        ),
        Some(&meta_val),
    )
    .await;
    let mut out = Map::new();
    out.insert("id".to_string(), Value::String(id));
    out.insert("name".to_string(), Value::String(name));
    if let Value::Object(res_map) = result {
        for (k, v) in res_map {
            out.insert(k, v);
        }
    }
    Ok(Json(Value::Object(out)))
}

async fn fetch_provider_models(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_platform(&state, &headers, &peer, &["ops:write"]).await?;
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let cur = sqlx::query(
        "SELECT id, name, provider_type, api_key_enc, enabled
         FROM ai_providers WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(id_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(row) = cur else {
        return Err(ApiError::NotFound("AI provider not found".into()));
    };
    let name = string_col(&row, "name");
    let provider_type = string_col(&row, "provider_type");
    let api_key_enc = string_col(&row, "api_key_enc");
    let enabled = bool_col(&row, "enabled");
    let provider_id_canon = id_uuid.to_string();
    let result = state.ai.fetch_models(actor.tenant_id.as_str(), &provider_id_canon).await;
    let ok = result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let result_models: Vec<Value> = result
        .get("models")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut auto_bound: Vec<String> = Vec::new();
    if ok && !result_models.is_empty() {
        let models_str = serde_json::to_string(&Value::Array(result_models.clone()))
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        sqlx::query(
            "UPDATE ai_providers SET models_json = $1::jsonb, updated_at = NOW() WHERE id = $2",
        )
        .bind(&models_str)
        .bind(id_uuid)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
        let is_callable =
            enabled && (provider_type == "openai_compatible" || !api_key_enc.is_empty());
        if is_callable {
            auto_bound = auto_bind_unbound_routes(&state, &actor.tenant_id, &id, &result_models, false).await?;
        }
        invalidate_ai_cache(&state, &actor.tenant_id).await;
        let suffix = if auto_bound.is_empty() {
            String::new()
        } else {
            format!(" · 自动绑定 {}", auto_bound.join(", "))
        };
        audit_log(
            &state,
            &actor,
            "ai.provider.fetch_models",
            "ai_provider",
            Some(&id),
            &format!(
                "从「{name}」拉取了 {} 个模型{}",
                result_models.len(),
                suffix
            ),
            None,
        )
        .await;
    }
    let mut out = Map::new();
    out.insert("id".to_string(), Value::String(id));
    if let Value::Object(res_map) = result {
        for (k, v) in res_map {
            out.insert(k, v);
        }
    }
    out.insert(
        "autoBoundScenes".to_string(),
        Value::Array(auto_bound.into_iter().map(Value::String).collect()),
    );
    Ok(Json(Value::Object(out)))
}

// ---------------------------------------------------------------------------
// AI scene routes
// ---------------------------------------------------------------------------

struct UpdateRouteInput {
    site_id: Option<Option<String>>,
    primary_provider_id: Option<Option<String>>,
    primary_model: Option<Option<String>>,
    fallback_provider_id: Option<Option<String>>,
    fallback_model: Option<Option<String>>,
    temperature: Option<f64>,
    max_tokens: Option<f64>,
    timeout_ms: Option<f64>,
    daily_token_limit: Option<Option<i64>>,
    enabled: Option<bool>,
}

fn parse_update_route(v: &Value) -> Result<UpdateRouteInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let site_id = parse_uuid_optional_nullable(obj, "siteId", &mut errs);
    let primary_provider_id = parse_uuid_optional_nullable(obj, "primaryProviderId", &mut errs);
    let primary_model = parse_nullable_opt_string(obj, "primaryModel", None, Some(160), &mut errs);
    let fallback_provider_id = parse_uuid_optional_nullable(obj, "fallbackProviderId", &mut errs);
    let fallback_model = parse_nullable_opt_string(obj, "fallbackModel", None, Some(160), &mut errs);
    let temperature = parse_opt_number(obj, "temperature", false, Some(0.0), Some(2.0), &mut errs);
    let max_tokens = parse_opt_number(obj, "maxTokens", false, Some(64.0), Some(32768.0), &mut errs);
    let timeout_ms = parse_opt_number(obj, "timeoutMs", false, Some(2000.0), Some(120000.0), &mut errs);
    let daily_token_limit = match obj.get("dailyTokenLimit") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => match v_number(v, true, Some(0.0), None) {
            Ok(n) => Some(Some(n as i64)),
            Err(msgs) => {
                for m in msgs {
                    errs.add_field("dailyTokenLimit", m);
                }
                None
            }
        },
    };
    let enabled = parse_opt_bool(obj, "enabled", &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(UpdateRouteInput {
        site_id,
        primary_provider_id,
        primary_model,
        fallback_provider_id,
        fallback_model,
        temperature,
        max_tokens,
        timeout_ms,
        daily_token_limit,
        enabled,
    })
}

fn parse_uuid_optional_nullable(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<Option<String>> {
    match obj.get(field) {
        None => None,
        Some(Value::Null) => Some(None),
        Some(v) => match v_uuid_string(v) {
            Ok(s) => Some(Some(s)),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

#[derive(Clone)]
struct RouteRowData {
    id: String,
    site_id: Option<String>,
    scene: String,
    primary_provider_id: Option<String>,
    primary_provider_name: Option<String>,
    primary_model: Option<String>,
    fallback_provider_id: Option<String>,
    fallback_provider_name: Option<String>,
    fallback_model: Option<String>,
    temperature: Option<f64>,
    max_tokens: Option<i32>,
    timeout_ms: Option<i32>,
    daily_token_limit: Option<i32>,
    enabled: bool,
    updated_at: Option<DateTime<Utc>>,
}

fn format_route(r: &RouteRowData, is_override: bool) -> Value {
    let nonempty = |v: &Option<String>| -> Value {
        match v {
            Some(s) if !s.is_empty() => Value::String(s.clone()),
            _ => Value::Null,
        }
    };
    let temperature = r.temperature.unwrap_or(0.2);
    let max_tokens = r.max_tokens.unwrap_or(1024) as f64;
    let timeout_ms = r.timeout_ms.unwrap_or(20000) as f64;
    let daily_token_limit = match r.daily_token_limit {
        Some(v) => json!(v),
        None => Value::Null,
    };
    json!({
        "id": r.id,
        "siteId": opt_str_value(r.site_id.clone()),
        "isOverride": is_override,
        "scene": r.scene,
        "primaryProviderId": opt_str_value(r.primary_provider_id.clone()),
        "primaryProviderName": nonempty(&r.primary_provider_name),
        "primaryModel": nonempty(&r.primary_model),
        "fallbackProviderId": opt_str_value(r.fallback_provider_id.clone()),
        "fallbackProviderName": nonempty(&r.fallback_provider_name),
        "fallbackModel": nonempty(&r.fallback_model),
        "temperature": js_number_json(temperature),
        "maxTokens": js_number_json(max_tokens),
        "timeoutMs": js_number_json(timeout_ms),
        "dailyTokenLimit": daily_token_limit,
        "enabled": r.enabled,
        "updatedAt": iso_opt(r.updated_at),
    })
}

async fn list_routes(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_platform(&state, &headers, &peer, &["read"]).await?;
    let raw_site_id = q.get("siteId").cloned();
    let site_id = match raw_site_id.as_deref() {
        Some(raw) if raw != "default" && raw != "all" && is_uuid_re(raw) => Some(raw.to_string()),
        _ => None,
    };
    let filter = if site_id.is_some() {
        "r.tenant_id = $1::uuid AND (r.site_id = $2::uuid OR r.site_id IS NULL)"
    } else {
        "r.tenant_id = $1::uuid AND r.site_id IS NULL"
    };
    let sql = format!(
        "SELECT r.id::text AS id, r.site_id::text AS site_id, r.scene,
                pp.name AS primary_provider_name, fp.name AS fallback_provider_name,
                r.primary_provider_id::text AS primary_provider_id, r.primary_model,
                r.fallback_provider_id::text AS fallback_provider_id, r.fallback_model,
                r.temperature::float8 AS temperature, r.max_tokens, r.timeout_ms,
                r.daily_token_limit, r.enabled, r.updated_at
         FROM ai_scene_routes r
         LEFT JOIN ai_providers pp ON pp.id = r.primary_provider_id
         LEFT JOIN ai_providers fp ON fp.id = r.fallback_provider_id
         WHERE {filter}
         ORDER BY r.scene ASC, r.site_id NULLS FIRST"
    );
    let mut query = sqlx::query(&sql).bind(_actor.tenant_id.as_str());
    if let Some(sid) = &site_id {
        let uuid = Uuid::parse_str(sid).map_err(|e| ApiError::Internal(e.to_string()))?;
        query = query.bind(uuid);
    }
    let rows = query.fetch_all(&state.db).await.map_err(db_err)?;
    let mut default_by_scene: HashMap<String, RouteRowData> = HashMap::new();
    let mut override_by_scene: HashMap<String, RouteRowData> = HashMap::new();
    for row in rows {
        let data = RouteRowData {
            id: string_col(&row, "id"),
            site_id: opt_string_col(&row, "site_id"),
            scene: string_col(&row, "scene"),
            primary_provider_id: opt_string_col(&row, "primary_provider_id"),
            primary_provider_name: opt_string_col(&row, "primary_provider_name"),
            primary_model: opt_string_col(&row, "primary_model"),
            fallback_provider_id: opt_string_col(&row, "fallback_provider_id"),
            fallback_provider_name: opt_string_col(&row, "fallback_provider_name"),
            fallback_model: opt_string_col(&row, "fallback_model"),
            temperature: row.try_get::<Option<f64>, _>("temperature").ok().flatten(),
            max_tokens: row.try_get::<Option<i32>, _>("max_tokens").ok().flatten(),
            timeout_ms: row.try_get::<Option<i32>, _>("timeout_ms").ok().flatten(),
            daily_token_limit: row
                .try_get::<Option<i32>, _>("daily_token_limit")
                .ok()
                .flatten(),
            enabled: bool_col(&row, "enabled"),
            updated_at: row
                .try_get::<Option<DateTime<Utc>>, _>("updated_at")
                .ok()
                .flatten(),
        };
        if data.site_id.is_some() {
            override_by_scene.insert(data.scene.clone(), data);
        } else {
            default_by_scene.insert(data.scene.clone(), data);
        }
    }
    let mut items = Vec::new();
    for scene in SCENE_LIST {
        let ov = if site_id.is_some() {
            override_by_scene.get(scene)
        } else {
            None
        };
        if let Some(r) = ov {
            items.push(format_route(r, true));
        } else if let Some(r) = default_by_scene.get(scene) {
            items.push(format_route(r, false));
        } else {
            items.push(json!({
                "id": format!("virtual-{scene}"),
                "siteId": null,
                "isOverride": false,
                "scene": scene,
                "primaryProviderId": null,
                "primaryProviderName": null,
                "primaryModel": null,
                "fallbackProviderId": null,
                "fallbackProviderName": null,
                "fallbackModel": null,
                "temperature": 0.2,
                "maxTokens": 1024,
                "timeoutMs": 20000,
                "dailyTokenLimit": null,
                "enabled": true,
                "updatedAt": null,
            }));
        }
    }
    Ok(Json(json!({
        "scopeSiteId": opt_str_value(site_id),
        "items": items,
    })))
}

async fn delete_site_route_override(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(scene): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_platform(&state, &headers, &peer, &["ops:write"]).await?;
    if !SCENE_LIST.contains(&scene.as_str()) {
        return Err(ApiError::BadRequest(format!("Unsupported scene: {scene}")));
    }
    let site_id = q.get("siteId").cloned().unwrap_or_default();
    if site_id.is_empty() || !is_uuid_re(&site_id) {
        return Err(ApiError::BadRequest(
            "必须指定有效的 siteId 才能移除单站覆写并恢复全局默认继承".into(),
        ));
    }
    let sid_uuid = Uuid::parse_str(&site_id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let row = sqlx::query(
        "DELETE FROM ai_scene_routes
         WHERE tenant_id = $1::uuid AND scene = $2 AND site_id = $3::uuid
         RETURNING id",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&scene)
    .bind(sid_uuid)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let deleted = row.is_some();
    invalidate_ai_cache(&state, &actor.tenant_id).await;
    audit_log(
        &state,
        &actor,
        "ai.route.reset_site_override",
        "ai_scene_route",
        Some(&scene),
        &format!("移除站点 {site_id} 的场景路由「{scene}」覆写，恢复继承租户默认"),
        None,
    )
    .await;
    Ok(Json(json!({
        "reset": true,
        "deleted": deleted,
        "scene": scene,
        "siteId": site_id,
    })))
}

const ROUTE_RETURNING: &str = "RETURNING id::text AS id, tenant_id::text AS tenant_id, site_id::text AS site_id,
    scene, primary_provider_id::text AS primary_provider_id, primary_model,
    fallback_provider_id::text AS fallback_provider_id, fallback_model,
    temperature::text AS temperature, max_tokens, timeout_ms, daily_token_limit,
    extra_config_json, enabled, updated_at";

fn route_raw_row_to_json(row: &PgRow) -> Value {
    json!({
        "id": string_col(row, "id"),
        "tenant_id": string_col(row, "tenant_id"),
        "site_id": opt_str_value(opt_string_col(row, "site_id")),
        "scene": string_col(row, "scene"),
        "primary_provider_id": opt_str_value(opt_string_col(row, "primary_provider_id")),
        "primary_model": opt_str_value(opt_string_col(row, "primary_model")),
        "fallback_provider_id": opt_str_value(opt_string_col(row, "fallback_provider_id")),
        "fallback_model": opt_str_value(opt_string_col(row, "fallback_model")),
        "temperature": opt_str_value(opt_string_col(row, "temperature")),
        "max_tokens": row.try_get::<Option<i32>, _>("max_tokens").ok().flatten().map(|v| json!(v)).unwrap_or(Value::Null),
        "timeout_ms": row.try_get::<Option<i32>, _>("timeout_ms").ok().flatten().map(|v| json!(v)).unwrap_or(Value::Null),
        "daily_token_limit": row.try_get::<Option<i32>, _>("daily_token_limit").ok().flatten().map(|v| json!(v)).unwrap_or(Value::Null),
        "extra_config_json": row.try_get::<Option<Value>, _>("extra_config_json").ok().flatten().unwrap_or(Value::Null),
        "enabled": bool_col(row, "enabled"),
        "updated_at": iso_opt(row.try_get::<Option<DateTime<Utc>>, _>("updated_at").ok().flatten()),
    })
}

async fn upsert_route(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(scene): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_platform(&state, &headers, &peer, &["ops:write"]).await?;
    if !SCENE_LIST.contains(&scene.as_str()) {
        return Err(ApiError::BadRequest(format!("Unsupported scene: {scene}")));
    }
    let value = parse_json_body(&body)?;
    let d = match parse_update_route(&value) {
        Ok(d) => d,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let summary_model = match &d.primary_model {
        Some(Some(s)) if !s.is_empty() => s.clone(),
        _ => "未指定模型".to_string(),
    };
    let site_id: Option<String> = match &d.site_id {
        Some(v) => v.clone(),
        None => None,
    };
    let site_uuid: Option<Uuid> = match &site_id {
        Some(s) => Some(Uuid::parse_str(s).map_err(|e| ApiError::Internal(e.to_string()))?),
        None => None,
    };
    let existing = sqlx::query(
        "SELECT id, primary_provider_id, primary_model, fallback_provider_id, fallback_model,
                temperature::float8 AS temperature, max_tokens, timeout_ms, daily_token_limit, enabled
         FROM ai_scene_routes
         WHERE tenant_id = $1::uuid AND scene = $2 AND site_id IS NOT DISTINCT FROM $3::uuid",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&scene)
    .bind(site_uuid)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;

    let result_row = if let Some(row) = existing {
        let row_id = row
            .try_get::<Uuid, _>("id")
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        let next_primary_provider = match &d.primary_provider_id {
            Some(v) => v.clone(),
            None => opt_uuid_string(&row, "primary_provider_id"),
        };
        let next_primary_model = match &d.primary_model {
            Some(v) => v.clone(),
            None => opt_string_col(&row, "primary_model"),
        };
        let next_fallback_provider = match &d.fallback_provider_id {
            Some(v) => v.clone(),
            None => opt_uuid_string(&row, "fallback_provider_id"),
        };
        let next_fallback_model = match &d.fallback_model {
            Some(v) => v.clone(),
            None => opt_string_col(&row, "fallback_model"),
        };
        let row_temp: f64 = row
            .try_get::<Option<f64>, _>("temperature")
            .ok()
            .flatten()
            .unwrap_or(0.2);
        let next_temp = d.temperature.unwrap_or(row_temp);
        let row_max_tokens = row
            .try_get::<Option<i32>, _>("max_tokens")
            .ok()
            .flatten()
            .unwrap_or(1024);
        let next_max_tokens = d.max_tokens.unwrap_or(row_max_tokens as f64) as i32;
        let row_timeout = row
            .try_get::<Option<i32>, _>("timeout_ms")
            .ok()
            .flatten()
            .unwrap_or(20000);
        let next_timeout = d.timeout_ms.unwrap_or(row_timeout as f64) as i32;
        let row_daily = row
            .try_get::<Option<i32>, _>("daily_token_limit")
            .ok()
            .flatten()
            .map(|v| v as i64);
        let next_daily = match d.daily_token_limit {
            Some(v) => v,
            None => row_daily,
        };
        let row_enabled = bool_col(&row, "enabled");
        let next_enabled = d.enabled.unwrap_or(row_enabled);
        let sql = format!(
            "UPDATE ai_scene_routes
             SET primary_provider_id = $1::uuid, primary_model = $2,
                 fallback_provider_id = $3::uuid, fallback_model = $4,
                 temperature = $5::text::numeric, max_tokens = $6::int4, timeout_ms = $7::int4,
                 daily_token_limit = $8::int4, enabled = $9, updated_at = NOW()
             WHERE id = $10
             {ROUTE_RETURNING}"
        );
        let prim_provider_uuid = match next_primary_provider {
            Some(s) => Some(Uuid::parse_str(&s).map_err(|e| ApiError::Internal(e.to_string()))?),
            None => None,
        };
        let fallback_provider_uuid = match next_fallback_provider {
            Some(s) => Some(Uuid::parse_str(&s).map_err(|e| ApiError::Internal(e.to_string()))?),
            None => None,
        };
        sqlx::query(&sql)
            .bind(prim_provider_uuid)
            .bind(next_primary_model)
            .bind(fallback_provider_uuid)
            .bind(next_fallback_model)
            .bind(crate::util::js_number_to_string(next_temp))
            .bind(next_max_tokens)
            .bind(next_timeout)
            .bind(next_daily.map(|v| v as i32))
            .bind(next_enabled)
            .bind(row_id)
            .fetch_one(&state.db)
            .await
            .map_err(db_err)?
    } else {
        let prim_provider_uuid = match d.primary_provider_id {
            Some(Some(s)) => Some(Uuid::parse_str(&s).map_err(|e| ApiError::Internal(e.to_string()))?),
            _ => None,
        };
        let primary_model = match d.primary_model {
            Some(v) => v,
            None => None,
        };
        let fallback_provider_uuid = match d.fallback_provider_id {
            Some(Some(s)) => Some(Uuid::parse_str(&s).map_err(|e| ApiError::Internal(e.to_string()))?),
            _ => None,
        };
        let fallback_model = match d.fallback_model {
            Some(v) => v,
            None => None,
        };
        let temperature = d.temperature.unwrap_or(0.2);
        let max_tokens = d.max_tokens.unwrap_or(1024.0) as i32;
        let timeout_ms = d.timeout_ms.unwrap_or(20000.0) as i32;
        let daily_limit: Option<i32> = match d.daily_token_limit {
            Some(v) => v.map(|n| n as i32),
            None => None,
        };
        let enabled = d.enabled.unwrap_or(true);
        let sql = format!(
            "INSERT INTO ai_scene_routes (
               tenant_id, site_id, scene, primary_provider_id, primary_model,
               fallback_provider_id, fallback_model, temperature, max_tokens, timeout_ms,
               daily_token_limit, enabled
             ) VALUES ($1::uuid, $2::uuid, $3, $4::uuid, $5, $6::uuid, $7, $8::text::numeric, $9::int4, $10::int4, $11::int4, $12)
             {ROUTE_RETURNING}"
        );
        sqlx::query(&sql)
            .bind(actor.tenant_id.as_str())
            .bind(site_uuid)
            .bind(&scene)
            .bind(prim_provider_uuid)
            .bind(primary_model)
            .bind(fallback_provider_uuid)
            .bind(fallback_model)
            .bind(crate::util::js_number_to_string(temperature))
            .bind(max_tokens)
            .bind(timeout_ms)
            .bind(daily_limit)
            .bind(enabled)
            .fetch_one(&state.db)
            .await
            .map_err(db_err)?
    };
    invalidate_ai_cache(&state, &actor.tenant_id).await;
    audit_log(
        &state,
        &actor,
        "ai.route.update",
        "ai_scene_route",
        Some(&scene),
        &format!("更新场景路由「{scene}」→ {summary_model}"),
        None,
    )
    .await;
    let item = route_raw_row_to_json(&result_row);
    Ok(Json(json!({ "item": item })))
}

async fn get_usage(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_req(&state, &headers, &peer, &["read"]).await?;
    let range = q.get("range").cloned().unwrap_or_else(|| "7d".to_string());
    let days: i64 = if range == "30d" {
        30
    } else if range == "1d" {
        1
    } else {
        7
    };
    let raw_site_id = q.get("siteId").cloned();
    let site_id = match raw_site_id.as_deref() {
        Some(raw) if raw != "all" && is_uuid_re(raw) => Some(raw.to_string()),
        _ => None,
    };
    let range_site_cond = if site_id.is_some() { " AND site_id = $3::uuid" } else { "" };
    let recent_site_cond = if site_id.is_some() { " AND site_id = $2::uuid" } else { "" };
    let site_uuid: Option<Uuid> = match &site_id {
        Some(s) => Some(Uuid::parse_str(s).map_err(|e| ApiError::Internal(e.to_string()))?),
        None => None,
    };

    let summary_sql = format!(
        "SELECT
           COUNT(*)::int AS total_calls,
           COUNT(*) FILTER (WHERE status IN ('ok', 'fallback_ok'))::int AS success_calls,
           COUNT(*) FILTER (WHERE status = 'fallback_ok')::int AS fallback_calls,
           COUNT(*) FILTER (WHERE status = 'error')::int AS error_calls,
           COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
           COALESCE(ROUND(AVG(latency_ms)), 0)::int AS avg_latency_ms
         FROM ai_usage_logs
         WHERE tenant_id = $1::uuid AND created_at >= NOW() - ($2::text || ' days')::interval{range_site_cond}"
    );
    let mut q1 = sqlx::query(&summary_sql)
        .bind(_actor.tenant_id.as_str())
        .bind(days.to_string());
    if let Some(u) = site_uuid {
        q1 = q1.bind(u);
    }
    let summary_row = q1.fetch_optional(&state.db).await.map_err(db_err)?;

    let by_scene_sql = format!(
        "SELECT
           scene,
           COUNT(*)::int AS calls,
           COALESCE(SUM(total_tokens), 0)::bigint AS tokens,
           COALESCE(ROUND(AVG(latency_ms)), 0)::int AS avg_latency_ms
         FROM ai_usage_logs
         WHERE tenant_id = $1::uuid AND created_at >= NOW() - ($2::text || ' days')::interval{range_site_cond}
         GROUP BY scene
         ORDER BY calls DESC"
    );
    let mut q2 = sqlx::query(&by_scene_sql)
        .bind(_actor.tenant_id.as_str())
        .bind(days.to_string());
    if let Some(u) = site_uuid {
        q2 = q2.bind(u);
    }
    let scene_rows = q2.fetch_all(&state.db).await.map_err(db_err)?;

    let recent_sql = format!(
        "SELECT id, site_id, scene, provider_name, model, prompt_tokens, completion_tokens, total_tokens,
                latency_ms, status, error_code, created_at
         FROM ai_usage_logs
         WHERE tenant_id = $1::uuid{recent_site_cond}
         ORDER BY created_at DESC
         LIMIT 30"
    );
    let mut q3 = sqlx::query(&recent_sql).bind(_actor.tenant_id.as_str());
    if let Some(u) = site_uuid {
        q3 = q3.bind(u);
    }
    let recent_rows = q3.fetch_all(&state.db).await.map_err(db_err)?;

    let s = summary_row.as_ref();
    let total_calls = s
        .and_then(|r| r.try_get::<Option<i32>, _>("total_calls").ok().flatten())
        .unwrap_or(0) as i64;
    let success_calls = s
        .and_then(|r| r.try_get::<Option<i32>, _>("success_calls").ok().flatten())
        .unwrap_or(0) as i64;
    let fallback_calls = s
        .and_then(|r| r.try_get::<Option<i32>, _>("fallback_calls").ok().flatten())
        .unwrap_or(0) as i64;
    let error_calls = s
        .and_then(|r| r.try_get::<Option<i32>, _>("error_calls").ok().flatten())
        .unwrap_or(0) as i64;
    let total_tokens = s
        .and_then(|r| r.try_get::<Option<i64>, _>("total_tokens").ok().flatten())
        .unwrap_or(0);
    let avg_latency = s
        .and_then(|r| r.try_get::<Option<i32>, _>("avg_latency_ms").ok().flatten())
        .unwrap_or(0) as i64;
    let success_rate = if total_calls > 0 {
        let raw = (success_calls as f64 / total_calls as f64) * 100.0;
        let rounded = format!("{raw:.1}").parse::<f64>().unwrap_or(raw);
        js_number_json(rounded)
    } else {
        json!(100)
    };

    let by_scene: Vec<Value> = scene_rows
        .iter()
        .map(|r| {
            json!({
                "scene": string_col(r, "scene"),
                "calls": r.try_get::<Option<i32>, _>("calls").ok().flatten().unwrap_or(0) as i64,
                "tokens": r.try_get::<Option<i64>, _>("tokens").ok().flatten().unwrap_or(0),
                "avgLatencyMs": r.try_get::<Option<i32>, _>("avg_latency_ms").ok().flatten().unwrap_or(0) as i64,
            })
        })
        .collect();
    let recent: Vec<Value> = recent_rows
        .iter()
        .map(|r| {
            json!({
                "id": uuid_string(r, "id"),
                "scene": string_col(r, "scene"),
                "providerName": opt_str_value(opt_string_col(r, "provider_name")),
                "model": string_col(r, "model"),
                "promptTokens": r.try_get::<Option<i32>, _>("prompt_tokens").ok().flatten().unwrap_or(0) as i64,
                "completionTokens": r.try_get::<Option<i32>, _>("completion_tokens").ok().flatten().unwrap_or(0) as i64,
                "totalTokens": r.try_get::<Option<i32>, _>("total_tokens").ok().flatten().unwrap_or(0) as i64,
                "latencyMs": r.try_get::<Option<i32>, _>("latency_ms").ok().flatten().unwrap_or(0) as i64,
                "status": string_col(r, "status"),
                "errorCode": opt_str_value(opt_string_col(r, "error_code")),
                "createdAt": iso_opt(r.try_get::<Option<DateTime<Utc>>, _>("created_at").ok().flatten()),
            })
        })
        .collect();

    Ok(Json(json!({
        "range": range,
        "summary": {
            "totalCalls": total_calls,
            "successRatePct": success_rate,
            "fallbackCalls": fallback_calls,
            "errorCalls": error_calls,
            "totalTokens": total_tokens,
            "avgLatencyMs": avg_latency,
        },
        "byScene": by_scene,
        "recent": recent,
    })))
}

// ---------------------------------------------------------------------------
// CLI skill meta / package
// ---------------------------------------------------------------------------

fn resolve_public_urls(headers: &HeaderMap) -> (String, String) {
    let header = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    };
    let proto = header("x-forwarded-proto").unwrap_or_else(|| "http".into());
    let host = header("x-forwarded-host")
        .or_else(|| header("host"))
        .unwrap_or_else(|| "127.0.0.1:8788".into());
    let inferred = format!("{proto}://{host}");
    let pick = |k: &str| -> String {
        std::env::var(k)
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| inferred.clone())
            .trim_end_matches('/')
            .to_string()
    };
    (pick("PUBLIC_API_URL"), pick("PUBLIC_WEB_URL"))
}

fn resolve_cli_bundle_path() -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    let candidates = [
        cwd.join("../cli/dist/smart.mjs"),
        cwd.join("apps/cli/dist/smart.mjs"),
        cwd.join("../../apps/cli/dist/smart.mjs"),
    ];
    for p in candidates {
        if p.exists() {
            return Some(p);
        }
    }
    None
}

async fn skill_meta(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_req(&state, &headers, &peer, &["read"]).await?;
    let (server_url, web_url) = resolve_public_urls(&headers);
    let cli_bundle_path = resolve_cli_bundle_path();
    let cli_bundle_sha256 = match &cli_bundle_path {
        Some(p) => {
            let bytes = std::fs::read(p).map_err(|e| ApiError::Internal(e.to_string()))?;
            Some(sha256_hex(&bytes))
        }
        None => None,
    };
    Ok(Json(json!({
        "skillName": "smart-admin",
        "version": SKILL_VERSION,
        "minCompatibleCliVersion": MIN_COMPATIBLE_CLI_VERSION,
        "serverUrl": server_url,
        "webUrl": web_url,
        "bundleAvailable": cli_bundle_path.is_some(),
        "cliBundleSha256": opt_str_value(cli_bundle_sha256),
        "downloadPath": "/api/v1/cli/skill-package",
    })))
}

struct SkillFile {
    path: String,
    content: String,
    executable: bool,
}

fn build_skill_files(server_url: &str, web_url: &str, cli_content: &str) -> Result<Vec<SkillFile>, ApiError> {
    let config = json!({
        "skillName": "smart-admin",
        "skillVersion": SKILL_VERSION,
        "minCompatibleCliVersion": MIN_COMPATIBLE_CLI_VERSION,
        "serverUrl": server_url,
        "webUrl": web_url,
        "generatedAt": iso_utc(Utc::now()),
    });
    let config_content = serde_json::to_string_pretty(&config)
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(vec![
        SkillFile {
            path: "smart-admin/SKILL.md".to_string(),
            content: build_skill_markdown(server_url, web_url),
            executable: false,
        },
        SkillFile {
            path: "smart-admin/references/command-reference.md".to_string(),
            content: build_command_reference(),
            executable: false,
        },
        SkillFile {
            path: "smart-admin/references/web-iteration-workflow.md".to_string(),
            content: build_web_iteration_workflow(),
            executable: false,
        },
        SkillFile {
            path: "smart-admin/references/faq-portal-ui-workflow.md".to_string(),
            content: build_faq_portal_ui_workflow(),
            executable: false,
        },
        SkillFile {
            path: "smart-admin/scripts/install.sh".to_string(),
            content: build_install_sh(server_url, web_url),
            executable: true,
        },
        SkillFile {
            path: "smart-admin/scripts/install.ps1".to_string(),
            content: build_install_ps1(server_url, web_url),
            executable: false,
        },
        SkillFile {
            path: "smart-admin/cli/smart.mjs".to_string(),
            content: cli_content.to_string(),
            executable: true,
        },
        SkillFile {
            path: "smart-admin/config.template.json".to_string(),
            content: config_content,
            executable: false,
        },
    ])
}

async fn skill_package(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let actor = auth_req(&state, &headers, &peer, &["read"]).await?;
    let (server_url, web_url) = resolve_public_urls(&headers);
    let cli_bundle_path = resolve_cli_bundle_path();
    let cli_content = match &cli_bundle_path {
        Some(p) => std::fs::read_to_string(p).map_err(|e| ApiError::Internal(e.to_string()))?,
        None => "#!/usr/bin/env node\nconsole.error(\"CLI bundle not yet built. Run npm run build:cli first.\");\nprocess.exit(1);\n"
            .to_string(),
    };
    let files = build_skill_files(&server_url, &web_url, &cli_content)?;
    let mut checksum_lines: Vec<String> = Vec::new();
    for f in &files {
        let sha = sha256_hex(f.content.as_bytes());
        let rel = f
            .path
            .strip_prefix("smart-admin/")
            .unwrap_or(f.path.as_str());
        checksum_lines.push(format!("{sha}  {rel}"));
    }
    let checksums_content = format!("{}\n", checksum_lines.join("\n"));

    let cursor = Cursor::new(Vec::<u8>::new());
    let mut zip = ZipWriter::new(cursor);
    let dir_opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o40775);
    let file_opts = |exec: bool| -> SimpleFileOptions {
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        if exec {
            opts.unix_permissions(0o755)
        } else {
            opts
        }
    };
    // Add files in buildSkillFiles insertion order; replicate JSZip auto folders.
    let mut dirs_added: Vec<String> = Vec::new();
    let add_file = |zip: &mut ZipWriter<Cursor<Vec<u8>>>,
                        f: &SkillFile,
                        dirs_added: &mut Vec<String>|
     -> Result<(), ApiError> {
        if let Some((parent, _)) = f.path.rsplit_once('/') {
            let parent_dir = format!("{parent}/");
            if !dirs_added.iter().any(|d| d == &parent_dir) {
                zip.add_directory(parent_dir.as_str(), dir_opts)
                    .map_err(|e| ApiError::Internal(e.to_string()))?;
                dirs_added.push(parent_dir);
            }
        }
        zip.start_file(f.path.as_str(), file_opts(f.executable))
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        zip.write_all(f.content.as_bytes())
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        Ok(())
    };
    for f in &files {
        add_file(&mut zip, f, &mut dirs_added)?;
    }
    let checksum_file = SkillFile {
        path: "smart-admin/CHECKSUMS.sha256".to_string(),
        content: checksums_content,
        executable: false,
    };
    add_file(&mut zip, &checksum_file, &mut dirs_added)?;
    let cursor = zip
        .finish()
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let buffer = cursor.into_inner();

    audit_log(
        &state,
        &actor,
        "cli.skill.download",
        "skill_package",
        Some(&format!("v{SKILL_VERSION}")),
        &format!("下载 AIChat 运维 Skill 安装包 (v{SKILL_VERSION})"),
        None,
    )
    .await;

    let _ = js_encode_uri_component;
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/zip")
        .header(
            "content-disposition",
            format!("attachment; filename=\"smart-admin-skill-v{SKILL_VERSION}.zip\""),
        )
        .header("x-smart-skill-version", SKILL_VERSION)
        .body(Body::from(buffer))
        .map_err(|e| ApiError::Internal(e.to_string()))
}

// ---------------------------------------------------------------------------
// Embedded Skill text (generated from buildSkillMarkdown/buildSkillFiles)
// ---------------------------------------------------------------------------

const SKILL_MD_TEMPLATE: &str = r#"---
name: smart-admin
display_name: 客服系统（AIChat）CLI 全量运维与代码/页面热发布
description: 通过 smart CLI 完整管理客服系统（AIChat）全量管理员能力（多站点配置与接入诊断、双模式 AI 回复与留资策略、独立 FAQ 域名绑定、会话协同、营销线索清洗与导出、AI 模型供应商与场景路由、知识库与向量索引、FAQ 中心与修订审核、关键词库、AOP 流程与连接器、自动质检、用户账号与设备配对审批），并支持线上直接拉取、更新、零停机发布及秒级回滚前端页面代码（console / widget / faq-portal）与服务端全栈系统代码（system）。不用于普通访客对话或绕过接口直接修改生产数据库。
version: "1.4.0"
---

# 客服系统（AIChat）CLI 全量运维与线上代码/页面热迭代

## 1. CLI 入口、安全设备绑定与自升级

1. 运行 `smart --help`（或在仓库内运行 `npm run cli -- --help`）查看全部子命令；自动化调用务必附带 `--json`。
2. 执行前先运行 `smart auth status --json` 核验当前 Profile、连通状态、目标地址、已授权限域与 CLI 版本兼容性；若提示服务端有新版 Skill，直接运行 `smart auth upgrade-skill --json` 一键在线更新本机 CLI 与 Skill。
3. 首次连接或新增管理员设备时，运行：
   ```bash
   smart auth login --profile default --server "@@SERVER_URL@@" --web-url "@@WEB_URL@@" --name "<设备名>" --scopes "read,ops:write,web:deploy,auth:admin"
   ```
   保持终端等待，把输出中的配对短码（`OMD-XXXXXX`）与审批链接 `@@WEB_URL@@/cli?code=...` 发给管理员。管理员在后台「CLI 发布 → CLI 设备授权」核对设备信息、按需勾选权限域并点击「批准永久授权」后，CLI 自动拉取并保存永久令牌（随时可在后台或通过 `smart auth revoke <id>` 一键吊销，秒级失效）。
4. 凭据保存在 `~/.smart/credentials.json`（权限 `0600`，支持 `--profile` 多环境切换）。**严禁读取、打印、上传或复制该凭据文件内容。**

## 2. 全量管理员后台能力路由（100% 对齐后台功能）

完整参数见 [references/command-reference.md](references/command-reference.md)：

- **健康与总览**：`health`、`dashboard [--range 7d|30d] [--site <siteId>]`
- **多站点配置、双模式策略、接入诊断与独立 FAQ 域名**：`sites list / get <id> / diagnostics <id> / create / update <id> / rotate-secret <id> / delete <id> / demo-init / demo-clear`、`sites faq-config get|set <siteId>`、`sites domains list|add|verify|set-primary|delete <siteId>`
- **会话与人机协同**：`conversations list [--site <siteId>] / get / reply / note / takeover / handback / resolve / copilot / analyze`
- **营销线索、AI 清洗与导出**：`leads list / get / create / update / parse-preview / clean <id> / batch-clean / export [--out leads.csv] / delete`
- **AI 供应商、场景路由与策略**：`ai providers list / create / update / fetch-models / test / delete`、`ai routes get / set / reset`、`ai policy get / set`、`ai usage`
- **知识库、归属范围与向量索引**：`knowledge list / create / upload / scope <id> --sites <id1,id2|global> / sync / reindex --wait / search / delete`
- **FAQ 中心、版本修订审核与候选池**：`faqs list / get / create / update / export / generate / batch-generate / reviews / revision <faqId> <revId> --action approve|reject|rollback / publish / archive / delete / config get|set`、`faq list / generate / mine / update / approve / reject / publish / batch-publish / delete`
- **FAQ 前台 UI 主题迭代**：`faq-portal themes / pull [--theme <key>] --out <dir> / preview --dir <dir> [--site <id|key>]`
- **关键词库管理**：`keywords list / create / batch-create / update <id> / delete <id>`
- **AOP 业务流程与连接器全生命周期**：`procedures list / create / update <id> / toggle <id> / delete <id>`、`connectors list / create / update <id> / test <id> / delete <id>`
- **自动质检与缺口分析**：`qa list / gaps / run --wait`
- **用户账号、设备审批、任务与审计**：`users list / create --username ... / update <id> / reset-password <id> / delete <id> / logs <id>`、`auth devices / revoke / pair-pending / pair-approve / pair-reject / password / upgrade-skill`、`jobs list / get / watch`、`audit list`

写操作执行前先用对应的 `list` / `get` 核对站点与目标 ID，完成后复查并向用户汇报实际变更结果。

## 3. 线上直接更新页面代码与全栈系统代码（零停机发布与秒级回滚）

完整流程见 [references/web-iteration-workflow.md](references/web-iteration-workflow.md) 与 [references/faq-portal-ui-workflow.md](references/faq-portal-ui-workflow.md)：

1. **无本地仓库机器随时拉取线上完整源码**：
   - 运行 `smart system pull --out ./smart-src --json` 即可从线上导出脱敏完整工程源码（自动剔除 `.env` 与密钥），在任意管理员设备上直接修改前后端代码。
2. **前端三端页面代码零停机热更新（`console` 管理中台 / `widget` 嵌入挂件 / `faq-portal` 帮助中心）**：
   - 修改页面或主题后，先预检：`smart web deploy --target console|widget|faq-portal [--theme <key>] [--dir <dir>] --dry-run --json`
   - 正式零停机发布：`smart web deploy --target console|widget|faq-portal [--theme <key>] [--dir <dir>] --note "<改动说明>" --json`
   - 拉取线上页面产物包：`smart web pull --target console|widget|faq-portal --out ./bundle --json`
3. **服务端全栈系统代码在线热更新（`api` / `ai-engine` / `cli` / `packages` + 前端同步构建）**：
   - 先预检类型与源码包：`smart system deploy [--dir ./smart-src] --dry-run --json`
   - 正式推送并在服务端自动备份、热编译、同步前端产物与平滑重启核验：
     ```bash
     smart system deploy [--dir ./smart-src] --note "<本次系统代码升级说明>" --json
     ```
4. **线上版本核验与一键回滚**：
   - 查看状态与历史版本：`smart system status --json`、`smart web releases --target console|widget|faq-portal --json`、`smart system releases --json`
   - 秒级回滚前端页面：`smart web rollback <WEB|WIDGET|FAQ-releaseNo> --json`
   - 一键回滚服务端系统代码：`smart system rollback <SYS-releaseNo> --json`
"#;

const COMMAND_REFERENCE_TEMPLATE: &str = r##"# 客服系统（AIChat）CLI 命令全集参考 (v1.4.0)

全局选项（适用于所有子命令）：
- `--json`：以严格 JSON 格式输出（AI Agent 自动化推荐）
- `--profile <name>`：切换凭据 Profile（默认使用 `defaultProfile`）
- `--server <url>`：临时覆盖后端地址
- `--wait`：对异步任务自动轮询直至完成

## 认证、设备审批与 Skill 自升级
- `smart auth login --server <url> --web-url <url> --name "<设备名>" [--profile default] [--scopes read,ops:write,web:deploy,auth:admin]`
- `smart auth status [--json]`
- `smart auth profiles [--json]`
- `smart auth use <profile>`
- `smart auth logout [--profile <name>]`
- `smart auth password --current "<旧密码>" --new "<新密码>" [--json]`
- `smart auth devices [--json]`
- `smart auth revoke <deviceId> [--json]`
- `smart auth pair-pending [--json]`
- `smart auth pair-approve <OMD-XXXXXX> [--scopes read,ops:write,web:deploy,auth:admin] [--json]`
- `smart auth pair-reject <OMD-XXXXXX> [--json]`
- `smart auth upgrade-skill [--target all|agents|claude|codex] [--json]`

## 健康与总览
- `smart health [--json]`
- `smart dashboard [--range 7d|30d] [--site <siteId>] [--json]`

## 多站点配置、双模式策略、接入诊断与独立域名
- `smart sites list [--json]`
- `smart sites get <siteId|siteKey> [--json]`
- `smart sites diagnostics <siteId> [--json]`
- `smart sites create --name "<名>" --domain "<域名>" [--color "#0F62FE"] [--chat-mode service|marketing|hybrid] [--brand-title "..."] [--welcome "..."] [--kb-scope "..."] [--json]`
- `smart sites update <siteId> [--name "..."] [--status active|paused] [--domains "a.com,b.com"] [--chat-mode service|marketing|hybrid] [--color "#0F62FE"] [--position right|left] [--brand-title "..."] [--welcome "..."] [--quick-prompts "问题1,问题2"] [--hmac-enabled true|false] [--spa-tracking true|false] [--persona-name "..."] [--persona-title "..."] [--value-hook "..."] [--sla-text "..."] [--lead-timing first_turn|after_answer|intent_or_turn2] [--intent-keywords "报价,价格"] [--system-prompt "..."] [--persist-history true|false] [--show-citations true|false] [--json-file ./patch.json] [--json]`
- `smart sites rotate-secret <siteId> [--json]`
- `smart sites delete <siteId> [--json]`
- `smart sites demo-init [--json]` / `smart sites demo-clear [--json]`
- `smart sites faq-config get <siteId> [--json]`
- `smart sites faq-config set <siteId> [--faq-enabled true|false] [--portal-enabled true|false] [--disabled-action not_found|redirect|maintenance] [--redirect-url "<url>"] [--redirect-status 301|302] [--preserve-path true|false] [--allow-default-path true|false] [--force-primary true|false] [--include-global true|false] [--embed-widget true|false] [--seo-index true|false] [--theme "<themeKey>"] [--portal-title "..."] [--portal-subtitle "..."] [--home-url "..."] [--logo-url "..."] [--favicon-url "..."] [--footer-text "..."] [--seo-description "..."] [--custom-css "..."] [--custom-css-file ./custom.css] [--header-links-json '[...]'] [--json]`
- `smart sites domains list <siteId> / add <siteId> --domain "<help.brand.com>" [--primary true|false] [--protocol https|http] / verify <siteId> <domainId> / set-primary <siteId> <domainId> / delete <siteId> <domainId>`

## 会话与人机协同
- `smart conversations list [--status all|handoff_pending|human_active|ai_active|resolved] [--site <siteId>] [--q "<词>"] [--json]`
- `smart conversations get <id> / reply <id> --content "<文案>" / note <id> --content "<内部备注>" / takeover <id> / handback <id> / resolve <id> / copilot <id> / analyze <id> [--json]`

## 营销线索管理、AI 清洗与 CSV 导出
- `smart leads list [--site <siteId>] [--status new|contacted|qualified|closed|invalid] [--intent A|B|C] [--clean-status pending|cleaned|needs_review|invalid] [--q "<搜索>"] [--json]`
- `smart leads get <leadId> [--json]`
- `smart leads create --site <siteId> [--phone "..."] [--wechat "..."] [--name "..."] [--company "..."] [--email "..."] [--city "..."] [--budget "..."] [--raw-text "..."] [--ai-clean true|false] [--json]`
- `smart leads update <leadId> [--status ...] [--intent A|B|C] [--score 0-100] [--tags "高意向,企业版"] [--owner "..."] [--notes "..."] [--phone "..."] [--wechat "..."] [--name "..."] [--company "..."] [--email "..."] [--city "..."] [--budget "..."] [--intent-summary "..."] [--clean-status ...] [--next-follow-up "2026-12-20T10:00:00+08:00"] [--json]`
- `smart leads parse-preview --raw-text "<客户原话>" [--site <siteId>] [--json]`
- `smart leads clean <leadId> [--json]`
- `smart leads batch-clean [--site <siteId>] [--ids "id1,id2"] [--only-pending true|false] [--json]`
- `smart leads export [--site <siteId>] [--status ...] [--intent ...] [--out ./leads.csv] [--json]`
- `smart leads delete <leadId> [--json]`

## AI 供应商、场景路由、策略与用量
- `smart ai providers list [--json]`
- `smart ai providers create --name "<名称>" --type openai_compatible|anthropic|gemini --base-url "<url>" --api-key "<key>" [--models "gpt-4o-mini:chat,text-embedding-3-small:embedding"] [--timeout 20000]`
- `smart ai providers update <providerId> [--name ...] [--base-url ...] [--api-key ...] [--models ...] [--timeout ...] [--max-retries ...] [--enabled true|false]`
- `smart ai providers fetch-models <providerId> [--json]`
- `smart ai providers test <providerId> [--model <modelId>] [--json]`
- `smart ai providers delete <providerId> [--json]`
- `smart ai routes get [--site <siteId>] [--json]`
- `smart ai routes set --scene <scene> [--site <siteId>] --provider <providerId> --model <modelId> [--fallback-provider <id> --fallback-model <m>] [--temperature 0.2] [--max-tokens 1536] [--daily-token-limit <n>]`
- `smart ai routes reset <scene> --site <siteId> [--json]`
- `smart ai policy get / set [--confidence <30-99>] [--refund-cap <n>] [--supervisor true|false] [--router-model ...] [--reasoner-model ...]`
- `smart ai usage [--range 1d|7d|30d] [--site <siteId>] [--json]`

## 知识库、FAQ 中心与关键词库
- `smart knowledge list [--site <siteId>] [--scope-mode effective|exclusive|global] / create --title "<标题>" [--type file|sitemap|faq|api] [--url "<url>"] [--content "<正文>"] [--sites "id1,id2"] / upload <filepath> [--title "<标题>"] [--sites "id1,id2"] / scope <id> --sites "id1,id2|global" / sync <id> / reindex [--source <id>] [--site <siteId>] [--wait] / search "<问题>" [--site <siteId>] / delete <id>`
- `smart faqs list [--site <siteId>] [--status draft|pending_review|published|archived] [--q "<词>"] / get <id> / create --question "<问题>" (--answer "<Markdown>"|--answer-file ./a.md) [--site <siteId>] [--category "..."] / update <id> [...] / export <id> [--format md|html] [--out ./faq.md] / generate --question "<问题>"|--conversation <id>|--keyword <id> / batch-generate [--site <id>] [--limit 20] / reviews [--site <id>] / revision <faqId> <revId> --action approve|reject|rollback / publish <id> / archive <id> / delete <id>`
- `smart faqs config get / set [--module-enabled true|false] [--hide-menu true|false] [--portal-enabled true|false] [--global-hub true|false] [--disabled-action not_found|redirect|maintenance] [--redirect-url "<url>"] [--redirect-status 301|302] [--cname-target "<host>"] [--default-theme "<key>"] [--auto-trigger true|false] [--auto-publish true|false] [--sync-kb true|false] [--json]`
- `smart faq-portal themes / pull [--theme default] [--release <releaseNo>] --out ./faq-ui / preview --dir ./faq-ui [--site <siteId|siteKey>] [--port 4175] [--mock]`
- `smart faq list [--status draft|approved|published] [--site <siteId>] / generate --source <sourceId> [--count 6] [--wait] / mine [--days 14] [--site <siteId>] [--max 8] [--wait] / update <id> [--question ...] [--answer ...] / approve <id> / reject <id> / publish <id> / batch-publish [--ids "id1,id2"] [--site <id>] / delete <id>`
- `smart keywords list [--site <siteId>] [--coverage covered|gap] [--priority high|medium|low] [--q "<词>"] / create --keyword "<关键词>" [--site <siteId>] [--category "..."] [--synonyms "a,b"] / batch-create (--lines "..."|--file ./kw.txt) [--site <siteId>] / update <id> [...] / delete <id>`

## 质检、AOP 流程与连接器、用户、任务与审计
- `smart qa list [--site <siteId>] / gaps [--site <siteId>] / run [--limit 20] [--site <siteId>] [--wait]`
- `smart procedures list [--site <siteId>] / create --name "<名称>" --trigger "<触发描述>" (--steps "<步骤>"|--steps-file ./s.md) [--sites "id1,id2"] [--require-auth true|false] [--guardrail "..."] [--tools "t1,t2"] / update <id> [...] / toggle <id> / delete <id>`
- `smart connectors list [--site <siteId>] / create --name "<名称>" --type mcp|rest --endpoint "<URL>" [--auth-config "API Key"] [--timeout 10000] [--desc "..."] [--sites "id1,id2"] / update <id> [...] / test <id> / delete <id>`
- `smart users list / create --username "<账号>" --name "<姓名>" --password "<密码>" [--role super_admin|ops|agent] / update <id> [--name ...] [--role ...] [--status active|disabled] / reset-password <id> --password "<新密码>" / delete <id> / logs <id>`
- `smart jobs list / get <jobId> / watch <jobId>`
- `smart audit list [--limit 50]`

## 前端页面热发版与全栈系统代码在线更新
- `smart web pull [--target console|widget|faq-portal] [--theme <key>] [--release <no>] --out <dir> [--json]`
- `smart web build [--target console|widget|faq-portal] [--theme <key>] [--dir <dir>] [--json]`
- `smart web deploy [--target console|widget|faq-portal] [--theme <key>] [--dir <dir>] --note "<说明>" [--dry-run] [--skip-build] [--json]`
- `smart web releases [--target console|widget|faq-portal] [--theme <key>] [--json]`
- `smart web current [--json]`
- `smart web rollback <releaseNo> [--target console|widget|faq-portal] [--json]`
- `smart system status [--json]`
- `smart system pull [--out ./smart-src] [--json]`
- `smart system deploy [--dir <repoDir>] --note "<说明>" [--with-web true|false] [--restart true|false] [--skip-typecheck] [--dry-run] [--json]`
- `smart system releases [--json]`
- `smart system rollback <SYS-releaseNo> [--with-web true|false] [--restart true|false] [--json]`
"##;

const WEB_ITERATION_WORKFLOW_TEMPLATE: &str = r#"# 客服系统（AIChat）页面代码与全栈系统代码线上热迭代 SOP

## 一、适用范围
1. **前端三端零停机页面热发布（`smart web`）**：
   - 管理中台：`apps/console`（`--target console`）
   - 嵌入客服挂件：`apps/widget`（`--target widget`）
   - FAQ 前台三页主题包：`apps/faq-portal/themes/<themeKey>` 或外部 `--dir`（`--target faq-portal --theme <themeKey>`，详见 `faq-portal-ui-workflow.md`）
2. **服务端全栈系统代码在线热更新（`smart system`，需 `auth:admin + web:deploy`）**：
   - 涵盖 `apps/api`、`apps/ai-engine`、`apps/cli`、`packages/*`、`infra/*` 及前端工程源码；支持在无本地仓库的管理员设备上直接从线上 `pull` 源码、修改后 `deploy` 热编译并平滑重启生效。

## 二、前端页面零停机发布步骤
1. **环境核对**：运行 `smart auth status --json`，确认目标 Profile 与 `web:deploy` 权限域无误。
2. **（可选）无本地仓库时先拉取源码或线上页面包**：
   - 拉取完整工程源码：`smart system pull --out ./smart-src --json`（进入目录安装依赖后即可修改 `apps/console` 或 `apps/widget`）
   - 或仅拉取某端线上静态/主题包：`smart web pull --target widget --out ./widget-bundle --json`
3. **本地预检**：运行 `smart web deploy --target console --dry-run --json` 执行完整 typecheck、build 与 SHA-256 清单校验。
4. **零停机推送上线**：
   ```bash
   smart web deploy --target console --note "简述本次页面改动内容" --json
   ```
   后端自动完成路径安全校验、MinIO 归档并原子切换 `current` 目录，Nginx 即时生效且 `index.html` 不缓存。
5. **异常秒级回滚**：
   ```bash
   smart web rollback <上一稳定releaseNo> --target console --json
   ```

## 三、服务端全栈系统代码在线更新步骤
1. **本地类型与打包预检**：
   ```bash
   smart system deploy --dry-run --json
   ```
   自动剔除 `.env*`、密钥、`node_modules`、`data/` 等敏感与运行时文件并校验 SHA-256。
2. **推送服务端热编译与平滑重启**：
   ```bash
   smart system deploy --note "简述后端接口或 AI 引擎升级内容" --json
   ```
   服务端先备份当前线上源码（若编译失败自动自愈恢复），随后执行 `npm run build`、默认同步激活新编译的前端产物、刷新 AI Engine 并平滑重启 API，CLI 会自动轮询 `/api/health` 与 `/api/v1/system/status` 直至新版本就绪。
3. **更新本机 CLI / Skill（如修改了 `apps/cli`）**：
   ```bash
   smart auth upgrade-skill --json
   ```
4. **一键回滚系统代码**：
   ```bash
   smart system releases --json
   smart system rollback <上一稳定SYS-releaseNo> --json
   ```
"#;

const FAQ_PORTAL_UI_WORKFLOW_TEMPLATE: &str = r#"# 客服系统（AIChat）FAQ 前台三页 UI 迭代与主题发版 SOP

## 1. 主题目录与必需文件契约
每个 FAQ 前台主题包均为沙箱化 Handlebars 模板 + 静态资源目录（无服务端 JS 执行，零 RCE 风险，100% SSR SEO/GEO 友好）：
```text
<theme-dir>/
├── theme.json            # 必填：themeKey, name, version, description
├── layout.hbs            # 必填：公共 HTML 壳（必须包含 <title>、canonical、{{{body}}}、SEO JSON-LD 与静态资源引入）
├── home.hbs              # 必填：FAQ 首页（搜索 Hero + 热门词 + 分类宫格 + 热门问题 + 最近更新 + 客服引导）
├── list.hbs              # 必填：FAQ 列表页（面包屑 + 分类/标签筛选 + 搜索 + 排序 + 服务端分页）
├── detail.hbs            # 必填：FAQ 详情页（面包屑 + TL;DR 直答 + Markdown 正文 + TOC 目录 + 反馈 + 相关推荐 + 上下篇）
├── unavailable.hbs       # 必填：站点关闭前台且选择维护页时的提示模板
├── partials/             # 可选：公共局部片段（*.hbs，自动注册为 {{> name}}）
└── assets/               # 静态资源（portal.css, portal.js, 图片等），模板中统一用 {{assetUrl "portal.css"}} 引用以自动破缓存
```

## 2. 模板核心变量与安全 Helpers
- **公共上下文**：`pageType` (`home|list|detail|unavailable`)、`site` (`portalTitle, portalSubtitle, name, themeColor, logoUrl, homeUrl, footerText, headerLinks, embedWidget, siteKey`)、`seo` (`title, description, keywords, canonicalUrl, robots, ogType, jsonLd, prevUrl, nextUrl`)、`paths`、`customCss`。
- **首页 (`home`)**：`home.totalFaqs`、`home.categories[]` (`name, count, url`)、`home.hotKeywords[]` (`keyword, url`)、`home.featuredFaqs[]`、`home.recentFaqs[]`。
- **列表页 (`list`)**：`list.query`、`list.activeCategory`、`list.activeTag`、`list.sort`、`list.sortUrls` (`hot, newest, helpful`)、`list.categories[]`、`list.popularTags[]`、`list.items[]`、`list.pagination` (`page, totalPages, hasPrev, hasNext, prevUrl, nextUrl, pages[]`)。
- **详情页 (`detail`)**：`detail.question`、`detail.summary`、`detail.answerHtml`（请用三花括号 `{{{detail.answerHtml}}}` 输出已消毒的 HTML）、`detail.toc[]` (`id, level, text`)、`detail.keywords[]`、`detail.relatedFaqs[]`、`detail.prevFaq`、`detail.nextFaq`、`detail.helpfulYes`、`detail.helpfulNo`。
- **双模式路径 Helpers（严禁硬编码 /faq/ 或 /p/）**：
  - `{{homeUrl}}`、`{{listUrl}}`、`{{sitemapUrl}}`
  - `{{detailUrl slug}}`、`{{categoryUrl category}}`、`{{tagUrl keyword}}`
  - `{{assetUrl "portal.css"}}`（自动附加 `?v=<releaseNo>` 破缓存）
  - 逻辑与格式：`eq`、`ne`、`gt`、`and`、`or`、`not`、`len`、`excerpt`、`formatDate`、`safeUrl`、`safeColor`、`jsonLd`。

## 3. AI 迭代改造标准流程（无需克隆整个后端仓库）
1. **核对状态与主题**：
   ```bash
   smart auth status --json
   smart faq-portal themes --json
   ```
2. **拉取线上主题源码到本地工作区**：
   ```bash
   smart faq-portal pull --theme default --out ./faq-ui-work --json
   ```
3. **修改 UI 与交互**：编辑 `home.hbs` / `list.hbs` / `detail.hbs` / `layout.hbs` / `assets/portal.css` / `assets/portal.js`；务必保留 `<title>`、`canonical`、`jsonLd`、`{{{detail.answerHtml}}}` 及 `data-faq-slug` 反馈容器。
4. **本地热预览（可选）**：
   ```bash
   smart faq-portal preview --dir ./faq-ui-work --site <siteKey> --port 4175
   ```
5. **契约与 4 页冒烟试渲染预检**：
   ```bash
   smart web deploy --target faq-portal --theme <themeKey> --dir ./faq-ui-work --dry-run --json
   ```
6. **零停机推送上线（默认主题用 `default`，单站专属主题用如 `brand-a`）**：
   ```bash
   smart web deploy --target faq-portal --theme <themeKey> --dir ./faq-ui-work --note "说明本次 UI 改造内容" --json
   ```
7. **如为新建站点专属主题，绑定到目标站点**：
   ```bash
   smart sites faq-config set <siteId> --theme <themeKey> --json
   ```
8. **异常秒级回滚**：
   ```bash
   smart web releases --target faq-portal --theme <themeKey> --json
   smart web rollback <上一稳定releaseNo> --target faq-portal --json
   ```
"#;

const INSTALL_SH_TEMPLATE: &str = r#"#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SKILL_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
TARGET="${1:-agents}"
PRIMARY_DEST=""

install_skill_dir() {
  local dest="$1"
  mkdir -p "$(dirname "$dest")"
  rm -rf "$dest"
  cp -R "$SKILL_ROOT" "$dest"
  if [ -z "$PRIMARY_DEST" ]; then
    PRIMARY_DEST="$dest"
  fi
  echo "[smart] Skill installed -> $dest"
}

case "$TARGET" in
  agents)
    install_skill_dir "${HOME}/.agents/skills/smart-admin"
    ;;
  claude)
    install_skill_dir "${HOME}/.claude/skills/smart-admin"
    ;;
  codex)
    install_skill_dir "${HOME}/.codex/skills/smart-admin"
    ;;
  all)
    install_skill_dir "${HOME}/.agents/skills/smart-admin"
    install_skill_dir "${HOME}/.claude/skills/smart-admin"
    install_skill_dir "${HOME}/.codex/skills/smart-admin"
    ;;
  *)
    echo "Usage: ./scripts/install.sh [agents|claude|codex|all]"
    exit 1
    ;;
esac

BIN_DIR="${HOME}/.local/bin"
mkdir -p "$BIN_DIR"
CLI_TARGET="${PRIMARY_DEST}/cli/smart.mjs"
chmod +x "$CLI_TARGET" 2>/dev/null || true

cat > "${BIN_DIR}/smart" <<EOF
#!/usr/bin/env bash
exec node "${CLI_TARGET}" "\$@"
EOF
chmod +x "${BIN_DIR}/smart"

echo "[smart] Global CLI wrapper installed -> ${BIN_DIR}/smart"
if ! echo ":$PATH:" | grep -q ":${BIN_DIR}:"; then
  echo "[smart] 请确保 ${BIN_DIR} 在 PATH 中，例如："
  echo '  export PATH="$HOME/.local/bin:$PATH"'
fi
echo "[smart] 下一步执行设备配对授权："
echo '  smart auth login --server "@@SERVER_URL@@" --web-url "@@WEB_URL@@" --name "'"$(hostname)"'"'
"#;

const INSTALL_PS1_TEMPLATE: &str = r#"$ErrorActionPreference = "Stop"
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$SkillRoot = Split-Path -Parent $ScriptDir
$Dest = Join-Path $HOME ".agents\skills\smart-admin"

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Dest) | Out-Null
if (Test-Path $Dest) { Remove-Item -Recurse -Force $Dest }
Copy-Item -Recurse -Force $SkillRoot $Dest

$BinDir = Join-Path $HOME ".local\bin"
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
$CmdPath = Join-Path $BinDir "smart.cmd"
$CliPath = Join-Path $Dest "cli\smart.mjs"
"@echo off`r`nnode `"$CliPath`" %*" | Set-Content -Encoding ASCII $CmdPath

Write-Host "[smart] Skill installed -> $Dest"
Write-Host "[smart] CLI command installed -> $CmdPath"
Write-Host "[smart] Add $BinDir to your User PATH, then run:"
Write-Host '  smart auth login --server "@@SERVER_URL@@" --web-url "@@WEB_URL@@" --name "$env:COMPUTERNAME"'
"#;

fn build_skill_markdown(server_url: &str, web_url: &str) -> String {
    SKILL_MD_TEMPLATE
        .replace("@@SERVER_URL@@", server_url)
        .replace("@@WEB_URL@@", web_url)
}

fn build_command_reference() -> String {
    COMMAND_REFERENCE_TEMPLATE.to_string()
}

fn build_web_iteration_workflow() -> String {
    WEB_ITERATION_WORKFLOW_TEMPLATE.to_string()
}

fn build_faq_portal_ui_workflow() -> String {
    FAQ_PORTAL_UI_WORKFLOW_TEMPLATE.to_string()
}

fn build_install_sh(server_url: &str, web_url: &str) -> String {
    INSTALL_SH_TEMPLATE
        .replace("@@SERVER_URL@@", server_url)
        .replace("@@WEB_URL@@", web_url)
}

fn build_install_ps1(server_url: &str, web_url: &str) -> String {
    INSTALL_PS1_TEMPLATE
        .replace("@@SERVER_URL@@", server_url)
        .replace("@@WEB_URL@@", web_url)
}

