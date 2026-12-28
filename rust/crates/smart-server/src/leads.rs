//! Port of apps/api/src/modules/leads.service.ts (P1 subset):
//! - upsertLead (full parameter set used by /widget/chat + /widget/lead)
//! - formatLeadRow / getLeadWithSiteRow
//! - cleanLeadById (AI /v1/leads/clean + local fallback) + logActivity

use crate::ai_gateway::ProviderGateway;
use crate::ai_lead_cleaner::{clean_lead_structured, LeadCleanRequest};
use crate::chat_page_config::normalize_entry_channel;
use crate::marketing_defaults::{normalize_chat_mode, normalize_marketing_config};
use crate::util::{js_number, js_number_to_string, js_or, js_slice, js_string, js_truthy};
use chrono::{DateTime, SecondsFormat, Utc};
use fancy_regex::Regex;
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

pub fn normalize_china_phone(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    if raw.is_empty() {
        return String::new();
    }
    let filtered: String = raw
        .chars()
        .filter(|c| !(c.is_whitespace() || matches!(c, '-' | '+' | '(' | ')' | '（' | '）' | '.')))
        .collect();
    let digits = if let Some(rest) = filtered.strip_prefix("0086") {
        rest.to_string()
    } else if let Some(rest) = filtered.strip_prefix("86") {
        rest.to_string()
    } else {
        filtered
    };
    if is_cn_mobile(&digits) {
        digits
    } else {
        String::new()
    }
}

fn is_cn_mobile(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 11
        && bytes[0] == b'1'
        && (b'3'..=b'9').contains(&bytes[1])
        && bytes[2..].iter().all(|b| b.is_ascii_digit())
}

pub fn mask_phone(phone: &str) -> String {
    if phone.len() == 11 {
        format!("{}****{}", &phone[..3], &phone[7..])
    } else {
        phone.to_string()
    }
}

pub fn map_capture_channel(raw: &str) -> &'static str {
    match raw {
        "chat_text" | "chat_auto_extract" => "chat_auto_extract",
        "quick_button" => "quick_button",
        "manual" => "manual",
        "webhook_ingest" => "webhook_ingest",
        "ai_paste" => "ai_paste",
        "standalone_bar" => "standalone_bar",
        _ => "inline_card",
    }
}

pub struct UpsertLeadParams {
    pub site_id: Uuid,
    pub site_name: String,
    pub conversation_id: Option<Uuid>,
    pub visitor_id: Option<Uuid>,
    pub phone: Option<String>,
    pub wechat: Option<String>,
    pub name: Option<String>,
    pub company: Option<String>,
    pub email: Option<String>,
    pub city: Option<String>,
    pub budget: Option<String>,
    pub source_url: Option<String>,
    pub capture_channel: String,
    pub entry_channel: Option<String>,
    pub intent_summary: Option<String>,
    pub custom_fields: Option<Map<String, Value>>,
    pub raw_text: Option<String>,
    pub raw_payload: Option<Value>,
    pub notes: Option<String>,
    pub actor_label: Option<String>,
    pub sync_clean: bool,
    pub skip_clean: bool,
}

impl UpsertLeadParams {
    pub fn simple_chat(
        site_id: Uuid,
        site_name: String,
        conversation_id: Option<Uuid>,
        visitor_id: Option<Uuid>,
        phone: Option<String>,
        wechat: Option<String>,
        source_url: Option<String>,
        intent_summary: Option<String>,
        raw_text: Option<String>,
        entry_channel: Option<String>,
    ) -> Self {
        Self {
            site_id,
            site_name,
            conversation_id,
            visitor_id,
            phone,
            wechat,
            name: None,
            company: None,
            email: None,
            city: None,
            budget: None,
            source_url,
            capture_channel: "chat_text".to_string(),
            entry_channel,
            intent_summary,
            custom_fields: None,
            raw_text,
            raw_payload: None,
            notes: None,
            actor_label: None,
            sync_clean: false,
            skip_clean: false,
        }
    }
}

struct ExistingLead {
    id: Uuid,
    raw_payload_json: Option<Value>,
    custom_fields_json: Option<Value>,
}

struct LeadReturned {
    id: Uuid,
    submit_count: i32,
    conversation_id: Option<Uuid>,
    clean_status: String,
}

fn iso_opt(dt: Option<DateTime<Utc>>) -> Value {
    match dt {
        Some(d) => json!(d.to_rfc3339_opts(SecondsFormat::Millis, true)),
        None => Value::Null,
    }
}

fn js_num_value(f: f64) -> Value {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
        json!(f as i64)
    } else {
        json!(f)
    }
}

