//! Port of WidgetController.loadSiteByKey / assertOriginAllowed /
//! prepareChatSession from apps/api/src/modules/widget.controller.ts.

use crate::ai_gateway::ProviderGateway;
use chrono::{DateTime, Utc};
use crate::chat_page_config::{
    is_valid_entry_channel, normalize_entry_channel, platform_public_base_url, url_host_lower,
};
use crate::crypto::{hmac_sha256_hex, Crypto};
use crate::error::ApiError;
use crate::leads::{upsert_lead, UpsertLeadParams};
use crate::marketing_defaults::{normalize_chat_mode, normalize_marketing_config, MarketingConfig};
use crate::tenant::platform_tenant_id;
use crate::prompts::{resolve_effective_prompt_for_site, AgentPromptProfile};
use crate::site_origin::{check_origin_allowed, RequestInfo};
use crate::unconverted::{
    detect_high_intent_in_text, detect_lead_objection_in_text, sanitize_last_visitor_preview,
};
use crate::util::{js_number, js_number_to_string, js_or, js_slice, js_string, js_truthy};
use fancy_regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use std::sync::OnceLock;
use uuid::Uuid;

// ---- Request / validation ----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInput {
    pub site_key: String,
    pub message: String,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub visitor_uid: Option<String>,
    #[serde(default)]
    pub visitor_name: Option<String>,
    #[serde(default)]
    pub visitor_email: Option<String>,
    #[serde(default)]
    pub external_user_id: Option<String>,
    #[serde(default)]
    pub hmac: Option<String>,
    #[serde(default)]
    pub timestamp: Option<Value>,
    #[serde(default)]
    pub handoff_auth_token: Option<String>,
    #[serde(default)]
    pub current_url: Option<String>,
    #[serde(default)]
    pub entry_channel: Option<String>,
}

pub(crate) fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub struct ChatInput {
    pub raw: SessionInput,
    pub conversation_id: Option<Uuid>,
    pub visitor_name: String,
    pub visitor_email: String,
    pub timestamp_num: Option<f64>,
}

/// Mirrors zod `widgetChatSchema` validation + defaults.
pub fn validate_chat_input(raw: SessionInput) -> Result<ChatInput, ApiError> {
    if raw.site_key.is_empty() {
        return Err(ApiError::BadRequest("Invalid chat payload".into()));
    }
    if raw.message.is_empty() || js_len(&raw.message) > 3000 {
        return Err(ApiError::BadRequest("Invalid chat payload".into()));
    }
    let conversation_id = match raw.conversation_id.as_deref() {
        None => None,
        Some(s) if s.is_empty() => return Err(ApiError::BadRequest("Invalid chat payload".into())),
        Some(s) => match Uuid::parse_str(s) {
            Ok(u) => Some(u),
            Err(_) => return Err(ApiError::BadRequest("Invalid chat payload".into())),
        },
    };
    if let Some(v) = &raw.visitor_uid {
        let n = js_len(v);
        if !(4..=120).contains(&n) {
            return Err(ApiError::BadRequest("Invalid chat payload".into()));
        }
    }
    if let Some(v) = &raw.visitor_name {
        if js_len(v) > 80 {
            return Err(ApiError::BadRequest("Invalid chat payload".into()));
        }
    }
    if let Some(v) = &raw.visitor_email {
        if js_len(v) > 120 {
            return Err(ApiError::BadRequest("Invalid chat payload".into()));
        }
    }
    if let Some(v) = &raw.handoff_auth_token {
        if js_len(v) > 160 {
            return Err(ApiError::BadRequest("Invalid chat payload".into()));
        }
    }
    if let Some(v) = &raw.current_url {
        if js_len(v) > 1000 {
            return Err(ApiError::BadRequest("Invalid chat payload".into()));
        }
    }
    if let Some(v) = &raw.entry_channel {
        if !is_valid_entry_channel(v) {
            return Err(ApiError::BadRequest("Invalid chat payload".into()));
        }
    }
    let timestamp_num = match &raw.timestamp {
        None => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(_) => return Err(ApiError::BadRequest("Invalid chat payload".into())),
    };

    Ok(ChatInput {
        visitor_name: raw.visitor_name.clone().unwrap_or_else(|| "网页访客".to_string()),
        visitor_email: raw
            .visitor_email
            .clone()
            .unwrap_or_else(|| "guest@visitor.local".to_string()),
        conversation_id,
        timestamp_num,
        raw,
    })
}

