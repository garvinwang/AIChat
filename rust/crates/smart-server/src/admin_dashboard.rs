//! Admin console controller port (task 4.2): dashboard.controller.ts.

use crate::auth::{client_ip, require_auth};
use crate::error::ApiError;
use crate::faq_portal_config::normalize_platform_faq_settings;
use crate::state::AppState;
use crate::util::{
    iso_utc, js_num_value, js_number_to_string, js_slice, js_string, js_truthy,
};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::HeaderMap;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::Row;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

const BIZ_TZ: &str = "Asia/Shanghai";

const SCENE_CATALOG: &[(&str, &str, &str)] = &[
    ("intent_router", "意图路由", "对话"),
    ("chat_reply", "客户对话回复", "对话"),
    ("agent_copilot", "坐席辅助建议", "协同"),
    ("embedding", "知识向量化", "知识"),
    ("rerank", "检索重排", "知识"),
    ("auto_analysis", "会话自动质检", "质检"),
    ("faq_generation", "FAQ 自动沉淀", "知识"),
    ("lead_extraction", "线索结构清洗", "线索"),
];

const SLOT_LABELS: &[&str] = &["00-04", "04-08", "08-12", "12-16", "16-20", "20-24"];

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if *ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn js_math_round(v: f64) -> f64 {
    if !v.is_finite() {
        return v;
    }
    (v + 0.5).floor()
}

/// JS `Number.prototype.toFixed(digits)` on the exact binary value, with ties
/// rounded up (away from zero) as required by ECMAScript.
fn js_to_fixed(v: f64, digits: usize) -> String {
    if v.is_nan() {
        return "NaN".to_string();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let neg = v < 0.0;
    let abs = v.abs();
    let precision = digits + 25;
    let s = format!("{:.*}", precision, abs);
    let dot = s.find('.').unwrap_or(s.len());
    let int_part = &s[..dot];
    let frac = if dot < s.len() { &s[dot + 1..] } else { "" };
    let mut kept = String::with_capacity(int_part.len() + digits);
    kept.push_str(int_part);
    if digits > 0 {
        kept.push_str(&frac[..digits.min(frac.len())]);
    }
    let round_up = frac
        .as_bytes()
        .get(digits)
        .map(|b| *b >= b'5')
        .unwrap_or(false);
    if round_up {
        let mut bytes = kept.into_bytes();
        let mut i = bytes.len();
        loop {
            if i == 0 {
                bytes.insert(0, b'1');
                break;
            }
            i -= 1;
            if bytes[i] == b'9' {
                bytes[i] = b'0';
            } else {
                bytes[i] += 1;
                break;
            }
        }
        kept = String::from_utf8(bytes).unwrap_or_default();
    }
    let out = if digits == 0 {
        kept
    } else {
        let idx = kept.len().saturating_sub(digits);
        format!("{}.{}", &kept[..idx], &kept[idx..])
    };
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

fn round1(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    js_to_fixed(v, 1).parse::<f64>().unwrap_or(0.0)
}

fn clamp_score(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    js_math_round(v).max(0.0).min(100.0)
}

fn grade_of(score: f64) -> &'static str {
    if score >= 92.0 {
        "S"
    } else if score >= 80.0 {
        "A"
    } else if score >= 65.0 {
        "B"
    } else {
        "C"
    }
}

/// 动态归一化加权：仅对存在真实样本的维度（score !== null）计算加权平均。
fn weighted_composite(items: &[(f64, Option<f64>)]) -> Option<f64> {
    let mut weight_sum = 0.0;
    let mut score_sum = 0.0;
    for (weight, score) in items {
        if let Some(s) = score {
            if s.is_finite() {
                weight_sum += *weight;
                score_sum += *weight * *s;
            }
        }
    }
    if weight_sum <= 0.0 {
        return None;
    }
    Some(clamp_score(score_sum / weight_sum))
}

fn latency_to_score(ms: f64) -> f64 {
    if ms <= 1000.0 {
        100.0
    } else if ms <= 4000.0 {
        clamp_score(100.0 - ((ms - 1000.0) / 3000.0) * 60.0)
    } else {
        20.0
    }
}

fn js_num_str(v: f64) -> String {
    js_number_to_string(v)
}

fn num_value(v: f64) -> Value {
    js_num_value(v)
}

fn opt_num_value(v: Option<f64>) -> Value {
    match v {
        Some(x) => js_num_value(x),
        None => Value::Null,
    }
}

fn format_en_us(n: i64) -> String {
    let neg = n < 0;
    let digits = (n as i128).abs().to_string();
    let mut out = String::new();
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

fn channel_label(ch: &str) -> String {
    match ch {
        "inline_card" => "会话留资卡",
        "chat_auto_extract" => "对话自动提取",
        "quick_button" => "快捷按钮",
        "standalone_bar" => "独立页极速留电",
        "manual" => "人工录入",
        "webhook_ingest" => "Webhook 接入",
        "ai_paste" => "AI 粘贴解析",
        _ => ch,
    }
    .to_string()
}

fn kb_type_label(t: &str) -> String {
    match t {
        "sitemap" => "站点采集",
        "file" => "文档文件",
        "faq" => "FAQ 条目",
        "api" => "接口同步",
        _ => t,
    }
    .to_string()
}

#[derive(Clone, Copy)]
struct ReasonMeta {
    key: &'static str,
    label: &'static str,
    short_label: &'static str,
    color: &'static str,
    prescription: &'static str,
    action_label: &'static str,
    action_target: &'static str,
}

const REASON_OBJECTION: ReasonMeta = ReasonMeta {
    key: "objection",
    label: "访客顾虑 / 明确婉拒留电",
    short_label: "婉拒留电",
    color: "#F04452",
    prescription: "访客表达防骚扰或暂不方便接电话，建议优化异议降压安抚话术或补充企微二维码轻量承接",
    action_label: "优化异议话术",
    action_target: "prompts_objection",
};

const REASON_GAP_OR_HANDOFF: ReasonMeta = ReasonMeta {
    key: "gap_or_handoff",
    label: "答疑卡壳 / 知识缺口或转接流失",
    short_label: "缺口/转接流失",
    color: "#F97316",
    prescription: "AI 置信度偏低、命中知识盲区或转人工未闭环，建议先补齐 FAQ 知识切片并检查护栏转接衔接",
    action_label: "补知识/查流程",
    action_target: "analytics_or_flow",
};

const REASON_CARD_IGNORED: ReasonMeta = ReasonMeta {
    key: "card_ignored",
    label: "已弹卡引导但未提交",
    short_label: "弹卡未填",
    color: "#D97706",
    prescription: "留电卡已触达但未打动访客，建议强化利益钩子（免费诊断/报价清单）、精简表单字段或避免首轮强弹",
    action_label: "优化留电钩子",
    action_target: "prompts_lead_guide",
};

const REASON_NO_INVITE: ReasonMeta = ReasonMeta {
    key: "no_invite",
    label: "多轮互动未触发留电引导",
    short_label: "未触发引导",
    color: "#7C5CFC",
    prescription: "访客已多轮咨询但全程未弹出留电卡，建议前移触发时机、扩充高意向触发词或开启留电引导开关",
    action_label: "调优触发时机",
    action_target: "prompts_timing",
};

fn reason_meta(key: &str) -> ReasonMeta {
    match key {
        "objection" => REASON_OBJECTION,
        "gap_or_handoff" => REASON_GAP_OR_HANDOFF,
        "card_ignored" => REASON_CARD_IGNORED,
        _ => REASON_NO_INVITE,
    }
}

struct ConvAnalyticsSql {
    is_converted: String,
    is_completed: String,
    is_unconverted: String,
    is_shallow_bounce: String,
    is_active_in_progress: String,
    reason_objection: String,
    reason_gap_or_handoff: String,
    reason_card_ignored: String,
    reason_no_invite: String,
    reason_case_expr: String,
}

fn build_conv_analytics_sql(c: &str) -> ConvAnalyticsSql {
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
    let is_active_in_progress = format!("(NOT {has_valid_lead} AND NOT {is_completed})");
    let is_shallow_bounce =
        format!("(NOT {has_valid_lead} AND {is_completed} AND NOT {is_engaged})");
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

    ConvAnalyticsSql {
        is_converted,
        is_completed,
        is_unconverted,
        is_shallow_bounce,
        is_active_in_progress,
        reason_objection,
        reason_gap_or_handoff,
        reason_card_ignored,
        reason_no_invite,
        reason_case_expr,
    }
}

// ---- row decoding helpers ----

fn opt_i64(row: &PgRow, col: &str) -> Option<i64> {
    if let Ok(v) = row.try_get::<Option<i64>, _>(col) {
        return v;
    }
    if let Ok(v) = row.try_get::<Option<i32>, _>(col) {
        return v.map(|x| x as i64);
    }
    if let Ok(v) = row.try_get::<Option<i16>, _>(col) {
        return v.map(|x| x as i64);
    }
    None
}

fn row_i64(row: &PgRow, col: &str) -> i64 {
    opt_i64(row, col).unwrap_or(0)
}

fn opt_f64(row: &PgRow, col: &str) -> Option<f64> {
    row.try_get::<Option<f64>, _>(col).ok().flatten()
}

fn opt_bool(row: &PgRow, col: &str) -> Option<bool> {
    row.try_get::<Option<bool>, _>(col).ok().flatten()
}

fn row_bool(row: &PgRow, col: &str) -> bool {
    opt_bool(row, col).unwrap_or(false)
}

fn opt_string(row: &PgRow, col: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(col).ok().flatten()
}

fn row_string(row: &PgRow, col: &str) -> String {
    opt_string(row, col).unwrap_or_default()
}

fn opt_uuid_string(row: &PgRow, col: &str) -> Option<String> {
    row.try_get::<Option<Uuid>, _>(col)
        .ok()
        .flatten()
        .map(|u| u.to_string())
}

fn row_uuid_string(row: &PgRow, col: &str) -> String {
    opt_uuid_string(row, col).unwrap_or_default()
}

fn opt_json(row: &PgRow, col: &str) -> Option<Value> {
    row.try_get::<Option<Value>, _>(col).ok().flatten()
}

fn opt_ts(row: &PgRow, col: &str) -> Option<DateTime<Utc>> {
    row.try_get::<Option<DateTime<Utc>>, _>(col)
        .ok()
        .flatten()
}

fn ts_value(row: &PgRow, col: &str) -> Value {
    match opt_ts(row, col) {
        Some(dt) => json!(iso_utc(dt)),
        None => Value::Null,
    }
}

fn opt_text_array(row: &PgRow, col: &str) -> Option<Vec<String>> {
    row.try_get::<Option<Vec<String>>, _>(col).ok().flatten()
}

fn opt_uuid_array(row: &PgRow, col: &str) -> Option<Vec<Uuid>> {
    row.try_get::<Option<Vec<Uuid>>, _>(col).ok().flatten()
}

fn obj_get<'a>(v: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    v.and_then(|x| x.as_object())
        .and_then(|m| m.get(key))
}

fn js_or_field(v: Option<&Value>, fallback: &str) -> String {
    match v {
        Some(x) if js_truthy(Some(x)) => js_string(Some(x)),
        _ => fallback.to_string(),
    }
}

async fn fetch_site_rows(
    state: &AppState,
    sql: &str,
    tenant: Uuid,
    site: Option<Uuid>,
) -> Result<Vec<PgRow>, ApiError> {
    let mut q = sqlx::query(sql).bind(tenant);
    if let Some(s) = site {
        q = q.bind(s);
    }
    q.fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))
}

async fn fetch_tenant_rows(
    state: &AppState,
    sql: &str,
    tenant: Uuid,
) -> Result<Vec<PgRow>, ApiError> {
    sqlx::query(sql)
        .bind(tenant)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))
}

// ---- small data structs ----

#[derive(Default)]
struct ScopeRow {
    curr_total: i64,
    curr_converted: i64,
    curr_unconverted: i64,
    curr_shallow: i64,
    curr_active: i64,
    prev_converted: i64,
    prev_unconverted: i64,
    card_shown_completed: i64,
    card_ignored_total: i64,
    avg_turns_unconverted: Option<f64>,
    reason_objection: i64,
    reason_gap_handoff: i64,
    reason_card_ignored: i64,
    reason_no_invite: i64,
    turn1_hi: i64,
    turn2: i64,
    turn3_4: i64,
    turn5_plus: i64,
    emb_converted: i64,
    emb_unconverted: i64,
    std_converted: i64,
    std_unconverted: i64,
}

struct RouteEntry {
    configured: bool,
    provider_name: Option<String>,
    model: Option<String>,
}

struct UsageEntry {
    calls: f64,
    tokens: f64,
    avg_latency_ms: f64,
    error_calls: f64,
    fallback_calls: f64,
}

