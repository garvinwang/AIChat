//! Remaining WidgetController routes (bootstrap / ping / chat / feedback) and
//! SiteAssetsController.uploadBrandAsset.

use crate::auth::state_crypto;
use crate::audit::{self, AuditActor};
use crate::chat_page_config::{normalize_platform_chat_settings, normalize_site_chat_page_config};
use crate::error::ApiError;
use crate::site_origin::{check_origin_allowed, RequestInfo};
use crate::state::AppState;
use crate::tenant::platform_tenant_id;
use crate::util::{js_encode_uri_component, js_or, js_slice, js_string, js_truthy};
use crate::validation::{parse_object, string_field, type_name, ZodErrors};
use crate::widget::{prepare_chat_session, ChatInput, SessionInput};
use crate::widget_stream::persist_ai_result;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Multipart, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use sqlx::Row;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/widget/bootstrap", get(bootstrap))
        .route("/api/v1/widget/ping", post(ping))
        .route("/api/v1/widget/chat", post(chat))
        .route("/api/v1/widget/feedback", post(feedback))
        .route("/api/v1/sites/{id}/assets/upload", post(upload_brand_asset))
}

struct MiscSite {
    id: Uuid,
    tenant_id: String,
    service_status: String,
    site_key: String,
    name: String,
    status: String,
    allowed_domains: Vec<String>,
    theme_json: Value,
    proactive_rules_json: Option<Value>,
    chat_mode: String,
    marketing_config: crate::marketing_defaults::MarketingConfig,
    chat_page_config: Value,
    platform: Value,
    extra_allowed_hosts: Vec<String>,
}

async fn load_misc_site(state: &AppState, site_key: &str) -> Result<MiscSite, ApiError> {
    let row = sqlx::query(
        "SELECT s.id, s.tenant_id, s.site_key, s.name, s.status, s.service_status, s.allowed_domains, s.theme_json,
                s.proactive_rules_json, s.chat_mode, s.marketing_config_json,
                s.chat_page_config_json,
                COALESCE((SELECT array_agg(d.domain) FROM site_faq_domains d WHERE d.site_id = s.id), '{}'::text[]) AS bound_faq,
                COALESCE((SELECT array_agg(cd.domain) FROM site_chat_domains cd WHERE cd.site_id = s.id), '{}'::text[]) AS bound_chat
         FROM sites s
         WHERE s.site_key = $1",
    )
    .bind(site_key)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Site not found".into()));
    };
    let id: Uuid = row.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
    let name: String = row.try_get("name").unwrap_or_default();
    let allowed_domains: Vec<String> = row.try_get("allowed_domains").unwrap_or_default();
    let theme_json: Value = row
        .try_get::<Option<Value>, _>("theme_json")
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    let chat_mode_raw: Option<String> = row.try_get("chat_mode").ok();
    let chat_mode = crate::marketing_defaults::normalize_chat_mode(
        chat_mode_raw
            .as_deref()
            .map(|s| Value::String(s.to_string()))
            .as_ref(),
    )
    .to_string();
    let marketing_json: Option<Value> = row.try_get("marketing_config_json").ok().flatten();
    let marketing_config =
        crate::marketing_defaults::normalize_marketing_config(marketing_json.as_ref(), &name, &chat_mode);
    let welcome = {
        let theme_obj = theme_json.as_object();
        let fallback = format!(
            "您好！我是{}（{}），请问有什么可以帮您？",
            marketing_config.persona_name, marketing_config.persona_title
        );
        theme_obj
            .map(|o| js_or(o.get("welcome"), &fallback))
            .unwrap_or(fallback)
    };
    let cfg_json: Option<Value> = row.try_get("chat_page_config_json").ok().flatten();
    let chat_page_config =
        normalize_site_chat_page_config(cfg_json.as_ref(), &name, &chat_mode, &marketing_config, &welcome);

    let tenant_policy: Option<Value> =
        sqlx::query_scalar("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
            .bind(platform_tenant_id())
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    let platform = normalize_platform_chat_settings(tenant_policy.as_ref());

    let bound_faq: Vec<String> = row
        .try_get::<Option<Vec<String>>, _>("bound_faq")
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let bound_chat: Vec<String> = row
        .try_get::<Option<Vec<String>>, _>("bound_chat")
        .ok()
        .flatten()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let mut extra_allowed_hosts = bound_faq;
    extra_allowed_hosts.extend(bound_chat);
    if let Some(base) = platform.get("publicBaseUrl").and_then(|v| v.as_str()) {
        if !base.is_empty() {
            if let Ok(parsed) = url::Url::parse(base) {
                if let Some(host) = parsed.host_str() {
                    let host = match parsed.port() {
                        Some(p) => format!("{}:{p}", host.to_lowercase()),
                        None => host.to_lowercase(),
                    };
                    extra_allowed_hosts.push(host);
                }
            }
        }
    }

    Ok(MiscSite {
        id,
        tenant_id: row
            .try_get::<Uuid, _>("tenant_id")
            .map(|u| u.to_string())
            .unwrap_or_default(),
        service_status: row
            .try_get::<Option<String>, _>("service_status")
            .ok()
            .flatten()
            .unwrap_or_else(|| "ok".to_string()),
        site_key: row.try_get("site_key").unwrap_or_default(),
        name,
        status: row
            .try_get::<Option<String>, _>("status")
            .ok()
            .flatten()
            .unwrap_or_default(),
        allowed_domains,
        theme_json,
        proactive_rules_json: row.try_get("proactive_rules_json").ok().flatten(),
        chat_mode,
        marketing_config,
        chat_page_config,
        platform,
        extra_allowed_hosts,
    })
}