// ---- Output types (camelCase, matching Node session object) ----

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RateLimitResult {
    pub allowed: bool,
    pub remaining: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    pub router_model: String,
    pub reasoner_model: String,
    pub confidence_threshold: Value,
    pub refund_cap_cny: Value,
    pub supervisor_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryMessage {
    pub sender: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProcedureCtx {
    pub name: String,
    pub trigger_desc: String,
    pub steps_md: String,
    pub require_auth: bool,
    pub guardrail_summary: String,
    pub tool_names: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DetectedLead {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wechat: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSession {
    pub site_id: String,
    pub tenant_id: String,
    pub service_status: String,
    pub period_id: Option<String>,
    pub is_sandbox: bool,
    pub site_key: String,
    pub site_name: String,
    pub chat_mode: String,
    pub marketing_config: MarketingConfig,
    pub prompt_profile: Option<AgentPromptProfile>,
    pub hmac_verified: bool,
    pub conversation_id: String,
    pub sync_token: String,
    pub visitor_id: Option<String>,
    pub conv_status: String,
    pub lead_captured: bool,
    pub lead_captured_before_turn: bool,
    pub detected_now: Option<DetectedLead>,
    pub visit_count: i32,
    pub rl: RateLimitResult,
    pub policy: Policy,
    pub history: Vec<HistoryMessage>,
    pub procedures: Vec<ProcedureCtx>,
    pub turn_count: i32,
}

fn js_num_value(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
        json!(f as i64)
    } else {
        json!(f)
    }
}

// ---- detectLeadInText (widget.controller.ts lines 148-177) ----

const CN_DIGIT_MAP: &[(char, char)] = &[
    ('零', '0'), ('〇', '0'), ('一', '1'), ('幺', '1'), ('壹', '1'), ('二', '2'), ('两', '2'),
    ('贰', '2'), ('三', '3'), ('叁', '3'), ('四', '4'), ('肆', '4'), ('五', '5'), ('伍', '5'),
    ('六', '6'), ('陆', '6'), ('七', '7'), ('柒', '7'), ('八', '8'), ('捌', '8'), ('九', '9'),
    ('玖', '9'),
];

pub fn detect_lead_in_text(text: &str) -> Option<DetectedLead> {
    static PHONE_RE: OnceLock<Regex> = OnceLock::new();
    static CN_PHONE_RE: OnceLock<Regex> = OnceLock::new();
    static WX_HINT_RE: OnceLock<Regex> = OnceLock::new();
    static WX_RE: OnceLock<Regex> = OnceLock::new();
    static SAME_WX_RE: OnceLock<Regex> = OnceLock::new();

    let phone_re = PHONE_RE.get_or_init(|| {
        Regex::new(r"(?<!\d)(?:\+?86[\s\-]?)?(1[3-9]\d)[\s\-\.]?(\d{4})[\s\-\.]?(\d{4})(?!\d)")
            .expect("regex")
    });
    let cn_phone_re = CN_PHONE_RE.get_or_init(|| {
        Regex::new(r"(?<!\d)(1[3-9]\d)[\s\-]?(\d{4})[\s\-]?(\d{4})(?!\d)").expect("regex")
    });
    let wx_hint_re = WX_HINT_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:微信|vx|wx|wechat|v信)").expect("regex")
    });
    let wx_re = WX_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:微信|微信号|vx|wx|wechat|v信)[\s:：号是]*([a-zA-Z][a-zA-Z0-9_\-]{4,24}|1[3-9]\d{9})")
            .expect("regex")
    });
    let same_wx_re = SAME_WX_RE.get_or_init(|| {
        Regex::new(r"(?i)(微信同号|同微|同微信|手机同微|微信就是手机)").expect("regex")
    });

    let mut phone = String::new();
    if let Ok(Some(caps)) = phone_re.captures(text) {
        let g = |i: usize| caps.get(i).map(|m| m.as_str()).unwrap_or("");
        phone = format!("{}{}{}", g(1), g(2), g(3));
    } else {
        let translated: String = text
            .chars()
            .map(|ch| {
                CN_DIGIT_MAP
                    .iter()
                    .find(|(k, _)| *k == ch)
                    .map(|(_, v)| *v)
                    .unwrap_or(ch)
            })
            .collect();
        if let Ok(Some(caps)) = cn_phone_re.captures(&translated) {
            let g = |i: usize| caps.get(i).map(|m| m.as_str()).unwrap_or("");
            phone = format!("{}{}{}", g(1), g(2), g(3));
        }
    }

    let mut wechat = String::new();
    if wx_hint_re.is_match(text).unwrap_or(false) {
        if let Ok(Some(caps)) = wx_re.captures(text) {
            if let Some(m) = caps.get(1) {
                wechat = m.as_str().trim().to_string();
            }
        }
    }
    if wechat.is_empty() && !phone.is_empty() && same_wx_re.is_match(text).unwrap_or(false) {
        wechat = phone.clone();
    }
    if phone.is_empty() && wechat.is_empty() {
        return None;
    }
    let mut out = DetectedLead {
        phone: None,
        wechat: None,
    };
    if !phone.is_empty() {
        out.phone = Some(phone);
    }
    if !wechat.is_empty() {
        out.wechat = Some(wechat);
    }
    Some(out)
}

