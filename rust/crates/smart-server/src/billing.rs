//! SaaS billing core: periods (entitlement), immutable usage ledger, service status
//! evaluation, chat gate and usage recording.
//!
//! Rules (see docs/superpowers/specs/2026-12-28-saas-multi-tenant-platform-design.md):
//! - `billing_periods` decides entitlement, `billing_usage` decides consumed;
//!   `subscriptions` counters and `sites.service_status` are projections only.
//! - Status is evaluated with database NOW() at every admission:
//!   tenant not active -> suspended; no period covering now -> expired;
//!   limited quota and period usage >= quota -> quota_exhausted; else ok.
//! - Platform tenant sites are exempt; a customer tenant without a subscription
//!   row is a data anomaly -> reject model requests and alert.
//! - One conversation is billed once (first successful model reply) and is attributed
//!   to the period that was active at admission.

use crate::auth::require_auth;
use crate::error::ApiError;
use crate::state::AppState;
use crate::tenant::platform_tenant_id;
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/v1/billing/summary", get(billing_summary_handler))
}

// ---------------------------------------------------------------------------
// Platform settings (defaults merged with platform_settings row)
// ---------------------------------------------------------------------------

pub fn default_platform_settings() -> Value {
    json!({
        "serviceName": "AIChat 智能客服",
        "servicePhone": "",
        "alipayQrPath": "",
        "alipayAccountName": "",
        "defaultTrialQuota": 200,
        "defaultAnnualPriceCents": 980000,
        "defaultTrialDays": Value::Null,
        "applySiteId": Value::Null,
        "applyConfirmText": "已收到您的开通申请！我们将在 1 个工作日内电话联系您确认免费使用次数与年费，请保持手机畅通。",
        "suspendedNoticeText": "智能客服暂时停服，您可以留下联系方式，我们会尽快与您联系。",
        "suspendedNoticeTextPlatform": "在线客服暂时停服，请通过官方热线联系我们。",
        "leadCaptureWhenSuspended": true,
        "blockBackendAiWhenSuspended": true,
        "maxAiTurnsWhenSuspended": 50,
        "renewalGuideText": "请使用支付宝扫码支付，金额与订单一致；付款后点击\"我已完成付款\"，平台核对后通常 1 小时内恢复服务。"
    })
}

pub async fn platform_settings(pool: &PgPool) -> Value {
    let row: Option<Value> =
        sqlx::query_scalar("SELECT settings_json FROM platform_settings WHERE tenant_id = $1::uuid")
            .bind(platform_tenant_id())
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    let mut merged = default_platform_settings();
    if let Some(Value::Object(over)) = row {
        if let Some(base) = merged.as_object_mut() {
            for (k, v) in over {
                base.insert(k, v);
            }
        }
    }
    merged
}

pub fn setting_i64(s: &Value, key: &str, default: i64) -> i64 {
    s.get(key).and_then(|v| v.as_i64()).unwrap_or(default)
}

pub fn setting_bool(s: &Value, key: &str, default: bool) -> bool {
    s.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

pub fn setting_str<'a>(s: &'a Value, key: &str, default: &'a str) -> &'a str {
    s.get(key).and_then(|v| v.as_str()).unwrap_or(default)
}

// ---------------------------------------------------------------------------
// Periods & status
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Period {
    pub id: Uuid,
    pub kind: String,
    pub quota_total: Option<i32>,
    pub starts_at: Option<DateTime<Utc>>,
    pub ends_at: Option<DateTime<Utc>>,
}

async fn current_period(pool: &PgPool, tenant_id: &str) -> Result<Option<Period>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, kind, quota_total, starts_at, ends_at
         FROM billing_periods
         WHERE tenant_id = $1::uuid
           AND starts_at <= NOW()
           AND (ends_at IS NULL OR ends_at > NOW())
         ORDER BY starts_at DESC
         LIMIT 1",
    )
    .bind(tenant_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| Period {
        id: r.try_get("id").unwrap_or_default(),
        kind: r.try_get("kind").unwrap_or_default(),
        quota_total: r.try_get::<Option<i32>, _>("quota_total").ok().flatten(),
        starts_at: r.try_get("starts_at").ok(),
        ends_at: r.try_get("ends_at").ok(),
    }))
}

