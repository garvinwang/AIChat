//! Port of WidgetController.createHandoffTicket and syncConversationMessages
//! (apps/api/src/modules/widget.controller.ts lines 1241-1388).

use crate::chat_page::{create_handoff_ticket, HandoffTicketPayload};
use crate::chat_page_config::{is_valid_entry_channel, normalize_entry_channel, sanitize_safe_http_url};
use crate::crypto::{constant_time_eq, hmac_sha256_hex, Crypto};
use crate::error::ApiError;
use crate::site_origin::RequestInfo;
use crate::state::AppState;
use crate::util::{js_number_to_string, js_or, js_slice, js_truthy};
use crate::widget::{assert_origin_allowed, check_rate_limit, js_len, load_site_by_key};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HandoffTicketInput {
    site_key: String,
    #[serde(default)]
    visitor_uid: Option<String>,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    from_url: Option<String>,
    #[serde(default)]
    from_title: Option<String>,
    #[serde(default)]
    entry_channel: Option<String>,
    #[serde(default)]
    prefill: Option<String>,
    #[serde(default)]
    visitor_name: Option<String>,
    #[serde(default)]
    visitor_email: Option<String>,
    #[serde(default)]
    external_user_id: Option<String>,
    #[serde(default)]
    hmac: Option<String>,
    #[serde(default)]
    timestamp: Option<Value>,
}

struct ValidatedHandoff {
    input: HandoffTicketInput,
    conversation_id: Option<Uuid>,
    timestamp_num: Option<f64>,
}

fn invalid_handoff() -> ApiError {
    ApiError::BadRequest("Invalid handoff ticket payload".into())
}

fn validate_handoff(raw: HandoffTicketInput) -> Result<ValidatedHandoff, ApiError> {
    if raw.site_key.is_empty() {
        return Err(invalid_handoff());
    }
    if let Some(v) = &raw.visitor_uid {
        let n = js_len(v);
        if !(4..=120).contains(&n) {
            return Err(invalid_handoff());
        }
    }
    let conversation_id = match raw.conversation_id.as_deref() {
        None => None,
        Some(s) => Some(Uuid::parse_str(s).map_err(|_| invalid_handoff())?),
    };
    if raw.from_url.as_deref().map(js_len).unwrap_or(0) > 1000
        || raw.from_title.as_deref().map(js_len).unwrap_or(0) > 160
        || raw.prefill.as_deref().map(js_len).unwrap_or(0) > 300
        || raw.visitor_name.as_deref().map(js_len).unwrap_or(0) > 80
        || raw.visitor_email.as_deref().map(js_len).unwrap_or(0) > 120
        || raw.external_user_id.as_deref().map(js_len).unwrap_or(0) > 120
        || raw.hmac.as_deref().map(js_len).unwrap_or(0) > 128
    {
        return Err(invalid_handoff());
    }
    if let Some(ec) = raw.entry_channel.as_deref() {
        if !is_valid_entry_channel(ec) {
            return Err(invalid_handoff());
        }
    }
    let timestamp_num = match &raw.timestamp {
        None => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(_) => return Err(invalid_handoff()),
    };
    Ok(ValidatedHandoff {
        input: raw,
        conversation_id,
        timestamp_num,
    })
}