// ---- Rate limit (RedisService.checkRateLimit) ----

pub async fn check_rate_limit(
    conn: &mut redis::aio::ConnectionManager,
    key: &str,
    limit: i64,
    window_sec: u64,
) -> Result<RateLimitResult, redis::RedisError> {
    let bucket_key = format!("ratelimit:{key}");
    let count: i64 = redis::cmd("INCR").arg(&bucket_key).query_async(conn).await?;
    if count == 1 {
        let _: Result<i64, _> = redis::cmd("EXPIRE")
            .arg(&bucket_key)
            .arg(window_sec)
            .query_async(conn)
            .await;
    }
    Ok(RateLimitResult {
        allowed: count <= limit,
        remaining: (limit - count).max(0),
    })
}

// ---- Site loading ----

pub(crate) struct SiteRow {
    pub(crate) id: Uuid,
    pub(crate) tenant_id: Uuid,
    pub(crate) service_status: String,
    pub(crate) site_key: String,
    pub(crate) name: String,
    allowed_domains: Vec<String>,
    pub(crate) hmac_secret_enc: Option<String>,
    pub(crate) theme_json: Value,
    pub(crate) status: String,
    chat_mode: Option<String>,
    marketing_config_json: Option<Value>,
    prompt_id: Option<Uuid>,
    extra_allowed_hosts: Vec<String>,
}

pub(crate) struct LoadedSite {
    pub(crate) site: SiteRow,
    pub(crate) chat_mode: String,
    pub(crate) marketing_config: MarketingConfig,
    extra_allowed_hosts: Vec<String>,
}

