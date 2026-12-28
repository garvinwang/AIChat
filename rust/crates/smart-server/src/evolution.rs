//! Conversation evolution flywheel (port of origin/main's evolution.service.ts +
//! evolution.controller.ts, adapted to the Rust single backend, multi-tenant SaaS,
//! billing AI gate and worker-only watchtower).

use crate::ai_chat::ChatRequest;
use crate::audit::{self, AuditActor};
use crate::auth::{client_ip, require_auth, Actor};
use crate::billing;
use crate::error::ApiError;
use crate::evolution_coach as coach;
use crate::evolution_coach::{
    ATTR_AGENT_PERSUADED, ATTR_HUMAN_CLOSER, ATTR_SPONTANEOUS,
};
use crate::marketing_defaults::{normalize_chat_mode, normalize_marketing_config};
use crate::prompts::{self, AgentPromptProfile};
use crate::state::AppState;
use crate::unconverted::build_direct_conv_converted_sql;
use crate::util::{iso_utc, js_slice};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::pool::PoolConnection;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, Row};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

const SWEEP_INTERVAL_SECS_DEFAULT: u64 = 300;
const SWEEP_INITIAL_DELAY_SECS_DEFAULT: u64 = 45;
const LEAD_QUIET_WINDOW_MINUTES: i64 = 10;
const AUTO_PROPOSAL_MIN_UNUSED_INSIGHTS: i64 = 3;
const AUTO_PROPOSAL_DAILY_CAP_PER_SITE: i64 = 3;
const AUTO_PROPOSAL_BACKOFF_SECS: u64 = 30 * 60;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/evolution/summary", get(get_summary))
        .route("/api/v1/evolution/sweep", post(post_sweep))
        .route(
            "/api/v1/evolution/conversations/{conversation_id}/extract",
            post(post_extract),
        )
        .route("/api/v1/evolution/insights", get(list_insights))
        .route("/api/v1/evolution/proposals", get(list_proposals))
        .route(
            "/api/v1/evolution/proposals/generate",
            post(post_generate_proposals),
        )
        .route(
            "/api/v1/evolution/proposals/{id}/ab-test",
            post(post_ab_test),
        )
        .route("/api/v1/evolution/proposals/{id}/apply", post(post_apply))
        .route(
            "/api/v1/evolution/proposals/{id}/reject",
            post(post_reject),
        )
        .route(
            "/api/v1/evolution/proposals/{id}/rollback",
            post(post_rollback),
        )
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn db_err(e: sqlx::Error) -> ApiError {
    ApiError::Internal(e.to_string())
}

fn conflict(msg: &str) -> ApiError {
    ApiError::Coded {
        status: StatusCode::CONFLICT,
        code: "CONFLICT".into(),
        message: msg.to_string(),
    }
}

fn ai_unavailable(msg: &str) -> ApiError {
    ApiError::Coded {
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: "AI_UNAVAILABLE".into(),
        message: msg.to_string(),
    }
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

fn parse_json_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

fn parse_uuid_field(raw: &str, label: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::BadRequest(format!("Invalid {label}")))
}

fn is_uuid_str(raw: &str) -> bool {
    Uuid::parse_str(raw).is_ok()
}

fn body_bool(v: &Value, key: &str, default: bool) -> Result<bool, ApiError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(ApiError::BadRequest(format!("Invalid {key}"))),
    }
}

fn body_opt_i64(v: &Value, key: &str, min: i64, max: i64, default: i64) -> Result<i64, ApiError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => {
            let Some(x) = n.as_i64() else {
                return Err(ApiError::BadRequest(format!("Invalid {key}")));
            };
            if x < min || x > max {
                return Err(ApiError::BadRequest(format!("Invalid {key}")));
            }
            Ok(x)
        }
        _ => Err(ApiError::BadRequest(format!("Invalid {key}"))),
    }
}

fn body_opt_str(v: &Value, key: &str, max_len: usize) -> Result<Option<String>, ApiError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if s.chars().count() > max_len {
                return Err(ApiError::BadRequest(format!("Field {key} too long")));
            }
            Ok(Some(s.clone()))
        }
        _ => Err(ApiError::BadRequest(format!("Invalid {key}"))),
    }
}

fn row_str(row: &PgRow, col: &str) -> String {
    row.try_get::<Option<String>, _>(col)
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn row_opt_str(row: &PgRow, col: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(col).ok().flatten()
}

fn row_uuid(row: &PgRow, col: &str) -> Option<Uuid> {
    row.try_get::<Option<Uuid>, _>(col).ok().flatten()
}

fn row_i64(row: &PgRow, col: &str, default: i64) -> i64 {
    row.try_get::<Option<i64>, _>(col)
        .ok()
        .flatten()
        .or_else(|| row.try_get::<Option<i32>, _>(col).ok().flatten().map(|v| v as i64))
        .unwrap_or(default)
}

fn row_bool(row: &PgRow, col: &str, default: bool) -> bool {
    row.try_get::<Option<bool>, _>(col).ok().flatten().unwrap_or(default)
}

fn row_dt(row: &PgRow, col: &str) -> Option<DateTime<Utc>> {
    row.try_get::<Option<DateTime<Utc>>, _>(col).ok().flatten()
}

fn dt_json(dt: Option<DateTime<Utc>>) -> Value {
    dt.map(|d| Value::String(iso_utc(d))).unwrap_or(Value::Null)
}

fn uuid_json(id: Option<Uuid>) -> Value {
    id.map(|u| Value::String(u.to_string())).unwrap_or(Value::Null)
}

fn row_json(row: &PgRow, col: &str) -> Value {
    row.try_get::<Option<Value>, _>(col)
        .ok()
        .flatten()
        .unwrap_or(Value::Null)
}

fn parse_confidence(row: &PgRow, col: &str, default: f64) -> f64 {
    row_opt_str(row, col)
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|f| f.is_finite())
        .unwrap_or(default)
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

async fn resolve_site_filter(
    pool: &PgPool,
    tenant_id: &str,
    raw: Option<&str>,
    strict: bool,
) -> Result<Option<Uuid>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "all" {
        return Ok(None);
    }
    let Ok(site_uuid) = Uuid::parse_str(trimmed) else {
        if strict {
            return Err(ApiError::BadRequest("Invalid siteId".into()));
        }
        return Ok(None);
    };
    let exists: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
    )
    .bind(site_uuid)
    .bind(tenant_id)
    .fetch_optional(pool)
    .await
    .map_err(db_err)?;
    if exists.is_none() {
        return Err(ApiError::NotFound("Site not found".into()));
    }
    Ok(Some(site_uuid))
}

async fn platform_faq_settings(state: &AppState) -> Result<crate::faq_portal_config::FullFaqSettings, ApiError> {
    crate::faq_portal::get_platform_settings(state)
        .await
        .map_err(ApiError::Internal)
}

// ---------------------------------------------------------------------------
// PostgreSQL session advisory locks (single-flight sweep + per-conversation lock)
// ---------------------------------------------------------------------------

struct AdvisoryLock {
    conn: PoolConnection<Postgres>,
    key: String,
}

async fn try_acquire_advisory(pool: &PgPool, key: &str) -> Result<Option<AdvisoryLock>, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let ok: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1, 0))")
        .bind(key)
        .fetch_one(&mut *conn)
        .await?;
    if ok {
        Ok(Some(AdvisoryLock {
            conn,
            key: key.to_string(),
        }))
    } else {
        Ok(None)
    }
}

async fn release_advisory(mut lock: AdvisoryLock) {
    let key = lock.key.clone();
    let _ = sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
        .bind(&key)
        .execute(&mut *lock.conn)
        .await;
}

// ---------------------------------------------------------------------------
// Redis optional helpers (proposal backoff)
// ---------------------------------------------------------------------------

async fn redis_backoff_active(state: &AppState, key: &str) -> bool {
    let Some(mut conn) = state.redis.clone() else {
        return false;
    };
    let cmd = format!("lock:{key}");
    let res: Result<Option<String>, redis::RedisError> = redis::cmd("GET")
        .arg(&cmd)
        .query_async(&mut conn)
        .await;
    matches!(res, Ok(Some(_)))
}

async fn redis_set_backoff(state: &AppState, key: &str, secs: u64) {
    let Some(mut conn) = state.redis.clone() else {
        return;
    };
    let cmd = format!("lock:{key}");
    let _: Result<Option<String>, redis::RedisError> = redis::cmd("SET")
        .arg(&cmd)
        .arg("1")
        .arg("EX")
        .arg(secs)
        .arg("NX")
        .query_async(&mut conn)
        .await;
}

// ---------------------------------------------------------------------------
// Local analytics SQL (mirrors admin_dashboard / admin_conversations)
// ---------------------------------------------------------------------------

struct LocalConvAnalytics {
    has_valid_lead: String,
    is_converted: String,
    is_completed: String,
    is_engaged: String,
    is_unconverted: String,
    reason_case_expr: String,
}

fn local_conv_analytics(c: &str) -> LocalConvAnalytics {
    let has_valid_lead = format!(
        r#"(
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
  )"#
    );
    let is_completed = format!(
        "({c}.status = 'resolved' OR {c}.updated_at <= NOW() - INTERVAL '30 minutes')"
    );
    let is_engaged = format!(
        "({c}.visitor_turn_count >= 2 OR {c}.high_intent_hit = TRUE OR {c}.lead_card_shown_count >= 1)"
    );
    let is_converted = has_valid_lead.clone();
    let is_unconverted = format!("(NOT {has_valid_lead} AND {is_completed} AND {is_engaged})");
    let has_gap_or_handoff = format!(
        r#"(
    {c}.status IN ('handoff_pending', 'human_active')
    OR ({c}.ai_confidence_avg IS NOT NULL AND {c}.ai_confidence_avg < 0.72)
    OR EXISTS (
      SELECT 1 FROM qa_evaluations q_gap
      WHERE q_gap.conversation_id = {c}.id
        AND q_gap.knowledge_gap_topic IS NOT NULL
        AND BTRIM(q_gap.knowledge_gap_topic) <> ''
    )
  )"#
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
        r#"CASE
    WHEN {reason_objection} THEN 'objection'
    WHEN {reason_gap_or_handoff} THEN 'gap_or_handoff'
    WHEN {reason_card_ignored} THEN 'card_ignored'
    WHEN {reason_no_invite} THEN 'no_invite'
    ELSE NULL
  END"#
    );
    LocalConvAnalytics {
        has_valid_lead,
        is_converted,
        is_completed,
        is_engaged,
        is_unconverted,
        reason_case_expr,
    }
}

fn watchtower_predicates(
    c_alias: &str,
    s_alias: &str,
    include_active_converted: bool,
    auto_faq_enabled: bool,
) -> (String, String, String) {
    let direct = build_direct_conv_converted_sql(c_alias);
    let analytics = local_conv_analytics(c_alias);
    let index_eligibility = format!(
        "({c_alias}.visitor_turn_count >= 1 OR {c_alias}.lead_captured = TRUE)"
    );
    let converted_quiet_expr = if include_active_converted {
        format!("({direct})")
    } else {
        format!(
            "({direct} AND ({c_alias}.status = 'resolved' OR {c_alias}.updated_at <= NOW() - INTERVAL '{LEAD_QUIET_WINDOW_MINUTES} minutes'))"
        )
    };
    let pending_converted = format!(
        "({index_eligibility}
    AND {converted_quiet_expr}
    AND (
      {c_alias}.evolution_analyzed_at IS NULL
      OR {c_alias}.evolution_analyzed_turn < GREATEST({c_alias}.visitor_turn_count, 1)
      OR NOT EXISTS (
        SELECT 1 FROM lead_conversation_insights li
        WHERE li.tenant_id = {c_alias}.tenant_id AND li.conversation_id = {c_alias}.id
      )
    ))"
    );
    let pending_settled = if auto_faq_enabled {
        format!(
            "({index_eligibility}
    AND NOT ({direct})
    AND COALESCE(({s_alias}.faq_config_json->>'faqEnabled')::boolean, TRUE) = TRUE
    AND {}
    AND {}
    AND (
      {c_alias}.evolution_analyzed_at IS NULL
      OR {c_alias}.evolution_analyzed_turn + 2 <= {c_alias}.visitor_turn_count
    ))",
            analytics.is_completed, analytics.is_engaged
        )
    } else {
        "FALSE".to_string()
    };
    (direct, pending_converted, pending_settled)
}

// ---------------------------------------------------------------------------
// Conversion window metrics
// ---------------------------------------------------------------------------

async fn compute_site_conversion_window(
    pool: &PgPool,
    tenant_id: &str,
    site_id: Uuid,
    after: Option<DateTime<Utc>>,
) -> Result<Value, ApiError> {
    let analytics = local_conv_analytics("c");
    let (since_sql, bind_after) = if after.is_some() {
        (
            "c.created_at >= $3::timestamptz AND c.created_at <= $3::timestamptz + INTERVAL '7 days'",
            true,
        )
    } else {
        ("c.created_at >= NOW() - INTERVAL '7 days'", false)
    };
    let sql = format!(
        "SELECT
           COUNT(*) FILTER (WHERE {})::int AS converted_cnt,
           COUNT(*) FILTER (WHERE {})::int AS unconverted_cnt,
           COUNT(*) FILTER (WHERE c.lead_card_shown_count >= 1 AND ({} OR {}))::int AS card_total_cnt,
           COUNT(*) FILTER (WHERE c.lead_card_shown_count >= 1 AND {})::int AS card_conv_cnt
         FROM conversations c
         WHERE c.tenant_id = $1::uuid AND c.site_id = $2::uuid AND {since_sql}",
        analytics.is_converted,
        analytics.is_unconverted,
        analytics.is_converted,
        analytics.is_completed,
        analytics.is_converted
    );
    let mut q = sqlx::query(&sql).bind(tenant_id).bind(site_id);
    if bind_after {
        if let Some(ts) = after {
            q = q.bind(ts);
        }
    }
    let row = q.fetch_optional(pool).await.map_err(db_err)?;
    let converted = row.as_ref().map(|r| row_i64(r, "converted_cnt", 0)).unwrap_or(0);
    let unconverted = row.as_ref().map(|r| row_i64(r, "unconverted_cnt", 0)).unwrap_or(0);
    let card_total = row.as_ref().map(|r| row_i64(r, "card_total_cnt", 0)).unwrap_or(0);
    let card_conv = row.as_ref().map(|r| row_i64(r, "card_conv_cnt", 0)).unwrap_or(0);
    let denom = converted + unconverted;
    let conversion_rate = if denom > 0 {
        Some(round1((converted as f64 / denom as f64) * 100.0))
    } else {
        None
    };
    let card_rate = if card_total > 0 {
        Some(round1((card_conv as f64 / card_total as f64) * 100.0))
    } else {
        None
    };
    Ok(json!({
        "convertedCount": converted,
        "unconvertedCount": unconverted,
        "sampleCount": denom,
        "conversionRatePct": conversion_rate,
        "cardConversionPct": card_rate,
    }))
}

// ---------------------------------------------------------------------------
// Insight formatting / fetching
// ---------------------------------------------------------------------------

const INSIGHT_SELECT: &str = "i.id, i.tenant_id, i.site_id, i.conversation_id, i.lead_id, i.attribution_type, i.buyer_core_intent, i.converted_at_turn, i.winning_utterance, i.visitor_trigger_quote, i.effective_hook, i.objection_resolved, i.tactic_tags, i.coaching_takeaway, i.extracted_faq_count, i.confidence::text AS confidence_text, i.engine_mode, i.used_in_proposal, i.analyzed_turn_count, i.created_at, i.updated_at";

