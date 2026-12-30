//! SaaS platform operations & customer self-service billing:
//! applications, activation, customers, platform settings, orders/payments,
//! quota adjust / reconcile / suspend / resume.

use crate::audit::{self, AuditActor};
use crate::auth::{client_ip, require_auth, require_platform_ops, Actor};
use crate::billing;
use crate::crypto::hash_password;
use crate::error::ApiError;
use crate::state::AppState;
use crate::tenant::{is_platform_ops, platform_tenant_id, require_tenant_owner_role};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{Datelike, Utc};
use rand::RngCore;
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/public/platform-profile", get(public_platform_profile))
        .route("/api/v1/public/saas/apply-config", get(public_apply_config))
        .route("/api/v1/platform/settings", get(get_settings).patch(patch_settings))
        .route("/api/v1/platform/settings/alipay-qr", post(upload_alipay_qr))
        .route("/api/v1/platform/settings/apply-lead-form", post(apply_lead_form))
        .route("/api/v1/platform/applications", get(list_applications))
        .route(
            "/api/v1/platform/applications/{id}",
            get(get_application).patch(patch_application),
        )
        .route("/api/v1/platform/applications/{id}/activate", post(activate_application))
        .route("/api/v1/platform/applications/{id}/reject", post(reject_application))
        .route("/api/v1/platform/customers", get(list_customers))
        .route(
            "/api/v1/platform/customers/manual-activate",
            post(manual_activate),
        )
        .route(
            "/api/v1/platform/customers/{id}",
            get(get_customer).patch(patch_customer),
        )
        .route("/api/v1/platform/customers/{id}/suspend", post(suspend_customer))
        .route("/api/v1/platform/customers/{id}/resume", post(resume_customer))
        .route("/api/v1/platform/customers/{id}/quota-adjust", post(quota_adjust))
        .route("/api/v1/platform/customers/{id}/reconcile", post(reconcile_customer))
        .route("/api/v1/platform/customers/{id}/orders", post(platform_create_order))
        .route(
            "/api/v1/platform/customers/{id}/users/{user_id}/reset-password",
            post(platform_reset_user_password),
        )
        .route("/api/v1/platform/orders/{id}/confirm", post(confirm_order))
        .route("/api/v1/platform/orders/{id}/cancel", post(cancel_order))
        .route("/api/v1/platform/orders/{id}/report-paid", post(platform_report_paid))
        .route(
            "/api/v1/billing/orders",
            get(list_my_orders).post(create_my_order),
        )
        .route("/api/v1/billing/orders/{id}/report-paid", post(report_paid))
        .route("/api/v1/billing/alipay-qr", get(get_alipay_qr))
}

fn internal<E: std::fmt::Display>(e: E) -> ApiError {
    ApiError::Internal(e.to_string())
}

fn parse_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

fn activation_enabled() -> bool {
    matches!(
        std::env::var("SAAS_ACTIVATION_ENABLED").as_deref(),
        Ok("true") | Ok("1")
    )
}

fn activation_disabled() -> ApiError {
    ApiError::Coded {
        status: StatusCode::FORBIDDEN,
        code: "ACTIVATION_DISABLED".into(),
        message: "客户开通尚未开放，请联系平台运营".into(),
    }
}

#[derive(Clone)]
struct PlatformActor(Actor);

async fn ops_auth(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    peer: &SocketAddr,
    scopes: &[&str],
) -> Result<Actor, ApiError> {
    let ip = client_ip(headers, peer);
    require_platform_ops(state, headers, scopes, &ip).await
}

async fn owner_auth(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    peer: &SocketAddr,
) -> Result<Actor, ApiError> {
    let ip = client_ip(headers, peer);
    let actor = require_auth(state, headers, &["billing"], &ip).await?;
    require_tenant_owner_role(&actor)?;
    if !crate::tenant::is_platform_tenant(&actor) && actor.role != "tenant_owner" {
        return Err(ApiError::Forbidden("仅客户管理员可执行".into()));
    }
    Ok(actor)
}

fn gen_password() -> String {
    const CHARS: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZabcdefghjkmnpqrstuvwxyz23456789";
    let mut rng = rand::thread_rng();
    let mut out = String::new();
    while out.len() < 10 {
        let b = rng.next_u32() as usize % CHARS.len();
        out.push(CHARS[b] as char);
    }
    out
}

fn gen_site_key() -> String {
    let mut rng = rand::thread_rng();
    let mut buf = [0u8; 6];
    rng.fill_bytes(&mut buf);
    let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    format!("sk_live_{hex}")
}

fn normalize_username_part(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect::<String>()
}

// ---------------------------------------------------------------------------
// Public profile & settings
// ---------------------------------------------------------------------------

async fn public_platform_profile(State(state): State<Arc<AppState>>) -> Json<Value> {
    let s = billing::platform_settings(&state.db).await;
    Json(json!({
        "serviceName": billing::setting_str(&s, "serviceName", "AIChat 智能客服"),
        "servicePhone": billing::setting_str(&s, "servicePhone", ""),
    }))
}

/// Public configuration for the built-in platform application page (`/apply`).
/// Only exposes non-sensitive fields needed to submit a SaaS application.
async fn public_apply_config(State(state): State<Arc<AppState>>) -> Json<Value> {
    let s = billing::platform_settings(&state.db).await;
    let apply_site_id = billing::setting_str(&s, "applySiteId", "");
    let mut apply_site_key: Option<String> = None;
    let mut apply_site_paused = false;
    if let Ok(site_uuid) = Uuid::parse_str(apply_site_id.trim()) {
        if let Ok(Some(row)) = sqlx::query(
            "SELECT site_key, status FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid",
        )
        .bind(site_uuid)
        .bind(platform_tenant_id())
        .fetch_optional(&state.db)
        .await
        {
            let status: String = row.try_get("status").unwrap_or_default();
            apply_site_paused = status == "paused";
            apply_site_key = row.try_get::<String, _>("site_key").ok();
        }
    }
    let enabled = activation_enabled();
    Json(json!({
        "serviceName": billing::setting_str(&s, "serviceName", "AIChat 智能客服"),
        "servicePhone": billing::setting_str(&s, "servicePhone", ""),
        "activationEnabled": enabled,
        "applySiteKey": apply_site_key,
        "applySitePaused": apply_site_paused,
        "available": enabled && apply_site_key.is_some() && !apply_site_paused,
        "applyConfirmText": billing::setting_str(&s, "applyConfirmText", ""),
        "trialQuota": s.get("defaultTrialQuota").and_then(|v| v.as_i64()).unwrap_or(0),
        "annualPriceCents": s.get("defaultAnnualPriceCents").and_then(|v| v.as_i64()).unwrap_or(0),
        "trialDays": s.get("defaultTrialDays").and_then(|v| v.as_i64()),
    }))
}

fn official_site_hosts() -> Vec<String> {
    let raw = std::env::var("OFFICIAL_SITE_HOST").unwrap_or_default();
    let source = if raw.trim().is_empty() {
        "ics.mychat.online".to_string()
    } else {
        raw
    };
    let mut out = Vec::new();
    for item in source.split(',') {
        let clean = crate::site_origin::normalize_allowed_domain_entry(item);
        if !clean.is_empty() && !out.contains(&clean) {
            out.push(clean);
        }
    }
    out
}

async fn get_settings(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    ops_auth(&state, &headers, &peer, &["read"]).await?;
    let mut s = billing::platform_settings(&state.db).await;
    if let Some(o) = s.as_object_mut() {
        o.insert("activationEnabled".into(), json!(activation_enabled()));
        // Never expose nothing sensitive; alipayQrPath is just a storage path.
    }
    Ok(Json(json!({ "item": s })))
}

const SETTINGS_KEYS: &[&str] = &[
    "serviceName",
    "servicePhone",
    "alipayAccountName",
    "defaultTrialQuota",
    "defaultAnnualPriceCents",
    "defaultTrialDays",
    "applySiteId",
    "applyConfirmText",
    "suspendedNoticeText",
    "suspendedNoticeTextPlatform",
    "leadCaptureWhenSuspended",
    "blockBackendAiWhenSuspended",
    "maxAiTurnsWhenSuspended",
    "renewalGuideText",
];

async fn save_settings(state: &AppState, patch: &Map<String, Value>, actor: &Actor) -> Result<Value, ApiError> {
    let current = billing::platform_settings(&state.db).await;
    let mut merged = current.as_object().cloned().unwrap_or_default();
    for (k, v) in patch {
        if SETTINGS_KEYS.contains(&k.as_str()) {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged.remove("activationEnabled");
    let val = Value::Object(merged);
    sqlx::query(
        "INSERT INTO platform_settings (tenant_id, settings_json, updated_by, updated_at)
         VALUES ($1::uuid, $2::jsonb, $3::uuid, NOW())
         ON CONFLICT (tenant_id) DO UPDATE SET settings_json = EXCLUDED.settings_json,
             updated_by = EXCLUDED.updated_by, updated_at = NOW()",
    )
    .bind(platform_tenant_id())
    .bind(val.to_string())
    .bind(&actor.actor_id)
    .execute(&state.db)
    .await
    .map_err(internal)?;
    Ok(val)
}

async fn patch_settings(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let v = parse_body(&body)?;
    let Some(obj) = v.as_object() else {
        return Err(ApiError::BadRequest("请求体格式不正确".into()));
    };
    let saved = save_settings(&state, obj, &actor).await?;
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "platform.settings_updated",
        "platform_settings",
        None,
        "更新平台设置",
        Some(&json!({ "keys": obj.keys().collect::<Vec<_>>() })),
        None,
    )
    .await;
    Ok(Json(json!({ "item": saved })))
}

fn storage_root(state: &AppState) -> std::path::PathBuf {
    crate::storage::resolve_root(&state.cfg.storage_dir)
}

async fn upload_alipay_qr(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let v = parse_body(&body)?;
    let b64 = v
        .get("imageBase64")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    // accept data URL prefix
    let b64 = b64.split(',').last().unwrap_or(b64);
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|_| ApiError::BadRequest("图片数据无效".into()))?;
    if bytes.len() < 16 || bytes.len() > 2 * 1024 * 1024 {
        return Err(ApiError::BadRequest("图片大小不符合要求".into()));
    }
    let (ext, ctype) = if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        ("png", "image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        ("jpg", "image/jpeg")
    } else {
        return Err(ApiError::BadRequest(
            "仅支持 PNG 或 JPEG 格式的收款码图片".into(),
        ));
    };
    let key = format!("platform/alipay-qr.{ext}");
    let root = storage_root(&state);
    let abs = crate::storage::join_key(&root, &key).map_err(internal)?;
    if let Some(parent) = abs.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(internal)?;
    }
    tokio::fs::write(&abs, &bytes).await.map_err(internal)?;
    let mut patch = Map::new();
    patch.insert("alipayQrPath".into(), json!(format!("{}|{}", key, ctype)));
    let saved = save_settings(&state, &patch, &actor).await?;
    Ok(Json(json!({ "ok": true, "item": saved })))
}