/// Runs the full upsert flow (dedup merge, conversation/visitor updates, activity log)
/// and then the AI cleaning step (sync or fire-and-forget background), returning the
/// formatted lead row (getLeadWithSiteRow / formatLeadRow).
pub async fn upsert_lead(
    pool: &PgPool,
    params: &UpsertLeadParams,
    tenant_id: &str,
    gateway: Arc<ProviderGateway>,
) -> Result<Value, sqlx::Error> {
    let phone = normalize_china_phone(params.phone.as_deref());
    let wechat = js_slice(params.wechat.as_deref().unwrap_or("").trim(), 60);
    let name = js_slice(params.name.as_deref().unwrap_or("").trim(), 80);
    let company = js_slice(params.company.as_deref().unwrap_or("").trim(), 120);
    let email = js_slice(
        &params.email.as_deref().unwrap_or("").trim().to_lowercase(),
        120,
    );
    let city = js_slice(params.city.as_deref().unwrap_or("").trim(), 60);
    let budget = js_slice(params.budget.as_deref().unwrap_or("").trim(), 80);
    let db_channel = map_capture_channel(&params.capture_channel);
    let db_entry_channel = normalize_entry_channel(params.entry_channel.as_deref());

    let raw_text_val = params.raw_text.clone().unwrap_or_default();
    let has_custom_data = !raw_text_val.trim().is_empty()
        || params.custom_fields.as_ref().map(|m| !m.is_empty()).unwrap_or(false)
        || !email.is_empty();
    if phone.is_empty() && wechat.is_empty() && !has_custom_data {
        return Err(sqlx::Error::Protocol(
            "请提供有效的手机号、微信号或待 AI 解析的表单/文本内容".to_string(),
        ));
    }

    let mut clean_custom_fields = Map::new();
    if let Some(cf) = &params.custom_fields {
        for (k, v) in cf {
            if matches!(v, Value::Null) {
                continue;
            }
            let sv = js_string(Some(v));
            if !sv.trim().is_empty() {
                clean_custom_fields.insert(
                    js_slice(k, 40),
                    Value::String(js_slice(sv.trim(), 200)),
                );
            }
        }
    }

    let now_iso = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut submission_map = Map::new();
    submission_map.insert("at".into(), Value::String(now_iso));
    submission_map.insert("channel".into(), Value::String(db_channel.to_string()));
    submission_map.insert("phone".into(), Value::String(params.phone.clone().unwrap_or_default()));
    submission_map.insert("wechat".into(), Value::String(params.wechat.clone().unwrap_or_default()));
    submission_map.insert("name".into(), Value::String(params.name.clone().unwrap_or_default()));
    submission_map.insert("company".into(), Value::String(params.company.clone().unwrap_or_default()));
    submission_map.insert("email".into(), Value::String(params.email.clone().unwrap_or_default()));
    submission_map.insert("city".into(), Value::String(params.city.clone().unwrap_or_default()));
    submission_map.insert("budget".into(), Value::String(params.budget.clone().unwrap_or_default()));
    submission_map.insert(
        "intentSummary".into(),
        Value::String(params.intent_summary.clone().unwrap_or_default()),
    );
    submission_map.insert(
        "customFields".into(),
        Value::Object(clean_custom_fields.clone()),
    );
    submission_map.insert("rawText".into(), Value::String(raw_text_val));
    if let Some(extra) = &params.raw_payload {
        submission_map.insert("extra".into(), extra.clone());
    }
    let submission_entry = Value::Object(submission_map);

    // Smart dedup: phone -> wechat -> conversation -> visitor.
    let mut existing: Option<ExistingLead> = None;
    if !phone.is_empty() {
        existing = find_existing_by(pool, tenant_id, params.site_id, "phone", &phone).await?;
    }
    if existing.is_none() && !wechat.is_empty() {
        existing = find_existing_by(pool, tenant_id, params.site_id, "wechat", &wechat).await?;
    }
    if existing.is_none() {
        if let Some(cid) = params.conversation_id {
            existing = find_existing_by_conv(pool, tenant_id, params.site_id, cid).await?;
        }
    }
    if existing.is_none() {
        if let Some(vid) = params.visitor_id {
            existing = find_existing_by_visitor(pool, tenant_id, params.site_id, vid).await?;
        }
    }

    let (lead, is_merged) = if let Some(ex) = existing {
        let prev_raw = ex
            .raw_payload_json
            .as_ref()
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let prev_subs: Vec<Value> = prev_raw
            .get("submissions")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let start = prev_subs.len().saturating_sub(9);
        let mut next_subs: Vec<Value> = prev_subs[start..].to_vec();
        next_subs.push(submission_entry.clone());
        let mut next_raw_map = prev_raw;
        next_raw_map.insert("latest".into(), submission_entry.clone());
        next_raw_map.insert("submissions".into(), Value::Array(next_subs));
        let next_raw = Value::Object(next_raw_map);

        let mut merged_custom = ex
            .custom_fields_json
            .clone()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        for (k, v) in &clean_custom_fields {
            merged_custom.insert(k.clone(), v.clone());
        }

        let row = sqlx::query(
            "UPDATE leads
             SET submit_count = submit_count + 1,
                 phone = COALESCE(NULLIF($1, ''), phone),
                 wechat = COALESCE(NULLIF($2, ''), wechat),
                 name = COALESCE(NULLIF($3, ''), name),
                 company = COALESCE(NULLIF($4, ''), company),
                 email = COALESCE(NULLIF($5, ''), email),
                 city = COALESCE(NULLIF($6, ''), city),
                 budget = COALESCE(NULLIF($7, ''), budget),
                 conversation_id = COALESCE($8, conversation_id),
                 visitor_id = COALESCE($9, visitor_id),
                 source_url = COALESCE(NULLIF($10, ''), source_url),
                 intent_summary = COALESCE(NULLIF($11, ''), intent_summary),
                 custom_fields_json = $12::jsonb,
                 raw_payload_json = $13::jsonb,
                 clean_status = CASE WHEN $14 THEN clean_status ELSE 'pending' END,
                 updated_at = NOW()
             WHERE id = $15
             RETURNING id, submit_count, conversation_id, clean_status",
        )
        .bind(&phone)
        .bind(&wechat)
        .bind(&name)
        .bind(&company)
        .bind(&email)
        .bind(&city)
        .bind(&budget)
        .bind(params.conversation_id)
        .bind(params.visitor_id)
        .bind(params.source_url.clone().unwrap_or_default())
        .bind(params.intent_summary.clone().unwrap_or_default())
        .bind(Value::Object(merged_custom).to_string())
        .bind(next_raw.to_string())
        .bind(params.skip_clean)
        .bind(ex.id)
        .fetch_one(pool)
        .await?;
        (
            LeadReturned {
                id: row.try_get("id")?,
                submit_count: row.try_get("submit_count")?,
                conversation_id: row.try_get("conversation_id")?,
                clean_status: row.try_get("clean_status")?,
            },
            true,
        )
    } else {
        let initial_raw = json!({
            "latest": submission_entry,
            "submissions": [submission_entry],
        });
        let row = sqlx::query(
            "INSERT INTO leads (
               tenant_id, site_id, conversation_id, visitor_id, phone, wechat, name,
               company, email, city, budget, source_url, capture_channel, entry_channel, intent_summary,
               custom_fields_json, raw_payload_json, clean_status, status, submit_count, notes
             ) VALUES (
               $1::uuid, $2, $3, $4, $5, $6, $7,
               $8, $9, $10, $11, $12, $13, $14, $15,
               $16::jsonb, $17::jsonb, $18, 'new', 1, $19
             )
             RETURNING id, submit_count, conversation_id, clean_status",
        )
        .bind(tenant_id)
        .bind(params.site_id)
        .bind(params.conversation_id)
        .bind(params.visitor_id)
        .bind(&phone)
        .bind(&wechat)
        .bind(&name)
        .bind(&company)
        .bind(&email)
        .bind(&city)
        .bind(&budget)
        .bind(params.source_url.clone().unwrap_or_default())
        .bind(db_channel)
        .bind(db_entry_channel)
        .bind(params.intent_summary.clone().unwrap_or_default())
        .bind(Value::Object(clean_custom_fields).to_string())
        .bind(initial_raw.to_string())
        .bind(if params.skip_clean { "cleaned" } else { "pending" })
        .bind(params.notes.clone().unwrap_or_default())
        .fetch_one(pool)
        .await?;
        (
            LeadReturned {
                id: row.try_get("id")?,
                submit_count: row.try_get("submit_count")?,
                conversation_id: row.try_get("conversation_id")?,
                clean_status: row.try_get("clean_status")?,
            },
            false,
        )
    };

    let lead_id = lead.id;
    let mut effective_conv_id = params.conversation_id.or(lead.conversation_id);

    if effective_conv_id.is_none() {
        if let Some(vid) = params.visitor_id {
            let recent: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM conversations
                 WHERE tenant_id = $1::uuid AND site_id = $2 AND visitor_id = $3
                   AND updated_at >= NOW() - INTERVAL '2 hours'
                 ORDER BY updated_at DESC
                 LIMIT 1",
            )
            .bind(tenant_id)
            .bind(params.site_id)
            .bind(vid)
            .fetch_optional(pool)
            .await?;
            if let Some(cid) = recent {
                effective_conv_id = Some(cid);
                sqlx::query(
                    "UPDATE leads SET conversation_id = COALESCE(conversation_id, $1) WHERE id = $2 AND tenant_id = $3::uuid",
                )
                .bind(cid)
                .bind(lead_id)
                .bind(tenant_id)
                .execute(pool)
                .await?;
            }
        }
    }

    if let Some(cid) = effective_conv_id {
        sqlx::query(
            "UPDATE conversations
             SET lead_captured = TRUE, sentiment = '高意向', updated_at = NOW()
             WHERE id = $1 AND tenant_id = $2::uuid",
        )
        .bind(cid)
        .bind(tenant_id)
        .execute(pool)
        .await?;
    }

    if let Some(vid) = params.visitor_id {
        if !name.is_empty() || !phone.is_empty() || !wechat.is_empty() {
            let mut attrs = Map::new();
            if !phone.is_empty() {
                attrs.insert("phone".into(), Value::String(mask_phone(&phone)));
            }
            if !wechat.is_empty() {
                attrs.insert("wechat".into(), Value::String(wechat.clone()));
            }
            sqlx::query(
                "UPDATE visitors
                 SET name = CASE WHEN $1 <> '' THEN $1 ELSE name END,
                     attributes_json = COALESCE(attributes_json, '{}'::jsonb) || $2::jsonb,
                     updated_at = NOW()
                 WHERE id = $3",
            )
            .bind(&name)
            .bind(Value::Object(attrs).to_string())
            .bind(vid)
            .execute(pool)
            .await?;
        }
    }

    let summary = if is_merged {
        format!(
            "合并重复线索提交（第 {} 次，来源：{}）",
            lead.submit_count, db_channel
        )
    } else {
        format!("通过「{}」录入新线索，等待 AI 结构化清洗", db_channel)
    };
    log_activity(
        pool,
        tenant_id,
        lead_id,
        if is_merged { "merged" } else { "created" },
        params.actor_label.as_deref().unwrap_or(db_channel),
        &summary,
        json!({ "channel": db_channel, "submitCount": lead.submit_count }),
    )
    .await;

    crate::realtime::emit_lead_captured(tenant_id, json!({
        "leadId": lead_id.to_string(),
        "siteId": params.site_id.to_string(),
        "siteName": params.site_name,
        "conversationId": params.conversation_id.map(|c| c.to_string()),
        "phone": if phone.is_empty() { String::new() } else { mask_phone(&phone) },
        "wechat": wechat,
        "name": name,
        "captureChannel": db_channel,
        "submitCount": lead.submit_count,
        "cleanStatus": lead.clean_status,
    }));

    if !params.skip_clean {
        let actor = params
            .actor_label
            .clone()
            .unwrap_or_else(|| "AI 自动清洗".to_string());
        let extra = params.raw_text.clone().unwrap_or_default();
        if params.sync_clean {
            if let Ok(Some(cleaned)) = clean_lead_by_id(
                pool,
                &gateway,
                lead_id,
                &actor,
                &extra,
                tenant_id,
            )
            .await
            {
                return Ok(cleaned);
            }
        } else {
            // Fire-and-forget background AI structured cleaning (local runtime).
            let pool_c = pool.clone();
            let gateway_c = gateway.clone();
            let tenant = tenant_id.to_string();
            tokio::spawn(async move {
                let _ = clean_lead_by_id(
                    &pool_c,
                    &gateway_c,
                    lead_id,
                    "AI 自动清洗",
                    &extra,
                    &tenant,
                )
                .await;
            });
        }
    }

    Ok(get_lead_with_site_row(pool, tenant_id, lead_id)
        .await?
        .unwrap_or(Value::Null))
}