fn format_insight_row(row: &PgRow, site_name: Option<&str>) -> Value {
    let attr = row_str(row, "attribution_type");
    let attr = if matches!(
        attr.as_str(),
        ATTR_HUMAN_CLOSER | ATTR_AGENT_PERSUADED | ATTR_SPONTANEOUS
    ) {
        attr
    } else {
        ATTR_AGENT_PERSUADED.to_string()
    };
    let tags: Vec<String> = row
        .try_get::<Option<Vec<String>>, _>("tactic_tags")
        .ok()
        .flatten()
        .unwrap_or_default();
    let site_id = row_uuid(row, "site_id");
    let site_name_val = site_name
        .map(|s| s.to_string())
        .or_else(|| row_opt_str(row, "site_name"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未知站点".to_string());
    json!({
        "id": uuid_json(row_uuid(row, "id")),
        "siteId": uuid_json(site_id),
        "siteName": site_name_val,
        "conversationId": uuid_json(row_uuid(row, "conversation_id")),
        "leadId": uuid_json(row_uuid(row, "lead_id")),
        "attributionType": attr,
        "attributionLabel": coach::attribution_label(&attr),
        "buyerCoreIntent": row_str(row, "buyer_core_intent"),
        "convertedAtTurn": row_i64(row, "converted_at_turn", 1),
        "winningUtterance": row_str(row, "winning_utterance"),
        "visitorTriggerQuote": row_str(row, "visitor_trigger_quote"),
        "effectiveHook": row_str(row, "effective_hook"),
        "objectionResolved": row_str(row, "objection_resolved"),
        "tacticTags": tags,
        "coachingTakeaway": row_str(row, "coaching_takeaway"),
        "extractedFaqCount": row_i64(row, "extracted_faq_count", 0),
        "confidence": parse_confidence(row, "confidence_text", 0.85),
        "engineMode": row_str(row, "engine_mode"),
        "usedInProposal": row_bool(row, "used_in_proposal", false),
        "analyzedTurnCount": row_i64(row, "analyzed_turn_count", 0),
        "createdAt": dt_json(row_dt(row, "created_at")),
        "updatedAt": dt_json(row_dt(row, "updated_at")),
    })
}

pub async fn get_insight_for_conversation(
    pool: &PgPool,
    tenant_id: &str,
    conversation_id: &str,
) -> Result<Option<Value>, ApiError> {
    let Ok(conv_uuid) = Uuid::parse_str(conversation_id) else {
        return Ok(None);
    };
    let direct = build_direct_conv_converted_sql("c");
    let sql = format!(
        "SELECT {INSIGHT_SELECT}, s.name AS site_name
         FROM lead_conversation_insights i
         JOIN conversations c ON c.id = i.conversation_id
         JOIN sites s ON s.id = i.site_id
         LEFT JOIN leads l ON l.id = i.lead_id
         WHERE i.tenant_id = $1::uuid
           AND i.conversation_id = $2::uuid
           AND ({direct})
           AND (i.lead_id IS NULL OR (l.id IS NOT NULL AND l.status != 'invalid'))
         LIMIT 1"
    );
    let row = sqlx::query(&sql)
        .bind(tenant_id)
        .bind(conv_uuid)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
    Ok(row.as_ref().map(|r| format_insight_row(r, None)))
}

pub async fn cleanup_invalid_insights_for_lead(
    pool: &PgPool,
    tenant_id: &str,
    lead_id: Option<Uuid>,
    conversation_id: Option<Uuid>,
    visitor_id: Option<Uuid>,
    site_id: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    let direct = build_direct_conv_converted_sql("c");
    let sql = format!(
        "DELETE FROM lead_conversation_insights i
         USING conversations c
         WHERE i.conversation_id = c.id
           AND i.tenant_id = $1::uuid
           AND (
             ($2::uuid IS NOT NULL AND i.lead_id = $2::uuid)
             OR ($3::uuid IS NOT NULL AND c.id = $3::uuid)
             OR ($4::uuid IS NOT NULL AND c.visitor_id = $4::uuid AND c.site_id = $5::uuid)
           )
           AND NOT ({direct})"
    );
    sqlx::query(&sql)
        .bind(tenant_id)
        .bind(lead_id)
        .bind(conversation_id)
        .bind(visitor_id)
        .bind(site_id)
        .execute(pool)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Proposal formatting / enrichment
// ---------------------------------------------------------------------------

const PROPOSAL_SELECT: &str = "p.id, p.tenant_id, p.site_id, p.prompt_id, p.target_scope, p.target_field, p.patch_mode, p.title, p.diagnosis_summary, p.expected_impact, p.before_value, p.suggested_value, p.snippet_only, p.replay_test_message, p.replay_history_json, p.evidence_json, p.source_conversation_ids, p.source_insight_ids, p.fingerprint, p.confidence::text AS confidence_text, p.engine_mode, p.status, p.applied_value, p.applied_prompt_revision_id, p.prev_snapshot_json, p.baseline_metrics_json, p.reject_reason, p.reviewed_by, p.reviewed_at, p.created_at, p.updated_at";

struct SiteMeta {
    id: Uuid,
    name: String,
    short_name: String,
    prompt_id: Option<Uuid>,
}

struct PromptMeta {
    id: Uuid,
    name: String,
    site_ids: Vec<Uuid>,
    is_default: bool,
    enabled: bool,
    version: i64,
    bound_site_ids: Vec<Uuid>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    profile_json: Value,
}

fn compute_is_prompt_shared(prompt: Option<&PromptMeta>, site_id: Option<Uuid>) -> bool {
    let Some(p) = prompt else {
        return false;
    };
    if p.site_ids.is_empty() || p.is_default {
        return true;
    }
    let mut reached: HashSet<Uuid> = p.site_ids.iter().copied().collect();
    for s in &p.bound_site_ids {
        reached.insert(*s);
    }
    match site_id {
        None => reached.len() > 1,
        Some(sid) => reached.iter().any(|x| *x != sid),
    }
}

async fn load_proposal_maps(
    pool: &PgPool,
    tenant_id: &str,
) -> Result<(HashMap<Uuid, SiteMeta>, HashMap<Uuid, PromptMeta>), ApiError> {
    let site_rows = sqlx::query(
        "SELECT id, name, theme_json, prompt_id FROM sites WHERE tenant_id = $1::uuid",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let mut site_map: HashMap<Uuid, SiteMeta> = HashMap::new();
    let mut bound: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for s in &site_rows {
        let Some(sid) = row_uuid(s, "id") else { continue };
        let name = row_str(s, "name");
        let theme = row_json(s, "theme_json");
        let short_name = theme
            .get("shortName")
            .and_then(|v| v.as_str())
            .filter(|x| !x.is_empty())
            .unwrap_or(&name)
            .to_string();
        let prompt_id = row_uuid(s, "prompt_id");
        if let Some(pid) = prompt_id {
            bound.entry(pid).or_default().push(sid);
        }
        site_map.insert(
            sid,
            SiteMeta {
                id: sid,
                name,
                short_name,
                prompt_id,
            },
        );
    }

    let prompt_rows = sqlx::query(
        "SELECT * FROM agent_prompts WHERE tenant_id = $1::uuid ORDER BY is_default DESC, updated_at DESC",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let mut prompt_map: HashMap<Uuid, PromptMeta> = HashMap::new();
    for p in &prompt_rows {
        let Some(pid) = row_uuid(p, "id") else { continue };
        let profile = prompts::to_profile(p).ok();
        let profile_json = profile
            .as_ref()
            .and_then(|x| serde_json::to_value(x).ok())
            .unwrap_or_else(|| json!({}));
        let site_ids: Vec<Uuid> = p
            .try_get::<Option<Vec<Uuid>>, _>("site_ids")
            .ok()
            .flatten()
            .unwrap_or_default();
        let bound_sites = bound.get(&pid).cloned().unwrap_or_default();
        prompt_map.insert(
            pid,
            PromptMeta {
                id: pid,
                name: row_str(p, "name"),
                site_ids,
                is_default: row_bool(p, "is_default", false),
                enabled: row_bool(p, "enabled", false),
                version: row_i64(p, "version", 1),
                bound_site_ids: bound_sites,
                created_at: row_dt(p, "created_at").unwrap_or_else(Utc::now),
                updated_at: row_dt(p, "updated_at").unwrap_or_else(Utc::now),
                profile_json,
            },
        );
    }
    Ok((site_map, prompt_map))
}

fn resolve_live_prompt_in_memory<'a>(
    site_map: &HashMap<Uuid, SiteMeta>,
    prompt_map: &'a HashMap<Uuid, PromptMeta>,
    site_id: Option<Uuid>,
    fallback_pid: Option<Uuid>,
) -> Option<&'a PromptMeta> {
    if let Some(sid) = site_id {
        if let Some(s_meta) = site_map.get(&sid) {
            if let Some(pid) = s_meta.prompt_id {
                if let Some(bound) = prompt_map.get(&pid) {
                    if bound.enabled {
                        return Some(bound);
                    }
                }
            }
        }
        let mut scoped: Vec<&PromptMeta> = prompt_map
            .values()
            .filter(|p| p.enabled && p.site_ids.contains(&sid))
            .collect();
        scoped.sort_by(|a, b| {
            b.is_default
                .cmp(&a.is_default)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        if let Some(p) = scoped.first() {
            return Some(*p);
        }
        let mut default: Vec<&PromptMeta> = prompt_map
            .values()
            .filter(|p| p.enabled && p.is_default)
            .collect();
        default.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        if let Some(p) = default.first() {
            return Some(*p);
        }
        let mut fallback: Vec<&PromptMeta> = prompt_map
            .values()
            .filter(|p| p.enabled && p.site_ids.is_empty())
            .collect();
        fallback.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        if let Some(p) = fallback.first() {
            return Some(*p);
        }
        return None;
    }
    fallback_pid.and_then(|pid| prompt_map.get(&pid))
}

async fn enrich_proposal_rows(
    pool: &PgPool,
    tenant_id: &str,
    rows: &[PgRow],
) -> Result<Vec<Value>, ApiError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let (site_map, prompt_map) = load_proposal_maps(pool, tenant_id).await?;
    let mut out: Vec<Value> = Vec::new();
    for r in rows {
        let Some(proposal_id) = row_uuid(r, "id") else { continue };
        let _ = proposal_id;
        let sid = row_uuid(r, "site_id");
        let stored_pid = row_uuid(r, "prompt_id");
        let status = row_str(r, "status");
        let scope = row_str(r, "target_scope");
        let field = row_str(r, "target_field");
        let s_meta = sid.and_then(|x| site_map.get(&x));
        let p_meta = if status == "pending" && scope == "agent_prompt" {
            resolve_live_prompt_in_memory(&site_map, &prompt_map, sid, stored_pid)
        } else {
            stored_pid.and_then(|pid| prompt_map.get(&pid))
        };
        let effective_pid = p_meta.map(|p| p.id).or(stored_pid);
        let reviewed_at = row_dt(r, "reviewed_at");
        let baseline_metrics = row_json(r, "baseline_metrics_json");
        let mut post_metrics: Value = Value::Null;
        if status == "applied" {
            if let (Some(site_uuid), Some(reviewed)) = (sid, reviewed_at) {
                let mut post = compute_site_conversion_window(
                    pool,
                    tenant_id,
                    site_uuid,
                    Some(reviewed),
                )
                .await?;
                let base_rate = baseline_metrics
                    .get("conversionRatePct")
                    .and_then(|v| v.as_f64());
                let post_rate = post
                    .get("conversionRatePct")
                    .and_then(|v| v.as_f64());
                let delta = match (base_rate, post_rate) {
                    (Some(b), Some(p)) => Some(round1(p - b)),
                    _ => None,
                };
                let elapsed_hours = ((Utc::now() - reviewed).num_seconds() as f64 / 3600.0)
                    .max(0.0)
                    .round() as i64;
                if let Some(obj) = post.as_object_mut() {
                    obj.insert("elapsedHours".into(), json!(elapsed_hours));
                    obj.insert("deltaPct".into(), json!(delta));
                }
                post_metrics = post;
            }
        }
        let prompt_shared = scope == "agent_prompt" && compute_is_prompt_shared(p_meta, sid);
        let mut display_before = row_str(r, "before_value");
        let mut display_suggested = row_str(r, "suggested_value");
        if status == "pending" && scope == "agent_prompt" {
            if let Some(pm) = p_meta {
                let live_val = coach::read_prompt_field_value(&pm.profile_json, &field);
                if live_val != display_before {
                    display_before = live_val.clone();
                    let snippet = row_str(r, "snippet_only").trim().to_string();
                    if row_str(r, "patch_mode") == "append_snippet" && !snippet.is_empty() {
                        display_suggested = if live_val.contains(&snippet) {
                            live_val
                        } else if live_val.is_empty() {
                            snippet
                        } else {
                            format!("{live_val}\n\n{snippet}")
                        };
                    }
                }
            }
        }
        let replay_history = row_json(r, "replay_history_json");
        let evidence = {
            let e = row_json(r, "evidence_json");
            if e.is_object() {
                e
            } else {
                json!({
                    "positiveCount": 0,
                    "negativeCount": 0,
                    "positiveSamples": [],
                    "negativeSamples": []
                })
            }
        };
        let source_conv_ids: Vec<String> = r
            .try_get::<Option<Vec<Uuid>>, _>("source_conversation_ids")
            .ok()
            .flatten()
            .unwrap_or_default()
            .into_iter()
            .map(|u| u.to_string())
            .collect();
        let prev_snapshot = row_json(r, "prev_snapshot_json");
        let can_rollback = status == "applied" && prev_snapshot.is_object();
        let prompt_name = p_meta.map(|p| p.name.clone()).filter(|s| !s.is_empty());
        let prompt_version = p_meta.map(|p| p.version);
        let target_field_label = {
            let label = coach::target_field_label(&field);
            if label.is_empty() {
                field.clone()
            } else {
                label.to_string()
            }
        };
        out.push(json!({
            "id": uuid_json(Some(proposal_id)),
            "siteId": uuid_json(sid),
            "siteName": s_meta.map(|s| s.short_name.clone()).unwrap_or_else(|| "全局通用".to_string()),
            "siteFullName": s_meta.map(|s| s.name.clone()).unwrap_or_else(|| "全局通用".to_string()),
            "promptId": uuid_json(effective_pid),
            "promptName": prompt_name,
            "promptVersion": prompt_version,
            "promptSharedAcrossSites": prompt_shared,
            "targetScope": scope,
            "targetField": field,
            "targetFieldLabel": target_field_label,
            "patchMode": row_str(r, "patch_mode"),
            "title": row_str(r, "title"),
            "diagnosisSummary": row_str(r, "diagnosis_summary"),
            "expectedImpact": row_str(r, "expected_impact"),
            "beforeValue": display_before,
            "suggestedValue": display_suggested,
            "snippetOnly": row_str(r, "snippet_only"),
            "replayTestMessage": row_str(r, "replay_test_message"),
            "replayHistory": if replay_history.is_array() { replay_history } else { json!([]) },
            "evidence": evidence,
            "sourceConversationIds": source_conv_ids,
            "confidence": parse_confidence(r, "confidence_text", 0.85),
            "engineMode": row_str(r, "engine_mode"),
            "status": status,
            "appliedValue": row_opt_str(r, "applied_value"),
            "canRollback": can_rollback,
            "baselineMetrics": if baseline_metrics.is_object() { baseline_metrics } else { json!({}) },
            "postMetrics": post_metrics,
            "rejectReason": row_opt_str(r, "reject_reason"),
            "reviewedBy": row_opt_str(r, "reviewed_by"),
            "reviewedAt": dt_json(reviewed_at),
            "createdAt": dt_json(row_dt(r, "created_at")),
            "updatedAt": dt_json(row_dt(r, "updated_at")),
        }));
    }
    Ok(out)
}

async fn fetch_proposal_row(
    pool: &PgPool,
    tenant_id: &str,
    id: Uuid,
) -> Result<Option<PgRow>, ApiError> {
    let sql = format!(
        "SELECT {PROPOSAL_SELECT} FROM prompt_optimization_proposals p WHERE p.id = $1::uuid AND p.tenant_id = $2::uuid LIMIT 1"
    );
    sqlx::query(&sql)
        .bind(id)
        .bind(tenant_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)
}

// ---------------------------------------------------------------------------
// HTTP: summary / insights / proposals list
// ---------------------------------------------------------------------------

async fn get_summary(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["read"]).await?;
    let tenant = actor.tenant_id.as_str();
    let site_id = resolve_site_filter(&state.db, tenant, q.get("siteId").map(|s| s.as_str()), false).await?;
    let settings = platform_faq_settings(&state).await?;
    let auto_faq_enabled = settings.module_enabled && settings.auto_trigger_on_resolve;
    let (direct, pending_converted, pending_settled) =
        watchtower_predicates("c", "s", true, auto_faq_enabled);

    let prop_site_cond = if site_id.is_some() {
        " AND (site_id = $2::uuid OR site_id IS NULL)"
    } else {
        ""
    };
    let prop_sql = format!(
        "SELECT
           COUNT(*) FILTER (WHERE status = 'pending')::int AS pending_cnt,
           COUNT(*) FILTER (WHERE status = 'applied')::int AS applied_cnt,
           COUNT(*) FILTER (WHERE status = 'rejected')::int AS rejected_cnt,
           COUNT(*) FILTER (WHERE status = 'rolled_back')::int AS rolled_back_cnt
         FROM prompt_optimization_proposals
         WHERE tenant_id = $1::uuid{prop_site_cond}"
    );
    let mut pq = sqlx::query(&prop_sql).bind(tenant);
    if let Some(sid) = site_id {
        pq = pq.bind(sid);
    }
    let p_row = pq.fetch_optional(&state.db).await.map_err(db_err)?;

    let insight_site_cond = if site_id.is_some() { " AND i.site_id = $2::uuid" } else { "" };
    let valid_cond = format!(
        "({direct}) AND (i.lead_id IS NULL OR (l.id IS NOT NULL AND l.status != 'invalid'))"
    );
    let insight_sql = format!(
        "SELECT
           COUNT(*)::int AS total_cnt,
           COUNT(*) FILTER (WHERE i.attribution_type = 'human_closer_win')::int AS human_win_cnt,
           COUNT(*) FILTER (WHERE i.attribution_type = 'agent_persuaded')::int AS agent_persuaded_cnt,
           COUNT(*) FILTER (WHERE i.attribution_type = 'spontaneous_high_intent')::int AS spontaneous_cnt,
           COUNT(*) FILTER (WHERE i.used_in_proposal = FALSE AND i.attribution_type IN ('human_closer_win', 'agent_persuaded'))::int AS unused_teaching_cnt
         FROM lead_conversation_insights i
         JOIN conversations c ON c.id = i.conversation_id
         LEFT JOIN leads l ON l.id = i.lead_id
         WHERE i.tenant_id = $1::uuid{insight_site_cond} AND {valid_cond}"
    );
    let mut iq = sqlx::query(&insight_sql).bind(tenant);
    if let Some(sid) = site_id {
        iq = iq.bind(sid);
    }
    let i_row = iq.fetch_optional(&state.db).await.map_err(db_err)?;

    let queue_site_cond = if site_id.is_some() { " AND c.site_id = $2::uuid" } else { "" };
    let queue_sql = format!(
        "SELECT
           COUNT(*) FILTER (WHERE {pending_converted})::int AS pending_converted_convs,
           COUNT(*) FILTER (WHERE {pending_settled})::int AS pending_settled_convs
         FROM conversations c
         JOIN sites s ON s.id = c.site_id
         WHERE c.tenant_id = $1::uuid{queue_site_cond}"
    );
    let mut qq = sqlx::query(&queue_sql).bind(tenant);
    if let Some(sid) = site_id {
        qq = qq.bind(sid);
    }
    let q_row = qq.fetch_optional(&state.db).await.map_err(db_err)?;

    let p = p_row.as_ref();
    let i = i_row.as_ref();
    let qr = q_row.as_ref();
    Ok(Json(json!({
        "proposals": {
            "pending": p.map(|r| row_i64(r, "pending_cnt", 0)).unwrap_or(0),
            "applied": p.map(|r| row_i64(r, "applied_cnt", 0)).unwrap_or(0),
            "rejected": p.map(|r| row_i64(r, "rejected_cnt", 0)).unwrap_or(0),
            "rolledBack": p.map(|r| row_i64(r, "rolled_back_cnt", 0)).unwrap_or(0),
        },
        "insights": {
            "total": i.map(|r| row_i64(r, "total_cnt", 0)).unwrap_or(0),
            "humanCloserWin": i.map(|r| row_i64(r, "human_win_cnt", 0)).unwrap_or(0),
            "agentPersuaded": i.map(|r| row_i64(r, "agent_persuaded_cnt", 0)).unwrap_or(0),
            "spontaneousHighIntent": i.map(|r| row_i64(r, "spontaneous_cnt", 0)).unwrap_or(0),
            "unusedTeachingCount": i.map(|r| row_i64(r, "unused_teaching_cnt", 0)).unwrap_or(0),
        },
        "queue": {
            "pendingConvertedConversations": qr.map(|r| row_i64(r, "pending_converted_convs", 0)).unwrap_or(0),
            "pendingSettledConversations": qr.map(|r| row_i64(r, "pending_settled_convs", 0)).unwrap_or(0),
        }
    })))
}

async fn list_insights(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["read"]).await?;
    let tenant = actor.tenant_id.as_str();
    let site_id = resolve_site_filter(&state.db, tenant, q.get("siteId").map(|s| s.as_str()), false).await?;
    let attribution = q.get("attributionType").cloned().unwrap_or_default();
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(40)
        .clamp(1, 100);
    let direct = build_direct_conv_converted_sql("c");
    let valid_filter = format!(
        "({direct}) AND (i.lead_id IS NULL OR (l.id IS NOT NULL AND l.status != 'invalid'))"
    );
    let mut where_parts: Vec<String> = vec!["i.tenant_id = $1::uuid".into(), valid_filter.clone()];
    let mut bind_site = false;
    let mut bind_attr = false;
    let mut param_idx = 2;
    if let Some(sid) = site_id {
        where_parts.push(format!("i.site_id = ${param_idx}::uuid"));
        param_idx += 1;
        bind_site = true;
        let _ = sid;
    }
    let attr_ok = ["human_closer_win", "agent_persuaded", "spontaneous_high_intent"]
        .contains(&attribution.as_str());
    if attr_ok {
        where_parts.push(format!("i.attribution_type = ${param_idx}"));
        param_idx += 1;
        bind_attr = true;
    }
    let limit_idx = param_idx;
    let where_sql = where_parts.join(" AND ");
    let list_sql = format!(
        "SELECT {INSIGHT_SELECT}, s.name AS site_name
         FROM lead_conversation_insights i
         JOIN conversations c ON c.id = i.conversation_id
         JOIN sites s ON s.id = i.site_id
         LEFT JOIN leads l ON l.id = i.lead_id
         WHERE {where_sql}
         ORDER BY i.updated_at DESC
         LIMIT ${limit_idx}"
    );
    let mut lq = sqlx::query(&list_sql).bind(tenant);
    if bind_site {
        if let Some(sid) = site_id {
            lq = lq.bind(sid);
        }
    }
    if bind_attr {
        lq = lq.bind(attribution.as_str());
    }
    lq = lq.bind(limit);
    let rows = lq.fetch_all(&state.db).await.map_err(db_err)?;
    let items: Vec<Value> = rows.iter().map(|r| format_insight_row(r, None)).collect();

    let summary_site_cond = if site_id.is_some() { " AND i.site_id = $2::uuid" } else { "" };
    let summary_sql = format!(
        "SELECT
           COUNT(*)::int AS total,
           COUNT(*) FILTER (WHERE i.attribution_type = 'human_closer_win')::int AS human_win_cnt,
           COUNT(*) FILTER (WHERE i.attribution_type = 'agent_persuaded')::int AS agent_persuaded_cnt,
           COUNT(*) FILTER (WHERE i.attribution_type = 'spontaneous_high_intent')::int AS spontaneous_cnt,
           COUNT(*) FILTER (WHERE i.used_in_proposal = FALSE AND i.attribution_type IN ('human_closer_win', 'agent_persuaded'))::int AS unused_teaching_cnt
         FROM lead_conversation_insights i
         JOIN conversations c ON c.id = i.conversation_id
         LEFT JOIN leads l ON l.id = i.lead_id
         WHERE i.tenant_id = $1::uuid{summary_site_cond} AND {valid_filter}"
    );
    let mut sq = sqlx::query(&summary_sql).bind(tenant);
    if let Some(sid) = site_id {
        sq = sq.bind(sid);
    }
    let s_row = sq.fetch_optional(&state.db).await.map_err(db_err)?;
    let s = s_row.as_ref();
    Ok(Json(json!({
        "items": items,
        "summary": {
            "total": s.map(|r| row_i64(r, "total", 0)).unwrap_or(0),
            "humanCloserWin": s.map(|r| row_i64(r, "human_win_cnt", 0)).unwrap_or(0),
            "agentPersuaded": s.map(|r| row_i64(r, "agent_persuaded_cnt", 0)).unwrap_or(0),
            "spontaneousHighIntent": s.map(|r| row_i64(r, "spontaneous_cnt", 0)).unwrap_or(0),
            "unusedTeachingCount": s.map(|r| row_i64(r, "unused_teaching_cnt", 0)).unwrap_or(0),
        }
    })))
}

async fn list_proposals(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["read"]).await?;
    let tenant = actor.tenant_id.as_str();
    let site_id = resolve_site_filter(&state.db, tenant, q.get("siteId").map(|s| s.as_str()), false).await?;
    let status_param = q.get("status").cloned().unwrap_or_else(|| "all".to_string());
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(40)
        .clamp(1, 80);

    let mut where_parts: Vec<String> = vec!["p.tenant_id = $1::uuid".into()];
    let mut idx = 2;
    if site_id.is_some() {
        where_parts.push(format!("(p.site_id = ${idx}::uuid OR p.site_id IS NULL)"));
        idx += 1;
    }
    let status_sql = if status_param == "archived" {
        "p.status IN ('rejected', 'rolled_back')".to_string()
    } else if ["pending", "applied", "rejected", "rolled_back"].contains(&status_param.as_str()) {
        where_parts.push(format!("p.status = ${idx}"));
        idx += 1;
        String::new()
    } else {
        String::new()
    };
    if !status_sql.is_empty() {
        where_parts.push(status_sql);
    }
    let limit_idx = idx;
    let where_sql = where_parts.join(" AND ");
    let list_sql = format!(
        "SELECT {PROPOSAL_SELECT}
         FROM prompt_optimization_proposals p
         WHERE {where_sql}
         ORDER BY
           CASE p.status WHEN 'pending' THEN 0 WHEN 'applied' THEN 1 WHEN 'rolled_back' THEN 2 ELSE 3 END,
           p.created_at DESC
         LIMIT ${limit_idx}"
    );
    let mut lq = sqlx::query(&list_sql).bind(tenant);
    if let Some(sid) = site_id {
        lq = lq.bind(sid);
    }
    if ["pending", "applied", "rejected", "rolled_back"].contains(&status_param.as_str()) {
        lq = lq.bind(status_param.as_str());
    }
    lq = lq.bind(limit);
    let rows = lq.fetch_all(&state.db).await.map_err(db_err)?;
    let items = enrich_proposal_rows(&state.db, tenant, &rows).await?;

    let count_sql = if site_id.is_some() {
        "SELECT
           COUNT(*) FILTER (WHERE status = 'pending')::int AS pending_cnt,
           COUNT(*) FILTER (WHERE status = 'applied')::int AS applied_cnt,
           COUNT(*) FILTER (WHERE status = 'rejected')::int AS rejected_cnt,
           COUNT(*) FILTER (WHERE status = 'rolled_back')::int AS rolled_back_cnt
         FROM prompt_optimization_proposals
         WHERE tenant_id = $1::uuid AND (site_id = $2::uuid OR site_id IS NULL)"
    } else {
        "SELECT
           COUNT(*) FILTER (WHERE status = 'pending')::int AS pending_cnt,
           COUNT(*) FILTER (WHERE status = 'applied')::int AS applied_cnt,
           COUNT(*) FILTER (WHERE status = 'rejected')::int AS rejected_cnt,
           COUNT(*) FILTER (WHERE status = 'rolled_back')::int AS rolled_back_cnt
         FROM prompt_optimization_proposals
         WHERE tenant_id = $1::uuid"
    };
    let mut cq = sqlx::query(count_sql).bind(tenant);
    if let Some(sid) = site_id {
        cq = cq.bind(sid);
    }
    let c_row = cq.fetch_optional(&state.db).await.map_err(db_err)?;
    let c = c_row.as_ref();
    Ok(Json(json!({
        "items": items,
        "counts": {
            "pending": c.map(|r| row_i64(r, "pending_cnt", 0)).unwrap_or(0),
            "applied": c.map(|r| row_i64(r, "applied_cnt", 0)).unwrap_or(0),
            "rejected": c.map(|r| row_i64(r, "rejected_cnt", 0)).unwrap_or(0),
            "rolledBack": c.map(|r| row_i64(r, "rolled_back_cnt", 0)).unwrap_or(0),
        }
    })))
}

// ---------------------------------------------------------------------------
// Sweep + worker loop
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SweepOptions {
    site_id: Option<Uuid>,
    limit: i64,
    auto_propose: bool,
    include_active_converted: bool,
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn env_bool(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| !matches!(v.to_lowercase().as_str(), "false" | "0" | "no" | "off"))
        .unwrap_or(default)
}

pub async fn run_watchtower_sweep(
    state: &AppState,
    tenant_id: &str,
    opts: &SweepOptions,
) -> Result<Value, ApiError> {
    let lock_key = "evolution:sweep";
    let Some(lock) = try_acquire_advisory(&state.db, lock_key).await.map_err(db_err)? else {
        return Ok(json!({
            "skippedByLock": true,
            "processedConversations": 0,
            "faqCreatedOrUpdated": 0,
            "insightsExtracted": 0,
            "proposalsGenerated": 0,
            "touchedSites": []
        }));
    };
    let result = sweep_inner(state, tenant_id, opts).await;
    release_advisory(lock).await;
    result
}

async fn sweep_inner(
    state: &AppState,
    tenant_id: &str,
    opts: &SweepOptions,
) -> Result<Value, ApiError> {
    let limit = opts.limit.clamp(1, 30);
    let settings = platform_faq_settings(state).await?;
    let auto_faq_enabled = settings.module_enabled && settings.auto_trigger_on_resolve;
    let (direct, pending_converted, pending_settled) = watchtower_predicates(
        "c",
        "s",
        opts.include_active_converted,
        auto_faq_enabled,
    );
    let site_cond = if opts.site_id.is_some() { " AND c.site_id = $2::uuid" } else { "" };
    let limit_idx = if opts.site_id.is_some() { 3 } else { 2 };
    let candidates_sql = format!(
        "SELECT c.id, c.site_id, ({direct}) AS is_converted
         FROM conversations c
         JOIN sites s ON s.id = c.site_id
         WHERE c.tenant_id = $1::uuid{site_cond}
           AND (({pending_converted}) OR ({pending_settled}))
         ORDER BY
           CASE WHEN ({direct}) THEN 0 ELSE 1 END,
           c.updated_at DESC
         LIMIT ${limit_idx}"
    );
    let mut cq = sqlx::query(&candidates_sql).bind(tenant_id);
    if let Some(sid) = opts.site_id {
        cq = cq.bind(sid);
    }
    cq = cq.bind(limit);
    let candidates = cq.fetch_all(&state.db).await.map_err(db_err)?;

    let mut processed: i64 = 0;
    let mut faq_mutated: i64 = 0;
    let mut insights_extracted: i64 = 0;
    let mut touched_sites: Vec<String> = Vec::new();
    for row in &candidates {
        let Some(conv_id) = row_uuid(row, "id") else { continue };
        let Some(site_id) = row_uuid(row, "site_id") else { continue };
        let is_converted = row_bool(row, "is_converted", false);
        let trigger = if is_converted {
            EvolutionTrigger::AutoOnLead
        } else {
            EvolutionTrigger::AutoIdleSweep
        };
        let p_opts = ProcessEvolutionOpts {
            trigger_type: trigger,
            force: false,
            generate_proposal_immediate: false,
            actor: None,
        };
        match process_conversation_evolution(state, tenant_id, &conv_id.to_string(), p_opts).await {
            Ok(out) => {
                if out.get("skippedByLock").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                processed += 1;
                faq_mutated += out.get("faqMutatedCount").and_then(|v| v.as_i64()).unwrap_or(0);
                if out.get("insight").map(|v| !v.is_null()).unwrap_or(false) {
                    insights_extracted += 1;
                    let s = site_id.to_string();
                    if !touched_sites.contains(&s) {
                        touched_sites.push(s);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(%tenant_id, conversation_id = %conv_id, %err, "evolution sweep skipped conversation");
            }
        }
    }

    let mut proposals_generated: i64 = 0;
    if opts.auto_propose {
        let site_cond_auto = if opts.site_id.is_some() { " AND i.site_id = $3::uuid" } else { "" };
        let eligible_sql = format!(
            "SELECT i.site_id, COUNT(*)::int AS unused_cnt
             FROM lead_conversation_insights i
             JOIN conversations c ON c.id = i.conversation_id
             LEFT JOIN leads l ON l.id = i.lead_id
             WHERE i.tenant_id = $1::uuid{site_cond_auto}
               AND i.used_in_proposal = FALSE
               AND i.attribution_type IN ('human_closer_win', 'agent_persuaded')
               AND ({direct})
               AND (i.lead_id IS NULL OR (l.id IS NOT NULL AND l.status != 'invalid'))
             GROUP BY i.site_id
             HAVING COUNT(*) >= $2"
        );
        let mut eq = sqlx::query(&eligible_sql)
            .bind(tenant_id)
            .bind(AUTO_PROPOSAL_MIN_UNUSED_INSIGHTS);
        if let Some(sid) = opts.site_id {
            eq = eq.bind(sid);
        }
        let eligible = eq.fetch_all(&state.db).await.map_err(db_err)?;
        for row in &eligible {
            let Some(site_uuid) = row_uuid(row, "site_id") else { continue };
            let backoff_key = format!("evolution:propose-backoff:{site_uuid}");
            if redis_backoff_active(state, &backoff_key).await {
                continue;
            }
            let today_cnt: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM prompt_optimization_proposals
                 WHERE tenant_id = $1::uuid AND site_id = $2::uuid AND created_at >= CURRENT_DATE",
            )
            .bind(tenant_id)
            .bind(site_uuid)
            .fetch_one(&state.db)
            .await
            .map_err(db_err)?;
            if today_cnt >= AUTO_PROPOSAL_DAILY_CAP_PER_SITE {
                continue;
            }
            let gen_opts = GenerateProposalOpts {
                focus_conversation_id: None,
                max_proposals: 2,
                actor: None,
                is_auto_sweep: true,
            };
            match generate_proposals_for_site(state, tenant_id, site_uuid, &gen_opts).await {
                Ok(gen) => {
                    if gen.ai_unavailable {
                        redis_set_backoff(state, &backoff_key, AUTO_PROPOSAL_BACKOFF_SECS).await;
                    }
                    proposals_generated += gen.created.len() as i64;
                }
                Err(err) => {
                    tracing::warn!(%tenant_id, site_id = %site_uuid, %err, "evolution auto proposal skipped site");
                }
            }
        }
    }

    Ok(json!({
        "skippedByLock": false,
        "processedConversations": processed,
        "faqCreatedOrUpdated": faq_mutated,
        "insightsExtracted": insights_extracted,
        "proposalsGenerated": proposals_generated,
        "touchedSites": touched_sites,
    }))
}

pub async fn watchtower_loop(state: Arc<AppState>) {
    if !env_bool("EVOLUTION_WATCHTOWER_ENABLED", true) {
        tracing::info!("evolution watchtower disabled via EVOLUTION_WATCHTOWER_ENABLED");
        return;
    }
    let initial = env_u64("EVOLUTION_SWEEP_INITIAL_DELAY_SEC", SWEEP_INITIAL_DELAY_SECS_DEFAULT);
    tokio::time::sleep(std::time::Duration::from_secs(initial)).await;
    let interval = env_u64("EVOLUTION_SWEEP_INTERVAL_SEC", SWEEP_INTERVAL_SECS_DEFAULT).max(10);
    loop {
        let tenants: Vec<String> = sqlx::query_scalar(
            "SELECT id::text FROM tenants
             WHERE kind = 'platform' OR status = 'active'
             ORDER BY CASE WHEN kind = 'platform' THEN 0 ELSE 1 END",
        )
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
        for tid in &tenants {
            if let Err(err) = billing::assert_ai_features_available(&state.db, tid).await {
                tracing::info!(tenant_id = %tid, %err, "evolution sweep skipped tenant blocked by billing gate");
                continue;
            }
            let opts = SweepOptions {
                site_id: None,
                limit: 10,
                auto_propose: true,
                include_active_converted: false,
            };
            match run_watchtower_sweep(state.as_ref(), tid, &opts).await {
                Ok(out) => {
                    tracing::info!(
                        tenant_id = %tid,
                        processed = out.get("processedConversations").and_then(|v| v.as_i64()).unwrap_or(0),
                        proposals = out.get("proposalsGenerated").and_then(|v| v.as_i64()).unwrap_or(0),
                        "evolution watchtower sweep complete"
                    );
                }
                Err(err) => {
                    tracing::warn!(tenant_id = %tid, %err, "evolution watchtower sweep failed");
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
    }
}

// ---------------------------------------------------------------------------
// HTTP: sweep / extract
// ---------------------------------------------------------------------------

async fn post_sweep(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let val = parse_json_body(&body)?;
    let site_id = match val.get("siteId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => {
            let u = parse_uuid_field(s, "siteId")?;
            let exists: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
            )
            .bind(u)
            .bind(actor.tenant_id.as_str())
            .fetch_optional(&state.db)
            .await
            .map_err(db_err)?;
            if exists.is_none() {
                return Err(ApiError::NotFound("Site not found".into()));
            }
            Some(u)
        }
        _ => return Err(ApiError::BadRequest("Invalid siteId".into())),
    };
    let limit = body_opt_i64(&val, "limit", 1, 30, 12)?;
    let auto_propose = body_bool(&val, "autoPropose", true)?;
    let include_active_converted = body_bool(&val, "includeActiveConverted", true)?;
    let opts = SweepOptions {
        site_id,
        limit,
        auto_propose,
        include_active_converted,
    };
    let out = run_watchtower_sweep(&state, actor.tenant_id.as_str(), &opts).await?;
    let processed = out.get("processedConversations").and_then(|v| v.as_i64()).unwrap_or(0);
    let faq_cnt = out.get("faqCreatedOrUpdated").and_then(|v| v.as_i64()).unwrap_or(0);
    let insights = out.get("insightsExtracted").and_then(|v| v.as_i64()).unwrap_or(0);
    let proposals = out.get("proposalsGenerated").and_then(|v| v.as_i64()).unwrap_or(0);
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "evolution.sweep",
        "evolution_sweep",
        Some(site_id.map(|u| u.to_string()).unwrap_or_else(|| "all".to_string()).as_str()),
        &format!(
            "手动触发会话进化巡检（处理 {processed} 通会话，沉淀 FAQ {faq_cnt} 条，提炼留资洞察 {insights} 条，生成话术建议 {proposals} 条）"
        ),
        None,
        None,
    )
    .await;
    Ok(Json(out))
}

async fn post_extract(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(conversation_id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let conv_uuid = parse_uuid_field(&conversation_id, "conversationId")?;
    billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let val = parse_json_body(&body)?;
    let force = body_bool(&val, "force", true)?;
    let generate_immediate = body_bool(&val, "generateProposalImmediate", false)?;
    let opts = ProcessEvolutionOpts {
        trigger_type: EvolutionTrigger::ManualConversation,
        force,
        generate_proposal_immediate: generate_immediate,
        actor: Some(actor.clone()),
    };
    let out = process_conversation_evolution(
        &state,
        actor.tenant_id.as_str(),
        &conv_uuid.to_string(),
        opts,
    )
    .await?;
    let faq_cnt = out.get("faqMutatedCount").and_then(|v| v.as_i64()).unwrap_or(0);
    let attr = out
        .get("insight")
        .and_then(|v| v.get("attributionLabel"))
        .and_then(|v| v.as_str())
        .map(|s| format!("，归因：{s}"))
        .unwrap_or_default();
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(&actor)),
        "evolution.conversation.extract",
        "conversation",
        Some(&conv_uuid.to_string()),
        &format!(
            "对会话 {} 执行双轨提炼（FAQ 变更 {faq_cnt} 条{attr}）",
            js_slice(&conv_uuid.to_string(), 8)
        ),
        None,
        None,
    )
    .await;
    Ok(Json(out))
}

// ---------------------------------------------------------------------------
// Process single conversation evolution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvolutionTrigger {
    AutoOnResolve,
    AutoIdleSweep,
    AutoOnLead,
    ManualConversation,
}