struct SiteInfo {
    id: String,
    name: String,
    chat_mode: String,
    value: Value,
}

struct Pillar {
    key: &'static str,
    label: &'static str,
    score: Option<f64>,
    color: &'static str,
    detail: String,
}

struct SampleInfo {
    chat_mode: String,
    value: Value,
}

/// GET /api/v1/dashboard/overview
pub async fn get_overview(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;

    let raw_range = q.get("range").map(|s| s.as_str()).unwrap_or("7d");
    let norm_range = if raw_range == "30d" { "30d" } else { "7d" };
    let range_label = if norm_range == "30d" { "30日" } else { "7日" };
    let interval_sql = if norm_range == "30d" {
        "INTERVAL '30 days'"
    } else {
        "INTERVAL '7 days'"
    };
    let curr_day_offset = if norm_range == "30d" { 29 } else { 6 };
    let prev_start_day_offset = if norm_range == "30d" { 59 } else { 13 };
    let prev_end_day_offset = if norm_range == "30d" { 30 } else { 7 };

    let site_id: Option<String> = q
        .get("siteId")
        .filter(|s| !s.is_empty() && s.as_str() != "all" && is_uuid(s))
        .cloned();
    let site_uuid: Option<Uuid> = site_id.as_ref().and_then(|s| Uuid::parse_str(s).ok());
    let tenant_uuid = Uuid::parse_str(_actor.tenant_id.as_str()).expect("default tenant uuid");

    let conv_site_filter = if site_id.is_some() {
        " AND site_id = $2"
    } else {
        ""
    };
    let c_alias_site_filter = if site_id.is_some() {
        " AND c.site_id = $2"
    } else {
        ""
    };
    let l_alias_site_filter = if site_id.is_some() {
        " AND l.site_id = $2"
    } else {
        ""
    };
    let arr_site_filter = if site_id.is_some() {
        " AND ($2::uuid = ANY(site_ids) OR cardinality(site_ids) = 0)"
    } else {
        ""
    };
    let nullable_site_filter = if site_id.is_some() {
        " AND (site_id = $2 OR site_id IS NULL)"
    } else {
        ""
    };
    let f_alias_nullable_filter = if site_id.is_some() {
        " AND (f.site_id = $2 OR f.site_id IS NULL)"
    } else {
        ""
    };
    let scene_site_filter = if site_id.is_some() {
        " AND (r.site_id = $2 OR r.site_id IS NULL)"
    } else {
        " AND r.site_id IS NULL"
    };

    let c_ai_owned_expr = "(c.status = 'ai_active' OR (c.status = 'resolved' AND (c.resolved_by IS NULL OR c.resolved_by = 'ai')))";
    let c_human_owned_expr = "(c.status IN ('handoff_pending', 'human_active') OR (c.status = 'resolved' AND c.resolved_by = 'human'))";

    let c_analytics = build_conv_analytics_sql("c");
    let is_converted = &c_analytics.is_converted;
    let is_completed = &c_analytics.is_completed;
    let is_unconverted = &c_analytics.is_unconverted;
    let is_shallow_bounce = &c_analytics.is_shallow_bounce;
    let is_active_in_progress = &c_analytics.is_active_in_progress;
    let reason_objection = &c_analytics.reason_objection;
    let reason_gap_or_handoff = &c_analytics.reason_gap_or_handoff;
    let reason_card_ignored = &c_analytics.reason_card_ignored;
    let reason_no_invite = &c_analytics.reason_no_invite;
    let reason_case_expr = &c_analytics.reason_case_expr;

    // 1. 会话全局聚合
    let sql_conv_stats = format!(
        r#"SELECT
          COUNT(*)::int AS total,
          COUNT(DISTINCT visitor_id)::int AS engaged_visitors,
          COUNT(*) FILTER (WHERE (created_at AT TIME ZONE '{BIZ_TZ}')::date = (NOW() AT TIME ZONE '{BIZ_TZ}')::date)::int AS today_total,
          COUNT(*) FILTER (WHERE status = 'ai_active')::int AS ai_active,
          COUNT(*) FILTER (WHERE status = 'resolved' AND (resolved_by IS NULL OR resolved_by = 'ai'))::int AS resolved_ai,
          COUNT(*) FILTER (WHERE status = 'handoff_pending')::int AS pending_handoff,
          COUNT(*) FILTER (WHERE status = 'human_active')::int AS human_active,
          COUNT(*) FILTER (WHERE status = 'resolved' AND resolved_by = 'human')::int AS resolved_human,
          COUNT(*) FILTER (WHERE {c_ai_owned_expr})::int AS ai_handled,
          COUNT(*) FILTER (WHERE {c_human_owned_expr})::int AS human_handoff_total,
          COUNT(*) FILTER (WHERE {is_converted})::int AS lead_captured_convs,
          COUNT(*) FILTER (
            WHERE LOWER(COALESCE(BTRIM(c.sentiment), '')) IN ('positive', '满意', '正向', '高意向', '积极', '友好', '好评')
          )::int AS sentiment_positive,
          COUNT(*) FILTER (
            WHERE LOWER(COALESCE(BTRIM(c.sentiment), '')) IN ('negative', '焦急', '焦虑', '急迫', '不满', '投诉', '愤怒', '负向', '差评')
          )::int AS sentiment_negative,
          COUNT(*) FILTER (
            WHERE LOWER(COALESCE(BTRIM(c.sentiment), '')) NOT IN (
              'positive', '满意', '正向', '高意向', '积极', '友好', '好评',
              'negative', '焦急', '焦虑', '急迫', '不满', '投诉', '愤怒', '负向', '差评'
            )
          )::int AS sentiment_neutral,
          COUNT(c.ai_confidence_avg)::int AS conf_samples,
          ROUND(AVG(c.ai_confidence_avg) * 100, 1)::float8 AS avg_conf_pct
         FROM conversations c WHERE c.tenant_id = $1{c_alias_site_filter}"#
    );

    // 2. 多站点维度统计
    let sql_sites = format!(
        r#"SELECT
          s.id, s.name, s.site_key, s.allowed_domains, s.theme_json, s.status, s.is_demo, s.chat_mode,
          COUNT(DISTINCT c.id)::int AS conv_count,
          COUNT(DISTINCT c.id) FILTER (WHERE (c.created_at AT TIME ZONE '{BIZ_TZ}')::date = (NOW() AT TIME ZONE '{BIZ_TZ}')::date)::int AS today_count,
          COUNT(DISTINCT c.id) FILTER (WHERE {c_ai_owned_expr})::int AS ai_count,
          COUNT(DISTINCT c.id) FILTER (WHERE c.status = 'handoff_pending')::int AS pending_count,
          COUNT(c.ai_confidence_avg)::int AS conf_samples,
          ROUND(AVG(c.ai_confidence_avg) * 100, 1)::float8 AS avg_conf_pct,
          COUNT(DISTINCT c.id) FILTER (WHERE {is_converted})::int AS converted_conv_count,
          COUNT(DISTINCT c.id) FILTER (WHERE {is_unconverted})::int AS unconverted_conv_count,
          (SELECT COUNT(*)::int FROM leads l WHERE l.tenant_id = $1 AND l.site_id = s.id AND l.status != 'invalid') AS leads_count,
          (SELECT COUNT(*)::int
             FROM qa_evaluations q
             JOIN conversations qc ON qc.id = q.conversation_id
             WHERE q.tenant_id = $1 AND qc.site_id = s.id) AS qa_eval_count,
          (SELECT ROUND(AVG(q.accuracy_score), 1)::float8
             FROM qa_evaluations q
             JOIN conversations qc ON qc.id = q.conversation_id
             WHERE q.tenant_id = $1 AND qc.site_id = s.id) AS qa_accuracy,
          (SELECT COUNT(*)::int FROM faq_documents f WHERE f.tenant_id = $1 AND f.status != 'archived' AND (f.site_id = s.id OR f.site_id IS NULL)) AS faq_count,
          (SELECT COUNT(*)::int FROM knowledge_sources k WHERE k.tenant_id = $1 AND (s.id = ANY(k.site_ids) OR cardinality(k.site_ids) = 0)) AS kb_count,
          (SELECT COUNT(*)::int FROM knowledge_sources k WHERE k.tenant_id = $1 AND k.sync_status = 'synced' AND (s.id = ANY(k.site_ids) OR cardinality(k.site_ids) = 0)) AS kb_synced_count
         FROM sites s
         LEFT JOIN conversations c ON c.site_id = s.id
         WHERE s.tenant_id = $1
         GROUP BY s.id
         ORDER BY s.is_demo ASC, s.created_at ASC"#
    );

    // 3. 知识源总数、同步就绪数、切片数
    let sql_kb_count = format!(
        r#"SELECT
           COUNT(*)::int AS cnt,
           COUNT(*) FILTER (WHERE sync_status = 'synced')::int AS synced_cnt,
           COALESCE(SUM(chunk_count), 0)::int AS chunks
         FROM knowledge_sources WHERE tenant_id = $1{arr_site_filter}"#
    );

    // 4. AOP 业务流程
    let sql_proc_count = format!(
        r#"SELECT
           COUNT(*)::int AS total_cnt,
           COUNT(*) FILTER (WHERE enabled = TRUE)::int AS enabled_cnt
         FROM procedures WHERE tenant_id = $1{arr_site_filter}"#
    );

    // 5. AI 自动质检统计
    let sql_qa_stats = format!(
        r#"SELECT
           ROUND(AVG(q.accuracy_score), 1)::float8 AS avg_accuracy,
           ROUND(AVG(q.tone_score), 1)::float8 AS avg_tone,
           ROUND(AVG(q.compliance_score), 1)::float8 AS avg_compliance,
           COUNT(q.compliance_score)::int AS compliance_samples,
           COUNT(*)::int AS eval_count,
           COUNT(DISTINCT q.conversation_id)::int AS evaluated_convs,
           COUNT(*) FILTER (WHERE q.resolved = TRUE)::int AS resolved_eval_count,
           COUNT(*) FILTER (WHERE q.knowledge_gap_topic IS NOT NULL AND BTRIM(q.knowledge_gap_topic) <> '')::int AS gap_count
         FROM qa_evaluations q
         JOIN conversations c ON c.id = q.conversation_id
         WHERE q.tenant_id = $1{c_alias_site_filter}"#
    );

    // 6. 侧栏与全局汇总计数
    let sql_extra_stats = format!(
        r#"SELECT
           (SELECT COUNT(*)::int FROM ai_providers WHERE tenant_id = $1 AND enabled = TRUE) AS providers_cnt,
           (SELECT COUNT(*)::int FROM agent_prompts WHERE tenant_id = $1 AND enabled = TRUE{arr_site_filter}) AS prompts_cnt,
           (SELECT COUNT(*)::int FROM faq_candidates WHERE tenant_id = $1 AND status = 'draft'{arr_site_filter}) AS faq_drafts_cnt,
           (SELECT COUNT(*)::int FROM cli_devices WHERE tenant_id = $1 AND status = 'active') AS cli_devices_cnt,
           (SELECT COUNT(*)::int FROM admin_users WHERE tenant_id = $1) AS total_users_cnt,
           (SELECT COUNT(*)::int FROM admin_users WHERE tenant_id = $1 AND status = 'active') AS active_users_cnt,
           (SELECT COUNT(*)::int FROM leads WHERE tenant_id = $1{conv_site_filter}) AS total_leads_cnt,
           (SELECT COUNT(*)::int FROM leads WHERE tenant_id = $1 AND status = 'new'{conv_site_filter}) AS new_leads_cnt,
           (SELECT COUNT(*)::int FROM visitors WHERE tenant_id = $1{conv_site_filter}) AS total_visitors_cnt,
           (SELECT COALESCE(SUM(total_tokens), 0)::bigint FROM ai_usage_logs WHERE tenant_id = $1{conv_site_filter} AND created_at >= NOW() - INTERVAL '7 days') AS tokens_7d,
           (SELECT COALESCE(SUM(total_tokens), 0)::bigint FROM ai_usage_logs WHERE tenant_id = $1{conv_site_filter} AND created_at >= NOW() - {interval_sql}) AS tokens_range,
           (SELECT COUNT(*)::int FROM business_keywords WHERE tenant_id = $1 AND enabled = TRUE{nullable_site_filter}) AS total_keywords,
           (SELECT COUNT(*)::int FROM faq_documents WHERE tenant_id = $1 AND status != 'archived'{nullable_site_filter}) AS total_faqs,
           (SELECT COUNT(*)::int FROM faq_documents WHERE tenant_id = $1 AND status = 'published'{nullable_site_filter}) AS published_faqs,
           (
             (SELECT COUNT(*)::int FROM faq_documents WHERE tenant_id = $1 AND status = 'pending_review'{nullable_site_filter}) +
             (SELECT COUNT(*)::int FROM faq_revisions r JOIN faq_documents f ON f.id = r.faq_id
              WHERE r.tenant_id = $1 AND r.status = 'pending_approval' AND r.action != 'create'{f_alias_nullable_filter})
           ) AS pending_faq_reviews,
           (SELECT COUNT(*)::int FROM prompt_optimization_proposals
            WHERE tenant_id = $1 AND status = 'pending'{nullable_site_filter}) AS pending_prompt_proposals,
           (SELECT COUNT(*)::int FROM lead_conversation_insights
            WHERE tenant_id = $1{conv_site_filter}) AS lead_insights_cnt"#
    );

    // 7. 对话主链路 AI 响应延迟
    let sql_latency = format!(
        r#"SELECT COALESCE(ROUND(AVG(latency_ms)), 0)::int AS avg_ms, COUNT(*)::int AS call_cnt
         FROM ai_usage_logs
         WHERE tenant_id = $1{conv_site_filter} AND scene IN ('chat_reply', 'intent_router')
           AND created_at >= NOW() - {interval_sql}"#
    );

    // 8. 会话解决与留资趋势
    let sql_trends = if norm_range == "30d" {
        format!(
            r#"WITH base AS (
               SELECT (NOW() AT TIME ZONE '{BIZ_TZ}')::date AS today_cn
             ),
             buckets AS (
               SELECT
                 idx,
                 (base.today_cn - ((9 - idx) * 3 + 2))::date AS start_day,
                 (base.today_cn - ((9 - idx) * 3))::date AS end_day
               FROM base, generate_series(0, 9) AS idx
             )
             SELECT
               CASE WHEN b.idx = 9 THEN '近3日' ELSE to_char(b.end_day, 'MM/DD') END AS label,
               (SELECT COUNT(*)::int FROM conversations c
                  WHERE c.tenant_id = $1{c_alias_site_filter}
                    AND {c_ai_owned_expr}
                    AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date BETWEEN b.start_day AND b.end_day) AS ai_solved,
               (SELECT COUNT(*)::int FROM conversations c
                  WHERE c.tenant_id = $1{c_alias_site_filter}
                    AND {c_human_owned_expr}
                    AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date BETWEEN b.start_day AND b.end_day) AS human_handoff,
               (SELECT COUNT(*)::int FROM leads l
                  WHERE l.tenant_id = $1{l_alias_site_filter}
                    AND l.status != 'invalid'
                    AND (l.created_at AT TIME ZONE '{BIZ_TZ}')::date BETWEEN b.start_day AND b.end_day) AS leads_captured,
               (SELECT COUNT(*)::int FROM conversations c
                  JOIN sites s ON s.id = c.site_id
                  WHERE c.tenant_id = $1{c_alias_site_filter}
                    AND COALESCE(s.chat_mode, 'hybrid') IN ('marketing', 'hybrid')
                    AND {is_unconverted}
                    AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date BETWEEN b.start_day AND b.end_day) AS unconverted_mkt,
               (SELECT COUNT(*)::int FROM conversations c
                  WHERE c.tenant_id = $1{c_alias_site_filter}
                    AND {is_unconverted}
                    AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date BETWEEN b.start_day AND b.end_day) AS unconverted_all
             FROM buckets b
             ORDER BY b.idx ASC"#
        )
    } else {
        format!(
            r#"WITH base AS (
               SELECT (NOW() AT TIME ZONE '{BIZ_TZ}')::date AS today_cn
             ),
             days AS (
               SELECT (base.today_cn - offs)::date AS day, base.today_cn
               FROM base, generate_series(6, 0, -1) AS offs
             )
             SELECT
               CASE WHEN d.day = d.today_cn THEN '今日' ELSE to_char(d.day, 'MM/DD') END AS label,
               (SELECT COUNT(*)::int FROM conversations c
                  WHERE c.tenant_id = $1{c_alias_site_filter}
                    AND {c_ai_owned_expr}
                    AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date = d.day) AS ai_solved,
               (SELECT COUNT(*)::int FROM conversations c
                  WHERE c.tenant_id = $1{c_alias_site_filter}
                    AND {c_human_owned_expr}
                    AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date = d.day) AS human_handoff,
               (SELECT COUNT(*)::int FROM leads l
                  WHERE l.tenant_id = $1{l_alias_site_filter}
                    AND l.status != 'invalid'
                    AND (l.created_at AT TIME ZONE '{BIZ_TZ}')::date = d.day) AS leads_captured,
               (SELECT COUNT(*)::int FROM conversations c
                  JOIN sites s ON s.id = c.site_id
                  WHERE c.tenant_id = $1{c_alias_site_filter}
                    AND COALESCE(s.chat_mode, 'hybrid') IN ('marketing', 'hybrid')
                    AND {is_unconverted}
                    AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date = d.day) AS unconverted_mkt,
               (SELECT COUNT(*)::int FROM conversations c
                  WHERE c.tenant_id = $1{c_alias_site_filter}
                    AND {is_unconverted}
                    AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date = d.day) AS unconverted_all
             FROM days d
             ORDER BY d.day ASC"#
        )
    };

    let sql_tenant_policy = "SELECT model_policy_json FROM tenants WHERE id = $1";

    // 9. 消息互动量
    let sql_msg_stats = format!(
        r#"SELECT
           COUNT(m.id)::int AS total_messages,
           COUNT(m.id) FILTER (WHERE m.sender_type = 'visitor')::int AS visitor_messages,
           COUNT(m.id) FILTER (WHERE m.sender_type = 'ai')::int AS ai_messages,
           COUNT(m.id) FILTER (WHERE m.sender_type = 'agent')::int AS agent_messages
         FROM messages m
         JOIN conversations c ON c.id = m.conversation_id
         WHERE c.tenant_id = $1{c_alias_site_filter}"#
    );

    // 10. 营销留资漏斗与 AI 清洗状态
    let sql_lead_funnel = format!(
        r#"SELECT
           COUNT(*)::int AS total,
           COUNT(*) FILTER (WHERE status != 'invalid')::int AS valid_total,
           COUNT(*) FILTER (WHERE status = 'new')::int AS status_new,
           COUNT(*) FILTER (WHERE status = 'contacted')::int AS status_contacted,
           COUNT(*) FILTER (WHERE status = 'qualified')::int AS status_qualified,
           COUNT(*) FILTER (WHERE status = 'closed')::int AS status_closed,
           COUNT(*) FILTER (WHERE status = 'invalid')::int AS status_invalid,
           COUNT(*) FILTER (WHERE status != 'invalid' AND intent_level = 'A')::int AS intent_a,
           COUNT(*) FILTER (WHERE status != 'invalid' AND intent_level = 'B')::int AS intent_b,
           COUNT(*) FILTER (WHERE status != 'invalid' AND intent_level = 'C')::int AS intent_c,
           COUNT(*) FILTER (WHERE clean_status = 'cleaned')::int AS clean_cleaned,
           COUNT(*) FILTER (WHERE clean_status = 'pending')::int AS clean_pending,
           COUNT(*) FILTER (WHERE clean_status = 'needs_review')::int AS clean_review,
           COUNT(*) FILTER (WHERE clean_status = 'invalid')::int AS clean_invalid,
           ROUND(AVG(lead_score) FILTER (WHERE status != 'invalid'), 1)::float8 AS avg_lead_score,
           ROUND(AVG(lead_score) FILTER (WHERE clean_status = 'cleaned'), 1)::float8 AS cleaned_avg_score
         FROM leads WHERE tenant_id = $1{conv_site_filter}"#
    );

    let sql_lead_channel = format!(
        r#"SELECT capture_channel AS channel, COUNT(*)::int AS cnt
         FROM leads WHERE tenant_id = $1 AND status != 'invalid'{conv_site_filter}
         GROUP BY capture_channel
         ORDER BY cnt DESC"#
    );

    // 11. 质检访客意图排行
    let sql_qa_intents = format!(
        r#"SELECT COALESCE(NULLIF(BTRIM(q.intent_category), ''), '未分类') AS intent, COUNT(*)::int AS cnt
         FROM qa_evaluations q
         JOIN conversations c ON c.id = q.conversation_id
         WHERE q.tenant_id = $1{c_alias_site_filter}
         GROUP BY COALESCE(NULLIF(BTRIM(q.intent_category), ''), '未分类')
         ORDER BY cnt DESC
         LIMIT 8"#
    );

    // 12. 质检知识缺口排行
    let sql_qa_gaps = format!(
        r#"SELECT
           q.knowledge_gap_topic AS topic,
           COUNT(*)::int AS occurrences,
           MAX(q.suggested_faq_question) AS suggested_question
         FROM qa_evaluations q
         JOIN conversations c ON c.id = q.conversation_id
         WHERE q.tenant_id = $1{c_alias_site_filter}
           AND q.knowledge_gap_topic IS NOT NULL
           AND BTRIM(q.knowledge_gap_topic) <> ''
         GROUP BY q.knowledge_gap_topic
         ORDER BY occurrences DESC, MAX(q.created_at) DESC
         LIMIT 6"#
    );

    // 13. 业务关键词库
    let sql_keywords = format!(
        r#"SELECT id, keyword, category, priority, hit_count, enabled
         FROM business_keywords
         WHERE tenant_id = $1 AND enabled = TRUE{nullable_site_filter}
         ORDER BY hit_count DESC, CASE priority WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END, updated_at DESC"#
    );

    // 14. FAQ 文档状态与公开浏览/有用率
    let sql_faq_docs = format!(
        r#"SELECT id, status, keywords, keyword_ids, page_views, helpful_yes, helpful_no
         FROM faq_documents
         WHERE tenant_id = $1{nullable_site_filter}"#
    );

    // 15. 知识源类型构成
    let sql_kb_types = format!(
        r#"SELECT type, COUNT(*)::int AS cnt, COALESCE(SUM(chunk_count), 0)::int AS chunks
         FROM knowledge_sources
         WHERE tenant_id = $1{arr_site_filter}
         GROUP BY type
         ORDER BY cnt DESC"#
    );

    // 16. 知识切片向量化真实进度
    let sql_chunk_embed = format!(
        r#"SELECT
           COUNT(*)::int AS total_chunks,
           COUNT(*) FILTER (WHERE embedding IS NOT NULL)::int AS embedded_chunks
         FROM knowledge_chunks
         WHERE tenant_id = $1{arr_site_filter}"#
    );

    // 17. AI 供应商
    let sql_ai_providers = "SELECT id, name, provider_type, enabled, health_status, last_latency_ms
         FROM ai_providers WHERE tenant_id = $1 ORDER BY created_at ASC";

    // 18. AI 8 大场景路由
    let sql_ai_routes = format!(
        r#"SELECT r.scene, r.site_id, r.primary_provider_id, r.primary_model, r.enabled, p.name AS provider_name
         FROM ai_scene_routes r
         LEFT JOIN ai_providers p ON p.id = r.primary_provider_id
         WHERE r.tenant_id = $1{scene_site_filter}"#
    );

    // 19. AI 场景调用统计
    let sql_ai_usage = format!(
        r#"SELECT
           scene,
           COUNT(*)::int AS calls,
           COALESCE(SUM(total_tokens), 0)::bigint AS tokens,
           COALESCE(ROUND(AVG(latency_ms)), 0)::int AS avg_latency_ms,
           COUNT(*) FILTER (WHERE status = 'error' OR status = 'budget_blocked')::int AS error_calls,
           COUNT(*) FILTER (WHERE status = 'fallback_ok')::int AS fallback_calls
         FROM ai_usage_logs
         WHERE tenant_id = $1{conv_site_filter} AND created_at >= NOW() - {interval_sql}
         GROUP BY scene"#
    );

    // 20. MCP / REST 连接器
    let sql_connectors = format!(
        r#"SELECT
           COUNT(*)::int AS total_cnt,
           COUNT(*) FILTER (WHERE enabled = TRUE)::int AS enabled_cnt
         FROM connectors WHERE tenant_id = $1{arr_site_filter}"#
    );

    // 21. 近 7 日 × 6 时段热力矩阵
    let sql_heatmap = format!(
        r#"WITH base AS (
           SELECT (NOW() AT TIME ZONE '{BIZ_TZ}')::date AS today_cn
         ),
         days AS (
           SELECT (base.today_cn - offs)::date AS day, base.today_cn
           FROM base, generate_series(6, 0, -1) AS offs
         ),
         slots AS (
           SELECT generate_series(0, 5) AS slot_idx
         )
         SELECT
           d.day,
           CASE WHEN d.day = d.today_cn THEN '今日' ELSE to_char(d.day, 'MM/DD') END AS day_label,
           s.slot_idx,
           (SELECT COUNT(*)::int FROM messages m
              JOIN conversations c ON c.id = m.conversation_id
              WHERE c.tenant_id = $1{c_alias_site_filter}
                AND (m.created_at AT TIME ZONE '{BIZ_TZ}')::date = d.day
                AND FLOOR(EXTRACT(HOUR FROM (m.created_at AT TIME ZONE '{BIZ_TZ}')) / 4)::int = s.slot_idx) AS msg_cnt,
           (SELECT COUNT(*)::int FROM conversations c
              WHERE c.tenant_id = $1{c_alias_site_filter}
                AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date = d.day
                AND FLOOR(EXTRACT(HOUR FROM (c.created_at AT TIME ZONE '{BIZ_TZ}')) / 4)::int = s.slot_idx) AS conv_cnt
         FROM days d
         CROSS JOIN slots s
         ORDER BY d.day ASC, s.slot_idx ASC"#
    );

    // 22. 活跃发布版本
    let sql_releases = "SELECT DISTINCT ON (target) target, release_no, theme_key, note, deployed_by_label, created_at
         FROM web_releases
         WHERE tenant_id = $1 AND is_active = TRUE
         ORDER BY target, created_at DESC";

    // 23. 近期平台审计日志
    let sql_audits = "SELECT id, actor_type, actor_label, action, resource_type, summary, created_at
         FROM audit_logs
         WHERE tenant_id = $1
         ORDER BY created_at DESC
         LIMIT 6";

    // 24. 近期异步任务
    let sql_jobs = "SELECT id, type, status, progress_pct, total_items, processed_items, created_at
         FROM async_jobs
         WHERE tenant_id = $1
         ORDER BY created_at DESC
         LIMIT 4";

    // 25. 「聊完但未留资」双视角聚合诊断
    let sql_unconverted_agg = format!(
        r#"WITH cal AS (
           SELECT (NOW() AT TIME ZONE '{BIZ_TZ}')::date AS today_cn
         ),
         conv_base AS (
           SELECT
             c.id,
             COALESCE(s.chat_mode, 'hybrid') IN ('marketing', 'hybrid') AS is_mkt,
             (c.created_at AT TIME ZONE '{BIZ_TZ}')::date >= (cal.today_cn - {curr_day_offset}) AS is_curr,
             (c.created_at AT TIME ZONE '{BIZ_TZ}')::date BETWEEN (cal.today_cn - {prev_start_day_offset}) AND (cal.today_cn - {prev_end_day_offset}) AS is_prev,
             c.visitor_turn_count,
             c.lead_card_shown_count,
             COALESCE(c.entry_channel, 'widget_embedded') AS entry_channel,
             ({is_converted}) AS is_converted,
             ({is_completed}) AS is_completed,
             ({is_unconverted}) AS is_unconverted,
             ({is_shallow_bounce}) AS is_shallow,
             ({is_active_in_progress}) AS is_active_chat,
             ({reason_objection}) AS r_objection,
             ({reason_gap_or_handoff}) AS r_gap_handoff,
             ({reason_card_ignored}) AS r_card_ignored,
             ({reason_no_invite}) AS r_no_invite
           FROM conversations c
           JOIN sites s ON s.id = c.site_id
           CROSS JOIN cal
           WHERE c.tenant_id = $1{c_alias_site_filter}
             AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date >= (cal.today_cn - {prev_start_day_offset})
         )
         SELECT
           sc.scope,
           COUNT(b.id) FILTER (WHERE b.is_curr)::int AS curr_total,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.is_converted)::int AS curr_converted,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.is_unconverted)::int AS curr_unconverted,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.is_shallow)::int AS curr_shallow,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.is_active_chat)::int AS curr_active,
           COUNT(b.id) FILTER (WHERE b.is_prev AND b.is_converted)::int AS prev_converted,
           COUNT(b.id) FILTER (WHERE b.is_prev AND b.is_unconverted)::int AS prev_unconverted,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.lead_card_shown_count >= 1 AND (b.is_converted OR b.is_completed))::int AS card_shown_completed,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.lead_card_shown_count >= 1 AND NOT b.is_converted AND b.is_completed)::int AS card_ignored_total,
           ROUND(AVG(b.visitor_turn_count) FILTER (WHERE b.is_curr AND b.is_unconverted), 1)::float8 AS avg_turns_unconverted,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.r_objection)::int AS reason_objection,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.r_gap_handoff)::int AS reason_gap_handoff,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.r_card_ignored)::int AS reason_card_ignored,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.r_no_invite)::int AS reason_no_invite,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.is_unconverted AND b.visitor_turn_count <= 1)::int AS turn1_hi,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.is_unconverted AND b.visitor_turn_count = 2)::int AS turn2,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.is_unconverted AND b.visitor_turn_count BETWEEN 3 AND 4)::int AS turn3_4,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.is_unconverted AND b.visitor_turn_count >= 5)::int AS turn5_plus,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.entry_channel = 'widget_embedded' AND b.is_converted)::int AS emb_converted,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.entry_channel = 'widget_embedded' AND b.is_unconverted)::int AS emb_unconverted,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.entry_channel != 'widget_embedded' AND b.is_converted)::int AS std_converted,
           COUNT(b.id) FILTER (WHERE b.is_curr AND b.entry_channel != 'widget_embedded' AND b.is_unconverted)::int AS std_unconverted
         FROM (VALUES ('marketing'), ('all')) AS sc(scope)
         LEFT JOIN conv_base b ON (sc.scope = 'all' OR b.is_mkt = TRUE)
         GROUP BY sc.scope"#
    );

    // 26. 当前统计周期内近期典型「聊完未留资」会话样本
    let sql_unconverted_samples = format!(
        r#"SELECT
           c.id, c.site_id, c.visitor_turn_count, c.lead_card_shown_count, c.lead_card_first_turn,
           c.entry_channel, c.last_visitor_message, c.summary, c.updated_at,
           s.name AS site_name, s.theme_json AS site_theme_json, s.chat_mode,
           v.name AS visitor_name,
           ({reason_case_expr}) AS reason_key
         FROM conversations c
         JOIN sites s ON s.id = c.site_id
         JOIN visitors v ON v.id = c.visitor_id
         WHERE c.tenant_id = $1{c_alias_site_filter}
           AND (c.created_at AT TIME ZONE '{BIZ_TZ}')::date >= ((NOW() AT TIME ZONE '{BIZ_TZ}')::date - {curr_day_offset})
           AND {is_unconverted}
         ORDER BY c.updated_at DESC
         LIMIT 12"#
    );

    let conv_stats_rows = fetch_site_rows(&state, &sql_conv_stats, tenant_uuid, site_uuid).await?;
    let site_rows = fetch_tenant_rows(&state, &sql_sites, tenant_uuid).await?;
    let kb_count_rows = fetch_site_rows(&state, &sql_kb_count, tenant_uuid, site_uuid).await?;
    let proc_count_rows = fetch_site_rows(&state, &sql_proc_count, tenant_uuid, site_uuid).await?;
    let qa_stats_rows = fetch_site_rows(&state, &sql_qa_stats, tenant_uuid, site_uuid).await?;
    let extra_stats_rows =
        fetch_site_rows(&state, &sql_extra_stats, tenant_uuid, site_uuid).await?;
    let latency_rows = fetch_site_rows(&state, &sql_latency, tenant_uuid, site_uuid).await?;
    let trend_rows = fetch_site_rows(&state, &sql_trends, tenant_uuid, site_uuid).await?;
    let tenant_policy_rows =
        fetch_tenant_rows(&state, sql_tenant_policy, tenant_uuid).await?;
    let msg_stats_rows =
        fetch_site_rows(&state, &sql_msg_stats, tenant_uuid, site_uuid).await?;
    let lead_funnel_rows =
        fetch_site_rows(&state, &sql_lead_funnel, tenant_uuid, site_uuid).await?;
    let lead_channel_rows =
        fetch_site_rows(&state, &sql_lead_channel, tenant_uuid, site_uuid).await?;
    let qa_intents_rows =
        fetch_site_rows(&state, &sql_qa_intents, tenant_uuid, site_uuid).await?;
    let qa_gaps_rows = fetch_site_rows(&state, &sql_qa_gaps, tenant_uuid, site_uuid).await?;
    let keywords_rows = fetch_site_rows(&state, &sql_keywords, tenant_uuid, site_uuid).await?;
    let faq_docs_rows = fetch_site_rows(&state, &sql_faq_docs, tenant_uuid, site_uuid).await?;
    let kb_types_rows = fetch_site_rows(&state, &sql_kb_types, tenant_uuid, site_uuid).await?;
    let chunk_embed_rows =
        fetch_site_rows(&state, &sql_chunk_embed, tenant_uuid, site_uuid).await?;
    let ai_providers_rows =
        fetch_tenant_rows(&state, sql_ai_providers, tenant_uuid).await?;
    let ai_routes_rows = fetch_site_rows(&state, &sql_ai_routes, tenant_uuid, site_uuid).await?;
    let ai_usage_rows = fetch_site_rows(&state, &sql_ai_usage, tenant_uuid, site_uuid).await?;
    let connectors_rows =
        fetch_site_rows(&state, &sql_connectors, tenant_uuid, site_uuid).await?;
    let heatmap_rows = fetch_site_rows(&state, &sql_heatmap, tenant_uuid, site_uuid).await?;
    let releases_rows = fetch_tenant_rows(&state, sql_releases, tenant_uuid).await?;
    let audits_rows = fetch_tenant_rows(&state, sql_audits, tenant_uuid).await?;
    let jobs_rows = fetch_tenant_rows(&state, sql_jobs, tenant_uuid).await?;
    let unconverted_agg_rows =
        fetch_site_rows(&state, &sql_unconverted_agg, tenant_uuid, site_uuid).await?;
    let unconverted_samples_rows =
        fetch_site_rows(&state, &sql_unconverted_samples, tenant_uuid, site_uuid).await?;

    let faq_platform = normalize_platform_faq_settings(
        tenant_policy_rows
            .first()
            .and_then(|r| opt_json(r, "model_policy_json"))
            .as_ref(),
    );

    // ---- conversation aggregate ----
    let c_row = conv_stats_rows.first();
    let c_total = c_row.map(|r| row_i64(r, "total")).unwrap_or(0);
    let engaged_visitors = c_row
        .map(|r| row_i64(r, "engaged_visitors"))
        .unwrap_or(0);
    let today_total = c_row.map(|r| row_i64(r, "today_total")).unwrap_or(0);
    let c_ai_active = c_row.map(|r| row_i64(r, "ai_active")).unwrap_or(0);
    let c_resolved_ai = c_row.map(|r| row_i64(r, "resolved_ai")).unwrap_or(0);
    let pending_handoff = c_row
        .map(|r| row_i64(r, "pending_handoff"))
        .unwrap_or(0);
    let human_active = c_row.map(|r| row_i64(r, "human_active")).unwrap_or(0);
    let resolved_human = c_row
        .map(|r| row_i64(r, "resolved_human"))
        .unwrap_or(0);
    let ai_handled = c_row.map(|r| row_i64(r, "ai_handled")).unwrap_or(0);
    let human_handoff_total = c_row
        .map(|r| row_i64(r, "human_handoff_total"))
        .unwrap_or(0);
    let lead_captured_convs = c_row
        .map(|r| row_i64(r, "lead_captured_convs"))
        .unwrap_or(0);
    let sentiment_positive = c_row
        .map(|r| row_i64(r, "sentiment_positive"))
        .unwrap_or(0);
    let sentiment_negative = c_row
        .map(|r| row_i64(r, "sentiment_negative"))
        .unwrap_or(0);
    let sentiment_neutral = c_row
        .map(|r| row_i64(r, "sentiment_neutral"))
        .unwrap_or(0);
    let conf_samples = c_row.map(|r| row_i64(r, "conf_samples")).unwrap_or(0);
    let avg_conf_pct = if conf_samples > 0 {
        c_row.and_then(|r| opt_f64(r, "avg_conf_pct"))
    } else {
        None
    };

    let total_convs = c_total;
    let ai_rate_pct = if total_convs > 0 {
        Some(round1((ai_handled as f64 / total_convs as f64) * 100.0))
    } else {
        None
    };
    let handoff_rate_pct = if total_convs > 0 {
        Some(round1(
            (human_handoff_total as f64 / total_convs as f64) * 100.0,
        ))
    } else {
        None
    };

    let avg_latency_ms = latency_rows
        .first()
        .map(|r| row_i64(r, "avg_ms"))
        .unwrap_or(0);
    let latency_calls = latency_rows
        .first()
        .map(|r| row_i64(r, "call_cnt"))
        .unwrap_or(0);
    let avg_resp_label = if latency_calls > 0 {
        if avg_latency_ms >= 1000 {
            format!("{}s", js_to_fixed(avg_latency_ms as f64 / 1000.0, 2))
        } else {
            format!("{}ms", avg_latency_ms)
        }
    } else {
        "--".to_string()
    };

    // ---- FAQ & keyword coverage ----
    let mut active_faqs: Vec<HashSet<String>> = Vec::new();
    let mut faq_keyword_texts: Vec<Vec<String>> = Vec::new();
    for row in &faq_docs_rows {
        let status = row_string(row, "status");
        if status != "archived" {
            let ids: HashSet<String> = opt_uuid_array(row, "keyword_ids")
                .unwrap_or_default()
                .into_iter()
                .map(|u| u.to_string())
                .collect();
            let kws: Vec<String> = opt_text_array(row, "keywords")
                .unwrap_or_default()
                .into_iter()
                .map(|k| k.to_lowercase())
                .collect();
            active_faqs.push(ids);
            faq_keyword_texts.push(kws);
        }
    }

    let mut keyword_items: Vec<Value> = Vec::new();
    for row in &keywords_rows {
        let kw_id = row_uuid_string(row, "id");
        let kw_keyword = row_string(row, "keyword");
        let kw_lower = kw_keyword.to_lowercase();
        let mut covered_faq_count = 0usize;
        for idx in 0..active_faqs.len() {
            let ids = &active_faqs[idx];
            let kws = &faq_keyword_texts[idx];
            if ids.contains(&kw_id) || kws.iter().any(|k| k == &kw_lower) {
                covered_faq_count += 1;
            }
        }
        let category = opt_string(row, "category")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "产品能力".to_string());
        let priority = opt_string(row, "priority")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "medium".to_string());
        keyword_items.push(json!({
            "id": kw_id,
            "keyword": kw_keyword,
            "category": category,
            "priority": priority,
            "hitCount": row_i64(row, "hit_count"),
            "coveredFaqCount": covered_faq_count,
            "covered": covered_faq_count > 0,
        }));
    }
    let keyword_total = keyword_items.len() as i64;
    let keyword_covered = keyword_items
        .iter()
        .filter(|k| {
            k.get("covered")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        })
        .count() as i64;
    let keyword_coverage_pct = if keyword_total > 0 {
        Some(round1(
            (keyword_covered as f64 / keyword_total as f64) * 100.0,
        ))
    } else {
        None
    };

    // FAQ lifecycle
    let mut faq_published = 0i64;
    let mut faq_pending_review = 0i64;
    let mut faq_draft = 0i64;
    let mut faq_archived = 0i64;
    let mut faq_total_views = 0i64;
    let mut faq_helpful_yes = 0i64;
    let mut faq_helpful_no = 0i64;
    for row in &faq_docs_rows {
        match row_string(row, "status").as_str() {
            "published" => faq_published += 1,
            "pending_review" => faq_pending_review += 1,
            "archived" => faq_archived += 1,
            _ => faq_draft += 1,
        }
        faq_total_views += row_i64(row, "page_views");
        faq_helpful_yes += row_i64(row, "helpful_yes");
        faq_helpful_no += row_i64(row, "helpful_no");
    }
    let faq_helpful_total = faq_helpful_yes + faq_helpful_no;
    let faq_helpful_rate_pct = if faq_helpful_total > 0 {
        Some(round1(
            (faq_helpful_yes as f64 / faq_helpful_total as f64) * 100.0,
        ))
    } else {
        None
    };

    // Knowledge readiness
    let kb_row = kb_count_rows.first();
    let total_kb_sources = kb_row.map(|r| row_i64(r, "cnt")).unwrap_or(0);
    let synced_kb_sources = kb_row.map(|r| row_i64(r, "synced_cnt")).unwrap_or(0);
    let kb_chunks = kb_row.map(|r| row_i64(r, "chunks")).unwrap_or(0);
    let kb_synced_pct = if total_kb_sources > 0 {
        Some(round1(
            (synced_kb_sources as f64 / total_kb_sources as f64) * 100.0,
        ))
    } else {
        None
    };
    let chunk_row = chunk_embed_rows.first();
    let total_chunks = chunk_row
        .map(|r| row_i64(r, "total_chunks"))
        .unwrap_or(0);
    let embedded_chunks = chunk_row
        .map(|r| row_i64(r, "embedded_chunks"))
        .unwrap_or(0);
    let embedding_pct = if total_chunks > 0 {
        Some(round1(
            (embedded_chunks as f64 / total_chunks as f64) * 100.0,
        ))
    } else {
        None
    };

    // QA stats
    let qa_row = qa_stats_rows.first();
    let eval_count = qa_row.map(|r| row_i64(r, "eval_count")).unwrap_or(0);
    let evaluated_convs = qa_row
        .map(|r| row_i64(r, "evaluated_convs"))
        .unwrap_or(0);
    let avg_accuracy = if eval_count > 0 {
        qa_row.and_then(|r| opt_f64(r, "avg_accuracy"))
    } else {
        None
    };
    let avg_tone = if eval_count > 0 {
        qa_row.and_then(|r| opt_f64(r, "avg_tone"))
    } else {
        None
    };
    let compliance_samples = qa_row
        .map(|r| row_i64(r, "compliance_samples"))
        .unwrap_or(0);
    let avg_compliance = if compliance_samples > 0 {
        qa_row.and_then(|r| opt_f64(r, "avg_compliance"))
    } else {
        None
    };
    let resolved_eval_count = qa_row
        .map(|r| row_i64(r, "resolved_eval_count"))
        .unwrap_or(0);
    let qa_resolved_rate_pct = if eval_count > 0 {
        Some(round1(
            (resolved_eval_count as f64 / eval_count as f64) * 100.0,
        ))
    } else {
        None
    };
    let gap_count = qa_row.map(|r| row_i64(r, "gap_count")).unwrap_or(0);

    // ---- AI center routes & usage ----
    let mut route_rows: Vec<(Option<Uuid>, String, bool, Option<String>, Option<String>, bool)> =
        Vec::new();
    for row in &ai_routes_rows {
        let site = row
            .try_get::<Option<Uuid>, _>("site_id")
            .ok()
            .flatten();
        let scene = row_string(row, "scene");
        let primary_provider_id = row
            .try_get::<Option<Uuid>, _>("primary_provider_id")
            .ok()
            .flatten();
        let primary_model = opt_string(row, "primary_model");
        let enabled = row_bool(row, "enabled");
        let provider_name = opt_string(row, "provider_name").filter(|s| !s.is_empty());
        let configured = primary_provider_id.is_some()
            && primary_model.as_ref().map(|s| !s.is_empty()).unwrap_or(false)
            && enabled;
        let model = primary_model.filter(|s| !s.is_empty());
        route_rows.push((site, scene, configured, provider_name, model, enabled));
    }
    route_rows.sort_by_key(|r| if r.0.is_none() { 0 } else { 1 });
    let mut route_map: HashMap<String, RouteEntry> = HashMap::new();
    for (_, scene, configured, provider_name, model, enabled) in route_rows {
        let _ = enabled;
        route_map.insert(
            scene,
            RouteEntry {
                configured,
                provider_name,
                model,
            },
        );
    }

    let mut usage_map: HashMap<String, UsageEntry> = HashMap::new();
    let mut ai_total_calls = 0.0f64;
    let mut ai_total_tokens = 0.0f64;
    let mut ai_error_calls = 0.0f64;
    let mut ai_fallback_calls = 0.0f64;
    let mut ai_weighted_latency_sum = 0.0f64;
    for row in &ai_usage_rows {
        let scene = row_string(row, "scene");
        let calls = row_i64(row, "calls") as f64;
        let tokens = row_i64(row, "tokens") as f64;
        let lat = row_i64(row, "avg_latency_ms") as f64;
        let errs = row_i64(row, "error_calls") as f64;
        let fb = row_i64(row, "fallback_calls") as f64;
        ai_total_calls += calls;
        ai_total_tokens += tokens;
        ai_error_calls += errs;
        ai_fallback_calls += fb;
        ai_weighted_latency_sum += lat * calls;
        usage_map.insert(
            scene,
            UsageEntry {
                calls,
                tokens,
                avg_latency_ms: lat,
                error_calls: errs,
                fallback_calls: fb,
            },
        );
    }
    let ai_avg_latency_ms = if ai_total_calls > 0.0 {
        Some(js_math_round(ai_weighted_latency_sum / ai_total_calls))
    } else {
        None
    };
    let ai_success_rate_pct = if ai_total_calls > 0.0 {
        Some(round1(
            ((ai_total_calls - ai_error_calls) / ai_total_calls) * 100.0,
        ))
    } else {
        None
    };

    // ---- health pillars ----
    let resolution_score = ai_rate_pct.map(clamp_score);
    let quality_score = if eval_count > 0 {
        weighted_composite(&[
            (0.45, avg_accuracy),
            (0.25, avg_tone),
            (0.30, avg_compliance),
        ])
    } else if let Some(conf) = avg_conf_pct {
        Some(clamp_score(conf))
    } else {
        None
    };
    let quality_source_label = if eval_count > 0 {
        let acc = avg_accuracy
            .map(js_num_str)
            .unwrap_or_else(|| "--".to_string());
        let tone = avg_tone
            .map(js_num_str)
            .unwrap_or_else(|| "--".to_string());
        let comp = avg_compliance
            .map(js_num_str)
            .unwrap_or_else(|| "--".to_string());
        format!("AI 质检（准确 {acc} · 语气 {tone} · 合规 {comp}）")
    } else if let Some(conf) = avg_conf_pct {
        format!(
            "尚未执行 AI 质检，暂以平均置信度 {}% 代理",
            js_num_str(conf)
        )
    } else {
        "暂无质检与置信度样本".to_string()
    };

    let knowledge_score = weighted_composite(&[
        (0.6, keyword_coverage_pct),
        (0.25, kb_synced_pct),
        (0.15, embedding_pct),
    ]);
    let low_handoff_score = handoff_rate_pct.map(|r| clamp_score(100.0 - r));
    let responsiveness_score = if ai_total_calls > 0.0
        && ai_success_rate_pct.is_some()
        && ai_avg_latency_ms.is_some()
    {
        weighted_composite(&[
            (0.5, low_handoff_score),
            (0.3, ai_success_rate_pct),
            (0.2, Some(latency_to_score(ai_avg_latency_ms.unwrap()))),
        ])
    } else {
        low_handoff_score
    };
    let composite_score = weighted_composite(&[
        (0.35, resolution_score),
        (0.30, quality_score),
        (0.20, knowledge_score),
        (0.15, responsiveness_score),
    ]);
    let composite_grade = composite_score.map(grade_of);

    let resolution_detail = if total_convs > 0 {
        format!(
            "AI 独立承接 {}/{} 条会话（{}%）",
            ai_handled,
            total_convs,
            js_num_str(ai_rate_pct.unwrap_or(0.0))
        )
    } else {
        "暂无会话样本".to_string()
    };
    let knowledge_detail = format!(
        "核心词 FAQ 覆盖 {}/{}（{}%）· 知识源就绪 {}/{} · 向量化 {}/{}",
        keyword_covered,
        keyword_total,
        keyword_coverage_pct
            .map(js_num_str)
            .unwrap_or_else(|| "--".to_string()),
        synced_kb_sources,
        total_kb_sources,
        embedded_chunks,
        total_chunks
    );
    let pillars: Vec<Pillar> = vec![
        Pillar {
            key: "resolution",
            label: "AI 解决力",
            score: resolution_score,
            color: "#0F62FE",
            detail: resolution_detail,
        },
        Pillar {
            key: "quality",
            label: "质检合规力",
            score: quality_score,
            color: "#F97316",
            detail: quality_source_label.clone(),
        },
        Pillar {
            key: "knowledge",
            label: "知识覆盖力",
            score: knowledge_score,
            color: "#0E9F6E",
            detail: knowledge_detail,
        },
    ];
    let mut scored_pillars: Vec<&Pillar> = pillars
        .iter()
        .filter(|p| p.score.is_some())
        .collect();
    scored_pillars.sort_by(|a, b| {
        a.score
            .unwrap()
            .partial_cmp(&b.score.unwrap())
            .unwrap_or(Ordering::Equal)
    });
    let weakest_pillar: Option<&Pillar> = scored_pillars.first().copied();
    let strongest_pillar: Option<&Pillar> = scored_pillars.last().copied();

    let mut health_headline = "等待接入真实会话与知识数据".to_string();
    let mut health_description =
        "当前尚无足够业务样本。完成站点接入、知识导入或对话交互后，系统将自动实时计算综合服务指数。"
            .to_string();
    let valid_leads_total = lead_funnel_rows
        .first()
        .map(|r| row_i64(r, "valid_total"))
        .unwrap_or(0);
    if let (Some(comp), Some(strongest), Some(weakest)) = (
        composite_score,
        strongest_pillar,
        weakest_pillar,
    ) {
        let status_text = if comp >= 85.0 {
            "智能客服运行稳健"
        } else if comp >= 70.0 {
            "整体服务表现良好"
        } else {
            "存在关键提效空间"
        };
        health_headline = if pending_handoff > 0 {
            format!(
                "{status_text}，当前有 {pending_handoff} 条会话待人工接管"
            )
        } else {
            format!(
                "{status_text}，「{}」为当前主要提升点",
                weakest.label
            )
        };
        let vec_note = if total_chunks > 0 && embedded_chunks == 0 {
            "（知识切片尚未向量化）"
        } else {
            ""
        };
        health_description = format!(
            "「{}」表现最佳（{} 分），「{}」得分 {} 分{}。累计处理 {} 条会话、沉淀 {} 条有效留资与 {} 篇 FAQ 文档。",
            strongest.label,
            js_num_str(strongest.score.unwrap()),
            weakest.label,
            js_num_str(weakest.score.unwrap()),
            vec_note,
            total_convs,
            valid_leads_total,
            active_faqs.len()
        );
    }

    // ---- sites ----
    let mut site_infos: Vec<SiteInfo> = Vec::new();
    for row in &site_rows {
        let theme_json = opt_json(row, "theme_json");
        let theme_ref = theme_json.as_ref();
        let id = row_uuid_string(row, "id");
        let name = row_string(row, "name");
        let short_name = match obj_get(theme_ref, "shortName") {
            Some(v) if js_truthy(Some(v)) => js_string(Some(v)),
            _ => js_slice(&name, 4),
        };
        let is_demo = row_bool(row, "is_demo")
            || obj_get(theme_ref, "isDemo")
                .map(|v| js_truthy(Some(v)))
                .unwrap_or(false);
        let site_key = row_string(row, "site_key");
        let domain = opt_text_array(row, "allowed_domains")
            .and_then(|arr| arr.into_iter().next())
            .filter(|d| !d.is_empty())
            .unwrap_or_default();
        let theme_color = js_or_field(obj_get(theme_ref, "themeColor"), "#0F62FE");
        let status = row_string(row, "status");
        let chat_mode = opt_string(row, "chat_mode")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "hybrid".to_string());
        let conv_count = row_i64(row, "conv_count");
        let ai_count = row_i64(row, "ai_count");
        let ai_rate = if conv_count > 0 {
            Some(round1((ai_count as f64 / conv_count as f64) * 100.0))
        } else {
            None
        };
        let site_conf_samples = row_i64(row, "conf_samples");
        let site_conf = if site_conf_samples > 0 {
            opt_f64(row, "avg_conf_pct")
        } else {
            None
        };
        let site_qa_count = row_i64(row, "qa_eval_count");
        let site_qa = if site_qa_count > 0 {
            opt_f64(row, "qa_accuracy")
        } else {
            None
        };
        let site_leads = row_i64(row, "leads_count");
        let site_converted_convs = row_i64(row, "converted_conv_count");
        let site_unconverted_convs = row_i64(row, "unconverted_conv_count");
        let site_engaged_done = site_converted_convs + site_unconverted_convs;
        let site_conv_conversion_pct = if site_engaged_done > 0 {
            Some(round1(
                (site_converted_convs as f64 / site_engaged_done as f64) * 100.0,
            ))
        } else {
            None
        };
        let site_kb_count = row_i64(row, "kb_count");
        let site_kb_synced = row_i64(row, "kb_synced_count");
        let site_kb_sync_pct = if site_kb_count > 0 {
            Some(round1(
                (site_kb_synced as f64 / site_kb_count as f64) * 100.0,
            ))
        } else {
            None
        };
        let site_health = weighted_composite(&[
            (0.45, ai_rate),
            (0.35, site_qa.or(site_conf)),
            (0.2, site_kb_sync_pct),
        ]);
        let value = json!({
            "id": id,
            "name": name,
            "shortName": short_name,
            "isDemo": is_demo,
            "siteKey": site_key,
            "domain": domain,
            "themeColor": theme_color,
            "status": status,
            "chatMode": chat_mode,
            "todayCount": row_i64(row, "today_count"),
            "liveConversations": conv_count,
            "pendingCount": row_i64(row, "pending_count"),
            "aiRate": num_value(ai_rate.unwrap_or(0.0)),
            "hasConversations": conv_count > 0,
            "avgConfidencePct": opt_num_value(site_conf),
            "qaAccuracy": opt_num_value(site_qa),
            "leadsCount": site_leads,
            "convertedConvCount": site_converted_convs,
            "unconvertedCount": site_unconverted_convs,
            "convConversionRatePct": opt_num_value(site_conv_conversion_pct),
            "faqCount": row_i64(row, "faq_count"),
            "knowledgeCount": site_kb_count,
            "healthScore": opt_num_value(site_health),
        });
        site_infos.push(SiteInfo {
            id,
            name,
            chat_mode,
            value,
        });
    }

    let visible_sites: Vec<&SiteInfo> = match &site_id {
        Some(sid) => site_infos.iter().filter(|s| &s.id == sid).collect(),
        None => site_infos.iter().collect(),
    };
    let active_site: Option<&SiteInfo> = match &site_id {
        Some(sid) => site_infos.iter().find(|s| &s.id == sid),
        None => None,
    };

    // ---- trends ----
    let mut trend_labels: Vec<Value> = Vec::new();
    let mut trend_ai_solved: Vec<Value> = Vec::new();
    let mut trend_human_handoff: Vec<Value> = Vec::new();
    let mut trend_leads_captured: Vec<Value> = Vec::new();
    let mut trend_unconverted_chats: Vec<Value> = Vec::new();
    let mut trend_unconverted_mkt: Vec<Value> = Vec::new();
    let mut trend_unconverted_all: Vec<Value> = Vec::new();
    for row in &trend_rows {
        trend_labels.push(json!(row_string(row, "label")));
        trend_ai_solved.push(json!(row_i64(row, "ai_solved")));
        trend_human_handoff.push(json!(row_i64(row, "human_handoff")));
        trend_leads_captured.push(json!(row_i64(row, "leads_captured")));
        let mkt = row_i64(row, "unconverted_mkt");
        let all = row_i64(row, "unconverted_all");
        trend_unconverted_chats
            .push(json!(if site_id.is_some() { all } else { mkt }));
        trend_unconverted_mkt.push(json!(mkt));
        trend_unconverted_all.push(json!(all));
    }
    let trends = json!({
        "range": norm_range,
        "labels": trend_labels,
        "aiSolved": trend_ai_solved,
        "humanHandoff": trend_human_handoff,
        "leadsCaptured": trend_leads_captured,
        "unconvertedChats": trend_unconverted_chats,
        "unconvertedChatsMarketing": trend_unconverted_mkt,
        "unconvertedChatsAll": trend_unconverted_all,
    });

    // ---- unconverted samples ----
    let mut formatted_samples: Vec<SampleInfo> = Vec::new();
    for row in &unconverted_samples_rows {
        let theme_json = opt_json(row, "site_theme_json");
        let theme_ref = theme_json.as_ref();
        let rk = opt_string(row, "reason_key")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "no_invite".to_string());
        let meta = reason_meta(&rk);
        let site_name = opt_string(row, "site_name").unwrap_or_default();
        let short_name = match obj_get(theme_ref, "shortName") {
            Some(v) if js_truthy(Some(v)) => js_string(Some(v)),
            _ => js_slice(&site_name, 6),
        };
        let chat_mode = opt_string(row, "chat_mode")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "hybrid".to_string());
        let visitor_name = opt_string(row, "visitor_name")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "匿名访客".to_string());
        let entry_channel = opt_string(row, "entry_channel")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "widget_embedded".to_string());
        let lead_card_first_turn: Value = match opt_i64(row, "lead_card_first_turn") {
            Some(v) => json!(v),
            None => Value::Null,
        };
        let updated_at = ts_value(row, "updated_at");
        let value = json!({
            "id": row_uuid_string(row, "id"),
            "siteId": row_uuid_string(row, "site_id"),
            "siteName": site_name,
            "siteShortName": short_name,
            "siteColor": js_or_field(obj_get(theme_ref, "themeColor"), "#0F62FE"),
            "chatMode": chat_mode,
            "visitorName": visitor_name,
            "visitorTurnCount": opt_i64(row, "visitor_turn_count").unwrap_or(1),
            "leadCardShownCount": opt_i64(row, "lead_card_shown_count").unwrap_or(0),
            "leadCardFirstTurn": lead_card_first_turn,
            "reasonKey": meta.key,
            "reasonLabel": meta.short_label,
            "entryChannel": entry_channel,
            "lastVisitorMessage": opt_string(row, "last_visitor_message").unwrap_or_default(),
            "summary": opt_string(row, "summary").unwrap_or_default(),
            "updatedAt": updated_at,
        });
        formatted_samples.push(SampleInfo {
            chat_mode,
            value,
        });
    }

    // ---- unconverted scope rows ----
    let mut scope_map: HashMap<String, ScopeRow> = HashMap::new();
    for row in &unconverted_agg_rows {
        scope_map.insert(
            row_string(row, "scope"),
            ScopeRow {
                curr_total: row_i64(row, "curr_total"),
                curr_converted: row_i64(row, "curr_converted"),
                curr_unconverted: row_i64(row, "curr_unconverted"),
                curr_shallow: row_i64(row, "curr_shallow"),
                curr_active: row_i64(row, "curr_active"),
                prev_converted: row_i64(row, "prev_converted"),
                prev_unconverted: row_i64(row, "prev_unconverted"),
                card_shown_completed: row_i64(row, "card_shown_completed"),
                card_ignored_total: row_i64(row, "card_ignored_total"),
                avg_turns_unconverted: opt_f64(row, "avg_turns_unconverted"),
                reason_objection: row_i64(row, "reason_objection"),
                reason_gap_handoff: row_i64(row, "reason_gap_handoff"),
                reason_card_ignored: row_i64(row, "reason_card_ignored"),
                reason_no_invite: row_i64(row, "reason_no_invite"),
                turn1_hi: row_i64(row, "turn1_hi"),
                turn2: row_i64(row, "turn2"),
                turn3_4: row_i64(row, "turn3_4"),
                turn5_plus: row_i64(row, "turn5_plus"),
                emb_converted: row_i64(row, "emb_converted"),
                emb_unconverted: row_i64(row, "emb_unconverted"),
                std_converted: row_i64(row, "std_converted"),
                std_unconverted: row_i64(row, "std_unconverted"),
            },
        );
    }
    let empty_scope = ScopeRow::default();
    let build_unconverted_scope_view = |scope_key: &str| -> Value {
        let row = scope_map.get(scope_key).unwrap_or(&empty_scope);
        let total_conversations = row.curr_total;
        let converted_count = row.curr_converted;
        let unconverted_count = row.curr_unconverted;
        let shallow_bounce_count = row.curr_shallow;
        let active_in_progress_count = row.curr_active;
        let engaged_completed_total = converted_count + unconverted_count;
        let completed_all_total = engaged_completed_total + shallow_bounce_count;

        let unconverted_rate_pct = if engaged_completed_total > 0 {
            Some(round1(
                (unconverted_count as f64 / engaged_completed_total as f64) * 100.0,
            ))
        } else {
            None
        };
        let conversion_rate_pct = if engaged_completed_total > 0 {
            Some(round1(
                (converted_count as f64 / engaged_completed_total as f64) * 100.0,
            ))
        } else {
            None
        };

        let prev_converted = row.prev_converted;
        let prev_unconverted = row.prev_unconverted;
        let prev_engaged_total = prev_converted + prev_unconverted;
        let prev_unconverted_rate_pct = if prev_engaged_total > 0 {
            Some(round1(
                (prev_unconverted as f64 / prev_engaged_total as f64) * 100.0,
            ))
        } else {
            None
        };
        let rate_delta_pct = match (unconverted_rate_pct, prev_unconverted_rate_pct) {
            (Some(a), Some(b)) => Some(round1(a - b)),
            _ => None,
        };

        let card_shown_completed_total = row.card_shown_completed;
        let card_ignored_total = row.card_ignored_total;
        let card_drop_rate_pct = if card_shown_completed_total > 0 {
            Some(round1(
                (card_ignored_total as f64 / card_shown_completed_total as f64) * 100.0,
            ))
        } else {
            None
        };
        let shallow_bounce_rate_pct = if completed_all_total > 0 {
            Some(round1(
                (shallow_bounce_count as f64 / completed_all_total as f64) * 100.0,
            ))
        } else {
            None
        };
        let avg_turns_unconverted = if unconverted_count > 0 {
            row.avg_turns_unconverted
        } else {
            None
        };

        let mut raw_reasons: Vec<(&'static str, i64)> = vec![
            ("card_ignored", row.reason_card_ignored),
            ("no_invite", row.reason_no_invite),
            ("objection", row.reason_objection),
            ("gap_or_handoff", row.reason_gap_handoff),
        ];
        raw_reasons.sort_by(|a, b| b.1.cmp(&a.1));

        let reasons: Vec<Value> = raw_reasons
            .iter()
            .map(|(key, count)| {
                let meta = reason_meta(key);
                json!({
                    "key": meta.key,
                    "label": meta.label,
                    "shortLabel": meta.short_label,
                    "color": meta.color,
                    "count": count,
                    "sharePct": num_value(if unconverted_count > 0 {
                        round1((*count as f64 / unconverted_count as f64) * 100.0)
                    } else {
                        0.0
                    }),
                    "prescription": meta.prescription,
                    "actionLabel": meta.action_label,
                    "actionTarget": meta.action_target,
                })
            })
            .collect();

        let emb_conv = row.emb_converted;
        let emb_unconv = row.emb_unconverted;
        let emb_tot = emb_conv + emb_unconv;
        let std_conv = row.std_converted;
        let std_unconv = row.std_unconverted;
        let std_tot = std_conv + std_unconv;

        let samples: Vec<Value> = if scope_key == "marketing" {
            formatted_samples
                .iter()
                .filter(|s| s.chat_mode != "service")
                .take(5)
                .map(|s| s.value.clone())
                .collect()
        } else {
            formatted_samples
                .iter()
                .take(5)
                .map(|s| s.value.clone())
                .collect()
        };

        json!({
            "totalConversations": total_conversations,
            "convertedCount": converted_count,
            "unconvertedCount": unconverted_count,
            "shallowBounceCount": shallow_bounce_count,
            "activeInProgressCount": active_in_progress_count,
            "engagedCompletedTotal": engaged_completed_total,
            "unconvertedRatePct": opt_num_value(unconverted_rate_pct),
            "conversionRatePct": opt_num_value(conversion_rate_pct),
            "prevUnconvertedRatePct": opt_num_value(prev_unconverted_rate_pct),
            "rateDeltaPct": opt_num_value(rate_delta_pct),
            "cardShownCompletedTotal": card_shown_completed_total,
            "cardIgnoredTotal": card_ignored_total,
            "cardDropRatePct": opt_num_value(card_drop_rate_pct),
            "shallowBounceRatePct": opt_num_value(shallow_bounce_rate_pct),
            "avgTurnsUnconverted": opt_num_value(avg_turns_unconverted),
            "turnDepth": {
                "turn1HighIntent": row.turn1_hi,
                "turn2": row.turn2,
                "turn3To4": row.turn3_4,
                "turn5Plus": row.turn5_plus,
            },
            "entryComparison": [
                {
                    "group": "embedded",
                    "label": "页内悬浮窗",
                    "engagedTotal": emb_tot,
                    "unconvertedCount": emb_unconv,
                    "convertedCount": emb_conv,
                    "unconvertedRatePct": opt_num_value(if emb_tot > 0 {
                        Some(round1((emb_unconv as f64 / emb_tot as f64) * 100.0))
                    } else {
                        None
                    }),
                },
                {
                    "group": "standalone",
                    "label": "独立对话页 / 门户",
                    "engagedTotal": std_tot,
                    "unconvertedCount": std_unconv,
                    "convertedCount": std_conv,
                    "unconvertedRatePct": opt_num_value(if std_tot > 0 {
                        Some(round1((std_unconv as f64 / std_tot as f64) * 100.0))
                    } else {
                        None
                    }),
                },
            ],
            "reasons": reasons,
            "recentSamples": samples,
        })
    };

    let mkt_unconverted_view = build_unconverted_scope_view("marketing");
    let all_unconverted_view = build_unconverted_scope_view("all");
    let default_unconverted_scope = if active_site
        .map(|s| s.chat_mode == "service")
        .unwrap_or(false)
    {
        "all"
    } else {
        "marketing"
    };

    // ---- scene routes ----
    let mut scene_routes: Vec<Value> = Vec::new();
    let mut configured_routes = 0i64;
    for (scene, label, group) in SCENE_CATALOG {
        let route = route_map.get(*scene);
        let usage = usage_map.get(*scene);
        let configured = route.map(|r| r.configured).unwrap_or(false);
        if configured {
            configured_routes += 1;
        }
        let provider_name = route.and_then(|r| r.provider_name.clone());
        let model = route.and_then(|r| r.model.clone());
        let calls = usage.map(|u| u.calls).unwrap_or(0.0);
        let tokens = usage.map(|u| u.tokens).unwrap_or(0.0);
        let avg_latency_ms = usage.map(|u| u.avg_latency_ms).unwrap_or(0.0);
        let error_calls = usage.map(|u| u.error_calls).unwrap_or(0.0);
        let fallback_calls = usage.map(|u| u.fallback_calls).unwrap_or(0.0);
        scene_routes.push(json!({
            "scene": scene,
            "label": label,
            "group": group,
            "configured": configured,
            "providerName": provider_name,
            "model": model,
            "calls": num_value(calls),
            "tokens": num_value(tokens),
            "avgLatencyMs": num_value(avg_latency_ms),
            "errorCalls": num_value(error_calls),
            "fallbackCalls": num_value(fallback_calls),
        }));
    }

    // provider summary
    let provider_total = ai_providers_rows.len() as i64;
    let mut provider_enabled = 0i64;
    let mut provider_healthy = 0i64;
    let mut provider_error = 0i64;
    let mut provider_untested = 0i64;
    for row in &ai_providers_rows {
        let enabled = row_bool(row, "enabled");
        let health = row_string(row, "health_status");
        if enabled {
            provider_enabled += 1;
            match health.as_str() {
                "healthy" => provider_healthy += 1,
                "error" => provider_error += 1,
                "untested" => provider_untested += 1,
                _ => {}
            }
        }
    }
    let provider_summary = json!({
        "total": provider_total,
        "enabled": provider_enabled,
        "healthy": provider_healthy,
        "error": provider_error,
        "untested": provider_untested,
    });

    // ---- heatmap ----
    let mut day_order: Vec<String> = Vec::new();
    let mut heatmap_matrix: Vec<(String, Vec<Value>)> = Vec::new();
    let mut heatmap_max = 0i64;
    for row in &heatmap_rows {
        let day_label = row_string(row, "day_label");
        let slot_idx = row_i64(row, "slot_idx");
        let msg_cnt = row_i64(row, "msg_cnt");
        let conv_cnt = row_i64(row, "conv_cnt");
        let total = msg_cnt + conv_cnt;
        if total > heatmap_max {
            heatmap_max = total;
        }
        let slot = if slot_idx >= 0 && (slot_idx as usize) < SLOT_LABELS.len() {
            SLOT_LABELS[slot_idx as usize]
        } else {
            ""
        };
        let cell = json!({
            "slot": slot,
            "messages": msg_cnt,
            "conversations": conv_cnt,
            "total": total,
        });
        if let Some(entry) = heatmap_matrix.iter_mut().find(|(d, _)| d == &day_label) {
            entry.1.push(cell);
        } else {
            day_order.push(day_label.clone());
            heatmap_matrix.push((day_label, vec![cell]));
        }
    }
    let activity_rows: Vec<Value> = day_order
        .iter()
        .map(|day| {
            let cells = heatmap_matrix
                .iter()
                .find(|(d, _)| d == day)
                .map(|(_, c)| c.clone())
                .unwrap_or_default();
            json!({
                "dayLabel": day,
                "cells": cells,
            })
        })
        .collect();
    let activity_heatmap = json!({
        "slotLabels": SLOT_LABELS,
        "maxValue": heatmap_max,
        "rows": activity_rows,
    });

    // ---- global stats used in summary / metrics ----
    let extra_row = extra_stats_rows.first();
    let extra_i64 = |col: &str| -> i64 { extra_row.map(|r| row_i64(r, col)).unwrap_or(0) };
    let total_visitors = extra_i64("total_visitors_cnt");
    let total_messages = msg_stats_rows
        .first()
        .map(|r| row_i64(r, "total_messages"))
        .unwrap_or(0);
    let intent_total: i64 = qa_intents_rows
        .iter()
        .map(|r| row_i64(r, "cnt"))
        .sum();
    let tokens_in_range = extra_i64("tokens_range");

    let leads_total = lead_funnel_rows
        .first()
        .map(|r| row_i64(r, "total"))
        .unwrap_or(0);
    let invalid_leads_count = lead_funnel_rows
        .first()
        .map(|r| row_i64(r, "status_invalid"))
        .unwrap_or(0);
    let contracted_or_beyond = {
        let get = |col: &str| -> i64 {
            lead_funnel_rows
                .first()
                .map(|r| row_i64(r, col))
                .unwrap_or(0)
        };
        get("status_contacted") + get("status_qualified") + get("status_closed")
    };
    let qualified_or_won = {
        let get = |col: &str| -> i64 {
            lead_funnel_rows
                .first()
                .map(|r| row_i64(r, col))
                .unwrap_or(0)
        };
        get("status_qualified") + get("status_closed")
    };
    let closed_won = lead_funnel_rows
        .first()
        .map(|r| row_i64(r, "status_closed"))
        .unwrap_or(0);
    let cleaned_leads_count = lead_funnel_rows
        .first()
        .map(|r| row_i64(r, "clean_cleaned"))
        .unwrap_or(0);
    let avg_lead_score = if valid_leads_total > 0 {
        lead_funnel_rows.first().and_then(|r| opt_f64(r, "avg_lead_score"))
    } else {
        None
    };
    let cleaned_avg_lead_score = if cleaned_leads_count > 0 {
        lead_funnel_rows
            .first()
            .and_then(|r| opt_f64(r, "cleaned_avg_score"))
    } else {
        None
    };

    let waffle_metric_type = if keyword_total > 0 {
        "keyword_faq"
    } else if total_chunks > 0 {
        "chunk_embedding"
    } else {
        "none"
    };
    let waffle_readiness_pct = if waffle_metric_type == "keyword_faq" {
        keyword_coverage_pct.unwrap_or(0.0)
    } else if waffle_metric_type == "chunk_embedding" {
        embedding_pct.unwrap_or(0.0)
    } else {
        0.0
    };

    // ---- output JSON ----
    let total_convs_value = total_convs;
    let ai_rate_text = ai_rate_pct
        .map(|v| format!("{}%", js_num_str(v)))
        .unwrap_or_else(|| "--".to_string());
    let handoff_rate_text = handoff_rate_pct
        .map(|v| format!("{}%", js_num_str(v)))
        .unwrap_or_else(|| "--".to_string());
    let avg_conf_text = avg_conf_pct
        .map(|v| format!("{}%", js_num_str(v)))
        .unwrap_or_else(|| "--".to_string());

    let ai_resolution_note = if eval_count > 0 {
        format!(
            "AI 质检准确均分 {} · 已评 {}/{} 会话",
            avg_accuracy
                .map(js_num_str)
                .unwrap_or_else(|| "--".to_string()),
            evaluated_convs,
            total_convs
        )
    } else {
        "尚未执行 AI 自动质检".to_string()
    };
    let today_sessions_note = match active_site {
        Some(site) => format!("当前聚焦：{}（东八区日历）", site.name),
        None => format!(
            "覆盖 {} 个在线站点 · 东八区实时统计",
            site_infos.len()
        ),
    };
    let avg_first_response_note = format!(
        "平均置信度 {} · {} Token {}",
        avg_conf_text,
        range_label,
        format_en_us(tokens_in_range)
    );
    let avg_first_response_delta = if latency_calls > 0 {
        format!("{range_label} {latency_calls} 次")
    } else {
        "待调用".to_string()
    };
    let handoff_delta = if pending_handoff > 0 {
        format!("{pending_handoff} 待接管")
    } else {
        "无排队".to_string()
    };
    let handoff_note = if pending_handoff > 0 {
        format!("{pending_handoff} 条排队待接管 · 累计人工介入 {human_handoff_total} 条")
    } else if human_handoff_total > 0 {
        format!("当前无排队 · 累计人工介入 {human_handoff_total} 条")
    } else {
        "当前无排队会话".to_string()
    };

    let capture_channels: Vec<Value> = lead_channel_rows
        .iter()
        .map(|row| {
            let channel = row_string(row, "channel");
            json!({
                "channel": channel,
                "label": channel_label(&channel),
                "count": row_i64(row, "cnt"),
            })
        })
        .collect();

    let kb_sources_by_type: Vec<Value> = kb_types_rows
        .iter()
        .map(|row| {
            let t = row_string(row, "type");
            json!({
                "type": t,
                "label": kb_type_label(&t),
                "count": row_i64(row, "cnt"),
                "chunks": row_i64(row, "chunks"),
            })
        })
        .collect();

    let intents_ranking: Vec<Value> = qa_intents_rows
        .iter()
        .map(|row| {
            let count = row_i64(row, "cnt");
            json!({
                "intent": row_string(row, "intent"),
                "count": count,
                "sharePct": num_value(if intent_total > 0 {
                    round1((count as f64 / intent_total as f64) * 100.0)
                } else {
                    0.0
                }),
            })
        })
        .collect();

    let gaps_ranking: Vec<Value> = qa_gaps_rows
        .iter()
        .map(|row| {
            let suggested = opt_string(row, "suggested_question")
                .filter(|s| !s.is_empty());
            json!({
                "topic": row_string(row, "topic"),
                "occurrences": row_i64(row, "occurrences"),
                "suggestedQuestion": suggested,
            })
        })
        .collect();

    let active_releases: Vec<Value> = releases_rows
        .iter()
        .map(|row| {
            let deployed_by = opt_string(row, "deployed_by_label")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "system".to_string());
            json!({
                "target": row_string(row, "target"),
                "releaseNo": row_string(row, "release_no"),
                "themeKey": opt_string(row, "theme_key")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "default".to_string()),
                "note": opt_string(row, "note").unwrap_or_default(),
                "deployedBy": deployed_by,
                "createdAt": ts_value(row, "created_at"),
            })
        })
        .collect();

    let recent_audits: Vec<Value> = audits_rows
        .iter()
        .map(|row| {
            let actor_label = opt_string(row, "actor_label")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "system".to_string());
            json!({
                "id": row_uuid_string(row, "id"),
                "actorType": row_string(row, "actor_type"),
                "actorLabel": actor_label,
                "action": row_string(row, "action"),
                "resourceType": row_string(row, "resource_type"),
                "summary": opt_string(row, "summary").unwrap_or_default(),
                "createdAt": ts_value(row, "created_at"),
            })
        })
        .collect();

    let recent_jobs: Vec<Value> = jobs_rows
        .iter()
        .map(|row| {
            json!({
                "id": row_uuid_string(row, "id"),
                "type": row_string(row, "type"),
                "status": row_string(row, "status"),
                "progressPct": row_i64(row, "progress_pct"),
                "totalItems": row_i64(row, "total_items"),
                "processedItems": row_i64(row, "processed_items"),
                "createdAt": ts_value(row, "created_at"),
            })
        })
        .collect();

    let rings: Vec<Value> = pillars
        .iter()
        .map(|p| {
            json!({
                "key": p.key,
                "label": p.label,
                "score": opt_num_value(p.score),
                "color": p.color,
                "detail": p.detail,
            })
        })
        .collect();

    let marketing_sites_count = visible_sites
        .iter()
        .filter(|s| s.chat_mode != "service")
        .count();
    let service_sites_count = visible_sites
        .iter()
        .filter(|s| s.chat_mode == "service")
        .count();

    let visible_site_values: Vec<Value> =
        visible_sites.iter().map(|s| s.value.clone()).collect();
    let unconverted_chats = if default_unconverted_scope == "all" {
        all_unconverted_view
            .get("unconvertedCount")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    } else {
        mkt_unconverted_view
            .get("unconvertedCount")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    };

    let avg_messages_per_conv = if total_convs > 0 {
        round1(total_messages as f64 / total_convs as f64)
    } else {
        0.0
    };

    let output = json!({
        "activeSiteId": site_id,
        "activeSiteName": active_site.and_then(|s| if s.name.is_empty() { None } else { Some(s.name.clone()) }),
        "metrics": {
            "aiResolutionRate": {
                "value": ai_rate_text,
                "delta": format!("共 {ai_handled} 条"),
                "tone": if ai_rate_pct.is_none() || ai_rate_pct.unwrap() >= 70.0 { "green" } else { "amber" },
                "note": ai_resolution_note,
            },
            "todaySessions": {
                "value": format_en_us(today_total),
                "delta": format!("累计 {total_convs_value}"),
                "tone": "blue",
                "note": today_sessions_note,
            },
            "avgFirstResponse": {
                "value": avg_resp_label,
                "delta": avg_first_response_delta,
                "tone": if latency_calls > 0 && avg_latency_ms > 2500 { "amber" } else { "green" },
                "note": avg_first_response_note,
            },
            "handoffRate": {
                "value": handoff_rate_text,
                "delta": handoff_delta,
                "tone": if pending_handoff > 0 { "amber" } else { "green" },
                "note": handoff_note,
            },
        },
        "summaryCounts": {
            "pendingHandoff": pending_handoff,
            "totalSites": site_infos.len(),
            "totalKnowledgeSources": total_kb_sources,
            "totalKnowledgeChunks": kb_chunks,
            "activeProcedures": proc_count_rows.first().map(|r| row_i64(r, "enabled_cnt")).unwrap_or(0),
            "aiProviders": extra_i64("providers_cnt"),
            "totalPrompts": extra_i64("prompts_cnt"),
            "faqDrafts": extra_i64("faq_drafts_cnt"),
            "cliDevices": extra_i64("cli_devices_cnt"),
            "totalUsers": extra_i64("total_users_cnt"),
            "totalLeads": leads_total,
            "newLeads": extra_i64("new_leads_cnt"),
            "unconvertedChats": unconverted_chats,
            "knowledgeGaps": gap_count,
            "tokens7d": extra_i64("tokens_7d"),
            "totalKeywords": extra_i64("total_keywords"),
            "totalFaqs": extra_i64("total_faqs"),
            "publishedFaqs": extra_i64("published_faqs"),
            "pendingFaqReviews": extra_i64("pending_faq_reviews"),
            "pendingPromptProposals": extra_i64("pending_prompt_proposals"),
            "leadInsightsCount": extra_i64("lead_insights_cnt"),
        },
        "moduleFlags": {
            "faqModuleEnabled": faq_platform.module_enabled,
            "faqHideMenuWhenDisabled": faq_platform.hide_menu_when_disabled,
            "faqPublicPortalEnabled": faq_platform.public_portal_enabled,
            "faqGlobalHubEnabled": faq_platform.global_hub_enabled,
            "faqDefaultThemeKey": faq_platform.default_theme_key,
        },
        "healthScore": {
            "score": opt_num_value(composite_score),
            "grade": composite_grade,
            "headline": health_headline,
            "description": health_description,
            "weakestPillarLabel": weakest_pillar.map(|p| p.label),
            "subScores": {
                "resolution": opt_num_value(resolution_score),
                "quality": opt_num_value(quality_score),
                "knowledge": opt_num_value(knowledge_score),
                "responsiveness": opt_num_value(responsiveness_score),
            },
            "rings": rings,
        },
        "conversationBreakdown": {
            "total": total_convs_value,
            "todayTotal": today_total,
            "aiActive": c_ai_active,
            "resolvedAi": c_resolved_ai,
            "pendingHandoff": pending_handoff,
            "humanActive": human_active,
            "resolvedHuman": resolved_human,
            "leadCapturedConvs": lead_captured_convs,
            "avgConfidencePct": opt_num_value(avg_conf_pct),
            "totalMessages": total_messages,
            "avgMessagesPerConv": num_value(avg_messages_per_conv),
            "sentiment": {
                "positive": sentiment_positive,
                "neutral": sentiment_neutral,
                "negative": sentiment_negative,
            },
        },
        "leadFunnel": {
            "totalVisitors": total_visitors,
            "engagedVisitors": engaged_visitors,
            "totalConversations": total_convs_value,
            "leadsCaptured": valid_leads_total,
            "totalLeadsRaw": leads_total,
            "contactedOrBeyond": contracted_or_beyond,
            "qualifiedOrWon": qualified_or_won,
            "closedWon": closed_won,
            "invalidCount": invalid_leads_count,
            "avgLeadScore": opt_num_value(avg_lead_score),
            "cleanedAvgLeadScore": opt_num_value(cleaned_avg_lead_score),
            "intentLevels": {
                "A": lead_funnel_rows.first().map(|r| row_i64(r, "intent_a")).unwrap_or(0),
                "B": lead_funnel_rows.first().map(|r| row_i64(r, "intent_b")).unwrap_or(0),
                "C": lead_funnel_rows.first().map(|r| row_i64(r, "intent_c")).unwrap_or(0),
            },
            "cleanStats": {
                "cleaned": cleaned_leads_count,
                "pending": lead_funnel_rows.first().map(|r| row_i64(r, "clean_pending")).unwrap_or(0),
                "needsReview": lead_funnel_rows.first().map(|r| row_i64(r, "clean_review")).unwrap_or(0),
                "invalid": lead_funnel_rows.first().map(|r| row_i64(r, "clean_invalid")).unwrap_or(0),
            },
            "captureChannels": capture_channels,
        },
        "qaRadar": {
            "totalEvaluations": eval_count,
            "evaluatedConversations": evaluated_convs,
            "benchmark": 80,
            "gapCount": gap_count,
            "dimensions": [
                { "key": "accuracy", "label": "回答准确度", "value": opt_num_value(avg_accuracy.map(clamp_score)) },
                { "key": "tone", "label": "服务语气", "value": opt_num_value(avg_tone.map(clamp_score)) },
                { "key": "compliance", "label": "合规护栏", "value": opt_num_value(avg_compliance.map(clamp_score)) },
                { "key": "resolution", "label": "质检解决率", "value": opt_num_value(qa_resolved_rate_pct.map(clamp_score)) },
                { "key": "confidence", "label": "平均置信度", "value": opt_num_value(avg_conf_pct.map(clamp_score)) },
            ],
        },
        "rankings": {
            "intents": intents_ranking,
            "keywords": keyword_items.iter().take(8).cloned().collect::<Vec<_>>(),
            "knowledgeGaps": gaps_ranking,
        },
        "knowledgeReadiness": {
            "keywordTotal": keyword_total,
            "keywordCovered": keyword_covered,
            "keywordCoveragePct": opt_num_value(keyword_coverage_pct),
            "totalKbSources": total_kb_sources,
            "syncedKbSources": synced_kb_sources,
            "kbSyncedPct": opt_num_value(kb_synced_pct),
            "totalChunks": total_chunks,
            "embeddedChunks": embedded_chunks,
            "embeddingPct": opt_num_value(embedding_pct),
            "waffleMetricType": waffle_metric_type,
            "waffleReadinessPct": num_value(waffle_readiness_pct),
            "sourcesByType": kb_sources_by_type,
            "faqStatus": {
                "published": faq_published,
                "pendingReview": faq_pending_review,
                "draft": faq_draft,
                "archived": faq_archived,
                "totalViews": faq_total_views,
                "helpfulYes": faq_helpful_yes,
                "helpfulNo": faq_helpful_no,
                "helpfulRatePct": opt_num_value(faq_helpful_rate_pct),
            },
        },
        "aiCenter": {
            "providers": provider_summary,
            "procedures": {
                "total": proc_count_rows.first().map(|r| row_i64(r, "total_cnt")).unwrap_or(0),
                "enabled": proc_count_rows.first().map(|r| row_i64(r, "enabled_cnt")).unwrap_or(0),
            },
            "connectors": {
                "total": connectors_rows.first().map(|r| row_i64(r, "total_cnt")).unwrap_or(0),
                "enabled": connectors_rows.first().map(|r| row_i64(r, "enabled_cnt")).unwrap_or(0),
            },
            "configuredRoutes": configured_routes,
            "totalRoutes": scene_routes.len(),
            "usageSummary": {
                "totalCalls": num_value(ai_total_calls),
                "totalTokens": num_value(ai_total_tokens),
                "avgLatencyMs": opt_num_value(ai_avg_latency_ms),
                "successRatePct": opt_num_value(ai_success_rate_pct),
                "fallbackCalls": num_value(ai_fallback_calls),
                "errorCalls": num_value(ai_error_calls),
            },
            "sceneRoutes": scene_routes,
        },
        "activityHeatmap": activity_heatmap,
        "systemPulse": {
            "cliDevicesActive": extra_i64("cli_devices_cnt"),
            "adminUsersTotal": extra_i64("total_users_cnt"),
            "adminUsersActive": extra_i64("active_users_cnt"),
            "activeReleases": active_releases,
            "recentAudits": recent_audits,
            "recentJobs": recent_jobs,
        },
        "trends": trends,
        "unconvertedAnalytics": {
            "range": norm_range,
            "idleThresholdMinutes": 30,
            "defaultScope": default_unconverted_scope,
            "activeSiteChatMode": active_site.map(|s| s.chat_mode.clone()),
            "marketingSitesCount": marketing_sites_count,
            "serviceSitesCount": service_sites_count,
            "marketing": mkt_unconverted_view,
            "all": all_unconverted_view,
        },
        "sites": visible_site_values,
    });

    Ok(Json(output))
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/v1/dashboard/overview", get(get_overview))
}

// keep unused helper referenced (used for parity with JS Map semantics)
#[allow(dead_code)]
fn _keepalive(_m: Map<String, Value>) {}
