//! Port of WidgetController.submitLead (apps/api/src/modules/widget.controller.ts lines 1079-1209).
//! Public lead capture: POST /api/v1/widget/lead.

use crate::chat_page_config::normalize_entry_channel;
use crate::error::ApiError;
use crate::leads::{mask_phone, normalize_china_phone, upsert_lead, UpsertLeadParams};
use crate::realtime;
use crate::site_origin::RequestInfo;
use crate::state::AppState;
use crate::widget::{assert_origin_allowed, check_rate_limit, js_len, load_site_by_key};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WidgetLeadInput {
    site_key: String,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    visitor_uid: Option<String>,
    #[serde(default)]
    phone: Option<String>,
    #[serde(default)]
    wechat: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    company: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    city: Option<String>,
    #[serde(default)]
    budget: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
    #[serde(default)]
    capture_channel: Option<String>,
    #[serde(default)]
    entry_channel: Option<String>,
    #[serde(default)]
    intent_summary: Option<String>,
    #[serde(default)]
    custom_fields: Option<Value>,
}

fn invalid_lead() -> ApiError {
    ApiError::BadRequest("Invalid lead payload".into())
}

fn is_valid_capture_channel(s: &str) -> bool {
    matches!(
        s,
        "inline_card"
            | "chat_auto_extract"
            | "manual"
            | "chat_text"
            | "quick_button"
            | "standalone_bar"
            // Request action only: never stored in leads.capture_channel (mapped to inline_card).
            | "saas_apply"
    )
}

fn format_sla_phrase(sla_text: &str) -> String {
    let raw = if sla_text.is_empty() {
        "10 分钟内专属专家回电"
    } else {
        sla_text
    };
    let clean = raw.trim();
    if ["回电", "联系", "回复", "响应", "跟进"]
        .iter()
        .any(|k| clean.contains(k))
    {
        format!("预计 **{clean}**")
    } else {
        format!("将在 **{clean}** 与您联系")
    }
}