async fn get_alipay_qr(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    owner_auth(&state, &headers, &peer).await?;
    let s = billing::platform_settings(&state.db).await;
    let raw = billing::setting_str(&s, "alipayQrPath", "");
    // path may be "key|contentType" or legacy "key" — derive key = storage key path.
    let key = raw
        .split('|')
        .next()
        .unwrap_or("")
        .split("storage://")
        .last()
        .unwrap_or("");
    if key.is_empty() {
        return Err(ApiError::NotFound("收款码尚未配置".into()));
    }
    let key = key.trim_start_matches('/');
    let key = if key.starts_with("platform/") || key.starts_with("sites/") {
        key.to_string()
    } else if let Some(stripped) = key.strip_prefix("local://") {
        stripped.to_string()
    } else {
        format!("platform/{key}")
    };
    let root = storage_root(&state);
    let abs = crate::storage::join_key(&root, &key).map_err(internal)?;
    let bytes = tokio::fs::read(&abs)
        .await
        .map_err(|_| ApiError::NotFound("收款码尚未配置".into()))?;
    let ctype = if key.ends_with(".png") { "image/png" } else { "image/jpeg" };
    let mut resp = Response::new(axum::body::Body::from(bytes));
    resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(ctype));
    resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    Ok(resp)
}

async fn apply_lead_form(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    if !activation_enabled() {
        return Err(activation_disabled());
    }
    let v = parse_body(&body)?;
    let site_id = v
        .get("siteId")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| ApiError::BadRequest("请选择承载申请表单的官网站点".into()))?;
    let site_uuid = Uuid::parse_str(&site_id).map_err(|_| ApiError::BadRequest("站点 ID 无效".into()))?;
    let row = sqlx::query(
        "SELECT id, tenant_id, marketing_config_json, allowed_domains FROM sites WHERE id = $1::uuid",
    )
    .bind(site_uuid)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("站点不存在".into()));
    };
    let tenant: Uuid = row.try_get("tenant_id").map_err(internal)?;
    if tenant.to_string() != platform_tenant_id() {
        return Err(ApiError::BadRequest("申请表单只能配置在平台租户的官网站点".into()));
    }
    let mut allowed_domains: Vec<String> = row.try_get("allowed_domains").unwrap_or_default();
    for host in official_site_hosts() {
        if !allowed_domains.iter().any(|d| {
            crate::site_origin::normalize_allowed_domain_entry(d) == host
        }) {
            allowed_domains.push(host);
        }
    }
    let mut mc = row
        .try_get::<Value, _>("marketing_config_json")
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut lead_form = mc
        .get("leadFormConfig")
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    lead_form.insert("enabled".into(), json!(true));
    lead_form.insert("channel".into(), json!("saas_apply"));
    lead_form.insert("requirePhone".into(), json!(true));
    lead_form.insert("askName".into(), json!(true));
    lead_form.insert("askWechat".into(), json!(false));
    lead_form.insert("title".into(), json!("申请开通账号"));
    lead_form.insert("submitText".into(), json!("提交申请"));
    if !lead_form.contains_key("subtitle") {
        lead_form.insert(
            "subtitle".into(),
            json!("提交后平台顾问将电话联系您，确认开通方案与免费使用次数"),
        );
    }
    if !lead_form.contains_key("privacyNote") {
        lead_form.insert("privacyNote".into(), json!("仅用于本次开通申请回访，信息严格保密"));
    }
    lead_form.insert(
        "customFields".into(),
        json!([
            {"key": "company", "label": "企业名称", "required": true},
            {"key": "siteName", "label": "站点名称", "required": true}
        ]),
    );
    mc.insert("leadFormConfig".into(), Value::Object(lead_form));

    let mut actions = mc
        .get("quickActions")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let mut found_apply_action = false;
    for action in actions.iter_mut() {
        if let Some(obj) = action.as_object_mut() {
            if obj.get("actionType").and_then(|v| v.as_str()) == Some("open_lead_card") {
                obj.insert("label".into(), json!("申请开通"));
                obj.insert("icon".into(), json!("spark"));
                obj.insert("payload".into(), json!(""));
                obj.insert("enabled".into(), json!(true));
                found_apply_action = true;
            }
        }
    }
    if !found_apply_action {
        actions.push(json!({
            "id": "qa_saas_apply",
            "label": "申请开通",
            "icon": "spark",
            "actionType": "open_lead_card",
            "payload": "",
            "enabled": true
        }));
    }
    mc.insert("quickActions".into(), Value::Array(actions));

    sqlx::query(
        "UPDATE sites
         SET marketing_config_json = $2::jsonb,
             allowed_domains = $3::text[],
             updated_at = NOW()
         WHERE id = $1::uuid",
    )
    .bind(site_uuid)
    .bind(Value::Object(mc).to_string())
    .bind(&allowed_domains)
    .execute(&state.db)
    .await
    .map_err(internal)?;
    let mut patch = Map::new();
    patch.insert("applySiteId".into(), json!(site_uuid.to_string()));
    save_settings(&state, &patch, &actor).await?;
    Ok(Json(json!({ "ok": true, "siteId": site_uuid.to_string() })))
}

// ---------------------------------------------------------------------------
// Applications
// ---------------------------------------------------------------------------

/// Called from POST /api/v1/widget/lead for `captureChannel = saas_apply`.
/// Returns an override confirm text when the request was accepted as an application.
pub async fn handle_saas_apply(
    state: &Arc<AppState>,
    site_id: &str,
    site_tenant: &str,
    lead_id: &str,
    conversation_id: Option<&str>,
    company: &str,
    site_name: &str,
    contact_name: &str,
    phone: &str,
    source_url: &str,
) -> Result<Option<String>, ApiError> {
    let settings = billing::platform_settings(&state.db).await;
    let apply_site = billing::setting_str(&settings, "applySiteId", "");
    if site_tenant != platform_tenant_id() || apply_site.is_empty() || apply_site != site_id {
        return Ok(None);
    }
    let company = company.trim().chars().take(60).collect::<String>();
    let site_name = site_name.trim().chars().take(60).collect::<String>();
    let contact_name = contact_name.trim().chars().take(40).collect::<String>();
    if company.is_empty() || site_name.is_empty() || contact_name.is_empty() || phone.is_empty() {
        return Err(ApiError::BadRequest(
            "请填写企业名称、站点名称、联系人和手机号".into(),
        ));
    }
    // Per-phone throttle: 1 apply / 10 minutes.
    if let Some(mut redis) = state.redis.clone() {
        let key = format!("saas:apply:phone:{phone}");
        let ok: Option<String> = redis::cmd("SET")
            .arg(&key)
            .arg("1")
            .arg("NX")
            .arg("EX")
            .arg(600)
            .query_async(&mut redis)
            .await
            .ok()
            .flatten();
        if ok.is_none() {
            return Err(ApiError::TooManyRequests(
                "该手机号刚刚已提交申请，请稍后再试".into(),
            ));
        }
    }
    // Already activated for this phone?
    let activated: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM saas_applications WHERE phone = $1 AND status = 'activated' ORDER BY created_at DESC LIMIT 1",
    )
    .bind(phone)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    if activated.is_some() {
        return Ok(Some(
            "该手机号已开通账号，请直接登录管理台；如忘记密码请联系平台客服。".to_string(),
        ));
    }
    let lead_uuid = Uuid::parse_str(lead_id).ok();
    let conv_uuid = conversation_id.and_then(|s| Uuid::parse_str(s).ok());
    let updated = sqlx::query_scalar::<_, Uuid>(
        "UPDATE saas_applications
         SET company_name = $2, site_name = $3, contact_name = $4, source_url = $5,
             lead_id = COALESCE($6, lead_id), conversation_id = COALESCE($7, conversation_id),
             source_site_id = $8::uuid, submit_count = submit_count + 1, updated_at = NOW()
         WHERE phone = $1 AND status IN ('pending', 'contacted')
         RETURNING id",
    )
    .bind(phone)
    .bind(&company)
    .bind(&site_name)
    .bind(&contact_name)
    .bind(source_url)
    .bind(lead_uuid)
    .bind(conv_uuid)
    .bind(site_id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let app_id = match updated {
        Some(id) => id,
        None => {
            let new_id = Uuid::new_v4();
            let res = sqlx::query(
                "INSERT INTO saas_applications
                   (id, company_name, site_name, contact_name, phone, source_url, source_site_id, lead_id, conversation_id, status)
                 VALUES ($1, $2, $3, $4, $5, $6, $7::uuid, $8, $9, 'pending')
                 ON CONFLICT (phone) WHERE status IN ('pending', 'contacted') DO UPDATE SET
                   company_name = EXCLUDED.company_name, site_name = EXCLUDED.site_name,
                   contact_name = EXCLUDED.contact_name, submit_count = saas_applications.submit_count + 1,
                   updated_at = NOW()",
            )
            .bind(new_id)
            .bind(&company)
            .bind(&site_name)
            .bind(&contact_name)
            .bind(phone)
            .bind(source_url)
            .bind(site_id)
            .bind(lead_uuid)
            .bind(conv_uuid)
            .execute(&state.db)
            .await;
            if let Err(err) = res {
                return Err(internal(err));
            }
            new_id
        }
    };
    crate::realtime::emit_platform_event(json!({
        "event": "application:created",
        "applicationId": app_id.to_string(),
        "companyName": company,
    }));
    let confirm = billing::setting_str(&settings, "applyConfirmText", "").to_string();
    Ok(Some(confirm))
}

// ---------------------------------------------------------------------------
// Platform settings: applications list / detail / reject / activate
// ---------------------------------------------------------------------------

