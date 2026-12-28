//! Port of apps/api/src/modules/faq.controller.ts and the admin routes of
//! apps/api/src/modules/faq-docs.controller.ts.

use crate::audit::{self, AuditActor};
use crate::auth::{client_ip, require_auth, Actor};
use crate::error::ApiError;
use crate::faq_markdown::render_safe_markdown_with_toc;
use crate::faq_portal::{
    get_platform_settings, load_all_sites, render_detail, DetailOptions, PortalOutcome,
    PortalRequestMeta, PortalSiteRecord,
};
use crate::faq_portal_config::{
    is_valid_theme_key, normalize_site_faq_config, sanitize_custom_css, FullFaqSettings,
    SiteFaqConfig, SiteFaqDomainInfo,
};
use crate::state::AppState;
use crate::util::{
    iso_utc, js_encode_uri_component, js_len, js_number, js_num_value, js_or, js_slice, js_string,
    js_truthy,
};
use crate::validation::{check_string, parse_object, type_name, ZodErrors};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/faq/candidates", get(list_candidates))
        .route("/api/v1/faq/generate-from-source", post(generate_from_source))
        .route(
            "/api/v1/faq/mine-from-conversations",
            post(mine_from_conversations),
        )
        .route(
            "/api/v1/faq/candidates/{id}",
            patch(update_candidate).delete(delete_candidate),
        )
        .route("/api/v1/faq/candidates/batch-publish", post(batch_publish))
        .route("/api/v1/faq/candidates/{id}/approve", post(approve_candidate))
        .route("/api/v1/faq/candidates/{id}/reject", post(reject_candidate))
        .route("/api/v1/faq/candidates/{id}/publish", post(publish_candidate))
        .route("/api/v1/faqs", get(list_faqs).post(create_faq))
        .route(
            "/api/v1/faqs/settings",
            get(get_faq_settings).put(update_faq_settings),
        )
        .route(
            "/api/v1/faqs/portal-preview-data",
            get(get_portal_preview_data),
        )
        .route("/api/v1/faqs/reviews/pending", get(list_pending_revisions))
        .route("/api/v1/faqs/jobs", get(list_faq_jobs))
        .route(
            "/api/v1/faqs/generate/from-question",
            post(generate_from_question),
        )
        .route("/api/v1/faqs/generate/batch", post(generate_batch))
        .route(
            "/api/v1/faqs/generate/from-conversation/{conversation_id}",
            post(generate_from_conversation),
        )
        .route(
            "/api/v1/faqs/generate/from-keyword/{keyword_id}",
            post(generate_from_keyword),
        )
        .route(
            "/api/v1/faqs/{id}",
            get(get_faq_detail).patch(update_faq).delete(delete_faq),
        )
        .route("/api/v1/faqs/{id}/export", get(export_faq))
        .route("/api/v1/faqs/{id}/publish", post(publish_faq))
        .route("/api/v1/faqs/{id}/archive", post(archive_faq))
        .route(
            "/api/v1/faqs/{id}/revisions/{rev_id}/approve",
            post(approve_revision),
        )
        .route(
            "/api/v1/faqs/{id}/revisions/{rev_id}/reject",
            post(reject_revision),
        )
        .route(
            "/api/v1/faqs/{id}/revisions/{rev_id}/rollback",
            post(rollback_revision),
        )
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn db_err(e: sqlx::Error) -> ApiError {
    ApiError::Internal(e.to_string())
}

fn parse_json_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

fn flatten_error(errs: ZodErrors) -> ApiError {
    ApiError::Raw {
        status: axum::http::StatusCode::BAD_REQUEST,
        body: errs.flatten(),
    }
}

fn parse_uuid_param(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw)
        .map_err(|_| ApiError::Internal("invalid input syntax for type uuid".into()))
}

async fn auth(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    peer: &SocketAddr,
    scopes: &[&str],
) -> Result<Actor, ApiError> {
    let ip = client_ip(headers, peer);
    require_auth(state.as_ref(), headers, scopes, &ip).await
}

fn actor_label_or(actor: &Actor, fallback: &str) -> String {
    if actor.actor_label.is_empty() {
        fallback.to_string()
    } else {
        actor.actor_label.clone()
    }
}

async fn audit_log(
    state: &AppState,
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

fn render_md_to_html(md: &str) -> String {
    render_safe_markdown_with_toc(md).0
}

/// JS `str.replace(/[#>*`\n]+/g, ' ')`
fn strip_md_runs(input: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for ch in input.chars() {
        if matches!(ch, '#' | '>' | '*' | '`' | '\n') {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            in_run = false;
            out.push(ch);
        }
    }
    out
}

fn sha1_hex(input: &str) -> String {
    let msg = input.as_bytes();
    let bit_len = (msg.len() as u64) * 8;
    let mut data = msg.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;
    for chunk in data.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = if i < 20 {
                ((b & c) | ((!b) & d), 0x5A827999u32)
            } else if i < 40 {
                (b ^ c ^ d, 0x6ED9EBA1u32)
            } else if i < 60 {
                ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32)
            } else {
                (b ^ c ^ d, 0xCA62C1D6u32)
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

fn base36(mut n: u128) -> String {
    const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(CHARS[(n % 36) as usize] as char);
        n /= 36;
    }
    buf.reverse();
    buf.into_iter().collect()
}

fn clean_preferred_slug(preferred: &str) -> String {
    let lower = preferred.to_lowercase();
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in lower.chars() {
        let is_allowed = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        if is_allowed {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    trimmed.chars().take(64).collect()
}

fn build_slug_candidate(input: &str, preferred_slug: Option<&str>) -> String {
    let clean_preferred = clean_preferred_slug(preferred_slug.unwrap_or(""));
    if !clean_preferred.is_empty() && clean_preferred.len() >= 4 {
        return clean_preferred;
    }
    let lower = input.to_lowercase();
    let hints: [(&[&str], &str); 12] = [
        (&["私有化", "部署", "本地化"], "private-deployment"),
        (&["多品牌", "多站点", "白标", "独立域名"], "multi-site-whitelabel"),
        (&["账单", "超额", "扣费", "减免", "计费"], "billing-overage-policy"),
        (&["发票", "专票", "开票"], "vat-invoice-guide"),
        (&["hmac", "验签", "签名", "身份认证"], "hmac-sha256-auth"),
        (&["429", "限流", "频控", "速率"], "api-rate-limit-429"),
        (&["spa", "next.js", "nextjs", "react", "路由", "上下文"], "spa-route-tracking"),
        (&["跨域", "白名单", "cors", "csp"], "cors-domain-whitelist"),
        (&["物流", "发货", "顺丰", "教材", "订单"], "order-logistics-tracking"),
        (&["退款", "七天", "无理由", "售后"], "seven-day-refund-policy"),
        (
            &["pdf", "知识库", "批量导入", "文档"],
            "knowledge-base-batch-import",
        ),
        (&["版本", "专业版", "企业版", "报价", "收费"], "pricing-plans-comparison"),
    ];
    let mut parts: Vec<String> = Vec::new();
    for (keys, token) in hints {
        if keys.iter().any(|k| lower.contains(k)) && !parts.iter().any(|p| p == token) {
            parts.push(token.to_string());
            if parts.len() >= 2 {
                break;
            }
        }
    }
    if parts.is_empty() {
        let mut words: Vec<String> = Vec::new();
        let mut cur = String::new();
        for ch in lower.chars() {
            if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
                cur.push(ch);
            } else {
                if cur.len() >= 2 {
                    words.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            }
        }
        if cur.len() >= 2 {
            words.push(cur);
        }
        for w in words.into_iter().take(4) {
            parts.push(w);
        }
    }
    let hash = sha1_hex(input);
    let short_hash = &hash[..6];
    let base = if !parts.is_empty() {
        format!("{}-{}", parts.join("-"), short_hash)
    } else {
        format!("faq-{short_hash}")
    };
    base.chars().take(72).collect()
}

async fn allocate_unique_slug(
    pool: &PgPool,
    tenant_id: &str,
    base_input: &str,
    preferred_slug: Option<&str>,
    exclude_id: Option<Uuid>,
) -> Result<String, ApiError> {
    let candidate = build_slug_candidate(base_input, preferred_slug);
    for attempt in 0..20 {
        let slug = if attempt == 0 {
            candidate.clone()
        } else {
            format!("{candidate}-{}", attempt + 1)
        };
        let exists: Option<Uuid> = if let Some(ex) = exclude_id {
            sqlx::query_scalar(
                "SELECT id FROM faq_documents WHERE tenant_id = $1::uuid AND slug = $2 AND id != $3",
            )
            .bind(tenant_id)
            .bind(&slug)
            .bind(ex)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?
        } else {
            sqlx::query_scalar(
                "SELECT id FROM faq_documents WHERE tenant_id = $1::uuid AND slug = $2",
            )
            .bind(tenant_id)
            .bind(&slug)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?
        };
        if exists.is_none() {
            return Ok(slug);
        }
    }
    let ts = Utc::now().timestamp_millis() as u128;
    Ok(format!("{candidate}-{}", base36(ts)))
}

fn split_markdown_into_chunks(text: &str, max_len: usize) -> Vec<String> {
    let mut paragraphs: Vec<String> = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\n' && bytes[i + 1] == b'\n' {
            let para = text[start..i].trim().to_string();
            if !para.is_empty() {
                paragraphs.push(para);
            }
            while i < bytes.len() && bytes[i] == b'\n' {
                i += 1;
            }
            start = i;
            continue;
        }
        i += 1;
    }
    if start <= text.len() {
        let para = text[start..].trim().to_string();
        if !para.is_empty() {
            paragraphs.push(para);
        }
    }
    let mut chunks: Vec<String> = Vec::new();
    for para in paragraphs {
        if js_len(&para) <= max_len {
            chunks.push(para);
        } else {
            let units: Vec<u16> = para.encode_utf16().collect();
            let mut pos = 0usize;
            while pos < units.len() {
                let end = (pos + max_len).min(units.len());
                chunks.push(String::from_utf16_lossy(&units[pos..end]));
                pos += max_len - 60;
            }
        }
    }
    if chunks.is_empty() {
        chunks.push(text.trim().to_string());
    }
    chunks
}

// ---------------------------------------------------------------------------
// Zod-compatible validation
// ---------------------------------------------------------------------------

fn is_zod_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if *c != b'-' {
                return false;
            }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn uuid_opt_field(
    obj: &Map<String, Value>,
    field: &str,
    required: bool,
    errs: &mut ZodErrors,
) -> Option<Uuid> {
    match obj.get(field) {
        None => {
            if required {
                errs.add_field(field, "Required");
            }
            None
        }
        Some(Value::String(s)) => {
            if is_zod_uuid(s) {
                Uuid::parse_str(s).ok()
            } else {
                errs.add_field(field, "Invalid uuid");
                None
            }
        }
        Some(other) => {
            errs.add_field(
                field,
                format!("Expected string, received {}", type_name(other)),
            );
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum NullableUuidField {
    Missing,
    Null,
    Value(Uuid),
}

fn nullable_uuid_field(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> NullableUuidField {
    match obj.get(field) {
        None => NullableUuidField::Missing,
        Some(Value::Null) => NullableUuidField::Null,
        Some(Value::String(s)) => {
            if is_zod_uuid(s) {
                match Uuid::parse_str(s) {
                    Ok(u) => NullableUuidField::Value(u),
                    Err(_) => {
                        errs.add_field(field, "Invalid uuid");
                        NullableUuidField::Missing
                    }
                }
            } else {
                errs.add_field(field, "Invalid uuid");
                NullableUuidField::Missing
            }
        }
        Some(other) => {
            errs.add_field(
                field,
                format!("Expected string, received {}", type_name(other)),
            );
            NullableUuidField::Missing
        }
    }
}

fn uuid_array_field(
    obj: &Map<String, Value>,
    field: &str,
    required: bool,
    errs: &mut ZodErrors,
) -> Option<Vec<Uuid>> {
    match obj.get(field) {
        None => {
            if required {
                errs.add_field(field, "Required");
            }
            None
        }
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            let mut ok = true;
            for item in items {
                match item {
                    Value::String(s) => {
                        if is_zod_uuid(s) {
                            match Uuid::parse_str(s) {
                                Ok(u) => out.push(u),
                                Err(_) => {
                                    errs.add_field(field, "Invalid uuid");
                                    ok = false;
                                }
                            }
                        } else {
                            errs.add_field(field, "Invalid uuid");
                            ok = false;
                        }
                    }
                    other => {
                        errs.add_field(
                            field,
                            format!("Expected string, received {}", type_name(other)),
                        );
                        ok = false;
                    }
                }
            }
            if ok {
                Some(out)
            } else {
                None
            }
        }
        Some(other) => {
            errs.add_field(
                field,
                format!("Expected array, received {}", type_name(other)),
            );
            None
        }
    }
}

fn string_array_field(
    obj: &Map<String, Value>,
    field: &str,
    required: bool,
    trim: bool,
    min: Option<(usize, Option<&str>)>,
    max: Option<(usize, Option<&str>)>,
    errs: &mut ZodErrors,
) -> Option<Vec<String>> {
    match obj.get(field) {
        None => {
            if required {
                errs.add_field(field, "Required");
            }
            None
        }
        Some(Value::Array(items)) => {
            let mut out = Vec::new();
            let mut ok = true;
            for item in items {
                match check_string(item, trim, min, max) {
                    Ok(s) => out.push(s),
                    Err(e) => {
                        errs.add_field(field, e);
                        ok = false;
                    }
                }
            }
            if ok {
                Some(out)
            } else {
                None
            }
        }
        Some(other) => {
            errs.add_field(
                field,
                format!("Expected array, received {}", type_name(other)),
            );
            None
        }
    }
}

fn enum_opt_field(
    obj: &Map<String, Value>,
    field: &str,
    allowed: &[&str],
    default: Option<&str>,
    required: bool,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => {
            if required {
                errs.add_field(field, "Required");
                None
            } else {
                default.map(|s| s.to_string())
            }
        }
        Some(Value::String(s)) => {
            if allowed.contains(&s.as_str()) {
                Some(s.clone())
            } else {
                let expected = allowed
                    .iter()
                    .map(|x| format!("'{x}'"))
                    .collect::<Vec<_>>()
                    .join(" | ");
                errs.add_field(
                    field,
                    format!("Invalid enum value. Expected {expected}, received '{s}'"),
                );
                None
            }
        }
        Some(other) => {
            let expected = allowed
                .iter()
                .map(|x| format!("'{x}'"))
                .collect::<Vec<_>>()
                .join(" | ");
            errs.add_field(
                field,
                format!("Expected {expected}, received {}", type_name(other)),
            );
            None
        }
    }
}

fn bool_opt_field(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<bool> {
    match obj.get(field) {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(other) => {
            errs.add_field(
                field,
                format!("Expected boolean, received {}", type_name(other)),
            );
            None
        }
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
        Some(other) => {
            errs.add_field(
                field,
                format!("Expected boolean, received {}", type_name(other)),
            );
            default
        }
    }
}

fn number_opt_field(
    obj: &Map<String, Value>,
    field: &str,
    int: bool,
    min: Option<f64>,
    max: Option<f64>,
    default: Option<f64>,
    required: bool,
    errs: &mut ZodErrors,
) -> Option<f64> {
    match obj.get(field) {
        None => {
            if required {
                errs.add_field(field, "Required");
                None
            } else {
                default
            }
        }
        Some(Value::Number(n)) => {
            let Some(f) = n.as_f64() else {
                errs.add_field(
                    field,
                    format!("Expected number, received {}", type_name(obj.get(field).unwrap())),
                );
                return None;
            };
            let mut ok = true;
            if int && f.fract() != 0.0 {
                errs.add_field(field, "Expected integer, received float");
                ok = false;
            }
            if let Some(m) = min {
                if f < m {
                    errs.add_field(
                        field,
                        format!(
                            "Number must be greater than or equal to {}",
                            crate::util::js_number_to_string(m)
                        ),
                    );
                    ok = false;
                }
            }
            if let Some(m) = max {
                if f > m {
                    errs.add_field(
                        field,
                        format!(
                            "Number must be less than or equal to {}",
                            crate::util::js_number_to_string(m)
                        ),
                    );
                    ok = false;
                }
            }
            if ok {
                Some(f)
            } else {
                None
            }
        }
        Some(other) => {
            errs.add_field(
                field,
                format!("Expected number, received {}", type_name(other)),
            );
            None
        }
    }
}

fn literal_301_302_field(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<u16> {
    let Some(v) = obj.get(field) else {
        return None;
    };
    match v {
        Value::Number(n) => match n.as_f64() {
            Some(f) if f == 301.0 => Some(301),
            Some(f) if f == 302.0 => Some(302),
            _ => {
                errs.add_field(field, "Invalid input");
                None
            }
        },
        _ => {
            errs.add_field(field, "Invalid input");
            None
        }
    }
}

struct GenerateFromSourceInput {
    source_id: Uuid,
    count: i64,
}

fn parse_generate_from_source(v: &Value) -> Result<GenerateFromSourceInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let source_id = uuid_opt_field(obj, "sourceId", true, &mut errs);
    let count = number_opt_field(obj, "count", true, Some(1.0), Some(20.0), Some(6.0), false, &mut errs);
    if errs.ok() {
        Ok(GenerateFromSourceInput {
            source_id: source_id.unwrap(),
            count: count.unwrap() as i64,
        })
    } else {
        Err(errs)
    }
}

struct MineConversationsInput {
    days: i64,
    site_id: Option<Uuid>,
    max_items: i64,
    conversation_ids: Option<Vec<Uuid>>,
}

fn parse_mine_conversations(v: &Value) -> Result<MineConversationsInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let days = number_opt_field(obj, "days", true, Some(1.0), Some(90.0), Some(14.0), false, &mut errs);
    let site_id = uuid_opt_field(obj, "siteId", false, &mut errs);
    let max_items = number_opt_field(
        obj,
        "maxItems",
        true,
        Some(1.0),
        Some(15.0),
        Some(8.0),
        false,
        &mut errs,
    );
    let conversation_ids = uuid_array_field(obj, "conversationIds", false, &mut errs);
    if errs.ok() {
        Ok(MineConversationsInput {
            days: days.unwrap() as i64,
            site_id,
            max_items: max_items.unwrap() as i64,
            conversation_ids,
        })
    } else {
        Err(errs)
    }
}

struct UpdateCandidateInput {
    question: Option<String>,
    similar_questions: Option<Vec<String>>,
    answer: Option<String>,
    audience: Option<String>,
    site_ids: Option<Vec<Uuid>>,
}

fn parse_update_candidate(v: &Value) -> Result<UpdateCandidateInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let question = string_field_opt_value(obj, "question", false, Some((2, None)), Some((500, None)), &mut errs);
    let similar_questions = string_array_field(obj, "similarQuestions", false, false, Some((1, None)), None, &mut errs);
    let answer = string_field_opt_value(obj, "answer", false, Some((2, None)), Some((4000, None)), &mut errs);
    let audience = enum_opt_field(
        obj,
        "audience",
        &["public", "authenticated", "vip"],
        None,
        false,
        &mut errs,
    );
    let site_ids = uuid_array_field(obj, "siteIds", false, &mut errs);
    if errs.ok() {
        Ok(UpdateCandidateInput {
            question,
            similar_questions,
            answer,
            audience,
            site_ids,
        })
    } else {
        Err(errs)
    }
}

fn string_field_opt_value(
    obj: &Map<String, Value>,
    field: &str,
    trim: bool,
    min: Option<(usize, Option<&str>)>,
    max: Option<(usize, Option<&str>)>,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => None,
        Some(v) => match check_string(v, trim, min, max) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

struct CreateFaqInput {
    site_id: Option<Uuid>,
    slug: Option<String>,
    question: String,
    summary: String,
    answer_md: String,
    category: String,
    keywords: Vec<String>,
    audience: String,
    status: String,
}

fn parse_create_faq(v: &Value) -> Result<CreateFaqInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let site_id = match nullable_uuid_field(obj, "siteId", &mut errs) {
        NullableUuidField::Value(u) => Some(u),
        _ => None,
    };
    let slug = string_field_opt_value(obj, "slug", false, None, Some((80, None)), &mut errs);
    let question = match obj.get("question") {
        None => {
            errs.add_field("question", "Required");
            None
        }
        Some(v) => match check_string(v, true, Some((3, None)), Some((240, None))) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("question", e);
                None
            }
        },
    };
    let summary = match obj.get("summary") {
        None => Some(String::new()),
        Some(v) => match check_string(v, false, None, Some((400, None))) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("summary", e);
                None
            }
        },
    };
    let answer_md = match obj.get("answerMd") {
        None => {
            errs.add_field("answerMd", "Required");
            None
        }
        Some(v) => match check_string(v, true, Some((5, None)), Some((50000, None))) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("answerMd", e);
                None
            }
        },
    };
    let category = match obj.get("category") {
        None => Some("常见问题".to_string()),
        Some(v) => match check_string(v, true, Some((1, None)), Some((60, None))) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("category", e);
                None
            }
        },
    };
    let keywords = match string_array_field(
        obj,
        "keywords",
        false,
        true,
        Some((1, None)),
        Some((80, None)),
        &mut errs,
    ) {
        Some(v) => v,
        None => {
            if obj.contains_key("keywords") {
                Vec::new()
            } else {
                Vec::new()
            }
        }
    };
    let audience = enum_opt_field(
        obj,
        "audience",
        &["public", "authenticated", "vip"],
        Some("public"),
        false,
        &mut errs,
    );
    let status = enum_opt_field(
        obj,
        "status",
        &["draft", "pending_review", "published", "archived"],
        Some("published"),
        false,
        &mut errs,
    );
    if errs.ok() {
        Ok(CreateFaqInput {
            site_id,
            slug,
            question: question.unwrap(),
            summary: summary.unwrap(),
            answer_md: answer_md.unwrap(),
            category: category.unwrap(),
            keywords,
            audience: audience.unwrap(),
            status: status.unwrap(),
        })
    } else {
        Err(errs)
    }
}

struct UpdateFaqInput {
    site_id: NullableUuidField,
    slug: Option<String>,
    question: Option<String>,
    summary: Option<String>,
    answer_md: Option<String>,
    category: Option<String>,
    keywords: Option<Vec<String>>,
    audience: Option<String>,
    status: Option<String>,
    change_summary: Option<String>,
}

fn parse_update_faq(v: &Value) -> Result<UpdateFaqInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let site_id = nullable_uuid_field(obj, "siteId", &mut errs);
    let slug = string_field_opt_value(obj, "slug", false, None, Some((80, None)), &mut errs);
    let question = match obj.get("question") {
        None => None,
        Some(v) => match check_string(v, true, Some((3, None)), Some((240, None))) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("question", e);
                None
            }
        },
    };
    let summary = match obj.get("summary") {
        None => None,
        Some(v) => match check_string(v, false, None, Some((400, None))) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("summary", e);
                None
            }
        },
    };
    let answer_md = match obj.get("answerMd") {
        None => None,
        Some(v) => match check_string(v, true, Some((5, None)), Some((50000, None))) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("answerMd", e);
                None
            }
        },
    };
    let category = match obj.get("category") {
        None => None,
        Some(v) => match check_string(v, true, Some((1, None)), Some((60, None))) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("category", e);
                None
            }
        },
    };
    let keywords = string_array_field(
        obj,
        "keywords",
        false,
        true,
        Some((1, None)),
        Some((80, None)),
        &mut errs,
    );
    let audience = enum_opt_field(
        obj,
        "audience",
        &["public", "authenticated", "vip"],
        None,
        false,
        &mut errs,
    );
    let status = enum_opt_field(
        obj,
        "status",
        &["draft", "pending_review", "published", "archived"],
        None,
        false,
        &mut errs,
    );
    let change_summary = string_field_opt_value(obj, "changeSummary", false, None, Some((400, None)), &mut errs);
    if errs.ok() {
        Ok(UpdateFaqInput {
            site_id,
            slug,
            question,
            summary,
            answer_md,
            category,
            keywords,
            audience,
            status,
            change_summary,
        })
    } else {
        Err(errs)
    }
}