fn origin_check(
    site: &MiscSite,
    headers: &HeaderMap,
    peer: &SocketAddr,
) -> Result<crate::site_origin::OriginCheck, ApiError> {
    let req_info = RequestInfo::from_headers(headers, Some(peer.ip().to_string()));
    let check = check_origin_allowed(&req_info, &site.allowed_domains, &site.extra_allowed_hosts);
    if !check.allowed {
        let code = check.reason.clone().unwrap_or_else(|| "ORIGIN_NOT_ALLOWED".into());
        let host = if check.origin_host.is_empty() {
            "unknown".to_string()
        } else {
            check.origin_host.clone()
        };
        return Err(ApiError::Coded {
            status: StatusCode::FORBIDDEN,
            code,
            message: format!(
                "当前来源域名 ({}) 未在站点「{}」的允许嵌入白名单中，请在管理后台「站点接入 → 白标与域名」中添加该域名",
                host, site.name
            ),
        });
    }
    Ok(check)
}

fn record_widget_seen(
    state: &AppState,
    site_id: &str,
    origin_url: Option<String>,
    page_url: Option<String>,
    sdk_version: Option<String>,
    increment_boot: bool,
) {
    let clean_origin = origin_url
        .filter(|s| !s.is_empty())
        .map(|s| js_slice(&s, 255));
    let clean_page = page_url
        .filter(|s| !s.is_empty())
        .map(|s| js_slice(&s, 1000));
    let clean_sdk = sdk_version
        .filter(|s| !s.is_empty())
        .map(|s| js_slice(&s, 32));
    let pool = state.db.clone();
    let site_id = site_id.to_string();
    tokio::spawn(async move {
        let _ = sqlx::query(
            "UPDATE sites
             SET widget_last_seen_at = NOW(),
                 widget_last_origin = COALESCE($2, widget_last_origin),
                 widget_last_page_url = COALESCE($3, widget_last_page_url),
                 widget_sdk_version = COALESCE($4, widget_sdk_version),
                 widget_boot_count = widget_boot_count + $5
             WHERE id = $1::uuid",
        )
        .bind(&site_id)
        .bind(&clean_origin)
        .bind(&clean_page)
        .bind(&clean_sdk)
        .bind(if increment_boot { 1i32 } else { 0i32 })
        .execute(&pool)
        .await;
    });
}

fn header_first(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn extract_request_origin(headers: &HeaderMap) -> String {
    let proto_raw = header_first(headers, "x-forwarded-proto");
    let proto = if proto_raw == "https" { "https" } else { "http" };
    let mut host = header_first(headers, "x-forwarded-host");
    if host.is_empty() {
        host = header_first(headers, "host");
    }
    if host.is_empty() {
        host = "127.0.0.1:8788".to_string();
    }
    format!("{proto}://{host}")
}

fn has_admin_backstage_auth(headers: &HeaderMap) -> bool {
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if auth.trim().len() > 10 {
            return true;
        }
    }
    if let Some(cookie) = headers.get("cookie").and_then(|v| v.to_str().ok()) {
        let lower = cookie.to_lowercase();
        for key in ["smart_token=", "smart_session="] {
            if let Some(idx) = lower.find(key) {
                if idx == 0 || lower.as_bytes()[idx - 1] == b';' {
                    return true;
                }
            }
        }
    }
    false
}