/// POST /api/v1/widget/lead
pub async fn submit_lead_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let d: WidgetLeadInput = serde_json::from_slice(&body).map_err(|_| invalid_lead())?;
    if d.site_key.is_empty() {
        return Err(invalid_lead());
    }
    let conversation_uuid = match d.conversation_id.as_deref() {
        None => None,
        Some(s) => Some(Uuid::parse_str(s).map_err(|_| invalid_lead())?),
    };
    if let Some(v) = &d.visitor_uid {
        let n = js_len(v);
        if !(4..=120).contains(&n) {
            return Err(invalid_lead());
        }
    }
    if d.phone.as_deref().map(js_len).unwrap_or(0) > 40
        || d.wechat.as_deref().map(js_len).unwrap_or(0) > 80
        || d.name.as_deref().map(js_len).unwrap_or(0) > 80
        || d.company.as_deref().map(js_len).unwrap_or(0) > 120
        || d.email.as_deref().map(js_len).unwrap_or(0) > 120
        || d.city.as_deref().map(js_len).unwrap_or(0) > 60
        || d.budget.as_deref().map(js_len).unwrap_or(0) > 80
        || d.source_url.as_deref().map(js_len).unwrap_or(0) > 1000
        || d.intent_summary.as_deref().map(js_len).unwrap_or(0) > 500
    {
        return Err(invalid_lead());
    }
    if let Some(ec) = d.entry_channel.as_deref() {
        if !crate::chat_page_config::is_valid_entry_channel(ec) {
            return Err(invalid_lead());
        }
    }
    let capture_channel = match d.capture_channel.as_deref() {
        None => "inline_card".to_string(),
        Some(cc) if is_valid_capture_channel(cc) => cc.to_string(),
        Some(_) => return Err(invalid_lead()),
    };
    let custom_fields = match &d.custom_fields {
        None => None,
        Some(Value::Object(m)) => Some(m.clone()),
        Some(_) => return Err(invalid_lead()),
    };
    let is_apply_request = capture_channel == "saas_apply";
    let db_capture_channel = if is_apply_request {
        "inline_card".to_string()
    } else {
        capture_channel.clone()
    };

    let req_info = RequestInfo::from_headers(&headers, Some(peer.ip().to_string()));
    let loaded = load_site_by_key(&state.db, &d.site_key).await?;
    assert_origin_allowed(&req_info, &loaded)?;
    let site = &loaded.site;
    if site.status == "paused" {
        return Err(ApiError::Coded {
            status: axum::http::StatusCode::FORBIDDEN,
            code: "SITE_PAUSED".to_string(),
            message: "该站点在线客服当前已暂停服务，暂无法提交留资".to_string(),
        });
    }

    let Some(mut redis) = state.redis.clone() else {
        return Err(ApiError::Internal("redis unavailable".into()));
    };
    let ip = req_info.client_ip();
    let rl = check_rate_limit(&mut redis, &format!("lead:{}:{}", site.id, ip), 10, 60)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !rl.allowed {
        return Err(ApiError::TooManyRequests(
            "提交过于频繁，请 1 分钟后再试".into(),
        ));
    }

    let phone = normalize_china_phone(d.phone.as_deref());
    let wechat = d.wechat.as_deref().unwrap_or("").trim().to_string();
    if phone.is_empty() && wechat.is_empty() {
        return Err(ApiError::BadRequest(
            "请输入正确的 11 位中国大陆手机号或微信号".into(),
        ));
    }

    // Resolve visitorId / conversationId.
    let mut conversation_id: Option<Uuid> = conversation_uuid;
    let mut visitor_id: Option<Uuid> = None;
    if let Some(cid) = conversation_id {
        let row = sqlx::query("SELECT id, visitor_id FROM conversations WHERE id = $1 AND site_id = $2")
            .bind(cid)
            .bind(site.id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        if let Some(r) = row {
            visitor_id = r.try_get::<Option<Uuid>, _>("visitor_id").ok().flatten();
        } else {
            conversation_id = None;
        }
    } else if let Some(vuid) = d.visitor_uid.as_deref().filter(|s| !s.is_empty()) {
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM visitors WHERE tenant_id = $1::uuid AND site_id = $2 AND visitor_uid = $3 LIMIT 1",
        )
        .bind(site.tenant_id)
        .bind(site.id)
        .bind(vuid)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        if let Some(vid) = existing {
            visitor_id = Some(vid);
        } else {
            let visitor_name = d
                .name
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "网页访客".to_string());
            let attrs = json!({"plan": "网页访客", "dwellTime": "刚刚访问"});
            let vid: Uuid = sqlx::query_scalar(
                "INSERT INTO visitors (
                   tenant_id, site_id, visitor_uid, visit_count, hmac_verified, name, email, attributes_json, last_page_url
                 ) VALUES ($1::uuid, $2, $3, 1, FALSE, $4, 'guest@visitor.local', $5::jsonb, $6)
                 RETURNING id",
            )
            .bind(site.tenant_id)
            .bind(site.id)
            .bind(vuid)
            .bind(visitor_name)
            .bind(attrs.to_string())
            .bind(d.source_url.clone().unwrap_or_default())
            .fetch_one(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
            visitor_id = Some(vid);
        }
    }

    let default_summary = if db_capture_channel == "standalone_bar" {
        "通过独立对话页极速留电栏提交联系方式".to_string()
    } else if db_capture_channel == "quick_button" {
        "通过快捷预约提交联系方式".to_string()
    } else {
        "通过留电卡片提交联系方式".to_string()
    };
    let intent_summary = d
        .intent_summary
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or(default_summary);

    let params = UpsertLeadParams {
        site_id: site.id,
        site_name: site.name.clone(),
        conversation_id,
        visitor_id,
        phone: Some(phone.clone()),
        wechat: Some(wechat.clone()),
        name: d.name.clone(),
        company: d.company.clone(),
        email: d.email.clone(),
        city: d.city.clone(),
        budget: d.budget.clone(),
        source_url: d.source_url.clone(),
        capture_channel: db_capture_channel.clone(),
        entry_channel: Some(
            normalize_entry_channel(d.entry_channel.as_deref()).to_string(),
        ),
        intent_summary: Some(intent_summary),
        custom_fields,
        raw_text: None,
        raw_payload: None,
        notes: None,
        actor_label: None,
        sync_clean: false,
        skip_clean: false,
    };

    let lead = upsert_lead(
        &state.db,
        &params,
        site.tenant_id.to_string().as_str(),
        state.ai.clone(),
    )
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !lead.is_object() {
        return Err(ApiError::BadRequest("线索保存失败，请稍后重试".into()));
    }

    let lead_id_str = lead.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let lead_wechat = lead
        .get("wechat")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let lead_name = lead
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let submit_count = lead
        .get("submitCount")
        .and_then(|v| v.as_i64())
        .unwrap_or(1);
    let lead_conversation_id: Option<Uuid> = lead
        .get("conversationId")
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok());

    // SaaS application form (only the designated platform official site produces applications).
    let mut apply_confirm_override: Option<String> = None;
    if is_apply_request {
        let cf = d.custom_fields.as_ref().and_then(|v| v.as_object());
        let get_cf = |k: &str| -> String {
            cf.and_then(|m| m.get(k))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let company = {
            let c = get_cf("company");
            if c.is_empty() {
                d.company.clone().unwrap_or_default()
            } else {
                c
            }
        };
        let site_name = get_cf("siteName");
        let contact_name = d.name.clone().unwrap_or_default();
        let site_tenant_s = site.tenant_id.to_string();
        apply_confirm_override = crate::saas::handle_saas_apply(
            &state,
            &site.id.to_string(),
            &site_tenant_s,
            &lead_id_str,
            conversation_id
                .or(lead_conversation_id)
                .map(|c| c.to_string())
                .as_deref(),
            &company,
            &site_name,
            &contact_name,
            &phone,
            d.source_url.as_deref().unwrap_or(""),
        )
        .await?;
    }

    let masked = if !phone.is_empty() {
        mask_phone(&phone)
    } else {
        wechat.clone()
    };
    let mc = &loaded.marketing_config;
    let confirm_text = apply_confirm_override.unwrap_or_else(|| {
        format!(
            "已收到您的联系方式（{}）！我已第一时间同步给资深{}，{}，为您提供 **{}**。",
            masked,
            mc.persona_title,
            format_sla_phrase(&mc.sla_text),
            mc.value_hook
        )
    });

    let target_conversation_id = conversation_id.or(lead_conversation_id);
    if let Some(tcid) = target_conversation_id {
        let tool_calls = json!([{
            "name": "lead_card_submit",
            "args": format!("channel='{}', contact='{}'", capture_channel, masked),
            "result": format!("lead_id='{}', submit_count={}", lead_id_str, submit_count),
            "status": "ok",
        }]);
        sqlx::query(
            "INSERT INTO messages (conversation_id, sender_type, content, citations_json, tool_calls_json, confidence)
             VALUES ($1, 'ai', $2, '[]'::jsonb, $3::jsonb, 0.98)",
        )
        .bind(tcid)
        .bind(&confirm_text)
        .bind(tool_calls.to_string())
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        let site_tenant_s = site.tenant_id.to_string();
        realtime::emit_conversation_updated(
            &tcid.to_string(),
            site_tenant_s.as_str(),
            json!({"event": "lead_captured", "leadCaptured": true}),
        );
    }

    Ok(Json(json!({
        "ok": true,
        "lead": {
            "id": lead_id_str,
            "phone": masked,
            "wechat": lead_wechat,
            "name": lead_name,
            "submitCount": submit_count,
        },
        "maskedPhone": masked,
        "confirmText": confirm_text,
    })))
}