/// POST /api/v1/widget/handoff-ticket
pub async fn create_handoff_ticket_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let raw: HandoffTicketInput =
        serde_json::from_slice(&body).map_err(|_| invalid_handoff())?;
    let d = validate_handoff(raw)?;

    let req_info = RequestInfo::from_headers(&headers, Some(peer.ip().to_string()));
    let loaded = load_site_by_key(&state.db, &d.input.site_key).await?;
    assert_origin_allowed(&req_info, &loaded)?;
    let site = &loaded.site;
    if site.status == "paused" {
        return Err(ApiError::Coded {
            status: axum::http::StatusCode::FORBIDDEN,
            code: "SITE_PAUSED".to_string(),
            message: "该站点在线客服当前已暂停服务".to_string(),
        });
    }

    let Some(mut redis) = state.redis.clone() else {
        return Err(ApiError::Internal("redis unavailable".into()));
    };
    let ip = req_info.client_ip();
    let rl = check_rate_limit(&mut redis, &format!("ticket:{}:{}", site.id, ip), 30, 60)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !rl.allowed {
        return Err(ApiError::TooManyRequests("请求过于频繁，请稍后再试".into()));
    }

    // Verify HMAC if provided.
    let hmac_required = js_truthy(site.theme_json.get("hmacEnabled"));
    let mut hmac_verified = false;
    let ext_uid = d.input.external_user_id.as_deref().filter(|s| !s.is_empty());
    let hmac_sig = d.input.hmac.as_deref().filter(|s| !s.is_empty());
    let ts = d.timestamp_num.filter(|t| *t != 0.0);
    let secret = site.hmac_secret_enc.as_deref().filter(|s| !s.is_empty());
    if let (Some(ext), Some(sig), Some(t), Some(sec)) = (ext_uid, hmac_sig, ts, secret) {
        let expected = hmac_sha256_hex(
            sec.as_bytes(),
            format!("{}:{}", ext, js_number_to_string(t)).as_bytes(),
        );
        let now = (Utc::now().timestamp() as f64).floor();
        let within_window = (now - t).abs() <= 300.0;
        hmac_verified = within_window && constant_time_eq(expected.as_bytes(), sig.as_bytes());
    }
    let effective_external_user_id: Option<String> = match ext_uid {
        Some(ext) if !hmac_required || hmac_verified => Some(ext.to_string()),
        _ => None,
    };

    // Verify conversation ownership when continuing an in-progress widget conversation.
    let mut verified_conversation_id: Option<Uuid> = None;
    if let (Some(cid), Some(vuid)) = (d.conversation_id, d.input.visitor_uid.as_deref()) {
        let hit: Option<Uuid> = sqlx::query_scalar(
            "SELECT c.id FROM conversations c
             JOIN visitors v ON v.id = c.visitor_id
             WHERE c.id = $1 AND c.site_id = $2 AND v.visitor_uid = $3
             LIMIT 1",
        )
        .bind(cid)
        .bind(site.id)
        .bind(vuid)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        verified_conversation_id = hit;
    }

    let from_title = d
        .input
        .from_title
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| js_slice(s, 120));
    let prefill = d
        .input
        .prefill
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| js_slice(s, 300));

    let payload = HandoffTicketPayload {
        site_key: site.site_key.clone(),
        visitor_uid: d.input.visitor_uid.clone(),
        conversation_id: verified_conversation_id.map(|u| u.to_string()),
        from_url: Some(sanitize_safe_http_url(d.input.from_url.as_deref().unwrap_or(""))),
        from_title,
        entry_channel: Some(
            normalize_entry_channel(Some(
                d.input.entry_channel.as_deref().unwrap_or("widget_popout"),
            ))
            .to_string(),
        ),
        prefill,
        external_user_id: effective_external_user_id,
        visitor_name: d.input.visitor_name.clone(),
        visitor_email: d.input.visitor_email.clone(),
        hmac_verified,
    };

    let ticket = create_handoff_ticket(&mut redis, &payload)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(json!({ "ok": true, "ticket": ticket, "expiresIn": 60 })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncQuery {
    #[serde(default)]
    site_key: Option<String>,
    #[serde(default)]
    visitor_uid: Option<String>,
    #[serde(default)]
    sync_token: Option<String>,
    #[serde(default)]
    after: Option<String>,
}

/// Best-effort JS `new Date(str)` parsing for the formats used by clients (ISO 8601).
fn parse_js_date(raw: &str) -> Option<DateTime<Utc>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.fZ",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(Utc.from_utc_datetime(&ndt));
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&d.and_hms_opt(0, 0, 0)?));
    }
    None
}