async fn resolve_standalone_target_url(
    state: &AppState,
    site: &MiscSite,
    fallback_origin: &str,
) -> Result<String, ApiError> {
    let cfg = &site.chat_page_config;
    let mode = cfg.get("domainMode").and_then(|v| v.as_str()).unwrap_or("");
    if mode == "custom_url" {
        if let Some(u) = cfg.get("customUrl").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            return Ok(u.to_string());
        }
    }
    if mode == "custom_domain" {
        let row = sqlx::query(
            "SELECT protocol, domain FROM site_chat_domains
             WHERE tenant_id = $1::uuid AND site_id = $2
             ORDER BY is_primary DESC, created_at ASC LIMIT 1",
        )
        .bind(site.tenant_id.as_str())
        .bind(site.id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        if let Some(r) = row {
            let protocol = if r.try_get::<Option<String>, _>("protocol").ok().flatten().as_deref()
                == Some("http")
            {
                "http"
            } else {
                "https"
            };
            let domain: String = r.try_get("domain").unwrap_or_default();
            return Ok(format!("{protocol}://{domain}/"));
        }
    }
    let base = site
        .platform
        .get("publicBaseUrl")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_origin)
        .trim_end_matches('/')
        .to_string();
    Ok(format!(
        "{base}/chat/{}",
        js_encode_uri_component(&site.site_key)
    ))
}

fn flatten_error(errs: ZodErrors) -> ApiError {
    ApiError::Raw {
        status: StatusCode::BAD_REQUEST,
        body: errs.flatten(),
    }
}

// ---- schema helpers ----

fn uuid_opt_field(
    obj: &Map<String, Value>,
    field: &str,
    required: bool,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => {
            if required {
                errs.add_field(field, "Required");
            }
            None
        }
        Some(Value::String(s)) => {
            if Uuid::parse_str(s).is_ok() {
                Some(s.clone())
            } else {
                errs.add_field(field, "Invalid uuid");
                None
            }
        }
        Some(other) => {
            errs.add_field(field, format!("Expected string, received {}", type_name(other)));
            None
        }
    }
}

fn bool_required_field(
    obj: &Map<String, Value>,
    field: &str,
    errs: &mut ZodErrors,
) -> Option<bool> {
    match obj.get(field) {
        None => {
            errs.add_field(field, "Required");
            None
        }
        Some(Value::Bool(b)) => Some(*b),
        Some(other) => {
            errs.add_field(field, format!("Expected boolean, received {}", type_name(other)));
            None
        }
    }
}

fn optional_enum_field(
    obj: &Map<String, Value>,
    field: &str,
    allowed: &[&str],
    errs: &mut ZodErrors,
) -> Option<String> {
    let Some(v) = obj.get(field) else {
        return None;
    };
    let Value::String(s) = v else {
        errs.add_field(field, format!("Expected string, received {}", type_name(v)));
        return None;
    };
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

fn string_opt_field_raw(obj: &Map<String, Value>, field: &str, errs: &mut ZodErrors) -> Option<String> {
    match obj.get(field) {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(other) => {
            errs.add_field(field, format!("Expected string, received {}", type_name(other)));
            None
        }
    }
}

struct PingInput {
    site_key: String,
    page_url: Option<String>,
    sdk_version: Option<String>,
}

fn parse_ping(value: &Value) -> Result<PingInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(value, &mut errs) else {
        return Err(errs);
    };
    let site_key = string_field(obj, "siteKey", true, false, Some((1, None)), None, &mut errs);
    let page_url = string_field(obj, "pageUrl", false, false, None, Some((1000, None)), &mut errs);
    let sdk_version = string_field(obj, "sdkVersion", false, false, None, Some((32, None)), &mut errs);
    if errs.ok() {
        Ok(PingInput {
            site_key: site_key.unwrap_or_default(),
            page_url,
            sdk_version,
        })
    } else {
        Err(errs)
    }
}

struct FeedbackInput {
    site_key: String,
    conversation_id: String,
    helpful: bool,
}

fn parse_feedback(value: &Value) -> Result<FeedbackInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(value, &mut errs) else {
        return Err(errs);
    };
    let site_key = string_field(obj, "siteKey", true, false, Some((1, None)), None, &mut errs);
    let conversation_id = uuid_opt_field(obj, "conversationId", true, &mut errs);
    let _ = uuid_opt_field(obj, "messageId", false, &mut errs);
    let helpful = bool_required_field(obj, "helpful", &mut errs);
    if errs.ok() {
        Ok(FeedbackInput {
            site_key: site_key.unwrap_or_default(),
            conversation_id: conversation_id.unwrap_or_default(),
            helpful: helpful.unwrap_or(false),
        })
    } else {
        Err(errs)
    }
}

struct ChatParsed {
    site_key: String,
    message: String,
    conversation_id: Option<String>,
    visitor_uid: Option<String>,
    visitor_name: String,
    visitor_email: String,
    external_user_id: Option<String>,
    hmac: Option<String>,
    timestamp: Option<f64>,
    handoff_auth_token: Option<String>,
    current_url: Option<String>,
    entry_channel: Option<String>,
}

