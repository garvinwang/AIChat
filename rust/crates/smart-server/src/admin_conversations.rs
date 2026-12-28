//! Admin console controller port (task 4.2):
//! - conversations.controller.ts: GET /v1/conversations, GET /:id,
//!   POST /:id/messages, /takeover, /handback, /resolve, /analyze, /copilot
//! - leads.controller.ts: GET /v1/leads, GET /export, GET /:id,
//!   POST /parse-preview, POST /, POST /ingest (@Public), POST /batch-clean,
//!   POST /:id/clean, PATCH /:id, DELETE /:id

use crate::ai_lead_cleaner::{clean_lead_structured, LeadCleanRequest, LeadFieldDef};
use crate::audit::{self, AuditActor};
use crate::auth::{check_rate_limit, client_ip, require_auth, Actor};
use crate::chat_page_config::normalize_entry_channel;
use crate::error::ApiError;
use crate::leads::{
    clean_lead_by_id, get_lead_with_site_row, normalize_china_phone, upsert_lead, UpsertLeadParams,
};
use crate::marketing_defaults::{
    normalize_chat_mode, normalize_marketing_config, LeadCustomField,
};
use crate::realtime;
use crate::state::AppState;
use crate::util::{
    iso_utc, js_len, js_nil_to_string, js_num_value, js_or, js_slice, js_string, js_truthy,
};
use crate::validation::{parse_object, type_name, ZodErrors};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/conversations", get(list_conversations))
        .route("/api/v1/conversations/{id}", get(get_conversation))
        .route(
            "/api/v1/conversations/{id}/messages",
            post(send_agent_message),
        )
        .route("/api/v1/conversations/{id}/takeover", post(takeover))
        .route("/api/v1/conversations/{id}/handback", post(handback_to_ai))
        .route(
            "/api/v1/conversations/{id}/resolve",
            post(resolve_conversation),
        )
        .route("/api/v1/conversations/{id}/analyze", post(analyze_now))
        .route("/api/v1/conversations/{id}/copilot", post(generate_copilot))
        .route("/api/v1/leads", get(list_leads).post(create_lead))
        .route("/api/v1/leads/export", get(export_leads_csv))
        .route("/api/v1/leads/parse-preview", post(parse_preview))
        .route("/api/v1/leads/ingest", post(public_ingest_lead))
        .route("/api/v1/leads/batch-clean", post(batch_clean_leads))
        .route(
            "/api/v1/leads/{id}",
            get(get_lead_detail).patch(update_lead).delete(delete_lead),
        )
        .route("/api/v1/leads/{id}/clean", post(clean_single_lead))
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn internal_err(e: impl std::fmt::Display) -> ApiError {
    ApiError::Internal(e.to_string())
}

async fn require_actor(
    state: &AppState,
    headers: &HeaderMap,
    peer: &SocketAddr,
    scopes: &[&str],
) -> Result<Actor, ApiError> {
    let ip = client_ip(headers, peer);
    require_auth(state, headers, scopes, &ip).await
}

fn parse_json_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

fn zod_bad_request(errs: ZodErrors) -> ApiError {
    ApiError::Raw {
        status: StatusCode::BAD_REQUEST,
        body: errs.flatten(),
    }
}

