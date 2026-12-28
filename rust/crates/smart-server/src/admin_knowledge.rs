//! Port of KnowledgeController (excluding POST /api/v1/knowledge/search) and
//! PromptsController from apps/api/src/modules/knowledge.controller.ts /
//! prompts.controller.ts.

use crate::audit::AuditActor;
use crate::auth::{client_ip, require_auth, state_crypto, Actor};
use crate::error::ApiError;
use crate::prompts::{normalize_prompt_category, normalize_prompt_variables, to_profile};
use crate::state::AppState;
use crate::util::{
    iso_utc, js_encode_uri_component, js_len, js_number, js_number_to_string, js_num_value,
    js_or, js_slice, js_string, js_truthy,
};
use crate::validation::{type_name, ZodErrors};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::{Column, PgPool, Row, TypeInfo};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/knowledge/embedding-config",
            get(get_embedding_config).post(setup_embedding_config),
        )
        .route("/api/v1/knowledge/parse-file", post(parse_file_for_editor))
        .route("/api/v1/knowledge/chunk-preview", post(preview_chunks))
        .route(
            "/api/v1/knowledge/sources",
            get(list_sources).post(create_source),
        )
        .route("/api/v1/knowledge/sources/upload", post(upload_source))
        .route(
            "/api/v1/knowledge/sources/batch-delete",
            post(batch_delete_sources),
        )
        .route(
            "/api/v1/knowledge/sources/{id}",
            get(get_source_detail)
                .put(update_source)
                .delete(delete_source),
        )
        .route(
            "/api/v1/knowledge/sources/{id}/sync",
            post(resync_source),
        )
        .route(
            "/api/v1/knowledge/sources/{id}/scope",
            patch(update_source_scope),
        )
        .route("/api/v1/knowledge/reindex", post(reindex_all))
        .route(
            "/api/v1/prompts",
            get(list_prompts).post(create_prompt),
        )
        .route("/api/v1/prompts/meta", get(get_prompt_meta))
        .route("/api/v1/prompts/preview-and-test", post(preview_and_test))
        .route(
            "/api/v1/prompts/{id}",
            get(get_prompt).patch(update_prompt).delete(delete_prompt),
        )
        .route("/api/v1/prompts/{id}/duplicate", post(duplicate_prompt))
        .route("/api/v1/prompts/{id}/bind-sites", post(bind_sites))
        .route("/api/v1/prompts/{id}/rollback", post(rollback_prompt))
}

// ---------------------------------------------------------------------------
// Generic helpers
// ---------------------------------------------------------------------------

const PLAIN_TEXT_EXTS: &[&str] = &[
    "md", "markdown", "txt", "csv", "tsv", "json", "html", "htm", "xml", "yaml", "yml",
];

fn flatten_error(errs: ZodErrors) -> ApiError {
    ApiError::Raw {
        status: StatusCode::BAD_REQUEST,
        body: errs.flatten(),
    }
}

fn parse_json_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if *ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn assert_valid_uuid(value: &str, label: &str) -> Result<(), ApiError> {
    if value.is_empty() || !is_uuid(value) {
        return Err(ApiError::BadRequest(format!(
            "{label} 格式无效（需为合法 UUID）"
        )));
    }
    Ok(())
}

fn sanitize_text(raw: &str) -> String {
    raw.replace('\0', "")
}

fn sanitize_opt(raw: Option<&str>) -> String {
    match raw {
        Some(s) => sanitize_text(s),
        None => String::new(),
    }
}

async fn auth_actor(
    state: &AppState,
    headers: &HeaderMap,
    peer: &SocketAddr,
    scopes: &[&str],
) -> Result<Actor, ApiError> {
    let ip = client_ip(headers, peer);
    require_auth(state, headers, scopes, &ip).await
}

async fn write_audit(
    state: &AppState,
    actor: &Actor,
    action: &str,
    resource_type: &str,
    resource_id: Option<&str>,
    summary: &str,
    meta: Option<&Value>,
) {
    let aa = AuditActor::from_actor(actor);
    crate::audit::log(
        &state.db,
        Some(&aa),
        action,
        resource_type,
        resource_id,
        summary,
        meta,
        None,
    )
    .await;
}

fn get_opt_string(row: &PgRow, col: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(col).ok().flatten()
}

fn get_string_or(row: &PgRow, col: &str, fallback: &str) -> String {
    get_opt_string(row, col).unwrap_or_else(|| fallback.to_string())
}

fn get_i64(row: &PgRow, col: &str) -> i64 {
    if let Ok(Some(v)) = row.try_get::<Option<i64>, _>(col) {
        return v;
    }
    if let Ok(Some(v)) = row.try_get::<Option<i32>, _>(col) {
        return v as i64;
    }
    if let Ok(Some(v)) = row.try_get::<Option<f64>, _>(col) {
        return v as i64;
    }
    0
}

fn get_opt_i64(row: &PgRow, col: &str) -> Option<i64> {
    if let Ok(v) = row.try_get::<Option<i64>, _>(col) {
        return v;
    }
    if let Ok(v) = row.try_get::<Option<i32>, _>(col) {
        return v.map(|x| x as i64);
    }
    None
}

fn get_bool(row: &PgRow, col: &str) -> bool {
    row.try_get::<Option<bool>, _>(col).ok().flatten().unwrap_or(false)
}

fn get_opt_json(row: &PgRow, col: &str) -> Option<Value> {
    row.try_get::<Option<Value>, _>(col).ok().flatten()
}

fn get_uuid_array(row: &PgRow, col: &str) -> Vec<Uuid> {
    row.try_get::<Option<Vec<Uuid>>, _>(col)
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn opt_iso(v: Option<DateTime<Utc>>) -> Value {
    match v {
        Some(d) => Value::String(iso_utc(d)),
        None => Value::Null,
    }
}

fn opt_string_value(v: Option<String>) -> Value {
    match v {
        Some(s) => Value::String(s),
        None => Value::Null,
    }
}

fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a < b {
        a
    } else {
        b
    }
}

fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else if a > b {
        a
    } else {
        b
    }
}

fn num_value(f: f64) -> Value {
    if f.is_finite() {
        js_num_value(f)
    } else {
        Value::Null
    }
}