fn parse_widget_chat(value: &Value) -> Result<ChatParsed, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(value, &mut errs) else {
        return Err(errs);
    };
    let site_key = string_field(obj, "siteKey", true, false, Some((1, None)), None, &mut errs);
    let message = string_field(
        obj,
        "message",
        true,
        false,
        Some((1, None)),
        Some((3000, None)),
        &mut errs,
    );
    let conversation_id = uuid_opt_field(obj, "conversationId", false, &mut errs);
    let visitor_uid = string_field(
        obj,
        "visitorUid",
        false,
        false,
        Some((4, None)),
        Some((120, None)),
        &mut errs,
    );
    let visitor_name_raw = string_field(obj, "visitorName", false, false, None, Some((80, None)), &mut errs);
    let visitor_email_raw =
        string_field(obj, "visitorEmail", false, false, None, Some((120, None)), &mut errs);
    let external_user_id = string_opt_field_raw(obj, "externalUserId", &mut errs);
    let hmac = string_opt_field_raw(obj, "hmac", &mut errs);
    let timestamp = match obj.get("timestamp") {
        None => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(other) => {
            errs.add_field("timestamp", format!("Expected number, received {}", type_name(other)));
            None
        }
    };
    let handoff_auth_token = string_field(
        obj,
        "handoffAuthToken",
        false,
        false,
        None,
        Some((160, None)),
        &mut errs,
    );
    let current_url = string_field(obj, "currentUrl", false, false, None, Some((1000, None)), &mut errs);
    let entry_channel = optional_enum_field(
        obj,
        "entryChannel",
        &[
            "widget_embedded",
            "widget_redirect",
            "widget_popout",
            "standalone_direct",
            "faq_portal",
        ],
        &mut errs,
    );
    if errs.ok() {
        Ok(ChatParsed {
            site_key: site_key.unwrap_or_default(),
            message: message.unwrap_or_default(),
            conversation_id,
            visitor_uid,
            visitor_name: visitor_name_raw.unwrap_or_else(|| "网页访客".into()),
            visitor_email: visitor_email_raw.unwrap_or_else(|| "guest@visitor.local".into()),
            external_user_id,
            hmac,
            timestamp,
            handoff_auth_token,
            current_url,
            entry_channel,
        })
    } else {
        Err(errs)
    }
}

// ---- handlers ----