struct DirectQuestionInput {
    site_id: Option<Uuid>,
    question_text: String,
}

fn parse_direct_question(v: &Value) -> Result<DirectQuestionInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let site_id = match nullable_uuid_field(obj, "siteId", &mut errs) {
        NullableUuidField::Value(u) => Some(u),
        _ => None,
    };
    let question_text = match obj.get("questionText") {
        None => {
            errs.add_field("questionText", "Required");
            None
        }
        Some(v) => match check_string(v, true, Some((3, None)), Some((2000, None))) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("questionText", e);
                None
            }
        },
    };
    if errs.ok() {
        Ok(DirectQuestionInput {
            site_id,
            question_text: question_text.unwrap(),
        })
    } else {
        Err(errs)
    }
}

struct BatchScanInput {
    limit: f64,
    force: bool,
    site_id: Option<Uuid>,
}

fn parse_batch_scan(v: &Value) -> Result<BatchScanInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let limit = number_opt_field(obj, "limit", false, Some(1.0), Some(50.0), Some(20.0), false, &mut errs);
    let force = bool_default_field(obj, "force", false, &mut errs);
    let site_id = uuid_opt_field(obj, "siteId", false, &mut errs);
    if errs.ok() {
        Ok(BatchScanInput {
            limit: limit.unwrap(),
            force,
            site_id,
        })
    } else {
        Err(errs)
    }
}

#[derive(Default)]
struct SettingsInput {
    module_enabled: Option<bool>,
    hide_menu_when_disabled: Option<bool>,
    public_portal_enabled: Option<bool>,
    global_hub_enabled: Option<bool>,
    disabled_portal_action: Option<String>,
    disabled_redirect_url: Option<String>,
    disabled_redirect_status: Option<u16>,
    cname_target: Option<String>,
    default_theme_key: Option<String>,
    auto_trigger_on_resolve: Option<bool>,
    auto_publish_enabled: Option<bool>,
    auto_publish_confidence: Option<f64>,
    require_review_for_updates: Option<bool>,
    duplicate_similarity_threshold: Option<f64>,
    sync_to_knowledge_base: Option<bool>,
}

fn parse_settings_input(v: &Value) -> Result<SettingsInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let module_enabled = bool_opt_field(obj, "moduleEnabled", &mut errs);
    let hide_menu_when_disabled = bool_opt_field(obj, "hideMenuWhenDisabled", &mut errs);
    let public_portal_enabled = bool_opt_field(obj, "publicPortalEnabled", &mut errs);
    let global_hub_enabled = bool_opt_field(obj, "globalHubEnabled", &mut errs);
    let disabled_portal_action = enum_opt_field(
        obj,
        "disabledPortalAction",
        &["not_found", "redirect", "maintenance"],
        None,
        false,
        &mut errs,
    );
    let disabled_redirect_url = string_field_opt_value(obj, "disabledRedirectUrl", false, None, Some((1000, None)), &mut errs);
    let disabled_redirect_status = literal_301_302_field(obj, "disabledRedirectStatus", &mut errs);
    let cname_target = string_field_opt_value(obj, "cnameTarget", false, None, Some((255, None)), &mut errs);
    let default_theme_key = string_field_opt_value(obj, "defaultThemeKey", false, Some((1, None)), Some((48, None)), &mut errs);
    let auto_trigger_on_resolve = bool_opt_field(obj, "autoTriggerOnResolve", &mut errs);
    let auto_publish_enabled = bool_opt_field(obj, "autoPublishEnabled", &mut errs);
    let auto_publish_confidence = number_opt_field(obj, "autoPublishConfidence", false, Some(0.5), Some(0.99), None, false, &mut errs);
    let require_review_for_updates = bool_opt_field(obj, "requireReviewForUpdates", &mut errs);
    let duplicate_similarity_threshold = number_opt_field(obj, "duplicateSimilarityThreshold", false, Some(0.35), Some(0.92), None, false, &mut errs);
    let sync_to_knowledge_base = bool_opt_field(obj, "syncToKnowledgeBase", &mut errs);
    if errs.ok() {
        Ok(SettingsInput {
            module_enabled,
            hide_menu_when_disabled,
            public_portal_enabled,
            global_hub_enabled,
            disabled_portal_action,
            disabled_redirect_url,
            disabled_redirect_status,
            cname_target,
            default_theme_key,
            auto_trigger_on_resolve,
            auto_publish_enabled,
            auto_publish_confidence,
            require_review_for_updates,
            duplicate_similarity_threshold,
            sync_to_knowledge_base,
        })
    } else {
        Err(errs)
    }
}

// ---------------------------------------------------------------------------
// Row helpers / structs
// ---------------------------------------------------------------------------

fn row_opt_dt(row: &PgRow, col: &str) -> Option<DateTime<Utc>> {
    row.try_get::<Option<DateTime<Utc>>, _>(col).ok().flatten()
}

fn opt_iso_val(row: &PgRow, col: &str) -> Value {
    match row_opt_dt(row, col) {
        Some(dt) => Value::String(iso_utc(dt)),
        None => Value::Null,
    }
}

fn uuid_val(v: Option<Uuid>) -> Value {
    match v {
        Some(u) => Value::String(u.to_string()),
        None => Value::Null,
    }
}

fn uuid_slice_json(v: &[Uuid]) -> Value {
    Value::Array(v.iter().map(|u| Value::String(u.to_string())).collect())
}

fn opt_string_val(row: &PgRow, col: &str) -> Value {
    match row.try_get::<Option<String>, _>(col).ok().flatten() {
        Some(s) if !s.is_empty() => Value::String(s),
        _ => Value::Null,
    }
}

fn req_string(row: &PgRow, col: &str) -> String {
    row.try_get::<Option<String>, _>(col).ok().flatten().unwrap_or_default()
}

fn opt_uuid_row(row: &PgRow, col: &str) -> Option<Uuid> {
    row.try_get::<Option<Uuid>, _>(col).ok().flatten()
}

fn int_row(row: &PgRow, col: &str, default: i32) -> i32 {
    row.try_get::<Option<i32>, _>(col).ok().flatten().unwrap_or(default)
}

const FAQ_DOC_SELECT: &str = "SELECT id, tenant_id, site_id, slug, question, summary, answer_md, answer_html, category, keywords, keyword_ids, audience, status, version, confidence::text AS confidence_text, source_conversation_ids, source_kb_ids, knowledge_source_id, storage_md_url, storage_html_url, question_hit_count, page_views, helpful_yes, helpful_no, embedding::text AS embedding_text, tsv::text AS tsv_text, published_at, created_at, updated_at FROM faq_documents";

#[derive(Clone)]
struct FaqDoc {
    id: Uuid,
    tenant_id: Uuid,
    site_id: Option<Uuid>,
    slug: String,
    question: String,
    summary: String,
    answer_md: String,
    answer_html: String,
    category: String,
    keywords: Vec<String>,
    keyword_ids: Vec<Uuid>,
    audience: String,
    status: String,
    version: i32,
    confidence_text: Option<String>,
    source_conversation_ids: Vec<Uuid>,
    source_kb_ids: Vec<Uuid>,
    knowledge_source_id: Option<Uuid>,
    storage_md_url: Option<String>,
    storage_html_url: Option<String>,
    question_hit_count: i32,
    page_views: i32,
    helpful_yes: i32,
    helpful_no: i32,
    embedding_text: Option<String>,
    tsv_text: Option<String>,
    published_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl FaqDoc {
    fn from_row(row: &PgRow) -> Self {
        Self {
            id: row.try_get::<Uuid, _>("id").unwrap_or_default(),
            tenant_id: row.try_get::<Uuid, _>("tenant_id").unwrap_or_default(),
            site_id: opt_uuid_row(row, "site_id"),
            slug: req_string(row, "slug"),
            question: req_string(row, "question"),
            summary: req_string(row, "summary"),
            answer_md: req_string(row, "answer_md"),
            answer_html: req_string(row, "answer_html"),
            category: req_string(row, "category"),
            keywords: row
                .try_get::<Option<Vec<String>>, _>("keywords")
                .ok()
                .flatten()
                .unwrap_or_default(),
            keyword_ids: row
                .try_get::<Option<Vec<Uuid>>, _>("keyword_ids")
                .ok()
                .flatten()
                .unwrap_or_default(),
            audience: req_string(row, "audience"),
            status: req_string(row, "status"),
            version: int_row(row, "version", 1),
            confidence_text: row
                .try_get::<Option<String>, _>("confidence_text")
                .ok()
                .flatten(),
            source_conversation_ids: row
                .try_get::<Option<Vec<Uuid>>, _>("source_conversation_ids")
                .ok()
                .flatten()
                .unwrap_or_default(),
            source_kb_ids: row
                .try_get::<Option<Vec<Uuid>>, _>("source_kb_ids")
                .ok()
                .flatten()
                .unwrap_or_default(),
            knowledge_source_id: opt_uuid_row(row, "knowledge_source_id"),
            storage_md_url: row
                .try_get::<Option<String>, _>("storage_md_url")
                .ok()
                .flatten(),
            storage_html_url: row
                .try_get::<Option<String>, _>("storage_html_url")
                .ok()
                .flatten(),
            question_hit_count: int_row(row, "question_hit_count", 1),
            page_views: int_row(row, "page_views", 0),
            helpful_yes: int_row(row, "helpful_yes", 0),
            helpful_no: int_row(row, "helpful_no", 0),
            embedding_text: row
                .try_get::<Option<String>, _>("embedding_text")
                .ok()
                .flatten(),
            tsv_text: row.try_get::<Option<String>, _>("tsv_text").ok().flatten(),
            published_at: row_opt_dt(row, "published_at"),
            created_at: row_opt_dt(row, "created_at").unwrap_or_else(Utc::now),
            updated_at: row_opt_dt(row, "updated_at").unwrap_or_else(Utc::now),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id.to_string(),
            "tenant_id": self.tenant_id.to_string(),
            "site_id": uuid_val(self.site_id),
            "slug": self.slug,
            "question": self.question,
            "summary": self.summary,
            "answer_md": self.answer_md,
            "answer_html": self.answer_html,
            "category": self.category,
            "keywords": self.keywords,
            "keyword_ids": uuid_slice_json(&self.keyword_ids),
            "audience": self.audience,
            "status": self.status,
            "version": self.version,
            "confidence": self.confidence_text.clone().unwrap_or_default(),
            "source_conversation_ids": uuid_slice_json(&self.source_conversation_ids),
            "source_kb_ids": uuid_slice_json(&self.source_kb_ids),
            "knowledge_source_id": uuid_val(self.knowledge_source_id),
            "storage_md_url": match &self.storage_md_url { Some(s) => Value::String(s.clone()), None => Value::Null },
            "storage_html_url": match &self.storage_html_url { Some(s) => Value::String(s.clone()), None => Value::Null },
            "question_hit_count": self.question_hit_count,
            "page_views": self.page_views,
            "helpful_yes": self.helpful_yes,
            "helpful_no": self.helpful_no,
            "embedding": match &self.embedding_text { Some(s) => Value::String(s.clone()), None => Value::Null },
            "tsv": match &self.tsv_text { Some(s) => Value::String(s.clone()), None => Value::Null },
            "published_at": match self.published_at { Some(d) => Value::String(iso_utc(d)), None => Value::Null },
            "created_at": iso_utc(self.created_at),
            "updated_at": iso_utc(self.updated_at),
        })
    }
}

async fn fetch_faq_doc(pool: &PgPool, id: Uuid, tenant_id: &str) -> Result<Option<FaqDoc>, ApiError> {
    let sql = format!("{FAQ_DOC_SELECT} WHERE id = $1 AND tenant_id = $2::uuid");
    let row = sqlx::query(&sql)
        .bind(id)
        .bind(tenant_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
    Ok(row.as_ref().map(FaqDoc::from_row))
}

const FAQ_REVISION_SELECT: &str = "SELECT id, tenant_id, faq_id, version, action, trigger_source, trigger_conversation_id, change_summary, prev_question, prev_answer_md, new_question, new_answer_md, diff_meta_json, status, created_by, created_at FROM faq_revisions";

#[derive(Clone)]
struct FaqRevision {
    id: Uuid,
    tenant_id: Uuid,
    faq_id: Uuid,
    version: i32,
    action: String,
    trigger_source: String,
    trigger_conversation_id: Option<Uuid>,
    change_summary: String,
    prev_question: Option<String>,
    prev_answer_md: Option<String>,
    new_question: String,
    new_answer_md: String,
    diff_meta_json: Value,
    status: String,
    created_by: String,
    created_at: DateTime<Utc>,
}

impl FaqRevision {
    fn from_row(row: &PgRow) -> Self {
        Self {
            id: row.try_get::<Uuid, _>("id").unwrap_or_default(),
            tenant_id: row.try_get::<Uuid, _>("tenant_id").unwrap_or_default(),
            faq_id: row.try_get::<Uuid, _>("faq_id").unwrap_or_default(),
            version: int_row(row, "version", 1),
            action: req_string(row, "action"),
            trigger_source: req_string(row, "trigger_source"),
            trigger_conversation_id: opt_uuid_row(row, "trigger_conversation_id"),
            change_summary: req_string(row, "change_summary"),
            prev_question: row.try_get::<Option<String>, _>("prev_question").ok().flatten(),
            prev_answer_md: row.try_get::<Option<String>, _>("prev_answer_md").ok().flatten(),
            new_question: req_string(row, "new_question"),
            new_answer_md: req_string(row, "new_answer_md"),
            diff_meta_json: row
                .try_get::<Option<Value>, _>("diff_meta_json")
                .ok()
                .flatten()
                .unwrap_or_else(|| json!({})),
            status: req_string(row, "status"),
            created_by: req_string(row, "created_by"),
            created_at: row_opt_dt(row, "created_at").unwrap_or_else(Utc::now),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id.to_string(),
            "tenant_id": self.tenant_id.to_string(),
            "faq_id": self.faq_id.to_string(),
            "version": self.version,
            "action": self.action,
            "trigger_source": self.trigger_source,
            "trigger_conversation_id": uuid_val(self.trigger_conversation_id),
            "change_summary": self.change_summary,
            "prev_question": match &self.prev_question { Some(s) => Value::String(s.clone()), None => Value::Null },
            "prev_answer_md": match &self.prev_answer_md { Some(s) => Value::String(s.clone()), None => Value::Null },
            "new_question": self.new_question,
            "new_answer_md": self.new_answer_md,
            "diff_meta_json": self.diff_meta_json,
            "status": self.status,
            "created_by": self.created_by,
            "created_at": iso_utc(self.created_at),
        })
    }
}