fn js_num_value_pub(f: f64) -> Value {
    js_num_value(f)
}

/// Mirrors buildLocalFallbackClean() (leads.service.ts lines 209-253).
fn build_local_fallback_clean(raw_text: &str, raw_form: &Value, site_name: &str) -> Value {
    static PHONE_RE: OnceLock<Regex> = OnceLock::new();
    let phone_re = PHONE_RE.get_or_init(|| {
        Regex::new(r"(?<!\d)(1[3-9]\d)[\s\-]?(\d{4})[\s\-]?(\d{4})(?!\d)").expect("regex")
    });
    static SAME_WX_RE: OnceLock<Regex> = OnceLock::new();
    let same_wx_re = SAME_WX_RE
        .get_or_init(|| Regex::new(r"(?i)(微信同号|同微|同微信|手机同微)").expect("regex"));

    let form_obj = raw_form.as_object().cloned().unwrap_or_default();
    let joined = format!(
        "{}\n{}",
        raw_text,
        serde_json::to_string(raw_form).unwrap_or_else(|_| "{}".to_string())
    );

    let raw_form_phone = if js_truthy(form_obj.get("phone")) {
        js_string(form_obj.get("phone"))
    } else {
        String::new()
    };
    let mut phone = normalize_china_phone(Some(&raw_form_phone));
    if phone.is_empty() {
        if let Ok(Some(caps)) = phone_re.captures(&joined) {
            let g = |i: usize| caps.get(i).map(|m| m.as_str()).unwrap_or("");
            phone = format!("{}{}{}", g(1), g(2), g(3));
        }
    }

    let raw_wx = if js_truthy(form_obj.get("wechat")) {
        js_string(form_obj.get("wechat")).trim().to_string()
    } else {
        String::new()
    };
    let same_wx = same_wx_re.is_match(&joined).unwrap_or(false);
    let wechat = if !raw_wx.is_empty() && !same_wx {
        raw_wx
    } else if same_wx && !phone.is_empty() {
        phone.clone()
    } else {
        String::new()
    };

    let mut custom_fields = Map::new();
    if let Some(cf) = form_obj.get("customFields").and_then(|v| v.as_object()) {
        for (k, v) in cf {
            if matches!(v, Value::Null) {
                continue;
            }
            let sv = js_string(Some(v));
            if !sv.trim().is_empty() {
                custom_fields.insert(k.clone(), Value::String(sv.trim().to_string()));
            }
        }
    }

    let trim_or_empty = |key: &str| -> String {
        if js_truthy(form_obj.get(key)) {
            js_string(form_obj.get(key)).trim().to_string()
        } else {
            String::new()
        }
    };
    let name = trim_or_empty("name");
    let company = trim_or_empty("company");
    let email = trim_or_empty("email");
    let city = trim_or_empty("city");
    let budget = trim_or_empty("budget");

    let intent_raw = trim_or_empty("intentSummary");
    let slice100 = js_slice(raw_text.trim(), 100);
    let intent_summary = if !intent_raw.is_empty() {
        intent_raw
    } else if !slice100.is_empty() {
        slice100
    } else {
        format!("在「{site_name}」留资等待跟进")
    };

    let intent_level = if !phone.is_empty() { "B" } else { "C" };
    let lead_score = if !phone.is_empty() { 68 } else { 45 };
    let clean_status = if !phone.is_empty() || !wechat.is_empty() {
        "cleaned"
    } else {
        "needs_review"
    };

    json!({
        "phone": phone,
        "wechat": wechat,
        "name": name,
        "company": company,
        "email": email,
        "city": city,
        "budget": budget,
        "intentSummary": intent_summary,
        "intentLevel": intent_level,
        "leadScore": lead_score,
        "tags": ["待核实线索"],
        "customFields": Value::Object(custom_fields),
        "cleanStatus": clean_status,
        "confidence": 0.6,
        "cleanNotes": "AI 引擎暂不可达，已执行本地基础规则规范化",
        "cleanMode": "api-local-fallback",
    })
}