/// GET /api/v1/widget/bootstrap
pub async fn bootstrap(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let site_key = q.get("siteKey").cloned().unwrap_or_default();
    if site_key.is_empty() {
        return Err(ApiError::BadRequest("siteKey is required".into()));
    }
    let site = load_misc_site(&state, &site_key).await?;
    let check = origin_check(&site, &headers, &peer)?;
    let status = if site.status.is_empty() { "active".to_string() } else { site.status.clone() };
    if status == "paused" {
        return Ok(Json(json!({
            "siteId": site.id.to_string(),
            "siteKey": site.site_key,
            "name": site.name,
            "status": "paused",
            "disabledReason": "SITE_PAUSED",
        })));
    }
    let probe = q.get("probe").map(|s| s.as_str()).unwrap_or("");
    let sdk_version = q.get("sdkVersion").cloned();
    let is_dry_probe = probe == "1"
        || probe == "true"
        || sdk_version.as_deref() == Some("console-probe");
    if !is_dry_probe {
        let referer = headers
            .get("referer")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let effective_page = q
            .get("pageUrl")
            .filter(|s| !s.is_empty())
            .cloned()
            .or(referer);
        record_widget_seen(
            &state,
            &site.id.to_string(),
            check.origin_url.clone(),
            effective_page,
            sdk_version.clone(),
            true,
        );
    }
    let standalone_target_url =
        resolve_standalone_target_url(&state, &site, &extract_request_origin(&headers)).await?;

    let theme = site.theme_json.as_object().cloned().unwrap_or_default();
    let theme_color = if js_truthy(theme.get("themeColor")) {
        js_string(theme.get("themeColor"))
    } else {
        "#0F62FE".to_string()
    };
    let position = if js_truthy(theme.get("position")) {
        js_string(theme.get("position"))
    } else {
        "right".to_string()
    };
    let brand_title = if js_truthy(theme.get("brandTitle")) {
        js_string(theme.get("brandTitle"))
    } else {
        format!("{} AI 顾问", site.name)
    };
    let welcome = if js_truthy(theme.get("welcome")) {
        js_string(theme.get("welcome"))
    } else {
        format!(
            "您好！我是{}（{}），请问有什么可以帮您？",
            site.marketing_config.persona_name, site.marketing_config.persona_title
        )
    };
    let quick_prompts = match theme.get("quickPrompts") {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => json!([]),
    };
    let spa_tracking = !matches!(theme.get("spaTracking"), Some(Value::Bool(false)));
    let hmac_enabled = js_truthy(theme.get("hmacEnabled"));
    let routes = match theme.get("routes") {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => json!([{ "path": "/", "title": site.name }]),
    };
    let proactive_rules = match &site.proactive_rules_json {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => json!([]),
    };
    let cfg = &site.chat_page_config;
    let enabled = cfg.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    let launch_mode = if enabled {
        cfg.get("launchMode").and_then(|v| v.as_str()).unwrap_or("embedded").to_string()
    } else {
        "embedded".to_string()
    };
    let platform_settings = crate::billing::platform_settings(&state.db).await;
    let service_status = crate::billing::evaluate_service_status(&state.db, &site.tenant_id).await;
    let ai_enabled = service_status == "ok";
    let notice_text = if !ai_enabled {
        if service_status == "suspended" {
            crate::billing::setting_str(
                &platform_settings,
                "suspendedNoticeTextPlatform",
                "在线客服暂时停服，请通过官方热线联系我们。",
            )
            .to_string()
        } else {
            crate::billing::setting_str(
                &platform_settings,
                "suspendedNoticeText",
                "智能客服暂时停服，您可以留下联系方式，我们会尽快与您联系。",
            )
            .to_string()
        }
    } else {
        String::new()
    };
    let lead_capture_enabled = crate::billing::setting_bool(
        &platform_settings,
        "leadCaptureWhenSuspended",
        true,
    );
    Ok(Json(json!({
        "siteId": site.id.to_string(),
        "siteKey": site.site_key,
        "name": site.name,
        "status": status,
        "serviceStatus": service_status,
        "aiEnabled": ai_enabled,
        "noticeText": notice_text,
        "leadCaptureEnabled": lead_capture_enabled,
        "themeColor": theme_color,
        "position": position,
        "brandTitle": brand_title,
        "welcome": welcome,
        "quickPrompts": quick_prompts,
        "spaTracking": spa_tracking,
        "hmacEnabled": hmac_enabled,
        "routes": routes,
        "proactiveRules": proactive_rules,
        "chatMode": site.chat_mode,
        "marketingConfig": site.marketing_config,
        "chatPage": {
            "enabled": enabled,
            "launchMode": launch_mode,
            "openTarget": cfg.get("openTarget").cloned().unwrap_or(json!("new_tab")),
            "mobileLaunchMode": cfg.get("mobileLaunchMode").cloned().unwrap_or(json!("fullscreen_layer")),
            "showPopoutButtonInWidget": enabled && cfg.get("showPopoutButtonInWidget").and_then(|v| v.as_bool()).unwrap_or(false),
            "targetUrl": standalone_target_url,
        }
    })))
}

/// POST /api/v1/widget/ping
pub async fn ping(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let value: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let input = parse_ping(&value).map_err(flatten_error)?;
    let site = load_misc_site(&state, &input.site_key).await?;
    let check = origin_check(&site, &headers, &peer)?;
    let status = if site.status.is_empty() { "active".to_string() } else { site.status.clone() };
    if status == "paused" {
        return Ok(Json(json!({ "ok": true, "status": "paused" })));
    }
    let service_status = crate::billing::evaluate_service_status(&state.db, &site.tenant_id).await;
    let ip = crate::auth::client_ip(&headers, &peer);
    let Some(mut redis) = state.redis.clone() else {
        return Err(ApiError::Internal("Redis connection unavailable".into()));
    };
    let rl = crate::widget::check_rate_limit(
        &mut redis,
        &format!("ping:{}:{}", site.id, ip),
        60,
        60,
    )
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !rl.allowed {
        return Ok(Json(json!({ "ok": true, "throttled": true })));
    }
    let referer = headers
        .get("referer")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let page_url = input.page_url.filter(|s| !s.is_empty()).or(referer);
    record_widget_seen(
        &state,
        &site.id.to_string(),
        check.origin_url.clone(),
        page_url,
        input.sdk_version,
        false,
    );
    Ok(Json(json!({ "serviceStatus": service_status, "ok": true, "status": status })))
}