async fn fetch_revision(
    pool: &PgPool,
    revision_id: Uuid,
    faq_id: Uuid,
    tenant_id: &str,
) -> Result<Option<FaqRevision>, ApiError> {
    let sql = format!("{FAQ_REVISION_SELECT} WHERE id = $1 AND faq_id = $2 AND tenant_id = $3::uuid");
    let row = sqlx::query(&sql)
        .bind(revision_id)
        .bind(faq_id)
        .bind(tenant_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
    Ok(row.as_ref().map(FaqRevision::from_row))
}

const CANDIDATE_SELECT: &str = "SELECT id, site_ids, audience, question, similar_questions_json, answer, origin_type, origin_refs_json, duplicate_chunk_id, duplicate_score::text AS duplicate_score_text, status, published_source_id, reviewed_by, created_at, updated_at FROM faq_candidates";

#[derive(Clone)]
struct CandidateRow {
    id: Uuid,
    site_ids: Vec<Uuid>,
    audience: String,
    question: String,
    similar_questions_json: Value,
    answer: String,
    origin_type: String,
    origin_refs_json: Value,
    duplicate_chunk_id: Option<Uuid>,
    duplicate_score_text: Option<String>,
    status: String,
    published_source_id: Option<Uuid>,
    reviewed_by: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl CandidateRow {
    fn from_row(row: &PgRow) -> Self {
        Self {
            id: row.try_get::<Uuid, _>("id").unwrap_or_default(),
            site_ids: row
                .try_get::<Option<Vec<Uuid>>, _>("site_ids")
                .ok()
                .flatten()
                .unwrap_or_default(),
            audience: req_string(row, "audience"),
            question: req_string(row, "question"),
            similar_questions_json: row
                .try_get::<Option<Value>, _>("similar_questions_json")
                .ok()
                .flatten()
                .unwrap_or_else(|| json!([])),
            answer: req_string(row, "answer"),
            origin_type: req_string(row, "origin_type"),
            origin_refs_json: row
                .try_get::<Option<Value>, _>("origin_refs_json")
                .ok()
                .flatten()
                .unwrap_or_else(|| json!([])),
            duplicate_chunk_id: opt_uuid_row(row, "duplicate_chunk_id"),
            duplicate_score_text: row
                .try_get::<Option<String>, _>("duplicate_score_text")
                .ok()
                .flatten(),
            status: req_string(row, "status"),
            published_source_id: opt_uuid_row(row, "published_source_id"),
            reviewed_by: row
                .try_get::<Option<String>, _>("reviewed_by")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty()),
            created_at: row_opt_dt(row, "created_at").unwrap_or_else(Utc::now),
            updated_at: row_opt_dt(row, "updated_at").unwrap_or_else(Utc::now),
        }
    }
}

fn candidate_to_json(c: &CandidateRow) -> Value {
    let site_ids: Vec<Value> = c.site_ids.iter().map(|u| Value::String(u.to_string())).collect();
    let similar = if c.similar_questions_json.is_array() {
        c.similar_questions_json.clone()
    } else {
        json!([])
    };
    let origin_refs = if c.origin_refs_json.is_array() {
        c.origin_refs_json.clone()
    } else {
        json!([])
    };
    let dup_score = match &c.duplicate_score_text {
        Some(s) => match s.parse::<f64>() {
            Ok(f) => js_num_value(f),
            Err(_) => Value::Null,
        },
        None => Value::Null,
    };
    json!({
        "id": c.id.to_string(),
        "siteIds": site_ids,
        "audience": c.audience,
        "question": c.question,
        "similarQuestions": similar,
        "answer": c.answer,
        "originType": c.origin_type,
        "originRefs": origin_refs,
        "duplicateChunkId": uuid_val(c.duplicate_chunk_id),
        "duplicateScore": dup_score,
        "status": c.status,
        "publishedSourceId": uuid_val(c.published_source_id),
        "reviewedBy": match &c.reviewed_by { Some(s) => Value::String(s.clone()), None => Value::Null },
        "createdAt": iso_utc(c.created_at),
        "updatedAt": iso_utc(c.updated_at),
    })
}

async fn fetch_candidate(pool: &PgPool, tenant_id: &str, id: Uuid) -> Result<Option<CandidateRow>, ApiError> {
    let sql = format!("{CANDIDATE_SELECT} WHERE id = $1 AND tenant_id = $2::uuid");
    let row = sqlx::query(&sql)
        .bind(id)
        .bind(tenant_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
    Ok(row.as_ref().map(CandidateRow::from_row))
}

// ---------------------------------------------------------------------------
// Dynamic SQL params
// ---------------------------------------------------------------------------

enum SqlP {
    S(String),
    U(Uuid),
    UArr(Vec<Uuid>),
    I(i64),
}

fn bind_sql_params<'a>(
    mut q: sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments>,
    params: &'a [SqlP],
) -> sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments> {
    for p in params {
        q = match p {
            SqlP::S(s) => q.bind(s),
            SqlP::U(u) => q.bind(*u),
            SqlP::UArr(v) => q.bind(v),
            SqlP::I(i) => q.bind(*i),
        };
    }
    q
}

// ---------------------------------------------------------------------------
// FaqService helpers
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct SiteMeta {
    id: String,
    site_key: String,
    name: String,
    short_name: String,
    primary_faq_domain_url: Option<String>,
    portal_enabled: bool,
}

async fn load_site_map(pool: &PgPool, tenant_id: &str) -> Result<HashMap<String, SiteMeta>, ApiError> {
    let site_rows = sqlx::query(
        "SELECT id, site_key, name, allowed_domains, theme_json, faq_config_json
         FROM sites WHERE tenant_id = $1::uuid ORDER BY created_at ASC",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let dom_rows = sqlx::query(
        "SELECT site_id, domain, protocol, is_primary
         FROM site_faq_domains WHERE tenant_id = $1::uuid
         ORDER BY is_primary DESC, created_at ASC",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let mut primary_dom: HashMap<String, String> = HashMap::new();
    for d in &dom_rows {
        let sid = d
            .try_get::<Option<Uuid>, _>("site_id")
            .ok()
            .flatten()
            .map(|u| u.to_string())
            .unwrap_or_default();
        if !primary_dom.contains_key(&sid) {
            let domain = req_string(d, "domain");
            let protocol = if req_string(d, "protocol") == "http" {
                "http"
            } else {
                "https"
            };
            primary_dom.insert(sid, format!("{protocol}://{domain}"));
        }
    }
    let mut map = HashMap::new();
    for r in &site_rows {
        let sid = r
            .try_get::<Option<Uuid>, _>("id")
            .ok()
            .flatten()
            .map(|u| u.to_string())
            .unwrap_or_default();
        let name = req_string(r, "name");
        let theme = r
            .try_get::<Option<Value>, _>("theme_json")
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let theme_obj = theme.as_object();
        let short_name = theme_obj
            .map(|o| js_or(o.get("shortName"), &name))
            .unwrap_or_else(|| name.clone());
        let allowed: Vec<String> = r
            .try_get::<Option<Vec<String>>, _>("allowed_domains")
            .ok()
            .flatten()
            .unwrap_or_default();
        let domain0 = allowed.first().cloned().unwrap_or_default();
        let cfg_json: Option<Value> = r.try_get::<Option<Value>, _>("faq_config_json").ok().flatten();
        let cfg = normalize_site_faq_config(cfg_json.as_ref(), &name, &domain0, "default");
        map.insert(
            sid.clone(),
            SiteMeta {
                id: sid.clone(),
                site_key: req_string(r, "site_key"),
                name,
                short_name,
                primary_faq_domain_url: primary_dom.get(&sid).cloned(),
                portal_enabled: cfg.portal_enabled,
            },
        );
    }
    Ok(map)
}

async fn get_settings(state: &AppState) -> Result<FullFaqSettings, ApiError> {
    get_platform_settings(state).await.map_err(ApiError::Internal)
}

fn settings_to_json(s: &FullFaqSettings) -> Value {
    json!({
        "moduleEnabled": s.module_enabled,
        "hideMenuWhenDisabled": s.hide_menu_when_disabled,
        "publicPortalEnabled": s.public_portal_enabled,
        "globalHubEnabled": s.global_hub_enabled,
        "disabledPortalAction": s.disabled_portal_action,
        "disabledRedirectUrl": s.disabled_redirect_url,
        "disabledRedirectStatus": s.disabled_redirect_status,
        "cnameTarget": s.cname_target,
        "defaultThemeKey": s.default_theme_key,
        "autoTriggerOnResolve": s.auto_trigger_on_resolve,
        "autoPublishEnabled": s.auto_publish_enabled,
        "autoPublishConfidence": s.auto_publish_confidence,
        "requireReviewForUpdates": s.require_review_for_updates,
        "duplicateSimilarityThreshold": s.duplicate_similarity_threshold,
        "syncToKnowledgeBase": s.sync_to_knowledge_base,
    })
}

async fn put_text_object(state: &AppState, key: &str, content: &str) -> Result<String, ApiError> {
    let root = crate::storage::resolve_root(&state.cfg.storage_dir);
    let abs = crate::storage::join_key(&root, key)
        .map_err(|_| ApiError::Internal("Invalid storage key".into()))?;
    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    tokio::fs::write(&abs, content.as_bytes())
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(format!("local://{key}"))
}

async fn render_faq_detail_html(state: &AppState, tenant_id: &str, slug: &str) -> Option<String> {
    let platform = get_platform_settings(state).await.ok()?;
    let all_sites = load_all_sites(state, &platform, tenant_id).await.ok()?;
    let req_meta = PortalRequestMeta {
        mode: "global_hub".to_string(),
        host: "127.0.0.1:8788".to_string(),
        protocol: "http".to_string(),
        request_path: format!("/faq/p/{}", js_encode_uri_component(slug)),
        query_string: String::new(),
    };
    let options = DetailOptions {
        increment_views: false,
        allow_non_public: true,
        skip_access_check: true,
    };
    match render_detail(state, &req_meta, None, slug, &platform, &all_sites, &options)
        .await
        .ok()?
    {
        PortalOutcome::Html { html, .. } => Some(html),
        _ => None,
    }
}

async fn archive_faq_artifacts(state: &AppState, tenant_id: &str, faq_id: Uuid) -> (Option<String>, Option<String>) {
    let Ok(Some(faq)) = fetch_faq_doc(&state.db, faq_id, tenant_id).await else {
        return (None, None);
    };
    let Ok(site_map) = load_site_map(&state.db, tenant_id,).await else {
        return (None, None);
    };
    let site_segment = faq
        .site_id
        .and_then(|sid| site_map.get(&sid.to_string()))
        .map(|s| s.site_key.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "global".to_string());
    let title_escaped = faq.question.replace('"', "\\\"");
    let keywords_json = serde_json::to_string(&faq.keywords).unwrap_or_else(|_| "[]".to_string());
    let updated_iso = iso_utc(faq.updated_at);
    let summary_line = if !faq.summary.is_empty() {
        format!("> {}\n", faq.summary)
    } else {
        String::new()
    };
    let md_lines: Vec<String> = vec![
        "---".to_string(),
        format!("title: \"{title_escaped}\""),
        format!("slug: \"{}\"", faq.slug),
        format!("category: \"{}\"", faq.category),
        format!("audience: \"{}\"", faq.audience),
        format!("version: {}", faq.version),
        format!("keywords: {keywords_json}"),
        format!("updatedAt: \"{updated_iso}\""),
        "---".to_string(),
        String::new(),
        format!("# {}", faq.question),
        String::new(),
        summary_line,
        faq.answer_md.clone(),
    ];
    let md_content = md_lines.join("\n");
    let full_html = render_faq_detail_html(state, tenant_id, &faq.slug).await;

    let mut md_url: Option<String> = None;
    let mut html_url: Option<String> = None;
    let work: Result<(), ApiError> = async {
        md_url = Some(
            put_text_object(
                state,
                &format!("faqs/{site_segment}/{}.md", faq.slug),
                &md_content,
            )
            .await?,
        );
        if let Some(html) = &full_html {
            html_url = Some(
                put_text_object(
                    state,
                    &format!("faqs/{site_segment}/{}.html", faq.slug),
                    html,
                )
                .await?,
            );
        }
        sqlx::query(
            "UPDATE faq_documents SET storage_md_url = $1, storage_html_url = $2 WHERE id = $3",
        )
        .bind(&md_url)
        .bind(&html_url)
        .bind(faq_id)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
        Ok(())
    }
    .await;
    let _ = work; // MinIO/local archival is best-effort
    (md_url, html_url)
}

async fn remove_faq_from_knowledge_base(
    state: &AppState,
    tenant_id: &str,
    faq_id: Uuid,
    knowledge_source_id: Option<Uuid>,
) -> Result<(), ApiError> {
    let Some(sid) = knowledge_source_id else {
        return Ok(());
    };
    sqlx::query("DELETE FROM knowledge_sources WHERE id = $1 AND tenant_id = $2::uuid")
        .bind(sid)
        .bind(tenant_id)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    sqlx::query("UPDATE faq_documents SET knowledge_source_id = NULL WHERE id = $1")
        .bind(faq_id)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    Ok(())
}

async fn sync_faq_to_knowledge_base(
    state: &AppState,
    tenant_id: &str,
    faq_id: Uuid,
) -> Result<Option<String>, ApiError> {
    let Some(faq) = fetch_faq_doc(&state.db, faq_id, tenant_id).await? else {
        return Ok(None);
    };
    if faq.status != "published" {
        remove_faq_from_knowledge_base(state, tenant_id, faq_id, faq.knowledge_source_id).await?;
        return Ok(None);
    }
    let site_ids: Vec<Uuid> = faq.site_id.into_iter().collect();
    let title = format!("FAQ：{}", faq.question);
    let public_url = format!("/faq/p/{}", faq.slug);
    let combined_content = format!(
        "问题：{}\n\n摘要：{}\n\n{}",
        faq.question, faq.summary, faq.answer_md
    );
    let chunks = split_markdown_into_chunks(&combined_content, 420);

    let mut kb_source_id = faq.knowledge_source_id;
    if let Some(sid) = kb_source_id {
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM knowledge_sources WHERE id = $1 AND tenant_id = $2::uuid",
        )
        .bind(sid)
        .bind(tenant_id)
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
        if existing.is_none() {
            kb_source_id = None;
        }
    }

    let kb_id = if let Some(sid) = kb_source_id {
        sqlx::query(
            "UPDATE knowledge_sources
             SET title = $1, source_url = $2, raw_content = $3, site_ids = $4, audience = $5,
                 sync_status = 'synced', chunk_count = $6, updated_at = NOW()
             WHERE id = $7",
        )
        .bind(&title)
        .bind(&public_url)
        .bind(&combined_content)
        .bind(&site_ids)
        .bind(&faq.audience)
        .bind(chunks.len() as i32)
        .bind(sid)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
        sqlx::query("DELETE FROM knowledge_chunks WHERE source_id = $1")
            .bind(sid)
            .execute(&state.db)
            .await
            .map_err(db_err)?;
        sid
    } else {
        let new_id: Uuid = sqlx::query_scalar(
            "INSERT INTO knowledge_sources
               (tenant_id, type, title, source_url, raw_content, chunk_mode, site_ids, audience, sync_status, chunk_count)
             VALUES ($1::uuid, 'faq', $2, $3, $4, 'program', $5, $6, 'synced', $7)
             RETURNING id",
        )
        .bind(tenant_id)
        .bind(&title)
        .bind(&public_url)
        .bind(&combined_content)
        .bind(&site_ids)
        .bind(&faq.audience)
        .bind(chunks.len() as i32)
        .fetch_one(&state.db)
        .await
        .map_err(db_err)?;
        sqlx::query("UPDATE faq_documents SET knowledge_source_id = $1 WHERE id = $2")
            .bind(new_id)
            .bind(faq_id)
            .execute(&state.db)
            .await
            .map_err(db_err)?;
        new_id
    };

    for (i, chunk) in chunks.iter().enumerate() {
        let meta = json!({
            "chunkIndex": i + 1,
            "sourceTitle": title,
            "faqId": faq_id.to_string(),
            "faqSlug": faq.slug,
            "publicUrl": public_url,
        });
        sqlx::query(
            "INSERT INTO knowledge_chunks (tenant_id, source_id, site_ids, audience, content, metadata_json)
             VALUES ($1::uuid, $2, $3, $4, $5, $6::jsonb)",
        )
        .bind(tenant_id)
        .bind(kb_id)
        .bind(&site_ids)
        .bind(&faq.audience)
        .bind(chunk)
        .bind(meta.to_string())
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    }
    Ok(Some(kb_id.to_string()))
}

// ---------------------------------------------------------------------------
// Apply topic decisions / analysis
// ---------------------------------------------------------------------------

fn topic_str(obj: &Map<String, Value>, key: &str) -> String {
    match obj.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => js_string(Some(v)),
    }
}

fn topic_truthy_str(obj: &Map<String, Value>, key: &str) -> Option<String> {
    match obj.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(v) if js_truthy(Some(v)) => Some(js_string(Some(v))),
        _ => None,
    }
}

fn value_string_array(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| match x {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                other => Some(js_string(Some(other))),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_uuid_strings(v: Option<&Value>) -> Vec<Uuid> {
    value_string_array(v)
        .into_iter()
        .filter_map(|s| Uuid::parse_str(&s).ok())
        .collect()
}

fn audience_rank(aud: Option<&str>) -> i32 {
    match aud {
        Some("public") => 0,
        Some("authenticated") => 1,
        Some("vip") => 2,
        _ => 0,
    }
}

fn unique_push<T: PartialEq + Clone>(list: &mut Vec<T>, item: T) {
    if !list.contains(&item) {
        list.push(item);
    }
}

fn confidence_text_from(topic: &Map<String, Value>) -> Option<String> {
    match topic.get("confidence") {
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

async fn apply_topic_decision(
    state: &AppState,
    tenant_id: &str,
    topic: Value,
    trigger_type: &str,
    site_id: Option<Uuid>,
    conversation_id: Option<Uuid>,
    analyzed_message_count: i32,
    input_text: &str,
    settings: &FullFaqSettings,
    buyer_converted: bool,
) -> Result<Value, ApiError> {
    let is_unattended = matches!(trigger_type, "auto_idle_sweep" | "auto_on_lead");
    let obj = topic.as_object().cloned().unwrap_or_default();
    let trigger_source = match trigger_type {
        "manual_question" => "question",
        "keyword_gap" => "keyword_gap",
        _ => "conversation",
    };

    let mut target_faq_id: Option<Uuid> =
        topic_truthy_str(&obj, "targetFaqId").and_then(|s| Uuid::parse_str(&s).ok());
    let mut revision_id: Option<Uuid> = None;
    let mut resulting_faq: Option<FaqDoc> = None;
    let mut applied_status: Option<String> = None;

    let kw_ids_for_hits = parse_uuid_strings(obj.get("matchedKeywordIds"));
    if !kw_ids_for_hits.is_empty() {
        sqlx::query(
            "UPDATE business_keywords SET hit_count = hit_count + 1, updated_at = NOW()
             WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[])",
        )
        .bind(tenant_id)
        .bind(&kw_ids_for_hits)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    }

    let decision = topic_str(&obj, "decision");
    let conf_num = js_number(obj.get("confidence"));
    let conf_text = confidence_text_from(&obj);

    if decision == "create" {
        let question_raw = topic_truthy_str(&obj, "question")
            .or_else(|| topic_truthy_str(&obj, "extractedQuestion"))
            .unwrap_or_else(|| input_text.to_string());
        let question = question_raw.trim().to_string();
        let answer_md = topic_str(&obj, "answerMd").trim().to_string();
        if answer_md.is_empty() {
            return Err(ApiError::BadRequest("AI returned empty FAQ content".into()));
        }
        let summary_raw = topic_truthy_str(&obj, "summary")
            .unwrap_or_else(|| js_slice(&answer_md, 150));
        let summary = summary_raw.trim().to_string();
        let slug = allocate_unique_slug(&state.db, tenant_id, &question, None, None).await?;
        let html = render_md_to_html(&answer_md);

        let should_auto_publish = !is_unattended
            && settings.auto_publish_enabled
            && conf_num >= settings.auto_publish_confidence;
        let status = if should_auto_publish { "published" } else { "pending_review" };
        applied_status = Some(status.to_string());

        let category = topic_truthy_str(&obj, "category").unwrap_or_else(|| "常见问题".into());
        let kws = value_string_array(obj.get("matchedKeywords"));
        let kw_ids = parse_uuid_strings(obj.get("matchedKeywordIds"));
        let audience = topic_truthy_str(&obj, "audience").unwrap_or_else(|| "public".into());
        let source_convs: Vec<Uuid> = conversation_id.into_iter().collect();
        let source_kbs = parse_uuid_strings(obj.get("sourceKbIds"));
        let published_at = if should_auto_publish { Some(Utc::now()) } else { None };

        let created_id: Uuid = sqlx::query_scalar(
            "INSERT INTO faq_documents (
               tenant_id, site_id, slug, question, summary, answer_md, answer_html,
               category, keywords, keyword_ids, audience, status, version, confidence,
               source_conversation_ids, source_kb_ids, question_hit_count, published_at
             ) VALUES (
               $1::uuid, $2, $3, $4, $5, $6, $7,
               $8, $9, $10, $11, $12, 1, NULLIF($13::text, '')::numeric,
               $14, $15, 1, $16
             ) RETURNING id",
        )
        .bind(tenant_id)
        .bind(site_id)
        .bind(&slug)
        .bind(&question)
        .bind(&summary)
        .bind(&answer_md)
        .bind(&html)
        .bind(&category)
        .bind(&kws)
        .bind(&kw_ids)
        .bind(&audience)
        .bind(status)
        .bind(&conf_text)
        .bind(&source_convs)
        .bind(&source_kbs)
        .bind(published_at)
        .fetch_one(&state.db)
        .await
        .map_err(db_err)?;

        target_faq_id = Some(created_id);
        let created_doc = fetch_faq_doc(&state.db, created_id, tenant_id)
            .await?
            .ok_or_else(|| ApiError::Internal("FAQ not found after insert".into()))?;
        resulting_faq = Some(created_doc);

        let mut diff_meta = Map::new();
        diff_meta.insert("keywords".into(), json!(kws));
        if let Some(v) = obj.get("confidence") {
            diff_meta.insert("confidence".into(), v.clone());
        }
        diff_meta.insert("audience".into(), json!(audience));
        diff_meta.insert("buyerConverted".into(), json!(buyer_converted));
        let change_summary = topic_truthy_str(&obj, "changeSummary")
            .unwrap_or_else(|| "AI 自动提炼生成新 FAQ 文档与页面".into());
        let rev_status = if should_auto_publish { "applied" } else { "pending_approval" };
        let rev_id: Uuid = sqlx::query_scalar(
            "INSERT INTO faq_revisions (
               tenant_id, faq_id, version, action, trigger_source, trigger_conversation_id,
               change_summary, new_question, new_answer_md, diff_meta_json, status, created_by
             ) VALUES ($1::uuid, $2, 1, 'create', $3, $4, $5, $6, $7, $8::jsonb, $9, 'ai-faq-agent')
             RETURNING id",
        )
        .bind(tenant_id)
        .bind(created_id)
        .bind(trigger_source)
        .bind(conversation_id)
        .bind(&change_summary)
        .bind(&question)
        .bind(&answer_md)
        .bind(Value::Object(diff_meta).to_string())
        .bind(rev_status)
        .fetch_one(&state.db)
        .await
        .map_err(db_err)?;
        revision_id = Some(rev_id);

        archive_faq_artifacts(state, tenant_id, created_id).await;
        if should_auto_publish && settings.sync_to_knowledge_base {
            sync_faq_to_knowledge_base(state, tenant_id, created_id).await?;
        }
    } else if decision == "update" && target_faq_id.is_some() {
        let tid = target_faq_id.unwrap();
        if let Some(existing) = fetch_faq_doc(&state.db, tid, tenant_id).await? {
            let base_version = if existing.version == 0 { 1 } else { existing.version };
            let next_version = base_version + 1;
            let new_question = topic_truthy_str(&obj, "question")
                .unwrap_or_else(|| existing.question.clone())
                .trim()
                .to_string();
            let new_answer_md = topic_truthy_str(&obj, "answerMd")
                .unwrap_or_else(|| existing.answer_md.clone())
                .trim()
                .to_string();
            let new_summary_raw = topic_truthy_str(&obj, "summary").unwrap_or_else(|| {
                if existing.summary.is_empty() {
                    String::new()
                } else {
                    existing.summary.clone()
                }
            });
            let new_summary = new_summary_raw.trim().to_string();

            let topic_kws = value_string_array(obj.get("matchedKeywords"));
            let mut merged_kws = existing.keywords.clone();
            for k in topic_kws {
                unique_push(&mut merged_kws, k);
            }
            merged_kws.truncate(10);

            let existing_kw_ids: Vec<String> = existing.keyword_ids.iter().map(|u| u.to_string()).collect();
            let topic_kw_ids = parse_uuid_strings(obj.get("matchedKeywordIds"));
            let mut merged_kw_id_strs = existing_kw_ids.clone();
            for id in &topic_kw_ids {
                unique_push(&mut merged_kw_id_strs, id.to_string());
            }
            let merged_kw_ids: Vec<Uuid> = merged_kw_id_strs
                .iter()
                .filter_map(|s| Uuid::parse_str(s).ok())
                .collect();

            let merged_convs = if let Some(cid) = conversation_id {
                let mut v = existing.source_conversation_ids.clone();
                unique_push(&mut v, cid);
                v
            } else {
                existing.source_conversation_ids.clone()
            };
            let topic_kbs = parse_uuid_strings(obj.get("sourceKbIds"));
            let mut merged_kbs = existing.source_kb_ids.clone();
            for id in topic_kbs {
                unique_push(&mut merged_kbs, id);
            }

            let topic_audience = topic_truthy_str(&obj, "audience");
            let strictest_audience = if audience_rank(topic_audience.as_deref())
                > audience_rank(Some(existing.audience.as_str()))
            {
                topic_audience.unwrap_or_else(|| existing.audience.clone())
            } else {
                existing.audience.clone()
            };

            let should_auto_apply = !is_unattended
                && settings.auto_publish_enabled
                && !settings.require_review_for_updates
                && conf_num >= settings.auto_publish_confidence;
            applied_status = Some(
                if should_auto_apply {
                    "published"
                } else {
                    "pending_approval"
                }
                .to_string(),
            );

            let added_kws: Vec<String> = merged_kws
                .iter()
                .filter(|k| !existing.keywords.contains(k))
                .cloned()
                .collect();
            let added_kw_ids: Vec<String> = merged_kw_id_strs
                .iter()
                .filter(|id| !existing_kw_ids.contains(id))
                .cloned()
                .collect();
            let mut diff_meta = Map::new();
            diff_meta.insert("addedKeywords".into(), json!(added_kws));
            diff_meta.insert("addedKeywordIds".into(), json!(added_kw_ids));
            if let Some(v) = obj.get("confidence") {
                diff_meta.insert("confidence".into(), v.clone());
            }
            diff_meta.insert("audience".into(), json!(strictest_audience));
            diff_meta.insert("buyerConverted".into(), json!(buyer_converted));
            let change_summary = topic_truthy_str(&obj, "changeSummary")
                .unwrap_or_else(|| "基于新对话记录增量完善 FAQ 内容".into());
            let rev_status = if should_auto_apply { "applied" } else { "pending_approval" };
            let rev_id: Uuid = sqlx::query_scalar(
                "INSERT INTO faq_revisions (
                   tenant_id, faq_id, version, action, trigger_source, trigger_conversation_id,
                   change_summary, prev_question, prev_answer_md, new_question, new_answer_md,
                   diff_meta_json, status, created_by
                 ) VALUES ($1::uuid, $2, $3, 'ai_enrich', $4, $5, $6, $7, $8, $9, $10, $11::jsonb, $12, 'ai-faq-agent')
                 RETURNING id",
            )
            .bind(tenant_id)
            .bind(tid)
            .bind(next_version)
            .bind(trigger_source)
            .bind(conversation_id)
            .bind(&change_summary)
            .bind(&existing.question)
            .bind(&existing.answer_md)
            .bind(&new_question)
            .bind(&new_answer_md)
            .bind(Value::Object(diff_meta).to_string())
            .bind(rev_status)
            .fetch_one(&state.db)
            .await
            .map_err(db_err)?;
            revision_id = Some(rev_id);

            if should_auto_apply {
                let html = render_md_to_html(&new_answer_md);
                sqlx::query(
                    "UPDATE faq_documents
                     SET question = $1, summary = $2, answer_md = $3, answer_html = $4,
                         keywords = $5, keyword_ids = $6, audience = $7, version = $8,
                         confidence = NULLIF($9::text, '')::numeric,
                         source_conversation_ids = $10, source_kb_ids = $11,
                         question_hit_count = question_hit_count + 1,
                         status = CASE WHEN status = 'draft' THEN 'published' ELSE status END,
                         published_at = COALESCE(published_at, NOW()),
                         updated_at = NOW()
                     WHERE id = $12",
                )
                .bind(&new_question)
                .bind(&new_summary)
                .bind(&new_answer_md)
                .bind(&html)
                .bind(&merged_kws)
                .bind(&merged_kw_ids)
                .bind(&strictest_audience)
                .bind(next_version)
                .bind(&conf_text)
                .bind(&merged_convs)
                .bind(&merged_kbs)
                .bind(tid)
                .execute(&state.db)
                .await
                .map_err(db_err)?;
                let updated = fetch_faq_doc(&state.db, tid, tenant_id)
                    .await?
                    .ok_or_else(|| ApiError::Internal("FAQ not found after update".into()))?;
                resulting_faq = Some(updated);
                archive_faq_artifacts(state, tenant_id, tid).await;
                if settings.sync_to_knowledge_base {
                    sync_faq_to_knowledge_base(state, tenant_id, tid).await?;
                }
            } else {
                sqlx::query(
                    "UPDATE faq_documents
                     SET source_conversation_ids = $1, question_hit_count = question_hit_count + 1, updated_at = NOW()
                     WHERE id = $2",
                )
                .bind(&merged_convs)
                .bind(tid)
                .execute(&state.db)
                .await
                .map_err(db_err)?;
                let touched = fetch_faq_doc(&state.db, tid, tenant_id)
                    .await?
                    .ok_or_else(|| ApiError::Internal("FAQ not found after touch".into()))?;
                resulting_faq = Some(touched);
            }
        }
    } else if decision == "skip" && target_faq_id.is_some() {
        let tid = target_faq_id.unwrap();
        let existing = sqlx::query(
            "SELECT id, slug, question, source_conversation_ids FROM faq_documents WHERE id = $1 AND tenant_id = $2::uuid",
        )
        .bind(tid)
        .bind(tenant_id)
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
        if let Some(row) = existing {
            let existing_convs: Vec<Uuid> = row
                .try_get::<Option<Vec<Uuid>>, _>("source_conversation_ids")
                .ok()
                .flatten()
                .unwrap_or_default();
            let merged = if let Some(cid) = conversation_id {
                let mut v = existing_convs;
                unique_push(&mut v, cid);
                v
            } else {
                existing_convs
            };
            sqlx::query(
                "UPDATE faq_documents
                 SET source_conversation_ids = $1, question_hit_count = question_hit_count + 1, updated_at = NOW()
                 WHERE id = $2",
            )
            .bind(&merged)
            .bind(tid)
            .execute(&state.db)
            .await
            .map_err(db_err)?;
            let touched = fetch_faq_doc(&state.db, tid, tenant_id)
                .await?
                .ok_or_else(|| ApiError::Internal("FAQ not found after touch".into()))?;
            resulting_faq = Some(touched);
        }
    }

    let input_slice = js_slice(input_text, 1500);
    let extracted_question = topic_str(&obj, "extractedQuestion");
    let matched_keywords = value_string_array(obj.get("matchedKeywords"));
    let candidate_raw = obj.get("candidateFaqs").cloned().unwrap_or(Value::Null);
    let candidate_json = if js_truthy(Some(&candidate_raw)) {
        candidate_raw.to_string()
    } else {
        "[]".to_string()
    };
    let decision_reason = topic_str(&obj, "decisionReason");
    let engine_mode = topic_str(&obj, "engineMode");

    let job_id: Uuid = sqlx::query_scalar(
        "INSERT INTO faq_generation_jobs (
           tenant_id, trigger_type, conversation_id, site_id, analyzed_message_count,
           input_text, extracted_question, matched_keywords, candidate_faqs_json,
           decision, decision_reason, target_faq_id, revision_id, confidence, engine_mode, status
         ) VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, $8, $9::jsonb, $10, $11, $12, $13, NULLIF($14::text, '')::numeric, $15, 'completed')
         RETURNING id",
    )
    .bind(tenant_id)
    .bind(trigger_type)
    .bind(conversation_id)
    .bind(site_id)
    .bind(analyzed_message_count)
    .bind(&input_slice)
    .bind(&extracted_question)
    .bind(&matched_keywords)
    .bind(&candidate_json)
    .bind(&decision)
    .bind(&decision_reason)
    .bind(target_faq_id)
    .bind(revision_id)
    .bind(&conf_text)
    .bind(&engine_mode)
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;

    let target_faq_val = match &resulting_faq {
        Some(doc) => {
            let public_url = if doc.status == "published" && doc.audience == "public" {
                Value::String(format!("/faq/p/{}", doc.slug))
            } else {
                Value::Null
            };
            json!({
                "id": doc.id.to_string(),
                "slug": doc.slug,
                "question": doc.question,
                "status": doc.status,
                "version": if doc.version == 0 { 1 } else { doc.version },
                "publicUrl": public_url,
            })
        }
        None => Value::Null,
    };

    let confidence_val = match obj.get("confidence") {
        Some(v) => v.clone(),
        None => Value::Null,
    };

    Ok(json!({
        "jobId": job_id.to_string(),
        "decision": decision,
        "decisionReason": decision_reason,
        "extractedQuestion": extracted_question,
        "matchedKeywords": matched_keywords,
        "confidence": confidence_val,
        "appliedStatus": match applied_status { Some(s) => Value::String(s), None => Value::Null },
        "targetFaq": target_faq_val,
        "revisionId": match revision_id { Some(r) => Value::String(r.to_string()), None => Value::Null },
    }))
}