/// Convert a Postgres row to snake_case JSON matching node-postgres raw row output.
fn pg_row_to_json(row: &PgRow) -> Value {
    let mut out = Map::new();
    for (idx, col) in row.columns().iter().enumerate() {
        let name = col.name();
        let tname = col.type_info().name();
        let val = match tname {
            "UUID" => match row.try_get::<Option<Uuid>, _>(idx) {
                Ok(v) => v.map(|u| Value::String(u.to_string())).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" | "CITEXT" => match row.try_get::<Option<String>, _>(idx) {
                Ok(v) => v.map(Value::String).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "BOOL" => match row.try_get::<Option<bool>, _>(idx) {
                Ok(v) => v.map(Value::Bool).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "INT2" => match row.try_get::<Option<i16>, _>(idx) {
                Ok(v) => v.map(|x| json!(x)).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "INT4" => match row.try_get::<Option<i32>, _>(idx) {
                Ok(v) => v.map(|x| json!(x)).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "INT8" => match row.try_get::<Option<i64>, _>(idx) {
                Ok(v) => v.map(|x| json!(x)).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "FLOAT4" => match row.try_get::<Option<f32>, _>(idx) {
                Ok(v) => v.map(|x| json!(x)).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "FLOAT8" => match row.try_get::<Option<f64>, _>(idx) {
                Ok(v) => v.map(|x| num_value(x)).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "JSONB" | "JSON" => match row.try_get::<Option<Value>, _>(idx) {
                Ok(v) => v.unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "TIMESTAMPTZ" => match row.try_get::<Option<DateTime<Utc>>, _>(idx) {
                Ok(v) => v
                    .map(|d| Value::String(iso_utc(d)))
                    .unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "TIMESTAMP" => match row
                .try_get::<Option<chrono::NaiveDateTime>, _>(idx)
            {
                Ok(v) => v
                    .map(|d| Value::String(format!("{}Z", d.format("%Y-%m-%dT%H:%M:%S%.3f"))))
                    .unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            "UUID[]" => match row.try_get::<Option<Vec<Uuid>>, _>(idx) {
                Ok(v) => json!(v
                    .unwrap_or_default()
                    .into_iter()
                    .map(|u| u.to_string())
                    .collect::<Vec<_>>()),
                Err(_) => Value::Null,
            },
            "TEXT[]" | "VARCHAR[]" | "BPCHAR[]" => match row.try_get::<Option<Vec<String>>, _>(idx) {
                Ok(v) => json!(v.unwrap_or_default()),
                Err(_) => Value::Null,
            },
            "INT4[]" => match row.try_get::<Option<Vec<i32>>, _>(idx) {
                Ok(v) => json!(v.unwrap_or_default()),
                Err(_) => Value::Null,
            },
            _ => match row.try_get::<Option<String>, _>(idx) {
                Ok(v) => v.map(Value::String).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
        };
        out.insert(name.to_string(), val);
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// Zod-like validation helpers
// ---------------------------------------------------------------------------

fn check_string_value(
    v: &Value,
    min: Option<usize>,
    max: Option<usize>,
) -> Result<String, String> {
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

fn check_enum_value(v: &Value, variants: &[&str], expected: &str) -> Result<String, String> {
    match v {
        Value::String(s) => {
            if variants.contains(&s.as_str()) {
                Ok(s.clone())
            } else {
                Err(format!(
                    "Invalid enum value. Expected {expected}, received '{s}'"
                ))
            }
        }
        other => Err(format!(
            "Expected {expected}, received {}",
            type_name(other)
        )),
    }
}

fn check_uuid_value(v: &Value) -> Result<String, String> {
    match v {
        Value::String(s) => {
            if is_uuid(s) {
                Ok(s.clone())
            } else {
                Err("Invalid uuid".to_string())
            }
        }
        other => Err(format!("Expected string, received {}", type_name(other))),
    }
}

fn number_messages(
    v: &Value,
    integer: bool,
    min: Option<f64>,
    max: Option<f64>,
) -> Result<f64, Vec<String>> {
    let Value::Number(n) = v else {
        return Err(vec![format!(
            "Expected number, received {}",
            type_name(v)
        )]);
    };
    let Some(f) = n.as_f64() else {
        return Err(vec![format!(
            "Expected number, received {}",
            type_name(v)
        )]);
    };
    let mut msgs = Vec::new();
    if integer && (!f.is_finite() || f.fract() != 0.0) {
        msgs.push("Expected integer, received float".to_string());
    }
    if let Some(m) = min {
        if f < m {
            msgs.push(format!(
                "Number must be greater than or equal to {}",
                js_number_to_string(m)
            ));
        }
    }
    if let Some(m) = max {
        if f > m {
            msgs.push(format!(
                "Number must be less than or equal to {}",
                js_number_to_string(m)
            ));
        }
    }
    if msgs.is_empty() {
        Ok(f)
    } else {
        Err(msgs)
    }
}

fn opt_string_field(
    obj: &Map<String, Value>,
    key: &str,
    required: bool,
    min: Option<usize>,
    max: Option<usize>,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(key) {
        None => {
            if required {
                errs.add_field(root, "Required");
            }
            None
        }
        Some(v) => match check_string_value(v, min, max) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(root, e);
                None
            }
        },
    }
}

fn string_with_default(
    obj: &Map<String, Value>,
    key: &str,
    min: Option<usize>,
    max: Option<usize>,
    default: &str,
    errs: &mut ZodErrors,
) -> String {
    match obj.get(key) {
        None => default.to_string(),
        Some(v) => match check_string_value(v, min, max) {
            Ok(s) => s,
            Err(e) => {
                errs.add_field(key, e);
                default.to_string()
            }
        },
    }
}

fn enum_field(
    obj: &Map<String, Value>,
    key: &str,
    required: bool,
    variants: &[&str],
    expected: &str,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(key) {
        None => {
            if required {
                errs.add_field(root, "Required");
            }
            None
        }
        Some(v) => match check_enum_value(v, variants, expected) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(root, e);
                None
            }
        },
    }
}

fn enum_with_default(
    obj: &Map<String, Value>,
    key: &str,
    variants: &[&str],
    expected: &str,
    default: &str,
    errs: &mut ZodErrors,
) -> String {
    match obj.get(key) {
        None => default.to_string(),
        Some(v) => match check_enum_value(v, variants, expected) {
            Ok(s) => s,
            Err(e) => {
                errs.add_field(key, e);
                default.to_string()
            }
        },
    }
}

fn opt_bool_field(
    obj: &Map<String, Value>,
    key: &str,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<bool> {
    match obj.get(key) {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(other) => {
            errs.add_field(root, format!("Expected boolean, received {}", type_name(other)));
            None
        }
    }
}

fn bool_with_default(
    obj: &Map<String, Value>,
    key: &str,
    default: bool,
    errs: &mut ZodErrors,
) -> bool {
    match obj.get(key) {
        None => default,
        Some(Value::Bool(b)) => *b,
        Some(other) => {
            errs.add_field(
                key,
                format!("Expected boolean, received {}", type_name(other)),
            );
            default
        }
    }
}

fn opt_uuid_field(
    obj: &Map<String, Value>,
    key: &str,
    required: bool,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(key) {
        None => {
            if required {
                errs.add_field(root, "Required");
            }
            None
        }
        Some(v) => match check_uuid_value(v) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(root, e);
                None
            }
        },
    }
}

fn opt_nullable_uuid_field(
    obj: &Map<String, Value>,
    key: &str,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(key) {
        None | Some(Value::Null) => None,
        Some(v) => match check_uuid_value(v) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(root, e);
                None
            }
        },
    }
}

fn opt_number_field(
    obj: &Map<String, Value>,
    key: &str,
    integer: bool,
    min: Option<f64>,
    max: Option<f64>,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<f64> {
    let v = obj.get(key)?;
    match number_messages(v, integer, min, max) {
        Ok(f) => Some(f),
        Err(msgs) => {
            for m in msgs {
                errs.add_field(root, m);
            }
            None
        }
    }
}

fn number_with_default(
    obj: &Map<String, Value>,
    key: &str,
    integer: bool,
    min: Option<f64>,
    max: Option<f64>,
    default: f64,
    errs: &mut ZodErrors,
) -> f64 {
    match obj.get(key) {
        None => default,
        Some(v) => match number_messages(v, integer, min, max) {
            Ok(f) => f,
            Err(msgs) => {
                for m in msgs {
                    errs.add_field(key, m);
                }
                default
            }
        },
    }
}

fn uuid_array_field(
    obj: &Map<String, Value>,
    key: &str,
    required: bool,
    min_len: Option<usize>,
    max_len: Option<usize>,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<Vec<String>> {
    let Some(v) = obj.get(key) else {
        if required {
            errs.add_field(root, "Required");
        }
        return None;
    };
    let Value::Array(items) = v else {
        errs.add_field(
            root,
            format!("Expected array, received {}", type_name(v)),
        );
        return None;
    };
    if let Some(n) = min_len {
        if items.len() < n {
            errs.add_field(
                root,
                format!("Array must contain at least {n} element(s)"),
            );
        }
    }
    if let Some(n) = max_len {
        if items.len() > n {
            errs.add_field(
                root,
                format!("Array must contain at most {n} element(s)"),
            );
        }
    }
    let mut out = Vec::new();
    for item in items {
        match check_uuid_value(item) {
            Ok(s) => out.push(s),
            Err(e) => errs.add_field(root, e),
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Knowledge schemas
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct CustomChunk {
    content: String,
    section_title: Option<String>,
    semantic_score: Option<f64>,
}

fn parse_chunk_config_schema(
    obj: &Map<String, Value>,
    field: &str,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<Value> {
    let Some(v) = obj.get(field) else {
        return None;
    };
    let Some(m) = v.as_object() else {
        errs.add_field(
            root,
            format!("Expected object, received {}", type_name(v)),
        );
        return None;
    };
    let mut out = Map::new();
    if let Some(sv) = m.get("strategy") {
        match check_enum_value(
            sv,
            &["heading_paragraph", "delimiter", "fixed_window"],
            "'heading_paragraph' | 'delimiter' | 'fixed_window'",
        ) {
            Ok(s) => {
                out.insert("strategy".into(), Value::String(s));
            }
            Err(e) => errs.add_field(root, e),
        }
    }
    if let Some(nv) = m.get("maxLen") {
        match number_messages(nv, true, Some(120.0), Some(4000.0)) {
            Ok(f) => {
                out.insert("maxLen".into(), js_num_value(f));
            }
            Err(ms) => {
                for msg in ms {
                    errs.add_field(root, msg);
                }
            }
        }
    }
    if let Some(nv) = m.get("minLen") {
        match number_messages(nv, true, Some(40.0), Some(1500.0)) {
            Ok(f) => {
                out.insert("minLen".into(), js_num_value(f));
            }
            Err(ms) => {
                for msg in ms {
                    errs.add_field(root, msg);
                }
            }
        }
    }
    if let Some(nv) = m.get("overlap") {
        match number_messages(nv, true, Some(0.0), Some(1200.0)) {
            Ok(f) => {
                out.insert("overlap".into(), js_num_value(f));
            }
            Err(ms) => {
                for msg in ms {
                    errs.add_field(root, msg);
                }
            }
        }
    }
    if let Some(sv) = m.get("delimiter") {
        match check_string_value(sv, None, Some(40)) {
            Ok(s) => {
                out.insert("delimiter".into(), Value::String(s));
            }
            Err(e) => errs.add_field(root, e),
        }
    }
    if let Some(nv) = m.get("semanticThreshold") {
        match number_messages(nv, false, Some(0.35), Some(0.95)) {
            Ok(f) => {
                out.insert("semanticThreshold".into(), js_num_value(f));
            }
            Err(ms) => {
                for msg in ms {
                    errs.add_field(root, msg);
                }
            }
        }
    }
    Some(Value::Object(out))
}

fn parse_custom_chunks_schema(
    obj: &Map<String, Value>,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<Vec<CustomChunk>> {
    let Some(v) = obj.get("customChunks") else {
        return None;
    };
    let Value::Array(items) = v else {
        errs.add_field(
            root,
            format!("Expected array, received {}", type_name(v)),
        );
        return None;
    };
    if items.len() > 1000 {
        errs.add_field(
            root,
            "Array must contain at most 1000 element(s)",
        );
    }
    let mut out = Vec::new();
    for item in items {
        let Some(m) = item.as_object() else {
            errs.add_field(
                root,
                format!("Expected object, received {}", type_name(item)),
            );
            continue;
        };
        let content = match m.get("content") {
            None => {
                errs.add_field(root, "Required");
                String::new()
            }
            Some(cv) => match check_string_value(cv, Some(1), Some(50000)) {
                Ok(s) => s,
                Err(e) => {
                    errs.add_field(root, e);
                    String::new()
                }
            },
        };
        let section_title = match m.get("sectionTitle") {
            None => None,
            Some(sv) => match check_string_value(sv, None, Some(200)) {
                Ok(s) => Some(s),
                Err(e) => {
                    errs.add_field(root, e);
                    None
                }
            },
        };
        let semantic_score = match m.get("semanticScore") {
            None => None,
            Some(sv) => match number_messages(sv, false, Some(0.0), Some(1.0)) {
                Ok(f) => Some(f),
                Err(ms) => {
                    for msg in ms {
                        errs.add_field(root, msg);
                    }
                    None
                }
            },
        };
        out.push(CustomChunk {
            content,
            section_title,
            semantic_score,
        });
    }
    Some(out)
}

struct CreateKnowledgeInput {
    title: String,
    typ: String,
    source_url: Option<String>,
    site_ids: Vec<String>,
    audience: String,
    content: Option<String>,
    chunk_mode: String,
    chunk_config: Option<Value>,
    custom_chunks: Option<Vec<CustomChunk>>,
}

fn parse_create_knowledge(v: &Value) -> Result<CreateKnowledgeInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = v.as_object() else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let title = opt_string_field(obj, "title", true, Some(1), Some(200), "title", &mut errs)
        .unwrap_or_default();
    let typ = enum_with_default(
        obj,
        "type",
        &["sitemap", "file", "faq", "api"],
        "'sitemap' | 'file' | 'faq' | 'api'",
        "file",
        &mut errs,
    );
    let source_url = opt_string_field(obj, "sourceUrl", false, None, Some(1000), "sourceUrl", &mut errs);
    let site_ids = uuid_array_field(obj, "siteIds", false, None, None, "siteIds", &mut errs)
        .unwrap_or_default();
    let audience = enum_with_default(
        obj,
        "audience",
        &["public", "authenticated", "vip"],
        "'public' | 'authenticated' | 'vip'",
        "public",
        &mut errs,
    );
    let content = opt_string_field(obj, "content", false, None, Some(500000), "content", &mut errs);
    let chunk_mode = enum_with_default(
        obj,
        "chunkMode",
        &["none", "program", "model"],
        "'none' | 'program' | 'model'",
        "program",
        &mut errs,
    );
    let chunk_config = parse_chunk_config_schema(obj, "chunkConfig", "chunkConfig", &mut errs);
    let custom_chunks = parse_custom_chunks_schema(obj, "customChunks", &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(CreateKnowledgeInput {
        title,
        typ,
        source_url,
        site_ids,
        audience,
        content,
        chunk_mode,
        chunk_config,
        custom_chunks,
    })
}

struct UpdateKnowledgeInput {
    title: String,
    typ: String,
    source_url: Option<String>,
    site_ids: Vec<String>,
    audience: String,
    content: String,
    chunk_mode: String,
    chunk_config: Option<Value>,
    custom_chunks: Option<Vec<CustomChunk>>,
}

fn parse_update_knowledge(v: &Value) -> Result<UpdateKnowledgeInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = v.as_object() else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let title = opt_string_field(obj, "title", true, Some(1), Some(200), "title", &mut errs)
        .unwrap_or_default();
    let typ = enum_with_default(
        obj,
        "type",
        &["sitemap", "file", "faq", "api"],
        "'sitemap' | 'file' | 'faq' | 'api'",
        "file",
        &mut errs,
    );
    let source_url = opt_string_field(obj, "sourceUrl", false, None, Some(1000), "sourceUrl", &mut errs);
    let site_ids = uuid_array_field(obj, "siteIds", false, None, None, "siteIds", &mut errs)
        .unwrap_or_default();
    let audience = enum_with_default(
        obj,
        "audience",
        &["public", "authenticated", "vip"],
        "'public' | 'authenticated' | 'vip'",
        "public",
        &mut errs,
    );
    let content = string_with_default(obj, "content", None, Some(500000), "", &mut errs);
    let chunk_mode = enum_with_default(
        obj,
        "chunkMode",
        &["none", "program", "model"],
        "'none' | 'program' | 'model'",
        "program",
        &mut errs,
    );
    let chunk_config = parse_chunk_config_schema(obj, "chunkConfig", "chunkConfig", &mut errs);
    let custom_chunks = parse_custom_chunks_schema(obj, "customChunks", &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(UpdateKnowledgeInput {
        title,
        typ,
        source_url,
        site_ids,
        audience,
        content,
        chunk_mode,
        chunk_config,
        custom_chunks,
    })
}

struct ChunkPreviewInput {
    text: String,
    chunk_mode: String,
    chunk_config: Option<Value>,
    site_id: Option<String>,
}

fn parse_chunk_preview(v: &Value) -> Result<ChunkPreviewInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = v.as_object() else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let text = opt_string_field(obj, "text", true, None, Some(500000), "text", &mut errs)
        .unwrap_or_default();
    let chunk_mode = enum_with_default(
        obj,
        "chunkMode",
        &["none", "program", "model"],
        "'none' | 'program' | 'model'",
        "program",
        &mut errs,
    );
    let chunk_config = parse_chunk_config_schema(obj, "chunkConfig", "chunkConfig", &mut errs);
    let site_id = opt_string_field(obj, "siteId", false, None, None, "siteId", &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(ChunkPreviewInput {
        text,
        chunk_mode,
        chunk_config,
        site_id,
    })
}

fn parse_batch_delete(v: &Value) -> Result<Vec<String>, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = v.as_object() else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let ids = uuid_array_field(obj, "ids", true, Some(1), Some(200), "ids", &mut errs)
        .unwrap_or_default();
    if !errs.ok() {
        return Err(errs);
    }
    Ok(ids)
}

// Setup embedding discriminated union input
enum SetupEmbeddingInput {
    Existing {
        provider_id: String,
        model: String,
        api_key: Option<String>,
        base_url: Option<String>,
        site_id: Option<String>,
        verify: bool,
    },
    New {
        provider_id: Option<String>,
        name: String,
        provider_type: String,
        base_url: String,
        api_key: String,
        model: String,
        timeout_ms: i64,
        site_id: Option<String>,
        verify: bool,
    },
}

fn parse_setup_embedding(v: &Value) -> Result<SetupEmbeddingInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = v.as_object() else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let mode = obj.get("mode");
    let mode_str = match mode {
        Some(Value::String(s)) if s == "existing_provider" || s == "new_provider" => s.clone(),
        _ => {
            errs.add_field(
                "mode",
                "Invalid discriminator value. Expected 'existing_provider' | 'new_provider'",
            );
            return Err(errs);
        }
    };
    if mode_str == "existing_provider" {
        let provider_id = opt_uuid_field(obj, "providerId", true, "providerId", &mut errs)
            .unwrap_or_default();
        let model =
            opt_string_field(obj, "model", true, Some(1), Some(160), "model", &mut errs)
                .unwrap_or_default();
        let api_key =
            opt_string_field(obj, "apiKey", false, None, Some(500), "apiKey", &mut errs);
        let base_url =
            opt_string_field(obj, "baseUrl", false, None, Some(500), "baseUrl", &mut errs);
        let site_id = opt_nullable_uuid_field(obj, "siteId", "siteId", &mut errs);
        let verify = bool_with_default(obj, "verify", true, &mut errs);
        if !errs.ok() {
            return Err(errs);
        }
        Ok(SetupEmbeddingInput::Existing {
            provider_id,
            model,
            api_key,
            base_url,
            site_id,
            verify,
        })
    } else {
        let provider_id = opt_uuid_field(obj, "providerId", false, "providerId", &mut errs);
        let name = opt_string_field(obj, "name", true, Some(1), Some(100), "name", &mut errs)
            .unwrap_or_default();
        let provider_type = enum_with_default(
            obj,
            "providerType",
            &["openai_compatible", "gemini"],
            "'openai_compatible' | 'gemini'",
            "openai_compatible",
            &mut errs,
        );
        let base_url =
            opt_string_field(obj, "baseUrl", true, Some(1), Some(500), "baseUrl", &mut errs)
                .unwrap_or_default();
        let api_key = string_with_default(obj, "apiKey", None, Some(500), "", &mut errs);
        let model =
            opt_string_field(obj, "model", true, Some(1), Some(160), "model", &mut errs)
                .unwrap_or_default();
        let timeout_ms = number_with_default(
            obj,
            "timeoutMs",
            true,
            Some(2000.0),
            Some(120000.0),
            25000.0,
            &mut errs,
        ) as i64;
        let site_id = opt_nullable_uuid_field(obj, "siteId", "siteId", &mut errs);
        let verify = bool_with_default(obj, "verify", true, &mut errs);
        if !errs.ok() {
            return Err(errs);
        }
        Ok(SetupEmbeddingInput::New {
            provider_id,
            name,
            provider_type,
            base_url,
            api_key,
            model,
            timeout_ms,
            site_id,
            verify,
        })
    }
}

// ---------------------------------------------------------------------------
// Chunk config + chunking
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ChunkConfig {
    strategy: String,
    max_len: f64,
    min_len: f64,
    overlap: f64,
    delimiter: String,
    semantic_threshold: f64,
}

impl ChunkConfig {
    fn to_json(&self) -> Value {
        json!({
            "strategy": self.strategy,
            "maxLen": num_value(self.max_len),
            "minLen": num_value(self.min_len),
            "overlap": num_value(self.overlap),
            "delimiter": self.delimiter,
            "semanticThreshold": num_value(self.semantic_threshold),
        })
    }
}

fn normalize_chunk_config(raw: Option<&Value>, mode: &str) -> ChunkConfig {
    let empty = Map::new();
    let cfg = match raw {
        Some(Value::Object(m)) => m,
        _ => &empty,
    };
    let raw_strategy = js_or(cfg.get("strategy"), "heading_paragraph");
    let strategy = if raw_strategy == "delimiter" || raw_strategy == "fixed_window" {
        raw_strategy
    } else {
        "heading_paragraph".to_string()
    };
    let default_max = if mode == "model" { 520.0 } else { 460.0 };
    let max_raw = match cfg.get("maxLen") {
        Some(v) => {
            let n = js_number(Some(v));
            if n == 0.0 || n.is_nan() {
                default_max
            } else {
                n
            }
        }
        None => default_max,
    };
    let max_len = js_max(120.0, js_min(4000.0, max_raw));
    let min_raw = match cfg.get("minLen") {
        Some(v) => {
            let n = js_number(Some(v));
            if n == 0.0 || n.is_nan() {
                80.0
            } else {
                n
            }
        }
        None => 80.0,
    };
    let min_len = js_max(40.0, js_min((max_len / 2.0).floor(), min_raw));
    let overlap_raw = if cfg.contains_key("overlap") {
        js_number(cfg.get("overlap"))
    } else {
        60.0
    };
    let overlap = js_max(0.0, js_min((max_len / 2.0).floor(), overlap_raw));
    let delimiter = match cfg.get("delimiter") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => "\n\n".to_string(),
    };
    let threshold_raw = if cfg.contains_key("semanticThreshold") {
        js_number(cfg.get("semanticThreshold"))
    } else {
        0.72
    };
    let semantic_threshold = js_max(0.35, js_min(0.95, threshold_raw));
    ChunkConfig {
        strategy,
        max_len,
        min_len,
        overlap,
        delimiter,
        semantic_threshold,
    }
}

#[derive(Clone, Debug)]
struct ChunkDraft {
    content: String,
    section_title: String,
    semantic_score: Option<f64>,
}

fn split_programmatic_chunks_json(text: &str, cfg: &ChunkConfig, mode_none: bool) -> Vec<Value> {
    let cleaned = text.replace("\r\n", "\n").trim().to_string();
    if cleaned.is_empty() {
        return Vec::new();
    }
    if mode_none {
        return vec![json!({
            "chunkIndex": 1,
            "sectionTitle": "",
            "content": cleaned,
            "charCount": js_len(&cleaned),
        })];
    }
    let max_len = if cfg.max_len.is_finite() {
        cfg.max_len as i64
    } else {
        460
    };
    let overlap = if cfg.overlap.is_finite() {
        cfg.overlap as i64
    } else {
        60
    };
    crate::documents::split_programmatic_chunks(
        &cleaned,
        &cfg.strategy,
        max_len,
        overlap,
        &cfg.delimiter,
    )
}

fn chunks_json_to_drafts(chunks: &[Value]) -> Vec<ChunkDraft> {
    chunks
        .iter()
        .map(|c| ChunkDraft {
            content: c
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            section_title: c
                .get("sectionTitle")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            semantic_score: c.get("semanticScore").and_then(|v| v.as_f64()),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Embedding state + external URL validation + secret masking
// ---------------------------------------------------------------------------

struct EmbState {
    configured: bool,
    active_embedding_model: Option<String>,
    route: Option<Value>,
    providers: Vec<Value>,
}

impl EmbState {
    fn to_value(&self) -> Value {
        json!({
            "configured": self.configured,
            "activeEmbeddingModel": self.active_embedding_model,
            "allowPrivateEndpoints": std::env::var("ALLOW_PRIVATE_AI_ENDPOINTS").as_deref() == Ok("true"),
            "route": self.route,
            "providers": self.providers,
        })
    }
}

#[derive(Clone)]
struct EmbRouteRow {
    site_id: Option<Uuid>,
    enabled: bool,
    primary_provider_id: Option<Uuid>,
    primary_model: Option<String>,
    provider_name: Option<String>,
    provider_type: Option<String>,
    base_url: Option<String>,
    api_key_enc: Option<String>,
    api_key_masked: Option<String>,
    provider_enabled: Option<bool>,
    health_status: Option<String>,
}

async fn resolve_embedding_state(
    state: &AppState,
    raw_site_id: Option<&str>,
) -> Result<EmbState, ApiError> {
    let site_uuid: Option<Uuid> = raw_site_id
        .filter(|s| !s.is_empty() && *s != "all" && is_uuid(s))
        .and_then(|s| Uuid::parse_str(s).ok());

    let provider_rows = sqlx::query(
        "SELECT id, name, provider_type, base_url, api_key_enc, api_key_masked,
                models_json, timeout_ms, enabled, health_status, last_latency_ms, last_error
         FROM ai_providers
         WHERE tenant_id = $1::uuid
         ORDER BY created_at ASC",
    )
    .bind(crate::tenant::platform_tenant_id())
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let route_rows = sqlx::query(
        "SELECT r.*, p.name AS provider_name, p.provider_type, p.base_url,
                p.api_key_enc, p.api_key_masked, p.enabled AS provider_enabled, p.health_status
         FROM ai_scene_routes r
         LEFT JOIN ai_providers p ON p.id = r.primary_provider_id
         WHERE r.tenant_id = $1::uuid
           AND r.scene = 'embedding'
           AND (r.site_id IS NULL OR ($2::uuid IS NOT NULL AND r.site_id = $2::uuid))
         ORDER BY CASE WHEN r.site_id IS NOT NULL THEN 0 ELSE 1 END
         LIMIT 2",
    )
    .bind(crate::tenant::platform_tenant_id())
    .bind(site_uuid)
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let mut routes: Vec<EmbRouteRow> = Vec::new();
    for row in &route_rows {
        routes.push(EmbRouteRow {
            site_id: row.try_get::<Option<Uuid>, _>("site_id").ok().flatten(),
            enabled: row.try_get::<Option<bool>, _>("enabled").ok().flatten().unwrap_or(false),
            primary_provider_id: row
                .try_get::<Option<Uuid>, _>("primary_provider_id")
                .ok()
                .flatten(),
            primary_model: get_opt_string(row, "primary_model"),
            provider_name: get_opt_string(row, "provider_name"),
            provider_type: get_opt_string(row, "provider_type"),
            base_url: get_opt_string(row, "base_url"),
            api_key_enc: get_opt_string(row, "api_key_enc"),
            api_key_masked: get_opt_string(row, "api_key_masked"),
            provider_enabled: row
                .try_get::<Option<bool>, _>("provider_enabled")
                .ok()
                .flatten(),
            health_status: get_opt_string(row, "health_status"),
        });
    }
    let site_override = routes.iter().find(|r| r.site_id.is_some()).cloned();
    let global_row = routes.iter().find(|r| r.site_id.is_none()).cloned();
    let active_route: Option<EmbRouteRow> = match &site_override {
        Some(sr)
            if !sr.enabled
                || (sr.primary_provider_id.is_some()
                    && sr
                        .primary_model
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false)) =>
        {
            Some(sr.clone())
        }
        _ => global_row.or(site_override),
    };

    let provider_callable = match &active_route {
        Some(r) => {
            r.enabled
                && r.primary_provider_id.is_some()
                && r.provider_enabled == Some(true)
                && r.provider_type.as_deref() != Some("anthropic")
                && (r.provider_type.as_deref() == Some("openai_compatible")
                    || r.api_key_enc
                        .as_deref()
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false))
                && r.primary_model
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
        }
        None => false,
    };

    let active_embedding_model = if provider_callable {
        match &active_route {
            Some(r) => Some(format!(
                "{}:{}",
                r.provider_name.clone().unwrap_or_default(),
                r.primary_model.clone().unwrap_or_default()
            )),
            None => None,
        }
    } else {
        None
    };

    let mut providers: Vec<Value> = Vec::new();
    for row in &provider_rows {
        let provider_type = get_opt_string(row, "provider_type").unwrap_or_default();
        if provider_type == "anthropic" {
            continue;
        }
        let models = match get_opt_json(row, "models_json") {
            Some(Value::Array(a)) => a,
            _ => Vec::new(),
        };
        let mut embedding_models: Vec<Value> = Vec::new();
        let mut models_out: Vec<Value> = Vec::new();
        for m in &models {
            let Some(mo) = m.as_object() else {
                continue;
            };
            let caps = mo.get("capabilities").and_then(|v| v.as_array());
            if let Some(caps) = caps {
                if caps.iter().any(|x| x.as_str() == Some("embedding")) {
                    embedding_models.push(mo.get("id").cloned().unwrap_or(Value::Null));
                }
            }
            let id_val = mo.get("id").cloned().unwrap_or(Value::Null);
            let label_val = match mo.get("label") {
                Some(v) if js_truthy(Some(v)) => v.clone(),
                _ => id_val.clone(),
            };
            let caps_out = match caps {
                Some(c) => Value::Array(c.clone()),
                None => json!(["chat"]),
            };
            models_out.push(json!({
                "id": id_val,
                "label": label_val,
                "capabilities": caps_out,
            }));
        }
        let last_latency_ms: Value = match get_opt_i64(row, "last_latency_ms") {
            Some(v) => json!(v),
            None => Value::Null,
        };
        let health_status = {
            let h = get_opt_string(row, "health_status").unwrap_or_default();
            if h.is_empty() { "untested".to_string() } else { h }
        };
        providers.push(json!({
            "id": row.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
            "name": get_string_or(row, "name", ""),
            "providerType": provider_type,
            "baseUrl": get_string_or(row, "base_url", ""),
            "apiKeyMasked": get_string_or(row, "api_key_masked", ""),
            "hasApiKey": get_opt_string(row, "api_key_enc")
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false),
            "enabled": get_bool(row, "enabled"),
            "healthStatus": health_status,
            "lastLatencyMs": last_latency_ms,
            "models": models_out,
            "embeddingModels": embedding_models,
        }));
    }

    let route_value = active_route.as_ref().map(|r| {
        let non_empty = |v: Option<String>| -> Value {
            match v.filter(|s| !s.is_empty()) {
                Some(s) => Value::String(s),
                None => Value::Null,
            }
        };
        json!({
            "siteId": r.site_id.map(|u| Value::String(u.to_string())).unwrap_or(Value::Null),
            "enabled": r.enabled,
            "providerId": match r.primary_provider_id {
                Some(u) => Value::String(u.to_string()),
                None => Value::Null,
            },
            "providerName": non_empty(r.provider_name.clone()),
            "providerType": non_empty(r.provider_type.clone()),
            "baseUrl": non_empty(r.base_url.clone()),
            "apiKeyMasked": non_empty(r.api_key_masked.clone()),
            "model": non_empty(r.primary_model.clone()),
            "healthStatus": non_empty(r.health_status.clone()),
        })
    });

    Ok(EmbState {
        configured: provider_callable,
        active_embedding_model,
        route: route_value,
        providers,
    })
}

fn validate_external_url(raw_url: &str) -> Result<String, String> {
    let trimmed = raw_url.trim();
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| "URL 格式无效，请填写完整的 http(s) 地址".to_string())?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("仅支持 http:// 或 https:// 协议".to_string());
    }
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    let host_bare = host.trim_start_matches('[').trim_end_matches(']');
    if host_bare == "169.254.169.254" || host_bare == "metadata.google.internal" || host == "metadata.google.internal" {
        return Err("安全策略禁止访问云元数据地址".to_string());
    }
    let normalized_candidate = parsed.as_str().trim_end_matches('/').to_string();
    let mut allowlist: Vec<String> = Vec::new();
    if let Ok(v) = std::env::var("SELF_HEALTH_URL") {
        let v = v.trim().trim_end_matches('/').to_string();
        if !v.is_empty() {
            allowlist.push(v);
        }
    }
    if let Ok(base) = std::env::var("PUBLIC_BASE_URL") {
        if !base.is_empty() {
            allowlist.push(format!("{}/healthz", base.trim_end_matches('/')));
        }
    }
    allowlist.push("http://127.0.0.1:8788/healthz".to_string());
    allowlist.push("http://localhost:8788/healthz".to_string());
    if allowlist.iter().any(|u| u == &normalized_candidate) {
        return Ok(normalized_candidate);
    }
    let allow_private = std::env::var("ALLOW_PRIVATE_AI_ENDPOINTS").as_deref() == Ok("true");
    if !allow_private {
        if host_bare == "localhost"
            || host_bare.ends_with(".local")
            || host_bare.ends_with(".internal")
            || host_bare == "::1"
        {
            return Err("默认安全策略禁止内网地址（如需连接本地 Ollama/vLLM，请开启 ALLOW_PRIVATE_AI_ENDPOINTS=true）".to_string());
        }
        if host_bare.matches('.').count() == 3
            && host_bare
                .split('.')
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        {
            let octets: Vec<u32> = host_bare
                .split('.')
                .filter_map(|p| p.parse::<u32>().ok())
                .collect();
            if octets.len() == 4 {
                let is_priv = octets[0] == 10
                    || octets[0] == 127
                    || (octets[0] == 172 && octets[1] >= 16 && octets[1] <= 31)
                    || (octets[0] == 192 && octets[1] == 168)
                    || (octets[0] == 169 && octets[1] == 254);
                if is_priv {
                    return Err("默认安全策略禁止访问私有网段 IP（可开启 ALLOW_PRIVATE_AI_ENDPOINTS=true）".to_string());
                }
            }
        }
    }
    Ok(normalized_candidate)
}

fn mask_secret(secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if js_len(trimmed) <= 8 {
        return format!("{}****", js_slice(trimmed, 2));
    }
    let first = js_slice(trimmed, 5);
    let last: String = chars[chars.len().saturating_sub(4)..].iter().collect();
    format!("{first}****{last}")
}

// ---------------------------------------------------------------------------
// Storage object helpers (local filesystem parity with StorageService)
// ---------------------------------------------------------------------------

async fn write_atomic(state: &AppState, key: &str, body: &[u8]) -> Result<(), String> {
    let root = crate::storage::resolve_root(&state.cfg.storage_dir);
    let abs = crate::storage::join_key(&root, key).map_err(|e| e.to_string())?;
    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    let now = Utc::now().timestamp_millis();
    let tmp = format!(
        "{}.tmp-{}-{}-{}",
        abs.display(),
        std::process::id(),
        now,
        Uuid::new_v4()
    );
    if let Err(e) = tokio::fs::write(&tmp, body).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.to_string());
    }
    if let Err(e) = tokio::fs::rename(&tmp, &abs).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.to_string());
    }
    Ok(())
}

async fn put_text_object(state: &AppState, key: &str, content: &str) -> Result<String, String> {
    write_atomic(state, key, content.as_bytes()).await?;
    Ok(format!("local://{key}"))
}

async fn put_buffer_object(state: &AppState, key: &str, body: &[u8]) -> Result<String, String> {
    write_atomic(state, key, body).await?;
    Ok(format!("local://{key}"))
}

// ---------------------------------------------------------------------------
// Knowledge chunk embedding / storage
// ---------------------------------------------------------------------------

struct ExtraSourceFields {
    raw_content: Option<String>,
    chunk_mode: Option<String>,
    chunk_config: Option<Value>,
    reuse_vectors: bool,
}

struct EmbedStats {
    chunks_created: usize,
    embedded_count: usize,
    embedding_model: Option<String>,
}

impl EmbedStats {
    fn insert_into(&self, map: &mut Map<String, Value>) {
        map.insert("chunksCreated".into(), json!(self.chunks_created));
        map.insert("embeddedCount".into(), json!(self.embedded_count));
        map.insert(
            "embeddingModel".into(),
            opt_string_value(self.embedding_model.clone()),
        );
    }
}

fn to_vector_literal(vec: &[f64]) -> String {
    let mut s = String::from("[");
    for (i, x) in vec.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        if x.is_finite() {
            s.push_str(&format!("{:.6}", x));
        } else {
            s.push_str("0.000000");
        }
    }
    s.push(']');
    s
}

async fn build_chunks_for_save(
    state: &AppState,
    tenant_id: &str,
    raw_text: &str,
    chunk_mode: &str,
    chunk_config: &ChunkConfig,
    custom_chunks: Option<&[CustomChunk]>,
    site_id_for_embedding: Option<&str>,
) -> Result<Vec<ChunkDraft>, ApiError> {
    if chunk_mode == "model" {
        let emb_state = resolve_embedding_state(state, site_id_for_embedding).await?;
        if !emb_state.configured {
            return Err(ApiError::BadRequest(
                "尚未配置向量化模型（Embedding），请先在弹窗中完成向量化模型配置后再使用模型切片".into(),
            ));
        }
    }

    if let Some(custom) = custom_chunks {
        if !custom.is_empty() {
            let cleaned: Vec<ChunkDraft> = custom
                .iter()
                .filter_map(|c| {
                    let content = c.content.trim().to_string();
                    if content.is_empty() {
                        None
                    } else {
                        Some(ChunkDraft {
                            content,
                            section_title: c
                                .section_title
                                .as_deref()
                                .unwrap_or("")
                                .trim()
                                .to_string(),
                            semantic_score: c.semantic_score,
                        })
                    }
                })
                .collect();
            if !cleaned.is_empty() {
                return Ok(cleaned);
            }
        }
    }

    if chunk_mode == "none" {
        let cleaned = raw_text.trim();
        if cleaned.is_empty() {
            return Ok(Vec::new());
        }
        return Ok(vec![ChunkDraft {
            content: cleaned.to_string(),
            section_title: String::new(),
            semantic_score: None,
        }]);
    }

    if chunk_mode == "model" {
        let max_len = if chunk_config.max_len.is_finite() {
            chunk_config.max_len as i64
        } else {
            520
        };
        let min_len = if chunk_config.min_len.is_finite() {
            chunk_config.min_len as i64
        } else {
            80
        };
        let threshold = if chunk_config.semantic_threshold.is_finite() {
            chunk_config.semantic_threshold
        } else {
            0.72
        };
        let res = crate::documents::split_model_semantic_chunks(
            &state.ai,
            tenant_id,
            raw_text,
            site_id_for_embedding,
            max_len,
            min_len,
            threshold,
        )
        .await;
        let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        if !ok {
            let msg = res
                .get("error")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("模型语义切片执行失败，请检查向量化模型配置");
            return Err(ApiError::BadRequest(msg.to_string()));
        }
        let chunks = res
            .get("chunks")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if !chunks.is_empty() {
            return Ok(chunks
                .iter()
                .map(|c| ChunkDraft {
                    content: c
                        .get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    section_title: c
                        .get("sectionTitle")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    semantic_score: c.get("semanticScore").and_then(|v| v.as_f64()),
                })
                .collect());
        }
    }

    let json_chunks = split_programmatic_chunks_json(raw_text, chunk_config, false);
    Ok(chunks_json_to_drafts(&json_chunks))
}

async fn embed_and_store_chunks(
    state: &AppState,
    tenant_id: &str,
    source_id: &str,
    title: &str,
    site_ids: &[String],
    audience: &str,
    chunks: &mut Vec<ChunkDraft>,
    replace_existing: bool,
    extra_source_fields: Option<ExtraSourceFields>,
) -> Result<EmbedStats, ApiError> {
    let site_for_emb = if site_ids.len() == 1 {
        Some(site_ids[0].as_str())
    } else {
        None
    };
    let emb_state = resolve_embedding_state(state, site_for_emb).await?;
    let active_model = emb_state.active_embedding_model.clone();
    let should_reuse = replace_existing
        && extra_source_fields
            .as_ref()
            .map(|e| e.reuse_vectors)
            .unwrap_or(true);

    let source_uuid = Uuid::parse_str(source_id).map_err(|e| ApiError::Internal(e.to_string()))?;
    let site_uuids: Vec<Uuid> = site_ids
        .iter()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();

    // 1. Reusable vectors before mutating existing rows.
    let mut reusable: HashMap<String, (String, String, i64)> = HashMap::new();
    if should_reuse {
        if let Some(model) = active_model.as_deref() {
            let old_rows = sqlx::query(
                "SELECT content, embedding::text AS emb_text, embedding_model, embedding_dim
                 FROM knowledge_chunks
                 WHERE source_id = $1::uuid AND embedding IS NOT NULL AND embedding_model = $2",
            )
            .bind(source_uuid)
            .bind(model)
            .fetch_all(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
            for r in old_rows {
                let content = get_opt_string(&r, "content").unwrap_or_default();
                let emb_text = get_opt_string(&r, "emb_text");
                if !content.is_empty() {
                    if let Some(emb_text) = emb_text.filter(|s| !s.is_empty()) {
                        let emb_model = get_opt_string(&r, "embedding_model").unwrap_or_default();
                        let dim = get_opt_i64(&r, "embedding_dim").unwrap_or(1536);
                        reusable.insert(content, (emb_text, emb_model, dim));
                    }
                }
            }
        }
    }

    // 2. Clean content and compute remote embeddings before opening write transaction.
    enum FinalVec {
        Reuse {
            literal: String,
            model: String,
            dim: i64,
        },
        New {
            literal: String,
            model: String,
            dim: i64,
        },
    }
    let mut final_vectors: Vec<Option<FinalVec>> = Vec::new();
    let mut indices_to_embed: Vec<usize> = Vec::new();
    for (i, c) in chunks.iter_mut().enumerate() {
        let clean = sanitize_text(&c.content);
        c.content = clean.clone();
        if let Some((literal, model, dim)) = reusable.get(&clean) {
            final_vectors.push(Some(FinalVec::Reuse {
                literal: literal.clone(),
                model: model.clone(),
                dim: *dim,
            }));
        } else {
            final_vectors.push(None);
            indices_to_embed.push(i);
        }
    }

    let mut resolved_embed_model: Option<String> = if !reusable.is_empty() {
        active_model.clone()
    } else {
        None
    };
    let batch_size = 16usize;
    if emb_state.configured && !indices_to_embed.is_empty() {
        let mut b = 0usize;
        while b < indices_to_embed.len() {
            let end = (b + batch_size).min(indices_to_embed.len());
            let batch_idx: Vec<usize> = indices_to_embed[b..end].to_vec();
            let texts: Vec<String> = batch_idx
                .iter()
                .map(|idx| chunks[*idx].content.clone())
                .collect();
            let emb = state
                .ai
                .embed_texts(tenant_id, &texts, site_for_emb)
                .await;
            if let Some(emb_val) = emb {
                let emb_model = emb_val
                    .get("model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                let vectors = emb_val
                    .get("vectors")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if let Some(model) = emb_model {
                    if vectors.len() == texts.len() {
                        resolved_embed_model = Some(model.clone());
                        let orig_dim = emb_val
                            .get("origDim")
                            .and_then(|v| v.as_f64())
                            .map(|f| f as i64)
                            .filter(|d| *d != 0)
                            .unwrap_or(1536);
                        for (j, idx) in batch_idx.iter().enumerate() {
                            if let Some(vec_arr) = vectors.get(j).and_then(|v| v.as_array()) {
                                if vec_arr.len() == 1536 {
                                    let vec: Vec<f64> = vec_arr
                                        .iter()
                                        .map(|x| x.as_f64().unwrap_or(0.0))
                                        .collect();
                                    final_vectors[*idx] = Some(FinalVec::New {
                                        literal: to_vector_literal(&vec),
                                        model: model.clone(),
                                        dim: orig_dim,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            b = end;
        }
    }

    // 3. Atomically swap chunks and update source metadata.
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if replace_existing {
        sqlx::query("DELETE FROM knowledge_chunks WHERE source_id = $1::uuid")
            .bind(source_uuid)
            .execute(&mut *tx)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    }

    let mut embedded_count = 0usize;
    for (i, c) in chunks.iter().enumerate() {
        let mut meta = Map::new();
        meta.insert("chunkIndex".into(), json!(i + 1));
        meta.insert("sourceTitle".into(), Value::String(title.to_string()));
        if !c.section_title.is_empty() {
            meta.insert(
                "sectionTitle".into(),
                Value::String(sanitize_text(&c.section_title)),
            );
        }
        if let Some(score) = c.semantic_score {
            meta.insert("semanticScore".into(), num_value(score));
        }
        let meta_str = Value::Object(meta).to_string();
        let vec_info = final_vectors.get(i).and_then(|v| v.as_ref());
        if let Some(v) = vec_info {
            embedded_count += 1;
            let (literal, model, dim) = match v {
                FinalVec::Reuse { literal, model, dim }
                | FinalVec::New { literal, model, dim } => (literal, model, dim),
            };
            sqlx::query(
                "INSERT INTO knowledge_chunks (
                   tenant_id, source_id, site_ids, audience, content, embedding, embedding_model, embedding_dim, metadata_json
                 ) VALUES ($1::uuid, $2::uuid, $3::uuid[], $4, $5, $6::vector, $7, $8, $9::jsonb)",
            )
            .bind(tenant_id)
            .bind(source_uuid)
            .bind(&site_uuids)
            .bind(audience)
            .bind(&c.content)
            .bind(literal)
            .bind(model)
            .bind(*dim as i32)
            .bind(&meta_str)
            .execute(&mut *tx)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        } else {
            sqlx::query(
                "INSERT INTO knowledge_chunks (
                   tenant_id, source_id, site_ids, audience, content, metadata_json
                 ) VALUES ($1::uuid, $2::uuid, $3::uuid[], $4, $5, $6::jsonb)",
            )
            .bind(tenant_id)
            .bind(source_uuid)
            .bind(&site_uuids)
            .bind(audience)
            .bind(&c.content)
            .bind(&meta_str)
            .execute(&mut *tx)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        }
    }

    let stored_model = if embedded_count > 0 {
        resolved_embed_model.clone()
    } else {
        None
    };
    if let Some(extra) = extra_source_fields {
        let raw_content = extra.raw_content.map(|s| sanitize_text(&s));
        let chunk_config_str = extra.chunk_config.map(|v| v.to_string());
        sqlx::query(
            "UPDATE knowledge_sources
             SET chunk_count = $1,
                 embedding_model = $2,
                 raw_content = COALESCE($3, raw_content),
                 chunk_mode = COALESCE($4, chunk_mode),
                 chunk_config_json = COALESCE($5::jsonb, chunk_config_json),
                 last_indexed_at = NOW(),
                 sync_status = 'synced',
                 index_error = NULL,
                 updated_at = NOW()
             WHERE id = $6::uuid",
        )
        .bind(chunks.len() as i32)
        .bind(stored_model.clone())
        .bind(raw_content)
        .bind(extra.chunk_mode)
        .bind(chunk_config_str)
        .bind(source_uuid)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    } else {
        sqlx::query(
            "UPDATE knowledge_sources
             SET chunk_count = $1, embedding_model = $2, last_indexed_at = NOW(), sync_status = 'synced', index_error = NULL, updated_at = NOW()
             WHERE id = $3::uuid",
        )
        .bind(chunks.len() as i32)
        .bind(stored_model.clone())
        .bind(source_uuid)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    Ok(EmbedStats {
        chunks_created: chunks.len(),
        embedded_count,
        embedding_model: if embedded_count > 0 {
            resolved_embed_model
        } else {
            None
        },
    })
}

async fn sanitize_tenant_site_ids(
    state: &AppState,
    tenant_id: &str,
    raw_site_ids: &[String],
) -> Result<Vec<String>, ApiError> {
    let mut seen = HashSet::new();
    let mut candidates: Vec<Uuid> = Vec::new();
    for s in raw_site_ids {
        let t = s.trim();
        if is_uuid(t) && seen.insert(t.to_lowercase()) {
            if let Ok(u) = Uuid::parse_str(t) {
                candidates.push(u);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query("SELECT id FROM sites WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[])")
        .bind(tenant_id)
        .bind(&candidates)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<Uuid, _>("id").ok().map(|u| u.to_string()))
        .collect())
}

// ---------------------------------------------------------------------------
// Multipart helpers
// ---------------------------------------------------------------------------

struct MultipartFile {
    filename: String,
    content_type: String,
    bytes: Vec<u8>,
}

struct MultipartForm {
    file: Option<MultipartFile>,
    fields: HashMap<String, String>,
}

fn payload_too_large() -> ApiError {
    ApiError::Raw {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        body: json!({
            "statusCode": 413,
            "message": "File too large",
            "error": "Payload Too Large",
        }),
    }
}

async fn collect_multipart(mut multipart: Multipart) -> Result<MultipartForm, ApiError> {
    let mut fields: HashMap<String, String> = HashMap::new();
    let mut file: Option<MultipartFile> = None;
    loop {
        let next = multipart.next_field().await;
        let mut field = match next {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => return Err(ApiError::BadRequest("请求体解析失败".into())),
        };
        let name = field.name().unwrap_or("").to_string();
        if name == "file" {
            if file.is_some() {
                return Err(ApiError::BadRequest("Unexpected field".into()));
            }
            let filename = field.file_name().map(|s| s.to_string()).unwrap_or_default();
            let content_type = field
                .content_type()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let mut buf: Vec<u8> = Vec::new();
            loop {
                match field.chunk().await {
                    Ok(Some(chunk)) => {
                        if buf.len() + chunk.len() > 25 * 1024 * 1024 {
                            return Err(payload_too_large());
                        }
                        buf.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(_) => return Err(ApiError::BadRequest("请求体解析失败".into())),
                }
            }
            file = Some(MultipartFile {
                filename,
                content_type,
                bytes: buf,
            });
        } else {
            match field.text().await {
                Ok(t) => {
                    fields.insert(name, t);
                }
                Err(_) => return Err(ApiError::BadRequest("请求体解析失败".into())),
            }
        }
    }
    Ok(MultipartForm { file, fields })
}

fn decode_latin1_utf8(name: &str) -> String {
    if name.chars().all(|c| (c as u32) <= 0xFF) {
        let bytes: Vec<u8> = name.chars().map(|c| c as u8).collect();
        if let Ok(s) = String::from_utf8(bytes) {
            return s;
        }
    }
    name.to_string()
}

fn strip_extension(name: &str) -> String {
    if let Some(idx) = name.rfind('.') {
        if idx + 1 < name.len() {
            return name[..idx].to_string();
        }
    }
    name.to_string()
}

fn file_ext_lower(name: &str) -> String {
    if name.contains('.') {
        name.rsplit('.').next().unwrap_or("").to_lowercase()
    } else {
        "txt".to_string()
    }
}

// ---------------------------------------------------------------------------
// Knowledge handlers
// ---------------------------------------------------------------------------

async fn get_embedding_config(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    let site_id = q.get("siteId").map(|s| s.as_str());
    let st = resolve_embedding_state(&state, site_id).await?;
    Ok(Json(st.to_value()))
}

async fn setup_embedding_config(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    let val = parse_json_body(&body)?;
    let d = parse_setup_embedding(&val).map_err(flatten_error)?;
    let crypto = state_crypto(&state);

    let (clean_model, target_site_id, verify) = match &d {
        SetupEmbeddingInput::Existing {
            model,
            site_id,
            verify,
            ..
        } => (model.trim().to_string(), site_id.clone(), *verify),
        SetupEmbeddingInput::New {
            model,
            site_id,
            verify,
            ..
        } => (model.trim().to_string(), site_id.clone(), *verify),
    };

    let prev_emb_state = resolve_embedding_state(&state, target_site_id.as_deref()).await?;
    let target_site_uuid = target_site_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok());

    let target_provider_id;
    let target_provider_name;
    let mut is_brand_new_wizard_provider = false;

    match d {
        SetupEmbeddingInput::Existing {
            provider_id,
            api_key,
            base_url,
            ..
        } => {
            let row = sqlx::query(
                "SELECT * FROM ai_providers WHERE id = $1::uuid AND tenant_id = $2::uuid",
            )
            .bind(&provider_id)
            .bind(actor.tenant_id.as_str())
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
            let Some(row) = row else {
                return Err(ApiError::NotFound("所选 AI 供应商不存在".into()));
            };
            if get_string_or(&row, "provider_type", "") == "anthropic" {
                return Err(ApiError::BadRequest(
                    "Anthropic 原生接口不支持 Embeddings，请选择 OpenAI 兼容或 Gemini 供应商".into(),
                ));
            }
            let mut next_base_url = get_string_or(&row, "base_url", "");
            if let Some(b) = base_url.as_deref() {
                if !b.trim().is_empty() {
                    let normalized = validate_external_url(b)
                        .map_err(|reason| ApiError::BadRequest(reason))?;
                    next_base_url = normalized;
                }
            }
            let mut next_enc_key = get_string_or(&row, "api_key_enc", "");
            let mut next_masked = get_string_or(&row, "api_key_masked", "");
            if let Some(k) = api_key.as_deref() {
                let kt = k.trim();
                if !kt.is_empty() && !kt.contains("****") {
                    next_enc_key = crypto.encrypt(kt);
                    next_masked = mask_secret(kt);
                }
            }
            if get_string_or(&row, "provider_type", "") == "gemini" && next_enc_key.is_empty() {
                return Err(ApiError::BadRequest(
                    "Google Gemini 向量接口需要填写有效的 API Key".into(),
                ));
            }
            let raw_models: Vec<Value> = match get_opt_json(&row, "models_json") {
                Some(Value::Array(a)) => a,
                _ => Vec::new(),
            };
            let existing_idx = raw_models.iter().position(|m| {
                m.as_object()
                    .and_then(|o| o.get("id"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim() == clean_model)
                    .unwrap_or(false)
            });
            let mut next_models = raw_models.clone();
            if let Some(idx) = existing_idx {
                if let Some(obj) = next_models[idx].as_object_mut() {
                    let mut prev_caps: Vec<Value> = match obj.get("capabilities") {
                        Some(Value::Array(a)) => a.clone(),
                        _ => vec![json!("chat")],
                    };
                    if !prev_caps.iter().any(|c| c.as_str() == Some("embedding")) {
                        prev_caps.push(json!("embedding"));
                        obj.insert("capabilities".into(), Value::Array(prev_caps));
                    }
                }
            } else {
                next_models.push(json!({
                    "id": clean_model,
                    "label": clean_model,
                    "capabilities": ["embedding"],
                }));
            }
            sqlx::query(
                "UPDATE ai_providers
                 SET base_url = $1, api_key_enc = $2, api_key_masked = $3,
                     models_json = $4::jsonb, updated_at = NOW()
                 WHERE id = $5::uuid AND tenant_id = $6::uuid",
            )
            .bind(&next_base_url)
            .bind(&next_enc_key)
            .bind(&next_masked)
            .bind(Value::Array(next_models).to_string())
            .bind(&provider_id)
            .bind(actor.tenant_id.as_str())
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
            target_provider_id = provider_id;
            target_provider_name = get_string_or(&row, "name", "");
        }
        SetupEmbeddingInput::New {
            provider_id,
            name,
            provider_type,
            base_url,
            api_key,
            timeout_ms,
            ..
        } => {
            let normalized = validate_external_url(&base_url)
                .map_err(|reason| ApiError::BadRequest(reason))?;
            let trimmed_key = api_key.trim().to_string();
            if trimmed_key.contains("****") {
                return Err(ApiError::BadRequest(
                    "请填写真实完整的 API Key，而非脱敏占位字符".into(),
                ));
            }
            let existing_row = if let Some(pid) = provider_id.as_deref() {
                sqlx::query(
                    "SELECT * FROM ai_providers WHERE id = $1::uuid AND tenant_id = $2::uuid",
                )
                .bind(pid)
                .bind(actor.tenant_id.as_str())
                .fetch_optional(&state.db)
                .await
                .map_err(|e| ApiError::Internal(e.to_string()))?
            } else {
                None
            };
            if let Some(existing) = existing_row {
                is_brand_new_wizard_provider = !get_bool(&existing, "enabled");
                let next_enc_key = if !trimmed_key.is_empty() {
                    crypto.encrypt(&trimmed_key)
                } else {
                    get_string_or(&existing, "api_key_enc", "")
                };
                let next_masked = if !trimmed_key.is_empty() {
                    mask_secret(&trimmed_key)
                } else {
                    let m = get_string_or(&existing, "api_key_masked", "");
                    if m.is_empty() {
                        "未设置(免密钥)".to_string()
                    } else {
                        m
                    }
                };
                if provider_type == "gemini" && next_enc_key.is_empty() {
                    return Err(ApiError::BadRequest(
                        "Google Gemini 向量接口需要填写有效的 API Key".into(),
                    ));
                }
                let next_models = json!([{
                    "id": clean_model,
                    "label": clean_model,
                    "capabilities": ["embedding"],
                }]);
                let upd = sqlx::query(
                    "UPDATE ai_providers
                     SET name = $1, provider_type = $2, base_url = $3, api_key_enc = $4, api_key_masked = $5,
                         models_json = $6::jsonb, timeout_ms = $7, updated_at = NOW()
                     WHERE id = $8::uuid AND tenant_id = $9::uuid
                     RETURNING *",
                )
                .bind(name.trim())
                .bind(&provider_type)
                .bind(&normalized)
                .bind(&next_enc_key)
                .bind(&next_masked)
                .bind(next_models.to_string())
                .bind(timeout_ms as i32)
                .bind(provider_id.as_deref().unwrap_or(""))
                .bind(actor.tenant_id.as_str())
                .fetch_one(&state.db)
                .await
                .map_err(|e| ApiError::Internal(e.to_string()))?;
                target_provider_id = upd
                    .try_get::<Uuid, _>("id")
                    .map(|u| u.to_string())
                    .unwrap_or_default();
                target_provider_name = get_string_or(&upd, "name", "");
            } else {
                is_brand_new_wizard_provider = true;
                if provider_type == "gemini" && trimmed_key.is_empty() {
                    return Err(ApiError::BadRequest(
                        "Google Gemini 向量接口需要填写有效的 API Key".into(),
                    ));
                }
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
                let models_json = json!([{
                    "id": clean_model,
                    "label": clean_model,
                    "capabilities": ["embedding"],
                }]);
                let ins = sqlx::query(
                    "INSERT INTO ai_providers (
                       tenant_id, name, provider_type, base_url, api_key_enc, api_key_masked,
                       models_json, timeout_ms, max_retries, enabled
                     ) VALUES ($1::uuid, $2, $3, $4, $5, $6, $7::jsonb, $8, 1, $9)
                     RETURNING *",
                )
                .bind(actor.tenant_id.as_str())
                .bind(name.trim())
                .bind(&provider_type)
                .bind(&normalized)
                .bind(&enc_key)
                .bind(&masked_key)
                .bind(models_json.to_string())
                .bind(timeout_ms as i32)
                .bind(!verify)
                .fetch_one(&state.db)
                .await
                .map_err(|e| ApiError::Internal(e.to_string()))?;
                target_provider_id = ins
                    .try_get::<Uuid, _>("id")
                    .map(|u| u.to_string())
                    .unwrap_or_default();
                target_provider_name = get_string_or(&ins, "name", "");
            }
        }
    }

    state.ai.resolver.invalidate(Some(actor.tenant_id.as_str()));

    let mut verified = true;
    let mut probe_error: Option<String> = None;
    let mut latency_ms: Option<i64> = None;
    let mut orig_dim: Option<i64> = None;

    if verify {
        let probe = state
            .ai
            .test_embedding(
                actor.tenant_id.as_str(),
                Some(&target_provider_id),
                Some(&clean_model),
                target_site_id.as_deref(),
            )
            .await;
        let probe_ok = probe.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        verified = probe_ok;
        probe_error = if probe_ok {
            None
        } else {
            Some(
                probe
                    .get("error")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("向量接口连通验证未通过")
                    .to_string(),
            )
        };
        latency_ms = probe.get("latencyMs").and_then(|v| v.as_i64());
        orig_dim = probe.get("origDim").and_then(|v| v.as_i64());

        let last_error = if probe_ok {
            None
        } else {
            Some(js_slice(
                probe_error.as_deref().unwrap_or("Embedding probe failed"),
                400,
            ))
        };
        sqlx::query(
            "UPDATE ai_providers
             SET health_status = $1,
                 last_latency_ms = $2,
                 last_error = $3,
                 last_tested_at = NOW(),
                 enabled = CASE WHEN $4 THEN TRUE WHEN $5 THEN FALSE ELSE enabled END,
                 updated_at = NOW()
             WHERE id = $6::uuid",
        )
        .bind(if probe_ok { "healthy" } else { "error" })
        .bind(latency_ms.map(|v| v as i32))
        .bind(last_error)
        .bind(probe_ok)
        .bind(is_brand_new_wizard_provider && !probe_ok)
        .bind(&target_provider_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

        if !probe_ok {
            state.ai.resolver.invalidate(Some(actor.tenant_id.as_str()));
            let summary = format!(
                "测试向量化模型「{} / {}」未通过，保留原有路由不变",
                target_provider_name, clean_model
            );
            write_audit(
                &state,
                &actor,
                "ai.embedding.guided_setup",
                "ai_scene_route",
                Some("embedding"),
                &summary,
                None,
            )
            .await;
            return Ok(Json(json!({
                "ok": false,
                "configured": prev_emb_state.configured,
                "verified": false,
                "probeError": probe_error,
                "latencyMs": latency_ms,
                "origDim": null,
                "providerId": target_provider_id,
                "providerName": target_provider_name,
                "model": clean_model,
                "activeEmbeddingModel": prev_emb_state.active_embedding_model.clone().unwrap_or_default(),
            })));
        }
    } else {
        sqlx::query("UPDATE ai_providers SET enabled = TRUE, updated_at = NOW() WHERE id = $1::uuid")
            .bind(&target_provider_id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    }

    let existing_route = sqlx::query(
        "SELECT id FROM ai_scene_routes
         WHERE tenant_id = $1::uuid AND scene = 'embedding' AND site_id IS NOT DISTINCT FROM $2::uuid",
    )
    .bind(actor.tenant_id.as_str())
    .bind(target_site_uuid)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    if let Some(route) = existing_route {
        let route_id: Uuid = route
            .try_get("id")
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        sqlx::query(
            "UPDATE ai_scene_routes
             SET primary_provider_id = $1::uuid, primary_model = $2, enabled = TRUE, updated_at = NOW()
             WHERE id = $3::uuid",
        )
        .bind(&target_provider_id)
        .bind(&clean_model)
        .bind(route_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    } else {
        sqlx::query(
            "INSERT INTO ai_scene_routes (
               tenant_id, site_id, scene, primary_provider_id, primary_model, temperature, max_tokens, timeout_ms, enabled
             ) VALUES ($1::uuid, $2::uuid, 'embedding', $3::uuid, $4, 0.0, 512, 20000, TRUE)",
        )
        .bind(actor.tenant_id.as_str())
        .bind(target_site_uuid)
        .bind(&target_provider_id)
        .bind(&clean_model)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }

    state.ai.resolver.invalidate(Some(actor.tenant_id.as_str()));
    let summary = format!(
        "配置知识库向量化模型「{} / {}」并启用",
        target_provider_name, clean_model
    );
    write_audit(
        &state,
        &actor,
        "ai.embedding.guided_setup",
        "ai_scene_route",
        Some("embedding"),
        &summary,
        None,
    )
    .await;

    Ok(Json(json!({
        "ok": true,
        "configured": true,
        "verified": verified,
        "probeError": probe_error,
        "latencyMs": latency_ms,
        "origDim": orig_dim,
        "providerId": target_provider_id,
        "providerName": target_provider_name,
        "model": clean_model,
        "activeEmbeddingModel": format!("{}:{}", target_provider_name, clean_model),
    })))
}

async fn parse_file_for_editor(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    let form = collect_multipart(multipart).await?;
    let Some(file) = form.file else {
        return Err(ApiError::BadRequest(
            "请选择需要导入的文档文件（支持 .md / .txt / .pdf / .docx）".into(),
        ));
    };
    let original_name = decode_latin1_utf8(&file.filename);
    let suggested_title = strip_extension(&original_name);
    let ext = file_ext_lower(&original_name);
    let b64 = STANDARD.encode(&file.bytes);
    let parsed = crate::documents::parse_document_bytes(&original_name, &b64).ok();
    let mut extracted = sanitize_text(parsed.as_deref().unwrap_or(""))
        .trim()
        .to_string();
    if extracted.is_empty() {
        if PLAIN_TEXT_EXTS.contains(&ext.as_str()) {
            extracted = sanitize_text(&String::from_utf8_lossy(&file.bytes))
                .trim()
                .to_string();
        } else {
            return Err(ApiError::BadRequest(
                "未能从该文件中提取到有效文本（如需解析 PDF/DOCX，请确认文件非纯扫描图片且 smart-ai-engine 在线）".into(),
            ));
        }
    }
    Ok(Json(json!({
        "filename": original_name,
        "suggestedTitle": suggested_title,
        "text": extracted,
        "charCount": js_len(&extracted),
    })))
}

async fn preview_chunks(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &_actor.tenant_id).await?;
    let val = parse_json_body(&body)?;
    let d = parse_chunk_preview(&val).map_err(flatten_error)?;
    let cfg = normalize_chunk_config(d.chunk_config.as_ref(), &d.chunk_mode);
    let cleaned = sanitize_text(&d.text).replace("\r\n", "\n").trim().to_string();
    if cleaned.is_empty() {
        return Ok(Json(json!({
            "ok": true,
            "configured": true,
            "chunkMode": d.chunk_mode,
            "chunks": [],
        })));
    }
    if d.chunk_mode == "none" {
        let chunks = split_programmatic_chunks_json(&cleaned, &cfg, true);
        return Ok(Json(json!({
            "ok": true,
            "configured": true,
            "chunkMode": "none",
            "chunks": chunks,
        })));
    }
    if d.chunk_mode == "program" {
        let chunks = split_programmatic_chunks_json(&cleaned, &cfg, false);
        return Ok(Json(json!({
            "ok": true,
            "configured": true,
            "chunkMode": "program",
            "chunks": chunks,
        })));
    }
    // chunkMode === 'model'
    let emb_state = resolve_embedding_state(&state, d.site_id.as_deref()).await?;
    if !emb_state.configured {
        return Ok(Json(json!({
            "ok": false,
            "configured": false,
            "code": "EMBEDDING_NOT_CONFIGURED",
            "error": "当前尚未配置向量化（Embedding）模型，请先完成向量化模型配置后再进行模型切片",
            "chunkMode": "model",
            "chunks": [],
        })));
    }
    let site_id = d
        .site_id
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "all");
    let max_len = if cfg.max_len.is_finite() {
        cfg.max_len as i64
    } else {
        520
    };
    let min_len = if cfg.min_len.is_finite() {
        cfg.min_len as i64
    } else {
        80
    };
    let threshold = if cfg.semantic_threshold.is_finite() {
        cfg.semantic_threshold
    } else {
        0.72
    };
    let ai_res = crate::documents::split_model_semantic_chunks(
        &state.ai,
        _actor.tenant_id.as_str(),
        &cleaned,
        site_id,
        max_len,
        min_len,
        threshold,
    )
    .await;
    let model_chunks = ai_res
        .get("chunks")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mapped_chunks: Vec<Value> = model_chunks
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let content = c
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let char_count = match c.get("charCount") {
                Some(v) if !v.is_null() => v.clone(),
                _ => json!(js_len(&content)),
            };
            let mut m = Map::new();
            m.insert("chunkIndex".into(), json!(idx + 1));
            m.insert(
                "sectionTitle".into(),
                Value::String(
                    c.get("sectionTitle")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                ),
            );
            m.insert("content".into(), Value::String(content));
            m.insert("charCount".into(), char_count);
            if let Some(score) = c.get("semanticScore") {
                if !score.is_null() {
                    m.insert("semanticScore".into(), score.clone());
                }
            }
            Value::Object(m)
        })
        .collect();

    let ai_embedding_model = ai_res
        .get("embeddingModel")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let embedding_model = ai_embedding_model.or_else(|| emb_state.active_embedding_model.clone());

    let mut out = Map::new();
    out.insert(
        "ok".into(),
        ai_res.get("ok").cloned().unwrap_or(Value::Bool(false)),
    );
    out.insert(
        "configured".into(),
        ai_res
            .get("configured")
            .cloned()
            .unwrap_or(Value::Bool(false)),
    );
    if let Some(code) = ai_res.get("code") {
        out.insert("code".into(), code.clone());
    }
    if let Some(err) = ai_res.get("error") {
        out.insert("error".into(), err.clone());
    }
    out.insert("chunkMode".into(), json!("model"));
    out.insert("embeddingModel".into(), opt_string_value(embedding_model));
    if let Some(v) = ai_res.get("origDim") {
        if !v.is_null() {
            out.insert("origDim".into(), v.clone());
        }
    }
    if let Some(v) = ai_res.get("latencyMs") {
        if !v.is_null() {
            out.insert("latencyMs".into(), v.clone());
        }
    }
    out.insert("chunks".into(), Value::Array(mapped_chunks));
    Ok(Json(Value::Object(out)))
}

async fn list_sources(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    let raw_site_id = q.get("siteId").map(|s| s.as_str());
    let scope_mode = q
        .get("scopeMode")
        .map(|s| s.as_str())
        .unwrap_or("effective");
    let site_id: Option<String> = if raw_site_id == Some("global") {
        Some("global".to_string())
    } else {
        raw_site_id
            .filter(|s| !s.is_empty() && *s != "all" && is_uuid(s))
            .map(|s| s.to_string())
    };

    let mut where_sql = "tenant_id = $1::uuid".to_string();
    let mut bind_site: Option<Uuid> = None;
    if site_id.as_deref() == Some("global")
        || (site_id.is_some() && scope_mode == "global")
    {
        where_sql.push_str(" AND cardinality(site_ids) = 0");
    } else if let Some(sid) = &site_id {
        if let Some(u) = Uuid::parse_str(sid).ok() {
            bind_site = Some(u);
            if scope_mode == "exclusive" {
                where_sql.push_str(" AND $2::uuid = ANY(site_ids)");
            } else {
                where_sql.push_str(" AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)");
            }
        }
    }

    let src_sql = format!(
        "SELECT id, title, type, source_url, site_ids, audience, sync_status, chunk_count,
                embedding_model, last_indexed_at, index_error, chunk_mode, chunk_config_json,
                LENGTH(COALESCE(raw_content, ''))::int AS char_count, created_at, updated_at
         FROM knowledge_sources
         WHERE {where_sql}
         ORDER BY updated_at DESC"
    );
    let mut src_q = sqlx::query(&src_sql).bind(_actor.tenant_id.as_str());
    if let Some(u) = bind_site {
        src_q = src_q.bind(u);
    }
    let src_rows = src_q
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    let site_rows = sqlx::query("SELECT id, name, theme_json FROM sites WHERE tenant_id = $1::uuid")
        .bind(_actor.tenant_id.as_str())
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    let emb_state = resolve_embedding_state(
        &state,
        site_id.as_deref().filter(|s| *s != "global"),
    )
    .await?;

    let emb_count_rows = sqlx::query(
        "SELECT source_id,
                COUNT(*)::int AS total_cnt,
                COUNT(*) FILTER (WHERE embedding IS NOT NULL)::int AS embedded_cnt,
                COALESCE(SUM(LENGTH(content)), 0)::int AS chunks_char_cnt
         FROM knowledge_chunks
         WHERE tenant_id = $1::uuid
         GROUP BY source_id",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let mut emb_map: HashMap<String, (i64, i64)> = HashMap::new();
    for r in &emb_count_rows {
        let sid = r
            .try_get::<Uuid, _>("source_id")
            .map(|u| u.to_string())
            .unwrap_or_default();
        emb_map.insert(sid, (get_i64(r, "embedded_cnt"), get_i64(r, "chunks_char_cnt")));
    }

    let mut site_map: HashMap<String, String> = HashMap::new();
    for s in &site_rows {
        let id = s
            .try_get::<Uuid, _>("id")
            .map(|u| u.to_string())
            .unwrap_or_default();
        let name = get_string_or(s, "name", "");
        let theme = get_opt_json(s, "theme_json").unwrap_or_else(|| json!({}));
        let label = match theme.as_object().and_then(|o| o.get("shortName")) {
            Some(v) if js_truthy(Some(v)) => js_string(Some(v)),
            _ => name,
        };
        site_map.insert(id, label);
    }

    let active_model = emb_state.active_embedding_model.clone();
    let mut items: Vec<Value> = Vec::new();
    let mut has_stale = false;
    for r in &src_rows {
        let id = r
            .try_get::<Uuid, _>("id")
            .map(|u| u.to_string())
            .unwrap_or_default();
        let ids: Vec<String> = get_uuid_array(r, "site_ids")
            .into_iter()
            .map(|u| u.to_string())
            .collect();
        let chunk_stats = emb_map.get(&id);
        let embedded_chunks = chunk_stats.map(|x| x.0).unwrap_or(0);
        let chunk_count = get_i64(r, "chunk_count");
        let emb_model = get_opt_string(r, "embedding_model").filter(|s| !s.is_empty());
        let stale = active_model.is_some()
            && chunk_count > 0
            && (emb_model.as_deref() != active_model.as_deref()
                || embedded_chunks < chunk_count);
        if stale {
            has_stale = true;
        }
        let chunk_mode_raw = get_string_or(r, "chunk_mode", "program");
        let chunk_mode = if chunk_mode_raw == "none" || chunk_mode_raw == "model" {
            chunk_mode_raw
        } else {
            "program".to_string()
        };
        let chunk_config = normalize_chunk_config(
            get_opt_json(r, "chunk_config_json").as_ref(),
            &chunk_mode,
        );
        let char_count = {
            let direct = get_i64(r, "char_count");
            if direct != 0 {
                direct
            } else {
                chunk_stats.map(|x| x.1).unwrap_or(0)
            }
        };
        let site_names: Vec<String> = if ids.is_empty() {
            vec!["全局通用".to_string()]
        } else {
            ids.iter()
                .map(|sid| site_map.get(sid).cloned().unwrap_or_else(|| sid.clone()))
                .collect()
        };
        let last_indexed_at = r
            .try_get::<Option<DateTime<Utc>>, _>("last_indexed_at")
            .ok()
            .flatten();
        let created_at = r
            .try_get::<Option<DateTime<Utc>>, _>("created_at")
            .ok()
            .flatten();
        let updated_at = r
            .try_get::<Option<DateTime<Utc>>, _>("updated_at")
            .ok()
            .flatten();
        items.push(json!({
            "id": id,
            "title": get_opt_string(r, "title"),
            "type": get_opt_string(r, "type"),
            "sourceUrl": get_opt_string(r, "source_url"),
            "siteIds": ids,
            "isGlobal": ids.is_empty(),
            "siteNames": site_names,
            "audience": get_opt_string(r, "audience"),
            "syncStatus": get_opt_string(r, "sync_status"),
            "chunkMode": chunk_mode,
            "chunkConfig": chunk_config.to_json(),
            "charCount": char_count,
            "chunkCount": chunk_count,
            "embeddedChunks": embedded_chunks,
            "embeddingModel": opt_string_value(emb_model),
            "staleEmbedding": stale,
            "lastIndexedAt": opt_iso(last_indexed_at),
            "createdAt": opt_iso(created_at),
            "updatedAt": opt_iso(updated_at),
        }));
    }

    Ok(Json(json!({
        "embeddingConfigured": emb_state.configured,
        "activeEmbeddingModel": active_model,
        "hasStaleEmbeddings": has_stale,
        "items": items,
    })))
}

async fn get_source_detail(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    assert_valid_uuid(&id, "知识库 ID")?;
    let src_row = sqlx::query(
        "SELECT * FROM knowledge_sources WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(&id)
    .bind(_actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = src_row else {
        return Err(ApiError::NotFound("知识库不存在或已被删除".into()));
    };
    let chunk_rows = sqlx::query(
        "SELECT id, content, embedding IS NOT NULL AS embedded, embedding_model, embedding_dim,
                metadata_json, created_at
         FROM knowledge_chunks
         WHERE source_id = $1::uuid AND tenant_id = $2::uuid
         ORDER BY
           CASE
             WHEN (metadata_json->>'chunkIndex') ~ '^[0-9]+$'
             THEN (metadata_json->>'chunkIndex')::int
             ELSE 999999
           END ASC,
           created_at ASC,
           id ASC",
    )
    .bind(&id)
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let site_rows = sqlx::query("SELECT id, name, theme_json FROM sites WHERE tenant_id = $1::uuid")
        .bind(_actor.tenant_id.as_str())
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let ids: Vec<String> = get_uuid_array(&row, "site_ids")
        .into_iter()
        .map(|u| u.to_string())
        .collect();
    let emb_state = resolve_embedding_state(
        &state,
        if ids.len() == 1 {
            Some(ids[0].as_str())
        } else {
            None
        },
    )
    .await?;
    let mut site_map: HashMap<String, String> = HashMap::new();
    for s in &site_rows {
        let sid = s
            .try_get::<Uuid, _>("id")
            .map(|u| u.to_string())
            .unwrap_or_default();
        let name = get_string_or(s, "name", "");
        let theme = get_opt_json(s, "theme_json").unwrap_or_else(|| json!({}));
        let label = match theme.as_object().and_then(|o| o.get("shortName")) {
            Some(v) if js_truthy(Some(v)) => js_string(Some(v)),
            _ => name,
        };
        site_map.insert(sid, label);
    }
    let mut chunks: Vec<Value> = Vec::new();
    let mut contents_only: Vec<String> = Vec::new();
    for (idx, c) in chunk_rows.iter().enumerate() {
        let meta = get_opt_json(c, "metadata_json").unwrap_or_else(|| json!({}));
        let meta_obj = meta.as_object();
        let content = get_string_or(c, "content", "");
        let chunk_index = meta_obj
            .and_then(|o| o.get("chunkIndex"))
            .map(|v| js_number(Some(v)))
            .filter(|n| n.is_finite() && *n != 0.0)
            .map(js_num_value)
            .unwrap_or_else(|| json!(idx + 1));
        let section_title = meta_obj
            .and_then(|o| o.get("sectionTitle"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let semantic_score = meta_obj
            .and_then(|o| o.get("semanticScore"))
            .and_then(|v| v.as_f64());
        let embedded = get_bool(c, "embedded");
        let embedding_model = get_opt_string(c, "embedding_model").filter(|s| !s.is_empty());
        let embedding_dim: Value = match get_opt_i64(c, "embedding_dim") {
            Some(v) => json!(v),
            None => Value::Null,
        };
        let created_at = c
            .try_get::<Option<DateTime<Utc>>, _>("created_at")
            .ok()
            .flatten();
        let mut m = Map::new();
        m.insert("id".into(), json!(c.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default()));
        m.insert("chunkIndex".into(), chunk_index);
        m.insert("sectionTitle".into(), Value::String(section_title));
        if let Some(score) = semantic_score {
            m.insert("semanticScore".into(), num_value(score));
        }
        m.insert("content".into(), Value::String(content.clone()));
        m.insert("charCount".into(), json!(js_len(&content)));
        m.insert("embedded".into(), json!(embedded));
        m.insert("embeddingModel".into(), opt_string_value(embedding_model));
        m.insert("embeddingDim".into(), embedding_dim);
        m.insert("createdAt".into(), opt_iso(created_at));
        chunks.push(Value::Object(m));
        contents_only.push(content);
    }
    let raw_content = match get_opt_string(&row, "raw_content") {
        Some(s) if !s.trim().is_empty() => s,
        _ => contents_only.join("\n\n"),
    };
    let mode_raw = get_string_or(&row, "chunk_mode", "program");
    let chunk_mode = if mode_raw == "none" || mode_raw == "model" {
        mode_raw
    } else {
        "program".to_string()
    };
    let chunk_config = normalize_chunk_config(
        get_opt_json(&row, "chunk_config_json").as_ref(),
        &chunk_mode,
    );
    let embedded_chunks = chunks
        .iter()
        .filter(|c| c.get("embedded").and_then(|v| v.as_bool()) == Some(true))
        .count();
    let site_names: Vec<String> = if ids.is_empty() {
        vec!["全局通用".to_string()]
    } else {
        ids.iter()
            .map(|sid| site_map.get(sid).cloned().unwrap_or_else(|| sid.clone()))
            .collect()
    };
    let source_url = get_opt_string(&row, "source_url").unwrap_or_default();
    let last_indexed_at = row
        .try_get::<Option<DateTime<Utc>>, _>("last_indexed_at")
        .ok()
        .flatten();
    let created_at = row
        .try_get::<Option<DateTime<Utc>>, _>("created_at")
        .ok()
        .flatten();
    let updated_at = row
        .try_get::<Option<DateTime<Utc>>, _>("updated_at")
        .ok()
        .flatten();
    Ok(Json(json!({
        "embeddingConfigured": emb_state.configured,
        "activeEmbeddingModel": emb_state.active_embedding_model,
        "item": {
            "id": row.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
            "title": get_string_or(&row, "title", ""),
            "type": get_string_or(&row, "type", ""),
            "sourceUrl": source_url,
            "siteIds": ids,
            "isGlobal": ids.is_empty(),
            "siteNames": site_names,
            "audience": get_string_or(&row, "audience", ""),
            "syncStatus": get_string_or(&row, "sync_status", ""),
            "chunkMode": chunk_mode,
            "chunkConfig": chunk_config.to_json(),
            "rawContent": raw_content,
            "charCount": js_len(&raw_content),
            "chunkCount": chunks.len(),
            "embeddedChunks": embedded_chunks,
            "embeddingModel": opt_string_value(get_opt_string(&row, "embedding_model").filter(|s| !s.is_empty())),
            "lastIndexedAt": opt_iso(last_indexed_at),
            "createdAt": opt_iso(created_at),
            "updatedAt": opt_iso(updated_at),
        },
        "chunks": chunks,
    })))
}

fn chunk_mode_label(mode: &str) -> &'static str {
    match mode {
        "model" => "模型语义切片",
        "none" => "整篇不切片",
        _ => "程序规则切片",
    }
}

async fn create_source(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let val = parse_json_body(&body)?;
    let d = parse_create_knowledge(&val).map_err(flatten_error)?;
    let site_ids = sanitize_tenant_site_ids(&state, actor.tenant_id.as_str(), &d.site_ids).await?;
    let chunk_mode = d.chunk_mode.clone();
    let chunk_config = normalize_chunk_config(d.chunk_config.as_ref(), &chunk_mode);
    let has_custom_chunks = d
        .custom_chunks
        .as_ref()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let content_trimmed = d.content.as_deref().unwrap_or("").trim().to_string();
    let raw_text = if !content_trimmed.is_empty() {
        sanitize_text(&content_trimmed)
    } else if has_custom_chunks {
        sanitize_text(
            &d.custom_chunks
                .as_ref()
                .unwrap()
                .iter()
                .map(|c| c.content.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    } else {
        let owner = if !site_ids.is_empty() {
            format!("{} 个指定站点", site_ids.len())
        } else {
            "全局通用".to_string()
        };
        sanitize_text(&format!(
            "知识源「{}」已通过 {} 渠道入库，归属{}，可供 Hybrid RAG 检索与引用溯源。",
            d.title, d.typ, owner
        ))
    };
    let mut chunks = build_chunks_for_save(&state, actor.tenant_id.as_str(),
        &raw_text,
        &chunk_mode,
        &chunk_config,
        d.custom_chunks.as_deref(),
        if site_ids.len() == 1 {
            Some(site_ids[0].as_str())
        } else {
            None
        },
    )
    .await?;

    let mut stored_url = d
        .source_url
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_string();
    let now_ms = Utc::now().timestamp_millis();
    let object_key = format!(
        "knowledge/{}-{}.md",
        now_ms,
        js_encode_uri_component(&js_slice(&d.title, 40))
    );
    match put_text_object(&state, &object_key, &raw_text).await {
        Ok(uri) => {
            if stored_url.is_empty() {
                stored_url = uri;
            }
        }
        Err(_) => {
            if stored_url.is_empty() {
                stored_url = format!("local://knowledge/{}", Utc::now().timestamp_millis());
            }
        }
    }

    let site_uuids: Vec<Uuid> = site_ids
        .iter()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    let title_trimmed = d.title.trim().to_string();
    let row = sqlx::query(
        "INSERT INTO knowledge_sources (
           tenant_id, type, title, source_url, raw_content, chunk_mode, chunk_config_json,
           site_ids, audience, sync_status, chunk_count
         ) VALUES ($1::uuid, $2, $3, $4, $5, $6, $7::jsonb, $8::uuid[], $9, 'indexing', $10)
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&d.typ)
    .bind(&title_trimmed)
    .bind(&stored_url)
    .bind(&raw_text)
    .bind(&chunk_mode)
    .bind(chunk_config.to_json().to_string())
    .bind(&site_uuids)
    .bind(&d.audience)
    .bind(chunks.len() as i32)
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let source_id = row
        .try_get::<Uuid, _>("id")
        .map(|u| u.to_string())
        .unwrap_or_default();

    let stats = embed_and_store_chunks(&state, actor.tenant_id.as_str(),
        &source_id,
        &title_trimmed,
        &site_ids,
        &d.audience,
        &mut chunks,
        false,
        Some(ExtraSourceFields {
            raw_content: Some(raw_text.clone()),
            chunk_mode: Some(chunk_mode.clone()),
            chunk_config: Some(chunk_config.to_json()),
            reuse_vectors: true,
        }),
    )
    .await?;
    let summary = format!(
        "新增知识库「{}」（{} · {} 切片，{} 已向量化）",
        title_trimmed,
        chunk_mode_label(&chunk_mode),
        stats.chunks_created,
        stats.embedded_count
    );
    write_audit(
        &state,
        &actor,
        "knowledge.create",
        "knowledge_source",
        Some(&source_id),
        &summary,
        None,
    )
    .await;
    let mut out = Map::new();
    out.insert("item".into(), pg_row_to_json(&row));
    stats.insert_into(&mut out);
    Ok(Json(Value::Object(out)))
}

async fn update_source(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    assert_valid_uuid(&id, "知识库 ID")?;
    let val = parse_json_body(&body)?;
    let d = parse_update_knowledge(&val).map_err(flatten_error)?;
    let existing = sqlx::query(
        "SELECT * FROM knowledge_sources WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?
    .ok_or_else(|| ApiError::NotFound("知识库不存在或已被删除".into()))?;
    let existing_url = get_opt_string(&existing, "source_url").unwrap_or_default();
    let site_ids = sanitize_tenant_site_ids(&state, actor.tenant_id.as_str(), &d.site_ids).await?;
    let chunk_mode = d.chunk_mode.clone();
    let chunk_config = normalize_chunk_config(d.chunk_config.as_ref(), &chunk_mode);
    let has_custom_chunks = d
        .custom_chunks
        .as_ref()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let content_trimmed = d.content.trim().to_string();
    let raw_text = if !content_trimmed.is_empty() {
        sanitize_text(&content_trimmed)
    } else if has_custom_chunks {
        sanitize_text(
            &d.custom_chunks
                .as_ref()
                .unwrap()
                .iter()
                .map(|c| c.content.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
        )
    } else {
        String::new()
    };
    if raw_text.is_empty() {
        return Err(ApiError::BadRequest(
            "知识库正文内容与切片列表不能同时为空".into(),
        ));
    }
    let mut chunks = build_chunks_for_save(&state, actor.tenant_id.as_str(),
        &raw_text,
        &chunk_mode,
        &chunk_config,
        d.custom_chunks.as_deref(),
        if site_ids.len() == 1 {
            Some(site_ids[0].as_str())
        } else {
            None
        },
    )
    .await?;
    let next_source_url = match d.source_url.as_deref() {
        Some(s) => {
            let t = s.trim();
            if !t.is_empty() {
                t.to_string()
            } else {
                existing_url.clone()
            }
        }
        None => existing_url,
    };
    let title_trimmed = d.title.trim().to_string();
    let object_key = format!(
        "knowledge/{}-{}.md",
        id,
        js_encode_uri_component(&js_slice(&title_trimmed, 40))
    );
    let _ = put_text_object(&state, &object_key, &raw_text).await;

    let site_uuids: Vec<Uuid> = site_ids
        .iter()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    let row = sqlx::query(
        "UPDATE knowledge_sources
         SET title = $1,
             type = $2,
             source_url = $3,
             raw_content = $4,
             chunk_mode = $5,
             chunk_config_json = $6::jsonb,
             site_ids = $7::uuid[],
             audience = $8,
             sync_status = 'indexing',
             updated_at = NOW()
         WHERE id = $9::uuid AND tenant_id = $10::uuid
         RETURNING *",
    )
    .bind(&title_trimmed)
    .bind(&d.typ)
    .bind(&next_source_url)
    .bind(&raw_text)
    .bind(&chunk_mode)
    .bind(chunk_config.to_json().to_string())
    .bind(&site_uuids)
    .bind(&d.audience)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let stats = embed_and_store_chunks(&state, actor.tenant_id.as_str(),
        &id,
        &title_trimmed,
        &site_ids,
        &d.audience,
        &mut chunks,
        true,
        Some(ExtraSourceFields {
            raw_content: Some(raw_text.clone()),
            chunk_mode: Some(chunk_mode.clone()),
            chunk_config: Some(chunk_config.to_json()),
            reuse_vectors: true,
        }),
    )
    .await?;
    let summary = format!(
        "更新知识库「{}」（{} · {} 切片，{} 已向量化）",
        title_trimmed,
        chunk_mode_label(&chunk_mode),
        stats.chunks_created,
        stats.embedded_count
    );
    write_audit(
        &state,
        &actor,
        "knowledge.update",
        "knowledge_source",
        Some(&id),
        &summary,
        None,
    )
    .await;
    let mut out = Map::new();
    out.insert("item".into(), pg_row_to_json(&row));
    stats.insert_into(&mut out);
    Ok(Json(Value::Object(out)))
}

async fn upload_source(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let form = collect_multipart(multipart).await?;
    let Some(file) = form.file else {
        return Err(ApiError::BadRequest(
            "请上传文档文件（支持 .md / .txt / .pdf / .docx）".into(),
        ));
    };
    let original_name = decode_latin1_utf8(&file.filename);
    let title = match form.fields.get("title") {
        Some(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => strip_extension(&original_name),
    };
    let audience = match form.fields.get("audience").map(|s| s.as_str()) {
        Some(a) if ["public", "authenticated", "vip"].contains(&a) => a.to_string(),
        _ => "public".to_string(),
    };
    let mut raw_site_ids: Vec<String> = Vec::new();
    if let Some(site_ids_raw) = form.fields.get("siteIds").filter(|s| !s.is_empty()) {
        match serde_json::from_str::<Value>(site_ids_raw) {
            Ok(Value::Array(arr)) => {
                raw_site_ids = arr
                    .into_iter()
                    .filter_map(|x| match x {
                        Value::String(s) if s != "all" => Some(s),
                        _ => None,
                    })
                    .collect();
            }
            Ok(_) => {}
            Err(_) => {
                raw_site_ids = site_ids_raw
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty() && s != "all")
                    .collect();
            }
        }
    }
    let site_ids = sanitize_tenant_site_ids(&state, actor.tenant_id.as_str(), &raw_site_ids).await?;
    let chunk_mode = match form.fields.get("chunkMode").map(|s| s.as_str()) {
        Some(m) if ["none", "program", "model"].contains(&m) => m.to_string(),
        _ => "program".to_string(),
    };
    let parsed_cfg = form
        .fields
        .get("chunkConfig")
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v.is_object());
    let chunk_config = normalize_chunk_config(parsed_cfg.as_ref(), &chunk_mode);
    let ext = file_ext_lower(&original_name);
    let b64 = STANDARD.encode(&file.bytes);
    let parsed = crate::documents::parse_document_bytes(&original_name, &b64).ok();
    let mut raw_text = sanitize_text(parsed.as_deref().unwrap_or(""))
        .trim()
        .to_string();
    if raw_text.is_empty() {
        if PLAIN_TEXT_EXTS.contains(&ext.as_str()) {
            raw_text = sanitize_text(&String::from_utf8_lossy(&file.bytes))
                .trim()
                .to_string();
        } else {
            return Err(ApiError::BadRequest(
                "未能从该文档中提取到有效文本（如需解析 PDF/DOCX，请确认文件非纯扫描图片且 smart-ai-engine 在线）".into(),
            ));
        }
    }
    if raw_text.is_empty() {
        return Err(ApiError::BadRequest(
            "文档解析为空，请确认文件包含可提取的文本内容".into(),
        ));
    }
    let mut chunks = build_chunks_for_save(&state, actor.tenant_id.as_str(),
        &raw_text,
        &chunk_mode,
        &chunk_config,
        None,
        if site_ids.len() == 1 {
            Some(site_ids[0].as_str())
        } else {
            None
        },
    )
    .await?;
    if chunks.is_empty() || chunks[0].content.trim().is_empty() {
        return Err(ApiError::BadRequest(
            "文档切片为空，请确认文件包含有效文本".into(),
        ));
    }
    let key = format!(
        "knowledge/uploads/{}-{}",
        Utc::now().timestamp_millis(),
        js_encode_uri_component(&js_slice(&original_name, 60))
    );
    let stored_url = match put_buffer_object(&state, &key, &file.bytes).await {
        Ok(u) => u,
        Err(_) => format!("local://uploads/{}", original_name),
    };
    let site_uuids: Vec<Uuid> = site_ids
        .iter()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    let row = sqlx::query(
        "INSERT INTO knowledge_sources (
           tenant_id, type, title, source_url, raw_content, chunk_mode, chunk_config_json,
           site_ids, audience, sync_status, chunk_count
         ) VALUES ($1::uuid, 'file', $2, $3, $4, $5, $6::jsonb, $7::uuid[], $8, 'indexing', $9)
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&title)
    .bind(&stored_url)
    .bind(&raw_text)
    .bind(&chunk_mode)
    .bind(chunk_config.to_json().to_string())
    .bind(&site_uuids)
    .bind(&audience)
    .bind(chunks.len() as i32)
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let source_id = row
        .try_get::<Uuid, _>("id")
        .map(|u| u.to_string())
        .unwrap_or_default();
    let stats = embed_and_store_chunks(&state, actor.tenant_id.as_str(),
        &source_id,
        &title,
        &site_ids,
        &audience,
        &mut chunks,
        false,
        Some(ExtraSourceFields {
            raw_content: Some(raw_text.clone()),
            chunk_mode: Some(chunk_mode.clone()),
            chunk_config: Some(chunk_config.to_json()),
            reuse_vectors: true,
        }),
    )
    .await?;
    let summary = format!(
        "上传文档「{}」入库（{} 切片，{} 已向量化）",
        original_name, stats.chunks_created, stats.embedded_count
    );
    write_audit(
        &state,
        &actor,
        "knowledge.upload",
        "knowledge_source",
        Some(&source_id),
        &summary,
        None,
    )
    .await;
    let mut out = Map::new();
    out.insert("item".into(), pg_row_to_json(&row));
    stats.insert_into(&mut out);
    Ok(Json(Value::Object(out)))
}

async fn resync_source(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    assert_valid_uuid(&id, "知识库 ID")?;
    let body_val = parse_json_body(&body)?;
    let reslice = body_val
        .as_object()
        .and_then(|o| o.get("reslice"))
        .map(|v| js_truthy(Some(v)))
        .unwrap_or(false);
    let row = sqlx::query(
        "SELECT * FROM knowledge_sources WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?
    .ok_or_else(|| ApiError::NotFound("Knowledge source not found".into()))?;
    let site_ids: Vec<String> = get_uuid_array(&row, "site_ids")
        .into_iter()
        .map(|u| u.to_string())
        .collect();
    let mode_raw = get_string_or(&row, "chunk_mode", "program");
    let chunk_mode = if mode_raw == "none" || mode_raw == "model" {
        mode_raw
    } else {
        "program".to_string()
    };
    let chunk_config = normalize_chunk_config(
        get_opt_json(&row, "chunk_config_json").as_ref(),
        &chunk_mode,
    );
    let raw_content = get_opt_string(&row, "raw_content")
        .unwrap_or_default()
        .trim()
        .to_string();
    let site_for_emb = if site_ids.len() == 1 {
        Some(site_ids[0].as_str())
    } else {
        None
    };
    let mut chunks: Vec<ChunkDraft> = Vec::new();
    if reslice && !raw_content.is_empty() {
        chunks = build_chunks_for_save(&state, actor.tenant_id.as_str(),
            &raw_content,
            &chunk_mode,
            &chunk_config,
            None,
            site_for_emb,
        )
        .await?;
    } else {
        let chunk_rows = sqlx::query(
            "SELECT content, metadata_json
             FROM knowledge_chunks
             WHERE source_id = $1::uuid
             ORDER BY
               CASE
                 WHEN (metadata_json->>'chunkIndex') ~ '^[0-9]+$'
                 THEN (metadata_json->>'chunkIndex')::int
                 ELSE 999999
               END ASC,
               created_at ASC",
        )
        .bind(&id)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        if !chunk_rows.is_empty() {
            chunks = chunk_rows
                .iter()
                .map(|r| {
                    let meta = get_opt_json(r, "metadata_json").unwrap_or_else(|| json!({}));
                    let content = get_opt_string(r, "content").unwrap_or_default();
                    ChunkDraft {
                        section_title: meta
                            .as_object()
                            .and_then(|o| o.get("sectionTitle"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        semantic_score: meta
                            .as_object()
                            .and_then(|o| o.get("semanticScore"))
                            .and_then(|v| v.as_f64()),
                        content,
                    }
                })
                .collect();
        } else if !raw_content.is_empty() {
            chunks = build_chunks_for_save(&state, actor.tenant_id.as_str(),
                &raw_content,
                &chunk_mode,
                &chunk_config,
                None,
                site_for_emb,
            )
            .await?;
        }
    }
    let title = get_string_or(&row, "title", "");
    let audience = get_string_or(&row, "audience", "public");
    let stats = embed_and_store_chunks(&state, actor.tenant_id.as_str(),
        &id,
        &title,
        &site_ids,
        &audience,
        &mut chunks,
        true,
        Some(ExtraSourceFields {
            raw_content: None,
            chunk_mode: None,
            chunk_config: None,
            reuse_vectors: false,
        }),
    )
    .await?;
    let summary = format!(
        "重建知识源「{}」向量索引（{}/{}）",
        title, stats.embedded_count, stats.chunks_created
    );
    write_audit(
        &state,
        &actor,
        "knowledge.sync",
        "knowledge_source",
        Some(&id),
        &summary,
        None,
    )
    .await;
    let mut out = Map::new();
    out.insert("item".into(), pg_row_to_json(&row));
    stats.insert_into(&mut out);
    Ok(Json(Value::Object(out)))
}

async fn update_source_scope(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    assert_valid_uuid(&id, "知识库 ID")?;
    let mut val = parse_json_body(&body)?;
    if val.is_null() {
        val = json!({});
    }
    let mut errs = ZodErrors::default();
    let (d_site_ids, d_audience) = if let Some(obj) = val.as_object() {
        let site_ids = uuid_array_field(obj, "siteIds", false, None, None, "siteIds", &mut errs);
        let audience = enum_field(
            obj,
            "audience",
            false,
            &["public", "authenticated", "vip"],
            "'public' | 'authenticated' | 'vip'",
            "audience",
            &mut errs,
        );
        (site_ids, audience)
    } else {
        errs.add_form(format!("Expected object, received {}", type_name(&val)));
        (None, None)
    };
    if !errs.ok() {
        return Err(flatten_error(errs));
    }
    let verified_site_ids: Option<Vec<String>> = match d_site_ids {
        Some(list) => Some(sanitize_tenant_site_ids(&state, actor.tenant_id.as_str(), &list).await?),
        None => None,
    };
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let cur = sqlx::query(
        "SELECT * FROM knowledge_sources WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = cur else {
        let _ = tx.rollback().await;
        return Err(ApiError::NotFound("Knowledge source not found".into()));
    };
    let next_site_ids: Vec<Uuid> = match &verified_site_ids {
        Some(list) => list
            .iter()
            .filter_map(|s| Uuid::parse_str(s).ok())
            .collect(),
        None => get_uuid_array(&row, "site_ids"),
    };
    let next_audience = match d_audience {
        Some(a) => a,
        None => get_string_or(&row, "audience", "public"),
    };
    let upd = sqlx::query(
        "UPDATE knowledge_sources
         SET site_ids = $1::uuid[], audience = $2, updated_at = NOW()
         WHERE id = $3::uuid AND tenant_id = $4::uuid
         RETURNING *",
    )
    .bind(&next_site_ids)
    .bind(&next_audience)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    sqlx::query(
        "UPDATE knowledge_chunks
         SET site_ids = $1::uuid[], audience = $2
         WHERE source_id = $3::uuid AND tenant_id = $4::uuid",
    )
    .bind(&next_site_ids)
    .bind(&next_audience)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let row_title = get_string_or(&row, "title", "");
    let scope_label = if next_site_ids.is_empty() {
        "全局通用".to_string()
    } else {
        format!("{} 个站点", next_site_ids.len())
    };
    let summary = format!("调整知识源「{}」归属范围为 {}", row_title, scope_label);
    write_audit(
        &state,
        &actor,
        "knowledge.scope.update",
        "knowledge_source",
        Some(&id),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({ "item": pg_row_to_json(&upd) })))
}

fn long_tz_name(offset_secs: i32) -> String {
    let zone = std::env::var("TZ")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::fs::read_link("/etc/localtime")
                .ok()
                .and_then(|p| p.to_str().map(|s| s.to_string()))
                .and_then(|s| s.split("zoneinfo/").nth(1).map(|z| z.to_string()))
        });
    if let Some(z) = zone {
        match z.trim_start_matches(':') {
            "Asia/Shanghai" | "Asia/Chongqing" | "Asia/Harbin" | "Asia/Urumqi" | "PRC" => {
                return "China Standard Time".into();
            }
            "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT" => {
                return "Coordinated Universal Time".into();
            }
            "Asia/Hong_Kong" => return "Hong Kong Standard Time".into(),
            "Asia/Taipei" => return "Taipei Standard Time".into(),
            "Asia/Tokyo" => return "Japan Standard Time".into(),
            "Asia/Singapore" => return "Singapore Standard Time".into(),
            _ => {}
        }
    }
    match offset_secs {
        0 => "Coordinated Universal Time".into(),
        28800 => "China Standard Time".into(),
        _ => Local::now().format("%Z").to_string(),
    }
}

fn js_date_string(dt: DateTime<Utc>) -> String {
    let local = dt.with_timezone(&Local);
    let wd = match local.weekday() {
        chrono::Weekday::Mon => "Mon",
        chrono::Weekday::Tue => "Tue",
        chrono::Weekday::Wed => "Wed",
        chrono::Weekday::Thu => "Thu",
        chrono::Weekday::Fri => "Fri",
        chrono::Weekday::Sat => "Sat",
        chrono::Weekday::Sun => "Sun",
    };
    let mon = match local.month() {
        1 => "Jan", 2 => "Feb", 3 => "Mar", 4 => "Apr", 5 => "May", 6 => "Jun",
        7 => "Jul", 8 => "Aug", 9 => "Sep", 10 => "Oct", 11 => "Nov", _ => "Dec",
    };
    let off = local.offset().local_minus_utc();
    let sign = if off >= 0 { '+' } else { '-' };
    let abs = off.abs();
    let oh = abs / 3600;
    let om = (abs % 3600) / 60;
    format!(
        "{} {} {:02} {} {:02}:{:02}:{:02} GMT{}{:02}{:02} ({})",
        wd, mon, local.day(), local.year(), local.hour(), local.minute(), local.second(),
        sign, oh, om, long_tz_name(off)
    )
}

fn map_job_row(row: &PgRow) -> Value {
    let payload = match get_opt_json(row, "payload_json") {
        Some(v) if !v.is_null() => v,
        _ => json!({}),
    };
    let result = match get_opt_json(row, "result_json") {
        Some(v) if !v.is_null() => v,
        _ => json!({}),
    };
    let error_message = get_opt_string(row, "error_message").filter(|s| !s.is_empty());
    let created_by = get_opt_string(row, "created_by").filter(|s| !s.is_empty());
    let started_at = row
        .try_get::<Option<DateTime<Utc>>, _>("started_at")
        .ok()
        .flatten();
    let finished_at = row
        .try_get::<Option<DateTime<Utc>>, _>("finished_at")
        .ok()
        .flatten();
    let created_at = row
        .try_get::<Option<DateTime<Utc>>, _>("created_at")
        .ok()
        .flatten();
    json!({
        "id": row.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
        "type": get_opt_string(row, "type"),
        "status": get_opt_string(row, "status"),
        "progressPct": get_i64(row, "progress_pct"),
        "totalItems": get_i64(row, "total_items"),
        "processedItems": get_i64(row, "processed_items"),
        "payload": payload,
        "result": result,
        "errorMessage": opt_string_value(error_message),
        "createdBy": opt_string_value(created_by),
        "startedAt": started_at.map(|d| Value::String(js_date_string(d))).unwrap_or(Value::Null),
        "finishedAt": finished_at.map(|d| Value::String(js_date_string(d))).unwrap_or(Value::Null),
        "createdAt": created_at.map(|d| Value::String(js_date_string(d))).unwrap_or(Value::String("null".into())),
    })
}

async fn reindex_all(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let val = parse_json_body(&body)?;
    let obj = val.as_object();
    let source_id = obj
        .and_then(|o| o.get("sourceId"))
        .filter(|v| js_truthy(Some(v)))
        .map(|v| js_string(Some(v)));
    if let Some(sid) = &source_id {
        assert_valid_uuid(sid, "sourceId")?;
    }
    let site_id = obj
        .and_then(|o| o.get("siteId"))
        .and_then(|v| v.as_str())
        .filter(|s| *s != "all" && is_uuid(s))
        .map(|s| s.to_string());
    let payload = json!({
        "sourceId": source_id.clone().unwrap_or_else(|| "all".to_string()),
        "siteId": site_id.clone().unwrap_or_else(|| "all".to_string()),
    });
    let created_by = if actor.actor_label.is_empty() {
        "system".to_string()
    } else {
        actor.actor_label.clone()
    };
    let mut payload_with_tenant = payload.clone();
    if let Some(o) = payload_with_tenant.as_object_mut() {
        o.insert("tenantId".into(), json!(actor.tenant_id));
    }
    let job_row = sqlx::query(
        "INSERT INTO async_jobs (tenant_id, type, status, progress_pct, payload_json, created_by)
         VALUES ($1::uuid, $2, 'queued', 0, $3::jsonb, $4)
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind("kb_reindex")
    .bind(payload_with_tenant.to_string())
    .bind(&created_by)
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let job_id = job_row
        .try_get::<Uuid, _>("id")
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let job_view = map_job_row(&job_row);

    let summary = format!(
        "触发知识库向量重建任务（范围：{}）",
        source_id.as_deref().unwrap_or("全库")
    );
    write_audit(
        &state,
        &actor,
        "knowledge.reindex",
        "async_job",
        Some(&job_id.to_string()),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({ "job": job_view })))
}


/// Worker executor for `kb_reindex` jobs.
pub(crate) async fn execute_kb_reindex_job(
    state: &Arc<AppState>,
    job_id: Uuid,
    payload: &Value,
) -> Result<Value, String> {
    let tenant_id_owned = payload.get("tenantId").and_then(|v| v.as_str()).map(|s| s.to_string()).unwrap_or_else(|| crate::tenant::platform_tenant_id().to_string());
    let tenant_id = tenant_id_owned.as_str();
    if let Err(err) = crate::billing::assert_ai_features_available(&state.db, tenant_id).await {
        return Err(format!("{err}"));
    }
    let source_task = payload
        .get("sourceId")
        .and_then(|v| v.as_str())
        .filter(|s| *s != "all" && !s.is_empty())
        .map(|s| s.to_string());
    let site_task = payload
        .get("siteId")
        .and_then(|v| v.as_str())
        .filter(|s| *s != "all" && is_uuid(s))
        .map(|s| s.to_string());
    let pool = state.db.clone();

    let mut sql = "SELECT id, title, site_ids, audience FROM knowledge_sources WHERE tenant_id = $1::uuid".to_string();
    let filter_uuid: Option<Uuid> = if let Some(sid) = &source_task {
        let u = Uuid::parse_str(sid).map_err(|e| e.to_string())?;
        sql.push_str(" AND id = $2::uuid");
        Some(u)
    } else if let Some(sid) = &site_task {
        let u = Uuid::parse_str(sid).map_err(|e| e.to_string())?;
        sql.push_str(" AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)");
        Some(u)
    } else {
        None
    };
    let mut q = sqlx::query(&sql).bind(tenant_id);
    if let Some(u) = filter_uuid {
        q = q.bind(u);
    }
    let sources = q.fetch_all(&pool).await.map_err(|e| e.to_string())?;
    let total = sources.len() as i64;
    let mut processed: i64 = 0;
    let mut total_embedded: i64 = 0;
    let mut last_model: Option<String> = None;

    for s in &sources {
        let sid: Uuid = s.try_get("id").map_err(|e| e.to_string())?;
        let title: String = s.try_get("title").unwrap_or_default();
        let site_ids_u: Vec<Uuid> = s.try_get("site_ids").unwrap_or_default();
        let site_ids: Vec<String> = site_ids_u.iter().map(|u| u.to_string()).collect();
        let audience: String = s
            .try_get::<Option<String>, _>("audience")
            .ok()
            .flatten()
            .unwrap_or_else(|| "public".to_string());
        let chunk_rows = sqlx::query(
            "SELECT content, metadata_json
             FROM knowledge_chunks
             WHERE source_id = $1::uuid
             ORDER BY
               CASE
                 WHEN (metadata_json->>'chunkIndex') ~ '^[0-9]+$'
                 THEN (metadata_json->>'chunkIndex')::int
                 ELSE 999999
               END ASC,
               created_at ASC",
        )
        .bind(sid)
        .fetch_all(&pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut drafts: Vec<ChunkDraft> = chunk_rows
            .iter()
            .map(|c| {
                let meta = get_opt_json(c, "metadata_json").unwrap_or_else(|| json!({}));
                ChunkDraft {
                    content: get_opt_string(c, "content").unwrap_or_default(),
                    section_title: meta
                        .as_object()
                        .and_then(|o| o.get("sectionTitle"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    semantic_score: meta
                        .as_object()
                        .and_then(|o| o.get("semanticScore"))
                        .and_then(|v| v.as_f64()),
                }
            })
            .collect();
        if !drafts.is_empty() {
            let st = embed_and_store_chunks(state.as_ref(), tenant_id,
                &sid.to_string(),
                &title,
                &site_ids,
                &audience,
                &mut drafts,
                true,
                Some(ExtraSourceFields {
                    raw_content: None,
                    chunk_mode: None,
                    chunk_config: None,
                    reuse_vectors: false,
                }),
            )
            .await
            .map_err(|e| e.to_string())?;
            total_embedded += st.embedded_count as i64;
            if let Some(m) = st.embedding_model.filter(|m| !m.is_empty()) {
                last_model = Some(m);
            }
        }
        processed += 1;
        crate::jobs_queue::set_job_progress(&pool, job_id, tenant_id, "kb_reindex", processed, total)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(json!({
        "sourcesProcessed": processed,
        "chunksEmbedded": total_embedded,
        "embeddingModel": last_model,
    }))
}

async fn batch_delete_sources(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    let val = parse_json_body(&body)?;
    let raw_ids = parse_batch_delete(&val).map_err(flatten_error)?;
    let mut seen = HashSet::new();
    let mut ids: Vec<Uuid> = Vec::new();
    for s in raw_ids {
        let key = s.to_lowercase();
        if seen.insert(key) {
            if let Ok(u) = Uuid::parse_str(&s) {
                ids.push(u);
            }
        }
    }
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let cnt_row = sqlx::query(
        "SELECT COUNT(*)::int AS cnt FROM knowledge_chunks WHERE tenant_id = $1::uuid AND source_id = ANY($2::uuid[])",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&ids)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let deleted_chunks = get_i64(&cnt_row, "cnt");
    let del_rows = sqlx::query(
        "DELETE FROM knowledge_sources
         WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[])
         RETURNING id, title",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let mut deleted_ids: Vec<String> = Vec::new();
    let mut deleted_titles: Vec<String> = Vec::new();
    for r in &del_rows {
        deleted_ids.push(
            r.try_get::<Uuid, _>("id")
                .map(|u| u.to_string())
                .unwrap_or_default(),
        );
        deleted_titles.push(get_string_or(r, "title", ""));
    }
    if !deleted_ids.is_empty() {
        let deleted_uuids: Vec<Uuid> = deleted_ids
            .iter()
            .filter_map(|s| Uuid::parse_str(s).ok())
            .collect();
        sqlx::query(
            "UPDATE faq_documents
             SET source_kb_ids = ARRAY(
               SELECT unnest(source_kb_ids)
               EXCEPT
               SELECT unnest($2::uuid[])
             )
             WHERE tenant_id = $1::uuid AND source_kb_ids && $2::uuid[]",
        )
        .bind(actor.tenant_id.as_str())
        .bind(&deleted_uuids)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !deleted_ids.is_empty() {
        let sample_titles = deleted_titles
            .iter()
            .take(3)
            .map(|t| format!("「{}」", t))
            .collect::<Vec<_>>()
            .join("、");
        let more = if deleted_ids.len() > 3 { " 等" } else { "" };
        let summary = format!(
            "批量删除 {} 个知识库（{}{}，共移除 {} 个切片）",
            deleted_ids.len(),
            sample_titles,
            more,
            deleted_chunks
        );
        let meta = json!({
            "deletedIds": deleted_ids,
            "deletedChunks": deleted_chunks,
        });
        write_audit(
            &state,
            &actor,
            "knowledge.batch_delete",
            "knowledge_source",
            Some(&deleted_ids[0]),
            &summary,
            Some(&meta),
        )
        .await;
    }
    Ok(Json(json!({
        "deleted": true,
        "deletedCount": deleted_ids.len(),
        "deletedChunks": deleted_chunks,
        "ids": deleted_ids,
    })))
}

async fn delete_source(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    assert_valid_uuid(&id, "知识库 ID")?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let cnt_row = sqlx::query(
        "SELECT COUNT(*)::int AS cnt FROM knowledge_chunks WHERE tenant_id = $1::uuid AND source_id = $2::uuid",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let deleted_chunks = get_i64(&cnt_row, "cnt");
    let del_row = sqlx::query(
        "DELETE FROM knowledge_sources WHERE id = $1::uuid AND tenant_id = $2::uuid RETURNING id, title",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(del_row) = del_row else {
        let _ = tx.rollback().await;
        return Err(ApiError::NotFound("知识库不存在或已被删除".into()));
    };
    let title = get_string_or(&del_row, "title", "");
    let id_uuid = Uuid::parse_str(&id).map_err(|e| ApiError::Internal(e.to_string()))?;
    sqlx::query(
        "UPDATE faq_documents
         SET source_kb_ids = array_remove(source_kb_ids, $2::uuid)
         WHERE tenant_id = $1::uuid AND $2::uuid = ANY(source_kb_ids)",
    )
    .bind(actor.tenant_id.as_str())
    .bind(id_uuid)
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let summary = format!(
        "删除知识库「{}」（同步移除 {} 个切片）",
        title, deleted_chunks
    );
    write_audit(
        &state,
        &actor,
        "knowledge.delete",
        "knowledge_source",
        Some(&id),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({
        "deleted": true,
        "id": id,
        "title": title,
        "deletedChunks": deleted_chunks,
    })))
}

// ---------------------------------------------------------------------------
// Prompt schemas
// ---------------------------------------------------------------------------

fn supported_prompt_variables() -> Value {
    json!([
        { "key": "siteName", "token": "{{siteName}}", "label": "当前站点名称", "example": "智云科技官网" },
        { "key": "personaName", "token": "{{personaName}}", "label": "AI 顾问称呼", "example": "陈顾问" },
        { "key": "personaTitle", "token": "{{personaTitle}}", "label": "AI 专业头衔", "example": "企业解决方案专家" },
        { "key": "personaTone", "token": "{{personaTone}}", "label": "人设说话风格", "example": "专业亲切、自然像真人" },
        { "key": "valueHook", "token": "{{valueHook}}", "label": "留电核心利益钩子", "example": "免费 1 对 1 方案诊断" },
        { "key": "slaText", "token": "{{slaText}}", "label": "专家回电时效承诺", "example": "10 分钟内专属专家回电" },
        { "key": "hotline", "token": "{{hotline}}", "label": "站点官方热线", "example": "400-800-8820" },
        { "key": "currentUrl", "token": "{{currentUrl}}", "label": "访客当前浏览页面", "example": "https://example.com/pricing" }
    ])
}

fn parse_variables_schema(
    obj: &Map<String, Value>,
    field: &str,
    root: &str,
    errs: &mut ZodErrors,
) -> Option<Value> {
    let Some(v) = obj.get(field) else {
        return None;
    };
    let Some(m) = v.as_object() else {
        errs.add_field(root, format!("Expected object, received {}", type_name(v)));
        return None;
    };
    let mut out = Map::new();
    if let Some(b) = opt_bool_field(m, "phoneGuideEnabled", root, errs) {
        out.insert("phoneGuideEnabled".into(), json!(b));
    }
    if let Some(v) = m.get("phoneGuideLevel") {
        match check_enum_value(
            v,
            &["gentle", "balanced", "proactive"],
            "'gentle' | 'balanced' | 'proactive'",
        ) {
            Ok(s) => {
                out.insert("phoneGuideLevel".into(), Value::String(s));
            }
            Err(e) => errs.add_field(root, e),
        }
    }
    if let Some(v) = m.get("leadTriggerTiming") {
        match check_enum_value(
            v,
            &["inherit", "first_turn", "after_answer", "intent_or_turn2"],
            "'inherit' | 'first_turn' | 'after_answer' | 'intent_or_turn2'",
        ) {
            Ok(s) => {
                out.insert("leadTriggerTiming".into(), Value::String(s));
            }
            Err(e) => errs.add_field(root, e),
        }
    }
    if let Some(v) = m.get("maxReplyChars") {
        match number_messages(v, true, Some(80.0), Some(1500.0)) {
            Ok(f) => {
                out.insert("maxReplyChars".into(), js_num_value(f));
            }
            Err(ms) => {
                for msg in ms {
                    errs.add_field(root, msg);
                }
            }
        }
    }
    if let Some(v) = m.get("objectionHandling") {
        match check_string_value(v, None, Some(1500)) {
            Ok(s) => {
                out.insert("objectionHandling".into(), Value::String(s));
            }
            Err(e) => errs.add_field(root, e),
        }
    }
    if let Some(v) = m.get("valueHookOverride") {
        match check_string_value(v, None, Some(200)) {
            Ok(s) => {
                out.insert("valueHookOverride".into(), Value::String(s));
            }
            Err(e) => errs.add_field(root, e),
        }
    }
    if let Some(v) = m.get("slaTextOverride") {
        match check_string_value(v, None, Some(120)) {
            Ok(s) => {
                out.insert("slaTextOverride".into(), Value::String(s));
            }
            Err(e) => errs.add_field(root, e),
        }
    }
    if let Some(v) = m.get("temperature") {
        if v.is_null() {
            out.insert("temperature".into(), Value::Null);
        } else {
            match number_messages(v, false, Some(0.0), Some(1.5)) {
                Ok(f) => {
                    out.insert("temperature".into(), js_num_value(f));
                }
                Err(ms) => {
                    for msg in ms {
                        errs.add_field(root, msg);
                    }
                }
            }
        }
    }
    Some(Value::Object(out))
}

struct CreatePromptInput {
    name: String,
    slug: Option<String>,
    category: String,
    description: String,
    site_ids: Vec<String>,
    is_default: bool,
    enabled: bool,
    role_prompt: String,
    knowledge_prompt: String,
    lead_guide_prompt: String,
    guardrail_prompt: String,
    output_style_prompt: String,
    variables: Option<Value>,
    change_note: String,
}

fn parse_create_prompt(v: &Value) -> Result<CreatePromptInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = v.as_object() else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let name = opt_string_field(obj, "name", true, Some(1), Some(120), "name", &mut errs)
        .unwrap_or_default();
    let slug = opt_string_field(obj, "slug", false, None, Some(80), "slug", &mut errs);
    let category = enum_with_default(
        obj,
        "category",
        &["hybrid", "marketing", "service", "custom"],
        "'hybrid' | 'marketing' | 'service' | 'custom'",
        "hybrid",
        &mut errs,
    );
    let description = string_with_default(obj, "description", None, Some(500), "", &mut errs);
    let site_ids = uuid_array_field(obj, "siteIds", false, None, None, "siteIds", &mut errs)
        .unwrap_or_default();
    let is_default = bool_with_default(obj, "isDefault", false, &mut errs);
    let enabled = bool_with_default(obj, "enabled", true, &mut errs);
    let role_prompt =
        string_with_default(obj, "rolePrompt", None, Some(6000), "", &mut errs);
    let knowledge_prompt =
        string_with_default(obj, "knowledgePrompt", None, Some(6000), "", &mut errs);
    let lead_guide_prompt =
        string_with_default(obj, "leadGuidePrompt", None, Some(6000), "", &mut errs);
    let guardrail_prompt =
        string_with_default(obj, "guardrailPrompt", None, Some(6000), "", &mut errs);
    let output_style_prompt =
        string_with_default(obj, "outputStylePrompt", None, Some(4000), "", &mut errs);
    let variables = parse_variables_schema(obj, "variables", "variables", &mut errs);
    let change_note = string_with_default(
        obj,
        "changeNote",
        None,
        Some(200),
        "新建提示词模板",
        &mut errs,
    );
    if !errs.ok() {
        return Err(errs);
    }
    Ok(CreatePromptInput {
        name,
        slug,
        category,
        description,
        site_ids,
        is_default,
        enabled,
        role_prompt,
        knowledge_prompt,
        lead_guide_prompt,
        guardrail_prompt,
        output_style_prompt,
        variables,
        change_note,
    })
}

struct UpdatePromptInput {
    name: Option<String>,
    category: Option<String>,
    description: Option<String>,
    site_ids: Option<Vec<String>>,
    is_default: Option<bool>,
    enabled: Option<bool>,
    role_prompt: Option<String>,
    knowledge_prompt: Option<String>,
    lead_guide_prompt: Option<String>,
    guardrail_prompt: Option<String>,
    output_style_prompt: Option<String>,
    variables: Option<Value>,
    change_note: Option<String>,
}

fn parse_update_prompt(v: &Value) -> Result<UpdatePromptInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = v.as_object() else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let name = opt_string_field(obj, "name", false, Some(1), Some(120), "name", &mut errs);
    let category = enum_field(
        obj,
        "category",
        false,
        &["hybrid", "marketing", "service", "custom"],
        "'hybrid' | 'marketing' | 'service' | 'custom'",
        "category",
        &mut errs,
    );
    let description = opt_string_field(obj, "description", false, None, Some(500), "description", &mut errs);
    let site_ids = match obj.get("siteIds") {
        None => None,
        Some(_) => uuid_array_field(obj, "siteIds", false, None, None, "siteIds", &mut errs),
    };
    let is_default = opt_bool_field(obj, "isDefault", "isDefault", &mut errs);
    let enabled = opt_bool_field(obj, "enabled", "enabled", &mut errs);
    let role_prompt =
        opt_string_field(obj, "rolePrompt", false, None, Some(6000), "rolePrompt", &mut errs);
    let knowledge_prompt = opt_string_field(
        obj,
        "knowledgePrompt",
        false,
        None,
        Some(6000),
        "knowledgePrompt",
        &mut errs,
    );
    let lead_guide_prompt = opt_string_field(
        obj,
        "leadGuidePrompt",
        false,
        None,
        Some(6000),
        "leadGuidePrompt",
        &mut errs,
    );
    let guardrail_prompt = opt_string_field(
        obj,
        "guardrailPrompt",
        false,
        None,
        Some(6000),
        "guardrailPrompt",
        &mut errs,
    );
    let output_style_prompt = opt_string_field(
        obj,
        "outputStylePrompt",
        false,
        None,
        Some(4000),
        "outputStylePrompt",
        &mut errs,
    );
    let variables = parse_variables_schema(obj, "variables", "variables", &mut errs);
    let change_note =
        opt_string_field(obj, "changeNote", false, None, Some(200), "changeNote", &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(UpdatePromptInput {
        name,
        category,
        description,
        site_ids,
        is_default,
        enabled,
        role_prompt,
        knowledge_prompt,
        lead_guide_prompt,
        guardrail_prompt,
        output_style_prompt,
        variables,
        change_note,
    })
}

#[derive(Clone)]
struct HistoryItem {
    sender: String,
    content: String,
}

#[derive(Default)]
struct DraftInput {
    name: Option<String>,
    category: Option<String>,
    role_prompt: Option<String>,
    knowledge_prompt: Option<String>,
    lead_guide_prompt: Option<String>,
    guardrail_prompt: Option<String>,
    output_style_prompt: Option<String>,
    variables: Option<Value>,
}

struct PreviewInput {
    prompt_id: Option<String>,
    site_id: Option<String>,
    message: String,
    chat_mode: Option<String>,
    lead_captured: bool,
    turn_count: i64,
    current_url: Option<String>,
    dry_run_only: bool,
    history: Vec<HistoryItem>,
    draft: Option<DraftInput>,
}

fn parse_history_schema(
    obj: &Map<String, Value>,
    errs: &mut ZodErrors,
) -> Vec<HistoryItem> {
    let Some(v) = obj.get("history") else {
        return Vec::new();
    };
    let Value::Array(items) = v else {
        errs.add_field(
            "history",
            format!("Expected array, received {}", type_name(v)),
        );
        return Vec::new();
    };
    if items.len() > 12 {
        errs.add_field("history", "Array must contain at most 12 element(s)");
    }
    let mut out = Vec::new();
    for item in items {
        let Some(m) = item.as_object() else {
            errs.add_field(
                "history",
                format!("Expected object, received {}", type_name(item)),
            );
            continue;
        };
        let sender = match m.get("sender") {
            None => {
                errs.add_field("history", "Required");
                String::new()
            }
            Some(v) => match check_enum_value(
                v,
                &["visitor", "ai", "agent"],
                "'visitor' | 'ai' | 'agent'",
            ) {
                Ok(s) => s,
                Err(e) => {
                    errs.add_field("history", e);
                    String::new()
                }
            },
        };
        let content = match m.get("content") {
            None => {
                errs.add_field("history", "Required");
                String::new()
            }
            Some(v) => match check_string_value(v, None, Some(2000)) {
                Ok(s) => s,
                Err(e) => {
                    errs.add_field("history", e);
                    String::new()
                }
            },
        };
        out.push(HistoryItem { sender, content });
    }
    out
}

fn parse_draft_schema(
    obj: &Map<String, Value>,
    errs: &mut ZodErrors,
) -> Option<DraftInput> {
    let v = obj.get("draft")?;
    let Some(m) = v.as_object() else {
        errs.add_field("draft", format!("Expected object, received {}", type_name(v)));
        return None;
    };
    let mut d = DraftInput::default();
    d.name = opt_string_field(m, "name", false, None, Some(120), "draft", errs);
    if let Some(cv) = m.get("category") {
        match check_enum_value(
            cv,
            &["hybrid", "marketing", "service", "custom"],
            "'hybrid' | 'marketing' | 'service' | 'custom'",
        ) {
            Ok(s) => d.category = Some(s),
            Err(e) => errs.add_field("draft", e),
        }
    }
    d.role_prompt = opt_string_field(m, "rolePrompt", false, None, Some(6000), "draft", errs);
    d.knowledge_prompt =
        opt_string_field(m, "knowledgePrompt", false, None, Some(6000), "draft", errs);
    d.lead_guide_prompt =
        opt_string_field(m, "leadGuidePrompt", false, None, Some(6000), "draft", errs);
    d.guardrail_prompt =
        opt_string_field(m, "guardrailPrompt", false, None, Some(6000), "draft", errs);
    d.output_style_prompt =
        opt_string_field(m, "outputStylePrompt", false, None, Some(4000), "draft", errs);
    d.variables = parse_variables_schema(m, "variables", "draft", errs);
    Some(d)
}

fn parse_preview_input(v: &Value) -> Result<PreviewInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = v.as_object() else {
        errs.add_form(format!("Expected object, received {}", type_name(v)));
        return Err(errs);
    };
    let prompt_id = opt_uuid_field(obj, "promptId", false, "promptId", &mut errs);
    let site_id = opt_uuid_field(obj, "siteId", false, "siteId", &mut errs);
    let message =
        opt_string_field(obj, "message", true, Some(1), Some(2000), "message", &mut errs)
            .unwrap_or_default();
    let chat_mode = enum_field(
        obj,
        "chatMode",
        false,
        &["service", "marketing", "hybrid"],
        "'service' | 'marketing' | 'hybrid'",
        "chatMode",
        &mut errs,
    );
    let lead_captured = bool_with_default(obj, "leadCaptured", false, &mut errs);
    let turn_count = number_with_default(
        obj,
        "turnCount",
        true,
        Some(1.0),
        Some(50.0),
        1.0,
        &mut errs,
    ) as i64;
    let current_url =
        opt_string_field(obj, "currentUrl", false, None, Some(500), "currentUrl", &mut errs);
    let dry_run_only = bool_with_default(obj, "dryRunOnly", false, &mut errs);
    let history = parse_history_schema(obj, &mut errs);
    let draft = parse_draft_schema(obj, &mut errs);
    if !errs.ok() {
        return Err(errs);
    }
    Ok(PreviewInput {
        prompt_id,
        site_id,
        message,
        chat_mode,
        lead_captured,
        turn_count,
        current_url,
        dry_run_only,
        history,
        draft,
    })
}

// ---------------------------------------------------------------------------
// Prompt service helpers
// ---------------------------------------------------------------------------

async fn load_site_maps(
    pool: &PgPool,
    tenant_id: &str,
) -> Result<
    (
        HashMap<String, String>,
        HashMap<String, Vec<(String, String)>>,
    ),
    ApiError,
> {
    let rows = sqlx::query(
        "SELECT id, name, theme_json, prompt_id FROM sites WHERE tenant_id = $1::uuid ORDER BY created_at ASC",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let mut site_name_map: HashMap<String, String> = HashMap::new();
    let mut bound: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for s in &rows {
        let id = s
            .try_get::<Uuid, _>("id")
            .map(|u| u.to_string())
            .unwrap_or_default();
        let name = get_string_or(s, "name", "");
        let theme = get_opt_json(s, "theme_json").unwrap_or_else(|| json!({}));
        let label = match theme.as_object().and_then(|o| o.get("shortName")) {
            Some(v) if js_truthy(Some(v)) => js_string(Some(v)),
            _ => name.clone(),
        };
        site_name_map.insert(id.clone(), label);
        if let Some(pid) = s.try_get::<Option<Uuid>, _>("prompt_id").ok().flatten() {
            bound
                .entry(pid.to_string())
                .or_default()
                .push((id, name));
        }
    }
    Ok((site_name_map, bound))
}

fn format_prompt_row(
    row: &PgRow,
    site_name_map: &HashMap<String, String>,
    bound_sites_by_prompt: &HashMap<String, Vec<(String, String)>>,
) -> Value {
    let id = row
        .try_get::<Uuid, _>("id")
        .map(|u| u.to_string())
        .unwrap_or_default();
    let category_raw = get_opt_string(row, "category");
    let category = normalize_prompt_category(
        category_raw
            .as_ref()
            .map(|s| Value::String(s.clone()))
            .as_ref(),
    );
    let site_ids: Vec<String> = get_uuid_array(row, "site_ids")
        .into_iter()
        .map(|u| u.to_string())
        .collect();
    let bound_sites = bound_sites_by_prompt
        .get(&id)
        .cloned()
        .unwrap_or_default();
    let site_names: Vec<String> = if site_ids.is_empty() {
        vec!["全局通用".to_string()]
    } else {
        site_ids
            .iter()
            .map(|sid| site_name_map.get(sid).cloned().unwrap_or_else(|| sid.clone()))
            .collect()
    };
    let bound_ids: Vec<String> = bound_sites.iter().map(|(sid, _)| sid.clone()).collect();
    let bound_names: Vec<String> = bound_sites.iter().map(|(_, n)| n.clone()).collect();
    let variables_json = get_opt_json(row, "variables_json");
    let variables = normalize_prompt_variables(variables_json.as_ref(), &category);
    let variables_val = serde_json::to_value(&variables).unwrap_or_else(|_| json!({}));
    let created_at = row
        .try_get::<Option<DateTime<Utc>>, _>("created_at")
        .ok()
        .flatten();
    let updated_at = row
        .try_get::<Option<DateTime<Utc>>, _>("updated_at")
        .ok()
        .flatten();
    let updated_by = get_opt_string(row, "updated_by")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "system".to_string());
    json!({
        "id": id,
        "name": get_string_or(row, "name", ""),
        "slug": get_string_or(row, "slug", ""),
        "category": category,
        "description": get_string_or(row, "description", ""),
        "siteIds": site_ids,
        "isGlobal": site_ids.is_empty(),
        "siteNames": site_names,
        "boundSiteIds": bound_ids,
        "boundSiteNames": bound_names,
        "isDefault": get_bool(row, "is_default"),
        "isBuiltin": get_bool(row, "is_builtin"),
        "enabled": get_bool(row, "enabled"),
        "version": get_opt_i64(row, "version").unwrap_or(1),
        "rolePrompt": get_string_or(row, "role_prompt", ""),
        "knowledgePrompt": get_string_or(row, "knowledge_prompt", ""),
        "leadGuidePrompt": get_string_or(row, "lead_guide_prompt", ""),
        "guardrailPrompt": get_string_or(row, "guardrail_prompt", ""),
        "outputStylePrompt": get_string_or(row, "output_style_prompt", ""),
        "variables": variables_val,
        "updatedBy": updated_by,
        "createdAt": created_at.map(iso_utc).unwrap_or_else(|| iso_utc(Utc::now())),
        "updatedAt": updated_at.map(iso_utc).unwrap_or_else(|| iso_utc(Utc::now())),
    })
}

fn slugify(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut base = String::new();
    let mut pending_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if pending_dash && !base.is_empty() {
                base.push('-');
            }
            pending_dash = false;
            base.push(ch);
        } else {
            pending_dash = true;
        }
    }
    let base = js_slice(&base, 36);
    let mut rb = [0u8; 3];
    use rand::RngCore;
    rand::thread_rng().fill_bytes(&mut rb);
    let rand = hex::encode(rb);
    if base.is_empty() {
        format!("prompt-{rand}")
    } else {
        format!("{base}-{rand}")
    }
}

async fn resolve_runtime_readiness(
    pool: &PgPool,
    tenant_id: &str,
    site_id: Option<Uuid>,
) -> Result<Value, ApiError> {
    let provider_rows = sqlx::query(
        "SELECT id, name, provider_type, base_url, api_key_enc, models_json, enabled, health_status
         FROM ai_providers
         WHERE tenant_id = $1::uuid
         ORDER BY CASE WHEN health_status = 'healthy' THEN 0 ELSE 1 END, created_at ASC",
    )
    .bind(crate::tenant::platform_tenant_id())
    .fetch_all(pool)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let route_rows = if let Some(sid) = site_id {
        sqlx::query(
            "SELECT scene, site_id, primary_provider_id, primary_model, fallback_provider_id, fallback_model, enabled
             FROM ai_scene_routes
             WHERE tenant_id = $1::uuid AND scene = 'chat_reply'
               AND (site_id IS NULL OR site_id = $2::uuid)
             ORDER BY site_id NULLS LAST",
        )
        .bind(crate::tenant::platform_tenant_id())
        .bind(sid)
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
    } else {
        sqlx::query(
            "SELECT scene, site_id, primary_provider_id, primary_model, fallback_provider_id, fallback_model, enabled
             FROM ai_scene_routes
             WHERE tenant_id = $1::uuid AND scene = 'chat_reply'
               AND site_id IS NULL
             ORDER BY site_id NULLS LAST",
        )
        .bind(crate::tenant::platform_tenant_id())
        .fetch_all(pool)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
    };

    let kb_count: i64 = if let Some(sid) = site_id {
        let row = sqlx::query(
            "SELECT COUNT(*)::int AS cnt FROM knowledge_sources
             WHERE tenant_id = $1::uuid AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)",
        )
        .bind(tenant_id)
        .bind(sid)
        .fetch_one(pool)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        get_i64(&row, "cnt")
    } else {
        let row = sqlx::query(
            "SELECT COUNT(*)::int AS cnt FROM knowledge_sources WHERE tenant_id = $1::uuid",
        )
        .bind(tenant_id)
        .fetch_one(pool)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        get_i64(&row, "cnt")
    };

    let faq_count: i64 = if let Some(sid) = site_id {
        let row = sqlx::query(
            "SELECT COUNT(*)::int AS cnt FROM faq_documents
             WHERE tenant_id = $1::uuid AND status = 'published' AND (site_id = $2::uuid OR site_id IS NULL)",
        )
        .bind(tenant_id)
        .bind(sid)
        .fetch_one(pool)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        get_i64(&row, "cnt")
    } else {
        let row = sqlx::query(
            "SELECT COUNT(*)::int AS cnt FROM faq_documents WHERE tenant_id = $1::uuid AND status = 'published'",
        )
        .bind(tenant_id)
        .fetch_one(pool)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        get_i64(&row, "cnt")
    };

    #[derive(Clone)]
    struct P {
        id: String,
        name: String,
        provider_type: String,
        base_url: String,
        api_key_enc: String,
        models: Vec<Value>,
        enabled: bool,
    }
    let mut all: Vec<P> = Vec::new();
    for r in &provider_rows {
        all.push(P {
            id: r
                .try_get::<Uuid, _>("id")
                .map(|u| u.to_string())
                .unwrap_or_default(),
            name: get_string_or(r, "name", ""),
            provider_type: get_opt_string(r, "provider_type").unwrap_or_default(),
            base_url: get_opt_string(r, "base_url").unwrap_or_default(),
            api_key_enc: get_opt_string(r, "api_key_enc").unwrap_or_default(),
            models: match get_opt_json(r, "models_json") {
                Some(Value::Array(a)) => a,
                _ => Vec::new(),
            },
            enabled: get_bool(r, "enabled"),
        });
    }
    let is_callable = |p: &P| -> bool {
        if !p.enabled || p.base_url.trim().is_empty() {
            return false;
        }
        let ptype = if p.provider_type.is_empty() {
            "openai_compatible"
        } else {
            p.provider_type.as_str()
        };
        if (ptype == "anthropic" || ptype == "gemini") && p.api_key_enc.trim().is_empty() {
            return false;
        }
        true
    };
    let enabled_providers: Vec<&P> = all.iter().filter(|p| p.enabled).collect();
    let callable_providers: Vec<&P> = all
        .iter()
        .filter(|p| p.enabled && is_callable(p))
        .collect();
    let provider_map: HashMap<String, &P> = callable_providers
        .iter()
        .map(|p| (p.id.clone(), *p))
        .collect();

    struct R {
        primary_provider_id: Option<Uuid>,
        primary_model: Option<String>,
        fallback_provider_id: Option<Uuid>,
        fallback_model: Option<String>,
        enabled: bool,
    }
    let route: Option<R> = route_rows.first().map(|r| R {
        primary_provider_id: r
            .try_get::<Option<Uuid>, _>("primary_provider_id")
            .ok()
            .flatten(),
        primary_model: get_opt_string(r, "primary_model"),
        fallback_provider_id: r
            .try_get::<Option<Uuid>, _>("fallback_provider_id")
            .ok()
            .flatten(),
        fallback_model: get_opt_string(r, "fallback_model"),
        enabled: r
            .try_get::<Option<bool>, _>("enabled")
            .ok()
            .flatten()
            .unwrap_or(true),
    });
    let route_enabled = route.as_ref().map(|r| r.enabled).unwrap_or(true);
    let mut llm_ready = false;
    let mut active_provider_name: Option<String> = None;
    let mut active_model: Option<String> = None;
    let mut route_bound = false;
    let mut auto_fallback_provider = false;
    let truthy = |v: &Option<String>| -> bool {
        v.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
    };

    if route_enabled {
        if let Some(r) = &route {
            let prim = r
                .primary_provider_id
                .and_then(|id| provider_map.get(&id.to_string()));
            if let Some(p) = prim {
                if truthy(&r.primary_model) {
                    llm_ready = true;
                    route_bound = true;
                    active_provider_name = Some(p.name.clone());
                    active_model = r.primary_model.clone();
                }
            }
            if !llm_ready {
                let fb = r
                    .fallback_provider_id
                    .and_then(|id| provider_map.get(&id.to_string()));
                if let Some(p) = fb {
                    if truthy(&r.fallback_model) {
                        llm_ready = true;
                        route_bound = true;
                        active_provider_name = Some(p.name.clone());
                        active_model = r.fallback_model.clone();
                    }
                }
            }
        }
    }
    if route_enabled && !llm_ready && !callable_providers.is_empty() {
        for p in &callable_providers {
            let mut chat_model: Option<String> = None;
            for m in &p.models {
                let Some(mo) = m.as_object() else {
                    continue;
                };
                let id_val = mo.get("id");
                if !js_truthy(id_val) {
                    continue;
                }
                let caps: Vec<Value> = match mo.get("capabilities") {
                    Some(Value::Array(a)) if !a.is_empty() => a.clone(),
                    _ => vec![json!("chat")],
                };
                if caps.iter().any(|c| c.as_str() == Some("chat")) {
                    chat_model = Some(js_string(id_val));
                    break;
                }
            }
            if let Some(cm) = chat_model {
                llm_ready = true;
                auto_fallback_provider = true;
                active_provider_name = Some(p.name.clone());
                active_model = Some(cm);
                break;
            }
        }
    }
    if route_enabled
        && !llm_ready
        && (std::env::var("LLM_API_KEY")
            .ok()
            .map(|v| !v.is_empty())
            .unwrap_or(false)
            || std::env::var("OPENAI_API_KEY")
                .ok()
                .map(|v| !v.is_empty())
                .unwrap_or(false))
    {
        llm_ready = true;
        active_provider_name = Some("ENV_DEFAULT".to_string());
        active_model = Some(
            std::env::var("LLM_MODEL")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "gpt-4o-mini".to_string()),
        );
    }

    Ok(json!({
        "llmReady": llm_ready,
        "activeProviderName": active_provider_name,
        "activeModel": active_model,
        "routeBound": route_bound,
        "autoFallbackProvider": auto_fallback_provider,
        "enabledProvidersCount": enabled_providers.len(),
        "kbSourcesCount": kb_count,
        "publishedFaqsCount": faq_count,
    }))
}

// ---------------------------------------------------------------------------
// Prompt handlers
// ---------------------------------------------------------------------------

async fn get_prompt_meta(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    let raw_site_id = q.get("siteId").map(|s| s.as_str());
    let site_uuid = raw_site_id
        .filter(|s| !s.is_empty() && *s != "all" && is_uuid(s))
        .and_then(|s| Uuid::parse_str(s).ok());
    let readiness = resolve_runtime_readiness(&state.db, _actor.tenant_id.as_str(), site_uuid).await?;
    Ok(Json(json!({
        "variables": supported_prompt_variables(),
        "readiness": readiness,
    })))
}

async fn list_prompts(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    let raw_site_id = q.get("siteId").map(|s| s.as_str());
    let scope_mode = q
        .get("scopeMode")
        .map(|s| s.as_str())
        .unwrap_or("effective");
    let category = q.get("category").map(|s| s.as_str());
    let site_id: Option<String> = if raw_site_id == Some("global") {
        Some("global".to_string())
    } else {
        raw_site_id
            .filter(|s| !s.is_empty() && *s != "all" && is_uuid(s))
            .map(|s| s.to_string())
    };
    let mut where_sql = "tenant_id = $1::uuid".to_string();
    let mut bind_site: Option<Uuid> = None;
    let site_uuid_all: Option<Uuid> = site_id
        .as_deref()
        .filter(|s| *s != "global")
        .and_then(|s| Uuid::parse_str(s).ok());
    let mut cat_param = false;
    if site_id.as_deref() == Some("global")
        || (site_id.is_some() && scope_mode == "global")
    {
        where_sql.push_str(" AND cardinality(site_ids) = 0");
    } else if let Some(sid) = &site_id {
        if let Some(u) = Uuid::parse_str(sid).ok() {
            bind_site = Some(u);
            if scope_mode == "exclusive" {
                where_sql.push_str(" AND $2::uuid = ANY(site_ids)");
            } else {
                where_sql.push_str(" AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)");
            }
        }
    }
    if let Some(cat) = category {
        if ["hybrid", "marketing", "service", "custom"].contains(&cat) {
            let idx = if bind_site.is_some() { 3 } else { 2 };
            where_sql.push_str(&format!(" AND category = ${idx}"));
            cat_param = true;
        }
    }
    let sql = format!(
        "SELECT * FROM agent_prompts
         WHERE {where_sql}
         ORDER BY is_default DESC, enabled DESC, updated_at DESC"
    );
    let mut query = sqlx::query(&sql).bind(_actor.tenant_id.as_str());
    if let Some(u) = bind_site {
        query = query.bind(u);
    }
    if cat_param {
        query = query.bind(category.unwrap_or(""));
    }
    let rows = query
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let (site_name_map, bound) = load_site_maps(&state.db, _actor.tenant_id.as_str(),).await?;
    let readiness = resolve_runtime_readiness(&state.db, _actor.tenant_id.as_str(), site_uuid_all).await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| format_prompt_row(r, &site_name_map, &bound))
        .collect();
    Ok(Json(json!({
        "items": items,
        "variables": supported_prompt_variables(),
        "readiness": readiness,
    })))
}

async fn get_prompt(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    if !is_uuid(&id) {
        return Err(ApiError::BadRequest("Invalid prompt id".into()));
    }
    let row = sqlx::query("SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Prompt not found".into()));
    };
    let rev_rows = sqlx::query(
        "SELECT id, version, change_note, snapshot_json, created_by, created_at
         FROM agent_prompt_revisions
         WHERE prompt_id = $1::uuid AND tenant_id = $2::uuid
         ORDER BY version DESC, created_at DESC
         LIMIT 20",
    )
    .bind(&id)
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let (site_name_map, bound) = load_site_maps(&state.db, _actor.tenant_id.as_str(),).await?;
    let revisions: Vec<Value> = rev_rows
        .iter()
        .map(|rv| {
            let snapshot = match get_opt_json(rv, "snapshot_json") {
                Some(v) if !v.is_null() => v,
                _ => json!({}),
            };
            let created_at = rv
                .try_get::<Option<DateTime<Utc>>, _>("created_at")
                .ok()
                .flatten();
            json!({
                "id": rv.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
                "version": get_i64(rv, "version"),
                "changeNote": get_opt_string(rv, "change_note").unwrap_or_default(),
                "snapshot": snapshot,
                "createdBy": get_opt_string(rv, "created_by")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "admin".to_string()),
                "createdAt": created_at.map(iso_utc).unwrap_or_else(|| iso_utc(Utc::now())),
            })
        })
        .collect();
    Ok(Json(json!({
        "item": format_prompt_row(&row, &site_name_map, &bound),
        "revisions": revisions,
    })))
}

fn unique_violation(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .map(|c| c.as_ref() == "23505")
        .unwrap_or(false)
}

async fn create_prompt(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    let val = parse_json_body(&body)?;
    let d = parse_create_prompt(&val).map_err(flatten_error)?;
    let category = normalize_prompt_category(Some(&Value::String(d.category.clone())));
    let variables = normalize_prompt_variables(d.variables.as_ref(), &category);
    let variables_val = serde_json::to_value(&variables).unwrap_or_else(|_| json!({}));
    let slug_source = match d.slug.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => slugify(&d.name),
    };
    let slug = slug_source.to_lowercase();
    let actor_label = if actor.actor_label.is_empty() {
        "admin".to_string()
    } else {
        actor.actor_label.clone()
    };
    if d.is_default && !d.enabled {
        return Err(ApiError::BadRequest(
            "已停用的提示词模板不能设为全局默认，请先启用该模板".into(),
        ));
    }
    if d.is_default && !d.site_ids.is_empty() {
        return Err(ApiError::BadRequest(
            "全局默认提示词的适用范围必须为「全租户通用」".into(),
        ));
    }
    let site_uuids: Vec<Uuid> = d
        .site_ids
        .iter()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if d.is_default {
        sqlx::query(
            "UPDATE agent_prompts SET is_default = FALSE, updated_at = NOW() WHERE tenant_id = $1::uuid",
        )
        .bind(actor.tenant_id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    let insert_res = sqlx::query(
        "INSERT INTO agent_prompts (
           tenant_id, name, slug, category, description, site_ids,
           is_default, is_builtin, enabled, version,
           role_prompt, knowledge_prompt, lead_guide_prompt, guardrail_prompt, output_style_prompt,
           variables_json, updated_by
         ) VALUES (
           $1::uuid, $2, $3, $4, $5, $6::uuid[],
           $7, FALSE, $8, 1,
           $9, $10, $11, $12, $13,
           $14::jsonb, $15
         )
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(d.name.trim())
    .bind(&slug)
    .bind(&category)
    .bind(d.description.trim())
    .bind(&site_uuids)
    .bind(d.is_default)
    .bind(d.enabled)
    .bind(d.role_prompt.trim())
    .bind(d.knowledge_prompt.trim())
    .bind(d.lead_guide_prompt.trim())
    .bind(d.guardrail_prompt.trim())
    .bind(d.output_style_prompt.trim())
    .bind(variables_val.to_string())
    .bind(&actor_label)
    .fetch_one(&mut *tx)
    .await;
    let row = match insert_res {
        Ok(r) => r,
        Err(e) => {
            let _ = tx.rollback().await;
            if unique_violation(&e) {
                return Err(ApiError::BadRequest(format!(
                    "提示词标识「{}」已存在，请更换其他名称或标识",
                    slug
                )));
            }
            return Err(ApiError::Internal(e.to_string()));
        }
    };
    let row_id: Uuid = row
        .try_get("id")
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let row_name = get_string_or(&row, "name", "");
    let row_desc = get_string_or(&row, "description", "");
    let row_role = get_string_or(&row, "role_prompt", "");
    let row_kb = get_string_or(&row, "knowledge_prompt", "");
    let row_lead = get_string_or(&row, "lead_guide_prompt", "");
    let row_guard = get_string_or(&row, "guardrail_prompt", "");
    let row_style = get_string_or(&row, "output_style_prompt", "");
    let change_note = if d.change_note.is_empty() {
        "新建提示词模板".to_string()
    } else {
        d.change_note.clone()
    };
    let snapshot = json!({
        "name": row_name,
        "category": category,
        "description": row_desc,
        "rolePrompt": row_role,
        "knowledgePrompt": row_kb,
        "leadGuidePrompt": row_lead,
        "guardrailPrompt": row_guard,
        "outputStylePrompt": row_style,
        "variables": variables_val,
    });
    sqlx::query(
        "INSERT INTO agent_prompt_revisions (
           tenant_id, prompt_id, version, change_note, snapshot_json, created_by
         ) VALUES ($1::uuid, $2::uuid, 1, $3, $4::jsonb, $5)",
    )
    .bind(actor.tenant_id.as_str())
    .bind(row_id)
    .bind(&change_note)
    .bind(snapshot.to_string())
    .bind(&actor_label)
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let (site_name_map, bound) = load_site_maps(&state.db, actor.tenant_id.as_str(),).await?;
    let summary = format!("新增提示词模板「{}」", row_name);
    write_audit(
        &state,
        &actor,
        "prompts.create",
        "agent_prompt",
        Some(&row_id.to_string()),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({
        "item": format_prompt_row(&row, &site_name_map, &bound),
    })))
}

async fn update_prompt(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    if !is_uuid(&id) {
        return Err(ApiError::BadRequest("Invalid prompt id".into()));
    }
    let val = parse_json_body(&body)?;
    let d = parse_update_prompt(&val).map_err(flatten_error)?;
    let actor_label = if actor.actor_label.is_empty() {
        "admin".to_string()
    } else {
        actor.actor_label.clone()
    };
    let cur = sqlx::query("SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound("Prompt not found".into()))?;

    let cur_name = get_string_or(&cur, "name", "");
    let cur_category = get_opt_string(&cur, "category");
    let cur_description = get_opt_string(&cur, "description").unwrap_or_default();
    let cur_site_ids = get_uuid_array(&cur, "site_ids");
    let cur_is_default = get_bool(&cur, "is_default");
    let cur_enabled = get_bool(&cur, "enabled");
    let cur_version = get_opt_i64(&cur, "version").unwrap_or(1);
    let cur_role = get_opt_string(&cur, "role_prompt").unwrap_or_default();
    let cur_kb = get_opt_string(&cur, "knowledge_prompt").unwrap_or_default();
    let cur_lead = get_opt_string(&cur, "lead_guide_prompt").unwrap_or_default();
    let cur_guard = get_opt_string(&cur, "guardrail_prompt").unwrap_or_default();
    let cur_style = get_opt_string(&cur, "output_style_prompt").unwrap_or_default();
    let cur_variables_json = get_opt_json(&cur, "variables_json");

    let prev_category = normalize_prompt_category(
        cur_category
            .as_ref()
            .map(|s| Value::String(s.clone()))
            .as_ref(),
    );
    let prev_variables = normalize_prompt_variables(cur_variables_json.as_ref(), &prev_category);
    let next_category_raw = match &d.category {
        Some(c) => Some(Value::String(c.clone())),
        None => cur_category.as_ref().map(|s| Value::String(s.clone())),
    };
    let next_category = normalize_prompt_category(next_category_raw.as_ref());
    let next_variables = if let Some(dvars) = &d.variables {
        let mut merged = serde_json::to_value(&prev_variables).unwrap_or_else(|_| json!({}));
        if let (Value::Object(dst), Value::Object(src)) = (&mut merged, dvars) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        normalize_prompt_variables(Some(&merged), &next_category)
    } else {
        normalize_prompt_variables(cur_variables_json.as_ref(), &next_category)
    };
    let next_variables_val = serde_json::to_value(&next_variables).unwrap_or_else(|_| json!({}));

    let next_name = d
        .name
        .as_deref()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| cur_name.clone());
    let next_desc = d
        .description
        .as_deref()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| cur_description.clone());
    let next_site_ids: Vec<Uuid> = match &d.site_ids {
        Some(list) => list
            .iter()
            .filter_map(|s| Uuid::parse_str(s).ok())
            .collect(),
        None => cur_site_ids.clone(),
    };
    let next_is_default = d.is_default.unwrap_or(cur_is_default);
    let next_enabled = d.enabled.unwrap_or(cur_enabled);
    let next_role = d
        .role_prompt
        .as_deref()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| cur_role.clone());
    let next_kb = d
        .knowledge_prompt
        .as_deref()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| cur_kb.clone());
    let next_lead = d
        .lead_guide_prompt
        .as_deref()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| cur_lead.clone());
    let next_guard = d
        .guardrail_prompt
        .as_deref()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| cur_guard.clone());
    let next_style = d
        .output_style_prompt
        .as_deref()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| cur_style.clone());

    if next_is_default && !next_enabled {
        return Err(ApiError::BadRequest(
            "已停用的提示词模板不能设为全局默认，请先启用该模板".into(),
        ));
    }
    if next_is_default && !next_site_ids.is_empty() {
        return Err(ApiError::BadRequest(
            "全局默认提示词的适用范围必须为「全租户通用」".into(),
        ));
    }

    let variables_changed = next_variables != prev_variables;
    let content_changed = next_name != cur_name
        || next_desc != cur_description
        || next_category != cur_category.clone().unwrap_or_default()
        || next_role != cur_role
        || next_kb != cur_kb
        || next_lead != cur_lead
        || next_guard != cur_guard
        || next_style != cur_style
        || variables_changed;
    let next_version = if content_changed {
        cur_version + 1
    } else {
        cur_version
    };

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if d.is_default == Some(true) {
        sqlx::query(
            "UPDATE agent_prompts SET is_default = FALSE, updated_at = NOW()
             WHERE tenant_id = $1::uuid AND id != $2::uuid",
        )
        .bind(actor.tenant_id.as_str())
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    let row = sqlx::query(
        "UPDATE agent_prompts
         SET name = $1, category = $2, description = $3, site_ids = $4::uuid[],
             is_default = $5, enabled = $6, version = $7,
             role_prompt = $8, knowledge_prompt = $9, lead_guide_prompt = $10,
             guardrail_prompt = $11, output_style_prompt = $12,
             variables_json = $13::jsonb, updated_by = $14, updated_at = NOW()
         WHERE id = $15::uuid AND tenant_id = $16::uuid
         RETURNING *",
    )
    .bind(&next_name)
    .bind(&next_category)
    .bind(&next_desc)
    .bind(&next_site_ids)
    .bind(next_is_default)
    .bind(next_enabled)
    .bind(next_version as i32)
    .bind(&next_role)
    .bind(&next_kb)
    .bind(&next_lead)
    .bind(&next_guard)
    .bind(&next_style)
    .bind(next_variables_val.to_string())
    .bind(&actor_label)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    if content_changed {
        let change_note = d
            .change_note
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("更新提示词至 v{}", next_version));
        let snapshot = json!({
            "name": next_name,
            "category": next_category,
            "description": next_desc,
            "rolePrompt": next_role,
            "knowledgePrompt": next_kb,
            "leadGuidePrompt": next_lead,
            "guardrailPrompt": next_guard,
            "outputStylePrompt": next_style,
            "variables": next_variables_val,
        });
        sqlx::query(
            "INSERT INTO agent_prompt_revisions (
               tenant_id, prompt_id, version, change_note, snapshot_json, created_by
             ) VALUES ($1::uuid, $2::uuid, $3, $4, $5::jsonb, $6)",
        )
        .bind(actor.tenant_id.as_str())
        .bind(&id)
        .bind(next_version as i32)
        .bind(&change_note)
        .bind(snapshot.to_string())
        .bind(&actor_label)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let (site_name_map, bound) = load_site_maps(&state.db, actor.tenant_id.as_str(),).await?;
    let summary = format!("更新提示词模板「{}」至 v{}", next_name, next_version);
    write_audit(
        &state,
        &actor,
        "prompts.update",
        "agent_prompt",
        Some(&id),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({
        "item": format_prompt_row(&row, &site_name_map, &bound),
    })))
}

async fn duplicate_prompt(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    if !is_uuid(&id) {
        return Err(ApiError::BadRequest("Invalid prompt id".into()));
    }
    let cur = sqlx::query("SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound("Prompt not found".into()))?;
    let cur_name = get_string_or(&cur, "name", "");
    let copy_name = format!("{}（副本）", js_slice(&cur_name, 100));
    let actor_label = if actor.actor_label.is_empty() {
        "admin".to_string()
    } else {
        actor.actor_label.clone()
    };
    let cur_site_ids = get_uuid_array(&cur, "site_ids");
    let cur_vars = match get_opt_json(&cur, "variables_json") {
        Some(v) if !v.is_null() => v,
        _ => json!({}),
    };
    let row = sqlx::query(
        "INSERT INTO agent_prompts (
           tenant_id, name, slug, category, description, site_ids,
           is_default, is_builtin, enabled, version,
           role_prompt, knowledge_prompt, lead_guide_prompt, guardrail_prompt, output_style_prompt,
           variables_json, updated_by
         ) VALUES (
           $1::uuid, $2, $3, $4, $5, $6::uuid[],
           FALSE, FALSE, TRUE, 1,
           $7, $8, $9, $10, $11,
           $12::jsonb, $13
         )
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&copy_name)
    .bind(slugify(&copy_name))
    .bind(get_string_or(&cur, "category", "hybrid"))
    .bind(get_string_or(&cur, "description", ""))
    .bind(&cur_site_ids)
    .bind(get_string_or(&cur, "role_prompt", ""))
    .bind(get_string_or(&cur, "knowledge_prompt", ""))
    .bind(get_string_or(&cur, "lead_guide_prompt", ""))
    .bind(get_string_or(&cur, "guardrail_prompt", ""))
    .bind(get_string_or(&cur, "output_style_prompt", ""))
    .bind(cur_vars.to_string())
    .bind(&actor_label)
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let row_id: Uuid = row
        .try_get("id")
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let row_vars = match get_opt_json(&row, "variables_json") {
        Some(v) if !v.is_null() => v,
        _ => json!({}),
    };
    let snapshot = json!({
        "name": get_string_or(&row, "name", ""),
        "category": get_string_or(&row, "category", "hybrid"),
        "description": get_string_or(&row, "description", ""),
        "rolePrompt": get_string_or(&row, "role_prompt", ""),
        "knowledgePrompt": get_string_or(&row, "knowledge_prompt", ""),
        "leadGuidePrompt": get_string_or(&row, "lead_guide_prompt", ""),
        "guardrailPrompt": get_string_or(&row, "guardrail_prompt", ""),
        "outputStylePrompt": get_string_or(&row, "output_style_prompt", ""),
        "variables": row_vars,
    });
    sqlx::query(
        "INSERT INTO agent_prompt_revisions (
           tenant_id, prompt_id, version, change_note, snapshot_json, created_by
         ) VALUES ($1::uuid, $2::uuid, 1, $3, $4::jsonb, $5)",
    )
    .bind(actor.tenant_id.as_str())
    .bind(row_id)
    .bind(format!("复制自「{}」", cur_name))
    .bind(snapshot.to_string())
    .bind(&actor_label)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let (site_name_map, bound) = load_site_maps(&state.db, actor.tenant_id.as_str(),).await?;
    let summary = format!("复制提示词模板「{}」→「{}」", cur_name, copy_name);
    write_audit(
        &state,
        &actor,
        "prompts.duplicate",
        "agent_prompt",
        Some(&row_id.to_string()),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({
        "item": format_prompt_row(&row, &site_name_map, &bound),
    })))
}

async fn bind_sites(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    if !is_uuid(&id) {
        return Err(ApiError::BadRequest("Invalid prompt id".into()));
    }
    let val = parse_json_body(&body)?;
    let mut errs = ZodErrors::default();
    let target_ids_raw = if let Some(obj) = val.as_object() {
        uuid_array_field(obj, "siteIds", true, None, None, "siteIds", &mut errs)
            .unwrap_or_default()
    } else {
        errs.add_form(format!("Expected object, received {}", type_name(&val)));
        Vec::new()
    };
    if !errs.ok() {
        return Err(flatten_error(errs));
    }
    let cur = sqlx::query("SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound("Prompt not found".into()))?;
    let target_ids: Vec<Uuid> = target_ids_raw
        .iter()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    if !target_ids.is_empty() && !get_bool(&cur, "enabled") {
        return Err(ApiError::BadRequest(
            "该提示词模板当前已停用，请先启用后再绑定到站点".into(),
        ));
    }
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !target_ids.is_empty() {
        sqlx::query(
            "UPDATE sites SET prompt_id = NULL, updated_at = NOW()
             WHERE tenant_id = $1::uuid AND prompt_id = $2::uuid AND NOT (id = ANY($3::uuid[]))",
        )
        .bind(actor.tenant_id.as_str())
        .bind(&id)
        .bind(&target_ids)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        sqlx::query(
            "UPDATE sites SET prompt_id = $2::uuid, updated_at = NOW()
             WHERE tenant_id = $1::uuid AND id = ANY($3::uuid[])",
        )
        .bind(actor.tenant_id.as_str())
        .bind(&id)
        .bind(&target_ids)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    } else {
        sqlx::query(
            "UPDATE sites SET prompt_id = NULL, updated_at = NOW()
             WHERE tenant_id = $1::uuid AND prompt_id = $2::uuid",
        )
        .bind(actor.tenant_id.as_str())
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let (site_name_map, bound) = load_site_maps(&state.db, actor.tenant_id.as_str(),).await?;
    let cur_name = get_string_or(&cur, "name", "");
    let summary = format!(
        "更新提示词「{}」绑定站点（共 {} 个站点）",
        cur_name,
        target_ids.len()
    );
    write_audit(
        &state,
        &actor,
        "prompts.bind_sites",
        "agent_prompt",
        Some(&id),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({
        "item": format_prompt_row(&cur, &site_name_map, &bound),
    })))
}

async fn rollback_prompt(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    if !is_uuid(&id) {
        return Err(ApiError::BadRequest("Invalid prompt id".into()));
    }
    let val = parse_json_body(&body)?;
    let mut errs = ZodErrors::default();
    let revision_id = if let Some(obj) = val.as_object() {
        opt_uuid_field(obj, "revisionId", true, "revisionId", &mut errs).unwrap_or_default()
    } else {
        errs.add_form(format!("Expected object, received {}", type_name(&val)));
        String::new()
    };
    if !errs.ok() {
        return Err(flatten_error(errs));
    }
    let actor_label = if actor.actor_label.is_empty() {
        "admin".to_string()
    } else {
        actor.actor_label.clone()
    };
    let cur = sqlx::query("SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&id)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound("Prompt not found".into()))?;
    let rev = sqlx::query(
        "SELECT * FROM agent_prompt_revisions WHERE id = $1::uuid AND prompt_id = $2::uuid AND tenant_id = $3::uuid",
    )
    .bind(&revision_id)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?
    .ok_or_else(|| ApiError::NotFound("Revision not found".into()))?;

    let cur_name = get_string_or(&cur, "name", "");
    let cur_category = get_opt_string(&cur, "category");
    let cur_description = get_opt_string(&cur, "description");
    let cur_version = get_opt_i64(&cur, "version").unwrap_or(1);
    let cur_variables_json = get_opt_json(&cur, "variables_json");
    let rev_version = get_opt_i64(&rev, "version").unwrap_or(1);
    let snap = match get_opt_json(&rev, "snapshot_json") {
        Some(v) if !v.is_null() => v,
        _ => json!({}),
    };
    let snap_obj = snap.as_object();
    let next_version = cur_version + 1;
    let category_raw = match snap_obj.and_then(|o| o.get("category")) {
        Some(v) if !v.is_null() => Some(v.clone()),
        _ => cur_category
            .as_ref()
            .map(|s| Value::String(s.clone())),
    };
    let category = normalize_prompt_category(category_raw.as_ref());
    let variables_raw = match snap_obj.and_then(|o| o.get("variables")) {
        Some(v) if !v.is_null() => Some(v.clone()),
        _ => cur_variables_json.clone(),
    };
    let variables = normalize_prompt_variables(variables_raw.as_ref(), &category);
    let variables_val = serde_json::to_value(&variables).unwrap_or_else(|_| json!({}));

    let restored_name = match snap_obj.and_then(|o| o.get("name")) {
        Some(v) if js_truthy(Some(v)) => js_string(Some(v)),
        _ => cur_name.clone(),
    };
    let restored_desc = match snap_obj.and_then(|o| o.get("description")) {
        Some(v) if !v.is_null() => js_string(Some(v)),
        _ => cur_description.unwrap_or_default(),
    };
    let restored_role = match snap_obj.and_then(|o| o.get("rolePrompt")) {
        Some(v) if !v.is_null() => js_string(Some(v)),
        _ => String::new(),
    };
    let restored_kb = match snap_obj.and_then(|o| o.get("knowledgePrompt")) {
        Some(v) if !v.is_null() => js_string(Some(v)),
        _ => String::new(),
    };
    let restored_lead = match snap_obj.and_then(|o| o.get("leadGuidePrompt")) {
        Some(v) if !v.is_null() => js_string(Some(v)),
        _ => String::new(),
    };
    let restored_guard = match snap_obj.and_then(|o| o.get("guardrailPrompt")) {
        Some(v) if !v.is_null() => js_string(Some(v)),
        _ => String::new(),
    };
    let restored_style = match snap_obj.and_then(|o| o.get("outputStylePrompt")) {
        Some(v) if !v.is_null() => js_string(Some(v)),
        _ => String::new(),
    };

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let upd_row = sqlx::query(
        "UPDATE agent_prompts
         SET name = $1, category = $2, description = $3, version = $4,
             role_prompt = $5, knowledge_prompt = $6, lead_guide_prompt = $7,
             guardrail_prompt = $8, output_style_prompt = $9, variables_json = $10::jsonb,
             updated_by = $11, updated_at = NOW()
         WHERE id = $12::uuid AND tenant_id = $13::uuid
         RETURNING *",
    )
    .bind(&restored_name)
    .bind(&category)
    .bind(&restored_desc)
    .bind(next_version as i32)
    .bind(&restored_role)
    .bind(&restored_kb)
    .bind(&restored_lead)
    .bind(&restored_guard)
    .bind(&restored_style)
    .bind(variables_val.to_string())
    .bind(&actor_label)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let snapshot = json!({
        "name": restored_name,
        "category": category,
        "description": restored_desc,
        "rolePrompt": restored_role,
        "knowledgePrompt": restored_kb,
        "leadGuidePrompt": restored_lead,
        "guardrailPrompt": restored_guard,
        "outputStylePrompt": restored_style,
        "variables": variables_val,
    });
    sqlx::query(
        "INSERT INTO agent_prompt_revisions (
           tenant_id, prompt_id, version, change_note, snapshot_json, created_by
         ) VALUES ($1::uuid, $2::uuid, $3, $4, $5::jsonb, $6)",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&id)
    .bind(next_version as i32)
    .bind(format!("回滚至 v{}", rev_version))
    .bind(snapshot.to_string())
    .bind(&actor_label)
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let (site_name_map, bound) = load_site_maps(&state.db, actor.tenant_id.as_str(),).await?;
    let upd_name = get_string_or(&upd_row, "name", "");
    let summary = format!(
        "将提示词「{}」回滚至 v{}（生成 v{}）",
        upd_name, rev_version, next_version
    );
    write_audit(
        &state,
        &actor,
        "prompts.rollback",
        "agent_prompt",
        Some(&id),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({
        "item": format_prompt_row(&upd_row, &site_name_map, &bound),
    })))
}

async fn delete_prompt(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth_actor(&state, &headers, &peer, &["ops:write"]).await?;
    if !is_uuid(&id) {
        return Err(ApiError::BadRequest("Invalid prompt id".into()));
    }
    let row = sqlx::query(
        "DELETE FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid RETURNING id, name, is_default",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?
    .ok_or_else(|| ApiError::NotFound("Prompt not found".into()))?;
    let was_default = get_bool(&row, "is_default");
    let name = get_string_or(&row, "name", "");
    if was_default {
        sqlx::query(
            "UPDATE agent_prompts
             SET is_default = TRUE, updated_at = NOW()
             WHERE id = (
               SELECT id FROM agent_prompts
               WHERE tenant_id = $1::uuid AND enabled = TRUE
               ORDER BY cardinality(site_ids) ASC, created_at ASC
               LIMIT 1
             )",
        )
        .bind(actor.tenant_id.as_str())
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    let summary = format!("删除提示词模板「{}」", name);
    write_audit(
        &state,
        &actor,
        "prompts.delete",
        "agent_prompt",
        Some(&id),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({ "deleted": true, "id": id })))
}

async fn preview_and_test(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth_actor(&state, &headers, &peer, &["read"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &_actor.tenant_id).await?;
    let val = parse_json_body(&body)?;
    let d = parse_preview_input(&val).map_err(flatten_error)?;

    // Resolve target site (or first available site for context)
    let mut site_row: Option<PgRow> = None;
    if let Some(sid) = &d.site_id {
        site_row = sqlx::query(
            "SELECT * FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
        )
        .bind(sid)
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    if site_row.is_none() {
        site_row = sqlx::query(
            "SELECT * FROM sites WHERE tenant_id = $1::uuid ORDER BY is_demo ASC, created_at ASC LIMIT 1",
        )
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }

    let (
        site_uuid_opt,
        site_id_str,
        site_name,
        site_chat_mode,
        site_marketing_json,
        site_prompt_id,
        site_allowed_domains,
    ) = if let Some(site) = &site_row {
        let su: Uuid = site
            .try_get("id")
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        (
            Some(su),
            su.to_string(),
            get_string_or(site, "name", ""),
            get_opt_string(site, "chat_mode"),
            get_opt_json(site, "marketing_config_json"),
            site.try_get::<Option<Uuid>, _>("prompt_id").ok().flatten(),
            site.try_get::<Option<Vec<String>>, _>("allowed_domains")
                .ok()
                .flatten()
                .unwrap_or_default(),
        )
    } else {
        (
            None,
            "00000000-0000-0000-0000-000000000000".to_string(),
            "示例官网".to_string(),
            None,
            None,
            None,
            Vec::new(),
        )
    };

    let chat_mode = match d.chat_mode.clone() {
        Some(c) => c,
        None => {
            let cm_val = site_chat_mode.as_ref().map(|s| Value::String(s.clone()));
            crate::marketing_defaults::normalize_chat_mode(cm_val.as_ref()).to_string()
        }
    };
    let marketing_cfg = crate::marketing_defaults::normalize_marketing_config(
        site_marketing_json.as_ref(),
        &site_name,
        &chat_mode,
    );
    let marketing_config_val =
        serde_json::to_value(&marketing_cfg).unwrap_or_else(|_| json!({}));

    // Resolve prompt profile (draft overrides saved promptId)
    let mut profile: Option<crate::prompts::AgentPromptProfile> = None;
    if let Some(pid) = &d.prompt_id {
        let p_row = sqlx::query(
            "SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
        )
        .bind(pid)
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        if let Some(p_row) = p_row {
            profile = Some(to_profile(&p_row).map_err(|e| ApiError::Internal(e.to_string()))?);
        }
    } else if let Some(su) = site_uuid_opt {
        profile = crate::prompts::resolve_effective_prompt_for_site(
            &state.db,
            _actor.tenant_id.as_str(),
            su,
            site_prompt_id,
        )
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    }

    if let Some(draft) = &d.draft {
        let base_cat_raw = draft
            .category
            .clone()
            .or_else(|| profile.as_ref().map(|p| p.category.clone()))
            .unwrap_or_else(|| chat_mode.clone());
        let base_cat =
            normalize_prompt_category(Some(&Value::String(base_cat_raw)));
        let mut merged_vars = profile
            .as_ref()
            .and_then(|p| serde_json::to_value(&p.variables).ok())
            .unwrap_or_else(|| json!({}));
        if let Some(Value::Object(src)) = &draft.variables {
            if let Value::Object(dst) = &mut merged_vars {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
        let merged_vars_cfg = normalize_prompt_variables(Some(&merged_vars), &base_cat);
        let default_name = profile
            .as_ref()
            .map(|p| p.name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "草稿试跑模板".to_string());
        let new_profile = crate::prompts::AgentPromptProfile {
            id: profile
                .as_ref()
                .map(|p| p.id.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "draft-preview".to_string()),
            name: draft
                .name
                .as_deref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or(default_name),
            slug: profile
                .as_ref()
                .map(|p| p.slug.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "draft-preview".to_string()),
            category: base_cat,
            description: profile
                .as_ref()
                .map(|p| p.description.clone())
                .unwrap_or_default(),
            version: profile
                .as_ref()
                .map(|p| p.version)
                .filter(|v| *v != 0)
                .unwrap_or(1),
            role_prompt: draft
                .role_prompt
                .clone()
                .or_else(|| profile.as_ref().map(|p| p.role_prompt.clone()))
                .unwrap_or_default(),
            knowledge_prompt: draft
                .knowledge_prompt
                .clone()
                .or_else(|| profile.as_ref().map(|p| p.knowledge_prompt.clone()))
                .unwrap_or_default(),
            lead_guide_prompt: draft
                .lead_guide_prompt
                .clone()
                .or_else(|| profile.as_ref().map(|p| p.lead_guide_prompt.clone()))
                .unwrap_or_default(),
            guardrail_prompt: draft
                .guardrail_prompt
                .clone()
                .or_else(|| profile.as_ref().map(|p| p.guardrail_prompt.clone()))
                .unwrap_or_default(),
            output_style_prompt: draft
                .output_style_prompt
                .clone()
                .or_else(|| profile.as_ref().map(|p| p.output_style_prompt.clone()))
                .unwrap_or_default(),
            variables: merged_vars_cfg,
        };
        profile = Some(new_profile);
    }
    let prompt_profile_val = profile
        .as_ref()
        .map(|p| serde_json::to_value(p).unwrap_or(Value::Null));

    // Tenant policy
    let tenant_row = sqlx::query("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let pol = tenant_row
        .as_ref()
        .and_then(|r| get_opt_json(r, "model_policy_json"))
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    let pol_obj = pol.as_object();
    let router_model = js_or(pol_obj.and_then(|o| o.get("routerModel")), "fast-router");
    let reasoner_model = js_or(pol_obj.and_then(|o| o.get("reasonerModel")), "reasoner");
    let confidence_threshold = match pol_obj.and_then(|o| o.get("confidenceThreshold")) {
        Some(v) if !v.is_null() => js_number(Some(v)),
        _ => 72.0,
    };
    let refund_cap_cny = match pol_obj.and_then(|o| o.get("refundCapCny")) {
        Some(v) if !v.is_null() => js_number(Some(v)),
        _ => 500.0,
    };
    let supervisor_enabled = !matches!(
        pol_obj.and_then(|o| o.get("supervisorEnabled")),
        Some(Value::Bool(false))
    );
    let policy = json!({
        "routerModel": router_model,
        "reasonerModel": reasoner_model,
        "confidenceThreshold": num_value(confidence_threshold),
        "refundCapCny": num_value(refund_cap_cny),
        "supervisorEnabled": supervisor_enabled,
    });

    // Procedures
    let procedures: Vec<Value> = if let Some(su) = site_uuid_opt {
        let proc_rows = sqlx::query(
            "SELECT name, trigger_desc, steps_md, require_auth, guardrails_json
             FROM procedures
             WHERE tenant_id = $1::uuid AND enabled = TRUE
               AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)
             ORDER BY created_at ASC",
        )
        .bind(_actor.tenant_id.as_str())
        .bind(su)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        proc_rows
            .iter()
            .map(|pr| {
                let g = get_opt_json(pr, "guardrails_json").unwrap_or_else(|| json!({}));
                let summary = match g.as_object().and_then(|o| o.get("summary")) {
                    Some(v) if js_truthy(Some(v)) => js_string(Some(v)),
                    _ => String::new(),
                };
                let tool_names = match g.as_object().and_then(|o| o.get("toolNames")) {
                    Some(Value::Array(a)) => Value::Array(a.clone()),
                    _ => json!([]),
                };
                json!({
                    "name": get_string_or(pr, "name", ""),
                    "triggerDesc": get_string_or(pr, "trigger_desc", ""),
                    "stepsMd": get_string_or(pr, "steps_md", ""),
                    "requireAuth": get_bool(pr, "require_auth"),
                    "guardrailSummary": summary,
                    "toolNames": tool_names,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let readiness = resolve_runtime_readiness(&state.db, _actor.tenant_id.as_str(), site_uuid_opt).await?;

    let current_url = match d.current_url.as_deref().filter(|s| !s.is_empty()) {
        Some(u) => u.to_string(),
        None => {
            if site_uuid_opt.is_some() {
                let host = site_allowed_domains
                    .first()
                    .map(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("example.com");
                format!("https://{}/pricing", host)
            } else {
                "https://example.com/pricing".to_string()
            }
        }
    };
    let history_val: Vec<Value> = d
        .history
        .iter()
        .map(|h| json!({"sender": h.sender, "content": h.content}))
        .collect();

    let chat_val = json!({
        "tenantId": _actor.tenant_id.as_str(),
        "siteId": site_id_str,
        "siteName": site_name,
        "conversationId": "prompt-playground",
        "message": d.message,
        "hmacVerified": false,
        "currentUrl": current_url,
        "history": history_val,
        "procedures": procedures,
        "policy": policy,
        "chatMode": chat_mode,
        "marketingConfig": marketing_config_val,
        "promptProfile": match prompt_profile_val { Some(v) => v, None => Value::Null },
        "leadCaptured": d.lead_captured,
        "turnCount": d.turn_count,
        "dryRunOnly": d.dry_run_only,
    });
    let chat_req = crate::ai_chat::ChatRequest::from_value(&chat_val)
        .map_err(ApiError::Internal)?;
    let result = crate::ai_chat::run_prompt_test(
        &state.ai,
        &state.db,
        &chat_req,
        d.dry_run_only,
    )
    .await;

    let mut out = result.as_object().cloned().unwrap_or_default();
    out.insert(
        "siteId".into(),
        if site_uuid_opt.is_some() {
            Value::String(site_id_str)
        } else {
            Value::Null
        },
    );
    out.insert("siteName".into(), Value::String(site_name));
    out.insert("chatMode".into(), Value::String(chat_mode));
    out.insert("readiness".into(), readiness);
    Ok(Json(Value::Object(out)))
}

// End of file.