fn app_json(r: &sqlx::postgres::PgRow) -> Value {
    let id: Option<Uuid> = r.try_get("id").ok();
    json!({
        "id": id.map(|u| u.to_string()),
        "companyName": r.try_get::<String, _>("company_name").unwrap_or_default(),
        "siteName": r.try_get::<String, _>("site_name").unwrap_or_default(),
        "contactName": r.try_get::<String, _>("contact_name").unwrap_or_default(),
        "phone": r.try_get::<String, _>("phone").unwrap_or_default(),
        "sourceUrl": r.try_get::<String, _>("source_url").unwrap_or_default(),
        "leadId": r.try_get::<Option<Uuid>, _>("lead_id").ok().flatten().map(|u| u.to_string()),
        "conversationId": r.try_get::<Option<Uuid>, _>("conversation_id").ok().flatten().map(|u| u.to_string()),
        "status": r.try_get::<String, _>("status").unwrap_or_default(),
        "submitCount": r.try_get::<Option<i32>, _>("submit_count").ok().flatten().unwrap_or(1),
        "contactNotes": r.try_get::<String, _>("contact_notes").unwrap_or_default(),
        "rejectReason": r.try_get::<String, _>("reject_reason").unwrap_or_default(),
        "freeQuota": r.try_get::<Option<i32>, _>("free_quota").ok().flatten(),
        "annualPriceCents": r.try_get::<Option<i32>, _>("annual_price_cents").ok().flatten(),
        "includedConversations": r.try_get::<Option<i32>, _>("included_conversations").ok().flatten(),
        "trialDays": r.try_get::<Option<i32>, _>("trial_days").ok().flatten(),
        "siteDomain": r.try_get::<String, _>("site_domain").unwrap_or_default(),
        "activatedTenantId": r.try_get::<Option<Uuid>, _>("activated_tenant_id").ok().flatten().map(|u| u.to_string()),
        "activatedUsername": r.try_get::<String, _>("activated_username").unwrap_or_default(),
        "createdAt": r.try_get::<Option<chrono::DateTime<Utc>>, _>("created_at").ok().flatten().map(|d| d.to_rfc3339()),
        "updatedAt": r.try_get::<Option<chrono::DateTime<Utc>>, _>("updated_at").ok().flatten().map(|d| d.to_rfc3339()),
    })
}

async fn list_applications(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    ops_auth(&state, &headers, &peer, &["read"]).await?;
    let status = q.get("status").cloned().unwrap_or_default();
    let keyword = q.get("q").cloned().unwrap_or_default();
    let mut sql = String::from("SELECT * FROM saas_applications WHERE 1=1");
    let mut n = 0;
    let mut params: Vec<String> = Vec::new();
    if !status.is_empty() && status != "all" {
        n += 1;
        sql.push_str(&format!(" AND status = ${n}"));
        params.push(status);
    }
    if !keyword.trim().is_empty() {
        n += 1;
        sql.push_str(&format!(
            " AND (company_name ILIKE ${n} OR site_name ILIKE ${n} OR contact_name ILIKE ${n} OR phone ILIKE ${n})"
        ));
        params.push(format!("%{}%", keyword.trim()));
    }
    sql.push_str(" ORDER BY CASE status WHEN 'pending' THEN 0 WHEN 'contacted' THEN 1 ELSE 2 END, updated_at DESC LIMIT 200");
    let mut query = sqlx::query(&sql);
    for p in &params {
        query = query.bind(p);
    }
    let rows = query.fetch_all(&state.db).await.map_err(internal)?;
    let items: Vec<Value> = rows.iter().map(app_json).collect();
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
           COUNT(*) FILTER (WHERE status='pending')::bigint,
           COUNT(*) FILTER (WHERE status='contacted')::bigint,
           COUNT(*) FILTER (WHERE status='activated')::bigint,
           COUNT(*) FILTER (WHERE status='rejected')::bigint
         FROM saas_applications",
    )
    .fetch_one(&state.db)
    .await
    .unwrap_or((0, 0, 0, 0));
    Ok(Json(json!({ "items": items, "counts": { "pending": counts.0, "contacted": counts.1, "activated": counts.2, "rejected": counts.3 } })))
}

async fn get_application(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    ops_auth(&state, &headers, &peer, &["read"]).await?;
    let uuid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的申请 ID".into()))?;
    let row = sqlx::query("SELECT * FROM saas_applications WHERE id = $1")
        .bind(uuid)
        .fetch_optional(&state.db)
        .await
        .map_err(internal)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("申请不存在".into()));
    };
    Ok(Json(json!({ "item": app_json(&row) })))
}

async fn patch_application(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let uuid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的申请 ID".into()))?;
    let v = parse_body(&body)?;
    let notes = v.get("contactNotes").and_then(|x| x.as_str());
    let status = v.get("status").and_then(|x| x.as_str());
    let row = sqlx::query(
        "UPDATE saas_applications
         SET contact_notes = COALESCE($2, contact_notes),
             status = CASE WHEN $3 = 'contacted' AND status IN ('pending','contacted') THEN 'contacted' ELSE status END,
             contacted_at = CASE WHEN $3 = 'contacted' AND contacted_at IS NULL THEN NOW() ELSE contacted_at END,
             handled_by = COALESCE($4::uuid, handled_by),
             updated_at = NOW()
         WHERE id = $1
         RETURNING *",
    )
    .bind(uuid)
    .bind(notes)
    .bind(status)
    .bind(&actor.actor_id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("申请不存在".into()));
    };
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "saas.application_updated",
        "application",
        Some(&id),
        "更新开通申请（联系记录）",
        None,
        None,
    )
    .await;
    Ok(Json(json!({ "item": app_json(&row) })))
}

async fn reject_application(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let uuid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的申请 ID".into()))?;
    let v = parse_body(&body)?;
    let reason = v.get("reason").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if reason.is_empty() {
        return Err(ApiError::BadRequest("请填写拒绝原因".into()));
    }
    let row = sqlx::query(
        "UPDATE saas_applications
         SET status = 'rejected', reject_reason = $2, rejected_at = NOW(), handled_by = $3::uuid, updated_at = NOW()
         WHERE id = $1 AND status IN ('pending','contacted')
         RETURNING *",
    )
    .bind(uuid)
    .bind(&reason)
    .bind(&actor.actor_id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let Some(row) = row else {
        return Err(ApiError::BadRequest("该申请当前状态不可拒绝".into()));
    };
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "saas.application_rejected",
        "application",
        Some(&id),
        &format!("拒绝开通申请：{reason}"),
        None,
        None,
    )
    .await;
    Ok(Json(json!({ "item": app_json(&row) })))
}

struct ActivateInput {
    company_name: String,
    site_name: String,
    contact_name: String,
    phone: String,
    free_quota: i32,
    annual_price_cents: i32,
    included_conversations: Option<i32>,
    trial_days: Option<i32>,
    site_domain: String,
}

fn parse_activate_input(v: &Value, defaults: &Value) -> Result<ActivateInput, ApiError> {
    let get_s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|s| s.trim().to_string()).unwrap_or_default();
    let company_name = get_s("companyName");
    let site_name = get_s("siteName");
    let contact_name = get_s("contactName");
    let phone = get_s("phone");
    if company_name.is_empty() || site_name.is_empty() || contact_name.is_empty() || phone.is_empty() {
        return Err(ApiError::BadRequest(
            "企业名称、站点名称、联系人和手机号均为必填".into(),
        ));
    }
    if !(11..=11).contains(&phone.len()) || !phone.chars().all(|c| c.is_ascii_digit()) {
        return Err(ApiError::BadRequest("请输入有效的 11 位手机号".into()));
    }
    let free_quota = v
        .get("freeQuota")
        .and_then(|x| x.as_i64())
        .unwrap_or_else(|| billing::setting_i64(defaults, "defaultTrialQuota", 200)) as i32;
    if free_quota < 0 {
        return Err(ApiError::BadRequest("免费次数不能为负数".into()));
    }
    let annual_price_cents = v
        .get("annualPriceCents")
        .and_then(|x| x.as_i64())
        .unwrap_or_else(|| billing::setting_i64(defaults, "defaultAnnualPriceCents", 980000)) as i32;
    let included_conversations = v
        .get("includedConversations")
        .and_then(|x| x.as_i64())
        .map(|x| x as i32)
        .filter(|x| *x >= 0);
    let trial_days = v
        .get("trialDays")
        .and_then(|x| x.as_i64())
        .map(|x| x as i32)
        .filter(|x| *x > 0)
        .or_else(|| {
            defaults
                .get("defaultTrialDays")
                .and_then(|x| x.as_i64())
                .map(|x| x as i32)
                .filter(|x| *x > 0)
        });
    let site_domain = get_s("siteDomain");
    Ok(ActivateInput {
        company_name,
        site_name,
        contact_name,
        phone,
        free_quota,
        annual_price_cents,
        included_conversations,
        trial_days,
        site_domain,
    })
}

struct Activated {
    tenant_id: Uuid,
    username: String,
    password: String,
    site_key: String,
}