fn is_uuid_broad(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        if i == 8 || i == 13 || i == 18 || i == 23 {
            if c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn opt_str(row: &sqlx::postgres::PgRow, col: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(col).ok().flatten()
}

fn str_col(row: &sqlx::postgres::PgRow, col: &str) -> String {
    opt_str(row, col).unwrap_or_default()
}

fn nonempty_or(s: Option<String>, default: &str) -> String {
    match s {
        Some(v) if !v.is_empty() => v,
        _ => default.to_string(),
    }
}

fn opt_bool(row: &sqlx::postgres::PgRow, col: &str) -> Option<bool> {
    row.try_get::<Option<bool>, _>(col).ok().flatten()
}

fn opt_uuid_val(row: &sqlx::postgres::PgRow, col: &str) -> Option<Uuid> {
    row.try_get::<Option<Uuid>, _>(col).ok().flatten()
}

fn uuid_to_json(v: Option<Uuid>) -> Value {
    match v {
        Some(u) => json!(u.to_string()),
        None => Value::Null,
    }
}

fn iso_opt_json(dt: Option<DateTime<Utc>>) -> Value {
    match dt {
        Some(d) => json!(iso_utc(d)),
        None => Value::Null,
    }
}

fn opt_dt(row: &sqlx::postgres::PgRow, col: &str) -> Option<DateTime<Utc>> {
    row.try_get::<Option<DateTime<Utc>>, _>(col)
        .ok()
        .flatten()
}

fn opt_json(row: &sqlx::postgres::PgRow, col: &str) -> Option<Value> {
    row.try_get::<Option<Value>, _>(col).ok().flatten()
}

fn parse_num_text(s: Option<String>) -> Option<f64> {
    match s {
        None => None,
        Some(t) => t.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
    }
}

// ---------------------------------------------------------------------------
// Zod-compatible validation helpers (zod v3 flatten messages)
// ---------------------------------------------------------------------------

fn check_zod_string(
    v: &Value,
    min: Option<usize>,
    max: Option<usize>,
) -> Result<String, String> {
    let Value::String(raw) = v else {
        return Err(format!("Expected string, received {}", type_name(v)));
    };
    let len = js_len(raw);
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
    Ok(raw.clone())
}

fn check_zod_uuid(v: &Value) -> Result<String, String> {
    match v {
        Value::String(s) => {
            if is_uuid_broad(s) {
                Ok(s.clone())
            } else {
                Err("Invalid uuid".to_string())
            }
        }
        other => Err(format!("Expected string, received {}", type_name(other))),
    }
}

fn check_zod_enum(v: &Value, vals: &[&str]) -> Result<String, String> {
    let expected = vals
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(" | ");
    match v {
        Value::String(s) => {
            if vals.iter().any(|x| x == s) {
                Ok(s.clone())
            } else {
                Err(format!(
                    "Invalid enum value. Expected {expected}, received '{s}'"
                ))
            }
        }
        other => Err(format!("Expected {expected}, received {}", type_name(other))),
    }
}

fn req_string(
    obj: &Map<String, Value>,
    field: &str,
    min: Option<usize>,
    max: Option<usize>,
    errs: &mut ZodErrors,
) -> String {
    match obj.get(field) {
        None => {
            errs.add_field(field, "Required");
            String::new()
        }
        Some(v) => match check_zod_string(v, min, max) {
            Ok(s) => s,
            Err(e) => {
                errs.add_field(field, e);
                String::new()
            }
        },
    }
}

fn opt_string_field(
    obj: &Map<String, Value>,
    field: &str,
    max: Option<usize>,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => None,
        Some(v) => match check_zod_string(v, None, max) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn opt_uuid_field(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => None,
        Some(v) => match check_zod_uuid(v) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn opt_enum_field(
    obj: &Map<String, Value>,
    field: &str,
    vals: &[&str],
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => None,
        Some(v) => match check_zod_enum(v, vals) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn bool_default_field(
    obj: &Map<String, Value>,
    field: &str,
    default: bool,
    errs: &mut ZodErrors,
) -> bool {
    match obj.get(field) {
        None => default,
        Some(Value::Bool(b)) => *b,
        Some(v) => {
            errs.add_field(field, format!("Expected boolean, received {}", type_name(v)));
            default
        }
    }
}

fn record_value_field(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<Map<String, Value>> {
    match obj.get(field) {
        None => None,
        Some(Value::Object(m)) => Some(m.clone()),
        Some(v) => {
            errs.add_field(field, format!("Expected object, received {}", type_name(v)));
            None
        }
    }
}

fn record_strings_field(
    obj: &Map<String, Value>,
    field: &str,
    max_len: usize,
    errs: &mut ZodErrors,
) -> Option<Map<String, Value>> {
    match obj.get(field) {
        None => None,
        Some(Value::Object(m)) => {
            let mut bad = false;
            let mut out = Map::new();
            for (k, v) in m {
                match v {
                    Value::String(s) => {
                        if js_len(s) > max_len {
                            bad = true;
                            errs.add_field(
                                field,
                                format!("String must contain at most {max_len} character(s)"),
                            );
                        } else {
                            out.insert(k.clone(), Value::String(s.clone()));
                        }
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

fn lead_score_field(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<i32> {
    match obj.get(field) {
        None => None,
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            let mut bad = false;
            let is_int = n.is_i64() || n.is_u64() || (f.is_finite() && f.fract() == 0.0);
            if !is_int {
                errs.add_field(field, "Expected integer, received float");
                bad = true;
            }
            if f < 0.0 {
                errs.add_field(field, "Number must be greater than or equal to 0");
                bad = true;
            }
            if f > 100.0 {
                errs.add_field(field, "Number must be less than or equal to 100");
                bad = true;
            }
            if bad {
                None
            } else {
                Some(f as i32)
            }
        }
        Some(v) => {
            errs.add_field(field, format!("Expected number, received {}", type_name(v)));
            None
        }
    }
}

fn tags_field(obj: &Map<String, Value>, errs: &mut ZodErrors) -> Option<Vec<String>> {
    match obj.get("tags") {
        None => None,
        Some(Value::Array(arr)) => {
            let mut bad = false;
            if arr.len() > 10 {
                errs.add_field("tags", "Array must contain at most 10 element(s)");
                bad = true;
            }
            let mut out = Vec::new();
            for item in arr {
                match item {
                    Value::String(s) => {
                        if js_len(s) > 30 {
                            errs.add_field("tags", "String must contain at most 30 character(s)");
                            bad = true;
                        } else {
                            out.push(s.clone());
                        }
                    }
                    other => {
                        errs.add_field(
                            "tags",
                            format!("Expected string, received {}", type_name(other)),
                        );
                        bad = true;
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
            errs.add_field(
                "tags",
                format!("Expected array, received {}", type_name(v)),
            );
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Zod schemas
// ---------------------------------------------------------------------------

struct SendMessageInput {
    content: String,
    internal_note: bool,
    agent_name: String,
}

fn parse_send_message(v: &Value) -> Result<SendMessageInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let content = req_string(obj, "content", Some(1), Some(4000), &mut errs);
    let internal_note = bool_default_field(obj, "internalNote", false, &mut errs);
    let agent_name = match obj.get("agentName") {
        None => "陈默 · 客服主管".to_string(),
        Some(x) => match check_zod_string(x, None, None) {
            Ok(s) => s,
            Err(e) => {
                errs.add_field("agentName", e);
                String::new()
            }
        },
    };
    if errs.ok() {
        Ok(SendMessageInput {
            content,
            internal_note,
            agent_name,
        })
    } else {
        Err(errs)
    }
}

struct CreateLeadInput {
    site_id: String,
    phone: Option<String>,
    wechat: Option<String>,
    name: Option<String>,
    company: Option<String>,
    email: Option<String>,
    city: Option<String>,
    budget: Option<String>,
    intent_summary: Option<String>,
    notes: Option<String>,
    source_url: Option<String>,
    custom_fields: Option<Map<String, Value>>,
    raw_text: Option<String>,
    capture_channel: String,
    use_ai_clean: bool,
}

fn parse_create_lead(v: &Value) -> Result<CreateLeadInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let site_id = match obj.get("siteId") {
        None => {
            errs.add_field("siteId", "Required");
            String::new()
        }
        Some(val) => match check_zod_uuid(val) {
            Ok(s) => s,
            Err(e) => {
                errs.add_field("siteId", e);
                String::new()
            }
        },
    };
    let phone = opt_string_field(obj, "phone", Some(40), &mut errs);
    let wechat = opt_string_field(obj, "wechat", Some(100), &mut errs);
    let name = opt_string_field(obj, "name", Some(100), &mut errs);
    let company = opt_string_field(obj, "company", Some(140), &mut errs);
    let email = opt_string_field(obj, "email", Some(140), &mut errs);
    let city = opt_string_field(obj, "city", Some(80), &mut errs);
    let budget = opt_string_field(obj, "budget", Some(100), &mut errs);
    let intent_summary = opt_string_field(obj, "intentSummary", Some(1000), &mut errs);
    let notes = opt_string_field(obj, "notes", Some(2000), &mut errs);
    let source_url = opt_string_field(obj, "sourceUrl", Some(1000), &mut errs);
    let custom_fields = record_value_field(obj, "customFields", &mut errs);
    let raw_text = opt_string_field(obj, "rawText", Some(6000), &mut errs);
    let capture_channel = opt_enum_field(
        obj,
        "captureChannel",
        &["manual", "ai_paste", "webhook_ingest"],
        &mut errs,
    )
    .unwrap_or_else(|| "manual".to_string());
    let use_ai_clean = bool_default_field(obj, "useAiClean", true, &mut errs);
    if errs.ok() {
        Ok(CreateLeadInput {
            site_id,
            phone,
            wechat,
            name,
            company,
            email,
            city,
            budget,
            intent_summary,
            notes,
            source_url,
            custom_fields,
            raw_text,
            capture_channel,
            use_ai_clean,
        })
    } else {
        Err(errs)
    }
}

struct ParsePreviewInput {
    site_id: Option<String>,
    raw_text: String,
    raw_form: Option<Map<String, Value>>,
    conversation_id: Option<String>,
}

fn parse_parse_preview(v: &Value) -> Result<ParsePreviewInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let site_id = opt_uuid_field(obj, "siteId", &mut errs);
    let raw_text = match obj.get("rawText") {
        None => String::new(),
        Some(x) => match check_zod_string(x, None, Some(6000)) {
            Ok(s) => s,
            Err(e) => {
                errs.add_field("rawText", e);
                String::new()
            }
        },
    };
    let raw_form = record_value_field(obj, "rawForm", &mut errs);
    let conversation_id = opt_uuid_field(obj, "conversationId", &mut errs);
    if errs.ok() {
        Ok(ParsePreviewInput {
            site_id,
            raw_text,
            raw_form,
            conversation_id,
        })
    } else {
        Err(errs)
    }
}

struct PublicIngestInput {
    site_key: String,
    phone: Option<String>,
    wechat: Option<String>,
    name: Option<String>,
    company: Option<String>,
    email: Option<String>,
    city: Option<String>,
    budget: Option<String>,
    intent_summary: Option<String>,
    source_url: Option<String>,
    raw_text: Option<String>,
    form: Option<Map<String, Value>>,
    custom_fields: Option<Map<String, Value>>,
    sync_clean: bool,
}

fn parse_public_ingest(v: &Value) -> Result<PublicIngestInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let site_key = req_string(obj, "siteKey", Some(1), Some(120), &mut errs);
    let phone = opt_string_field(obj, "phone", Some(40), &mut errs);
    let wechat = opt_string_field(obj, "wechat", Some(100), &mut errs);
    let name = opt_string_field(obj, "name", Some(100), &mut errs);
    let company = opt_string_field(obj, "company", Some(140), &mut errs);
    let email = opt_string_field(obj, "email", Some(140), &mut errs);
    let city = opt_string_field(obj, "city", Some(80), &mut errs);
    let budget = opt_string_field(obj, "budget", Some(100), &mut errs);
    let intent_summary = opt_string_field(obj, "intentSummary", Some(1000), &mut errs);
    let source_url = opt_string_field(obj, "sourceUrl", Some(1000), &mut errs);
    let raw_text = opt_string_field(obj, "rawText", Some(6000), &mut errs);
    let form = record_value_field(obj, "form", &mut errs);
    let custom_fields = record_value_field(obj, "customFields", &mut errs);
    let sync_clean = bool_default_field(obj, "syncClean", true, &mut errs);
    if errs.ok() {
        Ok(PublicIngestInput {
            site_key,
            phone,
            wechat,
            name,
            company,
            email,
            city,
            budget,
            intent_summary,
            source_url,
            raw_text,
            form,
            custom_fields,
            sync_clean,
        })
    } else {
        Err(errs)
    }
}

struct BatchCleanInput {
    site_id: Option<String>,
    lead_ids: Option<Vec<String>>,
    only_pending: bool,
}

fn parse_batch_clean(v: &Value) -> Result<BatchCleanInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let site_id = opt_uuid_field(obj, "siteId", &mut errs);
    let lead_ids = match obj.get("leadIds") {
        None => None,
        Some(Value::Array(arr)) => {
            let mut bad = false;
            if arr.len() > 20 {
                errs.add_field("leadIds", "Array must contain at most 20 element(s)");
                bad = true;
            }
            let mut out = Vec::new();
            for item in arr {
                match check_zod_uuid(item) {
                    Ok(s) => out.push(s),
                    Err(e) => {
                        errs.add_field("leadIds", e);
                        bad = true;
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
            errs.add_field(
                "leadIds",
                format!("Expected array, received {}", type_name(v)),
            );
            None
        }
    };
    let only_pending = bool_default_field(obj, "onlyPending", true, &mut errs);
    if errs.ok() {
        Ok(BatchCleanInput {
            site_id,
            lead_ids,
            only_pending,
        })
    } else {
        Err(errs)
    }
}

enum NullableStrField {
    Undefined,
    Null,
    Str(String),
}

struct UpdateLeadInput {
    status: Option<String>,
    notes: Option<String>,
    phone: Option<String>,
    wechat: Option<String>,
    name: Option<String>,
    company: Option<String>,
    email: Option<String>,
    city: Option<String>,
    budget: Option<String>,
    intent_summary: Option<String>,
    intent_level: Option<String>,
    lead_score: Option<i32>,
    tags: Option<Vec<String>>,
    custom_fields: Option<Map<String, Value>>,
    clean_status: Option<String>,
    owner_name: Option<String>,
    next_follow_up_at: NullableStrField,
}

fn parse_update_lead(v: &Value) -> Result<UpdateLeadInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let status = opt_enum_field(
        obj,
        "status",
        &["new", "contacted", "qualified", "closed", "invalid"],
        &mut errs,
    );
    let notes = opt_string_field(obj, "notes", Some(4000), &mut errs);
    let phone = opt_string_field(obj, "phone", Some(40), &mut errs);
    let wechat = opt_string_field(obj, "wechat", Some(100), &mut errs);
    let name = opt_string_field(obj, "name", Some(100), &mut errs);
    let company = opt_string_field(obj, "company", Some(140), &mut errs);
    let email = opt_string_field(obj, "email", Some(140), &mut errs);
    let city = opt_string_field(obj, "city", Some(80), &mut errs);
    let budget = opt_string_field(obj, "budget", Some(100), &mut errs);
    let intent_summary = opt_string_field(obj, "intentSummary", Some(1000), &mut errs);
    let intent_level = opt_enum_field(obj, "intentLevel", &["A", "B", "C"], &mut errs);
    let lead_score = lead_score_field(obj, "leadScore", &mut errs);
    let tags = tags_field(obj, &mut errs);
    let custom_fields = record_strings_field(obj, "customFields", 300, &mut errs);
    let clean_status = opt_enum_field(
        obj,
        "cleanStatus",
        &["pending", "cleaned", "needs_review", "invalid"],
        &mut errs,
    );
    let owner_name = opt_string_field(obj, "ownerName", Some(80), &mut errs);
    let next_follow_up_at = match obj.get("nextFollowUpAt") {
        None => NullableStrField::Undefined,
        Some(Value::Null) => NullableStrField::Null,
        Some(Value::String(s)) => NullableStrField::Str(s.clone()),
        Some(other) => {
            errs.add_field(
                "nextFollowUpAt",
                format!("Expected string, received {}", type_name(other)),
            );
            NullableStrField::Undefined
        }
    };
    if errs.ok() {
        Ok(UpdateLeadInput {
            status,
            notes,
            phone,
            wechat,
            name,
            company,
            email,
            city,
            budget,
            intent_summary,
            intent_level,
            lead_score,
            tags,
            custom_fields,
            clean_status,
            owner_name,
            next_follow_up_at,
        })
    } else {
        Err(errs)
    }
}

// ---------------------------------------------------------------------------
// Conversations analytics SQL (port of lib/unconverted-analytics.ts)
// ---------------------------------------------------------------------------

const IDLE_COMPLETE_MINUTES: i64 = 30;

struct ConvAnalytics {
    has_valid_lead: String,
    is_converted: String,
    is_active_in_progress: String,
    is_shallow_bounce: String,
    is_unconverted: String,
    reason_objection: String,
    reason_gap_or_handoff: String,
    reason_card_ignored: String,
    reason_no_invite: String,
    reason_case_expr: String,
    state_case_expr: String,
}

fn build_conv_analytics(c: &str) -> ConvAnalytics {
    let has_valid_lead = format!(
        "(
    EXISTS (
      SELECT 1 FROM leads l_val
      WHERE l_val.tenant_id = {c}.tenant_id
        AND l_val.status != 'invalid'
        AND (
          l_val.conversation_id = {c}.id
          OR (
            l_val.visitor_id IS NOT NULL
            AND l_val.visitor_id = {c}.visitor_id
            AND l_val.site_id = {c}.site_id
            AND l_val.created_at >= {c}.created_at - INTERVAL '2 hours'
            AND l_val.created_at <= {c}.updated_at + INTERVAL '2 hours'
          )
        )
    )
    OR (
      {c}.lead_captured = TRUE
      AND NOT EXISTS (
        SELECT 1 FROM leads l_inv
        WHERE l_inv.tenant_id = {c}.tenant_id
          AND l_inv.conversation_id = {c}.id
          AND l_inv.status = 'invalid'
      )
    )
  )"
    );
    let is_completed = format!(
        "({c}.status = 'resolved' OR {c}.updated_at <= NOW() - INTERVAL '{IDLE_COMPLETE_MINUTES} minutes')"
    );
    let is_engaged = format!(
        "({c}.visitor_turn_count >= 2 OR {c}.high_intent_hit = TRUE OR {c}.lead_card_shown_count >= 1)"
    );
    let is_converted = has_valid_lead.clone();
    let is_active_in_progress = format!("(NOT {has_valid_lead} AND NOT {is_completed})");
    let is_shallow_bounce =
        format!("(NOT {has_valid_lead} AND {is_completed} AND NOT {is_engaged})");
    let is_unconverted =
        format!("(NOT {has_valid_lead} AND {is_completed} AND {is_engaged})");
    let has_gap_or_handoff = format!(
        "(
    {c}.status IN ('handoff_pending', 'human_active')
    OR ({c}.ai_confidence_avg IS NOT NULL AND {c}.ai_confidence_avg < 0.72)
    OR EXISTS (
      SELECT 1 FROM qa_evaluations q_gap
      WHERE q_gap.conversation_id = {c}.id
        AND q_gap.knowledge_gap_topic IS NOT NULL
        AND BTRIM(q_gap.knowledge_gap_topic) <> ''
    )
  )"
    );
    let reason_objection = format!("({is_unconverted} AND {c}.lead_objection_hit = TRUE)");
    let reason_gap_or_handoff = format!(
        "({is_unconverted} AND {c}.lead_objection_hit = FALSE AND {has_gap_or_handoff})"
    );
    let reason_card_ignored = format!(
        "({is_unconverted} AND {c}.lead_objection_hit = FALSE AND NOT {has_gap_or_handoff} AND {c}.lead_card_shown_count >= 1)"
    );
    let reason_no_invite = format!(
        "({is_unconverted} AND {c}.lead_objection_hit = FALSE AND NOT {has_gap_or_handoff} AND {c}.lead_card_shown_count = 0)"
    );
    let reason_case_expr = format!(
        "CASE
    WHEN {reason_objection} THEN 'objection'
    WHEN {reason_gap_or_handoff} THEN 'gap_or_handoff'
    WHEN {reason_card_ignored} THEN 'card_ignored'
    WHEN {reason_no_invite} THEN 'no_invite'
    ELSE NULL
  END"
    );
    let state_case_expr = format!(
        "CASE
    WHEN {is_converted} THEN 'converted'
    WHEN {is_active_in_progress} THEN 'active_chat'
    WHEN {is_shallow_bounce} THEN 'shallow_bounce'
    ELSE 'unconverted'
  END"
    );
    ConvAnalytics {
        has_valid_lead,
        is_converted,
        is_active_in_progress,
        is_shallow_bounce,
        is_unconverted,
        reason_objection,
        reason_gap_or_handoff,
        reason_card_ignored,
        reason_no_invite,
        reason_case_expr,
        state_case_expr,
    }
}

fn build_lead_filter_clause(filter: &str, a: &ConvAnalytics) -> Option<String> {
    match filter {
        "captured" => Some(a.is_converted.clone()),
        "unconverted" => Some(a.is_unconverted.clone()),
        "unconverted_objection" => Some(a.reason_objection.clone()),
        "unconverted_gap_handoff" => Some(a.reason_gap_or_handoff.clone()),
        "unconverted_card_ignored" => Some(a.reason_card_ignored.clone()),
        "unconverted_no_invite" => Some(a.reason_no_invite.clone()),
        "shallow_bounce" => Some(a.is_shallow_bounce.clone()),
        "active_chat" => Some(a.is_active_in_progress.clone()),
        _ => None,
    }
}

struct ReasonMeta {
    key: &'static str,
    label: &'static str,
    short_label: &'static str,
    color: &'static str,
    prescription: &'static str,
    action_label: &'static str,
    action_target: &'static str,
}

fn reason_meta(key: &str) -> Option<ReasonMeta> {
    match key {
        "objection" => Some(ReasonMeta {
            key: "objection",
            label: "访客顾虑 / 明确婉拒留电",
            short_label: "婉拒留电",
            color: "#F04452",
            prescription: "访客表达防骚扰或暂不方便接电话，建议优化异议降压安抚话术或补充企微二维码轻量承接",
            action_label: "优化异议话术",
            action_target: "prompts_objection",
        }),
        "gap_or_handoff" => Some(ReasonMeta {
            key: "gap_or_handoff",
            label: "答疑卡壳 / 知识缺口或转接流失",
            short_label: "缺口/转接流失",
            color: "#F97316",
            prescription: "AI 置信度偏低、命中知识盲区或转人工未闭环，建议先补齐 FAQ 知识切片并检查护栏转接衔接",
            action_label: "补知识/查流程",
            action_target: "analytics_or_flow",
        }),
        "card_ignored" => Some(ReasonMeta {
            key: "card_ignored",
            label: "已弹卡引导但未提交",
            short_label: "弹卡未填",
            color: "#D97706",
            prescription: "留电卡已触达但未打动访客，建议强化利益钩子（免费诊断/报价清单）、精简表单字段或避免首轮强弹",
            action_label: "优化留电钩子",
            action_target: "prompts_lead_guide",
        }),
        "no_invite" => Some(ReasonMeta {
            key: "no_invite",
            label: "多轮互动未触发留电引导",
            short_label: "未触发引导",
            color: "#7C5CFC",
            prescription: "访客已多轮咨询但全程未弹出留电卡，建议前移触发时机、扩充高意向触发词或开启留电引导开关",
            action_label: "调优触发时机",
            action_target: "prompts_timing",
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Conversations handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvListQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    site_id: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    lead_filter: Option<String>,
    #[serde(default)]
    range: Option<String>,
    #[serde(default)]
    mode_scope: Option<String>,
}

fn map_conv_common(row: &sqlx::postgres::PgRow) -> Map<String, Value> {
    let site_name = str_col(row, "site_name");
    let site_theme = opt_json(row, "site_theme_json").unwrap_or_else(|| json!({}));
    let theme_obj = site_theme.as_object();
    let attrs = opt_json(row, "visitor_attrs").unwrap_or_else(|| json!({}));
    let attrs_obj = attrs.as_object();

    let reason_key = opt_str(row, "unconverted_reason").filter(|s| !s.is_empty());

    let confidence = match opt_str(row, "ai_confidence_avg") {
        None => 0.85,
        Some(t) => t.trim().parse::<f64>().unwrap_or(f64::NAN),
    };
    let confidence_val = if confidence.is_finite() {
        js_num_value(confidence)
    } else {
        Value::Null
    };

    let effective = opt_bool(row, "effective_lead_captured");
    let lead_captured = effective.unwrap_or_else(|| opt_bool(row, "lead_captured").unwrap_or(false));

    let short_name = theme_obj
        .and_then(|o| o.get("shortName"))
        .map(|v| js_or(Some(v), &site_name))
        .unwrap_or_else(|| site_name.clone());
    let site_color = theme_obj
        .and_then(|o| o.get("themeColor"))
        .map(|v| js_or(Some(v), "#0F62FE"))
        .unwrap_or_else(|| "#0F62FE".to_string());

    let site_chat_mode = nonempty_or(opt_str(row, "site_chat_mode"), "hybrid");
    let status = str_col(row, "status");
    let sentiment = nonempty_or(opt_str(row, "sentiment"), "平和");
    let summary = nonempty_or(opt_str(row, "summary"), "");
    let visitor_name = nonempty_or(opt_str(row, "visitor_name"), "匿名访客");
    let visitor_email = nonempty_or(opt_str(row, "visitor_email"), "未登录访客");
    let conv_lead_state = nonempty_or(opt_str(row, "conv_lead_state"), "active_chat");
    let last_visitor_message = nonempty_or(opt_str(row, "last_visitor_message"), "");
    let entry_channel = nonempty_or(opt_str(row, "entry_channel"), "widget_embedded");
    let visit_count = row
        .try_get::<Option<i32>, _>("visit_count")
        .ok()
        .flatten()
        .unwrap_or(1);
    let plan = attrs_obj
        .and_then(|o| o.get("plan"))
        .map(|v| js_or(Some(v), "标准访客"))
        .unwrap_or_else(|| "标准访客".to_string());
    let dwell_time = attrs_obj
        .and_then(|o| o.get("dwellTime"))
        .map(|v| js_or(Some(v), "02分10秒"))
        .unwrap_or_else(|| "02分10秒".to_string());
    let current_url = nonempty_or(opt_str(row, "last_page_url"), "");
    let updated_at = iso_opt_json(opt_dt(row, "updated_at"));
    let lead_card_first_turn = row
        .try_get::<Option<i32>, _>("lead_card_first_turn")
        .ok()
        .flatten()
        .map(|v| js_num_value(v as f64))
        .unwrap_or(Value::Null);

    let mut m = Map::new();
    m.insert(
        "id".into(),
        uuid_to_json(opt_uuid_val(row, "id")),
    );
    m.insert(
        "siteId".into(),
        uuid_to_json(opt_uuid_val(row, "site_id")),
    );
    m.insert("siteName".into(), json!(site_name));
    m.insert("siteShortName".into(), json!(short_name));
    m.insert("siteColor".into(), json!(site_color));
    m.insert("siteChatMode".into(), json!(site_chat_mode));
    m.insert("status".into(), json!(status));
    m.insert(
        "assigneeAgentId".into(),
        opt_str(row, "assignee_agent_id")
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    m.insert("confidence".into(), confidence_val);
    m.insert("sentiment".into(), json!(sentiment));
    m.insert("summary".into(), json!(summary));
    m.insert(
        "resolvedBy".into(),
        opt_str(row, "resolved_by")
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    m.insert("visitorName".into(), json!(visitor_name));
    m.insert("visitorEmail".into(), json!(visitor_email));
    m.insert(
        "hmacVerified".into(),
        json!(opt_bool(row, "hmac_verified").unwrap_or(false)),
    );
    m.insert("leadCaptured".into(), json!(lead_captured));
    m.insert("convLeadState".into(), json!(conv_lead_state));
    m.insert(
        "unconvertedReason".into(),
        reason_key
            .as_ref()
            .map(|s| json!(s))
            .unwrap_or(Value::Null),
    );
    m.insert(
        "visitorTurnCount".into(),
        json!(row
            .try_get::<Option<i32>, _>("visitor_turn_count")
            .ok()
            .flatten()
            .unwrap_or(0)),
    );
    m.insert(
        "aiTurnCount".into(),
        json!(row
            .try_get::<Option<i32>, _>("ai_turn_count")
            .ok()
            .flatten()
            .unwrap_or(0)),
    );
    m.insert(
        "leadCardShownCount".into(),
        json!(row
            .try_get::<Option<i32>, _>("lead_card_shown_count")
            .ok()
            .flatten()
            .unwrap_or(0)),
    );
    m.insert("leadCardFirstTurn".into(), lead_card_first_turn);
    m.insert(
        "highIntentHit".into(),
        json!(opt_bool(row, "high_intent_hit").unwrap_or(false)),
    );
    m.insert(
        "leadObjectionHit".into(),
        json!(opt_bool(row, "lead_objection_hit").unwrap_or(false)),
    );
    m.insert("lastVisitorMessage".into(), json!(last_visitor_message));
    m.insert("entryChannel".into(), json!(entry_channel));
    m.insert("visitCount".into(), js_num_value(visit_count as f64));
    m.insert("plan".into(), json!(plan));
    m.insert("dwellTime".into(), json!(dwell_time));
    m.insert("currentUrl".into(), json!(current_url));
    m.insert("updatedAt".into(), updated_at);
    m
}

fn map_conv_list_item(row: &sqlx::postgres::PgRow) -> Value {
    let base = map_conv_common(row);
    let reason_key = opt_str(row, "unconverted_reason").filter(|s| !s.is_empty());
    let reason_label = reason_key
        .as_deref()
        .and_then(reason_meta)
        .map(|rm| Value::String(rm.short_label.to_string()))
        .unwrap_or(Value::Null);
    let last_message = nonempty_or(opt_str(row, "last_message"), "");
    let mut m = Map::new();
    for key in [
        "id",
        "siteId",
        "siteName",
        "siteShortName",
        "siteColor",
        "siteChatMode",
        "status",
        "assigneeAgentId",
        "confidence",
        "sentiment",
        "summary",
        "resolvedBy",
        "visitorName",
        "visitorEmail",
        "hmacVerified",
        "leadCaptured",
        "convLeadState",
        "unconvertedReason",
    ] {
        if let Some(v) = base.get(key) {
            m.insert(key.to_string(), v.clone());
        }
    }
    m.insert("unconvertedReasonLabel".into(), reason_label);
    for key in [
        "visitorTurnCount",
        "aiTurnCount",
        "leadCardShownCount",
        "leadCardFirstTurn",
        "highIntentHit",
        "leadObjectionHit",
        "lastVisitorMessage",
        "entryChannel",
        "visitCount",
        "plan",
        "dwellTime",
        "currentUrl",
    ] {
        if let Some(v) = base.get(key) {
            m.insert(key.to_string(), v.clone());
        }
    }
    m.insert("lastMessage".into(), json!(last_message));
    if let Some(v) = base.get("updatedAt") {
        m.insert("updatedAt".into(), v.clone());
    }
    Value::Object(m)
}

/// GET /api/v1/conversations
async fn list_conversations(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<ConvListQuery>,
) -> Result<Json<Value>, ApiError> {
    let _actor = require_actor(&state, &headers, &peer, &["read"]).await?;

    let status = query.status.unwrap_or_else(|| "all".to_string());
    let site_id = query.site_id;
    let q = query.q;
    let lead_filter = query.lead_filter.unwrap_or_else(|| "all".to_string());
    let range = query.range.unwrap_or_else(|| "all".to_string());
    let mode_scope = query.mode_scope.unwrap_or_else(|| "all".to_string());

    let mut params: Vec<String> = vec![_actor.tenant_id.as_str().to_string()];
    let mut where_parts: Vec<String> = vec!["c.tenant_id = $1::uuid".to_string()];
    let analytics = build_conv_analytics("c");

    if !status.is_empty() && status != "all" {
        params.push(status);
        where_parts.push(format!("c.status = ${}", params.len()));
    }
    let has_specific_site = site_id
        .as_deref()
        .map(|s| !s.is_empty() && s != "all" && is_uuid_broad(s))
        .unwrap_or(false);
    if has_specific_site {
        params.push(site_id.unwrap_or_default());
        where_parts.push(format!("c.site_id = ${}::uuid", params.len()));
    } else if mode_scope == "marketing" {
        where_parts.push("COALESCE(s.chat_mode, 'hybrid') IN ('marketing', 'hybrid')".to_string());
    }

    if range == "7d" || range == "30d" {
        let day_offset = if range == "30d" { 29 } else { 6 };
        where_parts.push(format!(
            "(c.created_at AT TIME ZONE 'Asia/Shanghai')::date >= ((NOW() AT TIME ZONE 'Asia/Shanghai')::date - {day_offset})"
        ));
    }

    if let Some(qv) = q {
        let trimmed = qv.trim();
        if !trimmed.is_empty() {
            params.push(format!("%{trimmed}%"));
            let idx = params.len();
            where_parts.push(format!(
                "(v.name ILIKE ${idx} OR v.email ILIKE ${idx} OR c.summary ILIKE ${idx} OR c.last_visitor_message ILIKE ${idx} OR s.name ILIKE ${idx})"
            ));
        }
    }

    let base_where_sql = where_parts.join(" AND ");
    let filter_clause = build_lead_filter_clause(&lead_filter, &analytics);
    let list_where_sql = match filter_clause {
        Some(fc) if !fc.is_empty() => format!("{base_where_sql} AND {fc}"),
        _ => base_where_sql.clone(),
    };

    let sql = format!(
        "SELECT
        c.id, c.site_id, c.status, c.assignee_agent_id, c.ai_confidence_avg::text AS ai_confidence_avg,
        c.sentiment, c.summary, c.resolved_by, c.lead_captured, c.entry_channel, c.updated_at,
        c.visitor_turn_count, c.ai_turn_count, c.lead_card_shown_count, c.lead_card_first_turn,
        c.high_intent_hit, c.lead_objection_hit, c.last_visitor_message,
        ({}) AS effective_lead_captured,
        ({}) AS conv_lead_state,
        ({}) AS unconverted_reason,
        s.name AS site_name, s.theme_json AS site_theme_json, s.chat_mode AS site_chat_mode,
        v.name AS visitor_name, v.email AS visitor_email, v.hmac_verified,
        v.visit_count, v.visitor_uid,
        v.attributes_json AS visitor_attrs, v.last_page_url,
        (
          SELECT m.content FROM messages m
          WHERE m.conversation_id = c.id
          ORDER BY m.created_at DESC
          LIMIT 1
        ) AS last_message
      FROM conversations c
      JOIN sites s ON s.id = c.site_id
      JOIN visitors v ON v.id = c.visitor_id
      WHERE {list_where_sql}
      ORDER BY
        CASE c.status WHEN 'handoff_pending' THEN 0 WHEN 'human_active' THEN 1 WHEN 'ai_active' THEN 2 ELSE 3 END,
        c.updated_at DESC",
        analytics.has_valid_lead, analytics.state_case_expr, analytics.reason_case_expr
    );

    let counts_sql = format!(
        "SELECT
        COUNT(*)::int AS total,
        COUNT(*) FILTER (WHERE {})::int AS captured,
        COUNT(*) FILTER (WHERE {})::int AS unconverted,
        COUNT(*) FILTER (WHERE {})::int AS unconverted_objection,
        COUNT(*) FILTER (WHERE {})::int AS unconverted_gap_handoff,
        COUNT(*) FILTER (WHERE {})::int AS unconverted_card_ignored,
        COUNT(*) FILTER (WHERE {})::int AS unconverted_no_invite,
        COUNT(*) FILTER (WHERE {})::int AS shallow_bounce,
        COUNT(*) FILTER (WHERE {})::int AS active_chat
      FROM conversations c
      JOIN sites s ON s.id = c.site_id
      JOIN visitors v ON v.id = c.visitor_id
      WHERE {base_where_sql}",
        analytics.is_converted,
        analytics.is_unconverted,
        analytics.reason_objection,
        analytics.reason_gap_or_handoff,
        analytics.reason_card_ignored,
        analytics.reason_no_invite,
        analytics.is_shallow_bounce,
        analytics.is_active_in_progress
    );

    let mut list_q = sqlx::query(&sql);
    for p in &params {
        list_q = list_q.bind(p);
    }
    let rows = list_q
        .fetch_all(&state.db)
        .await
        .map_err(internal_err)?;

    let mut counts_q = sqlx::query(&counts_sql);
    for p in &params {
        counts_q = counts_q.bind(p);
    }
    let count_rows = counts_q
        .fetch_all(&state.db)
        .await
        .map_err(internal_err)?;

    let items: Vec<Value> = rows.iter().map(map_conv_list_item).collect();
    let cnt = count_rows.first();
    let cnt_i = |col: &str| -> i64 {
        cnt.and_then(|r| r.try_get::<Option<i32>, _>(col).ok().flatten())
            .map(|v| v as i64)
            .unwrap_or(0)
    };

    Ok(Json(json!({
        "items": items,
        "leadFilterCounts": {
            "all": cnt_i("total"),
            "captured": cnt_i("captured"),
            "unconverted": cnt_i("unconverted"),
            "unconverted_objection": cnt_i("unconverted_objection"),
            "unconverted_gap_handoff": cnt_i("unconverted_gap_handoff"),
            "unconverted_card_ignored": cnt_i("unconverted_card_ignored"),
            "unconverted_no_invite": cnt_i("unconverted_no_invite"),
            "shallow_bounce": cnt_i("shallow_bounce"),
            "active_chat": cnt_i("active_chat"),
        }
    })))
}

fn map_lead_detail_row(row: &sqlx::postgres::PgRow) -> Value {
    let score = row
        .try_get::<Option<i32>, _>("lead_score")
        .ok()
        .flatten()
        .unwrap_or(60);
    let tags = opt_json(row, "tags_json")
        .filter(|v| v.is_array())
        .unwrap_or_else(|| json!([]));
    let custom_fields = opt_json(row, "custom_fields_json")
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    let submit_count = row
        .try_get::<Option<i32>, _>("submit_count")
        .ok()
        .flatten()
        .unwrap_or(1);
    json!({
        "id": uuid_to_json(opt_uuid_val(row, "id")),
        "phone": nonempty_or(opt_str(row, "phone"), ""),
        "wechat": nonempty_or(opt_str(row, "wechat"), ""),
        "name": nonempty_or(opt_str(row, "name"), ""),
        "company": nonempty_or(opt_str(row, "company"), ""),
        "city": nonempty_or(opt_str(row, "city"), ""),
        "budget": nonempty_or(opt_str(row, "budget"), ""),
        "intentLevel": nonempty_or(opt_str(row, "intent_level"), "B"),
        "leadScore": js_num_value(score as f64),
        "tags": tags,
        "customFields": custom_fields,
        "cleanStatus": nonempty_or(opt_str(row, "clean_status"), "pending"),
        "cleanNotes": nonempty_or(opt_str(row, "clean_notes"), ""),
        "status": nonempty_or(opt_str(row, "status"), "new"),
        "captureChannel": nonempty_or(opt_str(row, "capture_channel"), "inline_card"),
        "entryChannel": nonempty_or(opt_str(row, "entry_channel"), "widget_embedded"),
        "submitCount": submit_count,
        "intentSummary": nonempty_or(opt_str(row, "intent_summary"), ""),
        "notes": nonempty_or(opt_str(row, "notes"), ""),
        "updatedAt": iso_opt_json(opt_dt(row, "updated_at")),
    })
}

/// GET /api/v1/conversations/:id
async fn get_conversation(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = require_actor(&state, &headers, &peer, &["read"]).await?;

    let analytics = build_conv_analytics("c");
    let conv_sql = format!(
        "SELECT
        c.*,
        c.ai_confidence_avg::text AS ai_confidence_text,
        ({}) AS effective_lead_captured,
        ({}) AS conv_lead_state,
        ({}) AS unconverted_reason,
        s.name AS site_name, s.theme_json AS site_theme_json, s.chat_mode AS site_chat_mode,
        v.name AS visitor_name, v.email AS visitor_email, v.hmac_verified,
        v.visit_count, v.visitor_uid,
        v.attributes_json AS visitor_attrs, v.last_page_url
       FROM conversations c
       JOIN sites s ON s.id = c.site_id
       JOIN visitors v ON v.id = c.visitor_id
       WHERE c.id = $1::uuid AND c.tenant_id = $2::uuid",
        analytics.has_valid_lead, analytics.state_case_expr, analytics.reason_case_expr
    );
    let conv_row = sqlx::query(&conv_sql)
        .bind(&id)
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
    let Some(r) = conv_row else {
        return Err(ApiError::NotFound("Conversation not found".into()));
    };
    let visitor_id = opt_uuid_val(&r, "visitor_id");

    // map_conv_common expects ai_confidence_avg; provide alias compatibility by
    // reading ai_confidence_text through a temporary wrapper is unnecessary: the
    // raw c.* column has numeric type, so build a cloned row mapping with the text column.
    // Instead, adjust map_conv_common to prefer ai_confidence_text when present.
    let item_base = {
        // map_conv_common reads "ai_confidence_avg"; for detail we decode the
        // text cast alias directly by constructing common fields here.
        map_conv_detail_from_row(&r, visitor_id)
    };

    let msg_rows = sqlx::query(
        "SELECT id, sender_type, content, citations_json, tool_calls_json,
                confidence::text AS confidence_text, internal_note, lead_card_shown, created_at
         FROM messages WHERE conversation_id = $1::uuid ORDER BY created_at ASC",
    )
    .bind(&id)
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;

    let qa_row = sqlx::query(
        "SELECT id, accuracy_score::text AS accuracy_score_text, tone_score::text AS tone_score_text,
                compliance_score::text AS compliance_score_text, resolved, intent_category, tags_json,
                knowledge_gap_topic, suggested_faq_question, reasoning, analysis_mode, created_at
         FROM qa_evaluations WHERE conversation_id = $1::uuid ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;

    let lead_row = sqlx::query(
        "SELECT id, phone, wechat, name, company, city, budget, intent_level, lead_score, tags_json,
                custom_fields_json, clean_status, clean_notes, status, capture_channel, entry_channel,
                submit_count, intent_summary, notes, updated_at
         FROM leads
         WHERE tenant_id = $1::uuid AND status != 'invalid'
           AND (conversation_id = $2::uuid OR ($3::uuid IS NOT NULL AND visitor_id = $3::uuid))
         ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(_actor.tenant_id.as_str())
    .bind(&id)
    .bind(visitor_id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;

    let history_rows = if let Some(vid) = visitor_id {
        sqlx::query(
            "SELECT c.id, c.status, c.summary, c.sentiment, c.lead_captured, c.created_at, c.updated_at,
                    (SELECT COUNT(*)::int FROM messages m WHERE m.conversation_id = c.id AND m.internal_note = FALSE) AS msg_count
             FROM conversations c
             WHERE c.tenant_id = $1::uuid AND c.visitor_id = $2
             ORDER BY c.created_at DESC
             LIMIT 20",
        )
        .bind(_actor.tenant_id.as_str())
        .bind(vid)
        .fetch_all(&state.db)
        .await
        .map_err(internal_err)?
    } else {
        Vec::new()
    };

    let messages: Vec<Value> = msg_rows
        .iter()
        .map(|m| {
            let citations = opt_json(m, "citations_json")
                .filter(|v| v.is_array())
                .unwrap_or_else(|| json!([]));
            let tool_calls = opt_json(m, "tool_calls_json")
                .filter(|v| v.is_array())
                .unwrap_or_else(|| json!([]));
            let confidence = parse_num_text(opt_str(m, "confidence_text"));
            json!({
                "id": uuid_to_json(opt_uuid_val(m, "id")),
                "senderType": str_col(m, "sender_type"),
                "content": str_col(m, "content"),
                "citations": citations,
                "toolCalls": tool_calls,
                "confidence": confidence.map(js_num_value).unwrap_or(Value::Null),
                "internalNote": opt_bool(m, "internal_note").unwrap_or(false),
                "leadCardShown": opt_bool(m, "lead_card_shown").unwrap_or(false),
                "createdAt": iso_opt_json(opt_dt(m, "created_at")),
            })
        })
        .collect();

    let qa_evaluation = match qa_row {
        None => Value::Null,
        Some(qa) => {
            let accuracy = parse_num_text(opt_str(&qa, "accuracy_score_text")).unwrap_or(0.0);
            let tone = parse_num_text(opt_str(&qa, "tone_score_text")).unwrap_or(0.0);
            let compliance = parse_num_text(opt_str(&qa, "compliance_score_text"));
            let tags = opt_json(&qa, "tags_json")
                .filter(|v| v.is_array())
                .unwrap_or_else(|| json!([]));
            json!({
                "id": uuid_to_json(opt_uuid_val(&qa, "id")),
                "accuracyScore": js_num_value(accuracy),
                "toneScore": js_num_value(tone),
                "complianceScore": compliance.map(js_num_value).unwrap_or(Value::Null),
                "resolved": opt_bool(&qa, "resolved").unwrap_or(false),
                "intentCategory": opt_str(&qa, "intent_category").filter(|s| !s.is_empty()).map(Value::String).unwrap_or(Value::Null),
                "tags": tags,
                "knowledgeGapTopic": opt_str(&qa, "knowledge_gap_topic").filter(|s| !s.is_empty()).map(Value::String).unwrap_or(Value::Null),
                "suggestedFaqQuestion": opt_str(&qa, "suggested_faq_question").filter(|s| !s.is_empty()).map(Value::String).unwrap_or(Value::Null),
                "reasoning": opt_str(&qa, "reasoning").filter(|s| !s.is_empty()).map(Value::String).unwrap_or(Value::Null),
                "analysisMode": nonempty_or(opt_str(&qa, "analysis_mode"), "ai"),
                "createdAt": iso_opt_json(opt_dt(&qa, "created_at")),
            })
        }
    };

    let visitor_history: Vec<Value> = history_rows
        .iter()
        .map(|h| {
            let msg_count = h
                .try_get::<Option<i32>, _>("msg_count")
                .ok()
                .flatten()
                .unwrap_or(0);
            json!({
                "id": uuid_to_json(opt_uuid_val(h, "id")),
                "status": str_col(h, "status"),
                "summary": nonempty_or(opt_str(h, "summary"), ""),
                "sentiment": nonempty_or(opt_str(h, "sentiment"), "平和"),
                "leadCaptured": opt_bool(h, "lead_captured").unwrap_or(false),
                "messageCount": msg_count,
                "createdAt": iso_opt_json(opt_dt(h, "created_at")),
                "updatedAt": iso_opt_json(opt_dt(h, "updated_at")),
            })
        })
        .collect();

    let lead_value = match lead_row {
        None => Value::Null,
        Some(lr) => map_lead_detail_row(&lr),
    };

    let lead_insight = crate::evolution::get_insight_for_conversation(
        &state.db,
        _actor.tenant_id.as_str(),
        &id,
    )
    .await
    .unwrap_or(None)
    .unwrap_or(Value::Null);
    let mut item = item_base;
    if let Value::Object(ref mut obj) = item {
        obj.insert("lead".into(), lead_value);
        obj.insert("leadInsight".into(), lead_insight);
        obj.insert("visitorHistory".into(), Value::Array(visitor_history));
        obj.insert("qaEvaluation".into(), qa_evaluation);
        obj.insert("messages".into(), Value::Array(messages));
    }

    Ok(Json(json!({ "item": item })))
}

fn map_conv_detail_from_row(
    row: &sqlx::postgres::PgRow,
    _visitor_id: Option<Uuid>,
) -> Value {
    // Reuse common mapping but with the text-cast numeric alias.
    let site_name = str_col(row, "site_name");
    let site_theme = opt_json(row, "site_theme_json").unwrap_or_else(|| json!({}));
    let theme_obj = site_theme.as_object();
    let attrs = opt_json(row, "visitor_attrs").unwrap_or_else(|| json!({}));
    let attrs_obj = attrs.as_object();

    let reason_key = opt_str(row, "unconverted_reason").filter(|s| !s.is_empty());
    let confidence = match opt_str(row, "ai_confidence_text") {
        None => 0.85,
        Some(t) => t.trim().parse::<f64>().unwrap_or(f64::NAN),
    };
    let confidence_val = if confidence.is_finite() {
        js_num_value(confidence)
    } else {
        Value::Null
    };
    let effective = opt_bool(row, "effective_lead_captured");
    let lead_captured = effective.unwrap_or_else(|| opt_bool(row, "lead_captured").unwrap_or(false));

    let short_name = theme_obj
        .and_then(|o| o.get("shortName"))
        .map(|v| js_or(Some(v), &site_name))
        .unwrap_or_else(|| site_name.clone());
    let site_color = theme_obj
        .and_then(|o| o.get("themeColor"))
        .map(|v| js_or(Some(v), "#0F62FE"))
        .unwrap_or_else(|| "#0F62FE".to_string());
    let site_chat_mode = nonempty_or(opt_str(row, "site_chat_mode"), "hybrid");
    let status = str_col(row, "status");
    let sentiment = nonempty_or(opt_str(row, "sentiment"), "平和");
    let summary = nonempty_or(opt_str(row, "summary"), "");
    let visitor_name = nonempty_or(opt_str(row, "visitor_name"), "匿名访客");
    let visitor_email = nonempty_or(opt_str(row, "visitor_email"), "未登录访客");
    let conv_lead_state = nonempty_or(opt_str(row, "conv_lead_state"), "active_chat");
    let last_visitor_message = nonempty_or(opt_str(row, "last_visitor_message"), "");
    let entry_channel = nonempty_or(opt_str(row, "entry_channel"), "widget_embedded");
    let visit_count = row
        .try_get::<Option<i32>, _>("visit_count")
        .ok()
        .flatten()
        .unwrap_or(1);
    let plan = attrs_obj
        .and_then(|o| o.get("plan"))
        .map(|v| js_or(Some(v), "标准访客"))
        .unwrap_or_else(|| "标准访客".to_string());
    let dwell_time = attrs_obj
        .and_then(|o| o.get("dwellTime"))
        .map(|v| js_or(Some(v), "02分10秒"))
        .unwrap_or_else(|| "02分10秒".to_string());
    let current_url = nonempty_or(opt_str(row, "last_page_url"), "");
    let updated_at = iso_opt_json(opt_dt(row, "updated_at"));
    let lead_card_first_turn = row
        .try_get::<Option<i32>, _>("lead_card_first_turn")
        .ok()
        .flatten()
        .map(|v| js_num_value(v as f64))
        .unwrap_or(Value::Null);

    let diagnosis = reason_key
        .as_deref()
        .and_then(reason_meta)
        .map(|rm| {
            json!({
                "key": rm.key,
                "label": rm.label,
                "shortLabel": rm.short_label,
                "color": rm.color,
                "prescription": rm.prescription,
                "actionLabel": rm.action_label,
                "actionTarget": rm.action_target,
            })
        })
        .unwrap_or(Value::Null);

    json!({
        "id": uuid_to_json(opt_uuid_val(row, "id")),
        "siteId": uuid_to_json(opt_uuid_val(row, "site_id")),
        "siteName": site_name,
        "siteShortName": short_name,
        "siteColor": site_color,
        "siteChatMode": site_chat_mode,
        "status": status,
        "assigneeAgentId": opt_str(row, "assignee_agent_id").map(Value::String).unwrap_or(Value::Null),
        "confidence": confidence_val,
        "sentiment": sentiment,
        "summary": summary,
        "resolvedBy": opt_str(row, "resolved_by").map(Value::String).unwrap_or(Value::Null),
        "visitorName": visitor_name,
        "visitorEmail": visitor_email,
        "hmacVerified": opt_bool(row, "hmac_verified").unwrap_or(false),
        "leadCaptured": lead_captured,
        "convLeadState": conv_lead_state,
        "unconvertedReason": reason_key.clone().map(Value::String).unwrap_or(Value::Null),
        "unconvertedDiagnosis": diagnosis,
        "visitorTurnCount": row.try_get::<Option<i32>, _>("visitor_turn_count").ok().flatten().unwrap_or(0),
        "aiTurnCount": row.try_get::<Option<i32>, _>("ai_turn_count").ok().flatten().unwrap_or(0),
        "leadCardShownCount": row.try_get::<Option<i32>, _>("lead_card_shown_count").ok().flatten().unwrap_or(0),
        "leadCardFirstTurn": lead_card_first_turn,
        "highIntentHit": opt_bool(row, "high_intent_hit").unwrap_or(false),
        "leadObjectionHit": opt_bool(row, "lead_objection_hit").unwrap_or(false),
        "lastVisitorMessage": last_visitor_message,
        "entryChannel": entry_channel,
        "visitCount": js_num_value(visit_count as f64),
        "visitorUid": opt_str(row, "visitor_uid").filter(|s| !s.is_empty()).map(Value::String).unwrap_or(Value::Null),
        "plan": plan,
        "dwellTime": dwell_time,
        "currentUrl": current_url,
        "updatedAt": updated_at,
    })
}

async fn run_conversation_analysis(
    state: &AppState,
    tenant_id: &str,
    conversation_id: &str,
) -> Result<Value, ApiError> {
    let conv = sqlx::query(
        "SELECT c.id, c.site_id, s.name AS site_name
         FROM conversations c
         JOIN sites s ON s.id = c.site_id
         WHERE c.id = $1::uuid AND c.tenant_id = $2::uuid",
    )
    .bind(conversation_id)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(conv) = conv else {
        return Err(ApiError::NotFound("Conversation not found".into()));
    };
    let site_id = opt_uuid_val(&conv, "site_id")
        .map(|u| u.to_string())
        .unwrap_or_default();
    let site_name = str_col(&conv, "site_name");

    let msg_rows = sqlx::query(
        "SELECT sender_type, content, confidence::text AS confidence_text, internal_note
         FROM messages
         WHERE conversation_id = $1::uuid
         ORDER BY created_at ASC",
    )
    .bind(conversation_id)
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;

    let messages: Vec<Value> = msg_rows
        .iter()
        .map(|m| {
            let confidence = parse_num_text(opt_str(m, "confidence_text"));
            json!({
                "senderType": str_col(m, "sender_type"),
                "content": str_col(m, "content"),
                "confidence": confidence.map(js_num_value).unwrap_or(Value::Null),
                "internalNote": opt_bool(m, "internal_note").unwrap_or(false),
            })
        })
        .collect();

    let analysis = crate::ai_tools::analyze_conversation(
        &state.ai,
        tenant_id,
        Some(&site_id),
        &site_name,
        &messages,
    )
    .await;

    let accuracy = analysis.get("accuracyScore").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let tone = analysis.get("toneScore").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let compliance = analysis
        .get("complianceScore")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let resolved = analysis
        .get("resolved")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let knowledge_gap = analysis
        .get("knowledgeGapTopic")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let intent_category = analysis
        .get("intentCategory")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let tags_json = analysis
        .get("tags")
        .cloned()
        .unwrap_or_else(|| json!([]))
        .to_string();
    let summary = analysis
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let reasoning = analysis
        .get("reasoning")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let suggested_faq = analysis
        .get("suggestedFaqQuestion")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let analysis_mode = analysis
        .get("analysisMode")
        .and_then(|v| v.as_str())
        .unwrap_or("ai")
        .to_string();
    let sentiment = analysis
        .get("sentiment")
        .and_then(|v| v.as_str())
        .unwrap_or("平和")
        .to_string();

    let eval_id: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO qa_evaluations (
           tenant_id, conversation_id, accuracy_score, tone_score, compliance_score,
           resolved, knowledge_gap_topic, intent_category, tags_json, summary,
           reasoning, suggested_faq_question, analysis_mode
         ) VALUES ($1::uuid, $2::uuid, $3::numeric, $4::numeric, $5::numeric, $6, $7, $8, $9::jsonb, $10, $11, $12, $13)
         RETURNING id",
    )
    .bind(tenant_id)
    .bind(conversation_id)
    .bind(accuracy)
    .bind(tone)
    .bind(compliance)
    .bind(resolved)
    .bind(knowledge_gap)
    .bind(intent_category)
    .bind(tags_json)
    .bind(&summary)
    .bind(&reasoning)
    .bind(suggested_faq)
    .bind(&analysis_mode)
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;

    sqlx::query("UPDATE conversations SET summary = $1, sentiment = $2 WHERE id = $3::uuid")
        .bind(&summary)
        .bind(&sentiment)
        .bind(conversation_id)
        .execute(&state.db)
        .await
        .map_err(internal_err)?;

    realtime::emit_conversation_updated(conversation_id, tenant_id, json!({"event": "analyzed"}));

    Ok(json!({
        "analysis": analysis,
        "evaluationId": eval_id.map(|u| u.to_string()).unwrap_or_default(),
    }))
}

/// POST /api/v1/conversations/:id/messages
async fn send_agent_message(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    let body_value = parse_json_body(&body)?;
    let parsed = parse_send_message(&body_value).map_err(zod_bad_request)?;

    let exists = sqlx::query(
        "SELECT id, status FROM conversations WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(exists_row) = exists else {
        return Err(ApiError::NotFound("Conversation not found".into()));
    };
    let conv_status = str_col(&exists_row, "status");

    let agent_name = if !actor.actor_label.is_empty() {
        actor.actor_label.clone()
    } else {
        parsed.agent_name.clone()
    };

    let msg_row = sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content, internal_note)
         VALUES ($1::uuid, 'agent', $2, $3)
         RETURNING id, sender_type, content, internal_note, created_at",
    )
    .bind(&id)
    .bind(&parsed.content)
    .bind(parsed.internal_note)
    .fetch_one(&state.db)
    .await
    .map_err(internal_err)?;

    if !parsed.internal_note && conv_status == "handoff_pending" {
        sqlx::query(
            "UPDATE conversations
             SET status = 'human_active', assignee_agent_id = $1, ai_turn_count = ai_turn_count + 1, updated_at = NOW()
             WHERE id = $2::uuid",
        )
        .bind(&agent_name)
        .bind(&id)
        .execute(&state.db)
        .await
        .map_err(internal_err)?;
    } else if !parsed.internal_note {
        sqlx::query(
            "UPDATE conversations SET ai_turn_count = ai_turn_count + 1, updated_at = NOW() WHERE id = $1::uuid",
        )
        .bind(&id)
        .execute(&state.db)
        .await
        .map_err(internal_err)?;
    }

    let short_id = js_slice(&id, 8);
    let summary = if parsed.internal_note {
        format!("在会话 {short_id} 添加内部备注")
    } else {
        format!("在会话 {short_id} 发送坐席回复")
    };
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        if parsed.internal_note {
            "conversations.note"
        } else {
            "conversations.reply"
        },
        "conversation",
        Some(&id),
        &summary,
        None,
        None,
    )
    .await;

    let message_id = opt_uuid_val(&msg_row, "id")
        .map(|u| u.to_string())
        .unwrap_or_default();
    realtime::emit_conversation_updated(
        &id,
        actor.tenant_id.as_str(),
        json!({
            "event": "agent_message",
            "internalNote": parsed.internal_note,
            "messageId": message_id,
        }),
    );

    Ok(Json(json!({
        "item": {
            "id": message_id,
            "senderType": str_col(&msg_row, "sender_type"),
            "content": str_col(&msg_row, "content"),
            "internalNote": opt_bool(&msg_row, "internal_note").unwrap_or(false),
            "createdAt": iso_opt_json(opt_dt(&msg_row, "created_at")),
        }
    })))
}

fn agent_name_from_body(body: &Value, actor: &Actor) -> String {
    if let Some(v) = body.get("agentName") {
        if js_truthy(Some(v)) {
            return js_string(Some(v));
        }
    }
    if !actor.actor_label.is_empty() {
        actor.actor_label.clone()
    } else {
        "在线坐席".to_string()
    }
}

/// POST /api/v1/conversations/:id/takeover
async fn takeover(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    let body_value = parse_json_body(&body)?;
    let agent_name = agent_name_from_body(&body_value, &actor);

    let row = sqlx::query(
        "UPDATE conversations
         SET status = 'human_active', assignee_agent_id = $1, updated_at = NOW()
         WHERE id = $2::uuid AND tenant_id = $3::uuid
         RETURNING id, status, assignee_agent_id",
    )
    .bind(&agent_name)
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Conversation not found".into()));
    };

    sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content) VALUES ($1::uuid, 'system', $2)",
    )
    .bind(&id)
    .bind(format!(
        "{agent_name} 已接管当前会话 · AI 退居后台 Copilot 辅助模式"
    ))
    .execute(&state.db)
    .await
    .map_err(internal_err)?;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "conversations.takeover",
        "conversation",
        Some(&id),
        &format!("{agent_name} 接管了会话 {}", js_slice(&id, 8)),
        None,
        None,
    )
    .await;

    realtime::emit_conversation_updated(&id, actor.tenant_id.as_str(), json!({"event": "takeover", "status": "human_active"}));

    Ok(Json(json!({
        "item": {
            "id": uuid_to_json(opt_uuid_val(&row, "id")),
            "status": str_col(&row, "status"),
            "assignee_agent_id": opt_str(&row, "assignee_agent_id"),
        }
    })))
}

/// POST /api/v1/conversations/:id/handback
async fn handback_to_ai(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;

    let row = sqlx::query(
        "UPDATE conversations
         SET status = 'ai_active', assignee_agent_id = NULL, updated_at = NOW()
         WHERE id = $1::uuid AND tenant_id = $2::uuid
         RETURNING id, status",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Conversation not found".into()));
    };

    sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content)
         VALUES ($1::uuid, 'system', '坐席已将当前会话交回 AI Agent 自动托管')",
    )
    .bind(&id)
    .execute(&state.db)
    .await
    .map_err(internal_err)?;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "conversations.handback",
        "conversation",
        Some(&id),
        &format!("将会话 {} 交回 AI 托管", js_slice(&id, 8)),
        None,
        None,
    )
    .await;

    realtime::emit_conversation_updated(&id, actor.tenant_id.as_str(), json!({"event": "handback", "status": "ai_active"}));

    Ok(Json(json!({
        "item": {
            "id": uuid_to_json(opt_uuid_val(&row, "id")),
            "status": str_col(&row, "status"),
        }
    })))
}

/// POST /api/v1/conversations/:id/resolve
async fn resolve_conversation(
    state: State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let State(state) = state;
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;

    let row = sqlx::query(
        "UPDATE conversations
         SET status = 'resolved', resolved_by = COALESCE(resolved_by, 'human'), updated_at = NOW()
         WHERE id = $1::uuid AND tenant_id = $2::uuid
         RETURNING id, status",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Conversation not found".into()));
    };

    sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content)
         VALUES ($1::uuid, 'system', '会话已标记为已解决，正在后台自动执行 AI 质检与缺口分析')",
    )
    .bind(&id)
    .execute(&state.db)
    .await
    .map_err(internal_err)?;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "conversations.resolve",
        "conversation",
        Some(&id),
        &format!("将会话 {} 标记为已解决", js_slice(&id, 8)),
        None,
        None,
    )
    .await;

    realtime::emit_conversation_updated(&id, actor.tenant_id.as_str(), json!({"event": "resolved", "status": "resolved"}));

    // Non-blocking AI auto-analysis + FAQ evolution (mirrors Node setImmediate block).
    let state_clone = state.clone();
    let id_clone = id.clone();
    let tenant_clone = actor.tenant_id.clone();
    tokio::spawn(async move {
        let (qa_res, _) = tokio::join!(
            run_conversation_analysis(&state_clone, &tenant_clone, &id_clone),
            crate::evolution::auto_process_conversation_on_resolve(&state_clone, &tenant_clone, &id_clone)
        );
        if let Err(err) = qa_res {
            eprintln!("[smart-qa] Auto analysis failed: {err}");
        }
    });

    Ok(Json(json!({
        "item": {
            "id": uuid_to_json(opt_uuid_val(&row, "id")),
            "status": str_col(&row, "status"),
        }
    })))
}

/// POST /api/v1/conversations/:id/analyze
async fn analyze_now(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let result = run_conversation_analysis(&state, &actor.tenant_id, &id).await?;
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "conversation.analyze",
        "conversation",
        Some(&id),
        &format!(
            "对会话 {} 执行 AI 自动质检与摘要分析",
            js_slice(&id, 8)
        ),
        None,
        None,
    )
    .await;
    Ok(Json(result))
}

/// POST /api/v1/conversations/:id/copilot
async fn generate_copilot(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &_actor.tenant_id).await?;

    let conv = sqlx::query(
        "SELECT id, site_id FROM conversations WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(&id)
    .bind(_actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(conv) = conv else {
        return Err(ApiError::NotFound("Conversation not found".into()));
    };
    let site_id = opt_uuid_val(&conv, "site_id")
        .map(|u| u.to_string())
        .unwrap_or_default();

    let msg_rows = sqlx::query(
        "SELECT sender_type, content FROM messages WHERE conversation_id = $1::uuid AND internal_note = FALSE ORDER BY created_at ASC LIMIT 20",
    )
    .bind(&id)
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;

    let history: Vec<Value> = msg_rows
        .iter()
        .map(|m| {
            json!({
                "sender": str_col(m, "sender_type"),
                "content": str_col(m, "content"),
            })
        })
        .collect();

    let res = crate::ai_tools::copilot_suggest(
        &state.ai,
        &state.db,
        _actor.tenant_id.as_str(),
        &site_id,
        &history,
    )
    .await;
    Ok(Json(res))
}

// ---------------------------------------------------------------------------
// Leads helpers
// ---------------------------------------------------------------------------

fn format_lead_row_local(r: &sqlx::postgres::PgRow) -> Value {
    let theme = opt_json(r, "site_theme_json").unwrap_or_else(|| json!({}));
    let theme_obj = theme.as_object();
    let site_name = str_col(r, "site_name");

    let raw_phone = str_col(r, "phone");
    let raw_wechat = str_col(r, "wechat");
    let (phone, wechat) = if let Some(stripped) = raw_phone.strip_prefix("wx:") {
        let wx = if raw_wechat.is_empty() {
            stripped.to_string()
        } else {
            raw_wechat
        };
        (String::new(), wx)
    } else {
        (raw_phone, raw_wechat)
    };

    let tags = opt_json(r, "tags_json")
        .filter(|v| v.is_array())
        .unwrap_or_else(|| json!([]));
    let custom_fields = opt_json(r, "custom_fields_json")
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    let raw_payload = opt_json(r, "raw_payload_json")
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));

    let short_name = theme_obj
        .and_then(|o| o.get("shortName"))
        .map(|v| js_or(Some(v), &site_name))
        .unwrap_or_else(|| site_name.clone());
    let site_color = theme_obj
        .and_then(|o| o.get("themeColor"))
        .map(|v| js_or(Some(v), "#0F62FE"))
        .unwrap_or_else(|| "#0F62FE".to_string());

    let lead_score = match opt_str(r, "lead_score_text") {
        None => 60.0,
        Some(t) => {
            if t.trim().is_empty() {
                60.0
            } else {
                t.trim().parse::<f64>().unwrap_or(60.0)
            }
        }
    };
    let ai_confidence = parse_num_text(opt_str(r, "ai_confidence_text"));

    let entry_channel_raw = opt_str(r, "entry_channel");
    let entry_channel = normalize_entry_channel(
        entry_channel_raw.as_deref().filter(|s| !s.is_empty()),
    );
    let submit_count = r
        .try_get::<Option<i32>, _>("submit_count")
        .ok()
        .flatten()
        .unwrap_or(1);

    json!({
        "id": uuid_to_json(opt_uuid_val(r, "id")),
        "siteId": uuid_to_json(opt_uuid_val(r, "site_id")),
        "siteName": site_name,
        "siteShortName": short_name,
        "siteColor": site_color,
        "conversationId": uuid_to_json(opt_uuid_val(r, "conversation_id")),
        "visitorId": uuid_to_json(opt_uuid_val(r, "visitor_id")),
        "phone": phone,
        "wechat": wechat,
        "name": str_col(r, "name"),
        "company": str_col(r, "company"),
        "email": str_col(r, "email"),
        "city": str_col(r, "city"),
        "budget": str_col(r, "budget"),
        "sourceUrl": str_col(r, "source_url"),
        "captureChannel": nonempty_or(opt_str(r, "capture_channel"), "inline_card"),
        "entryChannel": entry_channel,
        "intentSummary": str_col(r, "intent_summary"),
        "intentLevel": nonempty_or(opt_str(r, "intent_level"), "B"),
        "leadScore": js_num_value(lead_score),
        "tags": tags,
        "customFields": custom_fields,
        "rawPayload": raw_payload,
        "cleanStatus": nonempty_or(opt_str(r, "clean_status"), "pending"),
        "aiConfidence": ai_confidence.map(js_num_value).unwrap_or(Value::Null),
        "aiCleanedAt": iso_opt_json(opt_dt(r, "ai_cleaned_at")),
        "cleanNotes": str_col(r, "clean_notes"),
        "cleanMode": str_col(r, "clean_mode"),
        "ownerName": str_col(r, "owner_name"),
        "nextFollowUpAt": iso_opt_json(opt_dt(r, "next_follow_up_at")),
        "status": nonempty_or(opt_str(r, "status"), "new"),
        "submitCount": submit_count,
        "notes": str_col(r, "notes"),
        "createdAt": iso_opt_json(opt_dt(r, "created_at")),
        "updatedAt": iso_opt_json(opt_dt(r, "updated_at")),
    })
}

fn csv_safe_cell_str(input: &str) -> String {
    let mut s = input.to_string();
    if let Some(first) = s.chars().next() {
        if matches!(first, '=' | '+' | '-' | '@' | '\t' | '\r') {
            s = format!("'{s}");
        }
    }
    format!("\"{}\"", s.replace('"', "\"\""))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeadListQuery {
    #[serde(default)]
    site_id: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    intent_level: Option<String>,
    #[serde(default)]
    clean_status: Option<String>,
    #[serde(default)]
    capture_channel: Option<String>,
    #[serde(default)]
    q: Option<String>,
}

/// GET /api/v1/leads
async fn list_leads(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<LeadListQuery>,
) -> Result<Json<Value>, ApiError> {
    let _actor = require_actor(&state, &headers, &peer, &["read"]).await?;

    let mut params: Vec<String> = vec![_actor.tenant_id.as_str().to_string()];
    let mut where_parts: Vec<String> = vec!["l.tenant_id = $1::uuid".to_string()];

    let site_valid = query
        .site_id
        .as_deref()
        .map(|s| !s.is_empty() && s != "all" && is_uuid_broad(s))
        .unwrap_or(false);
    if site_valid {
        params.push(query.site_id.clone().unwrap_or_default());
        where_parts.push(format!("l.site_id = ${}::uuid", params.len()));
    }
    if let Some(status) = query.status.as_deref() {
        if !status.is_empty() && status != "all" {
            params.push(status.to_string());
            where_parts.push(format!("l.status = ${}", params.len()));
        }
    }
    if let Some(level) = query.intent_level.as_deref() {
        if matches!(level, "A" | "B" | "C") {
            params.push(level.to_string());
            where_parts.push(format!("l.intent_level = ${}", params.len()));
        }
    }
    if let Some(cs) = query.clean_status.as_deref() {
        if !cs.is_empty() && cs != "all" {
            params.push(cs.to_string());
            where_parts.push(format!("l.clean_status = ${}", params.len()));
        }
    }
    if let Some(cc) = query.capture_channel.as_deref() {
        if !cc.is_empty() && cc != "all" {
            params.push(cc.to_string());
            where_parts.push(format!("l.capture_channel = ${}", params.len()));
        }
    }
    if let Some(qv) = query.q.as_deref() {
        let trimmed = qv.trim();
        if !trimmed.is_empty() {
            params.push(format!("%{trimmed}%"));
            let idx = params.len();
            where_parts.push(format!(
                "(l.phone ILIKE ${idx} OR l.wechat ILIKE ${idx} OR l.name ILIKE ${idx} OR l.company ILIKE ${idx} OR l.city ILIKE ${idx} OR l.email ILIKE ${idx} OR l.intent_summary ILIKE ${idx} OR l.tags_json::text ILIKE ${idx} OR l.custom_fields_json::text ILIKE ${idx} OR s.name ILIKE ${idx})"
            ));
        }
    }

    let where_sql = where_parts.join(" AND ");
    let rows_sql = format!(
        "SELECT l.*, l.lead_score::text AS lead_score_text, l.ai_confidence::text AS ai_confidence_text,
                s.name AS site_name, s.theme_json AS site_theme_json
         FROM leads l
         JOIN sites s ON s.id = l.site_id
         WHERE {where_sql}
         ORDER BY l.updated_at DESC
         LIMIT 300"
    );

    let mut rows_q = sqlx::query(&rows_sql);
    for p in &params {
        rows_q = rows_q.bind(p);
    }
    let rows = rows_q
        .fetch_all(&state.db)
        .await
        .map_err(internal_err)?;

    let mut summary_params: Vec<String> = vec![_actor.tenant_id.as_str().to_string()];
    let summary_site_clause = if site_valid {
        summary_params.push(query.site_id.clone().unwrap_or_default());
        " AND site_id = $2::uuid"
    } else {
        ""
    };
    let summary_sql = format!(
        "SELECT
           COUNT(*)::int AS total,
           COUNT(*) FILTER (WHERE status = 'new')::int AS new_count,
           COUNT(*) FILTER (WHERE status = 'contacted')::int AS contacted_count,
           COUNT(*) FILTER (WHERE status = 'qualified')::int AS qualified_count,
           COUNT(*) FILTER (WHERE status = 'closed')::int AS won_count,
           COUNT(*) FILTER (WHERE status = 'invalid' OR clean_status = 'invalid')::int AS invalid_count,
           COUNT(*) FILTER (WHERE intent_level = 'A' AND clean_status <> 'invalid')::int AS high_intent_count,
           COUNT(*) FILTER (WHERE clean_status = 'cleaned')::int AS cleaned_count,
           COUNT(*) FILTER (WHERE clean_status = 'pending')::int AS pending_clean_count,
           COUNT(*) FILTER (WHERE clean_status = 'needs_review')::int AS needs_review_count
         FROM leads
         WHERE tenant_id = $1::uuid{summary_site_clause}"
    );
    let mut summary_q = sqlx::query(&summary_sql);
    for p in &summary_params {
        summary_q = summary_q.bind(p);
    }
    let summary_rows = summary_q
        .fetch_all(&state.db)
        .await
        .map_err(internal_err)?;

    let items: Vec<Value> = rows.iter().map(format_lead_row_local).collect();
    let s = summary_rows.first();
    let s_i = |col: &str| -> i64 {
        s.and_then(|r| r.try_get::<Option<i32>, _>(col).ok().flatten())
            .map(|v| v as i64)
            .unwrap_or(0)
    };

    Ok(Json(json!({
        "items": items,
        "summary": {
            "total": s_i("total"),
            "newCount": s_i("new_count"),
            "contactedCount": s_i("contacted_count"),
            "qualifiedCount": s_i("qualified_count"),
            "wonCount": s_i("won_count"),
            "invalidCount": s_i("invalid_count"),
            "highIntentCount": s_i("high_intent_count"),
            "cleanedCount": s_i("cleaned_count"),
            "pendingCleanCount": s_i("pending_clean_count"),
            "needsReviewCount": s_i("needs_review_count"),
        }
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportQuery {
    #[serde(default)]
    site_id: Option<String>,
}

/// GET /api/v1/leads/export
async fn export_leads_csv(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
) -> Result<Response, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["read"]).await?;
    let site_id_param = query.site_id.clone();
    let site_valid = site_id_param
        .as_deref()
        .map(|s| !s.is_empty() && s != "all" && is_uuid_broad(s))
        .unwrap_or(false);

    let mut params: Vec<String> = vec![actor.tenant_id.as_str().to_string()];
    let mut where_parts: Vec<String> = vec!["l.tenant_id = $1::uuid".to_string()];
    if site_valid {
        params.push(site_id_param.clone().unwrap_or_default());
        where_parts.push(format!("l.site_id = ${}::uuid", params.len()));
    }
    let sql = format!(
        "SELECT l.id, s.name AS site_name, l.phone, l.wechat, l.name, l.company, l.city, l.email,
                l.budget, l.intent_level, l.lead_score, l.tags_json, l.clean_status, l.clean_notes,
                l.status, l.owner_name, l.capture_channel, l.entry_channel, l.submit_count,
                l.intent_summary, l.source_url, l.notes, l.custom_fields_json, l.created_at, l.updated_at
         FROM leads l
         JOIN sites s ON s.id = l.site_id
         WHERE {}
         ORDER BY l.updated_at DESC",
        where_parts.join(" AND ")
    );
    let mut q = sqlx::query(&sql);
    for p in &params {
        q = q.bind(p);
    }
    let rows = q.fetch_all(&state.db).await.map_err(internal_err)?;

    let status_labels = [
        ("new", "待回电"),
        ("contacted", "已联系"),
        ("qualified", "高意向"),
        ("closed", "已成交/归档"),
        ("invalid", "无效/过滤"),
    ];
    let clean_labels = [
        ("pending", "待清洗"),
        ("cleaned", "AI已清洗"),
        ("needs_review", "待复核"),
        ("invalid", "疑似无效"),
    ];
    let channel_labels = [
        ("inline_card", "内联留电卡"),
        ("chat_auto_extract", "对话自动识别"),
        ("quick_button", "快捷预约按钮"),
        ("standalone_bar", "独立页极速留电"),
        ("webhook_ingest", "外部表单/Agent接入"),
        ("ai_paste", "AI文本解析录入"),
        ("manual", "人工录入"),
    ];
    let entry_labels = [
        ("widget_embedded", "页内悬浮窗"),
        ("widget_redirect", "官网跳独立页"),
        ("widget_popout", "浮窗切独立页"),
        ("standalone_direct", "独立页直链"),
        ("faq_portal", "FAQ帮助中心"),
    ];
    let lookup = |labels: &[(&str, &str)], key: &str| -> Option<String> {
        labels
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| (*v).to_string())
    };

    let mut custom_keys: Vec<String> = Vec::new();
    for r in &rows {
        if let Some(Value::Object(cf)) = opt_json(r, "custom_fields_json") {
            for k in cf.keys() {
                if !custom_keys.iter().any(|x| x == k) {
                    custom_keys.push(k.clone());
                }
            }
        }
    }

    let mut header_cells: Vec<String> = vec![
        "所属站点".into(),
        "手机号".into(),
        "微信号".into(),
        "称呼".into(),
        "公司/机构".into(),
        "城市".into(),
        "邮箱".into(),
        "预算/规模".into(),
        "意向等级".into(),
        "AI评分".into(),
        "标签".into(),
        "清洗状态".into(),
        "AI清洗说明".into(),
        "跟进状态".into(),
        "负责人".into(),
        "获取渠道".into(),
        "入口形态".into(),
        "提交次数".into(),
        "AI结构化需求摘要".into(),
        "来源页面".into(),
        "跟进备注".into(),
    ];
    for k in &custom_keys {
        header_cells.push(format!("自定义:{k}"));
    }
    header_cells.push("首次留资时间".into());
    header_cells.push("最近更新时间".into());

    let mut lines: Vec<String> = Vec::new();
    lines.push(
        header_cells
            .iter()
            .map(|c| csv_safe_cell_str(c))
            .collect::<Vec<_>>()
            .join(","),
    );

    for r in &rows {
        let cf = opt_json(r, "custom_fields_json")
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({}));
        let cf_obj = cf.as_object();
        let tags_text = match opt_json(r, "tags_json") {
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|x| js_nil_to_string(Some(x)))
                .collect::<Vec<_>>()
                .join(" / "),
            _ => String::new(),
        };
        let raw_status = str_col(r, "status");
        let status_cell = lookup(&status_labels, &raw_status).unwrap_or(raw_status);
        let raw_clean = str_col(r, "clean_status");
        let clean_cell = lookup(&clean_labels, &raw_clean).unwrap_or(raw_clean);
        let raw_channel = str_col(r, "capture_channel");
        let channel_cell = lookup(&channel_labels, &raw_channel).unwrap_or(raw_channel);
        let raw_entry = str_col(r, "entry_channel");
        let entry_key = if raw_entry.is_empty() {
            "widget_embedded".to_string()
        } else {
            raw_entry.clone()
        };
        let entry_cell = lookup(&entry_labels, &entry_key).unwrap_or_else(|| {
            if raw_entry.is_empty() {
                "页内悬浮窗".to_string()
            } else {
                raw_entry
            }
        });

        let score_cell = row_i32_opt(r, "lead_score").unwrap_or(60).to_string();
        let submit_cell = row_i32_opt(r, "submit_count").unwrap_or(1).to_string();
        let created_cell = opt_dt(r, "created_at")
            .map(iso_utc)
            .unwrap_or_default();
        let updated_cell = opt_dt(r, "updated_at")
            .map(iso_utc)
            .unwrap_or_default();

        let mut cells: Vec<String> = vec![
            str_col(r, "site_name"),
            str_col(r, "phone"),
            str_col(r, "wechat"),
            str_col(r, "name"),
            str_col(r, "company"),
            str_col(r, "city"),
            str_col(r, "email"),
            str_col(r, "budget"),
            nonempty_or(opt_str(r, "intent_level"), "B"),
            score_cell,
            tags_text,
            clean_cell,
            str_col(r, "clean_notes"),
            status_cell,
            str_col(r, "owner_name"),
            channel_cell,
            entry_cell,
            submit_cell,
            str_col(r, "intent_summary"),
            str_col(r, "source_url"),
            str_col(r, "notes"),
        ];
        for k in &custom_keys {
            let val = cf_obj
                .and_then(|o| o.get(k))
                .map(|v| js_nil_to_string(Some(v)))
                .unwrap_or_default();
            cells.push(val);
        }
        cells.push(created_cell);
        cells.push(updated_cell);

        lines.push(
            cells
                .iter()
                .map(|c| csv_safe_cell_str(c))
                .collect::<Vec<_>>()
                .join(","),
        );
    }

    let audit_meta = json!({
        "siteId": site_id_param
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "all".to_string()),
        "count": rows.len(),
    });
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "leads.export",
        "lead",
        None,
        &format!("导出线索 CSV（共 {} 条）", rows.len()),
        Some(&audit_meta),
        None,
    )
    .await;

    let csv = format!("\u{feff}{}", lines.join("\r\n"));
    let date = Utc::now().format("%Y-%m-%d");
    let filename = format!("smart-leads-{date}.csv");
    let mut resp = (StatusCode::OK, csv).into_response();
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        resp.headers_mut().insert(CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

fn row_i32_opt(r: &sqlx::postgres::PgRow, col: &str) -> Option<i32> {
    r.try_get::<Option<i32>, _>(col).ok().flatten()
}

/// GET /api/v1/leads/:id
async fn get_lead_detail(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = require_actor(&state, &headers, &peer, &["read"]).await?;
    if !is_uuid_broad(&id) {
        return Err(ApiError::BadRequest("Invalid lead id".into()));
    }
    let lead_uuid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("Invalid lead id".into()))?;
    let item = get_lead_with_site_row(&state.db, _actor.tenant_id.as_str(), lead_uuid)
        .await
        .map_err(internal_err)?;
    let Some(item) = item else {
        return Err(ApiError::NotFound("Lead not found".into()));
    };

    let site_id = item
        .get("siteId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let (_, custom_fields) = get_site_custom_field_defs(&state.db, _actor.tenant_id.as_str(), &site_id).await?;
    let custom_field_defs =
        serde_json::to_value(&custom_fields).unwrap_or_else(|_| json!([]));

    let act_rows = sqlx::query(
        "SELECT id, activity_type, actor_label, summary, detail_json, created_at
         FROM lead_activities
         WHERE lead_id = $1 AND tenant_id = $2::uuid
         ORDER BY created_at DESC
         LIMIT 50",
    )
    .bind(lead_uuid)
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(internal_err)?;

    let activities: Vec<Value> = act_rows
        .iter()
        .map(|a| {
            let detail = opt_json(a, "detail_json")
                .filter(|v| js_truthy(Some(v)))
                .unwrap_or_else(|| json!({}));
            json!({
                "id": uuid_to_json(opt_uuid_val(a, "id")),
                "activityType": str_col(a, "activity_type"),
                "actorLabel": nonempty_or(opt_str(a, "actor_label"), "system"),
                "summary": nonempty_or(opt_str(a, "summary"), ""),
                "detail": detail,
                "createdAt": iso_opt_json(opt_dt(a, "created_at")),
            })
        })
        .collect();

    let lead_insight = match item.get("conversationId").and_then(|v| v.as_str()) {
        Some(cid) if !cid.is_empty() => crate::evolution::get_insight_for_conversation(
            &state.db,
            _actor.tenant_id.as_str(),
            cid,
        )
        .await
        .unwrap_or(None)
        .unwrap_or(Value::Null),
        _ => Value::Null,
    };
    Ok(Json(json!({
        "item": item,
        "leadInsight": lead_insight,
        "customFieldDefs": custom_field_defs,
        "activities": activities,
    })))
}

async fn get_site_custom_field_defs(
    pool: &PgPool,
    tenant_id: &str,
    site_id: &str,
) -> Result<(String, Vec<LeadCustomField>), ApiError> {
    let row = sqlx::query(
        "SELECT name, chat_mode, marketing_config_json FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(site_id)
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .map_err(internal_err)?;
    let Some(row) = row else {
        return Ok(("AIChat".to_string(), Vec::new()));
    };
    let name = str_col(&row, "name");
    let chat_mode_raw = opt_str(&row, "chat_mode").map(Value::String);
    let chat_mode = normalize_chat_mode(chat_mode_raw.as_ref());
    let marketing = opt_json(&row, "marketing_config_json");
    let cfg = normalize_marketing_config(marketing.as_ref(), &name, chat_mode);
    Ok((name, cfg.lead_form_config.custom_fields))
}

/// POST /api/v1/leads/parse-preview
async fn parse_preview(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let _actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    let body_value = parse_json_body(&body)?;
    let d = parse_parse_preview(&body_value).map_err(zod_bad_request)?;

    let mut site_name = "AIChat".to_string();
    let mut custom_field_defs: Vec<LeadCustomField> = Vec::new();
    if let Some(sid) = &d.site_id {
        let (name, defs) = get_site_custom_field_defs(&state.db, _actor.tenant_id.as_str(), sid).await?;
        site_name = name;
        custom_field_defs = defs;
    }

    let mut messages: Vec<Value> = Vec::new();
    if let Some(cid) = &d.conversation_id {
        let msg_rows = sqlx::query(
            "SELECT sender_type, content, internal_note
             FROM messages WHERE conversation_id = $1::uuid AND internal_note = FALSE
             ORDER BY created_at ASC LIMIT 24",
        )
        .bind(cid)
        .fetch_all(&state.db)
        .await
        .map_err(internal_err)?;
        for m in &msg_rows {
            messages.push(json!({
                "senderType": str_col(m, "sender_type"),
                "content": str_col(m, "content"),
                "internalNote": opt_bool(m, "internal_note").unwrap_or(false),
            }));
        }
    }

    let defs: Vec<LeadFieldDef> = custom_field_defs
        .iter()
        .map(|f| LeadFieldDef {
            key: f.key.clone(),
            label: f.label.clone(),
            type_: f.field_type.clone(),
            options: f.options.clone().unwrap_or_default(),
            required: f.required,
            extraction_hint: f.extraction_hint.clone(),
        })
        .collect();

    let req = LeadCleanRequest {
        tenant_id: _actor.tenant_id.as_str().to_string(),
        site_id: d.site_id.clone(),
        site_name,
        raw_text: d.raw_text.clone(),
        raw_form: d
            .raw_form
            .clone()
            .map(Value::Object)
            .unwrap_or_else(|| json!({})),
        messages,
        existing_lead: json!({}),
        custom_field_defs: defs,
    };
    let result = clean_lead_structured(&req, &state.ai).await;
    Ok(Json(json!({ "result": result })))
}

fn upsert_error_to_api(e: sqlx::Error) -> ApiError {
    match e {
        sqlx::Error::Protocol(msg) => ApiError::BadRequest(msg),
        other => ApiError::Internal(other.to_string()),
    }
}

/// POST /api/v1/leads
async fn create_lead(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    let body_value = parse_json_body(&body)?;
    let d = parse_create_lead(&body_value).map_err(zod_bad_request)?;

    let site = sqlx::query("SELECT id, name FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid")
        .bind(&d.site_id)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
    let Some(site) = site else {
        return Err(ApiError::NotFound("Site not found".into()));
    };
    let site_id = opt_uuid_val(&site, "id").unwrap_or_default();
    let site_name = str_col(&site, "name");

    let capture_channel = match &d.raw_text {
        Some(rt) if !rt.is_empty() => "ai_paste".to_string(),
        _ => d.capture_channel.clone(),
    };
    let actor_label = if !actor.actor_label.is_empty() {
        actor.actor_label.clone()
    } else {
        "admin".to_string()
    };
    let params = UpsertLeadParams {
        site_id,
        site_name,
        conversation_id: None,
        visitor_id: None,
        phone: d.phone.clone(),
        wechat: d.wechat.clone(),
        name: d.name.clone(),
        company: d.company.clone(),
        email: d.email.clone(),
        city: d.city.clone(),
        budget: d.budget.clone(),
        source_url: d.source_url.clone(),
        capture_channel,
        entry_channel: None,
        intent_summary: d.intent_summary.clone(),
        custom_fields: d.custom_fields.clone(),
        raw_text: d.raw_text.clone(),
        raw_payload: None,
        notes: d.notes.clone(),
        actor_label: Some(actor_label),
        sync_clean: d.use_ai_clean,
        skip_clean: !d.use_ai_clean,
    };
    let item = upsert_lead(
        &state.db,
        &params,
        actor.tenant_id.as_str(),
        state.ai.clone(),
    )
    .await
    .map_err(upsert_error_to_api)?;

    let item_id = item
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let label = ["phone", "wechat", "name"]
        .iter()
        .find_map(|k| {
            item.get(*k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        })
        .or_else(|| item_id.clone())
        .unwrap_or_default();
    let ai_flag = if d.use_ai_clean { "是" } else { "否" };
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "leads.create",
        "lead",
        item_id.as_deref(),
        &format!("后台录入线索 {label}（AI清洗={ai_flag}）"),
        None,
        None,
    )
    .await;

    Ok(Json(json!({ "item": item })))
}

fn body_or_empty(v: &Value) -> Value {
    if js_truthy(Some(v)) {
        v.clone()
    } else {
        json!({})
    }
}

fn truthy_extra(extra: &Map<String, Value>, key: &str) -> Option<String> {
    match extra.get(key) {
        Some(v) if js_truthy(Some(v)) => Some(js_string(Some(v))),
        _ => None,
    }
}

fn pick_str(primary: Option<&String>, extra: &Map<String, Value>, key: &str) -> Option<String> {
    match primary {
        Some(s) if !s.is_empty() => Some(s.clone()),
        _ => truthy_extra(extra, key),
    }
}

/// POST /api/v1/leads/ingest  (@Public)
async fn public_ingest_lead(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let body_value = parse_json_body(&body)?;
    let d = parse_public_ingest(&body_value).map_err(zod_bad_request)?;

    let site = sqlx::query(
        "SELECT id, name, tenant_id FROM sites WHERE site_key = $1",
    )
    .bind(&d.site_key)
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(site) = site else {
        return Err(ApiError::NotFound("Site not found for siteKey".into()));
    };
    let site_id = opt_uuid_val(&site, "id").unwrap_or_default();
    let site_name = str_col(&site, "name");
    let site_tenant = opt_uuid_val(&site, "tenant_id")
        .map(|u| u.to_string())
        .unwrap_or_default();

    let ip = client_ip(&headers, &peer);
    let allowed = check_rate_limit(
        &state,
        &format!("lead_ingest:{}:{}", site_id, ip),
        30,
        60,
    )
    .await?;
    if !allowed {
        return Err(ApiError::TooManyRequests(
            "线索推送过于频繁，请稍后再试".into(),
        ));
    }

    let extra_form = d.form.clone().unwrap_or_default();
    let mut merged_custom = Map::new();
    if let Some(extra_cf) = extra_form.get("customFields").and_then(|v| v.as_object()) {
        for (k, v) in extra_cf {
            merged_custom.insert(k.clone(), v.clone());
        }
    }
    if let Some(cf) = &d.custom_fields {
        for (k, v) in cf {
            merged_custom.insert(k.clone(), v.clone());
        }
    }

    let phone = pick_str(d.phone.as_ref(), &extra_form, "phone");
    let wechat = pick_str(d.wechat.as_ref(), &extra_form, "wechat");
    let name = pick_str(d.name.as_ref(), &extra_form, "name");
    let company = pick_str(d.company.as_ref(), &extra_form, "company");
    let email = pick_str(d.email.as_ref(), &extra_form, "email");
    let city = pick_str(d.city.as_ref(), &extra_form, "city");
    let budget = pick_str(d.budget.as_ref(), &extra_form, "budget");
    let intent_summary = pick_str(d.intent_summary.as_ref(), &extra_form, "intentSummary");
    let source_url = pick_str(d.source_url.as_ref(), &extra_form, "sourceUrl");

    let params = UpsertLeadParams {
        site_id,
        site_name,
        conversation_id: None,
        visitor_id: None,
        phone,
        wechat,
        name,
        company,
        email,
        city,
        budget,
        source_url,
        capture_channel: "webhook_ingest".to_string(),
        entry_channel: None,
        intent_summary,
        custom_fields: Some(merged_custom),
        raw_text: d.raw_text.clone(),
        raw_payload: Some(Value::Object(extra_form.clone())),
        notes: None,
        actor_label: Some("外部表单/Agent接入".to_string()),
        sync_clean: d.sync_clean,
        skip_clean: false,
    };
    let item = upsert_lead(
        &state.db,
        &params,
        &site_tenant,
        state.ai.clone(),
    )
    .await
    .map_err(upsert_error_to_api)?;

    Ok(Json(json!({ "ok": true, "item": item })))
}

/// POST /api/v1/leads/batch-clean
async fn batch_clean_leads(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let body_value = parse_json_body(&body)?;
    let body_value = body_or_empty(&body_value);
    let d = parse_batch_clean(&body_value).map_err(zod_bad_request)?;

    let ids: Vec<String> = if let Some(lead_ids) = d.lead_ids.as_ref().filter(|v| !v.is_empty()) {
        lead_ids.clone()
    } else {
        let mut params: Vec<String> = vec![actor.tenant_id.as_str().to_string()];
        let mut where_parts: Vec<String> = vec!["tenant_id = $1::uuid".to_string()];
        if let Some(sid) = &d.site_id {
            params.push(sid.clone());
            where_parts.push(format!("site_id = ${}::uuid", params.len()));
        }
        if d.only_pending {
            where_parts.push("clean_status IN ('pending', 'needs_review')".to_string());
        }
        let sql = format!(
            "SELECT id FROM leads WHERE {} ORDER BY updated_at DESC LIMIT 20",
            where_parts.join(" AND ")
        );
        let mut q = sqlx::query(&sql);
        for p in &params {
            q = q.bind(p);
        }
        let rows = q.fetch_all(&state.db).await.map_err(internal_err)?;
        rows.iter()
            .filter_map(|r| opt_uuid_val(r, "id").map(|u| u.to_string()))
            .collect()
    };

    let actor_label = if !actor.actor_label.is_empty() {
        actor.actor_label.clone()
    } else {
        "批量 AI 清洗".to_string()
    };
    let mut cleaned_count = 0usize;
    let mut errors: Vec<Value> = Vec::new();
    for id in &ids {
        let lead_uuid = match Uuid::parse_str(id) {
            Ok(u) => u,
            Err(_) => {
                errors.push(json!({"id": id, "error": "Invalid uuid"}));
                continue;
            }
        };
        match clean_lead_by_id(
            &state.db,
            &state.ai,
            lead_uuid,
            &actor_label,
            "",
            actor.tenant_id.as_str(),
        )
        .await
        {
            Ok(_) => cleaned_count += 1,
            Err(e) => {
                let msg = match &e {
                    sqlx::Error::Protocol(m) => m.clone(),
                    other => other.to_string(),
                };
                errors.push(json!({"id": id, "error": msg}));
            }
        }
    }

    let meta = json!({
        "total": ids.len(),
        "cleanedCount": cleaned_count,
        "errors": errors,
    });
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "leads.batch_clean",
        "lead",
        None,
        &format!(
            "批量执行 AI 线索结构化清洗（成功 {cleaned_count}/{} 条）",
            ids.len()
        ),
        Some(&meta),
        None,
    )
    .await;

    Ok(Json(json!({
        "total": ids.len(),
        "cleanedCount": cleaned_count,
        "errors": errors,
    })))
}

/// POST /api/v1/leads/:id/clean
async fn clean_single_lead(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    if !is_uuid_broad(&id) {
        return Err(ApiError::BadRequest("Invalid lead id".into()));
    }
    let lead_uuid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("Invalid lead id".into()))?;
    let actor_label = if !actor.actor_label.is_empty() {
        actor.actor_label.clone()
    } else {
        "手动触发 AI 清洗".to_string()
    };
    let item = match clean_lead_by_id(
        &state.db,
        &state.ai,
        lead_uuid,
        &actor_label,
        "",
        actor.tenant_id.as_str(),
    )
    .await
    {
        Ok(v) => v,
        Err(sqlx::Error::Protocol(msg)) if msg == "Lead not found" => {
            return Err(ApiError::NotFound("Lead not found".into()))
        }
        Err(other) => return Err(internal_err(other)),
    };
    let label = item
        .as_ref()
        .and_then(|it| {
            ["phone", "wechat"].iter().find_map(|k| {
                it.get(*k)
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
        })
        .unwrap_or_else(|| id.clone());
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "leads.clean",
        "lead",
        Some(&id),
        &format!("触发单条线索 AI 结构化清洗（{label}）"),
        None,
        None,
    )
    .await;
    Ok(Json(json!({ "item": item })))
}

/// PATCH /api/v1/leads/:id
async fn update_lead(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    if !is_uuid_broad(&id) {
        return Err(ApiError::BadRequest("Invalid lead id".into()));
    }
    let lead_uuid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("Invalid lead id".into()))?;
    let body_value = parse_json_body(&body)?;
    let d = parse_update_lead(&body_value).map_err(zod_bad_request)?;

    let cur = sqlx::query(
        "SELECT id, site_id, conversation_id, visitor_id, phone, wechat, name, company, email,
                city, budget, intent_summary, intent_level, lead_score, tags_json,
                custom_fields_json, clean_status, owner_name, next_follow_up_at, status, notes
         FROM leads WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(lead_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(cur) = cur else {
        return Err(ApiError::NotFound("Lead not found".into()));
    };

    let cur_site_id = opt_uuid_val(&cur, "site_id").unwrap_or_default();
    let cur_conversation_id = opt_uuid_val(&cur, "conversation_id");
    let cur_visitor_id = opt_uuid_val(&cur, "visitor_id");
    let cur_phone = str_col(&cur, "phone");
    let cur_wechat = str_col(&cur, "wechat");
    let cur_status = str_col(&cur, "status");
    let cur_notes = str_col(&cur, "notes");
    let cur_name = str_col(&cur, "name");
    let cur_company = str_col(&cur, "company");
    let cur_email = str_col(&cur, "email");
    let cur_city = str_col(&cur, "city");
    let cur_budget = str_col(&cur, "budget");
    let cur_intent_summary = str_col(&cur, "intent_summary");
    let cur_intent_level = nonempty_or(opt_str(&cur, "intent_level"), "B");
    let cur_lead_score = row_i32_opt(&cur, "lead_score").unwrap_or(60);
    let cur_tags = opt_json(&cur, "tags_json").unwrap_or_else(|| json!([]));
    let cur_custom = opt_json(&cur, "custom_fields_json").unwrap_or_else(|| json!({}));
    let cur_clean_status = nonempty_or(opt_str(&cur, "clean_status"), "pending");
    let cur_owner_name = str_col(&cur, "owner_name");
    let cur_next_follow_up = opt_dt(&cur, "next_follow_up_at");

    let next_phone = match &d.phone {
        Some(raw) => {
            let norm = normalize_china_phone(Some(raw));
            if !norm.is_empty() {
                norm
            } else {
                raw.trim().to_string()
            }
        }
        None => cur_phone.clone(),
    };
    let next_wechat = match &d.wechat {
        Some(v) => v.trim().to_string(),
        None => cur_wechat.clone(),
    };
    let next_status = d.status.clone().unwrap_or_else(|| cur_status.clone());
    let next_notes = d.notes.clone().unwrap_or_else(|| cur_notes.clone());

    if !next_phone.is_empty() && next_phone != cur_phone {
        let dup = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM leads WHERE tenant_id = $1::uuid AND site_id = $2 AND phone = $3 AND id <> $4 LIMIT 1",
        )
        .bind(actor.tenant_id.as_str())
        .bind(cur_site_id)
        .bind(&next_phone)
        .bind(lead_uuid)
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
        if dup.is_some() {
            return Err(ApiError::BadRequest(
                "该站点已存在相同手机号的线索，无法重复修改".into(),
            ));
        }
    }
    if next_phone.is_empty() && !next_wechat.is_empty() && next_wechat != cur_wechat {
        let dup = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM leads WHERE tenant_id = $1::uuid AND site_id = $2 AND phone = '' AND wechat = $3 AND id <> $4 LIMIT 1",
        )
        .bind(actor.tenant_id.as_str())
        .bind(cur_site_id)
        .bind(&next_wechat)
        .bind(lead_uuid)
        .fetch_optional(&state.db)
        .await
        .map_err(internal_err)?;
        if dup.is_some() {
            return Err(ApiError::BadRequest(
                "该站点已存在相同微信号的线索，无法重复修改".into(),
            ));
        }
    }

    let next_name = match &d.name {
        Some(v) => v.trim().to_string(),
        None => cur_name.clone(),
    };
    let next_company = match &d.company {
        Some(v) => v.trim().to_string(),
        None => cur_company.clone(),
    };
    let next_email = match &d.email {
        Some(v) => v.trim().to_lowercase(),
        None => cur_email.clone(),
    };
    let next_city = match &d.city {
        Some(v) => v.trim().to_string(),
        None => cur_city.clone(),
    };
    let next_budget = match &d.budget {
        Some(v) => v.trim().to_string(),
        None => cur_budget.clone(),
    };
    let next_intent_summary = match &d.intent_summary {
        Some(v) => v.trim().to_string(),
        None => cur_intent_summary.clone(),
    };
    let next_intent_level = d
        .intent_level
        .clone()
        .unwrap_or_else(|| cur_intent_level.clone());
    let next_lead_score = d.lead_score.unwrap_or(cur_lead_score);
    let next_tags = match &d.tags {
        Some(tags) => Value::Array(tags.iter().cloned().map(Value::String).collect()),
        None => {
            if js_truthy(Some(&cur_tags)) {
                cur_tags.clone()
            } else {
                json!([])
            }
        }
    };
    let next_custom = match &d.custom_fields {
        Some(cf) => Value::Object(cf.clone()),
        None => {
            if js_truthy(Some(&cur_custom)) {
                cur_custom.clone()
            } else {
                json!({})
            }
        }
    };
    let next_clean_status = d
        .clean_status
        .clone()
        .unwrap_or_else(|| cur_clean_status.clone());
    let next_owner_name = match &d.owner_name {
        Some(v) => v.trim().to_string(),
        None => cur_owner_name.clone(),
    };
    let next_follow_up: Option<String> = match &d.next_follow_up_at {
        NullableStrField::Undefined => cur_next_follow_up.map(iso_utc),
        NullableStrField::Null => None,
        NullableStrField::Str(s) => {
            if s.is_empty() {
                None
            } else {
                Some(s.clone())
            }
        }
    };

    sqlx::query(
        "UPDATE leads
         SET status = $1,
             notes = $2,
             phone = $3,
             wechat = $4,
             name = $5,
             company = $6,
             email = $7,
             city = $8,
             budget = $9,
             intent_summary = $10,
             intent_level = $11,
             lead_score = $12,
             tags_json = $13::jsonb,
             custom_fields_json = $14::jsonb,
             clean_status = $15,
             owner_name = $16,
             next_follow_up_at = $17::text::timestamptz,
             updated_at = NOW()
         WHERE id = $18 AND tenant_id = $19::uuid",
    )
    .bind(&next_status)
    .bind(&next_notes)
    .bind(&next_phone)
    .bind(&next_wechat)
    .bind(&next_name)
    .bind(&next_company)
    .bind(&next_email)
    .bind(&next_city)
    .bind(&next_budget)
    .bind(&next_intent_summary)
    .bind(&next_intent_level)
    .bind(next_lead_score)
    .bind(next_tags.to_string())
    .bind(next_custom.to_string())
    .bind(&next_clean_status)
    .bind(&next_owner_name)
    .bind(&next_follow_up)
    .bind(lead_uuid)
    .bind(actor.tenant_id.as_str())
    .execute(&state.db)
    .await
    .map_err(internal_err)?;

    let actor_label = if !actor.actor_label.is_empty() {
        actor.actor_label.clone()
    } else {
        "admin".to_string()
    };

    if let Some(new_status) = d.status.as_deref() {
        if new_status != cur_status {
            if cur_conversation_id.is_some() || cur_visitor_id.is_some() {
                sqlx::query(
                    "UPDATE conversations c
                     SET lead_captured = EXISTS (
                       SELECT 1 FROM leads l
                       WHERE l.tenant_id = c.tenant_id
                         AND l.status != 'invalid'
                         AND (
                           l.conversation_id = c.id
                           OR (
                             l.visitor_id IS NOT NULL
                             AND l.visitor_id = c.visitor_id
                             AND l.site_id = c.site_id
                             AND l.created_at >= c.created_at - INTERVAL '2 hours'
                             AND l.created_at <= c.updated_at + INTERVAL '2 hours'
                           )
                         )
                     )
                     WHERE c.tenant_id = $1::uuid
                       AND (
                         ($2::uuid IS NOT NULL AND c.id = $2::uuid)
                         OR ($3::uuid IS NOT NULL AND c.visitor_id = $3::uuid AND c.site_id = $4::uuid)
                       )",
                )
                .bind(actor.tenant_id.as_str())
                .bind(cur_conversation_id)
                .bind(cur_visitor_id)
                .bind(cur_site_id)
                .execute(&state.db)
                .await
                .map_err(internal_err)?;
                crate::evolution::cleanup_invalid_insights_for_lead(
                    &state.db,
                    actor.tenant_id.as_str(),
                    Some(lead_uuid),
                    cur_conversation_id,
                    cur_visitor_id,
                    Some(cur_site_id),
                )
                .await
                .map_err(internal_err)?;
            }
            crate::leads::log_activity(
                &state.db,
                actor.tenant_id.as_str(),
                lead_uuid,
                "status_changed",
                &actor_label,
                &format!("跟进状态由「{cur_status}」更新为「{new_status}」"),
                json!({"from": cur_status, "to": new_status}),
            )
            .await;
        } else if let Some(notes_val) = d.notes.as_ref() {
            if *notes_val != cur_notes {
                let preview = js_slice(notes_val, 120);
                let shown = if preview.is_empty() {
                    "（已清空）".to_string()
                } else {
                    preview
                };
                crate::leads::log_activity(
                    &state.db,
                    actor.tenant_id.as_str(),
                    lead_uuid,
                    "note_added",
                    &actor_label,
                    &format!("更新跟进备注：{shown}"),
                    json!({}),
                )
                .await;
            } else {
                crate::leads::log_activity(
                    &state.db,
                    actor.tenant_id.as_str(),
                    lead_uuid,
                    "edited",
                    &actor_label,
                    "手动修订线索结构化档案字段",
                    json!({}),
                )
                .await;
            }
        } else {
            crate::leads::log_activity(
                &state.db,
                actor.tenant_id.as_str(),
                lead_uuid,
                "edited",
                &actor_label,
                "手动修订线索结构化档案字段",
                json!({}),
            )
            .await;
        }
    } else if let Some(notes_val) = d.notes.as_ref() {
        if *notes_val != cur_notes {
            let preview = js_slice(notes_val, 120);
            let shown = if preview.is_empty() {
                "（已清空）".to_string()
            } else {
                preview
            };
            crate::leads::log_activity(
                &state.db,
                actor.tenant_id.as_str(),
                lead_uuid,
                "note_added",
                &actor_label,
                &format!("更新跟进备注：{shown}"),
                json!({}),
            )
            .await;
        } else {
            crate::leads::log_activity(
                &state.db,
                actor.tenant_id.as_str(),
                lead_uuid,
                "edited",
                &actor_label,
                "手动修订线索结构化档案字段",
                json!({}),
            )
            .await;
        }
    } else {
        crate::leads::log_activity(
            &state.db,
            actor.tenant_id.as_str(),
            lead_uuid,
            "edited",
            &actor_label,
            "手动修订线索结构化档案字段",
            json!({}),
        )
        .await;
    }

    let item = get_lead_with_site_row(&state.db, actor.tenant_id.as_str(), lead_uuid)
        .await
        .map_err(internal_err)?;

    let label = if !next_phone.is_empty() {
        next_phone.clone()
    } else if !next_wechat.is_empty() {
        next_wechat.clone()
    } else {
        id.clone()
    };
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "leads.update",
        "lead",
        Some(&id),
        &format!("更新线索 {label}（状态：{next_status}）"),
        None,
        None,
    )
    .await;

    Ok(Json(json!({ "item": item })))
}