async fn acquire_conv_lock(state: &AppState, key: &str) -> bool {
    let Some(mut conn) = state.redis.clone() else {
        return true;
    };
    let lock_key = format!("lock:{key}");
    let now_ms = Utc::now().timestamp_millis().to_string();
    let res: Result<Option<String>, redis::RedisError> = redis::cmd("SET")
        .arg(&lock_key)
        .arg(now_ms)
        .arg("EX")
        .arg(45)
        .arg("NX")
        .query_async(&mut conn)
        .await;
    match res {
        Ok(Some(s)) if s == "OK" => true,
        Ok(_) => false,
        Err(_) => true,
    }
}

async fn release_conv_lock(state: &AppState, key: &str) {
    let Some(mut conn) = state.redis.clone() else {
        return;
    };
    let lock_key = format!("lock:{key}");
    let _: Result<i64, redis::RedisError> = redis::cmd("DEL")
        .arg(&lock_key)
        .query_async(&mut conn)
        .await;
}

async fn analyze_conversation(
    state: &AppState,
    tenant_id: &str,
    conversation_id_raw: &str,
    trigger_type: &str,
    force: bool,
) -> Result<Value, ApiError> {
    analyze_conversation_with_options(state, tenant_id, conversation_id_raw, trigger_type, force, false).await
}

pub async fn analyze_conversation_with_options(
    state: &AppState,
    tenant_id: &str,
    conversation_id_raw: &str,
    trigger_type: &str,
    force: bool,
    buyer_converted: bool,
) -> Result<Value, ApiError> {
    let lock_key = format!("faq:conv:{conversation_id_raw}");
    if !acquire_conv_lock(state, &lock_key).await {
        return Ok(json!({
            "skippedByLock": true,
            "conversationId": conversation_id_raw,
            "results": [],
        }));
    }
    let result: Result<Value, ApiError> = async {
        let conversation_id = parse_uuid_param(conversation_id_raw)?;
        let conv_row = sqlx::query(
            "SELECT c.id, c.site_id, s.name AS site_name, s.faq_config_json
             FROM conversations c
             JOIN sites s ON s.id = c.site_id
             WHERE c.id = $1 AND c.tenant_id = $2::uuid",
        )
        .bind(conversation_id)
        .bind(tenant_id)
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
        let Some(conv) = conv_row else {
            return Err(ApiError::NotFound("Conversation not found".into()));
        };
        let site_id: Uuid = conv
            .try_get::<Option<Uuid>, _>("site_id")
            .ok()
            .flatten()
            .ok_or_else(|| ApiError::Internal("Conversation has no site".into()))?;
        let site_name = req_string(&conv, "site_name");
        let faq_config_json: Option<Value> = conv
            .try_get::<Option<Value>, _>("faq_config_json")
            .ok()
            .flatten();
        let settings = get_settings(state).await?;
        let site_cfg = normalize_site_faq_config(faq_config_json.as_ref(), &site_name, "", "default");
        let is_auto_trigger = matches!(
            trigger_type,
            "auto_on_resolve" | "auto_idle_sweep" | "auto_on_lead"
        );
        if is_auto_trigger && (!settings.module_enabled || !site_cfg.faq_enabled) {
            return Ok(json!({
                "conversationId": conversation_id_raw,
                "skippedByModuleSwitch": true,
                "results": [],
                "message": "平台或站点 FAQ 模块已关闭，已跳过自动沉淀",
            }));
        }
        if is_auto_trigger && !settings.auto_trigger_on_resolve {
            return Ok(json!({
                "conversationId": conversation_id_raw,
                "skippedByPolicy": true,
                "results": [],
                "message": "自动会话提炼开关已关闭，已跳过自动沉淀",
            }));
        }

        let msg_rows = sqlx::query(
            "SELECT sender_type, content, internal_note
             FROM messages
             WHERE conversation_id = $1 AND internal_note = FALSE AND sender_type IN ('visitor', 'ai', 'agent')
             ORDER BY created_at ASC",
        )
        .bind(conversation_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;
        let msg_count = msg_rows.len() as i32;
        if msg_count == 0 {
            return Ok(json!({
                "conversationId": conversation_id_raw,
                "results": [],
                "message": "会话暂无可分析消息",
            }));
        }

        if !force {
            let analyzed_count: i32 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(analyzed_message_count), 0)::int AS max_cnt
                 FROM faq_generation_jobs
                 WHERE tenant_id = $1::uuid AND conversation_id = $2 AND status = 'completed'",
            )
            .bind(tenant_id)
            .bind(conversation_id)
            .fetch_one(&state.db)
            .await
            .map_err(db_err)?;
            if analyzed_count >= msg_count {
                return Ok(json!({
                    "conversationId": conversation_id_raw,
                    "alreadyAnalyzed": true,
                    "analyzedMessageCount": analyzed_count,
                    "results": [],
                }));
            }
        }

        let mut messages: Vec<Value> = Vec::new();
        let mut input_parts: Vec<String> = Vec::new();
        for m in &msg_rows {
            let sender_type = req_string(m, "sender_type");
            let content = req_string(m, "content");
            if sender_type == "visitor" {
                input_parts.push(content.clone());
            }
            messages.push(json!({"sender": sender_type, "content": content}));
        }
        let input_summary = input_parts.join(" / ");

        let ai_req = crate::ai_faq::FaqAnalyzeRequest {
            tenant_id: tenant_id.to_string(),
            site_id: Some(site_id.to_string()),
            site_name: site_name.clone(),
            mode: "conversation".to_string(),
            conversation_id: Some(conversation_id_raw.to_string()),
            messages,
            question_text: None,
            keyword_text: None,
            keyword_category: None,
            keyword_hint: None,
            policy: crate::ai_faq::FaqPolicy {
                duplicate_similarity_threshold: settings.duplicate_similarity_threshold,
                auto_publish_confidence: settings.auto_publish_confidence,
            },
        };
        let ai_resp = crate::ai_faq::analyze_for_faq(&ai_req, &state.ai, &state.db).await;
        if !ai_resp.is_object() {
            return Err(ApiError::BadRequest(
                "AI 引擎暂时不可用，无法执行 FAQ 智能分析".into(),
            ));
        }
        let items = ai_resp
            .get("items")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut results: Vec<Value> = Vec::new();
        for topic in items {
            let applied = apply_topic_decision(state, tenant_id,
                topic,
                trigger_type,
                Some(site_id),
                Some(conversation_id),
                msg_count,
                &input_summary,
                &settings,
                buyer_converted,
            )
            .await?;
            results.push(applied);
        }
        Ok(json!({
            "conversationId": conversation_id_raw,
            "engineMode": ai_resp.get("engineMode").cloned().unwrap_or(Value::Null),
            "topicCount": results.len(),
            "results": results,
        }))
    }
    .await;
    release_conv_lock(state, &lock_key).await;
    result
}

/// Called by ConversationsController.resolve (auto_on_resolve FAQ evolution).
pub async fn auto_analyze_conversation_on_resolve(state: &AppState, tenant_id: &str, conversation_id: &str) {
    let settings = match get_settings(state).await {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(%err, "[smart-faq] Auto FAQ evolution settings failed");
            return;
        }
    };
    if !settings.module_enabled || !settings.auto_trigger_on_resolve {
        return;
    }
    if let Err(err) = analyze_conversation(state, tenant_id, conversation_id, "auto_on_resolve", false).await {
        tracing::warn!(%err, "[smart-faq] Auto FAQ evolution failed");
    }
}

async fn analyze_direct_question(state: &AppState, tenant_id: &str, input: DirectQuestionInput) -> Result<Value, ApiError> {
    let settings = get_settings(state).await?;
    let site_map = load_site_map(&state.db, tenant_id,).await?;
    let site_meta = input
        .site_id
        .and_then(|sid| site_map.get(&sid.to_string()).cloned());
    let site_id_str = site_meta.as_ref().map(|s| s.id.clone());
    let site_name = site_meta
        .as_ref()
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "全部站点".to_string());
    let question_text = input.question_text.trim().to_string();

    let ai_req = crate::ai_faq::FaqAnalyzeRequest {
        tenant_id: tenant_id.to_string(),
        site_id: site_id_str.clone(),
        site_name: site_name.clone(),
        mode: "question".to_string(),
        conversation_id: None,
        messages: Vec::new(),
        question_text: Some(question_text.clone()),
        keyword_text: None,
        keyword_category: None,
        keyword_hint: None,
        policy: crate::ai_faq::FaqPolicy {
            duplicate_similarity_threshold: settings.duplicate_similarity_threshold,
            auto_publish_confidence: settings.auto_publish_confidence,
        },
    };
    let ai_resp = crate::ai_faq::analyze_for_faq(&ai_req, &state.ai, &state.db).await;
    if !ai_resp.is_object() {
        return Err(ApiError::BadRequest(
            "AI 引擎暂时不可用，无法生成 FAQ".into(),
        ));
    }
    let site_uuid = site_id_str.and_then(|s| Uuid::parse_str(&s).ok());
    let items = ai_resp
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut results: Vec<Value> = Vec::new();
    for topic in items {
        let applied = apply_topic_decision(state, tenant_id,
            topic,
            "manual_question",
            site_uuid,
            None,
            1,
            &question_text,
            &settings,
            false,
        )
        .await?;
        results.push(applied);
    }
    Ok(json!({
        "engineMode": ai_resp.get("engineMode").cloned().unwrap_or(Value::Null),
        "results": results,
    }))
}

async fn analyze_keyword_gap(state: &AppState, tenant_id: &str, keyword_id: Uuid) -> Result<Value, ApiError> {
    let kw_row = sqlx::query(
        "SELECT id, site_id, keyword, category, intent_hint
         FROM business_keywords WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(keyword_id)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(kw) = kw_row else {
        return Err(ApiError::NotFound("Business keyword not found".into()));
    };
    let kw_id: Uuid = kw.try_get::<Option<Uuid>, _>("id").ok().flatten().unwrap_or(keyword_id);
    let kw_site_id = opt_uuid_row(&kw, "site_id");
    let keyword = req_string(&kw, "keyword");
    let category = req_string(&kw, "category");
    let intent_hint = req_string(&kw, "intent_hint");

    let settings = get_settings(state).await?;
    let site_map = load_site_map(&state.db, tenant_id,).await?;
    let site_meta = kw_site_id.and_then(|sid| site_map.get(&sid.to_string()).cloned());
    let site_id_str = site_meta.as_ref().map(|s| s.id.clone());
    let site_name = site_meta
        .as_ref()
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "全部站点".to_string());

    let ai_req = crate::ai_faq::FaqAnalyzeRequest {
        tenant_id: tenant_id.to_string(),
        site_id: site_id_str.clone(),
        site_name: site_name.clone(),
        mode: "keyword_gap".to_string(),
        conversation_id: None,
        messages: Vec::new(),
        question_text: None,
        keyword_text: Some(keyword.clone()),
        keyword_category: Some(category),
        keyword_hint: Some(intent_hint),
        policy: crate::ai_faq::FaqPolicy {
            duplicate_similarity_threshold: settings.duplicate_similarity_threshold,
            auto_publish_confidence: settings.auto_publish_confidence,
        },
    };
    let ai_resp = crate::ai_faq::analyze_for_faq(&ai_req, &state.ai, &state.db).await;
    if !ai_resp.is_object() {
        return Err(ApiError::BadRequest(
            "AI 引擎暂时不可用，无法围绕关键词生成 FAQ".into(),
        ));
    }
    let site_uuid = site_id_str.and_then(|s| Uuid::parse_str(&s).ok());
    let items = ai_resp
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut results: Vec<Value> = Vec::new();
    for mut topic in items {
        let kw_id_str = kw_id.to_string();
        if let Some(obj) = topic.as_object_mut() {
            let mut ids = value_string_array(obj.get("matchedKeywordIds"));
            if !ids.contains(&kw_id_str) {
                ids.insert(0, kw_id_str);
            }
            obj.insert("matchedKeywordIds".into(), json!(ids));
            let mut names = value_string_array(obj.get("matchedKeywords"));
            if !names.contains(&keyword) {
                names.insert(0, keyword.clone());
            }
            obj.insert("matchedKeywords".into(), json!(names));
        }
        let applied = apply_topic_decision(state, tenant_id,
            topic,
            "keyword_gap",
            site_uuid,
            None,
            1,
            &keyword,
            &settings,
            false,
        )
        .await?;
        results.push(applied);
    }
    Ok(json!({
        "keyword": keyword,
        "engineMode": ai_resp.get("engineMode").cloned().unwrap_or(Value::Null),
        "results": results,
    }))
}

fn val_to_i64(row: &PgRow, col: &str, default: i32) -> i64 {
    int_row(row, col, default) as i64
}

async fn batch_scan_conversations(
    state: &AppState,
    tenant_id: &str,
    limit: i64,
    force: bool,
    site_id: Option<Uuid>,
) -> Result<Value, ApiError> {
    let mut params: Vec<SqlP> = vec![SqlP::S(tenant_id.to_string())];
    let mut sql = String::from(
        "SELECT c.id,
                (SELECT COUNT(*)::int FROM messages m WHERE m.conversation_id = c.id AND m.internal_note = FALSE AND m.sender_type IN ('visitor', 'ai', 'agent')) AS msg_cnt,
                COALESCE((SELECT MAX(j.analyzed_message_count) FROM faq_generation_jobs j WHERE j.conversation_id = c.id AND j.status = 'completed'), 0)::int AS analyzed_cnt
         FROM conversations c
         WHERE c.tenant_id = $1::uuid",
    );
    if let Some(sid) = site_id {
        params.push(SqlP::U(sid));
        let n = params.len();
        sql.push_str(&format!(" AND c.site_id = ${n}"));
    }
    params.push(SqlP::I(limit));
    let n = params.len();
    sql.push_str(&format!(" ORDER BY c.updated_at DESC LIMIT ${n}"));
    let rows = bind_sql_params(sqlx::query(&sql), &params)
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;

    let mut scanned: i64 = 0;
    let mut skipped_unchanged: i64 = 0;
    let mut created: i64 = 0;
    let mut updated: i64 = 0;
    let mut skipped_by_ai: i64 = 0;
    let mut details: Vec<Value> = Vec::new();

    for row in &rows {
        let msg_cnt = val_to_i64(row, "msg_cnt", 0);
        if msg_cnt == 0 {
            continue;
        }
        let analyzed_cnt = val_to_i64(row, "analyzed_cnt", 0);
        if !force && analyzed_cnt >= msg_cnt {
            skipped_unchanged += 1;
            continue;
        }
        scanned += 1;
        let conv_id = opt_uuid_row(row, "id").map(|u| u.to_string()).unwrap_or_default();
        let out = analyze_conversation(state, tenant_id, &conv_id, "batch_scan", force).await?;
        if let Some(items) = out.get("results").and_then(|v| v.as_array()) {
            for item in items {
                let decision = item.get("decision").and_then(|v| v.as_str()).unwrap_or("");
                if decision == "create" {
                    created += 1;
                } else if decision == "update" {
                    updated += 1;
                } else {
                    skipped_by_ai += 1;
                }
                let mut detail = Map::new();
                detail.insert("conversationId".into(), json!(conv_id));
                if let Some(obj) = item.as_object() {
                    for (k, v) in obj {
                        detail.insert(k.clone(), v.clone());
                    }
                }
                details.push(Value::Object(detail));
            }
        }
    }
    Ok(json!({
        "scannedConversations": scanned,
        "skippedUnchanged": skipped_unchanged,
        "created": created,
        "updated": updated,
        "skippedByAi": skipped_by_ai,
        "details": details,
    }))
}

// ---------------------------------------------------------------------------
// Async jobs
// ---------------------------------------------------------------------------

/// Mirrors JobsService.mapJob's `String(Date)` output for job timestamps.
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
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    };
    let off = local.offset().local_minus_utc();
    let sign = if off >= 0 { '+' } else { '-' };
    let abs = off.abs();
    let oh = abs / 3600;
    let om = (abs % 3600) / 60;
    format!(
        "{} {} {:02} {} {:02}:{:02}:{:02} GMT{}{:02}{:02} ({})",
        wd,
        mon,
        local.day(),
        local.year(),
        local.hour(),
        local.minute(),
        local.second(),
        sign,
        oh,
        om,
        long_tz_name(off)
    )
}

fn map_async_job_row(row: &PgRow) -> Value {
    let payload_raw = row
        .try_get::<Option<Value>, _>("payload_json")
        .ok()
        .flatten()
        .unwrap_or(Value::Null);
    let payload = if js_truthy(Some(&payload_raw)) {
        payload_raw
    } else {
        json!({})
    };
    let result_raw = row
        .try_get::<Option<Value>, _>("result_json")
        .ok()
        .flatten()
        .unwrap_or(Value::Null);
    let result = if js_truthy(Some(&result_raw)) {
        result_raw
    } else {
        json!({})
    };
    let error_message = row
        .try_get::<Option<String>, _>("error_message")
        .ok()
        .flatten()
        .filter(|s| !s.is_empty());
    let created_by = row
        .try_get::<Option<String>, _>("created_by")
        .ok()
        .flatten()
        .filter(|s| !s.is_empty());
    let now = Utc::now();
    json!({
        "id": opt_uuid_row(row, "id").map(|u| u.to_string()).unwrap_or_default(),
        "type": req_string(row, "type"),
        "status": req_string(row, "status"),
        "progressPct": int_row(row, "progress_pct", 0),
        "totalItems": int_row(row, "total_items", 0),
        "processedItems": int_row(row, "processed_items", 0),
        "payload": payload,
        "result": result,
        "errorMessage": match error_message { Some(s) => Value::String(s), None => Value::Null },
        "createdBy": match created_by { Some(s) => Value::String(s), None => Value::Null },
        "startedAt": match row_opt_dt(row, "started_at") { Some(d) => Value::String(js_date_string(d)), None => Value::Null },
        "finishedAt": match row_opt_dt(row, "finished_at") { Some(d) => Value::String(js_date_string(d)), None => Value::Null },
        "createdAt": js_date_string(row_opt_dt(row, "created_at").unwrap_or(now)),
    })
}

async fn insert_async_job(
    pool: &PgPool,
    tenant_id: &str,
    job_type: &str,
    payload: &Value,
    created_by: &str,
) -> Result<(Uuid, Value), ApiError> {
    let mut payload_with_tenant = payload.clone();
    if let Some(obj) = payload_with_tenant.as_object_mut() {
        obj.insert("tenantId".to_string(), json!(tenant_id));
    }
    let row = sqlx::query(
        "INSERT INTO async_jobs (tenant_id, type, status, progress_pct, payload_json, created_by)
         VALUES ($1::uuid, $2, 'queued', 0, $3::jsonb, $4)
         RETURNING id, type, status, progress_pct, total_items, processed_items, payload_json, result_json,
                   error_message, created_by, started_at, finished_at, created_at",
    )
    .bind(tenant_id)
    .bind(job_type)
    .bind(payload_with_tenant.to_string())
    .bind(created_by)
    .fetch_one(pool)
    .await
    .map_err(db_err)?;
    let id = opt_uuid_row(&row, "id").unwrap_or_default();
    let job = map_async_job_row(&row);
    Ok((id, job))
}



// ---------------------------------------------------------------------------
// FaqController handlers
// ---------------------------------------------------------------------------