/// POST /api/v1/widget/chat
pub async fn chat(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let value: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let p = parse_widget_chat(&value).map_err(flatten_error)?;
    let raw = SessionInput {
        site_key: p.site_key.clone(),
        message: p.message.clone(),
        conversation_id: p.conversation_id.clone(),
        visitor_uid: p.visitor_uid.clone(),
        visitor_name: Some(p.visitor_name.clone()),
        visitor_email: Some(p.visitor_email.clone()),
        external_user_id: p.external_user_id.clone(),
        hmac: p.hmac.clone(),
        timestamp: p.timestamp.map(|n| json!(n)),
        handoff_auth_token: p.handoff_auth_token.clone(),
        current_url: p.current_url.clone(),
        entry_channel: p.entry_channel.clone(),
    };
    let input = ChatInput {
        conversation_id: p
            .conversation_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s).ok()),
        visitor_name: p.visitor_name.clone(),
        visitor_email: p.visitor_email.clone(),
        timestamp_num: p.timestamp,
        raw,
    };
    let req_info = RequestInfo::from_headers(&headers, Some(peer.ip().to_string()));
    let crypto = state_crypto(&state);
    let Some(mut redis) = state.redis.clone() else {
        return Err(ApiError::Internal("Redis connection unavailable".into()));
    };
    let session = prepare_chat_session(
        &state.db,
        &mut redis,
        &crypto,
        &input,
        &req_info,
        &state.ai,
        false,
    )
    .await?;

    if session.conv_status == "human_active" {
        let _ = sqlx::query("UPDATE conversations SET updated_at = NOW() WHERE id = $1::uuid")
            .bind(&session.conversation_id)
            .execute(&state.db)
            .await;
        crate::realtime::emit_conversation_updated(
            &session.conversation_id,
            session.tenant_id.as_str(),
            json!({ "event": "visitor_message" }),
        );
        let reply = format!(
            "您的补充消息已同步给正在跟进您的{}，请稍候片刻。",
            session.marketing_config.persona_title
        );
        return Ok(Json(json!({
            "conversationId": session.conversation_id,
            "syncToken": session.sync_token,
            "status": "human_active",
            "reply": reply,
            "citations": [],
            "toolCalls": [],
            "confidence": 1,
            "handoff": false,
            "followups": [],
            "showLeadCard": false,
            "leadCaptured": session.lead_captured,
        })));
    }

    let mut payload = json!({
        "tenantId": session.tenant_id,
        "siteId": session.site_id,
        "siteName": session.site_name,
        "conversationId": session.conversation_id,
        "message": p.message,
        "hmacVerified": session.hmac_verified,
        "history": session.history,
        "procedures": session.procedures,
        "policy": session.policy,
        "chatMode": session.chat_mode,
        "marketingConfig": session.marketing_config,
        "promptProfile": session.prompt_profile,
        "leadCaptured": session.lead_captured_before_turn,
        "detectedLeadNow": session.detected_now,
        "turnCount": session.turn_count,
    });
    if let Some(u) = p.current_url.as_deref().filter(|s| !s.is_empty()) {
        payload["currentUrl"] = json!(u);
    }
    let req = crate::ai_chat::ChatRequest::from_value(&payload)
        .map_err(|e| ApiError::Internal(e))?;
    let ai_result = crate::ai_chat::respond_chat(&state.ai, &state.db, &req).await;
    let engine_mode = ai_result
        .get("engineMode")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let billable = engine_mode.starts_with("llm(");
    let persisted = persist_ai_result(
        &state.db,
        &session.tenant_id,
        session.period_id.as_deref(),
        &session.conversation_id,
        &ai_result,
        session.lead_captured,
        session.turn_count,
        billable,
        session.is_sandbox,
    )
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let is_admin = has_admin_backstage_auth(&headers);
    let mut out = Map::new();
    out.insert("conversationId".into(), json!(session.conversation_id));
    out.insert("syncToken".into(), json!(session.sync_token));
    out.insert("messageId".into(), json!(persisted.message_id));
    out.insert("status".into(), json!(persisted.next_status));
    out.insert(
        "reply".into(),
        ai_result.get("reply").cloned().unwrap_or_else(|| json!("")),
    );
    out.insert(
        "confidence".into(),
        ai_result.get("confidence").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "sentiment".into(),
        ai_result.get("sentiment").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "handoff".into(),
        ai_result.get("handoff").cloned().unwrap_or(Value::Null),
    );
    if is_admin {
        if let Some(v) = ai_result.get("handoffReason") {
            out.insert("handoffReason".into(), v.clone());
        }
    } else {
        out.insert("handoffReason".into(), Value::Null);
    }
    let citations = ai_result
        .get("citations")
        .filter(|v| js_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!([]));
    out.insert("citations".into(), citations);
    let tool_calls = if is_admin {
        ai_result
            .get("toolCalls")
            .filter(|v| js_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!([]))
    } else {
        json!([])
    };
    out.insert("toolCalls".into(), tool_calls);
    if is_admin {
        if let Some(v) = ai_result.get("engineMode") {
            out.insert("engineMode".into(), v.clone());
        }
    }
    let followups = ai_result
        .get("followups")
        .filter(|v| js_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!([]));
    out.insert("followups".into(), followups);
    out.insert(
        "showLeadCard".into(),
        json!(js_truthy(ai_result.get("showLeadCard")) && !persisted.final_lead_captured),
    );
    out.insert("leadCaptured".into(), json!(persisted.final_lead_captured));
    let detected = if js_truthy(ai_result.get("detectedLead")) {
        ai_result.get("detectedLead").cloned().unwrap_or(Value::Null)
    } else if let Some(d) = &session.detected_now {
        serde_json::to_value(d).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    out.insert("detectedLead".into(), detected);
    let persona_name = if js_truthy(ai_result.get("personaName")) {
        js_string(ai_result.get("personaName"))
    } else {
        session.marketing_config.persona_name.clone()
    };
    let persona_title = if js_truthy(ai_result.get("personaTitle")) {
        js_string(ai_result.get("personaTitle"))
    } else {
        session.marketing_config.persona_title.clone()
    };
    out.insert("personaName".into(), json!(persona_name));
    out.insert("personaTitle".into(), json!(persona_title));
    if is_admin {
        let prompt_id = if js_truthy(ai_result.get("promptId")) {
            ai_result.get("promptId").cloned().unwrap_or(Value::Null)
        } else {
            session
                .prompt_profile
                .as_ref()
                .map(|p| json!(p.id))
                .unwrap_or(Value::Null)
        };
        let prompt_name = if js_truthy(ai_result.get("promptName")) {
            ai_result.get("promptName").cloned().unwrap_or(Value::Null)
        } else {
            session
                .prompt_profile
                .as_ref()
                .map(|p| json!(p.name))
                .unwrap_or(Value::Null)
        };
        let prompt_version = if js_truthy(ai_result.get("promptVersion")) {
            ai_result.get("promptVersion").cloned().unwrap_or(Value::Null)
        } else {
            session
                .prompt_profile
                .as_ref()
                .map(|p| json!(p.version))
                .unwrap_or(Value::Null)
        };
        let kb_hit_count = match ai_result.get("kbHitCount") {
            None | Some(Value::Null) => json!(0),
            Some(v) => v.clone(),
        };
        out.insert("promptId".into(), prompt_id);
        out.insert("promptName".into(), prompt_name);
        out.insert("promptVersion".into(), prompt_version);
        out.insert("kbHitCount".into(), kb_hit_count);
    }
    out.insert("rateLimitRemaining".into(), json!(session.rl.remaining));
    Ok(Json(Value::Object(out)))
}