pub(crate) async fn load_site_by_key(pool: &PgPool, site_key: &str) -> Result<LoadedSite, ApiError> {
    let row = sqlx::query(
        "SELECT s.id, s.tenant_id, s.site_key, s.name, s.allowed_domains, s.hmac_secret_enc, s.theme_json,
                s.status, s.service_status, s.chat_mode, s.marketing_config_json, s.prompt_id,
                COALESCE((SELECT array_agg(d.domain) FROM site_faq_domains d WHERE d.site_id = s.id), '{}'::text[]) AS bound_faq_domains,
                COALESCE((SELECT array_agg(cd.domain) FROM site_chat_domains cd WHERE cd.site_id = s.id), '{}'::text[]) AS bound_chat_domains
         FROM sites s
         WHERE s.site_key = $1",
    )
    .bind(site_key)
    .fetch_optional(pool)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let Some(row) = row else {
        return Err(ApiError::NotFound("Site not found".to_string()));
    };

    let bound_faq_domains: Vec<String> = row
        .try_get::<Vec<String>, _>("bound_faq_domains")
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let bound_chat_domains: Vec<String> = row
        .try_get::<Vec<String>, _>("bound_chat_domains")
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();

    let mut extra_allowed_hosts: Vec<String> = Vec::new();
    extra_allowed_hosts.extend(bound_faq_domains);
    extra_allowed_hosts.extend(bound_chat_domains);

    // Platform chat settings (publicBaseUrl host).
    let platform_policy: Option<Value> =
        sqlx::query_scalar("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
            .bind(platform_tenant_id())
            .fetch_optional(pool)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    let public_base_url = platform_public_base_url(platform_policy.as_ref());
    if !public_base_url.is_empty() {
        if let Some(host) = url_host_lower(&public_base_url) {
            extra_allowed_hosts.push(host);
        }
    }

    let name: String = row.try_get("name").unwrap_or_default();
    let chat_mode_val: Option<String> = row.try_get("chat_mode").ok();
    let chat_mode = normalize_chat_mode(
        chat_mode_val
            .as_deref()
            .map(|s| Value::String(s.to_string()))
            .as_ref(),
    )
    .to_string();
    let marketing_json: Option<Value> = row.try_get("marketing_config_json").ok();
    let marketing_config = normalize_marketing_config(marketing_json.as_ref(), &name, &chat_mode);

    let site = SiteRow {
        id: row.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?,
        tenant_id: row
            .try_get::<Uuid, _>("tenant_id")
            .map_err(|e| ApiError::Internal(e.to_string()))?,
        service_status: row
            .try_get::<Option<String>, _>("service_status")
            .ok()
            .flatten()
            .unwrap_or_else(|| "ok".to_string()),
        site_key: row.try_get("site_key").unwrap_or_default(),
        name,
        allowed_domains: row.try_get("allowed_domains").unwrap_or_default(),
        hmac_secret_enc: row.try_get("hmac_secret_enc").ok(),
        theme_json: row
            .try_get::<Option<Value>, _>("theme_json")
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({})),
        status: row
            .try_get::<Option<String>, _>("status")
            .ok()
            .flatten()
            .unwrap_or_default(),
        chat_mode: chat_mode_val,
        marketing_config_json: marketing_json,
        prompt_id: row.try_get("prompt_id").ok(),
        extra_allowed_hosts: extra_allowed_hosts.clone(),
    };

    Ok(LoadedSite {
        site,
        chat_mode,
        marketing_config,
        extra_allowed_hosts,
    })
}

pub(crate) fn assert_origin_allowed(
    req_info: &RequestInfo,
    loaded: &LoadedSite,
) -> Result<(), ApiError> {
    let check = check_origin_allowed(
        req_info,
        &loaded.site.allowed_domains,
        &loaded.extra_allowed_hosts,
    );
    if !check.allowed {
        let code = check.reason.clone().unwrap_or_else(|| "ORIGIN_NOT_ALLOWED".to_string());
        let origin_host = if check.origin_host.is_empty() {
            "unknown".to_string()
        } else {
            check.origin_host.clone()
        };
        return Err(ApiError::Coded {
            status: axum::http::StatusCode::FORBIDDEN,
            code,
            message: format!(
                "当前来源域名 ({}) 未在站点「{}」的允许嵌入白名单中，请在管理后台「站点接入 → 白标与域名」中添加该域名",
                origin_host, loaded.site.name
            ),
        });
    }
    Ok(())
}

// ---- prepareChatSession ----