async fn list_candidates(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["read"]).await?;
    let status = q.get("status").cloned().unwrap_or_else(|| "all".to_string());
    let raw_site_id = q.get("siteId").cloned();
    let scope_mode = q.get("scopeMode").cloned().unwrap_or_else(|| "effective".to_string());

    enum SiteFilter {
        Global,
        Uuid(Uuid),
    }
    let site_filter = match raw_site_id.as_deref() {
        Some("global") => Some(SiteFilter::Global),
        Some(raw) if !raw.is_empty() && raw != "all" && is_zod_uuid(raw) => {
            Some(SiteFilter::Uuid(Uuid::parse_str(raw).unwrap()))
        }
        _ => None,
    };

    let mut params: Vec<SqlP> = vec![SqlP::S(_actor.tenant_id.as_str().to_string())];
    let mut where_parts: Vec<String> = vec!["tenant_id = $1::uuid".to_string()];
    if !status.is_empty() && status != "all" {
        params.push(SqlP::S(status.clone()));
        let n = params.len();
        where_parts.push(format!("status = ${n}"));
    }
    match &site_filter {
        Some(SiteFilter::Global) => {
            where_parts.push("cardinality(site_ids) = 0".to_string());
        }
        Some(SiteFilter::Uuid(sid)) if scope_mode == "global" => {
            let _ = sid;
            where_parts.push("cardinality(site_ids) = 0".to_string());
        }
        Some(SiteFilter::Uuid(sid)) if scope_mode == "exclusive" => {
            params.push(SqlP::U(*sid));
            let n = params.len();
            where_parts.push(format!("${n}::uuid = ANY(site_ids)"));
        }
        Some(SiteFilter::Uuid(sid)) => {
            params.push(SqlP::U(*sid));
            let n = params.len();
            where_parts.push(format!("(${n}::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)"));
        }
        None => {}
    }
    let sql = format!(
        "{CANDIDATE_SELECT} WHERE {} ORDER BY created_at DESC LIMIT 100",
        where_parts.join(" AND ")
    );
    let rows = bind_sql_params(sqlx::query(&sql), &params)
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;

    let site_rows = sqlx::query("SELECT id, name, theme_json FROM sites WHERE tenant_id = $1::uuid")
        .bind(_actor.tenant_id.as_str())
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;
    let mut site_map: HashMap<String, String> = HashMap::new();
    for s in &site_rows {
        let id = opt_uuid_row(s, "id").map(|u| u.to_string()).unwrap_or_default();
        let name = req_string(s, "name");
        let theme = s
            .try_get::<Option<Value>, _>("theme_json")
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let short = theme
            .as_object()
            .map(|o| js_or(o.get("shortName"), &name))
            .unwrap_or_else(|| name.clone());
        site_map.insert(id, short);
    }

    let mut items: Vec<Value> = Vec::new();
    for r in &rows {
        let c = CandidateRow::from_row(r);
        let mut mapped = candidate_to_json(&c);
        let ids: Vec<String> = c.site_ids.iter().map(|u| u.to_string()).collect();
        let is_global = ids.is_empty();
        let site_names: Vec<String> = if ids.is_empty() {
            vec!["全局通用".to_string()]
        } else {
            ids.iter()
                .map(|id| site_map.get(id).cloned().unwrap_or_else(|| id.clone()))
                .collect()
        };
        if let Some(obj) = mapped.as_object_mut() {
            obj.insert("isGlobal".into(), json!(is_global));
            obj.insert("siteNames".into(), json!(site_names));
        }
        items.push(mapped);
    }
    Ok(Json(json!({ "items": items })))
}

async fn generate_from_source(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let parsed = parse_json_body(&body)?;
    let input = parse_generate_from_source(&parsed).map_err(flatten_error)?;

    let src_row = sqlx::query(
        "SELECT id, title, site_ids, audience FROM knowledge_sources WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(input.source_id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(src) = src_row else {
        return Err(ApiError::NotFound("Knowledge source not found".into()));
    };
    let src_title = req_string(&src, "title");

    let payload = json!({
        "sourceId": input.source_id.to_string(),
        "sourceTitle": src_title,
        "count": input.count,
    });
    let created_by = actor_label_or(&actor, "system");
    let (job_id, job) = insert_async_job(&state.db, actor.tenant_id.as_str(), "faq_generate", &payload, &created_by).await?;

    let summary = format!(
        "从知识源「{}」触发 AI 生成 FAQ 任务（目标 {} 条）",
        src_title, input.count
    );
    let job_id_str = job_id.to_string();
    audit_log(
        &state,
        &actor,
        "faq.generate_from_source",
        "async_job",
        Some(&job_id_str),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({ "job": job })))
}

async fn mine_from_conversations(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let parsed = parse_json_body(&body)?;
    let input = parse_mine_conversations(&parsed).map_err(flatten_error)?;

    let mut payload = json!({
        "days": input.days,
        "siteId": input.site_id.map(|u| u.to_string()).unwrap_or_else(|| "all".to_string()),
        "maxItems": input.max_items,
    });
    if let Some(ids) = &input.conversation_ids {
        if !ids.is_empty() {
            payload["conversationIds"] =
                json!(ids.iter().map(|u| u.to_string()).collect::<Vec<_>>());
        }
    }
    let created_by = actor_label_or(&actor, "system");
    let (job_id, job) = insert_async_job(&state.db, actor.tenant_id.as_str(), "faq_mine", &payload, &created_by).await?;

    let summary = format!(
        "触发历史会话/知识缺口挖掘 FAQ 任务（目标 {} 条）",
        input.max_items
    );
    let job_id_str = job_id.to_string();
    audit_log(
        &state,
        &actor,
        "faq.mine_from_conversations",
        "async_job",
        Some(&job_id_str),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({ "job": job })))
}

/// Worker executor for `faq_generate` jobs.
pub(crate) async fn execute_faq_generate_job(
    state: &Arc<AppState>,
    job_id: Uuid,
    payload: &Value,
) -> Result<Value, String> {
    let tenant_id_owned = payload.get("tenantId").and_then(|v| v.as_str()).map(|s| s.to_string()).unwrap_or_else(|| crate::tenant::platform_tenant_id().to_string());
    let tenant_id = tenant_id_owned.as_str();
    if let Err(err) = crate::billing::assert_ai_features_available(&state.db, tenant_id).await {
        return Err(format!("{err}"));
    }
    let source_id_str = payload
        .get("sourceId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Missing sourceId in job payload".to_string())?;
    let source_id = Uuid::parse_str(source_id_str).map_err(|e| e.to_string())?;
    let count = payload
        .get("count")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f.trunc() as i64))
        })
        .unwrap_or(6);
    let src_row = sqlx::query(
        "SELECT id, title, site_ids, audience FROM knowledge_sources WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(source_id)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    let Some(src) = src_row else {
        return Err("Knowledge source not found".to_string());
    };
    let src_title = payload
        .get("sourceTitle")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| req_string(&src, "title"));
    let src_site_ids: Vec<Uuid> = src
        .try_get::<Option<Vec<Uuid>>, _>("site_ids")
        .ok()
        .flatten()
        .unwrap_or_default();
    let src_audience = req_string(&src, "audience");

    let chunk_rows = sqlx::query(
        "SELECT content FROM knowledge_chunks WHERE source_id = $1 ORDER BY created_at ASC LIMIT 16",
    )
    .bind(source_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    let chunks: Vec<String> = chunk_rows
        .iter()
        .map(|c| c.try_get::<String, _>("content").unwrap_or_default())
        .collect();
    crate::jobs_queue::set_job_progress(&state.db, job_id, tenant_id, "faq_generate", 1, 3)
        .await
        .map_err(|e| e.to_string())?;

    let generated = crate::ai_faq::generate_faq_from_source(
        &state.ai,
        &state.db,
        tenant_id,
        &src_title,
        &chunks,
        count,
    )
    .await;
    crate::jobs_queue::set_job_progress(&state.db, job_id, tenant_id, "faq_generate", 2, 3)
        .await
        .map_err(|e| e.to_string())?;

    let items = generated
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let origin_refs = json!([{
        "sourceId": source_id.to_string(),
        "sourceTitle": src_title,
    }])
    .to_string();
    let mut created_ids: Vec<String> = Vec::new();
    for item in items {
        let question = item
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let answer = item
            .get("answer")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let similar_val = item
            .get("similarQuestions")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let similar_json = similar_val.to_string();
        let dup_id = item
            .get("duplicateChunkId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .and_then(|s| Uuid::parse_str(s).ok());
        let dup_score: Option<String> = match item.get("duplicateScore") {
            Some(Value::Number(n)) => Some(n.to_string()),
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        };
        let ins = sqlx::query(
            "INSERT INTO faq_candidates (
               tenant_id, site_ids, audience, question, similar_questions_json, answer,
               origin_type, origin_refs_json, duplicate_chunk_id, duplicate_score, status
             ) VALUES (
               $1::uuid, $2, $3, $4, $5::jsonb, $6, 'source', $7::jsonb, $8, NULLIF($9::text, '')::numeric, 'draft'
             ) RETURNING id",
        )
        .bind(tenant_id)
        .bind(&src_site_ids)
        .bind(&src_audience)
        .bind(&question)
        .bind(&similar_json)
        .bind(&answer)
        .bind(&origin_refs)
        .bind(dup_id)
        .bind(dup_score)
        .fetch_one(&state.db)
        .await
        .map_err(|e| e.to_string())?;
        if let Some(id) = opt_uuid_row(&ins, "id") {
            created_ids.push(id.to_string());
        }
    }
    crate::jobs_queue::set_job_progress(&state.db, job_id, tenant_id, "faq_generate", 3, 3)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "mode": generated.get("mode").cloned().unwrap_or(Value::Null),
        "createdCount": created_ids.len(),
        "candidateIds": created_ids,
    }))
}

/// Worker executor for `faq_mine` jobs.
pub(crate) async fn execute_faq_mine_job(
    state: &Arc<AppState>,
    job_id: Uuid,
    payload: &Value,
) -> Result<Value, String> {
    let tenant_id_owned = payload.get("tenantId").and_then(|v| v.as_str()).map(|s| s.to_string()).unwrap_or_else(|| crate::tenant::platform_tenant_id().to_string());
    let tenant_id = tenant_id_owned.as_str();
    if let Err(err) = crate::billing::assert_ai_features_available(&state.db, tenant_id).await {
        return Err(format!("{err}"));
    }
    let days = payload
        .get("days")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f.trunc() as i64))
        })
        .unwrap_or(14);
    let site_id: Option<Uuid> = payload
        .get("siteId")
        .and_then(|v| v.as_str())
        .filter(|s| *s != "all" && !s.is_empty())
        .and_then(|s| Uuid::parse_str(s).ok());
    let max_items = payload
        .get("maxItems")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f.trunc() as i64))
        })
        .unwrap_or(8);
    let conversation_ids: Option<Vec<Uuid>> = payload
        .get("conversationIds")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().and_then(|s| Uuid::parse_str(s).ok()))
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());

    let mut params: Vec<SqlP> = vec![SqlP::S(tenant_id.to_string())];
    let mut where_parts: Vec<String> = vec!["c.tenant_id = $1::uuid".to_string()];
    let conv_ids_nonempty = conversation_ids.is_some();
    if conv_ids_nonempty {
        params.push(SqlP::UArr(conversation_ids.clone().unwrap()));
        where_parts.push("c.id = ANY($2::uuid[])".to_string());
    } else {
        params.push(SqlP::S(days.to_string()));
        where_parts.push("c.updated_at >= NOW() - ($2::text || ' days')::interval".to_string());
        if let Some(sid) = site_id {
            params.push(SqlP::U(sid));
            let n = params.len();
            where_parts.push(format!("c.site_id = ${n}"));
        }
    }
    let sql = format!(
        "SELECT c.id, c.site_id,
                (SELECT q.knowledge_gap_topic FROM qa_evaluations q WHERE q.conversation_id = c.id ORDER BY q.created_at DESC LIMIT 1) AS gap_topic
         FROM conversations c
         WHERE {}
         ORDER BY c.updated_at DESC
         LIMIT 15",
        where_parts.join(" AND ")
    );
    let conv_rows = bind_sql_params(sqlx::query(&sql), &params)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    crate::jobs_queue::set_job_progress(&state.db, job_id, tenant_id, "faq_mine", 1, 3)
        .await
        .map_err(|e| e.to_string())?;

    let mut transcripts: Vec<Value> = Vec::new();
    let mut transcript_ids: Vec<String> = Vec::new();
    let mut conv_site_ids: Vec<String> = Vec::new();
    for c in &conv_rows {
        let cid = opt_uuid_row(c, "id").unwrap_or_default();
        let cid_str = cid.to_string();
        let gap_topic = c
            .try_get::<Option<String>, _>("gap_topic")
            .ok()
            .flatten()
            .filter(|s| !s.is_empty());
        if let Some(ssid) = opt_uuid_row(c, "site_id") {
            let s = ssid.to_string();
            if !conv_site_ids.contains(&s) {
                conv_site_ids.push(s);
            }
        }
        let msg_rows = sqlx::query(
            "SELECT sender_type, content, internal_note FROM messages WHERE conversation_id = $1 ORDER BY created_at ASC LIMIT 16",
        )
        .bind(cid)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
        let messages: Vec<Value> = msg_rows
            .iter()
            .map(|m| {
                json!({
                    "senderType": req_string(m, "sender_type"),
                    "content": req_string(m, "content"),
                    "internalNote": m.try_get::<Option<bool>, _>("internal_note").ok().flatten().unwrap_or(false),
                })
            })
            .collect();
        transcripts.push(json!({
            "conversationId": cid_str,
            "knowledgeGapTopic": match gap_topic { Some(s) => Value::String(s), None => Value::Null },
            "messages": messages,
        }));
        transcript_ids.push(cid_str);
    }

    let mined = crate::ai_faq::mine_faq_from_conversations(
        &state.ai,
        &state.db,
        tenant_id,
        &transcripts,
        max_items,
    )
    .await;
    crate::jobs_queue::set_job_progress(&state.db, job_id, tenant_id, "faq_mine", 2, 3)
        .await
        .map_err(|e| e.to_string())?;

    let default_site_ids: Vec<Uuid> = if let Some(sid) = site_id {
        vec![sid]
    } else if conv_site_ids.len() == 1 {
        Uuid::parse_str(&conv_site_ids[0])
            .ok()
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    let origin_type = if conv_ids_nonempty {
        "gap"
    } else {
        "conversation_mining"
    };
    let origin_refs_json = json!(transcript_ids).to_string();
    let items = mined
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut created_ids: Vec<String> = Vec::new();
    for item in items {
        let question = item
            .get("question")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let answer = item
            .get("answer")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let similar_val = item
            .get("similarQuestions")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let similar_json = similar_val.to_string();
        let dup_id = item
            .get("duplicateChunkId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .and_then(|s| Uuid::parse_str(s).ok());
        let dup_score: Option<String> = match item.get("duplicateScore") {
            Some(Value::Number(n)) => Some(n.to_string()),
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => None,
        };
        let ins = sqlx::query(
            "INSERT INTO faq_candidates (
               tenant_id, site_ids, audience, question, similar_questions_json, answer,
               origin_type, origin_refs_json, duplicate_chunk_id, duplicate_score, status
             ) VALUES (
               $1::uuid, $2, 'public', $3, $4::jsonb, $5, $6, $7::jsonb, $8, NULLIF($9::text, '')::numeric, 'draft'
             ) RETURNING id",
        )
        .bind(tenant_id)
        .bind(&default_site_ids)
        .bind(&question)
        .bind(&similar_json)
        .bind(&answer)
        .bind(origin_type)
        .bind(&origin_refs_json)
        .bind(dup_id)
        .bind(dup_score)
        .fetch_one(&state.db)
        .await
        .map_err(|e| e.to_string())?;
        if let Some(id) = opt_uuid_row(&ins, "id") {
            created_ids.push(id.to_string());
        }
    }
    crate::jobs_queue::set_job_progress(&state.db, job_id, tenant_id, "faq_mine", 3, 3)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "mode": mined.get("mode").cloned().unwrap_or(Value::Null),
        "createdCount": created_ids.len(),
        "candidateIds": created_ids,
    }))
}

async fn update_candidate(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let parsed = parse_json_body(&body)?;
    let input = parse_update_candidate(&parsed).map_err(flatten_error)?;
    let id = parse_uuid_param(&id_raw)?;
    let Some(cur) = fetch_candidate(&state.db, _actor.tenant_id.as_str(), id).await? else {
        return Err(ApiError::NotFound("FAQ candidate not found".into()));
    };

    let question = input.question.unwrap_or(cur.question.clone());
    let similar_val = match input.similar_questions {
        Some(list) => json!(list),
        None => {
            if cur.similar_questions_json.is_null() {
                json!([])
            } else {
                cur.similar_questions_json.clone()
            }
        }
    };
    let answer = input.answer.unwrap_or(cur.answer.clone());
    let audience = input.audience.unwrap_or(cur.audience.clone());
    let site_ids = input.site_ids.unwrap_or(cur.site_ids.clone());
    let similar_json = similar_val.to_string();

    let updated_id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE faq_candidates
         SET question = $1, similar_questions_json = $2::jsonb, answer = $3,
             audience = $4, site_ids = $5, updated_at = NOW()
         WHERE id = $6
         RETURNING id",
    )
    .bind(&question)
    .bind(&similar_json)
    .bind(&answer)
    .bind(&audience)
    .bind(&site_ids)
    .bind(id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(_) = updated_id else {
        return Err(ApiError::NotFound("FAQ candidate not found".into()));
    };
    let row = fetch_candidate(&state.db, _actor.tenant_id.as_str(), id)
        .await?
        .ok_or_else(|| ApiError::NotFound("FAQ candidate not found".into()))?;
    Ok(Json(json!({ "item": candidate_to_json(&row) })))
}

async fn set_candidate_review_status(
    state: &Arc<AppState>,
    actor: &Actor,
    id_raw: &str,
    status: &str,
) -> Result<Json<Value>, ApiError> {
    let id = parse_uuid_param(id_raw)?;
    let label = actor_label_or(actor, "admin");
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE faq_candidates
         SET status = $1, reviewed_by = $2, updated_at = NOW()
         WHERE id = $3 AND tenant_id = $4::uuid
         RETURNING id",
    )
    .bind(status)
    .bind(&label)
    .bind(id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if updated.is_none() {
        return Err(ApiError::NotFound("FAQ candidate not found".into()));
    }
    let row = fetch_candidate(&state.db, actor.tenant_id.as_str(), id)
        .await?
        .ok_or_else(|| ApiError::NotFound("FAQ candidate not found".into()))?;
    Ok(Json(json!({ "item": candidate_to_json(&row) })))
}

async fn approve_candidate(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    set_candidate_review_status(&state, &actor, &id_raw, "approved").await
}

async fn reject_candidate(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    set_candidate_review_status(&state, &actor, &id_raw, "rejected").await
}

async fn delete_candidate(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let id = parse_uuid_param(&id_raw)?;
    let deleted: Option<Uuid> = sqlx::query_scalar(
        "DELETE FROM faq_candidates WHERE id = $1 AND tenant_id = $2::uuid RETURNING id",
    )
    .bind(id)
    .bind(_actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if deleted.is_none() {
        return Err(ApiError::NotFound("FAQ candidate not found".into()));
    }
    Ok(Json(json!({ "deleted": true, "id": id_raw })))
}

struct PublishOutcome {
    candidate: CandidateRow,
    source_id: String,
    already_published: bool,
}

async fn publish_one(
    state: &AppState,
    tenant_id: &str,
    id: Uuid,
    actor_label: &str,
) -> Result<PublishOutcome, ApiError> {
    let Some(c) = fetch_candidate(&state.db, tenant_id, id).await? else {
        return Err(ApiError::NotFound("FAQ candidate not found".into()));
    };
    if c.status == "published" && c.published_source_id.is_some() {
        return Ok(PublishOutcome {
            source_id: c.published_source_id.unwrap().to_string(),
            candidate: c,
            already_published: true,
        });
    }
    let similar: Vec<String> = if let Value::Array(arr) = &c.similar_questions_json {
        arr.iter()
            .map(|x| match x {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => js_string(Some(other)),
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("标准问题：{}", c.question));
    if !similar.is_empty() {
        lines.push(format!("常见问法：{}", similar.join(" / ")));
    }
    lines.push(format!("标准答复：{}", c.answer));
    let faq_text = lines.join("\n");
    let site_ids = c.site_ids.clone();
    let title = format!("FAQ · {}", js_slice(&c.question, 64));
    let source_url = format!("faq://candidate/{}", id);

    let source_id: Uuid = sqlx::query_scalar(
        "INSERT INTO knowledge_sources (
           tenant_id, type, title, source_url, raw_content, chunk_mode, site_ids, audience, sync_status, chunk_count, last_indexed_at
         ) VALUES ($1::uuid, 'faq', $2, $3, $4, 'none', $5, $6, 'synced', 1, NOW())
         RETURNING id",
    )
    .bind(tenant_id)
    .bind(&title)
    .bind(&source_url)
    .bind(&faq_text)
    .bind(&site_ids)
    .bind(&c.audience)
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;

    let emb = state
        .ai
        .embed_texts(tenant_id, &[faq_text.clone()], None)
        .await;
    let mut embed_info: Option<(Vec<f64>, Option<String>, i32)> = None;
    if let Some(ev) = emb.as_ref() {
        if let Some(v0) = ev
            .get("vectors")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_array())
        {
            if v0.len() == 1536 {
                let vec: Vec<f64> = v0.iter().filter_map(|x| x.as_f64()).collect();
                if vec.len() == 1536 {
                    let model = ev.get("model").and_then(|v| v.as_str()).map(|s| s.to_string());
                    let orig_dim = ev.get("origDim").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                    embed_info = Some((vec, model, orig_dim));
                }
            }
        }
    }
    let metadata = json!({
        "faqCandidateId": id.to_string(),
        "question": c.question,
    })
    .to_string();
    if let Some((vec, model, orig_dim)) = embed_info {
        let vector_lit = crate::ai_rag::vector_literal(&vec);
        sqlx::query(
            "INSERT INTO knowledge_chunks (
               tenant_id, source_id, site_ids, audience, content, embedding, embedding_model, embedding_dim, metadata_json
             ) VALUES ($1::uuid, $2, $3, $4, $5, $6::vector, $7, $8, $9::jsonb)",
        )
        .bind(tenant_id)
        .bind(source_id)
        .bind(&site_ids)
        .bind(&c.audience)
        .bind(&faq_text)
        .bind(&vector_lit)
        .bind(&model)
        .bind(orig_dim)
        .bind(&metadata)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
        sqlx::query("UPDATE knowledge_sources SET embedding_model = $1 WHERE id = $2")
            .bind(&model)
            .bind(source_id)
            .execute(&state.db)
            .await
            .map_err(db_err)?;
    } else {
        sqlx::query(
            "INSERT INTO knowledge_chunks (tenant_id, source_id, site_ids, audience, content, metadata_json)
             VALUES ($1::uuid, $2, $3, $4, $5, $6::jsonb)",
        )
        .bind(tenant_id)
        .bind(source_id)
        .bind(&site_ids)
        .bind(&c.audience)
        .bind(&faq_text)
        .bind(&metadata)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    }

    let _ = sqlx::query(
        "UPDATE faq_candidates
         SET status = 'published', published_source_id = $1, reviewed_by = $2, updated_at = NOW()
         WHERE id = $3",
    )
    .bind(source_id)
    .bind(actor_label)
    .bind(id)
    .execute(&state.db)
    .await
    .map_err(db_err)?;
    let updated_candidate = fetch_candidate(&state.db, tenant_id, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("FAQ candidate not found".into()))?;
    Ok(PublishOutcome {
        candidate: updated_candidate,
        source_id: source_id.to_string(),
        already_published: false,
    })
}

fn publish_outcome_json(out: &PublishOutcome) -> Value {
    json!({
        "candidate": candidate_to_json(&out.candidate),
        "sourceId": out.source_id,
        "alreadyPublished": out.already_published,
    })
}

async fn publish_candidate(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let id = parse_uuid_param(&id_raw)?;
    let label = actor_label_or(&actor, "admin");
    let out = publish_one(&state, actor.tenant_id.as_str(), id, &label).await?;
    let summary = format!(
        "发布 FAQ「{}」进入知识库",
        js_slice(&out.candidate.question, 48)
    );
    let meta = json!({ "sourceId": out.source_id });
    audit_log(
        &state,
        &actor,
        "faq.publish",
        "faq_candidate",
        Some(&id_raw),
        &summary,
        Some(&meta),
    )
    .await;
    Ok(Json(publish_outcome_json(&out)))
}