pub async fn period_used(pool: &PgPool, tenant_id: &str, period_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*)::bigint FROM billing_usage WHERE tenant_id = $1::uuid AND period_id = $2::uuid",
    )
    .bind(tenant_id)
    .bind(period_id.to_string())
    .fetch_one(pool)
    .await
    .unwrap_or(0)
}

async fn tenant_kind_and_status(pool: &PgPool, tenant_id: &str) -> Result<(String, String, bool), sqlx::Error> {
    let row = sqlx::query(
        "SELECT kind, status,
                EXISTS(SELECT 1 FROM subscriptions s WHERE s.tenant_id = tenants.id) AS has_sub
         FROM tenants WHERE id = $1::uuid",
    )
    .bind(tenant_id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(r) => Ok((
            r.try_get::<Option<String>, _>("kind").ok().flatten().unwrap_or_else(|| "customer".into()),
            r.try_get::<Option<String>, _>("status").ok().flatten().unwrap_or_else(|| "active".into()),
            r.try_get::<Option<bool>, _>("has_sub").ok().flatten().unwrap_or(false),
        )),
        None => Ok(("customer".to_string(), "active".to_string(), false)),
    }
}

/// Evaluate service status with database NOW() and the period covering it.
/// Returns one of: ok | quota_exhausted | expired | suspended | no_subscription.
pub async fn evaluate_service_status(pool: &PgPool, tenant_id: &str) -> String {
    if tenant_id == platform_tenant_id() {
        return "ok".to_string();
    }
    let (kind, tenant_status, has_sub) = match tenant_kind_and_status(pool, tenant_id).await {
        Ok(v) => v,
        Err(_) => return "expired".to_string(),
    };
    if kind == "platform" {
        return "ok".to_string();
    }
    if tenant_status != "active" {
        return "suspended".to_string();
    }
    if !has_sub {
        tracing::error!(%tenant_id, "customer tenant has no subscription row; rejecting model requests");
        return "no_subscription".to_string();
    }
    match current_period(pool, tenant_id).await {
        Ok(Some(p)) => {
            if let Some(q) = p.quota_total {
                let used = period_used(pool, tenant_id, p.id).await;
                if used >= q as i64 {
                    return "quota_exhausted".to_string();
                }
            }
            "ok".to_string()
        }
        Ok(None) => "expired".to_string(),
        Err(_) => "expired".to_string(),
    }
}

/// Sync the projection columns (`subscriptions`, `sites.service_status`) from the ledger.
pub async fn recompute_service_status(pool: &PgPool, tenant_id: &str) {
    let (kind, _, has_sub) = match tenant_kind_and_status(pool, tenant_id).await {
        Ok(v) => v,
        Err(_) => return,
    };
    if tenant_id == platform_tenant_id() || kind == "platform" {
        let _ = sqlx::query("UPDATE sites SET service_status = 'ok' WHERE tenant_id = $1::uuid")
            .bind(tenant_id)
            .execute(pool)
            .await;
        return;
    }
    let eval = evaluate_service_status(pool, tenant_id).await;
    let site_status = match eval.as_str() {
        "suspended" | "no_subscription" => "suspended",
        "expired" => "expired",
        "quota_exhausted" => "quota_exhausted",
        _ => "ok",
    };
    if eval != "no_subscription" {
        let _ = sqlx::query("UPDATE sites SET service_status = $2 WHERE tenant_id = $1::uuid")
            .bind(tenant_id)
            .bind(site_status)
            .execute(pool)
            .await;
    }
    if !has_sub {
        return;
    }
    let period = current_period(pool, tenant_id).await.ok().flatten();
    let (trial_total, trial_used, trial_expires, included_total, included_used, period_start, period_end) =
        if let Some(p) = &period {
            let used = period_used(pool, tenant_id, p.id).await as i32;
            if p.kind == "trial" {
                (p.quota_total.unwrap_or(0), used, p.ends_at, None, 0, None, None)
            } else {
                (0, 0, None, p.quota_total, used, p.starts_at, p.ends_at)
            }
        } else {
            (0, 0, None, None, 0, None, None)
        };
    let (sub_status, reason) = match eval.as_str() {
        "ok" => (if period.as_ref().map(|p| p.kind == "trial").unwrap_or(false) { "trial" } else { "active" }, ""),
        "quota_exhausted" => ("suspended", "quota_exhausted"),
        "expired" | "no_subscription" => ("expired", "period_ended"),
        "suspended" => ("suspended", ""),
        _ => ("expired", ""),
    };
    let _ = sqlx::query(
        "UPDATE subscriptions
         SET status = $2,
             suspension_reason = $3,
             trial_quota_total = $4,
             trial_quota_used = $5,
             trial_expires_at = $6,
             included_conversations = $7,
             included_used = $8,
             period_start = $9,
             period_end = $10,
             updated_at = NOW()
         WHERE tenant_id = $1::uuid",
    )
    .bind(tenant_id)
    .bind(sub_status)
    .bind(reason)
    .bind(trial_total)
    .bind(trial_used)
    .bind(trial_expires)
    .bind(included_total)
    .bind(included_used)
    .bind(period_start)
    .bind(period_end)
    .execute(pool)
    .await;
}