pub async fn prepare_chat_session(
    pool: &PgPool,
    redis: &mut redis::aio::ConnectionManager,
    crypto: &Crypto,
    input: &ChatInput,
    req_info: &RequestInfo,
    gateway: &std::sync::Arc<ProviderGateway>,
    is_sandbox: bool,
) -> Result<ChatSession, ApiError> {
    let d = &input.raw;
    let ip = req_info.client_ip();
    let loaded = load_site_by_key(pool, &d.site_key).await?;
    assert_origin_allowed(req_info, &loaded)?;
    let site = &loaded.site;
    let site_tenant_id = site.tenant_id.to_string();
    let chat_mode = loaded.chat_mode.clone();
    let marketing_config = loaded.marketing_config.clone();

    if site.status == "paused" {
        return Err(ApiError::Coded {
            status: axum::http::StatusCode::FORBIDDEN,
            code: "SITE_PAUSED".to_string(),
            message: "该站点在线客服当前已暂停服务，请稍后再试或联系网站管理员。".to_string(),
        });
    }

    let rl_identity = d
        .visitor_uid
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(d.external_user_id.as_deref().filter(|s| !s.is_empty()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| ip.clone());
    let rl_key = format!("chat:{}:{}", site.id, rl_identity);
    let rl = check_rate_limit(redis, &rl_key, 35, 60)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if !rl.allowed {
        return Err(ApiError::TooManyRequests(
            "请求过于频繁，请稍后再试 (HTTP 429)".to_string(),
        ));
    }

    // Strict HMAC-SHA256 verification.
    let hmac_required = js_truthy(site.theme_json.get("hmacEnabled"));
    let mut hmac_verified = false;
    let ext_uid = d.external_user_id.as_deref().filter(|s| !s.is_empty());
    let hmac_sig = d.hmac.as_deref().filter(|s| !s.is_empty());
    let ts_present = input.timestamp_num.map(|t| t != 0.0).unwrap_or(false);
    let secret_present = site
        .hmac_secret_enc
        .as_deref()
        .filter(|s| !s.is_empty());
    if let (Some(ext), Some(hmac), Some(_ts), Some(secret)) =
        (ext_uid, hmac_sig, input.timestamp_num.filter(|_| ts_present), secret_present)
    {
        let ts = input.timestamp_num.unwrap();
        let expected = hmac_sha256_hex(
            secret.as_bytes(),
            format!("{}:{}", ext, js_number_to_string(ts)).as_bytes(),
        );
        let now_secs = (chrono::Utc::now().timestamp() as f64).floor();
        let within_window = (now_secs - ts).abs() <= 300.0;
        hmac_verified =
            within_window && crate::crypto::constant_time_eq(expected.as_bytes(), hmac.as_bytes());
    } else if let (Some(ext), Some(token)) = (ext_uid, d.handoff_auth_token.as_deref().filter(|s| !s.is_empty())) {
        hmac_verified = crypto.verify_handoff_auth_token(&d.site_key, ext, token);
    }
    let effective_external_user_id: Option<String> = match ext_uid {
        Some(ext) if !hmac_required || hmac_verified => Some(ext.to_string()),
        _ => None,
    };

    let mut conversation_id = input.conversation_id;
    let mut visitor_id: Option<Uuid> = None;
    let mut conv_status = "ai_active".to_string();
    let mut lead_captured = false;
    let mut visit_count: i32 = 1;
    let mut existing_billed = false;
    let mut existing_ai_turns: i32 = 0;

    if let Some(cid) = conversation_id {
        let existing = sqlx::query(
            "SELECT c.id, c.status, c.visitor_id, c.lead_captured, c.billed_at, c.ai_turn_count, c.is_sandbox, v.visit_count
             FROM conversations c
             JOIN visitors v ON v.id = c.visitor_id
             WHERE c.id = $1 AND c.site_id = $2",
        )
        .bind(cid)
        .bind(site.id)
        .fetch_optional(pool)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        if let Some(row) = existing {
            let existing_is_sandbox = row
                .try_get::<Option<bool>, _>("is_sandbox")
                .ok()
                .flatten()
                .unwrap_or(false);
            if existing_is_sandbox != is_sandbox {
                return Err(ApiError::Coded {
                    status: axum::http::StatusCode::FORBIDDEN,
                    code: "CONVERSATION_MODE_MISMATCH".into(),
                    message: "该会话不可在当前入口继续".into(),
                });
            }
            conv_status = row.try_get::<String, _>("status").unwrap_or_default();
            existing_billed = row
                .try_get::<Option<DateTime<Utc>>, _>("billed_at")
                .ok()
                .flatten()
                .is_some();
            existing_ai_turns = row.try_get::<Option<i32>, _>("ai_turn_count").ok().flatten().unwrap_or(0);
            visitor_id = row.try_get::<Uuid, _>("visitor_id").ok();
            lead_captured = row.try_get::<bool, _>("lead_captured").unwrap_or(false);
            visit_count = row
                .try_get::<Option<i32>, _>("visit_count")
                .ok()
                .flatten()
                .unwrap_or(1);
            if let Some(url) = d.current_url.as_deref().filter(|s| !s.is_empty()) {
                if let Some(vid) = visitor_id {
                    sqlx::query("UPDATE visitors SET last_page_url = $1, updated_at = NOW() WHERE id = $2")
                        .bind(url)
                        .bind(vid)
                        .execute(pool)
                        .await
                        .map_err(|e| ApiError::Internal(e.to_string()))?;
                }
            }
        } else {
            conversation_id = None;
        }
    }

    // SaaS billing gate: evaluated with database NOW() at every admission.
    let existing_conv = if conversation_id.is_some() {
        Some(crate::billing::ExistingConversation {
            billed: existing_billed,
            ai_turn_count: existing_ai_turns,
        })
    } else {
        None
    };
    let admitted_period = crate::billing::assert_chat_available(
        pool,
        site_tenant_id.as_str(),
        existing_conv,
    )
    .await?;

    if conversation_id.is_none() {
        let first_domain = site
            .allowed_domains
            .first()
            .cloned()
            .unwrap_or_else(|| "undefined".to_string());
        let default_url = match d.current_url.as_deref().filter(|s| !s.is_empty()) {
            Some(u) => u.to_string(),
            None => format!("https://{first_domain}/"),
        };

        let visitor_uid = d.visitor_uid.as_deref().filter(|s| !s.is_empty());
        if let Some(vuid) = visitor_uid {
            let existing_vis = sqlx::query(
                "SELECT id, visit_count FROM visitors
                 WHERE tenant_id = $1::uuid AND site_id = $2 AND visitor_uid = $3
                 LIMIT 1",
            )
            .bind(&site_tenant_id)
            .bind(site.id)
            .bind(vuid)
            .fetch_optional(pool)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
            if let Some(row) = existing_vis {
                let vid: Uuid = row.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
                let prev_count: i32 = row
                    .try_get::<Option<i32>, _>("visit_count")
                    .ok()
                    .flatten()
                    .unwrap_or(1);
                visitor_id = Some(vid);
                visit_count = prev_count + 1;
                sqlx::query(
                    "UPDATE visitors
                     SET visit_count = $1, last_page_url = $2, updated_at = NOW()
                     WHERE id = $3",
                )
                .bind(visit_count)
                .bind(&default_url)
                .bind(vid)
                .execute(pool)
                .await
                .map_err(|e| ApiError::Internal(e.to_string()))?;
            }
        }

        if visitor_id.is_none() {
            let attrs = json!({
                "plan": if hmac_verified { "已认证客户" } else { "网页访客" },
                "dwellTime": "刚刚访问",
            });
            let vid: Uuid = sqlx::query_scalar(
                "INSERT INTO visitors (
                   tenant_id, site_id, external_user_id, visitor_uid, visit_count,
                   hmac_verified, name, email, attributes_json, last_page_url
                 ) VALUES ($1::uuid, $2, $3, $4, 1, $5, $6, $7, $8::jsonb, $9)
                 RETURNING id",
            )
            .bind(&site_tenant_id)
            .bind(site.id)
            .bind(effective_external_user_id.clone())
            .bind(visitor_uid)
            .bind(hmac_verified)
            .bind(&input.visitor_name)
            .bind(&input.visitor_email)
            .bind(attrs.to_string())
            .bind(&default_url)
            .fetch_one(pool)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
            visitor_id = Some(vid);
            visit_count = 1;
        }

        if let Some(vid) = visitor_id {
            let recent_lead: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM leads
                 WHERE tenant_id = $1::uuid AND site_id = $2 AND visitor_id = $3
                   AND status != 'invalid' AND updated_at >= NOW() - INTERVAL '2 hours'
                 LIMIT 1",
            )
            .bind(&site_tenant_id)
            .bind(site.id)
            .bind(vid)
            .fetch_optional(pool)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
            if recent_lead.is_some() {
                lead_captured = true;
            }
        }

        let entry_channel = normalize_entry_channel(d.entry_channel.as_deref());
        let summary = format!("访客在 {} 发起第 {} 次对话", site.name, visit_count);
        let cid: Uuid = sqlx::query_scalar(
            "INSERT INTO conversations (tenant_id, site_id, visitor_id, status, sentiment, summary, lead_captured, entry_channel, is_sandbox)
             VALUES ($1::uuid, $2, $3, 'ai_active', '平和', $4, $5, $6, $7)
             RETURNING id",
        )
        .bind(&site_tenant_id)
        .bind(site.id)
        .bind(visitor_id.ok_or_else(|| ApiError::Internal("visitor missing".into()))?)
        .bind(summary)
        .bind(lead_captured)
        .bind(entry_channel)
        .bind(is_sandbox)
        .fetch_one(pool)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        conversation_id = Some(cid);
    }

    let conversation_id = conversation_id.ok_or_else(|| ApiError::Internal("conversation missing".into()))?;

    sqlx::query("INSERT INTO messages (conversation_id, sender_type, content) VALUES ($1, 'visitor', $2)")
        .bind(conversation_id)
        .bind(&d.message)
        .execute(pool)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    let is_high_intent_now = detect_high_intent_in_text(
        &d.message,
        Some(&marketing_config.high_intent_keywords),
    );
    let is_objection_now = detect_lead_objection_in_text(&d.message);
    let clean_visitor_preview = sanitize_last_visitor_preview(&d.message);

    sqlx::query(
        "UPDATE conversations
         SET visitor_turn_count = visitor_turn_count + 1,
             high_intent_hit = (high_intent_hit OR $1),
             lead_objection_hit = (lead_objection_hit OR $2),
             last_visitor_message = $3,
             updated_at = NOW()
         WHERE id = $4",
    )
    .bind(is_high_intent_now)
    .bind(is_objection_now)
    .bind(clean_visitor_preview)
    .bind(conversation_id)
    .execute(pool)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let lead_captured_before_turn = lead_captured;
    let detected = detect_lead_in_text(&d.message);
    if let Some(det) = &detected {
        if det.phone.is_some() || det.wechat.is_some() {
            let params = UpsertLeadParams::simple_chat(
                site.id,
                site.name.clone(),
                Some(conversation_id),
                visitor_id,
                det.phone.clone(),
                det.wechat.clone(),
                d.current_url.clone(),
                Some(js_slice(&d.message, 180)),
                Some(d.message.clone()),
                Some(normalize_entry_channel(d.entry_channel.as_deref()).to_string()),
            );
            match upsert_lead(
                pool,
                &params,
                site_tenant_id.as_str(),
                gateway.clone(),
            )
            .await
            {
                Ok(_) => {
                    lead_captured = true;
                }
                Err(err) => {
                    tracing::warn!(%err, "lead upsert failed (non-fatal)");
                }
            }
        }
    }

    // Load policy, history, procedures, turn count, effective prompt.
    let tenant_policy: Option<Value> =
        sqlx::query_scalar("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
            .bind(&site_tenant_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    let p_obj = tenant_policy
        .as_ref()
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let p_get = |k: &str| p_obj.get(k);
    let policy = Policy {
        router_model: js_or(p_get("routerModel"), "fast-router"),
        reasoner_model: js_or(p_get("reasonerModel"), "reasoner"),
        confidence_threshold: js_num_value(match p_get("confidenceThreshold") {
            None | Some(Value::Null) => 72.0,
            Some(v) => js_number(Some(v)),
        }),
        refund_cap_cny: js_num_value(match p_get("refundCapCny") {
            None | Some(Value::Null) => 500.0,
            Some(v) => js_number(Some(v)),
        }),
        supervisor_enabled: !matches!(p_get("supervisorEnabled"), Some(Value::Bool(false))),
    };

    let hist_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT sender_type, content FROM messages
         WHERE conversation_id = $1 AND internal_note = FALSE AND sender_type IN ('visitor', 'ai', 'agent')
         ORDER BY created_at DESC LIMIT 12",
    )
    .bind(conversation_id)
    .fetch_all(pool)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let history: Vec<HistoryMessage> = hist_rows
        .into_iter()
        .rev()
        .map(|(sender, content)| HistoryMessage { sender, content })
        .collect();

    let proc_rows = sqlx::query(
        "SELECT name, trigger_desc, steps_md, require_auth, guardrails_json
         FROM procedures
         WHERE tenant_id = $1::uuid AND enabled = TRUE
           AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)
         ORDER BY created_at ASC",
    )
    .bind(&site_tenant_id)
    .bind(site.id)
    .fetch_all(pool)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let mut procedures: Vec<ProcedureCtx> = Vec::new();
    for pr in proc_rows {
        let g: Option<Value> = pr.try_get("guardrails_json").ok();
        let g_obj = g.as_ref().and_then(|v| v.as_object());
        let guardrail_summary = g_obj
            .map(|o| js_or(o.get("summary"), ""))
            .unwrap_or_default();
        let tool_names: Vec<String> = g_obj
            .and_then(|o| o.get("toolNames"))
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().map(|x| js_string(Some(x))).collect())
            .unwrap_or_default();
        procedures.push(ProcedureCtx {
            name: pr.try_get::<String, _>("name").unwrap_or_default(),
            trigger_desc: pr.try_get::<String, _>("trigger_desc").unwrap_or_default(),
            steps_md: pr.try_get::<String, _>("steps_md").unwrap_or_default(),
            require_auth: pr.try_get::<bool, _>("require_auth").unwrap_or(false),
            guardrail_summary,
            tool_names,
        });
    }

    let turn_count: i32 =
        sqlx::query_scalar("SELECT COUNT(*)::int AS cnt FROM messages WHERE conversation_id = $1 AND sender_type = 'visitor'")
            .bind(conversation_id)
            .fetch_one(pool)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;

    let prompt_profile =
        resolve_effective_prompt_for_site(pool, site_tenant_id.as_str(), site.id, site.prompt_id)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;

    let sync_token = match d.visitor_uid.as_deref().filter(|s| !s.is_empty()) {
        Some(vuid) => crypto.sign_sync_token(&d.site_key, &conversation_id.to_string(), vuid),
        None => String::new(),
    };

    Ok(ChatSession {
        site_id: site.id.to_string(),
        tenant_id: site.tenant_id.to_string(),
        service_status: site.service_status.clone(),
        period_id: if is_sandbox { None } else { admitted_period.map(|u| u.to_string()) },
        is_sandbox,
        // NOTE: keep field order aligned with SessionInput / Node session object.
        site_key: site.site_key.clone(),
        site_name: site.name.clone(),
        chat_mode,
        marketing_config,
        prompt_profile,
        hmac_verified,
        conversation_id: conversation_id.to_string(),
        sync_token,
        visitor_id: visitor_id.map(|v| v.to_string()),
        conv_status,
        lead_captured,
        lead_captured_before_turn,
        detected_now: detected,
        visit_count,
        rl,
        policy,
        history,
        procedures,
        turn_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_lead_phone_and_wechat() {
        // Mirrors the JS regex exactly: only one separator per gap, so the 3rd
        // group captures "8820" -> "138" + "0013" + "8820".
        let d = detect_lead_in_text("我手机 138-0013-8820 请联系").expect("phone");
        assert_eq!(d.phone.as_deref(), Some("13800138820"));
        assert!(d.wechat.is_none());

        let d2 = detect_lead_in_text("微信同号 13800138000").expect("same wx");
        assert_eq!(d2.phone.as_deref(), Some("13800138000"));
        assert_eq!(d2.wechat.as_deref(), Some("13800138000"));

        let d3 = detect_lead_in_text("微信号：wxid_abcde 加我").expect("wechat");
        assert!(d3.phone.is_none());
        assert_eq!(d3.wechat.as_deref(), Some("wxid_abcde"));

        assert!(detect_lead_in_text("你好，请问价格").is_none());
    }

    #[test]
    fn cn_digits_phone() {
        let d = detect_lead_in_text("我的电话是一三八零零一三八零零零").expect("cn phone");
        assert_eq!(d.phone.as_deref(), Some("13800138000"));
    }
}