async fn batch_publish(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let parsed = parse_json_body(&body)?;
    let ids = parsed
        .as_object()
        .and_then(|o| o.get("ids"))
        .and_then(|v| v.as_array())
        .cloned();
    let Some(ids) = ids else {
        return Err(ApiError::BadRequest("请至少选择一条 FAQ 草稿".into()));
    };
    if ids.is_empty() {
        return Err(ApiError::BadRequest("请至少选择一条 FAQ 草稿".into()));
    }
    let label = actor_label_or(&actor, "admin");
    let mut published: Vec<String> = Vec::new();
    for item in ids {
        let Some(id_str) = item.as_str() else {
            return Err(ApiError::Internal("invalid input syntax for type uuid".into()));
        };
        let id = parse_uuid_param(id_str)?;
        let out = publish_one(&state, actor.tenant_id.as_str(), id, &label).await?;
        published.push(out.source_id);
    }
    let summary = format!("批量发布 {} 条 FAQ 至知识库", published.len());
    audit_log(
        &state,
        &actor,
        "faq.batch_publish",
        "faq_candidate",
        None,
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({
        "publishedCount": published.len(),
        "sourceIds": published,
    })))
}

// ---------------------------------------------------------------------------
// FaqDocsController handlers
// ---------------------------------------------------------------------------

fn site_public_url(site: Option<&SiteMeta>, slug: &str) -> Option<String> {
    if let Some(site) = site {
        if let Some(base) = &site.primary_faq_domain_url {
            return Some(format!("{base}/p/{slug}"));
        }
        if !site.site_key.is_empty() {
            return Some(format!("/faq/site/{}/p/{slug}", site.site_key));
        }
    }
    Some(format!("/faq/p/{slug}"))
}

async fn list_faqs(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["read"]).await?;
    let site_id_filter = q.get("siteId").cloned();
    let scope_mode = q.get("scopeMode").cloned().unwrap_or_else(|| "effective".to_string());
    let status_filter = q.get("status").cloned();
    let audience_filter = q.get("audience").cloned();
    let q_filter = q.get("q").cloned();

    let faq_rows = sqlx::query(
        "SELECT id, site_id, slug, question, summary, answer_md, category, keywords, audience, status,
                version, confidence::text AS confidence_text, source_conversation_ids, source_kb_ids,
                knowledge_source_id, storage_md_url, storage_html_url, question_hit_count, page_views,
                helpful_yes, helpful_no, published_at, updated_at
         FROM faq_documents WHERE tenant_id = $1::uuid ORDER BY updated_at DESC",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(db_err)?;
    let site_map = load_site_map(&state.db, _actor.tenant_id.as_str(),).await?;
    let all_conv_ids: Vec<Uuid> = faq_rows
        .iter()
        .flat_map(|r| {
            r.try_get::<Option<Vec<Uuid>>, _>("source_conversation_ids")
                .ok()
                .flatten()
                .unwrap_or_default()
        })
        .collect();
    let mut converted_conv_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !all_conv_ids.is_empty() {
        let direct = crate::unconverted::build_direct_conv_converted_sql("c");
        let conv_sql = format!(
            "SELECT c.id FROM conversations c
             WHERE c.tenant_id = $1::uuid AND c.id = ANY($2::uuid[]) AND {direct}"
        );
        let conv_rows = sqlx::query(&conv_sql)
            .bind(_actor.tenant_id.as_str())
            .bind(&all_conv_ids)
            .fetch_all(&state.db)
            .await
            .map_err(db_err)?;
        for r in &conv_rows {
            if let Some(id) = opt_uuid_row(r, "id") {
                converted_conv_ids.insert(id.to_string());
            }
        }
    }
    let pending_rows = sqlx::query(
        "SELECT faq_id, COUNT(*)::int AS cnt FROM faq_revisions
         WHERE tenant_id = $1::uuid AND status = 'pending_approval' AND action != 'create'
         GROUP BY faq_id",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(db_err)?;
    let mut pending_map: HashMap<String, i64> = HashMap::new();
    for r in &pending_rows {
        let fid = opt_uuid_row(r, "faq_id").map(|u| u.to_string()).unwrap_or_default();
        pending_map.insert(fid, int_row(r, "cnt", 0) as i64);
    }

    let mut all: Vec<Value> = Vec::new();
    for r in &faq_rows {
        let id = opt_uuid_row(r, "id").map(|u| u.to_string()).unwrap_or_default();
        let site_uuid = opt_uuid_row(r, "site_id");
        let site = site_uuid
            .map(|u| u.to_string())
            .and_then(|s| site_map.get(&s).cloned());
        let slug = req_string(r, "slug");
        let status = req_string(r, "status");
        let audience = req_string(r, "audience");
        let public_url = if status == "published" && audience == "public" {
            site_public_url(site.as_ref(), &slug)
                .map(Value::String)
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let pending_rev_count = pending_map.get(&id).copied().unwrap_or(0);
        let yes = int_row(r, "helpful_yes", 0) as f64;
        let no = int_row(r, "helpful_no", 0) as f64;
        let helpful_rate = if yes + no > 0.0 {
            let pct = ((yes / (yes + no)) * 100.0 * 10.0).round() / 10.0;
            js_num_value(pct)
        } else {
            Value::Null
        };
        let confidence = r
            .try_get::<Option<String>, _>("confidence_text")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.85);
        let conv_ids: Vec<Uuid> = r
            .try_get::<Option<Vec<Uuid>>, _>("source_conversation_ids")
            .ok()
            .flatten()
            .unwrap_or_default();
        let kb_ids: Vec<Uuid> = r
            .try_get::<Option<Vec<Uuid>>, _>("source_kb_ids")
            .ok()
            .flatten()
            .unwrap_or_default();
        let keywords: Vec<String> = r
            .try_get::<Option<Vec<String>>, _>("keywords")
            .ok()
            .flatten()
            .unwrap_or_default();
        let category_raw = req_string(r, "category");
        let category = if category_raw.is_empty() {
            "常见问题".to_string()
        } else {
            category_raw
        };
        let summary_raw = req_string(r, "summary");
        let item = json!({
            "id": id,
            "siteId": uuid_val(site_uuid),
            "siteName": site.as_ref().map(|s| s.short_name.clone()).unwrap_or_else(|| "全部站点".to_string()),
            "siteFullName": site.as_ref().map(|s| s.name.clone()).unwrap_or_else(|| "全部站点通用".to_string()),
            "siteKey": site.as_ref().map(|s| Value::String(s.site_key.clone())).unwrap_or(Value::Null),
            "slug": slug,
            "publicUrl": public_url,
            "sitePortalEnabled": site.as_ref().map(|s| s.portal_enabled).unwrap_or(true),
            "question": req_string(r, "question"),
            "summary": summary_raw,
            "answerMd": req_string(r, "answer_md"),
            "category": category,
            "keywords": keywords,
            "audience": audience,
            "status": status,
            "version": int_row(r, "version", 1),
            "confidence": js_num_value(confidence),
            "sourceConversationCount": conv_ids.len(),
            "sourceKbCount": kb_ids.len(),
            "knowledgeSourceId": uuid_val(opt_uuid_row(r, "knowledge_source_id")),
            "storageMdUrl": opt_string_val(r, "storage_md_url"),
            "storageHtmlUrl": opt_string_val(r, "storage_html_url"),
            "questionHitCount": int_row(r, "question_hit_count", 1),
            "pageViews": int_row(r, "page_views", 0),
            "helpfulYes": int_row(r, "helpful_yes", 0),
            "helpfulNo": int_row(r, "helpful_no", 0),
            "helpfulRate": helpful_rate,
            "pendingRevisionCount": pending_rev_count,
            "buyerSourced": conv_ids.iter().any(|cid| converted_conv_ids.contains(&cid.to_string())),
            "publishedAt": opt_iso_val(r, "published_at"),
            "updatedAt": opt_iso_val(r, "updated_at"),
        });
        all.push(item);
    }

    let site_filter_str = site_id_filter.as_deref().filter(|s| !s.is_empty());
    let site_scoped: Vec<Value> = all
        .into_iter()
        .filter(|f| {
            let Some(sf) = site_filter_str else {
                return true;
            };
            if sf == "all" {
                return true;
            }
            let f_site = f.get("siteId").and_then(|v| v.as_str());
            if sf == "global" || scope_mode == "global" {
                return f_site.is_none();
            }
            if scope_mode == "exclusive" {
                return f_site == Some(sf);
            }
            f_site == Some(sf) || f_site.is_none()
        })
        .collect();

    let total = site_scoped.len();
    let published = site_scoped
        .iter()
        .filter(|f| f["status"].as_str() == Some("published"))
        .count();
    let public_pages = site_scoped
        .iter()
        .filter(|f| {
            f["status"].as_str() == Some("published") && f["audience"].as_str() == Some("public")
        })
        .count();
    let pending_review: i64 = site_scoped
        .iter()
        .map(|f| {
            let base = if f["status"].as_str() == Some("pending_review") {
                1
            } else {
                0
            };
            let id = f["id"].as_str().unwrap_or("");
            base + pending_map.get(id).copied().unwrap_or(0)
        })
        .sum();
    let total_views: i64 = site_scoped
        .iter()
        .map(|f| f["pageViews"].as_i64().unwrap_or(0))
        .sum();
    let total_question_hits: i64 = site_scoped
        .iter()
        .map(|f| f["questionHitCount"].as_i64().unwrap_or(0))
        .sum();

    let items: Vec<Value> = site_scoped
        .into_iter()
        .filter(|f| {
            if let Some(st) = &status_filter {
                if !st.is_empty() && st != "all" && f["status"].as_str() != Some(st.as_str()) {
                    return false;
                }
            }
            if let Some(aud) = &audience_filter {
                if !aud.is_empty() && aud != "all" && f["audience"].as_str() != Some(aud.as_str()) {
                    return false;
                }
            }
            if let Some(qv) = &q_filter {
                let trimmed = qv.trim();
                if !trimmed.is_empty() {
                    let needle = trimmed.to_lowercase();
                    let kw_join = f["keywords"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str())
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_default();
                    let hay = format!(
                        "{} {} {} {} {}",
                        f["question"].as_str().unwrap_or(""),
                        f["summary"].as_str().unwrap_or(""),
                        kw_join,
                        f["category"].as_str().unwrap_or(""),
                        f["slug"].as_str().unwrap_or(""),
                    )
                    .to_lowercase();
                    if !hay.contains(&needle) {
                        return false;
                    }
                }
            }
            true
        })
        .collect();

    Ok(Json(json!({
        "summary": {
            "total": total,
            "published": published,
            "publicPages": public_pages,
            "pendingReview": pending_review,
            "totalViews": total_views,
            "totalQuestionHits": total_question_hits,
        },
        "items": items,
    })))
}

async fn get_faq_settings(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["read"]).await?;
    let settings = get_settings(&state).await?;
    Ok(Json(json!({ "settings": settings_to_json(&settings) })))
}

fn validate_redirect_url(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| {
        ApiError::BadRequest(format!(
            "跳转目标 URL 格式无效，必须以 http:// 或 https:// 开头：{trimmed}"
        ))
    })?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(ApiError::BadRequest(
            "跳转目标仅允许 http:// 或 https:// 协议".into(),
        ));
    }
    Ok(parsed.to_string())
}

async fn update_faq_settings(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let parsed = parse_json_body(&body)?;
    let input = parse_settings_input(&parsed).map_err(flatten_error)?;
    let current = get_settings(&state).await?;

    if let Some(dtk) = &input.default_theme_key {
        if !is_valid_theme_key(&dtk.trim().to_lowercase()) {
            return Err(ApiError::BadRequest(format!(
                "默认主题标识格式无效: {dtk}"
            )));
        }
    }
    let mut merged = current.clone();
    if let Some(v) = input.module_enabled {
        merged.module_enabled = v;
    }
    if let Some(v) = input.hide_menu_when_disabled {
        merged.hide_menu_when_disabled = v;
    }
    if let Some(v) = input.public_portal_enabled {
        merged.public_portal_enabled = v;
    }
    if let Some(v) = input.global_hub_enabled {
        merged.global_hub_enabled = v;
    }
    if let Some(v) = input.disabled_portal_action {
        merged.disabled_portal_action = v;
    }
    if let Some(v) = input.disabled_redirect_url {
        merged.disabled_redirect_url = v;
    }
    if let Some(v) = input.disabled_redirect_status {
        merged.disabled_redirect_status = v;
    }
    if let Some(v) = input.cname_target {
        merged.cname_target = v;
    }
    if let Some(v) = &input.default_theme_key {
        merged.default_theme_key = v.trim().to_lowercase();
    }
    if let Some(v) = input.auto_trigger_on_resolve {
        merged.auto_trigger_on_resolve = v;
    }
    if let Some(v) = input.auto_publish_enabled {
        merged.auto_publish_enabled = v;
    }
    if let Some(v) = input.auto_publish_confidence {
        merged.auto_publish_confidence = v;
    }
    if let Some(v) = input.require_review_for_updates {
        merged.require_review_for_updates = v;
    }
    if let Some(v) = input.duplicate_similarity_threshold {
        merged.duplicate_similarity_threshold = v;
    }
    if let Some(v) = input.sync_to_knowledge_base {
        merged.sync_to_knowledge_base = v;
    }
    if !merged.disabled_redirect_url.is_empty() {
        merged.disabled_redirect_url = validate_redirect_url(&merged.disabled_redirect_url)?;
    }
    if merged.disabled_portal_action == "redirect" && merged.disabled_redirect_url.is_empty() {
        return Err(ApiError::BadRequest(
            "平台级关闭行为设为「跳转外部域名」时，必须填写合法的跳转 URL".into(),
        ));
    }

    let faq_module = json!({
        "moduleEnabled": merged.module_enabled,
        "hideMenuWhenDisabled": merged.hide_menu_when_disabled,
        "publicPortalEnabled": merged.public_portal_enabled,
        "globalHubEnabled": merged.global_hub_enabled,
        "disabledPortalAction": merged.disabled_portal_action,
        "disabledRedirectUrl": merged.disabled_redirect_url,
        "disabledRedirectStatus": merged.disabled_redirect_status,
        "cnameTarget": merged.cname_target,
        "defaultThemeKey": merged.default_theme_key,
    });
    let faq_automation = json!({
        "autoTriggerOnResolve": merged.auto_trigger_on_resolve,
        "autoPublishEnabled": merged.auto_publish_enabled,
        "autoPublishConfidence": merged.auto_publish_confidence,
        "requireReviewForUpdates": merged.require_review_for_updates,
        "duplicateSimilarityThreshold": merged.duplicate_similarity_threshold,
        "syncToKnowledgeBase": merged.sync_to_knowledge_base,
    });
    sqlx::query(
        "UPDATE tenants
         SET model_policy_json = jsonb_set(
           jsonb_set(
             COALESCE(model_policy_json, '{}'::jsonb),
             '{faqAutomation}',
             $1::jsonb,
             true
           ),
           '{faqModule}',
           $2::jsonb,
           true
         )
         WHERE id = $3::uuid",
    )
    .bind(faq_automation.to_string())
    .bind(faq_module.to_string())
    .bind(actor.tenant_id.as_str())
    .execute(&state.db)
    .await
    .map_err(db_err)?;

    let summary = format!(
        "更新 FAQ 模块与前台全局策略（module={}, portal={}, hub={}）",
        if merged.module_enabled { "开" } else { "关" },
        if merged.public_portal_enabled { "开" } else { "关" },
        if merged.global_hub_enabled { "开" } else { "关" },
    );
    audit_log(
        &state,
        &actor,
        "faqs.settings.update",
        "faq_settings",
        Some("tenant_default"),
        &summary,
        None,
    )
    .await;
    Ok(Json(json!({ "settings": settings_to_json(&merged) })))
}

// ---------------------------------------------------------------------------
// Portal preview snapshot
// ---------------------------------------------------------------------------

fn serialize_faq_config(c: &SiteFaqConfig) -> Value {
    let links: Vec<Value> = c
        .header_links
        .iter()
        .map(|l| json!({"label": l.label, "url": l.url, "external": l.external}))
        .collect();
    json!({
        "faqEnabled": c.faq_enabled,
        "portalEnabled": c.portal_enabled,
        "disabledAction": c.disabled_action,
        "redirectUrl": c.redirect_url,
        "redirectStatus": c.redirect_status,
        "preservePathOnRedirect": c.preserve_path_on_redirect,
        "allowDefaultPathAccess": c.allow_default_path_access,
        "forcePrimaryDomain": c.force_primary_domain,
        "includeGlobalFaqs": c.include_global_faqs,
        "pageSize": c.page_size,
        "portalTitle": c.portal_title,
        "portalSubtitle": c.portal_subtitle,
        "logoUrl": c.logo_url,
        "faviconUrl": c.favicon_url,
        "homeUrl": c.home_url,
        "footerText": c.footer_text,
        "headerLinks": links,
        "seoDescription": c.seo_description,
        "seoRobotsIndex": c.seo_robots_index,
        "embedWidget": c.embed_widget,
        "themeKey": c.theme_key,
        "customCss": c.custom_css,
    })
}

fn serialize_domain_info(d: &SiteFaqDomainInfo) -> Value {
    json!({
        "id": d.id,
        "siteId": d.site_id,
        "domain": d.domain,
        "isPrimary": d.is_primary,
        "protocol": d.protocol,
        "verificationStatus": d.verification_status,
        "dnsRecordType": d.dns_record_type,
        "resolvedTargets": d.resolved_targets,
        "lastCheckedAt": match &d.last_checked_at { Some(s) => Value::String(s.clone()), None => Value::Null },
        "lastError": match &d.last_error { Some(s) => Value::String(s.clone()), None => Value::Null },
        "createdAt": d.created_at,
        "updatedAt": d.updated_at,
    })
}

fn serialize_portal_site(s: &PortalSiteRecord) -> Value {
    let domains: Vec<Value> = s.domains.iter().map(serialize_domain_info).collect();
    json!({
        "id": s.id,
        "siteKey": s.site_key,
        "name": s.name,
        "shortName": s.short_name,
        "status": s.status,
        "themeColor": s.theme_color,
        "primaryAllowedDomain": s.primary_allowed_domain,
        "faqConfig": serialize_faq_config(&s.faq_config),
        "domains": domains,
        "primaryDomain": match &s.primary_domain { Some(d) => serialize_domain_info(d), None => Value::Null },
    })
}

fn preview_build_paths(
    req_meta: &PortalRequestMeta,
    site: Option<&PortalSiteRecord>,
    theme_key: &str,
    release_no: &str,
) -> Value {
    let custom = req_meta.mode == "custom_domain";
    let base_path = if custom {
        String::new()
    } else if let Some(s) = site {
        format!("/faq/site/{}", js_encode_uri_component(&s.site_key))
    } else {
        "/faq".to_string()
    };
    let home = if base_path.is_empty() {
        "/".to_string()
    } else {
        base_path.clone()
    };
    let sitemap = if custom {
        "/sitemap.xml".to_string()
    } else if let Some(s) = site {
        format!(
            "/faq/site/{}/sitemap.xml",
            js_encode_uri_component(&s.site_key)
        )
    } else {
        "/sitemap-faq.xml".to_string()
    };
    json!({
        "mode": req_meta.mode,
        "basePath": base_path,
        "home": home,
        "list": format!("{base_path}/list"),
        "sitemap": sitemap,
        "assetBase": format!("/faq-assets/{theme_key}"),
        "assetVersion": release_no,
        "feedbackApiBase": "/api/v1/public/faqs",
        "widgetScriptUrl": "/widget/smart.js",
    })
}

fn preview_build_site_view(req_meta: &PortalRequestMeta, site: Option<&PortalSiteRecord>) -> Value {
    let Some(site) = site else {
        return json!({
            "id": null,
            "siteKey": null,
            "name": "客服系统",
            "shortName": "AIChat",
            "portalTitle": "客服系统 · 帮助中心",
            "portalSubtitle": "多站点官方常见问题与权威操作指南，由 客服系统（AIChat）持续维护更新",
            "themeColor": "#0F62FE",
            "logoUrl": "",
            "faviconUrl": "",
            "homeUrl": "",
            "footerText": format!("© {} 客服系统 (AIChat) · 自进化 FAQ 帮助中心", Utc::now().year()),
            "headerLinks": [],
            "embedWidget": false,
            "isGlobalHub": true,
            "isCustomDomain": false,
            "primaryDomain": null,
        });
    };
    let links: Vec<Value> = site
        .faq_config
        .header_links
        .iter()
        .map(|l| json!({"label": l.label, "url": l.url, "external": l.external}))
        .collect();
    json!({
        "id": site.id,
        "siteKey": site.site_key,
        "name": site.name,
        "shortName": site.short_name,
        "portalTitle": site.faq_config.portal_title,
        "portalSubtitle": site.faq_config.portal_subtitle,
        "themeColor": site.theme_color,
        "logoUrl": site.faq_config.logo_url,
        "faviconUrl": site.faq_config.favicon_url,
        "homeUrl": site.faq_config.home_url,
        "footerText": site.faq_config.footer_text,
        "headerLinks": links,
        "embedWidget": site.faq_config.embed_widget,
        "isGlobalHub": false,
        "isCustomDomain": req_meta.mode == "custom_domain",
        "primaryDomain": site.primary_domain.as_ref().map(|d| d.domain.clone()),
    })
}

fn preview_map_card(
    row: &PgRow,
    site_map: &HashMap<String, PortalSiteRecord>,
    base_path: &str,
) -> Value {
    let site_uuid = opt_uuid_row(row, "site_id");
    let s_meta = site_uuid.and_then(|u| site_map.get(&u.to_string()));
    let category_raw = req_string(row, "category");
    let category = if category_raw.is_empty() {
        "常见问题".to_string()
    } else {
        category_raw
    };
    let updated_iso = row_opt_dt(row, "updated_at")
        .map(iso_utc)
        .unwrap_or_else(|| iso_utc(Utc::now()));
    let clean_base = base_path.trim_end_matches('/');
    let slug = req_string(row, "slug");
    let question = req_string(row, "question");
    let answer_md = req_string(row, "answer_md");
    let summary_raw = req_string(row, "summary");
    let summary = if !summary_raw.is_empty() {
        summary_raw
    } else {
        js_slice(&strip_md_runs(&answer_md).trim().to_string(), 140)
    };
    let keywords: Vec<String> = row
        .try_get::<Option<Vec<String>>, _>("keywords")
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .take(5)
        .collect();
    let id = opt_uuid_row(row, "id").map(|u| u.to_string()).unwrap_or_default();
    let updated_date = js_slice(&updated_iso, 10);
    json!({
        "id": id,
        "slug": slug,
        "url": format!("{clean_base}/p/{}", js_encode_uri_component(&slug)),
        "question": question,
        "summary": summary,
        "category": category,
        "categoryUrl": format!("{clean_base}/category/{}", js_encode_uri_component(&category)),
        "keywords": keywords,
        "siteName": s_meta.map(|s| s.name.clone()).unwrap_or_else(|| "全部站点通用".to_string()),
        "siteShortName": s_meta.map(|s| s.short_name.clone()).unwrap_or_else(|| "通用".to_string()),
        "siteKey": s_meta.map(|s| Value::String(s.site_key.clone())).unwrap_or(Value::Null),
        "version": int_row(row, "version", 1),
        "pageViews": int_row(row, "page_views", 0),
        "questionHitCount": int_row(row, "question_hit_count", 1),
        "helpfulYes": int_row(row, "helpful_yes", 0),
        "helpfulNo": int_row(row, "helpful_no", 0),
        "updatedAt": updated_iso,
        "updatedDate": updated_date,
    })
}