impl EvolutionTrigger {
    pub fn as_str(&self) -> &'static str {
        match self {
            EvolutionTrigger::AutoOnResolve => "auto_on_resolve",
            EvolutionTrigger::AutoIdleSweep => "auto_idle_sweep",
            EvolutionTrigger::AutoOnLead => "auto_on_lead",
            EvolutionTrigger::ManualConversation => "manual_conversation",
        }
    }
}

pub struct ProcessEvolutionOpts {
    pub trigger_type: EvolutionTrigger,
    pub force: bool,
    pub generate_proposal_immediate: bool,
    pub actor: Option<Actor>,
}

fn is_lead_receipt_text(content: &str) -> bool {
    let t = content.trim_start();
    t.starts_with("已收到您的联系方式（") || t.starts_with("已收到您的联系方式(")
}

pub async fn process_conversation_evolution(
    state: &AppState,
    tenant_id: &str,
    conversation_id: &str,
    opts: ProcessEvolutionOpts,
) -> Result<Value, ApiError> {
    let conv_uuid = Uuid::parse_str(conversation_id)
        .map_err(|_| ApiError::BadRequest("Invalid conversationId".into()))?;
    let lock_key = format!("evolution:conv:{conv_uuid}");
    let Some(lock) = try_acquire_advisory(&state.db, &lock_key).await.map_err(db_err)? else {
        let insight = get_insight_for_conversation(&state.db, tenant_id, conversation_id)
            .await
            .unwrap_or(None)
            .unwrap_or(Value::Null);
        return Ok(json!({
            "skippedByLock": true,
            "conversationId": conversation_id,
            "faqResults": [],
            "faqMutatedCount": 0,
            "insight": insight,
            "generatedProposals": []
        }));
    };

    let inner: Result<(Value, Option<Uuid>), ApiError> = async {
        let direct = build_direct_conv_converted_sql("c");
        let conv_sql = format!(
            "SELECT c.id, c.site_id, c.visitor_id, c.summary, c.last_visitor_message,
                    c.lead_objection_hit, c.visitor_turn_count, c.resolved_by,
                    c.created_at, c.updated_at, c.lead_captured,
                    s.name AS site_name, s.chat_mode AS site_chat_mode, s.marketing_config_json,
                    ({direct}) AS is_converted
             FROM conversations c
             JOIN sites s ON s.id = c.site_id AND s.tenant_id = c.tenant_id
             WHERE c.id = $1::uuid AND c.tenant_id = $2::uuid"
        );
        let conv_row = sqlx::query(&conv_sql)
            .bind(conv_uuid)
            .bind(tenant_id)
            .fetch_optional(&state.db)
            .await
            .map_err(db_err)?
            .ok_or_else(|| ApiError::NotFound("会话不存在".into()))?;

        let site_uuid = row_uuid(&conv_row, "site_id")
            .ok_or_else(|| ApiError::Internal("Conversation has no site".into()))?;
        let visitor_uuid = row_uuid(&conv_row, "visitor_id");
        let site_name = row_str(&conv_row, "site_name");
        let site_chat_mode_raw = row_opt_str(&conv_row, "site_chat_mode");
        let chat_mode_val = site_chat_mode_raw.clone().map(Value::String);
        let chat_mode = normalize_chat_mode(chat_mode_val.as_ref()).to_string();
        let marketing_json = row_json(&conv_row, "marketing_config_json");
        let mkt = normalize_marketing_config(
            if marketing_json.is_null() { None } else { Some(&marketing_json) },
            &site_name,
            &chat_mode,
        );
        let is_converted = row_bool(&conv_row, "is_converted", false);
        let visitor_turn_count = row_i64(&conv_row, "visitor_turn_count", 1);
        let lead_objection_hit = row_bool(&conv_row, "lead_objection_hit", false);
        let conv_created_at = row_dt(&conv_row, "created_at").unwrap_or_else(Utc::now);
        let conv_updated_at = row_dt(&conv_row, "updated_at").unwrap_or_else(Utc::now);
        let resolved_by = row_opt_str(&conv_row, "resolved_by");
        let conv_summary = row_str(&conv_row, "summary");
        let last_visitor_message = row_str(&conv_row, "last_visitor_message");

        let msg_rows = sqlx::query(
            "SELECT sender_type, content, lead_card_shown
             FROM messages
             WHERE conversation_id = $1::uuid AND internal_note = FALSE AND sender_type IN ('visitor', 'ai', 'agent')
             ORDER BY created_at ASC",
        )
        .bind(conv_uuid)
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;

        let lead_row = if is_converted {
            sqlx::query(
                "SELECT id, capture_channel, intent_level, lead_score, intent_summary
                 FROM leads
                 WHERE tenant_id = $1::uuid
                   AND status != 'invalid'
                   AND (
                     conversation_id = $2::uuid
                     OR (
                       conversation_id IS NULL
                       AND visitor_id IS NOT NULL
                       AND visitor_id = $3::uuid
                       AND site_id = $4::uuid
                       AND created_at >= $5::timestamptz - INTERVAL '2 hours'
                       AND created_at <= $6::timestamptz + INTERVAL '2 hours'
                     )
                   )
                 ORDER BY (conversation_id = $2::uuid) DESC, updated_at DESC
                 LIMIT 1",
            )
            .bind(tenant_id)
            .bind(conv_uuid)
            .bind(visitor_uuid)
            .bind(site_uuid)
            .bind(conv_created_at)
            .bind(conv_updated_at)
            .fetch_optional(&state.db)
            .await
            .map_err(db_err)?
        } else {
            None
        };

        // Track A: FAQ evolution
        let mut faq_results: Vec<Value> = Vec::new();
        let mut faq_mutated_count: i64 = 0;
        let mut faq_transient_failure = false;
        if !msg_rows.is_empty() {
            match crate::admin_faq::analyze_conversation_with_options(
                state,
                tenant_id,
                conversation_id,
                opts.trigger_type.as_str(),
                opts.force,
                is_converted,
            )
            .await
            {
                Ok(out) => {
                    if out.get("skippedByLock").and_then(|v| v.as_bool()).unwrap_or(false) {
                        faq_transient_failure = true;
                    }
                    let results = out
                        .get("results")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    faq_mutated_count = results
                        .iter()
                        .filter(|r| {
                            let d = r.get("decision").and_then(|v| v.as_str()).unwrap_or("");
                            d == "create" || d == "update"
                        })
                        .count() as i64;
                    faq_results = results;
                }
                Err(err) => {
                    faq_transient_failure = true;
                    tracing::warn!(%tenant_id, conversation_id = %conv_uuid, %err, "evolution FAQ track skipped");
                }
            }
        }

        // Track B: lead winning insight
        let mut formatted_insight = Value::Null;
        let insight_transient_failure = false;
        if is_converted {
            let mut insight_messages: Vec<coach::InsightMessage> = Vec::new();
            for m in &msg_rows {
                let content = row_str(m, "content");
                insight_messages.push(coach::InsightMessage {
                    sender: row_str(m, "sender_type"),
                    is_lead_receipt: is_lead_receipt_text(&content),
                    lead_card_shown: row_bool(m, "lead_card_shown", false),
                    content,
                });
            }
            let lead_meta = match lead_row.as_ref() {
                Some(lr) => coach::LeadMeta {
                    capture_channel: row_opt_str(lr, "capture_channel")
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "inline_card".to_string()),
                    intent_level: row_opt_str(lr, "intent_level")
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "B".to_string()),
                    lead_score: row_i64(lr, "lead_score", 75),
                    intent_summary: row_opt_str(lr, "intent_summary")
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| conv_summary.clone()),
                    lead_objection_hit,
                    visitor_turn_count,
                    resolved_by: resolved_by.clone(),
                },
                None => coach::LeadMeta {
                    capture_channel: "inline_card".to_string(),
                    intent_level: "B".to_string(),
                    lead_score: 75,
                    intent_summary: if conv_summary.is_empty() {
                        last_visitor_message.clone()
                    } else {
                        conv_summary.clone()
                    },
                    lead_objection_hit,
                    visitor_turn_count,
                    resolved_by: resolved_by.clone(),
                },
            };
            let insight_input = coach::InsightAnalyzeInput {
                tenant_id: tenant_id.to_string(),
                site_id: Some(site_uuid.to_string()),
                site_name: site_name.clone(),
                conversation_id: conversation_id.to_string(),
                messages: insight_messages,
                lead_meta,
                current_value_hook: mkt.value_hook.clone(),
            };
            let insight = coach::analyze_lead_conversation_insight(&insight_input, &state.ai).await;
            let analyzed_turn = visitor_turn_count.max(1);
            let confidence_text = format!("{:.3}", insight.confidence);
            sqlx::query(
                "INSERT INTO lead_conversation_insights (
                   tenant_id, site_id, conversation_id, lead_id, attribution_type,
                   buyer_core_intent, converted_at_turn, winning_utterance, visitor_trigger_quote,
                   effective_hook, objection_resolved, tactic_tags, coaching_takeaway,
                   extracted_faq_count, confidence, engine_mode, analyzed_turn_count, updated_at
                 ) VALUES (
                   $1::uuid, $2::uuid, $3::uuid, $4::uuid, $5,
                   $6, $7, $8, $9,
                   $10, $11, $12, $13,
                   GREATEST($14, 0), NULLIF($15::text, '')::numeric, $16, $17, NOW()
                 )
                 ON CONFLICT (tenant_id, conversation_id) DO UPDATE SET
                   lead_id = COALESCE(EXCLUDED.lead_id, lead_conversation_insights.lead_id),
                   attribution_type = EXCLUDED.attribution_type,
                   buyer_core_intent = EXCLUDED.buyer_core_intent,
                   converted_at_turn = EXCLUDED.converted_at_turn,
                   winning_utterance = EXCLUDED.winning_utterance,
                   visitor_trigger_quote = EXCLUDED.visitor_trigger_quote,
                   effective_hook = EXCLUDED.effective_hook,
                   objection_resolved = EXCLUDED.objection_resolved,
                   tactic_tags = EXCLUDED.tactic_tags,
                   coaching_takeaway = EXCLUDED.coaching_takeaway,
                   extracted_faq_count = GREATEST(lead_conversation_insights.extracted_faq_count, EXCLUDED.extracted_faq_count),
                   confidence = EXCLUDED.confidence,
                   engine_mode = EXCLUDED.engine_mode,
                   analyzed_turn_count = EXCLUDED.analyzed_turn_count,
                   updated_at = NOW()",
            )
            .bind(tenant_id)
            .bind(site_uuid)
            .bind(conv_uuid)
            .bind(lead_row.as_ref().and_then(|lr| row_uuid(lr, "id")))
            .bind(&insight.attribution_type)
            .bind(&insight.buyer_core_intent)
            .bind(insight.converted_at_turn)
            .bind(&insight.winning_utterance)
            .bind(&insight.visitor_trigger_quote)
            .bind(&insight.effective_hook)
            .bind(&insight.objection_resolved)
            .bind(&insight.tactic_tags)
            .bind(&insight.coaching_takeaway)
            .bind(faq_mutated_count as i32)
            .bind(&confidence_text)
            .bind(&insight.engine_mode)
            .bind(analyzed_turn as i32)
            .execute(&state.db)
            .await
            .map_err(db_err)?;

            formatted_insight = get_insight_for_conversation(&state.db, tenant_id, conversation_id)
                .await?
                .unwrap_or(Value::Null);
        }

        let should_advance = if is_converted {
            !insight_transient_failure && !faq_transient_failure
        } else {
            !faq_transient_failure
        };
        if should_advance {
            sqlx::query(
                "UPDATE conversations
                 SET evolution_analyzed_at = NOW(),
                     evolution_analyzed_turn = GREATEST(visitor_turn_count, 1)
                 WHERE id = $1::uuid AND tenant_id = $2::uuid",
            )
            .bind(conv_uuid)
            .bind(tenant_id)
            .execute(&state.db)
            .await
            .map_err(db_err)?;
        }

        Ok((
            json!({
                "skippedByLock": false,
                "conversationId": conversation_id,
                "isConverted": is_converted,
                "faqResults": faq_results,
                "faqMutatedCount": faq_mutated_count,
                "insight": formatted_insight,
                "generatedProposals": []
            }),
            Some(site_uuid),
        ))
    }
    .await;

    release_advisory(lock).await;
    let (mut out, site_uuid) = inner?;

    if opts.generate_proposal_immediate {
        if let Some(sid) = site_uuid {
            let gen_opts = GenerateProposalOpts {
                focus_conversation_id: Some(conv_uuid),
                max_proposals: 2,
                actor: opts.actor.as_ref(),
                is_auto_sweep: false,
            };
            let gen = generate_proposals_for_site(state, tenant_id, sid, &gen_opts).await?;
            if let Some(obj) = out.as_object_mut() {
                obj.insert("generatedProposals".into(), Value::Array(gen.created));
            }
        }
    }
    Ok(out)
}