async fn activate_customer_tx(
    pool: &PgPool,
    actor: &Actor,
    input: &ActivateInput,
    application_id: Option<Uuid>,
) -> Result<Activated, ApiError> {
    if !activation_enabled() {
        return Err(activation_disabled());
    }
    let username = format!(
        "{}{}",
        normalize_username_part(&input.company_name),
        input.phone
    )
    .to_lowercase();
    // Phone already an owner of a customer tenant?
    let occupied: Option<Uuid> = sqlx::query_scalar(
        "SELECT u.id FROM admin_users u
         JOIN tenants t ON t.id = u.tenant_id
         WHERE t.kind = 'customer' AND u.role = 'tenant_owner' AND u.username LIKE '%' || $1
         LIMIT 1",
    )
    .bind(&input.phone)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    if occupied.is_some() {
        return Err(ApiError::BadRequest("该手机号已开通客户账号".into()));
    }
    let dup: Option<Uuid> = sqlx::query_scalar("SELECT id FROM admin_users WHERE LOWER(username) = $1")
        .bind(&username)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    if dup.is_some() {
        return Err(ApiError::BadRequest("登录名已被占用，请调整企业名称后重试".into()));
    }

    let password = gen_password();
    let password_hash = hash_password(&password);
    let mut tx = pool.begin().await.map_err(internal)?;

    if let Some(app_id) = application_id {
        let locked: Option<String> = sqlx::query_scalar(
            "SELECT status FROM saas_applications WHERE id = $1 FOR UPDATE",
        )
        .bind(app_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;
        match locked.as_deref() {
            Some("activated") => {
                let _ = tx.rollback().await;
                return Err(ApiError::BadRequest("该申请已开通".into()));
            }
            Some("rejected") => {
                let _ = tx.rollback().await;
                return Err(ApiError::BadRequest("该申请已被拒绝".into()));
            }
            None => {
                let _ = tx.rollback().await;
                return Err(ApiError::NotFound("申请不存在".into()));
            }
            _ => {}
        }
    }

    let tenant_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO tenants (id, name, plan, kind, status, company_name, contact_name, contact_phone, source_application_id, activated_at)
         VALUES ($1, $2, 'saas', 'customer', 'active', $2, $3, $4, $5, NOW())",
    )
    .bind(tenant_id)
    .bind(&input.company_name)
    .bind(&input.contact_name)
    .bind(&input.phone)
    .bind(application_id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;

    sqlx::query(
        "INSERT INTO subscriptions (id, tenant_id, status, renewal_price_cents, included_conversations_per_period)
         VALUES (gen_random_uuid(), $1, 'trial', $2, $3)",
    )
    .bind(tenant_id)
    .bind(input.annual_price_cents)
    .bind(input.included_conversations)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;

    let trial_end_sql = if input.trial_days.is_some() {
        "NOW() + ($3 || ' days')::interval"
    } else {
        "NULL"
    };
    let period_sql = format!(
        "INSERT INTO billing_periods (id, tenant_id, kind, starts_at, ends_at, quota_total)
         VALUES (gen_random_uuid(), $1, 'trial', NOW(), {trial_end_sql}, $2)"
    );
    let mut pq = sqlx::query(&period_sql).bind(tenant_id).bind(input.free_quota);
    if let Some(days) = input.trial_days {
        pq = pq.bind(days);
    }
    pq.execute(&mut *tx).await.map_err(internal)?;

    // Site
    let site_key = gen_site_key();
    let allowed_domains: Vec<String> = if input.site_domain.is_empty() {
        vec![]
    } else {
        input
            .site_domain
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    };
    let short_name: String = input.site_name.chars().take(4).collect();
    let theme_json = json!({
        "themeColor": "#0F62FE",
        "brandTitle": format!("{} AI 助手", input.site_name),
        "shortName": short_name,
        "position": "right",
    });
    let marketing = crate::marketing_defaults::normalize_marketing_config(
        None,
        &input.site_name,
        "hybrid",
    );
    let marketing_json = serde_json::to_value(&marketing).unwrap_or_else(|_| json!({}));
    let site_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, theme_json, proactive_rules_json, chat_mode, marketing_config_json, status, is_demo, service_status)
         VALUES ($1, $2, $3, $4, $5, $6::jsonb, '[]'::jsonb, 'hybrid', $7::jsonb, 'active', FALSE, 'ok')",
    )
    .bind(site_id)
    .bind(tenant_id)
    .bind(&site_key)
    .bind(&input.site_name)
    .bind(&allowed_domains)
    .bind(theme_json.to_string())
    .bind(marketing_json.to_string())
    .execute(&mut *tx)
    .await
    .map_err(internal)?;

    // Copy built-in prompt templates into the customer tenant (editable copies).
    let seeds = crate::migrate::prompts::builtin_prompt_seeds();
    let mut default_prompt_id: Option<Uuid> = None;
    for seed in &seeds {
        let pid: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO agent_prompts (
               tenant_id, name, slug, category, description, site_ids,
               is_default, is_builtin, enabled, version,
               role_prompt, knowledge_prompt, lead_guide_prompt, guardrail_prompt, output_style_prompt,
               variables_json, updated_by
             ) VALUES (
               $1::uuid, $2, $3, $4, $5, '{}'::uuid[],
               $6, FALSE, TRUE, 1,
               $7, $8, $9, $10, $11,
               $12::jsonb, 'system'
             )
             ON CONFLICT (tenant_id, slug) DO NOTHING
             RETURNING id",
        )
        .bind(tenant_id)
        .bind(seed.name)
        .bind(seed.slug)
        .bind(seed.category)
        .bind(seed.description)
        .bind(seed.is_default)
        .bind(seed.role_prompt)
        .bind(seed.knowledge_prompt)
        .bind(seed.lead_guide_prompt)
        .bind(seed.guardrail_prompt)
        .bind(seed.output_style_prompt)
        .bind(seed.variables_json().to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;
        if seed.is_default {
            default_prompt_id = pid;
        }
    }
    if let Some(pid) = default_prompt_id {
        let _ = sqlx::query("UPDATE sites SET prompt_id = $2 WHERE id = $1")
            .bind(site_id)
            .bind(pid)
            .execute(&mut *tx)
            .await;
    }

    // Customer owner account
    sqlx::query(
        "INSERT INTO admin_users (id, tenant_id, username, email, name, password_hash, role, status, must_change_password)
         VALUES ($1, $2, $3, NULL, $4, $5, 'tenant_owner', 'active', TRUE)",
    )
    .bind(Uuid::new_v4())
    .bind(tenant_id)
    .bind(&username)
    .bind(&input.contact_name)
    .bind(&password_hash)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;

    if let Some(app_id) = application_id {
        sqlx::query(
            "UPDATE saas_applications
             SET status = 'activated', free_quota = $2, annual_price_cents = $3,
                 included_conversations = $4, trial_days = $5, site_domain = $6,
                 activated_tenant_id = $7, activated_username = $8, handled_by = $9::uuid,
                 activated_at = NOW(), updated_at = NOW()
             WHERE id = $1",
        )
        .bind(app_id)
        .bind(input.free_quota)
        .bind(input.annual_price_cents)
        .bind(input.included_conversations)
        .bind(input.trial_days)
        .bind(&input.site_domain)
        .bind(tenant_id)
        .bind(&username)
        .bind(&actor.actor_id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    billing::recompute_service_status(pool, &tenant_id.to_string()).await;
    Ok(Activated {
        tenant_id,
        username,
        password,
        site_key,
    })
}

async fn activation_result_json(state: &AppState, actor: &Actor, activated: &Activated, app_id: Option<Uuid>) -> Value {
    let login_url = std::env::var("PUBLIC_WEB_URL").unwrap_or_default();
    let summary: Option<Value> = if let Some(id) = app_id {
        sqlx::query("SELECT free_quota, annual_price_cents FROM saas_applications WHERE id = $1")
            .bind(id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten()
            .map(|r| {
                json!({
                    "freeQuota": r.try_get::<Option<i32>, _>("free_quota").ok().flatten(),
                    "annualPriceCents": r.try_get::<Option<i32>, _>("annual_price_cents").ok().flatten(),
                })
            })
    } else {
        None
    };
    let quota = summary
        .as_ref()
        .and_then(|x| x.get("freeQuota").and_then(|v| v.as_i64()))
        .unwrap_or(0);
    let price_yuan = summary
        .as_ref()
        .and_then(|x| x.get("annualPriceCents").and_then(|v| v.as_i64()))
        .map(|c| c / 100)
        .unwrap_or(0);
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(actor)),
        "saas.application_activated",
        "tenant",
        Some(&activated.tenant_id.to_string()),
        &format!("开通客户账号 {}", activated.username),
        Some(&json!({ "tenantId": activated.tenant_id.to_string(), "applicationId": app_id.map(|u| u.to_string()) })),
        None,
    )
    .await;
    json!({
        "item": {
            "tenantId": activated.tenant_id.to_string(),
            "siteKey": activated.site_key,
            "username": activated.username,
            "initialPassword": activated.password,
            "loginUrl": login_url,
            "phoneScript": format!(
                "您的账号已开通。登录地址：{login_url}；登录名：{}；初始密码：{}。首次登录请修改密码。免费使用 {quota} 次对话，正式使用年费 {price_yuan} 元/年。",
                activated.username, activated.password
            ),
        }
    })
}

async fn activate_application(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let uuid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的申请 ID".into()))?;
    let app = sqlx::query("SELECT * FROM saas_applications WHERE id = $1")
        .bind(uuid)
        .fetch_optional(&state.db)
        .await
        .map_err(internal)?;
    let Some(app) = app else {
        return Err(ApiError::NotFound("申请不存在".into()));
    };
    if app.try_get::<String, _>("status").unwrap_or_default() == "activated" {
        return Err(ApiError::BadRequest("该申请已开通".into()));
    }
    let defaults = billing::platform_settings(&state.db).await;
    let v = parse_body(&body)?;
    // Fill missing fields from the application itself.
    let mut merged = v.as_object().cloned().unwrap_or_default();
    let app_company = app.try_get::<String, _>("company_name").unwrap_or_default();
    let app_site = app.try_get::<String, _>("site_name").unwrap_or_default();
    let app_contact = app.try_get::<String, _>("contact_name").unwrap_or_default();
    let app_phone = app.try_get::<String, _>("phone").unwrap_or_default();
    for (k, val) in [
        ("companyName", app_company),
        ("siteName", app_site),
        ("contactName", app_contact),
        ("phone", app_phone),
    ] {
        if !merged.contains_key(k) || merged.get(k).map(|x| x.as_str().unwrap_or("").is_empty()).unwrap_or(true) {
            merged.insert(k.to_string(), json!(val));
        }
    }
    let input = parse_activate_input(&Value::Object(merged), &defaults)?;
    let activated = activate_customer_tx(&state.db, &actor, &input, Some(uuid)).await?;
    Ok(Json(activation_result_json(&state, &actor, &activated, Some(uuid)).await))
}

async fn manual_activate(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let defaults = billing::platform_settings(&state.db).await;
    let v = parse_body(&body)?;
    let input = parse_activate_input(&v, &defaults)?;
    let activated = activate_customer_tx(&state.db, &actor, &input, None).await?;
    Ok(Json(activation_result_json(&state, &actor, &activated, None).await))
}

// ---------------------------------------------------------------------------
// Customers
// ---------------------------------------------------------------------------

async fn customer_summary_json(pool: &PgPool, tenant_id: Uuid) -> Value {
    let tid = tenant_id.to_string();
    let eval = billing::evaluate_service_status(pool, &tid).await;
    let summary = billing::billing_summary(pool, &tid).await.unwrap_or_else(|_| json!({}));
    let warning = summary
        .get("warningLevel")
        .and_then(|v| v.as_str())
        .unwrap_or("none")
        .to_string();
    let status_label = match eval.as_str() {
        "ok" => {
            if summary.get("period").and_then(|p| p.get("kind")).and_then(|k| k.as_str()) == Some("trial") {
                "trial"
            } else {
                "active"
            }
        }
        "quota_exhausted" => "quota_exhausted",
        "expired" | "no_subscription" => "expired",
        "suspended" => "suspended",
        _ => "expired",
    };
    let telemetry = sqlx::query(
        "SELECT MAX(widget_last_seen_at) AS last_seen, MAX(widget_last_origin) FILTER (WHERE widget_last_origin IS NOT NULL) AS origin,
                COUNT(*) FILTER (WHERE site_key IS NOT NULL) AS sites
         FROM sites WHERE tenant_id = $1::uuid",
    )
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let (last_seen, origin, sites) = match telemetry {
        Some(r) => (
            r.try_get::<Option<chrono::DateTime<Utc>>, _>("last_seen").ok().flatten().map(|d| d.to_rfc3339()),
            r.try_get::<Option<String>, _>("origin").ok().flatten(),
            r.try_get::<Option<i64>, _>("sites").ok().flatten().unwrap_or(0),
        ),
        None => (None, None, 0),
    };
    let members: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM admin_users WHERE tenant_id = $1::uuid")
        .bind(tenant_id)
        .fetch_one(pool)
        .await
        .unwrap_or(0);
    let pending_order = summary.get("pendingOrder").cloned().unwrap_or(Value::Null);
    json!({
        "serviceStatus": eval,
        "status": status_label,
        "warningLevel": warning,
        "summary": summary,
        "sites": sites,
        "lastActiveAt": last_seen,
        "lastOrigin": origin,
        "members": members,
        "pendingOrder": pending_order,
    })
}