async fn build_preview_snapshot(
    state: &AppState,
    tenant_id: &str,
    site_query: Option<String>,
) -> Result<Value, ApiError> {
    let platform = get_platform_settings(state).await.map_err(ApiError::Internal)?;
    let all_sites = load_all_sites(state, &platform, tenant_id)
        .await
        .map_err(ApiError::Internal)?;
    let target_site: Option<PortalSiteRecord> = match site_query.as_deref().filter(|s| !s.is_empty()) {
        Some(key) => all_sites
            .iter()
            .find(|s| s.id == key || s.site_key == key)
            .cloned(),
        None => all_sites.first().cloned(),
    };
    let host = target_site
        .as_ref()
        .and_then(|s| s.primary_domain.as_ref())
        .map(|d| d.domain.clone())
        .unwrap_or_else(|| "127.0.0.1:4175".to_string());
    let req_meta = PortalRequestMeta {
        mode: "custom_domain".to_string(),
        host: host.clone(),
        protocol: "http".to_string(),
        request_path: "/".to_string(),
        query_string: String::new(),
    };
    let theme_key = target_site
        .as_ref()
        .map(|s| s.faq_config.theme_key.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if platform.default_theme_key.is_empty() {
                "default".to_string()
            } else {
                platform.default_theme_key.clone()
            }
        });
    let paths = preview_build_paths(&req_meta, target_site.as_ref(), &theme_key, "PREVIEW");
    let site_view = preview_build_site_view(&req_meta, target_site.as_ref());
    let site_map: HashMap<String, PortalSiteRecord> = all_sites
        .iter()
        .map(|s| (s.id.clone(), s.clone()))
        .collect();

    let mut faq_rows = if let Some(ts) = &target_site {
        let sid = Uuid::parse_str(&ts.id).map_err(|e| ApiError::Internal(e.to_string()))?;
        let scope = if ts.faq_config.include_global_faqs {
            " AND (site_id = $2 OR site_id IS NULL)"
        } else {
            " AND site_id = $2"
        };
        let sql = format!(
            "SELECT id, site_id, slug, question, summary, answer_md, category, keywords, version, page_views,
                    question_hit_count, helpful_yes, helpful_no, updated_at
             FROM faq_documents
             WHERE tenant_id = $1::uuid AND status = 'published' AND audience = 'public'{scope}
             ORDER BY question_hit_count DESC, updated_at DESC
             LIMIT 40"
        );
        sqlx::query(&sql)
            .bind(tenant_id)
            .bind(sid)
            .fetch_all(&state.db)
            .await
            .map_err(db_err)?
    } else {
        sqlx::query(
            "SELECT id, site_id, slug, question, summary, answer_md, category, keywords, version, page_views,
                    question_hit_count, helpful_yes, helpful_no, updated_at
             FROM faq_documents
             WHERE tenant_id = $1::uuid AND status = 'published' AND audience = 'public'
             ORDER BY question_hit_count DESC, updated_at DESC
             LIMIT 40",
        )
        .bind(tenant_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?
    };
    // Keep rows for detailsBySlug; cards preserve same order.
    let _ = &mut faq_rows;

    let cards: Vec<Value> = faq_rows
        .iter()
        .map(|r| preview_map_card(r, &site_map, ""))
        .collect();
    let mut cat_order: Vec<(String, i64)> = Vec::new();
    let mut tag_order: Vec<(String, i64)> = Vec::new();
    for c in &cards {
        let cat = c["category"].as_str().unwrap_or("").to_string();
        if let Some(entry) = cat_order.iter_mut().find(|(n, _)| *n == cat) {
            entry.1 += 1;
        } else {
            cat_order.push((cat, 1));
        }
        if let Some(kws) = c["keywords"].as_array() {
            for k in kws {
                let kw = k.as_str().unwrap_or("").to_string();
                if let Some(entry) = tag_order.iter_mut().find(|(n, _)| *n == kw) {
                    entry.1 += 1;
                } else {
                    tag_order.push((kw, 1));
                }
            }
        }
    }
    let categories: Vec<Value> = cat_order
        .iter()
        .map(|(name, count)| {
            json!({
                "name": name,
                "count": count,
                "url": format!("/category/{}", js_encode_uri_component(name)),
            })
        })
        .collect();
    let hot_keywords: Vec<Value> = tag_order
        .iter()
        .take(10)
        .map(|(keyword, count)| {
            json!({
                "keyword": keyword,
                "count": count,
                "url": format!("/tag/{}", js_encode_uri_component(keyword)),
            })
        })
        .collect();
    let hot_kw_names: Vec<String> = hot_keywords
        .iter()
        .filter_map(|k| k["keyword"].as_str().map(|s| s.to_string()))
        .collect();
    let custom_css = sanitize_custom_css(
        target_site
            .as_ref()
            .map(|s| s.faq_config.custom_css.as_str())
            .unwrap_or(""),
    );

    let base_ctx = |m: &mut Map<String, Value>| {
        m.insert("themeKey".into(), json!(theme_key));
        m.insert("releaseNo".into(), json!("PREVIEW"));
        m.insert("site".into(), site_view.clone());
        m.insert("paths".into(), paths.clone());
        m.insert("customCss".into(), json!(custom_css));
        m.insert("nowYear".into(), json!(Utc::now().year()));
    };

    let mut home = Map::new();
    base_ctx(&mut home);
    home.insert("pageType".into(), json!("home"));
    home.insert(
        "seo".into(),
        json!({
            "title": site_view["portalTitle"],
            "description": site_view["portalSubtitle"],
            "keywords": hot_kw_names,
            "canonicalUrl": format!("http://{host}/"),
            "robots": "noindex,nofollow",
            "ogType": "website",
            "jsonLd": [],
        }),
    );
    home.insert(
        "home".into(),
        json!({
            "totalFaqs": cards.len(),
            "totalCategories": categories.len(),
            "hotKeywords": hot_keywords,
            "categories": categories,
            "featuredFaqs": cards.iter().take(8).cloned().collect::<Vec<_>>(),
            "recentFaqs": cards.iter().take(6).cloned().collect::<Vec<_>>(),
        }),
    );

    let mut list = Map::new();
    base_ctx(&mut list);
    list.insert("pageType".into(), json!("list"));
    list.insert(
        "seo".into(),
        json!({
            "title": format!("全部常见问题 - {}", site_view["portalTitle"].as_str().unwrap_or("")),
            "description": site_view["portalSubtitle"],
            "keywords": hot_kw_names,
            "canonicalUrl": format!("http://{host}/list"),
            "robots": "noindex,nofollow",
            "ogType": "website",
            "jsonLd": [],
        }),
    );
    let total = cards.len();
    list.insert(
        "list".into(),
        json!({
            "query": "",
            "activeCategory": "",
            "activeTag": "",
            "sort": "hot",
            "sortUrls": {"hot": "/list?sort=hot", "newest": "/list?sort=newest", "helpful": "/list?sort=helpful"},
            "total": total,
            "categories": categories,
            "popularTags": hot_keywords,
            "items": cards,
            "pagination": {
                "page": 1,
                "pageSize": 12,
                "total": total,
                "totalPages": std::cmp::max(1, (total + 11) / 12),
                "hasPrev": false,
                "hasNext": total > 12,
                "prevUrl": null,
                "nextUrl": if total > 12 { Value::String("/list?page=2".into()) } else { Value::Null },
                "pages": [{"number": 1, "url": "/list?page=1", "active": true}],
            },
        }),
    );

    let mut details_by_slug = Map::new();
    let detail_count = std::cmp::min(faq_rows.len(), 20);
    for i in 0..detail_count {
        let row = &faq_rows[i];
        let card = &cards[i];
        let answer_md = req_string(row, "answer_md");
        let (answer_html, toc) = render_safe_markdown_with_toc(&answer_md);
        let slug = card["slug"].as_str().unwrap_or("").to_string();
        let question = card["question"].as_str().unwrap_or("").to_string();
        let card_keywords: Vec<String> = card["keywords"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let kw_tags: Vec<Value> = card_keywords
            .iter()
            .map(|k| {
                json!({
                    "keyword": k,
                    "url": format!("/tag/{}", js_encode_uri_component(k)),
                })
            })
            .collect();
        let related: Vec<Value> = cards
            .iter()
            .filter(|c| c["slug"].as_str() != Some(slug.as_str()))
            .take(4)
            .cloned()
            .collect();
        let prev_faq = if i > 0 {
            let p = &cards[i - 1];
            json!({
                "slug": p["slug"],
                "question": p["question"],
                "url": p["url"],
            })
        } else {
            Value::Null
        };
        let next_faq = if i < cards.len() - 1 {
            let n = &cards[i + 1];
            json!({
                "slug": n["slug"],
                "question": n["question"],
                "url": n["url"],
            })
        } else {
            Value::Null
        };
        let mut detail_ctx = Map::new();
        base_ctx(&mut detail_ctx);
        detail_ctx.insert("pageType".into(), json!("detail"));
        detail_ctx.insert(
            "seo".into(),
            json!({
                "title": format!("{question} - {}", site_view["portalTitle"].as_str().unwrap_or("")),
                "description": card["summary"],
                "keywords": card_keywords,
                "canonicalUrl": format!("http://{host}/p/{}", js_encode_uri_component(&slug)),
                "robots": "noindex,nofollow",
                "ogType": "article",
                "jsonLd": [],
            }),
        );
        detail_ctx.insert(
            "detail".into(),
            json!({
                "id": card["id"],
                "slug": slug,
                "question": question,
                "summary": card["summary"],
                "answerHtml": answer_html,
                "category": card["category"],
                "categoryUrl": card["categoryUrl"],
                "keywords": kw_tags,
                "siteName": card["siteName"],
                "version": card["version"],
                "pageViews": card["pageViews"],
                "sourceConversationCount": 0,
                "helpfulYes": card["helpfulYes"],
                "helpfulNo": card["helpfulNo"],
                "updatedAt": card["updatedAt"],
                "updatedDate": card["updatedDate"],
                "toc": toc,
                "relatedFaqs": related,
                "prevFaq": prev_faq,
                "nextFaq": next_faq,
            }),
        );
        details_by_slug.insert(slug, Value::Object(detail_ctx));
    }
    let detail = if let Some(first) = cards.first() {
        let slug = first["slug"].as_str().unwrap_or("");
        details_by_slug.get(slug).cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let mut unavailable = Map::new();
    base_ctx(&mut unavailable);
    unavailable.insert("pageType".into(), json!("unavailable"));
    unavailable.insert(
        "seo".into(),
        json!({
            "title": format!("帮助中心暂未开放 - {}", site_view["name"].as_str().unwrap_or("")),
            "description": "当前帮助中心暂未对外开放",
            "keywords": [],
            "canonicalUrl": format!("http://{host}/"),
            "robots": "noindex,nofollow",
            "ogType": "website",
            "jsonLd": [],
        }),
    );
    let home_url = site_view["homeUrl"].as_str().unwrap_or("").to_string();
    unavailable.insert(
        "unavailable".into(),
        json!({
            "headline": "帮助中心暂未开放",
            "message": "当前站点暂未开启在线 FAQ 帮助中心或正在维护升级中，请返回官网获取支持。",
            "homeUrl": home_url,
            "homeLabel": if home_url.is_empty() { "" } else { "返回官网" },
        }),
    );

    Ok(json!({
        "site": match &target_site { Some(s) => serialize_portal_site(s), None => Value::Null },
        "contexts": {
            "home": Value::Object(home),
            "list": Value::Object(list),
            "detail": detail,
            "detailsBySlug": Value::Object(details_by_slug),
            "unavailable": Value::Object(unavailable),
        },
    }))
}

async fn get_portal_preview_data(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["read"]).await?;
    let site_id = q.get("siteId").cloned();
    Ok(Json(build_preview_snapshot(&state, _actor.tenant_id.as_str(), site_id).await?))
}

async fn list_pending_revisions(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["read"]).await?;
    let raw_site = q.get("siteId").cloned();
    let site_id = raw_site
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "all" && is_zod_uuid(s))
        .and_then(|s| Uuid::parse_str(s).ok());

    let sql = if site_id.is_some() {
        "SELECT r.*, f.slug, f.site_id, f.status AS faq_status, f.audience, f.category, f.keywords
         FROM faq_revisions r
         JOIN faq_documents f ON f.id = r.faq_id
         WHERE r.tenant_id = $1::uuid AND r.status = 'pending_approval'
           AND (f.site_id = $2 OR f.site_id IS NULL)
         ORDER BY COALESCE((r.diff_meta_json->>'buyerConverted')::boolean, FALSE) DESC, r.created_at DESC
         LIMIT 50"
    } else {
        "SELECT r.*, f.slug, f.site_id, f.status AS faq_status, f.audience, f.category, f.keywords
         FROM faq_revisions r
         JOIN faq_documents f ON f.id = r.faq_id
         WHERE r.tenant_id = $1::uuid AND r.status = 'pending_approval'
         ORDER BY COALESCE((r.diff_meta_json->>'buyerConverted')::boolean, FALSE) DESC, r.created_at DESC
         LIMIT 50"
    };
    let mut query = sqlx::query(sql).bind(_actor.tenant_id.as_str());
    if let Some(sid) = site_id {
        query = query.bind(sid);
    }
    let rows = query.fetch_all(&state.db).await.map_err(db_err)?;
    let site_map = load_site_map(&state.db, _actor.tenant_id.as_str(),).await?;
    let mut items: Vec<Value> = Vec::new();
    for r in &rows {
        let site_uuid = opt_uuid_row(r, "site_id");
        let site = site_uuid
            .and_then(|u| site_map.get(&u.to_string()))
            .cloned();
        let diff_meta_raw = r
            .try_get::<Option<Value>, _>("diff_meta_json")
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        let diff_meta = if js_truthy(Some(&diff_meta_raw)) {
            diff_meta_raw
        } else {
            json!({})
        };
        let buyer_converted = diff_meta
            .get("buyerConverted")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        items.push(json!({
            "id": opt_uuid_row(r, "id").map(|u| u.to_string()).unwrap_or_default(),
            "faqId": opt_uuid_row(r, "faq_id").map(|u| u.to_string()).unwrap_or_default(),
            "slug": req_string(r, "slug"),
            "siteName": site.as_ref().map(|s| s.short_name.clone()).unwrap_or_else(|| "全部站点".to_string()),
            "faqStatus": req_string(r, "faq_status"),
            "audience": req_string(r, "audience"),
            "category": req_string(r, "category"),
            "version": int_row(r, "version", 1),
            "action": req_string(r, "action"),
            "triggerSource": req_string(r, "trigger_source"),
            "triggerConversationId": uuid_val(opt_uuid_row(r, "trigger_conversation_id")),
            "changeSummary": req_string(r, "change_summary"),
            "prevQuestion": match r.try_get::<Option<String>, _>("prev_question").ok().flatten() { Some(s) => Value::String(s), None => Value::Null },
            "prevAnswerMd": match r.try_get::<Option<String>, _>("prev_answer_md").ok().flatten() { Some(s) => Value::String(s), None => Value::Null },
            "newQuestion": req_string(r, "new_question"),
            "newAnswerMd": req_string(r, "new_answer_md"),
            "diffMeta": diff_meta,
            "buyerConverted": buyer_converted,
            "createdBy": req_string(r, "created_by"),
            "createdAt": opt_iso_val(r, "created_at"),
        }));
    }
    Ok(Json(json!({ "items": items })))
}

async fn list_faq_jobs(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["read"]).await?;
    let limit_raw = q.get("limit").cloned().unwrap_or_else(|| "40".to_string());
    let parsed_num = {
        let trimmed = limit_raw.trim();
        if trimmed.is_empty() {
            0.0
        } else {
            trimmed.parse::<f64>().unwrap_or(f64::NAN)
        }
    };
    let limit_val = if parsed_num.is_nan() || parsed_num == 0.0 {
        40.0
    } else {
        parsed_num
    };
    let limit = limit_val.clamp(1.0, 100.0) as i64;
    let raw_site = q.get("siteId").cloned();
    let site_id = raw_site
        .as_deref()
        .filter(|s| !s.is_empty() && *s != "all" && is_zod_uuid(s))
        .and_then(|s| Uuid::parse_str(s).ok());

    let (sql, site_cond, limit_ph) = if site_id.is_some() {
        (
            "SELECT j.*, j.confidence::text AS confidence_text, f.slug AS target_slug, f.question AS target_question, f.status AS target_status, f.audience AS target_audience
             FROM faq_generation_jobs j
             LEFT JOIN faq_documents f ON f.id = j.target_faq_id
             WHERE j.tenant_id = $1::uuid AND (j.site_id = $2 OR j.site_id IS NULL)
             ORDER BY j.created_at DESC
             LIMIT $3",
            true,
            "$3",
        )
    } else {
        (
            "SELECT j.*, j.confidence::text AS confidence_text, f.slug AS target_slug, f.question AS target_question, f.status AS target_status, f.audience AS target_audience
             FROM faq_generation_jobs j
             LEFT JOIN faq_documents f ON f.id = j.target_faq_id
             WHERE j.tenant_id = $1::uuid
             ORDER BY j.created_at DESC
             LIMIT $2",
            false,
            "$2",
        )
    };
    let _ = (site_cond, limit_ph);
    let mut query = sqlx::query(sql).bind(_actor.tenant_id.as_str());
    if let Some(sid) = site_id {
        query = query.bind(sid);
    }
    query = query.bind(limit);
    let rows = query.fetch_all(&state.db).await.map_err(db_err)?;
    let site_map = load_site_map(&state.db, _actor.tenant_id.as_str(),).await?;
    let mut items: Vec<Value> = Vec::new();
    for r in &rows {
        let site_uuid = opt_uuid_row(r, "site_id");
        let site = site_uuid.and_then(|u| site_map.get(&u.to_string()).cloned());
        let slug_opt = r
            .try_get::<Option<String>, _>("target_slug")
            .ok()
            .flatten();
        let target_slug_val = match &slug_opt {
            Some(s) if !s.is_empty() => Value::String(s.clone()),
            _ => Value::Null,
        };
        let target_question_raw = r
            .try_get::<Option<String>, _>("target_question")
            .ok()
            .flatten();
        let target_question_val = match &target_question_raw {
            Some(s) if !s.is_empty() => Value::String(s.clone()),
            _ => Value::Null,
        };
        let target_status = r
            .try_get::<Option<String>, _>("target_status")
            .ok()
            .flatten();
        let target_audience = r
            .try_get::<Option<String>, _>("target_audience")
            .ok()
            .flatten();
        let target_public_url = match (&slug_opt, target_status.as_deref(), target_audience.as_deref()) {
            (Some(slug), Some("published"), Some("public")) if !slug.is_empty() => {
                site_public_url(site.as_ref(), slug)
                    .map(Value::String)
                    .unwrap_or(Value::Null)
            }
            _ => Value::Null,
        };
        let confidence = match r
            .try_get::<Option<String>, _>("confidence_text")
            .ok()
            .flatten()
        {
            Some(s) => match s.parse::<f64>() {
                Ok(f) => js_num_value(f),
                Err(_) => Value::Null,
            },
            None => Value::Null,
        };
        let matched_keywords: Vec<String> = r
            .try_get::<Option<Vec<String>>, _>("matched_keywords")
            .ok()
            .flatten()
            .unwrap_or_default();
        let candidate_faqs = r
            .try_get::<Option<Value>, _>("candidate_faqs_json")
            .ok()
            .flatten()
            .filter(|v| v.is_array())
            .unwrap_or_else(|| json!([]));
        items.push(json!({
            "id": opt_uuid_row(r, "id").map(|u| u.to_string()).unwrap_or_default(),
            "triggerType": req_string(r, "trigger_type"),
            "conversationId": uuid_val(opt_uuid_row(r, "conversation_id")),
            "siteId": uuid_val(site_uuid),
            "siteName": site.as_ref().map(|s| s.short_name.clone()).unwrap_or_else(|| "全部站点".to_string()),
            "analyzedMessageCount": int_row(r, "analyzed_message_count", 0),
            "inputText": req_string(r, "input_text"),
            "extractedQuestion": req_string(r, "extracted_question"),
            "matchedKeywords": matched_keywords,
            "candidateFaqs": candidate_faqs,
            "decision": req_string(r, "decision"),
            "decisionReason": req_string(r, "decision_reason"),
            "targetFaqId": uuid_val(opt_uuid_row(r, "target_faq_id")),
            "targetSlug": target_slug_val,
            "targetQuestion": target_question_val,
            "targetPublicUrl": target_public_url,
            "confidence": confidence,
            "engineMode": req_string(r, "engine_mode"),
            "status": req_string(r, "status"),
            "createdAt": opt_iso_val(r, "created_at"),
        }));
    }
    Ok(Json(json!({ "items": items })))
}