pub async fn auto_process_conversation_on_resolve(
    state: &AppState,
    tenant_id: &str,
    conversation_id: &str,
) {
    if let Err(err) = billing::assert_ai_features_available(&state.db, tenant_id).await {
        tracing::info!(%tenant_id, %err, "evolution resolve trigger skipped by billing gate");
        return;
    }
    let opts = ProcessEvolutionOpts {
        trigger_type: EvolutionTrigger::AutoOnResolve,
        force: false,
        generate_proposal_immediate: false,
        actor: None,
    };
    if let Err(err) = process_conversation_evolution(state, tenant_id, conversation_id, opts).await {
        tracing::warn!(%tenant_id, conversation_id, %err, "evolution resolve trigger failed");
    }
}

// ---------------------------------------------------------------------------
// Proposal generation
// ---------------------------------------------------------------------------

struct GenerateProposalOpts<'a> {
    focus_conversation_id: Option<Uuid>,
    max_proposals: usize,
    actor: Option<&'a Actor>,
    is_auto_sweep: bool,
}

struct GenerateProposalResult {
    created: Vec<Value>,
    message: String,
    ai_unavailable: bool,
}

struct RawInsightRow {
    id: Uuid,
    conversation_id: Uuid,
    lead_id: Option<Uuid>,
    attribution_type: String,
    buyer_core_intent: String,
    converted_at_turn: i64,
    winning_utterance: String,
    visitor_trigger_quote: String,
    effective_hook: String,
    objection_resolved: String,
    tactic_tags: Vec<String>,
    coaching_takeaway: String,
    intent_level: String,
    lead_score: i64,
}