async fn list_customers(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    ops_auth(&state, &headers, &peer, &["read"]).await?;
    let status_filter = q.get("status").cloned().unwrap_or_default();
    let warning_filter = q.get("warning").cloned().unwrap_or_default();
    let keyword = q.get("q").cloned().unwrap_or_default().trim().to_lowercase();
    let rows = sqlx::query(
        "SELECT id, name, company_name, contact_name, contact_phone, status, notes, created_at
         FROM tenants WHERE kind = 'customer' ORDER BY created_at DESC LIMIT 500",
    )
    .fetch_all(&state.db)
    .await
    .map_err(internal)?;
    let mut items: Vec<Value> = Vec::new();
    for r in &rows {
        let id: Uuid = r.try_get("id").unwrap_or_default();
        let name: String = r.try_get("name").unwrap_or_default();
        let company: Option<String> = r.try_get("company_name").ok().flatten();
        let contact_name: Option<String> = r.try_get("contact_name").ok().flatten();
        let contact_phone: Option<String> = r.try_get("contact_phone").ok().flatten();
        let tenant_status: String = r.try_get("status").unwrap_or_default();
        let info = customer_summary_json(&state.db, id).await;
        let status = info.get("status").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let warning = info.get("warningLevel").and_then(|v| v.as_str()).unwrap_or("none").to_string();
        // effective display status: platform suspension wins
        let effective_status = if tenant_status != "active" { "suspended".to_string() } else { status.clone() };
        if !keyword.is_empty() {
            let hay = format!(
                "{} {} {} {}",
                name.to_lowercase(),
                company.clone().unwrap_or_default().to_lowercase(),
                contact_name.clone().unwrap_or_default().to_lowercase(),
                contact_phone.clone().unwrap_or_default()
            );
            if !hay.contains(&keyword) {
                continue;
            }
        }
        if !status_filter.is_empty() && status_filter != "all" {
            let matched = match status_filter.as_str() {
                "trial" => effective_status == "trial",
                "active" => effective_status == "active",
                "suspended" => effective_status == "suspended" || effective_status == "quota_exhausted" || effective_status == "expired",
                other => effective_status == other,
            };
            if !matched {
                continue;
            }
        }
        let pending_reported = info
            .get("pendingOrder")
            .and_then(|p| p.get("status"))
            .and_then(|s| s.as_str())
            == Some("paid_reported");
        if !warning_filter.is_empty() && warning_filter != "all" {
            let matched = match warning_filter.as_str() {
                "critical" | "suspended" => matches!(effective_status.as_str(), "quota_exhausted" | "expired" | "suspended"),
                "soon" => warning == "soon",
                "paid_reported" | "payment" => pending_reported,
                _ => true,
            };
            if !matched {
                continue;
            }
        }
        let is_warning = matches!(effective_status.as_str(), "quota_exhausted" | "expired" | "suspended")
            || warning == "soon"
            || pending_reported;
        let summary = info.get("summary").cloned().unwrap_or_else(|| json!({}));
        items.push(json!({
            "id": id.to_string(),
            "name": name,
            "companyName": company,
            "contactName": contact_name,
            "contactPhone": contact_phone,
            "tenantStatus": tenant_status,
            "status": effective_status,
            "warningLevel": warning,
            "isWarning": is_warning,
            "pendingPaymentReported": pending_reported,
            "period": summary.get("period").cloned().unwrap_or(Value::Null),
            "renewalPriceCents": summary.get("renewalPriceCents").cloned().unwrap_or(json!(0)),
            "todayConversations": summary.get("todayConversations").cloned().unwrap_or(json!(0)),
            "last7dConversations": summary.get("last7dConversations").cloned().unwrap_or(json!(0)),
            "totalConversations": summary.get("totalConversations").cloned().unwrap_or(json!(0)),
            "todayTokens": summary.get("todayTokens").cloned().unwrap_or(json!(0)),
            "sites": info.get("sites").cloned().unwrap_or(json!(0)),
            "members": info.get("members").cloned().unwrap_or(json!(0)),
            "lastActiveAt": info.get("lastActiveAt").cloned().unwrap_or(Value::Null),
            "lastOrigin": info.get("lastOrigin").cloned().unwrap_or(Value::Null),
            "pendingOrder": info.get("pendingOrder").cloned().unwrap_or(Value::Null),
            "createdAt": r.try_get::<Option<chrono::DateTime<Utc>>, _>("created_at").ok().flatten().map(|d| d.to_rfc3339()),
        }));
    }
    Ok(Json(json!({ "items": items })))
}

async fn get_customer(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    ops_auth(&state, &headers, &peer, &["read"]).await?;
    let tid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的客户 ID".into()))?;
    let row = sqlx::query(
        "SELECT id, name, company_name, contact_name, contact_phone, status, suspend_notice_text, notes, created_at, activated_at
         FROM tenants WHERE id = $1 AND kind = 'customer'",
    )
    .bind(tid)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("客户不存在".into()));
    };
    let info = customer_summary_json(&state.db, tid).await;
    let periods = sqlx::query(
        "SELECT id, kind, starts_at, ends_at, quota_total, source_order_id FROM billing_periods
         WHERE tenant_id = $1 ORDER BY starts_at DESC LIMIT 50",
    )
    .bind(tid)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    let mut period_items = Vec::new();
    for p in &periods {
        let pid: Uuid = p.try_get("id").unwrap_or_default();
        let used = billing::period_used(&state.db, &tid.to_string(), pid).await;
        period_items.push(json!({
            "id": pid.to_string(),
            "kind": p.try_get::<String, _>("kind").unwrap_or_default(),
            "startsAt": p.try_get::<Option<chrono::DateTime<Utc>>, _>("starts_at").ok().flatten().map(|d| d.to_rfc3339()),
            "endsAt": p.try_get::<Option<chrono::DateTime<Utc>>, _>("ends_at").ok().flatten().map(|d| d.to_rfc3339()),
            "quotaTotal": p.try_get::<Option<i32>, _>("quota_total").ok().flatten(),
            "used": used,
            "sourceOrderId": p.try_get::<Option<Uuid>, _>("source_order_id").ok().flatten().map(|u| u.to_string()),
        }));
    }
    let orders = list_orders_for(pool_ref(&state), tid).await?;
    let users = sqlx::query(
        "SELECT id, username, name, role, status, must_change_password, last_login_at FROM admin_users WHERE tenant_id = $1 ORDER BY created_at ASC",
    )
    .bind(tid)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    let user_items: Vec<Value> = users
        .iter()
        .map(|u| {
            json!({
                "id": u.try_get::<Uuid, _>("id").map(|x| x.to_string()).unwrap_or_default(),
                "username": u.try_get::<String, _>("username").unwrap_or_default(),
                "name": u.try_get::<String, _>("name").unwrap_or_default(),
                "role": u.try_get::<String, _>("role").unwrap_or_default(),
                "status": u.try_get::<String, _>("status").unwrap_or_default(),
                "mustChangePassword": u.try_get::<Option<bool>, _>("must_change_password").ok().flatten().unwrap_or(false),
                "lastLoginAt": u.try_get::<Option<chrono::DateTime<Utc>>, _>("last_login_at").ok().flatten().map(|d| d.to_rfc3339()),
            })
        })
        .collect();
    let sites = sqlx::query(
        "SELECT id, site_key, name, status, service_status, allowed_domains, widget_last_seen_at, widget_last_origin
         FROM sites WHERE tenant_id = $1 ORDER BY created_at ASC",
    )
    .bind(tid)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    let site_items: Vec<Value> = sites
        .iter()
        .map(|s| {
            json!({
                "id": s.try_get::<Uuid, _>("id").map(|x| x.to_string()).unwrap_or_default(),
                "siteKey": s.try_get::<String, _>("site_key").unwrap_or_default(),
                "name": s.try_get::<String, _>("name").unwrap_or_default(),
                "status": s.try_get::<String, _>("status").unwrap_or_default(),
                "serviceStatus": s.try_get::<String, _>("service_status").unwrap_or_default(),
                "allowedDomains": s.try_get::<Option<Vec<String>>, _>("allowed_domains").ok().flatten().unwrap_or_default(),
                "lastSeenAt": s.try_get::<Option<chrono::DateTime<Utc>>, _>("widget_last_seen_at").ok().flatten().map(|d| d.to_rfc3339()),
                "lastOrigin": s.try_get::<Option<String>, _>("widget_last_origin").ok().flatten(),
            })
        })
        .collect();
    let audits = sqlx::query(
        "SELECT action, summary, actor_label, created_at FROM audit_logs
         WHERE tenant_id = $1::uuid OR (meta_json->>'tenantId') = $2
         ORDER BY created_at DESC LIMIT 30",
    )
    .bind(platform_tenant_id())
    .bind(&id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    let audit_items: Vec<Value> = audits
        .iter()
        .map(|a| {
            json!({
                "action": a.try_get::<String, _>("action").unwrap_or_default(),
                "summary": a.try_get::<String, _>("summary").unwrap_or_default(),
                "actorLabel": a.try_get::<String, _>("actor_label").unwrap_or_default(),
                "createdAt": a.try_get::<Option<chrono::DateTime<Utc>>, _>("created_at").ok().flatten().map(|d| d.to_rfc3339()),
            })
        })
        .collect();
    let sub_row = sqlx::query(
        "SELECT renewal_price_cents, included_conversations_per_period, daily_conversation_limit, currency
         FROM subscriptions WHERE tenant_id = $1",
    )
    .bind(tid)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();
    let (price, per_period, daily_limit) = match sub_row {
        Some(r) => (
            r.try_get::<Option<i32>, _>("renewal_price_cents").ok().flatten().unwrap_or(0),
            r.try_get::<Option<i32>, _>("included_conversations_per_period").ok().flatten(),
            r.try_get::<Option<i32>, _>("daily_conversation_limit").ok().flatten(),
        ),
        None => (0, None, None),
    };
    Ok(Json(json!({
        "item": {
            "id": id,
            "name": row.try_get::<String, _>("name").unwrap_or_default(),
            "companyName": row.try_get::<Option<String>, _>("company_name").ok().flatten(),
            "contactName": row.try_get::<Option<String>, _>("contact_name").ok().flatten(),
            "contactPhone": row.try_get::<Option<String>, _>("contact_phone").ok().flatten(),
            "tenantStatus": row.try_get::<String, _>("status").unwrap_or_default(),
            "suspendNoticeText": row.try_get::<String, _>("suspend_notice_text").unwrap_or_default(),
            "notes": row.try_get::<String, _>("notes").unwrap_or_default(),
            "activatedAt": row.try_get::<Option<chrono::DateTime<Utc>>, _>("activated_at").ok().flatten().map(|d| d.to_rfc3339()),
            "status": info.get("status").cloned().unwrap_or(Value::Null),
            "serviceStatus": info.get("serviceStatus").cloned().unwrap_or(Value::Null),
            "warningLevel": info.get("warningLevel").cloned().unwrap_or(Value::Null),
            "summary": info.get("summary").cloned().unwrap_or(Value::Null),
            "terms": {
                "renewalPriceCents": price,
                "includedConversationsPerPeriod": per_period,
                "dailyConversationLimit": daily_limit,
            },
            "periods": period_items,
            "orders": orders,
            "users": user_items,
            "sites": site_items,
            "audits": audit_items,
        }
    })))
}