/// POST /api/v1/widget/feedback
pub async fn feedback(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let value: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let input = parse_feedback(&value).map_err(flatten_error)?;
    let site = load_misc_site(&state, &input.site_key).await?;
    origin_check(&site, &headers, &peer)?;
    if site.status == "paused" {
        return Err(ApiError::Coded {
            status: StatusCode::FORBIDDEN,
            code: "SITE_PAUSED".into(),
            message: "该站点在线客服当前已暂停服务".into(),
        });
    }
    let ip = crate::auth::client_ip(&headers, &peer);
    let Some(mut redis) = state.redis.clone() else {
        return Err(ApiError::Internal("Redis connection unavailable".into()));
    };
    let rl = crate::widget::check_rate_limit(
        &mut redis,
        &format!("fb:{}:{}", site.id, ip),
        40,
        60,
    )
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !rl.allowed {
        return Err(ApiError::TooManyRequests("操作过于频繁，请稍后再试".into()));
    }
    let content = if input.helpful {
        "访客对 AI 回复点了「有帮助 👍」"
    } else {
        "访客对 AI 回复点了「需改进 👎」"
    };
    sqlx::query(
        "INSERT INTO messages (conversation_id, sender_type, content, internal_note)
         SELECT c.id, 'system', $2, TRUE
         FROM conversations c
         WHERE c.id = $1::uuid AND c.site_id = $3",
    )
    .bind(&input.conversation_id)
    .bind(content)
    .bind(site.id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(json!({ "ok": true, "helpful": input.helpful })))
}

// ---- SiteAssetsController.uploadBrandAsset ----

struct DetectedImage {
    ext: &'static str,
    content_type: &'static str,
}