async fn generate_proposals_for_site(
    state: &AppState,
    tenant_id: &str,
    site_id: Uuid,
    opts: &GenerateProposalOpts<'_>,
) -> Result<GenerateProposalResult, ApiError> {
    let site_row = sqlx::query(
        "SELECT id, name, chat_mode, marketing_config_json, prompt_id
         FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
    )
    .bind(site_id)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?
    .ok_or_else(|| ApiError::NotFound("目标站点不存在".into()))?;

    if let Some(focus) = opts.focus_conversation_id {
        let exists: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM conversations WHERE id = $1::uuid AND tenant_id = $2::uuid AND site_id = $3::uuid LIMIT 1",
        )
        .bind(focus)
        .bind(tenant_id)
        .bind(site_id)
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
        if exists.is_none() {
            return Err(ApiError::NotFound(
                "指定的焦点会话不存在或不属于当前站点".into(),
            ));
        }
    }

    let site_name = row_str(&site_row, "name");
    let chat_mode_raw = row_opt_str(&site_row, "chat_mode");
    let chat_mode = normalize_chat_mode(
        chat_mode_raw
            .clone()
            .map(|s| Value::String(s))
            .as_ref(),
    )
    .to_string();
    let marketing_json = row_json(&site_row, "marketing_config_json");
    let mkt = normalize_marketing_config(
        if marketing_json.is_null() { None } else { Some(&marketing_json) },
        &site_name,
        &chat_mode,
    );
    let site_prompt_id = row_uuid(&site_row, "prompt_id");
    let profile = prompts::resolve_effective_prompt_for_site(
        &state.db,
        tenant_id,
        site_id,
        site_prompt_id,
    )
    .await
    .map_err(db_err)?;
    let Some(profile) = profile else {
        if opts.is_auto_sweep {
            return Ok(GenerateProposalResult {
                created: Vec::new(),
                message: "当前站点尚无生效提示词模板".into(),
                ai_unavailable: false,
            });
        }
        return Err(ApiError::BadRequest(
            "当前站点尚未匹配到可用提示词模板，请先在提示词管理中创建或启用模板".into(),
        ));
    };
    let profile_json = serde_json::to_value(&profile).unwrap_or_else(|_| json!({}));
    let marketing_cfg_json = serde_json::to_value(&mkt).unwrap_or_else(|_| json!({}));

    let direct = build_direct_conv_converted_sql("c");
    let insight_rows = {
        let sql = format!(
            "SELECT i.id, i.conversation_id, i.lead_id, i.attribution_type,
                    i.buyer_core_intent, i.converted_at_turn, i.winning_utterance,
                    i.visitor_trigger_quote, i.effective_hook, i.objection_resolved,
                    i.tactic_tags, i.coaching_takeaway,
                    COALESCE(l.intent_level, 'B') AS intent_level,
                    COALESCE(l.lead_score, 70)::int AS lead_score
             FROM lead_conversation_insights i
             JOIN conversations c ON c.id = i.conversation_id
             LEFT JOIN leads l ON l.id = i.lead_id
             WHERE i.tenant_id = $1::uuid
               AND i.site_id = $2::uuid
               AND ({direct})
               AND (i.lead_id IS NULL OR (l.id IS NOT NULL AND l.status != 'invalid'))
             ORDER BY
               CASE WHEN $3::uuid IS NOT NULL AND i.conversation_id = $3::uuid THEN 0 ELSE 1 END,
               CASE WHEN i.used_in_proposal = FALSE THEN 0 ELSE 1 END,
               CASE i.attribution_type WHEN 'human_closer_win' THEN 0 WHEN 'agent_persuaded' THEN 1 ELSE 2 END,
               COALESCE(l.lead_score, 70) DESC,
               i.updated_at DESC
             LIMIT 10"
        );
        sqlx::query(&sql)
            .bind(tenant_id)
            .bind(site_id)
            .bind(opts.focus_conversation_id)
            .fetch_all(&state.db)
            .await
            .map_err(db_err)?
    };

    let raw_insights: Vec<RawInsightRow> = insight_rows
        .iter()
        .filter_map(|r| {
            Some(RawInsightRow {
                id: row_uuid(r, "id")?,
                conversation_id: row_uuid(r, "conversation_id")?,
                lead_id: row_uuid(r, "lead_id"),
                attribution_type: row_str(r, "attribution_type"),
                buyer_core_intent: row_str(r, "buyer_core_intent"),
                converted_at_turn: row_i64(r, "converted_at_turn", 1),
                winning_utterance: row_str(r, "winning_utterance"),
                visitor_trigger_quote: row_str(r, "visitor_trigger_quote"),
                effective_hook: row_str(r, "effective_hook"),
                objection_resolved: row_str(r, "objection_resolved"),
                tactic_tags: r
                    .try_get::<Option<Vec<String>>, _>("tactic_tags")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                coaching_takeaway: row_str(r, "coaching_takeaway"),
                intent_level: row_opt_str(r, "intent_level")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "B".to_string()),
                lead_score: row_i64(r, "lead_score", 70),
            })
        })
        .collect();

    let teaching_insights: Vec<&RawInsightRow> = raw_insights
        .iter()
        .filter(|r| {
            r.attribution_type != ATTR_SPONTANEOUS
                || opts
                    .focus_conversation_id
                    .map(|f| f == r.conversation_id)
                    .unwrap_or(false)
        })
        .collect();

    let analytics = local_conv_analytics("c");
    let neg_sql = format!(
        "SELECT c.id, c.visitor_turn_count, c.lead_card_shown_count, c.lead_objection_hit,
                c.last_visitor_message, ({}) AS unconverted_reason
         FROM conversations c
         WHERE c.tenant_id = $1::uuid AND c.site_id = $2::uuid AND {}
         ORDER BY c.updated_at DESC
         LIMIT 6",
        analytics.reason_case_expr, analytics.is_unconverted
    );
    let neg_rows = sqlx::query(&neg_sql)
        .bind(tenant_id)
        .bind(site_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;

    if teaching_insights.is_empty() && neg_rows.is_empty() {
        return Ok(GenerateProposalResult {
            created: Vec::new(),
            message: "当前站点暂无可对比的已留资洞察或聊完未留资对话样本，请先巡检沉淀会话后再试".into(),
            ai_unavailable: false,
        });
    }

    let positive_payload: Vec<Value> = teaching_insights
        .iter()
        .take(8)
        .map(|r| {
            json!({
                "insightId": r.id.to_string(),
                "conversationId": r.conversation_id.to_string(),
                "leadId": uuid_json(r.lead_id),
                "attributionType": r.attribution_type,
                "attributionLabel": coach::attribution_label(&r.attribution_type),
                "intentLevel": r.intent_level,
                "leadScore": r.lead_score,
                "buyerCoreIntent": coach::sanitize_preview_text(&r.buyer_core_intent),
                "convertedAtTurn": r.converted_at_turn,
                "winningUtterance": coach::sanitize_preview_text(&r.winning_utterance),
                "visitorTriggerQuote": coach::sanitize_preview_text(&r.visitor_trigger_quote),
                "effectiveHook": coach::sanitize_preview_text(&r.effective_hook),
                "objectionResolved": coach::sanitize_preview_text(&r.objection_resolved),
                "tacticTags": r.tactic_tags.iter().map(|t| coach::sanitize_preview_text(t)).collect::<Vec<_>>(),
                "coachingTakeaway": coach::sanitize_preview_text(&r.coaching_takeaway),
            })
        })
        .collect();

    let negative_payload: Vec<Value> = neg_rows
        .iter()
        .map(|n| {
            let reason = row_opt_str(n, "unconverted_reason").unwrap_or_else(|| "card_ignored".into());
            let label = match reason.as_str() {
                "objection" => "婉拒留电",
                "gap_or_handoff" => "知识缺口/转人工",
                "card_ignored" => "弹卡未填",
                "no_invite" => "未触发引导",
                _ => "未留资完结",
            };
            json!({
                "conversationId": uuid_json(row_uuid(n, "id")),
                "unconvertedReason": reason,
                "reasonLabel": label,
                "visitorTurns": row_i64(n, "visitor_turn_count", 0),
                "leadCardShownCount": row_i64(n, "lead_card_shown_count", 0),
                "lastVisitorMessage": js_slice(&coach::sanitize_preview_text(&row_str(n, "last_visitor_message")), 240),
            })
        })
        .collect();

    let primary_conv_id = opts
        .focus_conversation_id
        .or_else(|| teaching_insights.first().map(|r| r.conversation_id))
        .or_else(|| neg_rows.first().and_then(|r| row_uuid(r, "id")));
    let mut replay_history: Vec<Value> = Vec::new();
    if let Some(primary) = primary_conv_id {
        let hist_rows = sqlx::query(
            "SELECT m.sender_type, m.content
             FROM messages m
             JOIN conversations c ON c.id = m.conversation_id
             WHERE m.conversation_id = $1::uuid
               AND c.tenant_id = $2::uuid
               AND c.site_id = $3::uuid
               AND m.internal_note = FALSE
               AND m.sender_type IN ('visitor', 'ai', 'agent')
             ORDER BY m.created_at ASC
             LIMIT 5",
        )
        .bind(primary)
        .bind(tenant_id)
        .bind(site_id)
        .fetch_all(&state.db)
        .await
        .map_err(db_err)?;
        let mut rows: Vec<&PgRow> = hist_rows.iter().collect();
        while rows
            .last()
            .map(|r| row_str(r, "sender_type") == "visitor")
            .unwrap_or(false)
        {
            rows.pop();
        }
        for m in rows.into_iter().take(4) {
            replay_history.push(json!({
                "sender": row_str(m, "sender_type"),
                "content": js_slice(&coach::sanitize_preview_text(&row_str(m, "content")), 400),
            }));
        }
    }

    let rejected_fps: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT fingerprint FROM prompt_optimization_proposals
         WHERE tenant_id = $1::uuid
           AND (site_id = $2::uuid OR site_id IS NULL)
           AND status IN ('pending', 'rejected', 'applied', 'rolled_back')
           AND fingerprint <> ''",
    )
    .bind(tenant_id)
    .bind(site_id)
    .fetch_all(&state.db)
    .await
    .map_err(db_err)?;

    let src_insight_ids: Vec<Uuid> = positive_payload
        .iter()
        .filter_map(|p| {
            p.get("insightId")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok())
        })
        .collect();

    let input = coach::ProposeProposalsInput {
        tenant_id: tenant_id.to_string(),
        site_id: Some(site_id.to_string()),
        site_name: site_name.clone(),
        chat_mode: chat_mode.clone(),
        current_prompt: profile_json,
        current_marketing: marketing_cfg_json,
        positive_insights: positive_payload.clone(),
        negative_samples: negative_payload.clone(),
        rejected_fingerprints: rejected_fps,
        max_proposals: opts.max_proposals.clamp(1, 3),
    };
    let outcome = coach::propose_prompt_optimizations(&input, &state.ai).await;
    if outcome.llm_failed {
        if opts.is_auto_sweep {
            return Ok(GenerateProposalResult {
                created: Vec::new(),
                message: "AI 进化分析引擎暂不可用，稍后自动重试".into(),
                ai_unavailable: true,
            });
        }
        return Err(ai_unavailable("AI 进化分析引擎暂不可达或响应超时，请稍后重试"));
    }

    if outcome.items.is_empty() {
        if !src_insight_ids.is_empty() {
            sqlx::query(
                "UPDATE lead_conversation_insights
                 SET used_in_proposal = TRUE, updated_at = NOW()
                 WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[]) AND used_in_proposal = FALSE",
            )
            .bind(tenant_id)
            .bind(&src_insight_ids)
            .execute(&state.db)
            .await
            .map_err(db_err)?;
        }
        return Ok(GenerateProposalResult {
            created: Vec::new(),
            message: "当前提示词与站点话术已覆盖近期样本要点（或与历史提案重复），无需新增提案".into(),
            ai_unavailable: false,
        });
    }

    let evidence_obj = json!({
        "positiveCount": positive_payload.len(),
        "negativeCount": negative_payload.len(),
        "positiveSamples": positive_payload.iter().take(4).cloned().collect::<Vec<_>>(),
        "negativeSamples": negative_payload.iter().take(3).cloned().collect::<Vec<_>>(),
    });
    let mut src_conv_ids: Vec<Uuid> = Vec::new();
    for p in &positive_payload {
        if let Some(id) = p.get("conversationId").and_then(|v| v.as_str()).and_then(|s| Uuid::parse_str(s).ok()) {
            if !src_conv_ids.contains(&id) {
                src_conv_ids.push(id);
            }
        }
    }
    for n in negative_payload.iter().take(2) {
        if let Some(id) = n.get("conversationId").and_then(|v| v.as_str()).and_then(|s| Uuid::parse_str(s).ok()) {
            if !src_conv_ids.contains(&id) {
                src_conv_ids.push(id);
            }
        }
    }

    let mut created_ids: Vec<Uuid> = Vec::new();
    for patch in &outcome.items {
        if !patch.fingerprint.is_empty() {
            let exists: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM prompt_optimization_proposals
                 WHERE tenant_id = $1::uuid
                   AND (site_id = $2::uuid OR site_id IS NULL)
                   AND fingerprint = $3
                   AND status IN ('pending', 'rejected', 'applied', 'rolled_back')
                 LIMIT 1",
            )
            .bind(tenant_id)
            .bind(site_id)
            .bind(&patch.fingerprint)
            .fetch_optional(&state.db)
            .await
            .map_err(db_err)?;
            if exists.is_some() {
                continue;
            }
        }
        let conf_text = format!("{:.3}", patch.confidence);
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO prompt_optimization_proposals (
               tenant_id, site_id, prompt_id, target_scope, target_field, patch_mode,
               title, diagnosis_summary, expected_impact, before_value, suggested_value,
               snippet_only, replay_test_message, replay_history_json, evidence_json,
               source_conversation_ids, source_insight_ids, fingerprint, confidence, engine_mode, status
             ) VALUES (
               $1::uuid, $2::uuid, $3::uuid, $4, $5, $6,
               $7, $8, $9, $10, $11,
               $12, $13, $14::jsonb, $15::jsonb,
               $16::uuid[], $17::uuid[], $18, NULLIF($19::text, '')::numeric, $20, 'pending'
             ) RETURNING id",
        )
        .bind(tenant_id)
        .bind(site_id)
        .bind(Uuid::parse_str(&profile.id).ok())
        .bind(&patch.target_scope)
        .bind(&patch.target_field)
        .bind(&patch.patch_mode)
        .bind(&patch.title)
        .bind(&patch.diagnosis_summary)
        .bind(&patch.expected_impact)
        .bind(&patch.before_value)
        .bind(&patch.suggested_value)
        .bind(&patch.snippet_only)
        .bind(&patch.replay_test_message)
        .bind(Value::Array(replay_history.clone()).to_string())
        .bind(evidence_obj.to_string())
        .bind(&src_conv_ids)
        .bind(&src_insight_ids)
        .bind(&patch.fingerprint)
        .bind(&conf_text)
        .bind(&patch.engine_mode)
        .fetch_one(&state.db)
        .await
        .map_err(db_err)?;
        created_ids.push(id);
    }

    if !created_ids.is_empty() && !src_insight_ids.is_empty() {
        sqlx::query(
            "UPDATE lead_conversation_insights
             SET used_in_proposal = TRUE, updated_at = NOW()
             WHERE tenant_id = $1::uuid AND id = ANY($2::uuid[])",
        )
        .bind(tenant_id)
        .bind(&src_insight_ids)
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    }

    if let Some(actor) = opts.actor {
        if !created_ids.is_empty() {
            audit::log(
                &state.db,
                Some(&AuditActor::from_actor(actor)),
                "evolution.proposals.generate",
                "prompt_optimization_proposal",
                Some(&created_ids[0].to_string()),
                &format!(
                    "基于站点「{site_name}」{} 通留资洞察与 {} 通未留资样本生成 {} 条话术提案",
                    positive_payload.len(),
                    negative_payload.len(),
                    created_ids.len()
                ),
                None,
                None,
            )
            .await;
        }
    }

    let mut created: Vec<Value> = Vec::new();
    if !created_ids.is_empty() {
        let sql = format!(
            "SELECT {PROPOSAL_SELECT}
             FROM prompt_optimization_proposals p
             WHERE p.tenant_id = $1::uuid AND p.id = ANY($2::uuid[])
             ORDER BY p.created_at ASC"
        );
        let rows = sqlx::query(&sql)
            .bind(tenant_id)
            .bind(&created_ids)
            .fetch_all(&state.db)
            .await
            .map_err(db_err)?;
        created = enrich_proposal_rows(&state.db, tenant_id, &rows).await?;
    }
    let message = if created.is_empty() {
        "当前提示词与站点话术已覆盖近期样本要点（或与历史提案重复），无需新增提案".to_string()
    } else {
        format!("已生成 {} 条待审话术迭代建议", created.len())
    };
    let _ = (&mkt, &chat_mode); // marketing normalized above for prompt input
    Ok(GenerateProposalResult {
        created,
        message,
        ai_unavailable: false,
    })
}