/// Mirrors LeadsService.cleanLeadById() (lines 557-741).
pub async fn clean_lead_by_id(
    pool: &PgPool,
    gateway: &ProviderGateway,
    lead_id: Uuid,
    actor_label: &str,
    extra_raw_text: &str,
    tenant_id: &str,
) -> Result<Option<Value>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT l.id, l.site_id, l.conversation_id, l.visitor_id, l.phone, l.wechat, l.name, l.company,
                l.email, l.city, l.budget, l.intent_summary, l.custom_fields_json, l.raw_payload_json,
                s.name AS site_name, s.chat_mode, s.marketing_config_json
         FROM leads l
         JOIN sites s ON s.id = l.site_id
         WHERE l.id = $1 AND l.tenant_id = $2::uuid",
    )
    .bind(lead_id)
    .bind(tenant_id)
    .fetch_optional(pool)
    .await?;
    let Some(cur) = row else {
        return Err(sqlx::Error::Protocol("Lead not found".to_string()));
    };

    let site_id: Uuid = cur.try_get("site_id")?;
    let conversation_id: Option<Uuid> = cur.try_get("conversation_id").ok().flatten();
    let visitor_id: Option<Uuid> = cur.try_get("visitor_id").ok().flatten();
    let cur_phone: String = cur.try_get("phone").unwrap_or_default();
    let cur_wechat: String = cur.try_get("wechat").unwrap_or_default();
    let cur_name: String = cur.try_get("name").unwrap_or_default();
    let cur_company: String = cur.try_get("company").unwrap_or_default();
    let cur_email: String = cur.try_get("email").unwrap_or_default();
    let cur_city: String = cur.try_get("city").unwrap_or_default();
    let cur_budget: String = cur.try_get("budget").unwrap_or_default();
    let cur_intent_summary: String = cur.try_get("intent_summary").unwrap_or_default();
    let cur_custom_fields: Value = cur
        .try_get::<Option<Value>, _>("custom_fields_json")
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    let cur_raw_payload: Value = cur
        .try_get::<Option<Value>, _>("raw_payload_json")
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    let site_name: String = cur.try_get("site_name").unwrap_or_default();
    let chat_mode_raw: Option<String> = cur.try_get("chat_mode").ok();
    let marketing_json: Option<Value> = cur.try_get("marketing_config_json").ok();

    let chat_mode = normalize_chat_mode(
        chat_mode_raw
            .as_deref()
            .map(|s| Value::String(s.to_string()))
            .as_ref(),
    );
    let site_cfg = normalize_marketing_config(marketing_json.as_ref(), &site_name, chat_mode);
    let custom_field_defs = serde_json::to_value(&site_cfg.lead_form_config.custom_fields)
        .unwrap_or_else(|_| json!([]));

    let mut messages: Vec<Value> = Vec::new();
    if let Some(cid) = conversation_id {
        let msg_rows = sqlx::query(
            "SELECT sender_type, content, internal_note
             FROM messages
             WHERE conversation_id = $1 AND internal_note = FALSE
             ORDER BY created_at ASC LIMIT 24",
        )
        .bind(cid)
        .fetch_all(pool)
        .await?;
        for m in &msg_rows {
            messages.push(json!({
                "senderType": m.try_get::<String, _>("sender_type").unwrap_or_default(),
                "content": m.try_get::<String, _>("content").unwrap_or_default(),
                "internalNote": m.try_get::<bool, _>("internal_note").unwrap_or(false),
            }));
        }
    }

    let raw_payload_obj = cur_raw_payload
        .as_object()
        .cloned()
        .unwrap_or_default();
    let latest_sub: Value = match raw_payload_obj.get("latest") {
        Some(v) if v.is_object() => v.clone(),
        _ => Value::Object(raw_payload_obj.clone()),
    };
    let latest_sub_obj = latest_sub.as_object().cloned().unwrap_or_default();

    let latest_raw_text = if js_truthy(latest_sub_obj.get("rawText")) {
        js_string(latest_sub_obj.get("rawText")).trim().to_string()
    } else {
        String::new()
    };
    let trimmed_extra = extra_raw_text.trim();
    let raw_text = if !trimmed_extra.is_empty() && trimmed_extra != latest_raw_text {
        let mut parts: Vec<&str> = Vec::new();
        if !trimmed_extra.is_empty() {
            parts.push(trimmed_extra);
        }
        if !latest_raw_text.is_empty() {
            parts.push(&latest_raw_text);
        }
        parts.join("\n")
    } else if !latest_raw_text.is_empty() {
        latest_raw_text.clone()
    } else {
        trimmed_extra.to_string()
    };

    let existing_lead = json!({
        "phone": cur_phone,
        "wechat": cur_wechat,
        "name": cur_name,
        "company": cur_company,
        "email": cur_email,
        "city": cur_city,
        "budget": cur_budget,
        "intentSummary": cur_intent_summary,
        "customFields": cur_custom_fields,
    });
    let clean_payload = json!({
        "tenantId": tenant_id,
        "siteId": site_id.to_string(),
        "siteName": site_name,
        "rawText": raw_text,
        "rawForm": latest_sub,
        "messages": messages,
        "existingLead": existing_lead,
        "customFieldDefs": custom_field_defs,
    });

    let cleaned = match LeadCleanRequest::from_value(&clean_payload) {
        Ok(clean_req) => clean_lead_structured(&clean_req, gateway).await,
        Err(_) => build_local_fallback_clean(&raw_text, &latest_sub, &site_name),
    };

    let cleaned_phone = js_or(cleaned.get("phone"), "");
    let cleaned_wechat = js_or(cleaned.get("wechat"), "");
    let cleaned_name = js_or(cleaned.get("name"), "");
    let cleaned_company = js_or(cleaned.get("company"), "");
    let cleaned_email = js_or(cleaned.get("email"), "");
    let cleaned_city = js_or(cleaned.get("city"), "");
    let cleaned_budget = js_or(cleaned.get("budget"), "");
    let cleaned_intent_summary = js_or(cleaned.get("intentSummary"), "");
    let cleaned_intent_level = js_or(cleaned.get("intentLevel"), "");
    let cleaned_tags = cleaned
        .get("tags")
        .filter(|v| js_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let cleaned_custom = cleaned
        .get("customFields")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let cleaned_status = js_or(cleaned.get("cleanStatus"), "");
    let cleaned_confidence = cleaned.get("confidence").and_then(|v| v.as_f64());
    let cleaned_notes = js_or(cleaned.get("cleanNotes"), "");
    let cleaned_mode = js_or(cleaned.get("cleanMode"), "");
    let cleaned_lead_score_f = js_number(cleaned.get("leadScore"));

    // Guard against unique index conflicts.
    let mut safe_phone = if !cleaned_phone.is_empty() {
        cleaned_phone.clone()
    } else {
        cur_phone.clone()
    };
    if !safe_phone.is_empty() && safe_phone != cur_phone {
        let dup: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM leads WHERE tenant_id = $1::uuid AND site_id = $2 AND phone = $3 AND id <> $4 LIMIT 1",
        )
        .bind(tenant_id)
        .bind(site_id)
        .bind(&safe_phone)
        .bind(lead_id)
        .fetch_optional(pool)
        .await?;
        if dup.is_some() {
            safe_phone = cur_phone.clone();
        }
    }

    let mut safe_wechat = if !cleaned_wechat.is_empty() {
        cleaned_wechat.clone()
    } else {
        cur_wechat.clone()
    };
    if safe_phone.is_empty() && !safe_wechat.is_empty() && safe_wechat != cur_wechat {
        let dup: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM leads WHERE tenant_id = $1::uuid AND site_id = $2 AND phone = '' AND wechat = $3 AND id <> $4 LIMIT 1",
        )
        .bind(tenant_id)
        .bind(site_id)
        .bind(&safe_wechat)
        .bind(lead_id)
        .fetch_optional(pool)
        .await?;
        if dup.is_some() {
            safe_wechat = cur_wechat.clone();
        }
    }

    let mut merged_custom = cur_custom_fields
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (k, v) in &cleaned_custom {
        merged_custom.insert(k.clone(), v.clone());
    }

    sqlx::query(
        "UPDATE leads
         SET phone = $1,
             wechat = $2,
             name = COALESCE(NULLIF($3, ''), name),
             company = COALESCE(NULLIF($4, ''), company),
             email = COALESCE(NULLIF($5, ''), email),
             city = COALESCE(NULLIF($6, ''), city),
             budget = COALESCE(NULLIF($7, ''), budget),
             intent_summary = COALESCE(NULLIF($8, ''), intent_summary),
             intent_level = $9,
             lead_score = $10::int,
             tags_json = $11::jsonb,
             custom_fields_json = $12::jsonb,
             clean_status = $13,
             ai_confidence = $14::numeric,
             ai_cleaned_at = NOW(),
             clean_notes = $15,
             clean_mode = $16,
             updated_at = NOW()
         WHERE id = $17 AND tenant_id = $18::uuid",
    )
    .bind(&safe_phone)
    .bind(&safe_wechat)
    .bind(&cleaned_name)
    .bind(&cleaned_company)
    .bind(&cleaned_email)
    .bind(&cleaned_city)
    .bind(&cleaned_budget)
    .bind(&cleaned_intent_summary)
    .bind(&cleaned_intent_level)
    .bind(if cleaned_lead_score_f.is_finite() {
        cleaned_lead_score_f as i64
    } else {
        60
    })
    .bind(cleaned_tags.to_string())
    .bind(Value::Object(merged_custom).to_string())
    .bind(&cleaned_status)
    .bind(cleaned_confidence)
    .bind(&cleaned_notes)
    .bind(&cleaned_mode)
    .bind(lead_id)
    .bind(tenant_id)
    .execute(pool)
    .await?;

    if let Some(vid) = visitor_id {
        if !cleaned_name.is_empty() {
            sqlx::query(
                "UPDATE visitors SET name = CASE WHEN name IN ('网页访客', '匿名访客', '') THEN $1 ELSE name END WHERE id = $2",
            )
            .bind(&cleaned_name)
            .bind(vid)
            .execute(pool)
            .await?;
        }
    }

    let score_display = if cleaned_lead_score_f.is_finite() {
        js_number_to_string(cleaned_lead_score_f)
    } else {
        "60".to_string()
    };
    let summary = format!(
        "AI 结构化清洗完成（{} 类 / {} 分）：{}",
        cleaned_intent_level, score_display, cleaned_notes
    );
    log_activity(
        pool,
        tenant_id,
        lead_id,
        "ai_cleaned",
        actor_label,
        &summary,
        json!({
            "cleanStatus": cleaned_status,
            "cleanMode": cleaned_mode,
            "confidence": cleaned_confidence,
            "intentLevel": cleaned_intent_level,
            "leadScore": cleaned_lead_score_f,
        }),
    )
    .await;

    let cur_name_for_event = if !cleaned_name.is_empty() {
        cleaned_name.clone()
    } else {
        cur_name.clone()
    };
    crate::realtime::emit_lead_captured(tenant_id, json!({
        "leadId": lead_id.to_string(),
        "siteId": site_id.to_string(),
        "siteName": site_name,
        "conversationId": conversation_id.map(|c| c.to_string()),
        "phone": if safe_phone.is_empty() { String::new() } else { mask_phone(&safe_phone) },
        "wechat": safe_wechat,
        "name": cur_name_for_event,
        "cleanStatus": cleaned_status,
        "cleaned": true,
    }));

    let _ = js_num_value_pub; // keep helper referenced
    get_lead_with_site_row(pool, tenant_id, lead_id).await
}