async fn get_faq_detail(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["read"]).await?;
    let id = parse_uuid_param(&id_raw)?;
    let Some(f) = fetch_faq_doc(&state.db, id, _actor.tenant_id.as_str()).await? else {
        return Err(ApiError::NotFound("FAQ not found".into()));
    };
    let site_map = load_site_map(&state.db, _actor.tenant_id.as_str(),).await?;
    let site = f
        .site_id
        .and_then(|sid| site_map.get(&sid.to_string()).cloned());
    let rev_rows = sqlx::query(
        "SELECT * FROM faq_revisions WHERE faq_id = $1 AND tenant_id = $2::uuid ORDER BY created_at DESC LIMIT 30",
    )
    .bind(id)
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db)
    .await
    .map_err(db_err)?;
    let linked_convs: Vec<Value> = if !f.source_conversation_ids.is_empty() {
        let rows = sqlx::query(
            "SELECT c.id, c.summary, c.status, c.updated_at, v.name AS visitor_name
             FROM conversations c
             JOIN visitors v ON v.id = c.visitor_id
             WHERE c.id = ANY($1::uuid[])
             ORDER BY c.updated_at DESC",
        )
        .bind(&f.source_conversation_ids)
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;
        rows.iter()
            .map(|c| {
                json!({
                    "id": opt_uuid_row(c, "id").map(|u| u.to_string()).unwrap_or_default(),
                    "summary": match c.try_get::<Option<String>, _>("summary").ok().flatten() { Some(s) => Value::String(s), None => Value::Null },
                    "status": req_string(c, "status"),
                    "visitorName": match c.try_get::<Option<String>, _>("visitor_name").ok().flatten() { Some(s) => Value::String(s), None => Value::Null },
                    "updatedAt": opt_iso_val(c, "updated_at"),
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let public_url = if f.status == "published" && f.audience == "public" {
        site_public_url(site.as_ref(), &f.slug)
            .map(Value::String)
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let answer_html = if !f.answer_html.is_empty() {
        f.answer_html.clone()
    } else {
        render_md_to_html(&f.answer_md)
    };
    let confidence = f
        .confidence_text
        .as_deref()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.85);
    let revisions: Vec<Value> = rev_rows
        .iter()
        .map(|r| {
            json!({
                "id": opt_uuid_row(r, "id").map(|u| u.to_string()).unwrap_or_default(),
                "version": int_row(r, "version", 1),
                "action": req_string(r, "action"),
                "triggerSource": req_string(r, "trigger_source"),
                "triggerConversationId": uuid_val(opt_uuid_row(r, "trigger_conversation_id")),
                "changeSummary": req_string(r, "change_summary"),
                "prevQuestion": match r.try_get::<Option<String>, _>("prev_question").ok().flatten() { Some(s) => Value::String(s), None => Value::Null },
                "prevAnswerMd": match r.try_get::<Option<String>, _>("prev_answer_md").ok().flatten() { Some(s) => Value::String(s), None => Value::Null },
                "newQuestion": req_string(r, "new_question"),
                "newAnswerMd": req_string(r, "new_answer_md"),
                "status": req_string(r, "status"),
                "createdBy": req_string(r, "created_by"),
                "createdAt": opt_iso_val(r, "created_at"),
            })
        })
        .collect();

    Ok(Json(json!({
        "item": {
            "id": f.id.to_string(),
            "siteId": uuid_val(f.site_id),
            "siteName": site.as_ref().map(|s| s.name.clone()).unwrap_or_else(|| "全部站点通用".to_string()),
            "siteKey": site.as_ref().map(|s| Value::String(s.site_key.clone())).unwrap_or(Value::Null),
            "slug": f.slug,
            "publicUrl": public_url,
            "question": f.question,
            "summary": f.summary,
            "answerMd": f.answer_md,
            "answerHtml": answer_html,
            "category": f.category,
            "keywords": f.keywords,
            "audience": f.audience,
            "status": f.status,
            "version": f.version,
            "confidence": js_num_value(confidence),
            "knowledgeSourceId": uuid_val(f.knowledge_source_id),
            "storageMdUrl": match &f.storage_md_url { Some(s) => Value::String(s.clone()), None => Value::Null },
            "storageHtmlUrl": match &f.storage_html_url { Some(s) => Value::String(s.clone()), None => Value::Null },
            "questionHitCount": f.question_hit_count,
            "pageViews": f.page_views,
            "helpfulYes": f.helpful_yes,
            "helpfulNo": f.helpful_no,
            "publishedAt": match f.published_at { Some(d) => Value::String(iso_utc(d)), None => Value::Null },
            "updatedAt": iso_utc(f.updated_at),
            "revisions": revisions,
            "linkedConversations": linked_convs,
        }
    })))
}

async fn export_faq(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["read"]).await?;
    let id = parse_uuid_param(&id_raw)?;
    let format = q.get("format").cloned().unwrap_or_else(|| "html".to_string());
    let row = sqlx::query(
        "SELECT slug, question, summary, answer_md FROM faq_documents WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(id)
    .bind(_actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("FAQ not found".into()));
    };
    let slug = req_string(&row, "slug");
    let question = req_string(&row, "question");
    let summary = req_string(&row, "summary");
    let answer_md = req_string(&row, "answer_md");
    let safe_slug: String = slug
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();

    if format == "md" {
        let md = format!(
            "# {question}\n\n{}{answer_md}",
            if summary.is_empty() {
                String::new()
            } else {
                format!("> {summary}\n\n")
            }
        );
        let mut resp = Response::new(Body::from(md));
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/markdown; charset=utf-8"),
        );
        if let Ok(hv) = HeaderValue::from_str(&format!("attachment; filename=\"{safe_slug}.md\"")) {
            resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
        }
        return Ok(resp);
    }
    let Some(html) = render_faq_detail_html(&state, _actor.tenant_id.as_str(), &slug).await else {
        return Err(ApiError::NotFound("FAQ render failed".into()));
    };
    let mut resp = Response::new(Body::from(html));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    if let Ok(hv) = HeaderValue::from_str(&format!("attachment; filename=\"{safe_slug}.html\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
    }
    Ok(resp)
}

async fn create_faq(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let parsed = parse_json_body(&body)?;
    let input = parse_create_faq(&parsed).map_err(flatten_error)?;
    let actor_label = actor_label_or(&actor, "管理员");

    let slug = allocate_unique_slug(&state.db, actor.tenant_id.as_str(), &input.question, input.slug.as_deref(), None).await?;
    let html = render_md_to_html(&input.answer_md);
    let summary = {
        let trimmed_summary = input.summary.trim();
        if !trimmed_summary.is_empty() {
            trimmed_summary.to_string()
        } else {
            js_slice(&strip_md_runs(&input.answer_md).trim().to_string(), 155)
        }
    };
    let published_at = if input.status == "published" {
        Some(Utc::now())
    } else {
        None
    };
    let faq_id: Uuid = sqlx::query_scalar(
        "INSERT INTO faq_documents (
           tenant_id, site_id, slug, question, summary, answer_md, answer_html,
           category, keywords, audience, status, version, confidence, published_at
         ) VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 1, 0.99, $12)
         RETURNING id",
    )
    .bind(actor.tenant_id.as_str())
    .bind(input.site_id)
    .bind(&slug)
    .bind(&input.question)
    .bind(&summary)
    .bind(&input.answer_md)
    .bind(&html)
    .bind(&input.category)
    .bind(&input.keywords)
    .bind(&input.audience)
    .bind(&input.status)
    .bind(published_at)
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;
    let faq_json = fetch_faq_doc(&state.db, faq_id, actor.tenant_id.as_str())
        .await?
        .ok_or_else(|| ApiError::Internal("FAQ not found after insert".into()))?
        .to_json();

    sqlx::query(
        "INSERT INTO faq_revisions (
           tenant_id, faq_id, version, action, trigger_source, change_summary,
           new_question, new_answer_md, status, created_by
         ) VALUES ($1::uuid, $2, 1, 'create', 'manual', '运营手动创建 FAQ 文档', $3, $4, 'applied', $5)",
    )
    .bind(actor.tenant_id.as_str())
    .bind(faq_id)
    .bind(&input.question)
    .bind(&input.answer_md)
    .bind(&actor_label)
    .execute(&state.db)
    .await
    .map_err(db_err)?;

    archive_faq_artifacts(&state, actor.tenant_id.as_str(), faq_id).await;
    let settings = get_settings(&state).await?;
    if input.status == "published" && settings.sync_to_knowledge_base {
        sync_faq_to_knowledge_base(&state, actor.tenant_id.as_str(), faq_id).await?;
    }
    let summary_audit = format!("新增 FAQ 文档「{}」", js_slice(&input.question, 60));
    let faq_id_str = faq_id.to_string();
    audit_log(
        &state,
        &actor,
        "faqs.create",
        "faq_document",
        Some(&faq_id_str),
        &summary_audit,
        None,
    )
    .await;
    Ok(Json(json!({ "item": faq_json })))
}

async fn update_faq(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let parsed = parse_json_body(&body)?;
    let input = parse_update_faq(&parsed).map_err(flatten_error)?;
    let actor_label = actor_label_or(&actor, "管理员");
    let id = parse_uuid_param(&id_raw)?;
    let Some(cur) = fetch_faq_doc(&state.db, id, actor.tenant_id.as_str()).await? else {
        return Err(ApiError::NotFound("FAQ not found".into()));
    };

    let next_question = input.question.unwrap_or_else(|| cur.question.clone());
    let next_answer_md = input.answer_md.unwrap_or_else(|| cur.answer_md.clone());
    let next_summary = input.summary.unwrap_or_else(|| cur.summary.clone());
    let next_category = input.category.unwrap_or_else(|| cur.category.clone());
    let next_keywords = input.keywords.unwrap_or_else(|| cur.keywords.clone());
    let next_audience = input.audience.unwrap_or_else(|| cur.audience.clone());
    let next_status = input.status.unwrap_or_else(|| cur.status.clone());
    let next_site_id = match input.site_id {
        NullableUuidField::Missing => cur.site_id,
        NullableUuidField::Null => None,
        NullableUuidField::Value(u) => Some(u),
    };
    let next_slug = if let Some(pref) = input.slug.as_deref().filter(|s| !s.is_empty()) {
        allocate_unique_slug(&state.db, actor.tenant_id.as_str(), &next_question, Some(pref), Some(id)).await?
    } else {
        cur.slug.clone()
    };
    let content_changed = next_question != cur.question || next_answer_md != cur.answer_md;
    let base_version = if cur.version == 0 { 1 } else { cur.version };
    let next_version = if content_changed {
        base_version + 1
    } else {
        base_version
    };
    let next_html = render_md_to_html(&next_answer_md);

    let updated_id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE faq_documents
         SET site_id = $1, slug = $2, question = $3, summary = $4, answer_md = $5, answer_html = $6,
             category = $7, keywords = $8, audience = $9, status = $10, version = $11,
             published_at = CASE WHEN $10::text = 'published' THEN COALESCE(published_at, NOW()) ELSE published_at END,
             updated_at = NOW()
         WHERE id = $12 AND tenant_id = $13::uuid
         RETURNING id",
    )
    .bind(next_site_id)
    .bind(&next_slug)
    .bind(&next_question)
    .bind(&next_summary)
    .bind(&next_answer_md)
    .bind(&next_html)
    .bind(&next_category)
    .bind(&next_keywords)
    .bind(&next_audience)
    .bind(&next_status)
    .bind(next_version)
    .bind(id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if updated_id.is_none() {
        return Err(ApiError::NotFound("FAQ not found".into()));
    }
    let updated_doc = fetch_faq_doc(&state.db, id, actor.tenant_id.as_str())
        .await?
        .ok_or_else(|| ApiError::NotFound("FAQ not found".into()))?;
    let updated_json = updated_doc.to_json();
    let updated_knowledge_source_id = updated_doc.knowledge_source_id;

    if content_changed {
        let change_summary = input
            .change_summary
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "人工编辑修订 FAQ 内容".to_string());
        sqlx::query(
            "INSERT INTO faq_revisions (
               tenant_id, faq_id, version, action, trigger_source, change_summary,
               prev_question, prev_answer_md, new_question, new_answer_md, status, created_by
             ) VALUES ($1::uuid, $2, $3, 'manual_edit', 'manual', $4, $5, $6, $7, $8, 'applied', $9)",
        )
        .bind(actor.tenant_id.as_str())
        .bind(id)
        .bind(next_version)
        .bind(&change_summary)
        .bind(&cur.question)
        .bind(&cur.answer_md)
        .bind(&next_question)
        .bind(&next_answer_md)
        .bind(&actor_label)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    }

    archive_faq_artifacts(&state, actor.tenant_id.as_str(), id).await;
    let settings = get_settings(&state).await?;
    if next_status == "published" && settings.sync_to_knowledge_base {
        sync_faq_to_knowledge_base(&state, actor.tenant_id.as_str(), id).await?;
    } else if next_status != "published" {
        remove_faq_from_knowledge_base(&state, actor.tenant_id.as_str(), id, updated_knowledge_source_id).await?;
    }
    let summary_audit = format!("更新 FAQ 文档「{}」", js_slice(&next_question, 60));
    audit_log(
        &state,
        &actor,
        "faqs.update",
        "faq_document",
        Some(&id_raw),
        &summary_audit,
        None,
    )
    .await;
    Ok(Json(json!({ "item": updated_json })))
}

async fn delete_faq(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let id = parse_uuid_param(&id_raw)?;
    let existing = sqlx::query(
        "SELECT id, question, knowledge_source_id FROM faq_documents WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(existing) = existing else {
        return Err(ApiError::NotFound("FAQ not found".into()));
    };
    let question = req_string(&existing, "question");
    if let Some(kb_sid) = opt_uuid_row(&existing, "knowledge_source_id") {
        sqlx::query("DELETE FROM knowledge_sources WHERE id = $1")
            .bind(kb_sid)
            .execute(&state.db)
            .await
            .map_err(db_err)?;
    }
    sqlx::query("DELETE FROM faq_documents WHERE id = $1 AND tenant_id = $2::uuid")
        .bind(id)
        .bind(actor.tenant_id.as_str())
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    let summary_audit = format!("删除 FAQ 文档「{}」", js_slice(&question, 60));
    audit_log(
        &state,
        &actor,
        "faqs.delete",
        "faq_document",
        Some(&id_raw),
        &summary_audit,
        None,
    )
    .await;
    Ok(Json(json!({ "deleted": true, "id": id_raw })))
}

async fn publish_faq(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let id = parse_uuid_param(&id_raw)?;
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE faq_documents
         SET status = 'published', published_at = COALESCE(published_at, NOW()), updated_at = NOW()
         WHERE id = $1 AND tenant_id = $2::uuid
         RETURNING id",
    )
    .bind(id)
    .bind(_actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if updated.is_none() {
        return Err(ApiError::NotFound("FAQ not found".into()));
    }
    let row_json = fetch_faq_doc(&state.db, id, _actor.tenant_id.as_str())
        .await?
        .ok_or_else(|| ApiError::NotFound("FAQ not found".into()))?
        .to_json();
    sqlx::query(
        "UPDATE faq_revisions SET status = 'applied'
         WHERE faq_id = $1 AND status = 'pending_approval' AND action = 'create'",
    )
    .bind(id)
    .execute(&state.db)
    .await
    .map_err(db_err)?;
    archive_faq_artifacts(&state, _actor.tenant_id.as_str(), id).await;
    let settings = get_settings(&state).await?;
    if settings.sync_to_knowledge_base {
        sync_faq_to_knowledge_base(&state, _actor.tenant_id.as_str(), id).await?;
    }
    Ok(Json(json!({ "item": row_json })))
}

async fn archive_faq(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id_raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let id = parse_uuid_param(&id_raw)?;
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE faq_documents SET status = 'archived', updated_at = NOW()
         WHERE id = $1 AND tenant_id = $2::uuid
         RETURNING id",
    )
    .bind(id)
    .bind(_actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if updated.is_none() {
        return Err(ApiError::NotFound("FAQ not found".into()));
    }
    let doc = fetch_faq_doc(&state.db, id, _actor.tenant_id.as_str())
        .await?
        .ok_or_else(|| ApiError::NotFound("FAQ not found".into()))?;
    let row_json = doc.to_json();
    remove_faq_from_knowledge_base(&state, _actor.tenant_id.as_str(), id, doc.knowledge_source_id).await?;
    Ok(Json(json!({ "item": row_json })))
}

async fn approve_revision(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id_raw, rev_id_raw)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let faq_id = parse_uuid_param(&id_raw)?;
    let rev_id = parse_uuid_param(&rev_id_raw)?;
    let Some(rev) = fetch_revision(&state.db, rev_id, faq_id, _actor.tenant_id.as_str()).await? else {
        return Err(ApiError::NotFound("Revision not found".into()));
    };
    let Some(faq) = fetch_faq_doc(&state.db, faq_id, _actor.tenant_id.as_str()).await? else {
        return Err(ApiError::NotFound("FAQ not found".into()));
    };
    let diff_meta = if rev.diff_meta_json.is_object() {
        rev.diff_meta_json.clone()
    } else {
        json!({})
    };
    let added_kws = value_string_array(diff_meta.get("addedKeywords"));
    let added_kw_ids = value_string_array(diff_meta.get("addedKeywordIds"));
    let mut merged_kws = faq.keywords.clone();
    for k in added_kws {
        unique_push(&mut merged_kws, k);
    }
    merged_kws.truncate(12);
    let existing_kw_ids: Vec<String> = faq.keyword_ids.iter().map(|u| u.to_string()).collect();
    let mut merged_kw_id_strs = existing_kw_ids.clone();
    for id in added_kw_ids {
        unique_push(&mut merged_kw_id_strs, id);
    }
    let merged_kw_ids: Vec<Uuid> = merged_kw_id_strs
        .iter()
        .map(|s| {
            Uuid::parse_str(s).map_err(|_| ApiError::Internal("invalid input syntax for type uuid".into()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let rev_audience = diff_meta
        .get("audience")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| faq.audience.clone());
    let strictest_audience = if audience_rank(Some(rev_audience.as_str()))
        > audience_rank(Some(faq.audience.as_str()))
    {
        rev_audience
    } else {
        faq.audience.clone()
    };
    let next_summary = if !faq.summary.is_empty() {
        faq.summary.clone()
    } else {
        js_slice(
            strip_md_runs(&rev.new_answer_md).trim(),
            160,
        )
    };

    sqlx::query("UPDATE faq_revisions SET status = 'applied' WHERE id = $1")
        .bind(rev_id)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    let answer_html = render_md_to_html(&rev.new_answer_md);
    let updated_id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE faq_documents
         SET question = $1, summary = $2, answer_md = $3, answer_html = $4,
             keywords = $5, keyword_ids = $6, audience = $7, version = GREATEST(version, $8),
             status = 'published', published_at = COALESCE(published_at, NOW()), updated_at = NOW()
         WHERE id = $9
         RETURNING id",
    )
    .bind(&rev.new_question)
    .bind(&next_summary)
    .bind(&rev.new_answer_md)
    .bind(&answer_html)
    .bind(&merged_kws)
    .bind(&merged_kw_ids)
    .bind(&strictest_audience)
    .bind(rev.version)
    .bind(faq_id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if updated_id.is_none() {
        return Err(ApiError::NotFound("FAQ not found".into()));
    }
    let updated_doc = fetch_faq_doc(&state.db, faq_id, _actor.tenant_id.as_str())
        .await?
        .ok_or_else(|| ApiError::NotFound("FAQ not found".into()))?;
    let updated_json = updated_doc.to_json();
    let settings = get_settings(&state).await?;
    archive_faq_artifacts(&state, _actor.tenant_id.as_str(), faq_id).await;
    if settings.sync_to_knowledge_base {
        sync_faq_to_knowledge_base(&state, _actor.tenant_id.as_str(), faq_id).await?;
    }
    Ok(Json(json!({ "item": updated_json })))
}

async fn reject_revision(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id_raw, rev_id_raw)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let faq_id = parse_uuid_param(&id_raw)?;
    let rev_id = parse_uuid_param(&rev_id_raw)?;
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE faq_revisions SET status = 'rejected'
         WHERE id = $1 AND faq_id = $2 AND tenant_id = $3::uuid
         RETURNING id",
    )
    .bind(rev_id)
    .bind(faq_id)
    .bind(_actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if updated.is_none() {
        return Err(ApiError::NotFound("Revision not found".into()));
    }
    let rev = fetch_revision(&state.db, rev_id, faq_id, _actor.tenant_id.as_str())
        .await?
        .ok_or_else(|| ApiError::NotFound("Revision not found".into()))?;
    if rev.action == "create" {
        sqlx::query(
            "UPDATE faq_documents SET status = 'draft', updated_at = NOW()
             WHERE id = $1 AND tenant_id = $2::uuid AND status = 'pending_review'",
        )
        .bind(faq_id)
        .bind(_actor.tenant_id.as_str())
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    }
    Ok(Json(json!({ "item": rev.to_json() })))
}

async fn rollback_revision(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id_raw, rev_id_raw)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let faq_id = parse_uuid_param(&id_raw)?;
    let rev_id = parse_uuid_param(&rev_id_raw)?;
    let actor_label = actor_label_or(&actor, "管理员");
    let Some(rev) = fetch_revision(&state.db, rev_id, faq_id, actor.tenant_id.as_str()).await? else {
        return Err(ApiError::NotFound("Revision not found".into()));
    };
    let Some(faq) = fetch_faq_doc(&state.db, faq_id, actor.tenant_id.as_str()).await? else {
        return Err(ApiError::NotFound("FAQ not found".into()));
    };
    let base_version = if faq.version == 0 { 1 } else { faq.version };
    let next_version = base_version + 1;
    let change_summary = format!("回滚至版本 v{}", rev.version);
    sqlx::query(
        "INSERT INTO faq_revisions (
           tenant_id, faq_id, version, action, trigger_source, change_summary,
           prev_question, prev_answer_md, new_question, new_answer_md, status, created_by
         ) VALUES ($1::uuid, $2, $3, 'rollback', 'manual', $4, $5, $6, $7, $8, 'applied', $9)",
    )
    .bind(actor.tenant_id.as_str())
    .bind(faq_id)
    .bind(next_version)
    .bind(&change_summary)
    .bind(&faq.question)
    .bind(&faq.answer_md)
    .bind(&rev.new_question)
    .bind(&rev.new_answer_md)
    .bind(&actor_label)
    .execute(&state.db)
    .await
    .map_err(db_err)?;
    let answer_html = render_md_to_html(&rev.new_answer_md);
    let updated_id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE faq_documents
         SET question = $1, answer_md = $2, answer_html = $3, version = $4, updated_at = NOW()
         WHERE id = $5
         RETURNING id",
    )
    .bind(&rev.new_question)
    .bind(&rev.new_answer_md)
    .bind(&answer_html)
    .bind(next_version)
    .bind(faq_id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if updated_id.is_none() {
        return Err(ApiError::NotFound("FAQ not found".into()));
    }
    let updated_doc = fetch_faq_doc(&state.db, faq_id, actor.tenant_id.as_str())
        .await?
        .ok_or_else(|| ApiError::NotFound("FAQ not found".into()))?;
    let updated_json = updated_doc.to_json();
    let updated_status = updated_doc.status.clone();
    let settings = get_settings(&state).await?;
    archive_faq_artifacts(&state, actor.tenant_id.as_str(), faq_id).await;
    if updated_status == "published" && settings.sync_to_knowledge_base {
        sync_faq_to_knowledge_base(&state, actor.tenant_id.as_str(), faq_id).await?;
    }
    Ok(Json(json!({ "item": updated_json })))
}

async fn generate_from_conversation(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(conversation_id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &_actor.tenant_id).await?;
    let parsed = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice::<Value>(&body)
            .map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))?
    };
    let force = !matches!(parsed.get("force"), Some(Value::Bool(false)));
    let out = analyze_conversation(&state, _actor.tenant_id.as_str(), &conversation_id, "manual_conversation", force).await?;
    Ok(Json(out))
}

async fn generate_from_question(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &_actor.tenant_id).await?;
    let parsed = parse_json_body(&body)?;
    let input = parse_direct_question(&parsed).map_err(flatten_error)?;
    let out = analyze_direct_question(&state, _actor.tenant_id.as_str(), input).await?;
    Ok(Json(out))
}

async fn generate_from_keyword(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(keyword_id_raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    crate::billing::assert_ai_features_available(&state.db, &_actor.tenant_id).await?;
    let keyword_id = parse_uuid_param(&keyword_id_raw)?;
    let out = analyze_keyword_gap(&state, _actor.tenant_id.as_str(), keyword_id).await?;
    Ok(Json(out))
}

async fn generate_batch(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let _actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let parsed = parse_json_body(&body)?;
    let value = match parsed {
        Value::Null => json!({}),
        Value::Bool(false) => json!({}),
        Value::String(ref s) if s.is_empty() => json!({}),
        Value::Number(ref n) if n.as_f64() == Some(0.0) => json!({}),
        other => other,
    };
    let input = parse_batch_scan(&value).map_err(flatten_error)?;
    let out = batch_scan_conversations(&state, _actor.tenant_id.as_str(), input.limit as i64, input.force, input.site_id).await?;
    Ok(Json(out))
}

// Silence unused import warnings for IntoResponse helper usage retained for parity.
#[allow(dead_code)]
fn _unused_into_response<T: IntoResponse>(t: T) -> Response {
    t.into_response()
}