async fn post_generate_proposals(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let val = parse_json_body(&body)?;
    let site_raw = val
        .get("siteId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::BadRequest("siteId is required".into()))?;
    let site_uuid = parse_uuid_field(site_raw, "siteId")?;
    let exists: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
    )
    .bind(site_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if exists.is_none() {
        return Err(ApiError::NotFound("目标站点不存在".into()));
    }
    let focus = match val.get("focusConversationId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(parse_uuid_field(s, "focusConversationId")?),
        _ => return Err(ApiError::BadRequest("Invalid focusConversationId".into())),
    };
    let max_proposals = body_opt_i64(&val, "maxProposals", 1, 3, 2)? as usize;
    let opts = GenerateProposalOpts {
        focus_conversation_id: focus,
        max_proposals,
        actor: Some(&actor),
        is_auto_sweep: false,
    };
    let res = generate_proposals_for_site(&state, actor.tenant_id.as_str(), site_uuid, &opts).await?;
    Ok(Json(json!({
        "created": res.created,
        "message": res.message,
    })))
}

// ---------------------------------------------------------------------------
// A/B preview
// ---------------------------------------------------------------------------

async fn load_tenant_policy(pool: &PgPool, tenant_id: &str) -> Result<Value, ApiError> {
    let row = sqlx::query("SELECT model_policy_json FROM tenants WHERE id = $1::uuid")
        .bind(tenant_id)
        .fetch_optional(pool)
        .await
        .map_err(db_err)?;
    let pol = row
        .as_ref()
        .map(|r| row_json(r, "model_policy_json"))
        .unwrap_or(Value::Null);
    let obj = pol.as_object();
    let router_model = obj
        .and_then(|o| o.get("routerModel"))
        .and_then(|v| v.as_str())
        .unwrap_or("fast-router");
    let reasoner_model = obj
        .and_then(|o| o.get("reasonerModel"))
        .and_then(|v| v.as_str())
        .unwrap_or("reasoner");
    let confidence = obj
        .and_then(|o| o.get("confidenceThreshold"))
        .and_then(|v| v.as_f64())
        .unwrap_or(72.0);
    let refund = obj
        .and_then(|o| o.get("refundCapCny"))
        .and_then(|v| v.as_f64())
        .unwrap_or(500.0);
    let supervisor = !matches!(
        obj.and_then(|o| o.get("supervisorEnabled")),
        Some(Value::Bool(false))
    );
    Ok(json!({
        "routerModel": router_model,
        "reasonerModel": reasoner_model,
        "confidenceThreshold": confidence,
        "refundCapCny": refund,
        "supervisorEnabled": supervisor,
    }))
}

async fn load_site_procedures(
    pool: &PgPool,
    tenant_id: &str,
    site_id: Option<Uuid>,
) -> Result<Vec<Value>, ApiError> {
    let Some(su) = site_id else {
        return Ok(Vec::new());
    };
    let rows = sqlx::query(
        "SELECT name, trigger_desc, steps_md, require_auth, guardrails_json
         FROM procedures
         WHERE tenant_id = $1::uuid AND enabled = TRUE
           AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)
         ORDER BY created_at ASC",
    )
    .bind(tenant_id)
    .bind(su)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    Ok(rows
        .iter()
        .map(|pr| {
            let g = row_json(pr, "guardrails_json");
            let summary = g
                .get("summary")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let tool_names = g
                .get("toolNames")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            json!({
                "name": row_str(pr, "name"),
                "triggerDesc": row_str(pr, "trigger_desc"),
                "stepsMd": row_str(pr, "steps_md"),
                "requireAuth": row_bool(pr, "require_auth", false),
                "guardrailSummary": summary,
                "toolNames": tool_names,
            })
        })
        .collect())
}

fn build_prompt_test_chat_value(
    tenant_id: &str,
    site_id: &str,
    site_name: &str,
    conversation_id: &str,
    message: &str,
    current_url: &str,
    history: &[Value],
    procedures: &[Value],
    policy: &Value,
    chat_mode: &str,
    marketing_config: &Value,
    prompt_profile: &Value,
    turn_count: i64,
) -> Value {
    json!({
        "tenantId": tenant_id,
        "siteId": site_id,
        "siteName": site_name,
        "conversationId": conversation_id,
        "message": message,
        "hmacVerified": false,
        "currentUrl": current_url,
        "history": history,
        "procedures": procedures,
        "policy": policy,
        "chatMode": chat_mode,
        "marketingConfig": marketing_config,
        "promptProfile": prompt_profile,
        "leadCaptured": false,
        "turnCount": turn_count,
        "dryRunOnly": false,
    })
}

fn dedup_preserve(items: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

async fn preview_proposal_ab_test(
    state: &AppState,
    tenant_id: &str,
    proposal_id: Uuid,
    message_opt: Option<String>,
    edited_value_opt: Option<String>,
) -> Result<Value, ApiError> {
    let prop = fetch_proposal_row(&state.db, tenant_id, proposal_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("话术提案不存在".into()))?;
    let prop_site_id = row_uuid(&prop, "site_id");

    let mut site_row: Option<PgRow> = None;
    if let Some(sid) = prop_site_id {
        site_row = sqlx::query(
            "SELECT id, name, chat_mode, marketing_config_json, prompt_id, allowed_domains
             FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
        )
        .bind(sid)
        .bind(tenant_id)
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    }
    if site_row.is_none() {
        site_row = sqlx::query(
            "SELECT id, name, chat_mode, marketing_config_json, prompt_id, allowed_domains
             FROM sites WHERE tenant_id = $1::uuid ORDER BY is_demo ASC, created_at ASC LIMIT 1",
        )
        .bind(tenant_id)
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    }
    let (site_uuid_opt, site_id_str, site_name, site_chat_mode_raw, site_marketing_json, site_prompt_id, allowed_domains) =
        if let Some(site) = site_row.as_ref() {
            let su = row_uuid(site, "id");
            (
                su,
                su.map(|u| u.to_string())
                    .unwrap_or_else(|| "00000000-0000-0000-0000-000000000000".to_string()),
                row_str(site, "name"),
                row_opt_str(site, "chat_mode"),
                row_json(site, "marketing_config_json"),
                row_uuid(site, "prompt_id"),
                site.try_get::<Option<Vec<String>>, _>("allowed_domains")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
            )
        } else {
            (
                None,
                "00000000-0000-0000-0000-000000000000".to_string(),
                "示例站点".to_string(),
                None,
                Value::Null,
                None,
                Vec::new(),
            )
        };
    let chat_mode = normalize_chat_mode(site_chat_mode_raw.clone().map(Value::String).as_ref()).to_string();
    let live_marketing = normalize_marketing_config(
        if site_marketing_json.is_null() { None } else { Some(&site_marketing_json) },
        &site_name,
        &chat_mode,
    );

    let mut live_prompt: Option<AgentPromptProfile> = None;
    if let Some(su) = site_uuid_opt {
        live_prompt = prompts::resolve_effective_prompt_for_site(
            &state.db,
            tenant_id,
            su,
            site_prompt_id,
        )
        .await
        .map_err(db_err)?;
    }
    if live_prompt.is_none() {
        if let Some(pid) = row_uuid(&prop, "prompt_id") {
            let p_row = sqlx::query(
                "SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid LIMIT 1",
            )
            .bind(pid)
            .bind(tenant_id)
            .fetch_optional(&state.db)
            .await
            .map_err(db_err)?;
            if let Some(pr) = p_row {
                live_prompt = prompts::to_profile(&pr).ok();
            }
        }
    }
    let Some(live_prompt) = live_prompt else {
        return Err(ApiError::BadRequest(
            "未找到关联的提示词模板，无法执行沙盒回测".into(),
        ));
    };

    let scope = row_str(&prop, "target_scope");
    let field = row_str(&prop, "target_field");
    let patch_mode = row_str(&prop, "patch_mode");
    let before_value = row_str(&prop, "before_value");
    let suggested_value = row_str(&prop, "suggested_value");
    let snippet_only = row_str(&prop, "snippet_only");
    let mut draft_val = edited_value_opt
        .as_deref()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| suggested_value.trim().to_string());
    let is_unedited = match edited_value_opt.as_deref() {
        None => true,
        Some(v) => v.trim() == suggested_value.trim(),
    };
    let live_prompt_json = serde_json::to_value(&live_prompt).unwrap_or_else(|_| json!({}));
    if is_unedited && scope == "agent_prompt" && patch_mode == "append_snippet" {
        let snippet = snippet_only.trim();
        let cur_live = coach::read_prompt_field_value(&live_prompt_json, &field);
        if !snippet.is_empty() && cur_live != before_value {
            draft_val = if cur_live.contains(snippet) {
                cur_live
            } else if cur_live.is_empty() {
                snippet.to_string()
            } else {
                format!("{cur_live}\n\n{snippet}")
            };
        }
    }

    let mut draft_prompt = live_prompt.clone();
    let mut draft_marketing = live_marketing.clone();
    if scope == "agent_prompt" {
        match field.as_str() {
            "leadGuidePrompt" => draft_prompt.lead_guide_prompt = draft_val.clone(),
            "knowledgePrompt" => draft_prompt.knowledge_prompt = draft_val.clone(),
            "outputStylePrompt" => draft_prompt.output_style_prompt = draft_val.clone(),
            "rolePrompt" => draft_prompt.role_prompt = draft_val.clone(),
            "objectionHandling" => draft_prompt.variables.objection_handling = draft_val.clone(),
            "leadTriggerTiming" => {
                if ["inherit", "first_turn", "after_answer", "intent_or_turn2"]
                    .contains(&draft_val.as_str())
                {
                    draft_prompt.variables.lead_trigger_timing = draft_val.clone();
                }
            }
            _ => {}
        }
    } else if scope == "site_marketing" {
        match field.as_str() {
            "valueHook" => draft_marketing.value_hook = draft_val.clone(),
            "leadTriggerTiming" => {
                if ["first_turn", "after_answer", "intent_or_turn2"].contains(&draft_val.as_str()) {
                    draft_marketing.lead_trigger_timing = draft_val.clone();
                }
            }
            "highIntentKeywords" => {
                draft_marketing.high_intent_keywords =
                    dedup_preserve(coach::split_keywords(&draft_val));
            }
            _ => {}
        }
    }

    let policy = load_tenant_policy(&state.db, tenant_id).await?;
    let procedures = load_site_procedures(&state.db, tenant_id, site_uuid_opt).await?;
    let test_message = message_opt
        .as_deref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let stored = row_str(&prop, "replay_test_message").trim().to_string();
            if stored.is_empty() { None } else { Some(stored) }
        })
        .unwrap_or_else(|| "请问你们这套方案具体怎么收费？".to_string());

    let raw_history = row_json(&prop, "replay_history_json");
    let mut history: Vec<Value> = raw_history
        .as_array()
        .cloned()
        .unwrap_or_default();
    while history
        .last()
        .and_then(|h| h.get("sender"))
        .and_then(|v| v.as_str())
        == Some("visitor")
    {
        history.pop();
    }
    let force_first_turn = field == "highIntentKeywords"
        || (field == "leadTriggerTiming"
            && (draft_val == "first_turn"
                || live_prompt.variables.lead_trigger_timing == "first_turn"
                || live_marketing.lead_trigger_timing == "first_turn"));
    if force_first_turn {
        history.clear();
    }
    let visitor_turns = history
        .iter()
        .filter(|h| h.get("sender").and_then(|v| v.as_str()) == Some("visitor"))
        .count() as i64;
    let turn_count = if force_first_turn {
        1
    } else {
        (visitor_turns + 1).max(1)
    };
    let current_url = format!(
        "https://{}/pricing",
        allowed_domains
            .first()
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("example.com")
    );
    let live_marketing_json = serde_json::to_value(&live_marketing).unwrap_or_else(|_| json!({}));
    let draft_marketing_json = serde_json::to_value(&draft_marketing).unwrap_or_else(|_| json!({}));
    let draft_prompt_json = serde_json::to_value(&draft_prompt).unwrap_or_else(|_| json!({}));

    let before_val = build_prompt_test_chat_value(
        tenant_id,
        &site_id_str,
        &site_name,
        "ab-before",
        &test_message,
        &current_url,
        &history,
        &procedures,
        &policy,
        &chat_mode,
        &live_marketing_json,
        &live_prompt_json,
        turn_count,
    );
    let after_val = build_prompt_test_chat_value(
        tenant_id,
        &site_id_str,
        &site_name,
        "ab-after",
        &test_message,
        &current_url,
        &history,
        &procedures,
        &policy,
        &chat_mode,
        &draft_marketing_json,
        &draft_prompt_json,
        turn_count,
    );
    let before_req = ChatRequest::from_value(&before_val).map_err(ApiError::Internal)?;
    let after_req = ChatRequest::from_value(&after_val).map_err(ApiError::Internal)?;
    let (before_res, after_res) = tokio::join!(
        crate::ai_chat::run_prompt_test(&state.ai, &state.db, &before_req, false),
        crate::ai_chat::run_prompt_test(&state.ai, &state.db, &after_req, false),
    );
    Ok(json!({
        "testMessage": test_message,
        "siteName": site_name,
        "before": before_res,
        "after": after_res,
    }))
}

async fn post_ab_test(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let proposal_id = parse_uuid_field(&id, "proposal id")?;
    billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let val = parse_json_body(&body)?;
    let message = body_opt_str(&val, "message", 2000)?;
    let edited = body_opt_str(&val, "editedValue", 8000)?;
    let res = preview_proposal_ab_test(
        &state,
        actor.tenant_id.as_str(),
        proposal_id,
        message,
        edited,
    )
    .await?;
    Ok(Json(res))
}

// ---------------------------------------------------------------------------
// Prompt snapshots / helpers for apply & rollback
// ---------------------------------------------------------------------------

fn prompt_revision_snapshot(profile: &AgentPromptProfile) -> Value {
    let vars = serde_json::to_value(&profile.variables).unwrap_or_else(|_| json!({}));
    json!({
        "name": profile.name,
        "category": profile.category,
        "description": profile.description,
        "rolePrompt": profile.role_prompt,
        "knowledgePrompt": profile.knowledge_prompt,
        "leadGuidePrompt": profile.lead_guide_prompt,
        "guardrailPrompt": profile.guardrail_prompt,
        "outputStylePrompt": profile.output_style_prompt,
        "variables": vars,
    })
}

fn slugify_prompt(name: &str) -> String {
    let mut base = String::new();
    for ch in name.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch);
        } else if !base.ends_with('-') && !base.is_empty() {
            base.push('-');
        }
    }
    let base = base.trim_matches('-').chars().take(32).collect::<String>();
    let rand: String = Uuid::new_v4().simple().to_string().chars().take(6).collect();
    if base.is_empty() {
        format!("evolved-{rand}")
    } else {
        format!("{base}-{rand}")
    }
}