fn pool_ref(state: &Arc<AppState>) -> &PgPool {
    &state.db
}

async fn patch_customer(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let tid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的客户 ID".into()))?;
    let v = parse_body(&body)?;
    let notes = v.get("notes").and_then(|x| x.as_str());
    let notice = v.get("suspendNoticeText").and_then(|x| x.as_str());
    let res = sqlx::query(
        "UPDATE tenants SET
            notes = COALESCE($2, notes),
            suspend_notice_text = COALESCE($3, suspend_notice_text)
         WHERE id = $1 AND kind = 'customer'",
    )
    .bind(tid)
    .bind(notes)
    .bind(notice)
    .execute(&state.db)
    .await
    .map_err(internal)?;
    if res.rows_affected() == 0 {
        return Err(ApiError::NotFound("客户不存在".into()));
    }
    let mut changes: Vec<&str> = Vec::new();
    if let Some(price) = v.get("renewalPriceCents").and_then(|x| x.as_i64()) {
        sqlx::query("UPDATE subscriptions SET renewal_price_cents = $2, updated_at = NOW() WHERE tenant_id = $1")
            .bind(tid)
            .bind(price as i32)
            .execute(&state.db)
            .await
            .map_err(internal)?;
        changes.push("renewalPriceCents");
    }
    if let Some(inc) = v.get("includedConversationsPerPeriod") {
        let val: Option<i32> = if inc.is_null() {
            None
        } else {
            inc.as_i64().map(|x| x as i32)
        };
        sqlx::query("UPDATE subscriptions SET included_conversations_per_period = $2, updated_at = NOW() WHERE tenant_id = $1")
            .bind(tid)
            .bind(val)
            .execute(&state.db)
            .await
            .map_err(internal)?;
        changes.push("includedConversationsPerPeriod");
    }
    if let Some(daily) = v.get("dailyConversationLimit") {
        let val: Option<i32> = if daily.is_null() {
            None
        } else {
            daily.as_i64().map(|x| x as i32)
        };
        sqlx::query("UPDATE subscriptions SET daily_conversation_limit = $2, updated_at = NOW() WHERE tenant_id = $1")
            .bind(tid)
            .bind(val)
            .execute(&state.db)
            .await
            .map_err(internal)?;
        changes.push("dailyConversationLimit");
    }
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "platform.customer_updated",
        "tenant",
        Some(&id),
        "更新客户信息/续费条款",
        Some(&json!({ "tenantId": id, "changes": changes })),
        None,
    )
    .await;
    Ok(Json(json!({ "ok": true })))
}

async fn suspend_customer(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let tid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的客户 ID".into()))?;
    let res = sqlx::query("UPDATE tenants SET status = 'suspended' WHERE id = $1 AND kind = 'customer'")
        .bind(tid)
        .execute(&state.db)
        .await
        .map_err(internal)?;
    if res.rows_affected() == 0 {
        return Err(ApiError::NotFound("客户不存在".into()));
    }
    billing::recompute_service_status(&state.db, &id).await;
    crate::realtime::emit_billing_updated(&id, json!({ "refresh": true, "serviceStatus": "suspended" }));
    crate::realtime::emit_platform_event(json!({ "event": "tenant:suspended", "tenantId": id, "serviceStatus": "suspended" }));
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "platform.customer_suspended",
        "tenant",
        Some(&id),
        "平台暂停客户租户",
        Some(&json!({ "tenantId": id })),
        None,
    )
    .await;
    Ok(Json(json!({ "ok": true, "serviceStatus": "suspended" })))
}

async fn resume_customer(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let tid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的客户 ID".into()))?;
    let res = sqlx::query("UPDATE tenants SET status = 'active' WHERE id = $1 AND kind = 'customer'")
        .bind(tid)
        .execute(&state.db)
        .await
        .map_err(internal)?;
    if res.rows_affected() == 0 {
        return Err(ApiError::NotFound("客户不存在".into()));
    }
    billing::recompute_service_status(&state.db, &id).await;
    let eval = billing::evaluate_service_status(&state.db, &id).await;
    crate::realtime::emit_billing_updated(&id, json!({ "refresh": true, "serviceStatus": eval }));
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "platform.customer_resumed",
        "tenant",
        Some(&id),
        "平台恢复客户租户",
        Some(&json!({ "tenantId": id })),
        None,
    )
    .await;
    Ok(Json(json!({ "ok": true, "serviceStatus": eval })))
}

async fn quota_adjust(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let tid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的客户 ID".into()))?;
    let v = parse_body(&body)?;
    let delta = v.get("delta").and_then(|x| x.as_i64()).unwrap_or(0);
    let reason = v.get("reason").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if delta == 0 {
        return Err(ApiError::BadRequest("请填写非零的调整数量".into()));
    }
    if reason.is_empty() {
        return Err(ApiError::BadRequest("调整额度必须填写原因".into()));
    }
    let mut tx = state.db.begin().await.map_err(internal)?;
    let _locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM subscriptions WHERE tenant_id = $1 FOR UPDATE",
    )
    .bind(tid)
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    let period = sqlx::query(
        "SELECT id, quota_total FROM billing_periods
         WHERE tenant_id = $1 AND starts_at <= NOW() AND (ends_at IS NULL OR ends_at > NOW())
         ORDER BY starts_at DESC LIMIT 1 FOR UPDATE",
    )
    .bind(tid)
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    let Some(period) = period else {
        let _ = tx.rollback().await;
        return Err(ApiError::BadRequest("当前没有生效中的账期".into()));
    };
    let pid: Uuid = period.try_get("id").unwrap_or_default();
    let quota: Option<i32> = period.try_get("quota_total").ok().flatten();
    let Some(quota) = quota else {
        let _ = tx.rollback().await;
        return Err(ApiError::BadRequest("当前账期不限量，无需调整".into()));
    };
    let new_quota = (quota as i64 + delta).max(0) as i32;
    sqlx::query("UPDATE billing_periods SET quota_total = $2 WHERE id = $1")
        .bind(pid)
        .bind(new_quota)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    billing::recompute_service_status(&state.db, &id).await;
    let eval = billing::evaluate_service_status(&state.db, &id).await;
    crate::realtime::emit_billing_updated(&id, json!({ "refresh": true, "serviceStatus": eval }));
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "billing.quota_adjusted",
        "tenant",
        Some(&id),
        &format!("调整账期额度 {delta:+}（{reason}）"),
        Some(&json!({ "tenantId": id, "periodId": pid.to_string(), "delta": delta, "reason": reason, "quotaTotal": new_quota })),
        None,
    )
    .await;
    Ok(Json(json!({
        "ok": true,
        "periodId": pid.to_string(),
        "quotaTotal": new_quota,
        "serviceStatus": eval,
    })))
}

async fn reconcile_customer(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let tid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的客户 ID".into()))?;
    billing::recompute_service_status(&state.db, &id).await;
    let eval = billing::evaluate_service_status(&state.db, &id).await;
    let summary = billing::billing_summary(&state.db, &id).await.map_err(internal)?;
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "billing.reconciled",
        "tenant",
        Some(&id),
        "按流水对账重算投影",
        Some(&json!({ "tenantId": id })),
        None,
    )
    .await;
    Ok(Json(json!({ "ok": true, "serviceStatus": eval, "summary": summary })))
}