/// DELETE /api/v1/leads/:id
async fn delete_lead(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_actor(&state, &headers, &peer, &["ops:write"]).await?;
    if !is_uuid_broad(&id) {
        return Err(ApiError::BadRequest("Invalid lead id".into()));
    }
    let lead_uuid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("Invalid lead id".into()))?;

    let del_row = sqlx::query(
        "DELETE FROM leads WHERE id = $1 AND tenant_id = $2::uuid
         RETURNING phone, wechat, site_id, conversation_id, visitor_id",
    )
    .bind(lead_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(internal_err)?;
    let Some(del_row) = del_row else {
        return Err(ApiError::NotFound("Lead not found".into()));
    };
    let del_phone = str_col(&del_row, "phone");
    let del_wechat = str_col(&del_row, "wechat");
    let del_site_id = opt_uuid_val(&del_row, "site_id");
    let del_conversation_id = opt_uuid_val(&del_row, "conversation_id");
    let del_visitor_id = opt_uuid_val(&del_row, "visitor_id");

    if del_conversation_id.is_some() || del_visitor_id.is_some() {
        sqlx::query(
            "UPDATE conversations c
             SET lead_captured = EXISTS (
               SELECT 1 FROM leads l
               WHERE l.tenant_id = c.tenant_id
                 AND l.status != 'invalid'
                 AND (
                   l.conversation_id = c.id
                   OR (
                     l.visitor_id IS NOT NULL
                     AND l.visitor_id = c.visitor_id
                     AND l.site_id = c.site_id
                     AND l.created_at >= c.created_at - INTERVAL '2 hours'
                     AND l.created_at <= c.updated_at + INTERVAL '2 hours'
                   )
                 )
             )
             WHERE c.tenant_id = $1::uuid
               AND (
                 ($2::uuid IS NOT NULL AND c.id = $2::uuid)
                 OR ($3::uuid IS NOT NULL AND c.visitor_id = $3::uuid AND c.site_id = $4::uuid)
               )",
        )
        .bind(actor.tenant_id.as_str())
        .bind(del_conversation_id)
        .bind(del_visitor_id)
        .bind(del_site_id)
        .execute(&state.db)
        .await
        .map_err(internal_err)?;
        crate::evolution::cleanup_invalid_insights_for_lead(
            &state.db,
            actor.tenant_id.as_str(),
            None,
            del_conversation_id,
            del_visitor_id,
            del_site_id,
        )
        .await
        .map_err(internal_err)?;
    }

    let label = if !del_phone.is_empty() {
        del_phone
    } else if !del_wechat.is_empty() {
        del_wechat
    } else {
        id.clone()
    };
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "leads.delete",
        "lead",
        Some(&id),
        &format!("删除线索 {label}"),
        None,
        None,
    )
    .await;

    Ok(Json(json!({ "deleted": true, "id": id })))
}