fn normalize_blank_lines(s: &str) -> String {
    let mut out = s.to_string();
    while out.contains("\n\n\n") {
        out = out.replace("\n\n\n", "\n\n");
    }
    out.trim().to_string()
}

async fn fetch_enriched_single(
    pool: &PgPool,
    tenant_id: &str,
    id: Uuid,
) -> Result<Value, ApiError> {
    let row = fetch_proposal_row(pool, tenant_id, id)
        .await?
        .ok_or_else(|| ApiError::NotFound("话术提案不存在".into()))?;
    let rows = vec![row];
    let mut enriched = enrich_proposal_rows(pool, tenant_id, &rows).await?;
    Ok(enriched.pop().unwrap_or(Value::Null))
}

// ---------------------------------------------------------------------------
// Apply
// ---------------------------------------------------------------------------

async fn apply_proposal(
    state: &AppState,
    tenant_id: &str,
    proposal_id: Uuid,
    actor: &Actor,
    edited_value: Option<String>,
    fork_site_exclusive: bool,
    change_note: Option<String>,
) -> Result<Value, ApiError> {
    let actor_label = if actor.actor_label.is_empty() {
        "admin".to_string()
    } else {
        actor.actor_label.clone()
    };
    let pre_row = sqlx::query(
        "SELECT id, site_id, status FROM prompt_optimization_proposals
         WHERE id = $1::uuid AND tenant_id = $2::uuid",
    )
    .bind(proposal_id)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?
    .ok_or_else(|| ApiError::NotFound("话术提案不存在".into()))?;
    let pre_site_id = row_uuid(&pre_row, "site_id");
    let baseline_metrics = match pre_site_id {
        Some(sid) => compute_site_conversion_window(&state.db, tenant_id, sid, None).await?,
        None => json!({}),
    };

    let mut tx = state.db.begin().await.map_err(db_err)?;
    let sql = format!(
        "SELECT {PROPOSAL_SELECT} FROM prompt_optimization_proposals p
         WHERE p.id = $1::uuid AND p.tenant_id = $2::uuid FOR UPDATE"
    );
    let prop = sqlx::query(&sql)
        .bind(proposal_id)
        .bind(tenant_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or_else(|| ApiError::NotFound("话术提案不存在".into()))?;
    let status = row_str(&prop, "status");
    if status != "pending" {
        return Err(ApiError::BadRequest(format!(
            "当前提案状态为「{status}」，仅待审提案可执行采纳"
        )));
    }
    let site_id = row_uuid(&prop, "site_id");
    let scope = row_str(&prop, "target_scope");
    let field = row_str(&prop, "target_field");
    let patch_mode = row_str(&prop, "patch_mode");
    let snippet_only = row_str(&prop, "snippet_only");
    let before_value = row_str(&prop, "before_value");
    let suggested_value = row_str(&prop, "suggested_value");
    let title = row_str(&prop, "title");
    let raw_submitted = edited_value
        .as_deref()
        .unwrap_or(&suggested_value)
        .trim()
        .to_string();
    let is_unedited_suggestion = match edited_value.as_deref() {
        None => true,
        Some(v) => v.trim() == suggested_value.trim(),
    };
    let mut effective_final_value = raw_submitted;
    let mut applied_revision_id: Option<Uuid> = None;
    let mut applied_target_prompt_id: Option<Uuid> = row_uuid(&prop, "prompt_id");
    let prev_snapshot: Value;

    let snapshot_json_text: String;
    let snapshot_json_val: Value;

    if scope == "agent_prompt" {
        let mut site_row: Option<PgRow> = None;
        if let Some(sid) = site_id {
            site_row = sqlx::query(
                "SELECT id, name, prompt_id FROM sites
                 WHERE id = $1::uuid AND tenant_id = $2::uuid FOR UPDATE",
            )
            .bind(sid)
            .bind(tenant_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        let mut target_prompt_id: Option<Uuid> = None;
        if let (Some(sid), Some(_)) = (site_id, site_row.as_ref()) {
            let site_prompt_id = site_row.as_ref().and_then(|r| row_uuid(r, "prompt_id"));
            let eff = prompts::resolve_effective_prompt_for_site_tx(
                &mut tx,
                tenant_id,
                sid,
                site_prompt_id,
            )
            .await
            .map_err(db_err)?;
            target_prompt_id = eff.and_then(|p| Uuid::parse_str(&p.id).ok());
        }
        if target_prompt_id.is_none() {
            target_prompt_id = row_uuid(&prop, "prompt_id");
        }
        let Some(target_pid) = target_prompt_id else {
            return Err(ApiError::BadRequest("未找到待更新的提示词模板".into()));
        };
        let cur_prompt_row = sqlx::query(
            "SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid FOR UPDATE",
        )
        .bind(target_pid)
        .bind(tenant_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or_else(|| ApiError::BadRequest("未找到待更新的提示词模板".into()))?;
        let cur_profile = prompts::to_profile(&cur_prompt_row).map_err(db_err)?;
        let cur_profile_json = serde_json::to_value(&cur_profile).unwrap_or_else(|_| json!({}));
        let cur_field_val = coach::read_prompt_field_value(&cur_profile_json, &field);
        if is_unedited_suggestion && cur_field_val != before_value {
            if patch_mode == "append_snippet" && !snippet_only.trim().is_empty() {
                let snippet = snippet_only.trim();
                effective_final_value = if cur_field_val.contains(snippet) {
                    cur_field_val.clone()
                } else if cur_field_val.is_empty() {
                    snippet.to_string()
                } else {
                    format!("{cur_field_val}\n\n{snippet}")
                };
            } else {
                return Err(conflict(
                    "该目标字段在提案生成后已被其他更新修改，请刷新对比最新内容后再确认采纳",
                ));
            }
        }
        coach::validate_proposal_field_value(&scope, &field, &effective_final_value, &cur_field_val)
            .map_err(ApiError::BadRequest)?;

        let bound_rows = sqlx::query("SELECT id FROM sites WHERE tenant_id = $1::uuid AND prompt_id = $2::uuid")
            .bind(tenant_id)
            .bind(target_pid)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
        let bound_site_ids: Vec<Uuid> = bound_rows
            .iter()
            .filter_map(|r| row_uuid(r, "id"))
            .collect();
        let cur_sids: Vec<Uuid> = cur_prompt_row
            .try_get::<Option<Vec<Uuid>>, _>("site_ids")
            .ok()
            .flatten()
            .unwrap_or_default();
        let is_default = row_bool(&cur_prompt_row, "is_default", false);
        let is_currently_shared = {
            if cur_sids.is_empty() || is_default {
                true
            } else {
                let mut reached: HashSet<Uuid> = cur_sids.iter().copied().collect();
                for s in &bound_site_ids {
                    reached.insert(*s);
                }
                match site_id {
                    None => reached.len() > 1,
                    Some(sid) => reached.iter().any(|x| *x != sid),
                }
            }
        };
        let should_fork = fork_site_exclusive && site_id.is_some() && site_row.is_some() && is_currently_shared;

        let mut next = cur_profile.clone();
        match field.as_str() {
            "leadGuidePrompt" => next.lead_guide_prompt = effective_final_value.clone(),
            "knowledgePrompt" => next.knowledge_prompt = effective_final_value.clone(),
            "outputStylePrompt" => next.output_style_prompt = effective_final_value.clone(),
            "rolePrompt" => next.role_prompt = effective_final_value.clone(),
            "objectionHandling" => {
                next.variables.objection_handling = effective_final_value.clone()
            }
            "leadTriggerTiming" => {
                next.variables.lead_trigger_timing = effective_final_value.clone()
            }
            _ => return Err(ApiError::BadRequest(format!("不支持修改字段: {field}"))),
        }
        let next_vars_json = serde_json::to_value(&next.variables).unwrap_or_else(|_| json!({}));

        if should_fork {
            let srow = site_row.as_ref().expect("site row checked");
            let site_name = row_str(srow, "name");
            let prev_site_prompt_id = row_uuid(srow, "prompt_id");
            let fork_name = format!("{} · 专属进化提示词", js_slice(&site_name, 40));
            let slug = slugify_prompt(&fork_name);
            let description = format!(
                "基于「{}」采纳留资话术建议派生",
                row_str(&cur_prompt_row, "name")
            );
            let forked_id: Uuid = sqlx::query_scalar(
                "INSERT INTO agent_prompts (
                   tenant_id, name, slug, category, description, site_ids,
                   is_default, is_builtin, enabled, version,
                   role_prompt, knowledge_prompt, lead_guide_prompt, guardrail_prompt, output_style_prompt,
                   variables_json, updated_by
                 ) VALUES (
                   $1::uuid, $2, $3, $4, $5, $6::uuid[],
                   FALSE, FALSE, TRUE, 1,
                   $7, $8, $9, $10, $11,
                   $12::jsonb, $13
                 ) RETURNING id",
            )
            .bind(tenant_id)
            .bind(&fork_name)
            .bind(&slug)
            .bind(&next.category)
            .bind(&description)
            .bind(&vec![site_id.expect("site checked")])
            .bind(&next.role_prompt)
            .bind(&next.knowledge_prompt)
            .bind(&next.lead_guide_prompt)
            .bind(&next.guardrail_prompt)
            .bind(&next.output_style_prompt)
            .bind(next_vars_json.to_string())
            .bind(&actor_label)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
            let mut forked_profile = next.clone();
            forked_profile.id = forked_id.to_string();
            let snapshot = prompt_revision_snapshot(&forked_profile);
            let change = change_note
                .as_deref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("采纳留资话术建议派生：{title}"));
            let rev_id: Uuid = sqlx::query_scalar(
                "INSERT INTO agent_prompt_revisions (
                   tenant_id, prompt_id, version, change_note, snapshot_json, created_by
                 ) VALUES ($1::uuid, $2::uuid, 1, $3, $4::jsonb, $5)
                 RETURNING id",
            )
            .bind(tenant_id)
            .bind(forked_id)
            .bind(&change)
            .bind(snapshot.to_string())
            .bind(&actor_label)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
            applied_revision_id = Some(rev_id);
            sqlx::query(
                "UPDATE sites SET prompt_id = $1::uuid, updated_at = NOW()
                 WHERE id = $2::uuid AND tenant_id = $3::uuid",
            )
            .bind(forked_id)
            .bind(site_id.expect("site checked"))
            .bind(tenant_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            sqlx::query(
                "UPDATE prompt_optimization_proposals
                 SET prompt_id = $1::uuid, updated_at = NOW()
                 WHERE tenant_id = $2::uuid
                   AND site_id = $3::uuid
                   AND status = 'pending'
                   AND target_scope = 'agent_prompt'
                   AND id <> $4::uuid",
            )
            .bind(forked_id)
            .bind(tenant_id)
            .bind(site_id.expect("site checked"))
            .bind(proposal_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            prev_snapshot = json!({
                "scope": "agent_prompt_fork",
                "siteId": uuid_json(site_id),
                "forkedPromptId": forked_id.to_string(),
                "sourcePromptId": target_pid.to_string(),
                "prevSitePromptId": uuid_json(prev_site_prompt_id),
                "targetField": field,
                "patchMode": patch_mode,
                "snippetOnly": snippet_only,
                "prevFieldValue": cur_field_val,
                "appliedFieldValue": effective_final_value,
            });
            applied_target_prompt_id = Some(forked_id);
            snapshot_json_val = prev_snapshot.clone();
            snapshot_json_text = snapshot_json_val.to_string();
        } else {
            let next_version = cur_profile.version + 1;
            prev_snapshot = json!({
                "scope": "agent_prompt",
                "promptId": target_pid.to_string(),
                "targetField": field,
                "patchMode": patch_mode,
                "snippetOnly": snippet_only,
                "prevFieldValue": cur_field_val,
                "appliedFieldValue": effective_final_value,
            });
            let mut next_profile = next.clone();
            next_profile.version = next_version;
            let snapshot = prompt_revision_snapshot(&next_profile);
            let change = change_note
                .as_deref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("采纳留资话术建议：{title}"));
            sqlx::query(
                "UPDATE agent_prompts
                 SET version = $1,
                     role_prompt = $2,
                     knowledge_prompt = $3,
                     lead_guide_prompt = $4,
                     output_style_prompt = $5,
                     variables_json = $6::jsonb,
                     updated_by = $7,
                     updated_at = NOW()
                 WHERE id = $8::uuid AND tenant_id = $9::uuid",
            )
            .bind(next_version)
            .bind(&next.role_prompt)
            .bind(&next.knowledge_prompt)
            .bind(&next.lead_guide_prompt)
            .bind(&next.output_style_prompt)
            .bind(next_vars_json.to_string())
            .bind(&actor_label)
            .bind(target_pid)
            .bind(tenant_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            let rev_id: Uuid = sqlx::query_scalar(
                "INSERT INTO agent_prompt_revisions (
                   tenant_id, prompt_id, version, change_note, snapshot_json, created_by
                 ) VALUES ($1::uuid, $2::uuid, $3, $4, $5::jsonb, $6)
                 RETURNING id",
            )
            .bind(tenant_id)
            .bind(target_pid)
            .bind(next_version as i32)
            .bind(&change)
            .bind(snapshot.to_string())
            .bind(&actor_label)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
            applied_revision_id = Some(rev_id);
            applied_target_prompt_id = Some(target_pid);
            snapshot_json_val = prev_snapshot.clone();
            snapshot_json_text = snapshot_json_val.to_string();
        }
    } else if scope == "site_marketing" {
        let Some(sid) = site_id else {
            return Err(ApiError::BadRequest(
                "站点营销话术提案缺少关联站点".into(),
            ));
        };
        let site_row = sqlx::query(
            "SELECT * FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid FOR UPDATE",
        )
        .bind(sid)
        .bind(tenant_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or_else(|| ApiError::NotFound("关联站点不存在".into()))?;
        let site_name = row_str(&site_row, "name");
        let chat_mode_raw = row_opt_str(&site_row, "chat_mode");
        let chat_mode = normalize_chat_mode(chat_mode_raw.map(Value::String).as_ref()).to_string();
        let mkt_json_raw = row_json(&site_row, "marketing_config_json");
        let cur_mkt = normalize_marketing_config(
            if mkt_json_raw.is_null() { None } else { Some(&mkt_json_raw) },
            &site_name,
            &chat_mode,
        );
        let cur_mkt_val = serde_json::to_value(&cur_mkt).unwrap_or_else(|_| json!({}));
        let cur_field_val = coach::read_marketing_field_value(&cur_mkt_val, &field);
        coach::validate_proposal_field_value(&scope, &field, &effective_final_value, &cur_field_val)
            .map_err(ApiError::BadRequest)?;
        let mut next_mkt = cur_mkt.clone();
        match field.as_str() {
            "valueHook" => next_mkt.value_hook = effective_final_value.clone(),
            "leadTriggerTiming" => next_mkt.lead_trigger_timing = effective_final_value.clone(),
            "highIntentKeywords" => {
                let kws = dedup_preserve(coach::split_keywords(&effective_final_value));
                next_mkt.high_intent_keywords = kws.clone();
                effective_final_value = kws.join("、");
            }
            _ => {
                return Err(ApiError::BadRequest(format!(
                    "不支持的站点营销配置字段: {field}"
                )))
            }
        }
        prev_snapshot = json!({
            "scope": "site_marketing",
            "siteId": sid.to_string(),
            "targetField": field,
            "prevFieldValue": cur_field_val,
            "prevKeywords": cur_mkt.high_intent_keywords,
            "appliedFieldValue": effective_final_value,
        });
        let next_mkt_val = serde_json::to_value(&next_mkt).unwrap_or_else(|_| json!({}));
        sqlx::query(
            "UPDATE sites SET marketing_config_json = $1::jsonb, updated_at = NOW()
             WHERE id = $2::uuid AND tenant_id = $3::uuid",
        )
        .bind(next_mkt_val.to_string())
        .bind(sid)
        .bind(tenant_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        snapshot_json_val = prev_snapshot.clone();
        snapshot_json_text = snapshot_json_val.to_string();
    } else {
        return Err(ApiError::BadRequest(format!("不支持的提案范围: {scope}")));
    }

    let updated_id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE prompt_optimization_proposals
         SET status = 'applied',
             prompt_id = COALESCE($1::uuid, prompt_id),
             applied_value = $2,
             applied_prompt_revision_id = $3::uuid,
             prev_snapshot_json = $4::jsonb,
             baseline_metrics_json = $5::jsonb,
             reviewed_by = $6,
             reviewed_at = NOW(),
             updated_at = NOW()
         WHERE id = $7::uuid AND tenant_id = $8::uuid AND status = 'pending'
         RETURNING id",
    )
    .bind(applied_target_prompt_id)
    .bind(&effective_final_value)
    .bind(applied_revision_id)
    .bind(&snapshot_json_text)
    .bind(&baseline_metrics.to_string())
    .bind(&actor_label)
    .bind(proposal_id)
    .bind(tenant_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    let _ = snapshot_json_val;
    if updated_id.is_none() {
        return Err(conflict(
            "该提案已被其他管理员并发处理，请刷新页面查看最新状态",
        ));
    }
    tx.commit().await.map_err(db_err)?;

    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(actor)),
        "evolution.proposal.apply",
        "prompt_optimization_proposal",
        Some(&proposal_id.to_string()),
        &format!("采纳留资话术迭代建议「{title}」（目标字段：{field}）"),
        None,
        None,
    )
    .await;
    let item = fetch_enriched_single(&state.db, tenant_id, proposal_id).await?;
    Ok(json!({ "item": item }))
}

async fn post_apply(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let proposal_id = parse_uuid_field(&id, "proposal id")?;
    let val = parse_json_body(&body)?;
    let edited = body_opt_str(&val, "editedValue", 8000)?;
    let fork = body_bool(&val, "forkSiteExclusive", false)?;
    let change_note = body_opt_str(&val, "changeNote", 200)?;
    let res = apply_proposal(
        &state,
        actor.tenant_id.as_str(),
        proposal_id,
        &actor,
        edited,
        fork,
        change_note,
    )
    .await?;
    Ok(Json(res))
}

// ---------------------------------------------------------------------------
// Reject
// ---------------------------------------------------------------------------

async fn reject_proposal(
    state: &AppState,
    tenant_id: &str,
    proposal_id: Uuid,
    reason: String,
    actor: &Actor,
) -> Result<Value, ApiError> {
    let actor_label = if actor.actor_label.is_empty() {
        "admin".to_string()
    } else {
        actor.actor_label.clone()
    };
    let trimmed: String = reason.trim().chars().take(240).collect();
    let reason_final = if trimmed.is_empty() {
        "管理员评估暂不采纳".to_string()
    } else {
        trimmed
    };
    if fetch_proposal_row(&state.db, tenant_id, proposal_id).await?.is_none() {
        return Err(ApiError::NotFound("话术提案不存在".into()));
    }
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE prompt_optimization_proposals
         SET status = 'rejected', reject_reason = $1, reviewed_by = $2,
             reviewed_at = NOW(), updated_at = NOW()
         WHERE id = $3::uuid AND tenant_id = $4::uuid AND status = 'pending'
         RETURNING id",
    )
    .bind(&reason_final)
    .bind(&actor_label)
    .bind(proposal_id)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    if updated.is_none() {
        return Err(ApiError::BadRequest("该提案不存在或已处理".into()));
    }
    let title = fetch_proposal_row(&state.db, tenant_id, proposal_id)
        .await?
        .map(|r| row_str(&r, "title"))
        .unwrap_or_default();
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(actor)),
        "evolution.proposal.reject",
        "prompt_optimization_proposal",
        Some(&proposal_id.to_string()),
        &format!("驳回留资话术建议「{title}」"),
        None,
        None,
    )
    .await;
    let item = fetch_enriched_single(&state.db, tenant_id, proposal_id).await?;
    Ok(json!({ "item": item }))
}

