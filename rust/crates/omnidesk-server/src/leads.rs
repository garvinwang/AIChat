//! Port of the parts of apps/api/src/modules/leads.service.ts used by
//! WidgetController.prepareChatSession (lead detection -> upsertLead -> logActivity).
//!
//! NOTE: the fire-and-forget AI structured cleaning (cleanLeadById) is deferred
//! to task 2.5 (public lead capture + Python /v1/leads/clean integration).

use crate::chat_page_config::normalize_entry_channel;
use crate::util::js_slice;
use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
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
    pub source_url: Option<String>,
    pub intent_summary: Option<String>,
    pub raw_text: Option<String>,
    pub capture_channel: String,
    pub entry_channel: Option<String>,
    pub skip_clean: bool,
}

struct ExistingLead {
    id: Uuid,
    raw_payload_json: Option<Value>,
    custom_fields_json: Option<Value>,
}

struct LeadReturned {
    id: Uuid,
    submit_count: i32,
    clean_status: String,
    conversation_id: Option<Uuid>,
}

pub async fn upsert_lead(
    pool: &PgPool,
    params: &UpsertLeadParams,
    tenant_id: &str,
) -> Result<Uuid, sqlx::Error> {
    let phone = normalize_china_phone(params.phone.as_deref());
    let wechat = js_slice(params.wechat.as_deref().unwrap_or("").trim(), 60);
    let name = String::new();
    let company = String::new();
    let email = String::new();
    let city = String::new();
    let budget = String::new();
    let db_channel = map_capture_channel(&params.capture_channel);
    let db_entry_channel = normalize_entry_channel(params.entry_channel.as_deref());

    let raw_text_val = params.raw_text.clone().unwrap_or_default();
    let has_custom_data = !raw_text_val.trim().is_empty() || !email.is_empty();
    if phone.is_empty() && wechat.is_empty() && !has_custom_data {
        return Err(sqlx::Error::Protocol(
            "请提供有效的手机号、微信号或待 AI 解析的表单/文本内容".to_string(),
        ));
    }

    let now_iso = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let submission_entry = json!({
        "at": now_iso,
        "channel": db_channel,
        "phone": params.phone.clone().unwrap_or_default(),
        "wechat": params.wechat.clone().unwrap_or_default(),
        "name": "",
        "company": "",
        "email": "",
        "city": "",
        "budget": "",
        "intentSummary": params.intent_summary.clone().unwrap_or_default(),
        "customFields": {},
        "rawText": raw_text_val,
    });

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

        let merged_custom = ex
            .custom_fields_json
            .clone()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({}));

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
             RETURNING id, submit_count, clean_status, conversation_id",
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
        .bind(merged_custom.to_string())
        .bind(next_raw.to_string())
        .bind(params.skip_clean)
        .bind(ex.id)
        .fetch_one(pool)
        .await?;
        (
            LeadReturned {
                id: row.try_get("id")?,
                submit_count: row.try_get("submit_count")?,
                clean_status: row.try_get("clean_status")?,
                conversation_id: row.try_get("conversation_id")?,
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
             RETURNING id, submit_count, clean_status, conversation_id",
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
        .bind(json!({}).to_string())
        .bind(initial_raw.to_string())
        .bind(if params.skip_clean { "cleaned" } else { "pending" })
        .bind("")
        .fetch_one(pool)
        .await?;
        (
            LeadReturned {
                id: row.try_get("id")?,
                submit_count: row.try_get("submit_count")?,
                clean_status: row.try_get("clean_status")?,
                conversation_id: row.try_get("conversation_id")?,
            },
            false,
        )
    };

    let lead_id = lead.id;
    let mut effective_conv_id = params.conversation_id.or(lead.conversation_id);

    // If only visitorId was given, attach the recent conversation of that visitor.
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
            let mut attrs = serde_json::Map::new();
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
        db_channel,
        &summary,
        json!({ "channel": db_channel, "submitCount": lead.submit_count }),
    )
    .await;

    // Fire-and-forget AI structured cleaning (cleanLeadById) is ported in task 2.5.
    let _ = (&lead.clean_status, &params.site_name);

    Ok(lead_id)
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