/// GET /api/v1/widget/conversations/:id/messages
pub async fn sync_conversation_messages_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    Query(q): Query<SyncQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let site_key = q.site_key.unwrap_or_default();
    let visitor_uid = q.visitor_uid.unwrap_or_default();
    let sync_token = q.sync_token.unwrap_or_default();
    if id.is_empty() || site_key.is_empty() || visitor_uid.is_empty() || sync_token.is_empty() {
        return Err(ApiError::BadRequest(
            "siteKey, visitorUid and syncToken are required".into(),
        ));
    }

    let req_info = RequestInfo::from_headers(&headers, Some(peer.ip().to_string()));
    let loaded = load_site_by_key(&state.db, &site_key).await?;
    assert_origin_allowed(&req_info, &loaded)?;
    let site = &loaded.site;

    let cfg = &state.cfg;
    let crypto = Crypto::new(
        cfg.master_key,
        &cfg.jwt_secret,
        &Crypto::resolve_sync_secret(&cfg.jwt_secret),
    );
    if !crypto.verify_sync_token(&site_key, &id, &visitor_uid, &sync_token) {
        return Err(ApiError::Forbidden(
            "Invalid conversation sync token".into(),
        ));
    }

    let Some(mut redis) = state.redis.clone() else {
        return Err(ApiError::Internal("redis unavailable".into()));
    };
    let rl = check_rate_limit(&mut redis, &format!("sync:{}:{}", site.id, visitor_uid), 40, 60)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !rl.allowed {
        return Err(ApiError::TooManyRequests("同步频率受限".into()));
    }

    let conv_row = sqlx::query(
        "SELECT c.id, c.status, c.assignee_agent_id, c.lead_captured, c.billed_at, c.ai_turn_count, c.is_sandbox
         FROM conversations c
         JOIN visitors v ON v.id = c.visitor_id
         WHERE c.id = $1::uuid AND c.site_id = $2 AND v.visitor_uid = $3
         LIMIT 1",
    )
    .bind(&id)
    .bind(site.id)
    .bind(&visitor_uid)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(conv) = conv_row else {
        return Err(ApiError::NotFound("Conversation not found".into()));
    };

    // Window overlap of 2 seconds (mirrors Node).
    let after_date: Option<DateTime<Utc>> = q
        .after
        .as_deref()
        .and_then(parse_js_date)
        .map(|dt| dt - chrono::Duration::milliseconds(2000));

    let msg_rows = if let Some(after_dt) = &after_date {
        let iso = after_dt.to_rfc3339_opts(SecondsFormat::Millis, true);
        sqlx::query(
            "SELECT id, sender_type, content, citations_json, created_at
             FROM messages
             WHERE conversation_id = $1::uuid AND internal_note = FALSE AND created_at >= $2::timestamptz
             ORDER BY created_at ASC
             LIMIT 50",
        )
        .bind(&id)
        .bind(iso)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
    } else {
        sqlx::query(
            "SELECT id, sender_type, content, citations_json, created_at
             FROM messages
             WHERE conversation_id = $1::uuid AND internal_note = FALSE
             ORDER BY created_at ASC
             LIMIT 60",
        )
        .bind(&id)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
    };

    let mut messages: Vec<Value> = Vec::new();
    for m in &msg_rows {
        let mid: Uuid = m.try_get("id").unwrap_or_default();
        let sender_type: String = m.try_get("sender_type").unwrap_or_default();
        let content: Option<String> = m.try_get("content").ok();
        let citations: Option<Value> = m.try_get("citations_json").ok();
        let created_at: DateTime<Utc> = m.try_get("created_at").unwrap_or_else(|_| Utc::now());
        let citations_val = match citations {
            Some(Value::Array(a)) => Value::Array(a),
            _ => json!([]),
        };
        messages.push(json!({
            "id": mid.to_string(),
            "senderType": sender_type,
            "content": content.unwrap_or_default(),
            "citations": citations_val,
            "createdAt": created_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        }));
    }

    let conv_id: Uuid = conv.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
    let status_raw: Option<String> = conv.try_get("status").ok();
    let status = js_or(
        status_raw
            .as_deref()
            .map(|s| Value::String(s.to_string()))
            .as_ref(),
        "ai_active",
    );
    let assignee: Option<String> = conv
        .try_get::<Option<String>, _>("assignee_agent_id")
        .ok()
        .flatten();
    let lead_captured: bool = conv.try_get("lead_captured").unwrap_or(false);
    let billed: bool = conv
        .try_get::<Option<DateTime<Utc>>, _>("billed_at")
        .ok()
        .flatten()
        .is_some();
    let ai_turns: i32 = conv
        .try_get::<Option<i32>, _>("ai_turn_count")
        .ok()
        .flatten()
        .unwrap_or(0);
    let is_sandbox: bool = conv
        .try_get::<Option<bool>, _>("is_sandbox")
        .ok()
        .flatten()
        .unwrap_or(false);
    let settings = crate::billing::platform_settings(&state.db).await;
    let max_turns = crate::billing::setting_i64(&settings, "maxAiTurnsWhenSuspended", 50) as i32;
    let service_status = crate::billing::evaluate_service_status(&state.db, &site.tenant_id.to_string()).await;
    let can_continue = site.status != "paused"
        && service_status != "suspended"
        && !is_sandbox
        && billed
        && ai_turns < max_turns;

    Ok(Json(json!({
        "conversationId": conv_id.to_string(),
        "status": status,
        "assigneeAgentName": assignee,
        "leadCaptured": lead_captured,
        "canContinue": can_continue,
        "serviceStatus": service_status,
        "messages": messages,
        "serverTime": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    })))
}

#[cfg(test)]
mod tests {
    use super::parse_js_date;

    #[test]
    fn parses_iso_dates_like_js() {
        assert!(parse_js_date("2026-12-24T02:00:00.123Z").is_some());
        assert!(parse_js_date("2026-12-24T02:00:00+08:00").is_some());
        assert!(parse_js_date("not-a-date").is_none());
        assert!(parse_js_date("").is_none());
    }
}