/// Mirrors LeadsService.getLeadWithSiteRow + formatLeadRow.
pub async fn get_lead_with_site_row(
    pool: &PgPool,
    tenant_id: &str,
    lead_id: Uuid,
) -> Result<Option<Value>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT l.id, l.site_id, s.name AS site_name, s.theme_json AS site_theme_json,
                l.conversation_id, l.visitor_id, l.phone, l.wechat, l.name, l.company, l.email,
                l.city, l.budget, l.source_url, l.capture_channel, l.entry_channel, l.intent_summary,
                l.intent_level, l.lead_score::text AS lead_score, l.tags_json, l.custom_fields_json,
                l.raw_payload_json, l.clean_status, l.ai_confidence::text AS ai_confidence,
                l.ai_cleaned_at, l.clean_notes, l.clean_mode, l.owner_name, l.next_follow_up_at,
                l.status, l.submit_count, l.notes, l.created_at, l.updated_at
         FROM leads l
         JOIN sites s ON s.id = l.site_id
         WHERE l.id = $1 AND l.tenant_id = $2::uuid",
    )
    .bind(lead_id)
    .bind(tenant_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| format_lead_row(&r)))
}

fn format_lead_row(r: &sqlx::postgres::PgRow) -> Value {
    let theme: Value = r
        .try_get::<Option<Value>, _>("site_theme_json")
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    let theme_obj = theme.as_object();
    let site_name: String = r.try_get("site_name").unwrap_or_default();

    let raw_phone = r
        .try_get::<Option<String>, _>("phone")
        .ok()
        .flatten()
        .map(|s| s)
        .unwrap_or_default();
    let raw_wechat = r
        .try_get::<Option<String>, _>("wechat")
        .ok()
        .flatten()
        .unwrap_or_default();
    let (phone, wechat) = if let Some(stripped) = raw_phone.strip_prefix("wx:") {
        (String::new(), stripped.to_string())
    } else if !raw_wechat.is_empty() {
        (raw_phone.clone(), raw_wechat)
    } else {
        (raw_phone.clone(), String::new())
    };

    let tags = match r.try_get::<Option<Value>, _>("tags_json").ok().flatten() {
        Some(Value::Array(a)) => Value::Array(a),
        _ => json!([]),
    };
    let custom_fields = r
        .try_get::<Option<Value>, _>("custom_fields_json")
        .ok()
        .flatten()
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    let raw_payload = r
        .try_get::<Option<Value>, _>("raw_payload_json")
        .ok()
        .flatten()
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));

    let opt_str = |col: &str| -> String {
        r.try_get::<Option<String>, _>(col)
            .ok()
            .flatten()
            .unwrap_or_default()
    };
    let opt_uuid = |col: &str| -> Value {
        r.try_get::<Option<Uuid>, _>(col)
            .ok()
            .flatten()
            .map(|u| json!(u.to_string()))
            .unwrap_or(Value::Null)
    };
    let opt_iso = |col: &str| -> Value {
        let dt: Option<DateTime<Utc>> = r.try_get::<Option<DateTime<Utc>>, _>(col).ok().flatten();
        iso_opt(dt)
    };

    let short_name = theme_obj
        .map(|o| js_or(o.get("shortName"), &site_name))
        .unwrap_or_else(|| site_name.clone());
    let site_color = theme_obj
        .map(|o| js_or(o.get("themeColor"), "#0F62FE"))
        .unwrap_or_else(|| "#0F62FE".to_string());

    let lead_score_txt: String = r.try_get("lead_score").unwrap_or_default();
    let lead_score = if lead_score_txt.trim().is_empty() {
        60.0
    } else {
        lead_score_txt.parse::<f64>().unwrap_or(60.0)
    };
    let ai_conf_txt: Option<String> = r.try_get("ai_confidence").ok();
    let ai_confidence = match ai_conf_txt.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(t) => t
            .parse::<f64>()
            .map(js_num_value_pub)
            .unwrap_or(Value::Null),
        None => Value::Null,
    };

    let clean_status = {
        let s = opt_str("clean_status");
        if s.is_empty() { "pending".to_string() } else { s }
    };
    let capture_channel = {
        let s = opt_str("capture_channel");
        if s.is_empty() { "inline_card".to_string() } else { s }
    };
    let intent_level = {
        let s = opt_str("intent_level");
        if s.is_empty() { "B".to_string() } else { s }
    };
    let status = {
        let s = opt_str("status");
        if s.is_empty() { "new".to_string() } else { s }
    };
    let entry_channel_raw = opt_str("entry_channel");
    let entry_channel = normalize_entry_channel(if entry_channel_raw.is_empty() {
        None
    } else {
        Some(entry_channel_raw.as_str())
    });

    json!({
        "id": r.try_get::<Uuid, _>("id").map(|u| u.to_string()).unwrap_or_default(),
        "siteId": r.try_get::<Uuid, _>("site_id").map(|u| u.to_string()).unwrap_or_default(),
        "siteName": site_name,
        "siteShortName": short_name,
        "siteColor": site_color,
        "conversationId": opt_uuid("conversation_id"),
        "visitorId": opt_uuid("visitor_id"),
        "phone": phone,
        "wechat": wechat,
        "name": opt_str("name"),
        "company": opt_str("company"),
        "email": opt_str("email"),
        "city": opt_str("city"),
        "budget": opt_str("budget"),
        "sourceUrl": opt_str("source_url"),
        "captureChannel": capture_channel,
        "entryChannel": entry_channel,
        "intentSummary": opt_str("intent_summary"),
        "intentLevel": intent_level,
        "leadScore": js_num_value_pub(lead_score),
        "tags": tags,
        "customFields": custom_fields,
        "rawPayload": raw_payload,
        "cleanStatus": clean_status,
        "aiConfidence": ai_confidence,
        "aiCleanedAt": opt_iso("ai_cleaned_at"),
        "cleanNotes": opt_str("clean_notes"),
        "cleanMode": opt_str("clean_mode"),
        "ownerName": opt_str("owner_name"),
        "nextFollowUpAt": opt_iso("next_follow_up_at"),
        "status": status,
        "submitCount": r.try_get::<i32, _>("submit_count").unwrap_or(1),
        "notes": opt_str("notes"),
        "createdAt": opt_iso("created_at"),
        "updatedAt": opt_iso("updated_at"),
    })
}