async fn platform_reset_user_password(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((id, user_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let tid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的客户 ID".into()))?;
    let uid = Uuid::parse_str(&user_id).map_err(|_| ApiError::BadRequest("无效的用户 ID".into()))?;
    let user = sqlx::query(
        "SELECT id, username FROM admin_users WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(uid)
    .bind(tid)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let Some(user) = user else {
        return Err(ApiError::NotFound("成员不存在".into()));
    };
    let username: String = user.try_get("username").unwrap_or_default();
    let password = gen_password();
    sqlx::query(
        "UPDATE admin_users SET password_hash = $2, password_updated_at = NOW(), must_change_password = TRUE, updated_at = NOW() WHERE id = $1",
    )
    .bind(uid)
    .bind(hash_password(&password))
    .execute(&state.db)
    .await
    .map_err(internal)?;
    crate::realtime::disconnect_user(&user_id);
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "platform.customer_user_password_reset",
        "tenant",
        Some(&id),
        &format!("重置客户成员 {username} 密码"),
        Some(&json!({ "tenantId": id, "userId": user_id })),
        None,
    )
    .await;
    Ok(Json(json!({ "ok": true, "username": username, "temporaryPassword": password })))
}

// ---------------------------------------------------------------------------
// Orders & payments
// ---------------------------------------------------------------------------

fn order_json(r: &sqlx::postgres::PgRow) -> Value {
    json!({
        "id": r.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
        "orderNo": r.try_get::<String, _>("order_no").unwrap_or_default(),
        "kind": r.try_get::<String, _>("kind").unwrap_or_default(),
        "amountCents": r.try_get::<Option<i32>, _>("amount_cents").ok().flatten().unwrap_or(0),
        "currency": r.try_get::<String, _>("currency").unwrap_or_else(|_| "CNY".into()),
        "periodMonths": r.try_get::<Option<i32>, _>("period_months").ok().flatten(),
        "includedConversations": r.try_get::<Option<i32>, _>("included_conversations").ok().flatten(),
        "extendDays": r.try_get::<Option<i32>, _>("extend_days").ok().flatten(),
        "targetPeriodId": r.try_get::<Option<Uuid>, _>("target_period_id").ok().flatten().map(|u| u.to_string()),
        "status": r.try_get::<String, _>("status").unwrap_or_default(),
        "payerNote": r.try_get::<String, _>("payer_note").unwrap_or_default(),
        "paidReportedAt": r.try_get::<Option<chrono::DateTime<Utc>>, _>("paid_reported_at").ok().flatten().map(|d| d.to_rfc3339()),
        "confirmedAt": r.try_get::<Option<chrono::DateTime<Utc>>, _>("confirmed_at").ok().flatten().map(|d| d.to_rfc3339()),
        "confirmNote": r.try_get::<String, _>("confirm_note").unwrap_or_default(),
        "createdAt": r.try_get::<Option<chrono::DateTime<Utc>>, _>("created_at").ok().flatten().map(|d| d.to_rfc3339()),
    })
}

async fn next_order_no(pool: &PgPool, state: &AppState) -> String {
    let now = Utc::now();
    let ymd = format!("{:04}{:02}{:02}", now.year(), now.month(), now.day());
    let mut seq: i64 = 0;
    if let Some(mut redis) = state.redis.clone() {
        let key = format!("saas:order:seq:{ymd}");
        seq = redis::cmd("INCR")
            .arg(&key)
            .query_async(&mut redis)
            .await
            .unwrap_or(0);
        let _: Result<i64, _> = redis::cmd("EXPIRE")
            .arg(&key)
            .arg(172800)
            .query_async(&mut redis)
            .await;
    }
    if seq <= 0 {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM payment_orders WHERE order_no LIKE $1",
        )
        .bind(format!("SO-{ymd}-%"))
        .fetch_one(pool)
        .await
        .unwrap_or(0);
        seq = count + 1;
    }
    format!("SO-{ymd}-{seq:04}")
}

async fn list_orders_for(pool: &PgPool, tenant_id: Uuid) -> Result<Vec<Value>, ApiError> {
    let rows = sqlx::query(
        "SELECT * FROM payment_orders WHERE tenant_id = $1 ORDER BY created_at DESC LIMIT 100",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    Ok(rows.iter().map(order_json).collect())
}

async fn list_my_orders(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let actor = owner_auth(&state, &headers, &peer).await?;
    let tid = Uuid::parse_str(&actor.tenant_id).map_err(|_| ApiError::Internal("invalid tenant".into()))?;
    let items = list_orders_for(&state.db, tid).await?;
    Ok(Json(json!({ "items": items })))
}

async fn create_my_order(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = owner_auth(&state, &headers, &peer).await?;
    let v = parse_body(&body)?;
    let kind = v.get("kind").and_then(|x| x.as_str()).unwrap_or("renewal");
    if kind != "renewal" {
        return Err(ApiError::BadRequest("客户仅可创建续费订单，加购/延期请联系平台".into()));
    }
    let tid = Uuid::parse_str(&actor.tenant_id).map_err(|_| ApiError::Internal("invalid tenant".into()))?;
    // Existing open renewal order?
    let existing = sqlx::query(
        "SELECT * FROM payment_orders WHERE tenant_id = $1 AND kind = 'renewal' AND status IN ('pending_payment','paid_reported') ORDER BY created_at DESC LIMIT 1",
    )
    .bind(tid)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    if let Some(o) = existing {
        return Ok(Json(json!({ "item": order_json(&o) })));
    }
    let sub = sqlx::query(
        "SELECT renewal_price_cents, included_conversations_per_period FROM subscriptions WHERE tenant_id = $1",
    )
    .bind(tid)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let Some(sub) = sub else {
        return Err(ApiError::BadRequest("订阅不存在，请联系平台".into()));
    };
    let price: i32 = sub.try_get::<Option<i32>, _>("renewal_price_cents").ok().flatten().unwrap_or(0);
    let included: Option<i32> = sub
        .try_get::<Option<i32>, _>("included_conversations_per_period")
        .ok()
        .flatten();
    let order_no = next_order_no(&state.db, &state).await;
    let row = sqlx::query(
        "INSERT INTO payment_orders (tenant_id, order_no, kind, amount_cents, period_months, included_conversations, status, created_by_type, created_by_id)
         VALUES ($1, $2, 'renewal', $3, 12, $4, 'pending_payment', 'customer', $5)
         ON CONFLICT DO NOTHING
         RETURNING *",
    )
    .bind(tid)
    .bind(&order_no)
    .bind(price)
    .bind(included)
    .bind(&actor.actor_id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    match row {
        Some(r) => Ok(Json(json!({ "item": order_json(&r) }))),
        None => {
            let existing = sqlx::query(
                "SELECT * FROM payment_orders WHERE tenant_id = $1 AND kind = 'renewal' AND status IN ('pending_payment','paid_reported') ORDER BY created_at DESC LIMIT 1",
            )
            .bind(tid)
            .fetch_optional(&state.db)
            .await
            .map_err(internal)?;
            match existing {
                Some(o) => Ok(Json(json!({ "item": order_json(&o) }))),
                None => Err(ApiError::Internal("订单创建失败".into())),
            }
        }
    }
}

async fn report_paid_impl(
    pool: &PgPool,
    tenant_id: Uuid,
    order_id: Uuid,
    payer_note: &str,
    by_platform: bool,
) -> Result<Value, ApiError> {
    let row = sqlx::query(
        "SELECT * FROM payment_orders WHERE id = $1 AND tenant_id = $2",
    )
    .bind(order_id)
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("订单不存在".into()));
    };
    let status: String = row.try_get("status").unwrap_or_default();
    match status.as_str() {
        "pending_payment" => {
            let updated = sqlx::query(
                "UPDATE payment_orders
                 SET status = 'paid_reported', payer_note = $2, paid_reported_at = NOW(), updated_at = NOW()
                 WHERE id = $1 AND status = 'pending_payment'
                 RETURNING *",
            )
            .bind(order_id)
            .bind(payer_note)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
            let Some(updated) = updated else {
                return Err(ApiError::Coded {
                    status: StatusCode::CONFLICT,
                    code: "ORDER_STATE_CHANGED".into(),
                    message: "订单状态已变化，请刷新后重试".into(),
                });
            };
            if !by_platform {
                crate::realtime::emit_platform_event(json!({
                    "event": "order:paid_reported",
                    "orderId": order_id.to_string(),
                    "tenantId": tenant_id.to_string(),
                    "orderNo": updated.try_get::<String, _>("order_no").unwrap_or_default(),
                    "amountCents": updated.try_get::<Option<i32>, _>("amount_cents").ok().flatten().unwrap_or(0),
                }));
            }
            Ok(order_json(&updated))
        }
        "paid_reported" => Ok(order_json(&row)),
        other => Err(ApiError::Coded {
            status: StatusCode::CONFLICT,
            code: "ORDER_STATE_INVALID".into(),
            message: format!("订单当前状态不可报告付款：{other}"),
        }),
    }
}

async fn report_paid(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = owner_auth(&state, &headers, &peer).await?;
    let tid = Uuid::parse_str(&actor.tenant_id).map_err(|_| ApiError::Internal("invalid tenant".into()))?;
    let order_id = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的订单 ID".into()))?;
    let v = parse_body(&body)?;
    let note = v.get("payerNote").and_then(|x| x.as_str()).unwrap_or("").trim().chars().take(200).collect::<String>();
    let item = report_paid_impl(&state.db, tid, order_id, &note, false).await?;
    Ok(Json(json!({ "item": item })))
}

async fn platform_report_paid(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let order_id = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的订单 ID".into()))?;
    let v = parse_body(&body)?;
    let note = v.get("payerNote").and_then(|x| x.as_str()).unwrap_or("平台代登记").to_string();
    let row = sqlx::query("SELECT tenant_id FROM payment_orders WHERE id = $1")
        .bind(order_id)
        .fetch_optional(&state.db)
        .await
        .map_err(internal)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("订单不存在".into()));
    };
    let tid: Uuid = row.try_get("tenant_id").map_err(internal)?;
    let item = report_paid_impl(&state.db, tid, order_id, &note, true).await?;
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "billing.payment_reported_by_platform",
        "order",
        Some(&id),
        "平台代客户登记付款",
        Some(&json!({ "tenantId": tid.to_string() })),
        None,
    )
    .await;
    Ok(Json(json!({ "item": item })))
}

async fn platform_create_order(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let tid = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的客户 ID".into()))?;
    let v = parse_body(&body)?;
    let kind = v.get("kind").and_then(|x| x.as_str()).unwrap_or("renewal");
    if !["renewal", "quota_pack", "trial_extension"].contains(&kind) {
        return Err(ApiError::BadRequest("无效的订单类型".into()));
    }
    let amount_cents = v.get("amountCents").and_then(|x| x.as_i64()).unwrap_or(0);
    if amount_cents < 0 {
        return Err(ApiError::BadRequest("金额不能为负数".into()));
    }
    let period_months = v.get("periodMonths").and_then(|x| x.as_i64()).map(|x| x as i32).or_else(|| if kind == "renewal" { Some(12) } else { None });
    let included = v.get("includedConversations").and_then(|x| x.as_i64()).map(|x| x as i32);
    let extend_days = v.get("extendDays").and_then(|x| x.as_i64()).map(|x| x as i32);
    let target_period_id = match v.get("targetPeriodId").and_then(|x| x.as_str()) {
        Some(s) if !s.is_empty() => Some(Uuid::parse_str(s).map_err(|_| ApiError::BadRequest("无效的目标账期".into()))?),
        _ => None,
    };
    if matches!(kind, "quota_pack" | "trial_extension") {
        let Some(tp) = target_period_id else {
            return Err(ApiError::BadRequest("加购与延期订单必须绑定目标账期".into()));
        };
        let owned: Option<Uuid> = sqlx::query_scalar("SELECT id FROM billing_periods WHERE id = $1 AND tenant_id = $2")
            .bind(tp)
            .bind(tid)
            .fetch_optional(&state.db)
            .await
            .map_err(internal)?;
        if owned.is_none() {
            return Err(ApiError::BadRequest("目标账期不属于该客户".into()));
        }
    }
    if kind == "renewal" {
        let included = included.or_else(|| None);
        let _ = included;
    }
    let order_no = next_order_no(&state.db, &state).await;
    let row = sqlx::query(
        "INSERT INTO payment_orders (tenant_id, order_no, kind, amount_cents, period_months, included_conversations, extend_days, target_period_id, status, created_by_type, created_by_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending_payment', 'platform', $9)
         RETURNING *",
    )
    .bind(tid)
    .bind(&order_no)
    .bind(kind)
    .bind(amount_cents as i32)
    .bind(period_months)
    .bind(included)
    .bind(extend_days)
    .bind(target_period_id)
    .bind(&actor.actor_id)
    .fetch_one(&state.db)
    .await
    .map_err(internal)?;
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "billing.order_created",
        "order",
        Some(&order_no),
        &format!("平台代客创建订单（{kind}）"),
        Some(&json!({ "tenantId": id, "kind": kind, "amountCents": amount_cents })),
        None,
    )
    .await;
    Ok(Json(json!({ "item": order_json(&row) })))
}