async fn post_reject(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let proposal_id = parse_uuid_field(&id, "proposal id")?;
    let val = parse_json_body(&body)?;
    let reason = body_opt_str(&val, "reason", 240)?
        .unwrap_or_else(|| "管理员评估暂不采纳".to_string());
    let res = reject_proposal(
        &state,
        actor.tenant_id.as_str(),
        proposal_id,
        reason,
        &actor,
    )
    .await?;
    Ok(Json(res))
}

// ---------------------------------------------------------------------------
// Rollback
// ---------------------------------------------------------------------------

async fn surgically_revert_prompt_field(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    tenant_id: &str,
    cur_row: &PgRow,
    snap: &Value,
    proposal_title: &str,
    actor_label: &str,
) -> Result<(), ApiError> {
    let cur_profile = prompts::to_profile(cur_row).map_err(db_err)?;
    let prompt_id = Uuid::parse_str(&cur_profile.id)
        .map_err(|_| ApiError::Internal("Invalid prompt id".into()))?;
    let cur_profile_json = serde_json::to_value(&cur_profile).unwrap_or_else(|_| json!({}));
    let mut next = cur_profile.clone();

    if let (Some(field), Some(prev_val)) = (
        snap.get("targetField").and_then(|v| v.as_str()),
        snap.get("prevFieldValue"),
    ) {
        let live_field_val = coach::read_prompt_field_value(&cur_profile_json, field);
        let applied_field_val = snap
            .get("appliedFieldValue")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let reverted_val = if live_field_val == applied_field_val {
            match prev_val {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            }
        } else {
            let snippet = snap
                .get("snippetOnly")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let patch_mode = snap.get("patchMode").and_then(|v| v.as_str()).unwrap_or("");
            if patch_mode == "append_snippet"
                && !snippet.is_empty()
                && live_field_val.contains(&snippet)
            {
                normalize_blank_lines(&live_field_val.replace(&snippet, ""))
            } else {
                return Err(conflict(
                    "该目标字段在采纳后已被后续版本再次修改，为避免覆盖最新配置，请前往「版本历史」核对后手动回滚",
                ));
            }
        };
        match field {
            "leadGuidePrompt" => next.lead_guide_prompt = reverted_val,
            "knowledgePrompt" => next.knowledge_prompt = reverted_val,
            "outputStylePrompt" => next.output_style_prompt = reverted_val,
            "rolePrompt" => next.role_prompt = reverted_val,
            "objectionHandling" => next.variables.objection_handling = reverted_val,
            "leadTriggerTiming" => {
                next.variables.lead_trigger_timing =
                    if ["inherit", "first_turn", "after_answer", "intent_or_turn2"]
                        .contains(&reverted_val.as_str())
                    {
                        reverted_val
                    } else {
                        "inherit".to_string()
                    };
            }
            _ => {}
        }
    } else if let Some(prev) = snap.get("prevSnapshot").and_then(|v| v.as_object()) {
        let get_str = |k: &str, fallback: &str| -> String {
            prev.get(k)
                .and_then(|v| v.as_str())
                .unwrap_or(fallback)
                .to_string()
        };
        next.role_prompt = get_str("rolePrompt", &next.role_prompt);
        next.knowledge_prompt = get_str("knowledgePrompt", &next.knowledge_prompt);
        next.lead_guide_prompt = get_str("leadGuidePrompt", &next.lead_guide_prompt);
        next.output_style_prompt = get_str("outputStylePrompt", &next.output_style_prompt);
        if let Some(vars) = prev.get("variables") {
            let cat = next.category.clone();
            next.variables = prompts::normalize_prompt_variables(Some(vars), &cat);
        }
    }

    let next_ver = next.version + 1;
    next.version = next_ver;
    let next_vars_json = serde_json::to_value(&next.variables).unwrap_or_else(|_| json!({}));
    sqlx::query(
        "UPDATE agent_prompts
         SET version = $1,
             role_prompt = $2,
             knowledge_prompt = $3,
             lead_guide_prompt = $4,
             output_style_prompt = $5,
             variables_json = $6::jsonb,
             updated_by = $7,
             updated_at = NOW()
         WHERE id = $8::uuid AND tenant_id = $9::uuid",
    )
    .bind(next_ver as i32)
    .bind(&next.role_prompt)
    .bind(&next.knowledge_prompt)
    .bind(&next.lead_guide_prompt)
    .bind(&next.output_style_prompt)
    .bind(next_vars_json.to_string())
    .bind(actor_label)
    .bind(prompt_id)
    .bind(tenant_id)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    let snapshot = prompt_revision_snapshot(&next);
    sqlx::query(
        "INSERT INTO agent_prompt_revisions (
           tenant_id, prompt_id, version, change_note, snapshot_json, created_by
         ) VALUES ($1::uuid, $2::uuid, $3, $4, $5::jsonb, $6)",
    )
    .bind(tenant_id)
    .bind(prompt_id)
    .bind(next_ver as i32)
    .bind(format!("撤回留资话术建议：{proposal_title}"))
    .bind(snapshot.to_string())
    .bind(actor_label)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

async fn rollback_proposal(
    state: &AppState,
    tenant_id: &str,
    proposal_id: Uuid,
    actor: &Actor,
) -> Result<Value, ApiError> {
    let actor_label = if actor.actor_label.is_empty() {
        "admin".to_string()
    } else {
        actor.actor_label.clone()
    };
    let mut tx = state.db.begin().await.map_err(db_err)?;
    let sql = format!(
        "SELECT {PROPOSAL_SELECT} FROM prompt_optimization_proposals p
         WHERE p.id = $1::uuid AND p.tenant_id = $2::uuid FOR UPDATE"
    );
    let prop = sqlx::query(&sql)
        .bind(proposal_id)
        .bind(tenant_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .ok_or_else(|| ApiError::NotFound("话术提案不存在".into()))?;
    let status = row_str(&prop, "status");
    let snap = row_json(&prop, "prev_snapshot_json");
    if status != "applied" || !snap.is_object() {
        return Err(ApiError::BadRequest(
            "仅已采纳且具备历史快照的提案可执行撤回".into(),
        ));
    }
    let title = row_str(&prop, "title");
    let snap_scope = snap.get("scope").and_then(|v| v.as_str()).unwrap_or("");
    match snap_scope {
        "agent_prompt" => {
            if let Some(pid) = snap
                .get("promptId")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok())
            {
                let cur_prompt = sqlx::query(
                    "SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid FOR UPDATE",
                )
                .bind(pid)
                .bind(tenant_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
                if let Some(cur) = cur_prompt.as_ref() {
                    surgically_revert_prompt_field(
                        &mut tx,
                        tenant_id,
                        cur,
                        &snap,
                        &title,
                        &actor_label,
                    )
                    .await?;
                }
            }
        }
        "agent_prompt_fork" => {
            let site_id = snap
                .get("siteId")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            let forked_pid = snap
                .get("forkedPromptId")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            let prev_site_pid = snap
                .get("prevSitePromptId")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            let source_pid = snap
                .get("sourcePromptId")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            let site_row = if let Some(sid) = site_id {
                sqlx::query(
                    "SELECT id, prompt_id FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid FOR UPDATE",
                )
                .bind(sid)
                .bind(tenant_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?
            } else {
                None
            };
            let current_site_prompt_id = site_row.as_ref().and_then(|r| row_uuid(r, "prompt_id"));
            let forked_cur = if let Some(fid) = forked_pid {
                sqlx::query(
                    "SELECT * FROM agent_prompts WHERE id = $1::uuid AND tenant_id = $2::uuid FOR UPDATE",
                )
                .bind(fid)
                .bind(tenant_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?
            } else {
                None
            };
            let other_bound_cnt: i64 = if let (Some(fid), Some(sid)) = (forked_pid, site_id) {
                sqlx::query_scalar(
                    "SELECT COUNT(*)::bigint FROM sites WHERE tenant_id = $1::uuid AND prompt_id = $2::uuid AND id <> $3::uuid",
                )
                .bind(tenant_id)
                .bind(fid)
                .bind(sid)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?
            } else {
                0
            };
            let forked_version = forked_cur.as_ref().map(|r| row_i64(r, "version", 1)).unwrap_or(0);
            let still_bound = site_row.is_some()
                && (current_site_prompt_id.is_none() || current_site_prompt_id == forked_pid);
            if forked_cur.is_some() && forked_version == 1 && other_bound_cnt == 0 && still_bound {
                let restore_pid = prev_site_pid.or(source_pid);
                if let Some(sid) = site_id {
                    sqlx::query(
                        "UPDATE sites SET prompt_id = $1::uuid, updated_at = NOW()
                         WHERE id = $2::uuid AND tenant_id = $3::uuid",
                    )
                    .bind(restore_pid)
                    .bind(sid)
                    .bind(tenant_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    if let Some(fid) = forked_pid {
                        sqlx::query(
                            "UPDATE agent_prompts SET enabled = FALSE, updated_at = NOW()
                             WHERE id = $1::uuid AND tenant_id = $2::uuid",
                        )
                        .bind(fid)
                        .bind(tenant_id)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                        sqlx::query(
                            "UPDATE prompt_optimization_proposals
                             SET prompt_id = $1::uuid, updated_at = NOW()
                             WHERE tenant_id = $2::uuid AND site_id = $3::uuid
                               AND status = 'pending' AND prompt_id = $4::uuid",
                        )
                        .bind(restore_pid)
                        .bind(tenant_id)
                        .bind(sid)
                        .bind(fid)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                    }
                }
            } else if let Some(forked) = forked_cur.as_ref() {
                if snap.get("targetField").is_some() && snap.get("prevFieldValue").is_some() {
                    surgically_revert_prompt_field(
                        &mut tx,
                        tenant_id,
                        forked,
                        &snap,
                        &title,
                        &actor_label,
                    )
                    .await?;
                } else {
                    return Err(conflict(
                        "派生提示词已被其他站点绑定或发生结构变更，请前往提示词管理手动调整",
                    ));
                }
            } else {
                return Err(conflict(
                    "派生提示词已被其他站点绑定或发生结构变更，请前往提示词管理手动调整",
                ));
            }
        }
        "site_marketing" => {
            let site_id = snap
                .get("siteId")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            if let Some(sid) = site_id {
                let site_row = sqlx::query(
                    "SELECT * FROM sites WHERE id = $1::uuid AND tenant_id = $2::uuid FOR UPDATE",
                )
                .bind(sid)
                .bind(tenant_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
                if let Some(site_row) = site_row.as_ref() {
                    let site_name = row_str(site_row, "name");
                    let chat_mode_raw = row_opt_str(site_row, "chat_mode");
                    let chat_mode =
                        normalize_chat_mode(chat_mode_raw.map(Value::String).as_ref()).to_string();
                    let mkt_json_raw = row_json(site_row, "marketing_config_json");
                    let cur_mkt = normalize_marketing_config(
                        if mkt_json_raw.is_null() { None } else { Some(&mkt_json_raw) },
                        &site_name,
                        &chat_mode,
                    );
                    let cur_mkt_val = serde_json::to_value(&cur_mkt).unwrap_or_else(|_| json!({}));
                    let mut next_mkt = cur_mkt.clone();
                    if let (Some(field), Some(prev_val)) = (
                        snap.get("targetField").and_then(|v| v.as_str()),
                        snap.get("prevFieldValue"),
                    ) {
                        let live_val = coach::read_marketing_field_value(&cur_mkt_val, field);
                        let applied_val = snap
                            .get("appliedFieldValue")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        if live_val != applied_val {
                            return Err(conflict(
                                "该站点留电配置字段在采纳后已被手动修改，为避免覆盖最新配置，请前往站点管理手动调整",
                            ));
                        }
                        let prev_str = match prev_val {
                            Value::String(s) => s.clone(),
                            Value::Null => String::new(),
                            other => other.to_string(),
                        };
                        match field {
                            "valueHook" => next_mkt.value_hook = prev_str,
                            "leadTriggerTiming" => {
                                next_mkt.lead_trigger_timing =
                                    if ["first_turn", "after_answer", "intent_or_turn2"]
                                        .contains(&prev_str.as_str())
                                    {
                                        prev_str
                                    } else {
                                        "intent_or_turn2".to_string()
                                    };
                            }
                            "highIntentKeywords" => {
                                next_mkt.high_intent_keywords = match snap.get("prevKeywords") {
                                    Some(Value::Array(arr)) => arr
                                        .iter()
                                        .filter_map(|x| x.as_str())
                                        .map(|s| s.to_string())
                                        .collect(),
                                    _ => dedup_preserve(coach::split_keywords(&prev_str)),
                                };
                            }
                            _ => {}
                        }
                    } else if let Some(prev_mkt) = snap.get("prevMarketingConfig") {
                        next_mkt = normalize_marketing_config(Some(prev_mkt), &site_name, &chat_mode);
                    }
                    let next_mkt_val = serde_json::to_value(&next_mkt).unwrap_or_else(|_| json!({}));
                    sqlx::query(
                        "UPDATE sites SET marketing_config_json = $1::jsonb, updated_at = NOW()
                         WHERE id = $2::uuid AND tenant_id = $3::uuid",
                    )
                    .bind(next_mkt_val.to_string())
                    .bind(sid)
                    .bind(tenant_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                }
            }
        }
        _ => {}
    }
    let updated: Option<Uuid> = sqlx::query_scalar(
        "UPDATE prompt_optimization_proposals
         SET status = 'rolled_back', reviewed_by = $1, updated_at = NOW()
         WHERE id = $2::uuid AND tenant_id = $3::uuid AND status = 'applied'
         RETURNING id",
    )
    .bind(&actor_label)
    .bind(proposal_id)
    .bind(tenant_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    if updated.is_none() {
        return Err(conflict("该提案已被并发撤回，请刷新页面查看最新状态"));
    }
    tx.commit().await.map_err(db_err)?;
    audit::log(
        &state.db,
        Some(&AuditActor::from_actor(actor)),
        "evolution.proposal.rollback",
        "prompt_optimization_proposal",
        Some(&proposal_id.to_string()),
        &format!("一键撤回已采纳的留资话术建议「{title}」，恢复采纳前字段值"),
        None,
        None,
    )
    .await;
    let item = fetch_enriched_single(&state.db, tenant_id, proposal_id).await?;
    Ok(json!({ "item": item }))
}

async fn post_rollback(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = auth(&state, &headers, &peer, &["ops:write"]).await?;
    let proposal_id = parse_uuid_field(&id, "proposal id")?;
    let res = rollback_proposal(&state, actor.tenant_id.as_str(), proposal_id, &actor).await?;
    Ok(Json(res))
}