/// Backend AI features gate (D16): manual suspension always rejects; billing
/// expiry/exhaustion rejects when `blockBackendAiWhenSuspended` is enabled.
/// Does not block ordinary lead capture.
pub async fn assert_ai_features_available(pool: &PgPool, tenant_id: &str) -> Result<(), ApiError> {
    if tenant_id == platform_tenant_id() {
        return Ok(());
    }
    let eval = evaluate_service_status(pool, tenant_id).await;
    let blocked = match eval.as_str() {
        "suspended" => true,
        "quota_exhausted" | "expired" | "no_subscription" => {
            let settings = platform_settings(pool).await;
            setting_bool(&settings, "blockBackendAiWhenSuspended", true)
        }
        _ => false,
    };
    if blocked {
        return Err(coded(
            axum::http::StatusCode::FORBIDDEN,
            "SUBSCRIPTION_REQUIRED",
            "服务已暂停，续费后可继续使用 AI 功能。您仍可查看报表、编辑文案与管理团队。",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Sweep for tenants without traffic (projection only; display correctness)
// ---------------------------------------------------------------------------

pub async fn sweep_all(pool: &PgPool) {
    let tenants: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM tenants WHERE kind = 'customer' AND status = 'active'",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for t in tenants {
        let before: Option<String> = sqlx::query_scalar(
            "SELECT service_status FROM sites WHERE tenant_id = $1::uuid ORDER BY created_at LIMIT 1",
        )
        .bind(&t)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        recompute_service_status(pool, &t).await;
        let after = evaluate_service_status(pool, &t).await;
        if before.as_deref() != Some(after.as_str()) && after != "ok" {
            crate::realtime::emit_platform_event(json!({
                "event": "tenant:suspended",
                "tenantId": t,
                "serviceStatus": after,
            }));
            crate::realtime::emit_billing_updated(&t, json!({ "refresh": true, "serviceStatus": after }));
        }
    }
}

// ---------------------------------------------------------------------------
// Admission gate
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct ExistingConversation {
    pub billed: bool,
    pub ai_turn_count: i32,
}

fn coded(status: axum::http::StatusCode, code: &str, message: &str) -> ApiError {
    ApiError::Coded {
        status,
        code: code.to_string(),
        message: message.to_string(),
    }
}

/// Check whether a chat request may proceed. Returns the period to book usage into
/// (None for platform tenants and for already-billed continuation conversations).
pub async fn assert_chat_available(
    pool: &PgPool,
    tenant_id: &str,
    existing: Option<ExistingConversation>,
) -> Result<Option<Uuid>, ApiError> {
    if tenant_id == platform_tenant_id() {
        return Ok(None);
    }
    let settings = platform_settings(pool).await;
    let max_turns = setting_i64(&settings, "maxAiTurnsWhenSuspended", 50) as i32;
    let eval = evaluate_service_status(pool, tenant_id).await;
    match eval.as_str() {
        "ok" => {}
        "suspended" => {
            return Err(coded(
                axum::http::StatusCode::FORBIDDEN,
                "TENANT_SUSPENDED",
                "在线客服暂时停服，请稍后再试。",
            ));
        }
        "quota_exhausted" | "expired" | "no_subscription" => {
            let code = if eval == "quota_exhausted" { "QUOTA_EXHAUSTED" } else { "SUBSCRIPTION_EXPIRED" };
            let message = if eval == "quota_exhausted" {
                "智能客服免费/本期对话次数已用完，服务暂时停止，请联系站点管理员续费。"
            } else {
                "智能客服服务已到期，服务暂时停止，请联系站点管理员续费。"
            };
            match existing {
                Some(c) if c.billed => {
                    if c.ai_turn_count >= max_turns {
                        return Err(coded(axum::http::StatusCode::FORBIDDEN, code, message));
                    }
                    // Already-billed conversation may continue without new billing.
                    return Ok(None);
                }
                _ => return Err(coded(axum::http::StatusCode::FORBIDDEN, code, message)),
            }
        }
        _ => {
            return Err(coded(
                axum::http::StatusCode::FORBIDDEN,
                "SUBSCRIPTION_EXPIRED",
                "智能客服服务暂不可用。",
            ));
        }
    }

    let is_new = existing.is_none();
    if is_new {
        // Optional daily conversation limit (anti-abuse).
        let daily_limit: Option<i32> = sqlx::query_scalar(
            "SELECT daily_conversation_limit FROM subscriptions WHERE tenant_id = $1::uuid",
        )
        .bind(tenant_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .flatten();
        if let Some(limit) = daily_limit {
            if limit > 0 {
                let today: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*)::bigint FROM billing_usage
                     WHERE tenant_id = $1::uuid AND billed_at >= date_trunc('day', NOW())",
                )
                .bind(tenant_id)
                .fetch_one(pool)
                .await
                .unwrap_or(0);
                if today >= limit as i64 {
                    return Err(coded(
                        axum::http::StatusCode::FORBIDDEN,
                        "DAILY_LIMIT_REACHED",
                        "今日对话次数已达上限，请明日再试或联系站点管理员。",
                    ));
                }
            }
        }
    }
    match current_period(pool, tenant_id).await {
        Ok(Some(p)) => Ok(Some(p.id)),
        _ => Ok(None),
    }
}

/// Record one usage row for a conversation on its first successful model reply.
/// Idempotent per conversation (`ON CONFLICT DO NOTHING`); degrades silently on
/// storage errors (non-fatal to the reply).
pub async fn record_usage(
    pool: &PgPool,
    tenant_id: &str,
    period_id: Option<&str>,
    conversation_id: &str,
    billable: bool,
    is_sandbox: bool,
) {
    if !billable || is_sandbox || tenant_id == platform_tenant_id() {
        return;
    }
    let Some(pid) = period_id.and_then(|s| Uuid::parse_str(s).ok()) else {
        return;
    };
    let Ok(mut tx) = pool.begin().await else { return };
    let inserted: Result<Option<Uuid>, sqlx::Error> = sqlx::query_scalar(
        "INSERT INTO billing_usage (conversation_id, tenant_id, period_id)
         VALUES ($1::uuid, $2::uuid, $3::uuid)
         ON CONFLICT (conversation_id) DO NOTHING
         RETURNING period_id",
    )
    .bind(conversation_id)
    .bind(tenant_id)
    .bind(pid.to_string())
    .fetch_optional(&mut *tx)
    .await;
    if let Err(err) = &inserted {
        tracing::error!(%err, "billing_usage insert failed");
    }
    if inserted.ok().flatten().is_none() {
        let _ = tx.rollback().await;
        return;
    }
    let _ = sqlx::query(
        "UPDATE conversations
         SET billed_at = COALESCE(billed_at, NOW()),
             subscription_id = (SELECT id FROM subscriptions WHERE tenant_id = $2::uuid)
         WHERE id = $1::uuid AND billed_at IS NULL",
    )
    .bind(conversation_id)
    .bind(tenant_id)
    .execute(&mut *tx)
    .await;
    if tx.commit().await.is_err() {
        return;
    }
    recompute_service_status(pool, tenant_id).await;
    let st = evaluate_service_status(pool, tenant_id).await;
    crate::realtime::emit_billing_updated(tenant_id, json!({ "refresh": true, "serviceStatus": st }));
}

// ---------------------------------------------------------------------------
// Summary endpoint (customer owner only: requires `billing` scope)
// ---------------------------------------------------------------------------

pub async fn billing_summary(pool: &PgPool, tenant_id: &str) -> Result<Value, sqlx::Error> {
    let settings = platform_settings(pool).await;
    let eval = evaluate_service_status(pool, tenant_id).await;
    let period = current_period(pool, tenant_id).await?;
    let (period_kind, quota_total, used, period_start, period_end) = match &period {
        Some(p) => (
            p.kind.clone(),
            p.quota_total,
            period_used(pool, tenant_id, p.id).await,
            p.starts_at,
            p.ends_at,
        ),
        None => (String::new(), None, 0, None, None),
    };
    let sub = sqlx::query(
        "SELECT renewal_price_cents, included_conversations_per_period, currency, daily_conversation_limit,
                status, suspension_reason
         FROM subscriptions WHERE tenant_id = $1::uuid",
    )
    .bind(tenant_id)
    .fetch_optional(pool)
    .await?;
    let (price, per_period, status, reason_text) = match sub {
        Some(r) => (
            r.try_get::<Option<i32>, _>("renewal_price_cents").ok().flatten().unwrap_or(0),
            r.try_get::<Option<i32>, _>("included_conversations_per_period").ok().flatten(),
            r.try_get::<Option<String>, _>("status").ok().flatten().unwrap_or_default(),
            r.try_get::<Option<String>, _>("suspension_reason").ok().flatten().unwrap_or_default(),
        ),
        None => (0, None, String::new(), String::new()),
    };
    let remaining = quota_total.map(|q| (q as i64 - used).max(0));
    let warning = if eval != "ok" {
        "critical"
    } else {
        let soon_by_quota = match quota_total {
            Some(q) if q > 0 => used as f64 >= q as f64 * 0.8 || (q as i64 - used) < 20,
            _ => false,
        };
        let soon_by_time = period_end
            .map(|e| (e - Utc::now()).num_days() <= 7)
            .unwrap_or(false);
        if soon_by_quota || soon_by_time { "soon" } else { "none" }
    };
    let today: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM conversations WHERE tenant_id = $1::uuid AND created_at >= date_trunc('day', NOW())",
    )
    .bind(tenant_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let last7: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM conversations WHERE tenant_id = $1::uuid AND created_at >= NOW() - INTERVAL '7 days'",
    )
    .bind(tenant_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM conversations WHERE tenant_id = $1::uuid")
        .bind(tenant_id)
        .fetch_one(pool)
        .await
        .unwrap_or(0);
    let today_tokens: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(total_tokens), 0)::bigint FROM ai_usage_logs WHERE tenant_id = $1::uuid AND created_at >= date_trunc('day', NOW())",
    )
    .bind(tenant_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);
    let pending: Option<Value> = sqlx::query(
        "SELECT id, order_no, kind, amount_cents, status, created_at FROM payment_orders
         WHERE tenant_id = $1::uuid AND status IN ('pending_payment','paid_reported')
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(tenant_id)
    .fetch_optional(pool)
    .await?
    .map(|r| {
        json!({
            "id": r.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
            "orderNo": r.try_get::<String, _>("order_no").unwrap_or_default(),
            "kind": r.try_get::<String, _>("kind").unwrap_or_default(),
            "amountCents": r.try_get::<Option<i32>, _>("amount_cents").ok().flatten().unwrap_or(0),
            "status": r.try_get::<String, _>("status").unwrap_or_default(),
        })
    });

    let reason = match eval.as_str() {
        "quota_exhausted" => "quota_exhausted",
        "expired" | "no_subscription" => "expired",
        "suspended" => "suspended",
        _ => "",
    };

    Ok(json!({
        "serviceStatus": eval,
        "status": status,
        "suspensionReason": reason_text,
        "reason": reason,
        "period": {
            "kind": period_kind,
            "quotaTotal": quota_total,
            "used": used,
            "remaining": remaining,
            "startsAt": period_start.map(|d| d.to_rfc3339()),
            "endsAt": period_end.map(|d| d.to_rfc3339()),
        },
        "renewalPriceCents": price,
        "includedConversationsPerPeriod": per_period,
        "warningLevel": warning,
        "todayConversations": today,
        "last7dConversations": last7,
        "totalConversations": total,
        "todayTokens": today_tokens,
        "pendingOrder": pending,
        "leadCaptureEnabled": setting_bool(&settings, "leadCaptureWhenSuspended", true),
        "renewalGuideText": setting_str(&settings, "renewalGuideText", ""),
    }))
}

async fn billing_summary_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = crate::auth::client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["billing"], &ip).await?;
    let summary = billing_summary(&state.db, &actor.tenant_id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(summary))
}

// Unused import guard for transaction type (kept for future transactional helpers).
#[allow(dead_code)]
type _PgTx<'a> = Transaction<'a, Postgres>;
#[allow(dead_code)]
fn _map_unused(_: Map<String, Value>) {}