async fn cancel_order(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let order_id = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的订单 ID".into()))?;
    let v = parse_body(&body)?;
    let reason = v.get("reason").and_then(|x| x.as_str()).unwrap_or("").trim().chars().take(200).collect::<String>();
    let row = sqlx::query(
        "UPDATE payment_orders SET status = 'cancelled', confirm_note = $2, updated_at = NOW()
         WHERE id = $1 AND status IN ('pending_payment','paid_reported')
         RETURNING *",
    )
    .bind(order_id)
    .bind(&reason)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    let Some(row) = row else {
        let exists: Option<String> = sqlx::query_scalar("SELECT status FROM payment_orders WHERE id = $1")
            .bind(order_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
        return match exists {
            None => Err(ApiError::NotFound("订单不存在".into())),
            Some(st) => Err(ApiError::Coded {
                status: StatusCode::CONFLICT,
                code: "ORDER_STATE_INVALID".into(),
                message: format!("订单当前状态不可取消：{st}"),
            }),
        };
    };
    let tid: Uuid = row.try_get("tenant_id").unwrap_or_default();
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "billing.order_cancelled",
        "order",
        Some(&id),
        "取消订单",
        Some(&json!({ "tenantId": tid.to_string(), "reason": reason })),
        None,
    )
    .await;
    Ok(Json(json!({ "item": order_json(&row) })))
}

async fn confirm_order(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = ops_auth(&state, &headers, &peer, &["ops:write"]).await?;
    let order_id = Uuid::parse_str(&id).map_err(|_| ApiError::BadRequest("无效的订单 ID".into()))?;
    let v = parse_body(&body)?;
    let note = v.get("note").and_then(|x| x.as_str()).unwrap_or("").trim().chars().take(200).collect::<String>();

    let mut tx = state.db.begin().await.map_err(internal)?;
    let order = sqlx::query("SELECT * FROM payment_orders WHERE id = $1 FOR UPDATE")
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;
    let Some(order) = order else {
        let _ = tx.rollback().await;
        return Err(ApiError::NotFound("订单不存在".into()));
    };
    let tenant_id: Uuid = order.try_get("tenant_id").map_err(internal)?;
    let status: String = order.try_get("status").unwrap_or_default();
    if status == "paid" {
        let _ = tx.rollback().await;
        return Ok(Json(json!({ "item": order_json(&order), "idempotent": true })));
    }
    if status == "cancelled" {
        let _ = tx.rollback().await;
        return Err(ApiError::Coded {
            status: StatusCode::CONFLICT,
            code: "ORDER_CANCELLED".into(),
            message: "订单已取消，无法确认到账".into(),
        });
    }
    if status != "paid_reported" {
        let _ = tx.rollback().await;
        return Err(ApiError::BadRequest("请先登记付款报告后再确认到账".into()));
    }
    // Lock subscription row to serialize period scheduling.
    let _locked: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM subscriptions WHERE tenant_id = $1 FOR UPDATE",
    )
    .bind(tenant_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    let kind: String = order.try_get("kind").unwrap_or_default();
    let snap_included: Option<i32> = order.try_get::<Option<i32>, _>("included_conversations").ok().flatten();
    let months: i32 = order.try_get::<Option<i32>, _>("period_months").ok().flatten().unwrap_or(12);
    let extend_days: Option<i32> = order.try_get::<Option<i32>, _>("extend_days").ok().flatten();
    let target_period: Option<Uuid> = order.try_get::<Option<Uuid>, _>("target_period_id").ok().flatten();

    match kind.as_str() {
        "renewal" => {
            let has_annual: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM billing_periods WHERE tenant_id = $1 AND kind = 'annual' LIMIT 1",
            )
            .bind(tenant_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
            if has_annual.is_none() {
                // First conversion: end the trial at NOW() and gift unused trial quota into the first year.
                let trial = sqlx::query(
                    "SELECT id, quota_total FROM billing_periods WHERE tenant_id = $1 AND kind = 'trial' FOR UPDATE",
                )
                .bind(tenant_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(internal)?;
                let mut gift: Option<i64> = None;
                if let Some(t) = &trial {
                    let tid: Uuid = t.try_get("id").unwrap_or_default();
                    let qtotal: Option<i32> = t.try_get("quota_total").ok().flatten();
                    let used = billing::period_used(&state.db, &tenant_id.to_string(), tid).await;
                    gift = qtotal.map(|q| (q as i64 - used).max(0));
                    sqlx::query(
                        "UPDATE billing_periods SET ends_at = GREATEST(starts_at + INTERVAL '1 second', NOW()) WHERE id = $1 AND (ends_at IS NULL OR ends_at > NOW())",
                    )
                    .bind(tid)
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
                }
                let quota: Option<i32> = match snap_included {
                    None => None,
                    Some(q) => Some((q as i64 + gift.unwrap_or(0)) as i32),
                };
                sqlx::query(
                    "INSERT INTO billing_periods (id, tenant_id, kind, starts_at, ends_at, quota_total, source_order_id)
                     VALUES (gen_random_uuid(), $1, 'annual', NOW(), NOW() + ($2 || ' months')::interval, $3, $4)",
                )
                .bind(tenant_id)
                .bind(months)
                .bind(quota)
                .bind(order_id)
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
            } else {
                let latest_end: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
                    "SELECT MAX(ends_at) FROM billing_periods WHERE tenant_id = $1 AND kind = 'annual'",
                )
                .bind(tenant_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(internal)?;
                sqlx::query(
                    "INSERT INTO billing_periods (id, tenant_id, kind, starts_at, ends_at, quota_total, source_order_id)
                     VALUES (gen_random_uuid(), $1, 'annual', GREATEST(NOW(), COALESCE($2, NOW())), GREATEST(NOW(), COALESCE($2, NOW())) + ($3 || ' months')::interval, $4, $5)",
                )
                .bind(tenant_id)
                .bind(latest_end)
                .bind(months)
                .bind(snap_included)
                .bind(order_id)
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
            }
        }
        "quota_pack" => {
            let Some(tp) = target_period else {
                let _ = tx.rollback().await;
                return Err(ApiError::BadRequest("加购订单缺少目标账期".into()));
            };
            let add = snap_included.unwrap_or(0) as i64;
            let res = sqlx::query(
                "UPDATE billing_periods SET quota_total = COALESCE(quota_total, 0) + $3
                 WHERE id = $1 AND tenant_id = $2 AND quota_total IS NOT NULL",
            )
            .bind(tp)
            .bind(tenant_id)
            .bind(add as i32)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            if res.rows_affected() == 0 {
                let _ = tx.rollback().await;
                return Err(ApiError::BadRequest("目标账期不存在或为不限量".into()));
            }
        }
        "trial_extension" => {
            let Some(tp) = target_period else {
                let _ = tx.rollback().await;
                return Err(ApiError::BadRequest("延期订单缺少目标账期".into()));
            };
            let has_annual: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM billing_periods WHERE tenant_id = $1 AND kind = 'annual' LIMIT 1",
            )
            .bind(tenant_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
            let res = if has_annual.is_some() {
                None
            } else {
                Some(
                    sqlx::query(
                        "UPDATE billing_periods SET ends_at = ends_at + ($3 || ' days')::interval
                         WHERE id = $1 AND tenant_id = $2 AND kind = 'trial' AND ends_at IS NOT NULL AND ends_at > NOW()",
                    )
                    .bind(tp)
                    .bind(tenant_id)
                    .bind(extend_days.unwrap_or(0))
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?,
                )
            };
            match res {
                Some(r) if r.rows_affected() > 0 => {}
                _ => {
                    let _ = tx.rollback().await;
                    return Err(ApiError::BadRequest("该客户已转正式或目标账期不适用延长试用，请交运营核对".into()));
                }
            }
        }
        other => {
            let _ = tx.rollback().await;
            return Err(ApiError::BadRequest(format!("未知订单类型：{other}")));
        }
    }

    let updated = sqlx::query(
        "UPDATE payment_orders SET status = 'paid', confirmed_at = NOW(), confirmed_by = $2::uuid, confirm_note = $3, updated_at = NOW()
         WHERE id = $1 AND status = 'paid_reported'
         RETURNING *",
    )
    .bind(order_id)
    .bind(&actor.actor_id)
    .bind(&note)
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    let Some(updated) = updated else {
        let _ = tx.rollback().await;
        return Err(ApiError::Coded {
            status: StatusCode::CONFLICT,
            code: "ORDER_STATE_CHANGED".into(),
            message: "订单状态已变化，请刷新后重试".into(),
        });
    };
    tx.commit().await.map_err(internal)?;
    let tid_s = tenant_id.to_string();
    billing::recompute_service_status(&state.db, &tid_s).await;
    let eval = billing::evaluate_service_status(&state.db, &tid_s).await;
    crate::realtime::emit_billing_updated(&tid_s, json!({ "refresh": true, "serviceStatus": eval }));
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "billing.order_confirmed",
        "order",
        Some(&id),
        &format!("确认订单 {} 到账（{kind}）", updated.try_get::<String, _>("order_no").unwrap_or_default()),
        Some(&json!({ "tenantId": tid_s, "orderNo": updated.try_get::<String, _>("order_no").unwrap_or_default(), "amountCents": updated.try_get::<Option<i32>, _>("amount_cents").ok().flatten().unwrap_or(0) })),
        None,
    )
    .await;
    Ok(Json(json!({ "item": order_json(&updated), "serviceStatus": eval })))
}

// Silence unused-helper warnings (kept for future platform modules).
#[allow(dead_code)]
fn _unused_platform(_: PlatformActor) {}