fn detect_safe_image(buf: &[u8]) -> Option<DetectedImage> {
    if buf.len() < 4 {
        return None;
    }
    if buf.len() >= 8 && buf[..8] == [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a] {
        return Some(DetectedImage { ext: "png", content_type: "image/png" });
    }
    if buf[0] == 0xff && buf[1] == 0xd8 && buf[2] == 0xff {
        return Some(DetectedImage { ext: "jpg", content_type: "image/jpeg" });
    }
    if buf.len() >= 6
        && buf[0] == 0x47
        && buf[1] == 0x49
        && buf[2] == 0x46
        && buf[3] == 0x38
        && (buf[4] == 0x37 || buf[4] == 0x39)
        && buf[5] == 0x61
    {
        return Some(DetectedImage { ext: "gif", content_type: "image/gif" });
    }
    if buf.len() >= 12
        && buf[0] == 0x52
        && buf[1] == 0x49
        && buf[2] == 0x46
        && buf[3] == 0x46
        && buf[8] == 0x57
        && buf[9] == 0x45
        && buf[10] == 0x42
        && buf[11] == 0x50
    {
        return Some(DetectedImage { ext: "webp", content_type: "image/webp" });
    }
    if buf[0] == 0x00 && buf[1] == 0x00 && buf[2] == 0x01 && buf[3] == 0x00 {
        return Some(DetectedImage { ext: "ico", content_type: "image/x-icon" });
    }
    None
}

/// POST /api/v1/sites/:id/assets/upload
pub async fn upload_brand_asset(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    let ip = crate::auth::client_ip(&headers, &peer);
    let actor = crate::auth::require_auth(&state, &headers, &["ops:write"], &ip).await?;
    if Uuid::parse_str(&id).is_err() {
        return Err(ApiError::BadRequest("Invalid site id format".into()));
    }
    let mut file_bytes: Option<Vec<u8>> = None;
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                if field.name() == Some("file") {
                    match field.bytes().await {
                        Ok(b) => {
                            file_bytes = Some(b.to_vec());
                            break;
                        }
                        Err(_) => {
                            return Err(ApiError::BadRequest(
                                "请上传有效的图片文件（PNG / JPG / WebP / GIF / ICO，≤ 2MB）".into(),
                            ))
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(_) => {
                return Err(ApiError::BadRequest(
                    "请上传有效的图片文件（PNG / JPG / WebP / GIF / ICO，≤ 2MB）".into(),
                ))
            }
        }
    }
    let Some(buf) = file_bytes.filter(|b| !b.is_empty()) else {
        return Err(ApiError::BadRequest(
            "请上传有效的图片文件（PNG / JPG / WebP / GIF / ICO，≤ 2MB）".into(),
        ));
    };
    if buf.len() > 2 * 1024 * 1024 {
        return Err(ApiError::BadRequest("图片体积不能超过 2MB".into()));
    }
    let Some(detected) = detect_safe_image(&buf) else {
        return Err(ApiError::BadRequest(
            "仅支持 PNG、JPG、WebP、GIF、ICO 位图格式（出于安全原因禁止上传 SVG 或脚本文件）".into(),
        ));
    };
    let row = sqlx::query(
        "SELECT id, name FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
    )
    .bind(&id)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Site not found".into()));
    };
    let site_name: String = row.try_get("name").unwrap_or_default();
    let filename = format!("{}.{}", Uuid::new_v4(), detected.ext);
    let object_key = format!("sites/{id}/brand/{filename}");
    let root = crate::storage::resolve_root(&state.cfg.storage_dir);
    let abs = crate::storage::join_key(&root, &object_key)
        .map_err(|_| ApiError::BadRequest("对象存储服务暂不可用，图片上传失败，请稍后重试".into()))?;
    if let Some(parent) = abs.parent() {
        if tokio::fs::create_dir_all(parent).await.is_err() {
            return Err(ApiError::BadRequest(
                "对象存储服务暂不可用，图片上传失败，请稍后重试".into(),
            ));
        }
    }
    if tokio::fs::write(&abs, &buf).await.is_err() {
        return Err(ApiError::BadRequest(
            "对象存储服务暂不可用，图片上传失败，请稍后重试".into(),
        ));
    }
    let kb = ((buf.len() as f64 / 1024.0) + 0.5).floor() as i64;
    let audit_actor = AuditActor::from_actor(&actor);
    audit::log(
        &state.db,
        Some(&audit_actor),
        "sites.assets.upload",
        "site",
        Some(&id),
        &format!("为站点「{site_name}」上传品牌图片素材 ({}, {kb}KB)", detected.ext),
        None,
        None,
    )
    .await;
    Ok(Json(json!({
        "url": format!("/api/v1/public/site-assets/{id}/{filename}"),
        "filename": filename,
        "contentType": detected.content_type,
        "size": buf.len(),
    })))
}