async fn find_existing_by(
    pool: &PgPool,
    tenant_id: &str,
    site_id: Uuid,
    column: &str,
    value: &str,
) -> Result<Option<ExistingLead>, sqlx::Error> {
    let sql = format!(
        "SELECT id, raw_payload_json, custom_fields_json FROM leads WHERE tenant_id = $1::uuid AND site_id = $2 AND {column} = $3 LIMIT 1"
    );
    let row = sqlx::query(&sql)
        .bind(tenant_id)
        .bind(site_id)
        .bind(value)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| ExistingLead {
        id: r.get("id"),
        raw_payload_json: r.get("raw_payload_json"),
        custom_fields_json: r.get("custom_fields_json"),
    }))
}

async fn find_existing_by_conv(
    pool: &PgPool,
    tenant_id: &str,
    site_id: Uuid,
    conversation_id: Uuid,
) -> Result<Option<ExistingLead>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, raw_payload_json, custom_fields_json FROM leads WHERE tenant_id = $1::uuid AND site_id = $2 AND conversation_id = $3 ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(tenant_id)
    .bind(site_id)
    .bind(conversation_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| ExistingLead {
        id: r.get("id"),
        raw_payload_json: r.get("raw_payload_json"),
        custom_fields_json: r.get("custom_fields_json"),
    }))
}

async fn find_existing_by_visitor(
    pool: &PgPool,
    tenant_id: &str,
    site_id: Uuid,
    visitor_id: Uuid,
) -> Result<Option<ExistingLead>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, raw_payload_json, custom_fields_json FROM leads WHERE tenant_id = $1::uuid AND site_id = $2 AND visitor_id = $3 ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(tenant_id)
    .bind(site_id)
    .bind(visitor_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| ExistingLead {
        id: r.get("id"),
        raw_payload_json: r.get("raw_payload_json"),
        custom_fields_json: r.get("custom_fields_json"),
    }))
}

pub async fn log_activity(
    pool: &PgPool,
    tenant_id: &str,
    lead_id: Uuid,
    activity_type: &str,
    actor_label: &str,
    summary: &str,
    detail: Value,
) {
    let _ = sqlx::query(
        "INSERT INTO lead_activities (tenant_id, lead_id, activity_type, actor_label, summary, detail_json)
         VALUES ($1::uuid, $2, $3, $4, $5, $6::jsonb)",
    )
    .bind(tenant_id)
    .bind(lead_id)
    .bind(activity_type)
    .bind(actor_label)
    .bind(summary)
    .bind(detail.to_string())
    .execute(pool)
    .await;
}
