//! Admin console core controller ports (task 4.2):
//! audit, jobs, analytics, keywords, users.

use crate::audit::{self, AuditActor};
use crate::auth::{client_ip, require_auth, role_to_scopes};
use crate::tenant::platform_tenant_id;
use crate::crypto::hash_password;
use crate::error::ApiError;
use crate::state::AppState;
use crate::util::{
    iso_utc, js_number, js_number_to_string, js_num_value, js_slice, js_string, js_truthy,
};
use crate::validation::{check_string, parse_object, string_field, type_name, ZodErrors};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, patch, post};
use axum::Json;
use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use serde_json::{json, Map, Value};
use sqlx::postgres::PgRow;
use sqlx::Row;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn flatten_error(errs: ZodErrors) -> ApiError {
    ApiError::Raw {
        status: StatusCode::BAD_REQUEST,
        body: errs.flatten(),
    }
}

fn parse_json_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

fn db_err(err: sqlx::Error) -> ApiError {
    ApiError::Internal(err.to_string())
}

fn parse_uuid_internal(s: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(s).map_err(|_| ApiError::Internal("Internal server error".into()))
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if c != b'-' {
                    return false;
                }
            }
            _ => {
                if !c.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

fn js_number_or(v: Option<&Value>, default: f64) -> f64 {
    let n = js_number(v);
    if n.is_nan() || n == 0.0 {
        default
    } else {
        n
    }
}

fn query_number(q: &HashMap<String, String>, key: &str, default: f64) -> f64 {
    match q.get(key) {
        Some(s) => js_number_or(Some(&Value::String(s.clone())), default),
        None => default,
    }
}

fn clamp_f64(n: f64, min: f64, max: f64) -> f64 {
    n.max(min).min(max)
}

fn clamp_limit_i64(n: f64, min: f64, max: f64) -> i64 {
    let v = clamp_f64(n, min, max);
    if v.is_finite() {
        v.trunc() as i64
    } else if v > 0.0 {
        max as i64
    } else {
        min as i64
    }
}

fn to_fixed_1(x: f64) -> f64 {
    let rounded = (x * 10.0).round() / 10.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn iso_opt(dt: Option<DateTime<Utc>>) -> Value {
    match dt {
        Some(d) => Value::String(iso_utc(d)),
        None => Value::Null,
    }
}

fn long_tz_name(offset_secs: i32) -> String {
    let zone = std::env::var("TZ")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::fs::read_link("/etc/localtime")
                .ok()
                .and_then(|p| p.to_str().map(|s| s.to_string()))
                .and_then(|s| s.split("zoneinfo/").nth(1).map(|z| z.to_string()))
        });
    if let Some(z) = zone {
        match z.trim_start_matches(':') {
            "Asia/Shanghai" | "Asia/Chongqing" | "Asia/Harbin" | "Asia/Urumqi" | "PRC" => {
                return "China Standard Time".into();
            }
            "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT" => {
                return "Coordinated Universal Time".into();
            }
            "Asia/Hong_Kong" => return "Hong Kong Standard Time".into(),
            "Asia/Taipei" => return "Taipei Standard Time".into(),
            "Asia/Tokyo" => return "Japan Standard Time".into(),
            "Asia/Singapore" => return "Singapore Standard Time".into(),
            _ => {}
        }
    }
    match offset_secs {
        0 => "Coordinated Universal Time".into(),
        28800 => "China Standard Time".into(),
        _ => Local::now().format("%Z").to_string(),
    }
}

/// JS `String(new Date(...))` (`Date.prototype.toString`) used by JobsService.mapJob.
fn js_date_string(dt: DateTime<Utc>) -> String {
    let local = dt.with_timezone(&Local);
    let wd = match local.weekday() {
        chrono::Weekday::Mon => "Mon",
        chrono::Weekday::Tue => "Tue",
        chrono::Weekday::Wed => "Wed",
        chrono::Weekday::Thu => "Thu",
        chrono::Weekday::Fri => "Fri",
        chrono::Weekday::Sat => "Sat",
        chrono::Weekday::Sun => "Sun",
    };
    let mon = match local.month() {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    };
    let off = local.offset().local_minus_utc();
    let sign = if off >= 0 { '+' } else { '-' };
    let abs = off.abs();
    let oh = abs / 3600;
    let om = (abs % 3600) / 60;
    format!(
        "{} {} {:02} {} {:02}:{:02}:{:02} GMT{}{:02}{:02} ({})",
        wd,
        mon,
        local.day(),
        local.year(),
        local.hour(),
        local.minute(),
        local.second(),
        sign,
        oh,
        om,
        long_tz_name(off)
    )
}

fn role_label(role: &str) -> String {
    match role {
        "super_admin" => "超级管理员".into(),
        "ops" => "运营管理员".into(),
        "agent" => "普通用户".into(),
        "tenant_owner" => "客户管理员".into(),
        "tenant_agent" => "坐席".into(),
        _ => role.to_string(),
    }
}

fn unique_strings(input: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in input {
        if seen.insert(s.clone()) {
            out.push(s);
        }
    }
    out
}

fn value_opt_string(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.to_string()),
        Some(other) => Some(js_string(Some(other))),
    }
}

fn check_enum_value(v: &Value, options: &[&str]) -> Result<String, String> {
    let expected = options
        .iter()
        .map(|o| format!("'{o}'"))
        .collect::<Vec<_>>()
        .join(" | ");
    match v {
        Value::String(s) => {
            if options.iter().any(|o| *o == s) {
                Ok(s.to_string())
            } else {
                Err(format!(
                    "Invalid enum value. Expected {expected}, received '{s}'"
                ))
            }
        }
        other => Err(format!(
            "Expected {expected}, received {}",
            type_name(other)
        )),
    }
}

fn string_with_default(
    obj: &Map<String, Value>,
    field: &str,
    default: &str,
    trim: bool,
    min: Option<(usize, Option<&str>)>,
    max: Option<(usize, Option<&str>)>,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => Some(default.to_string()),
        Some(v) => match check_string(v, trim, min, max) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn bool_field(
    obj: &Map<String, Value>,
    field: &str,
    default: Option<bool>,
    errs: &mut ZodErrors,
) -> Option<bool> {
    match obj.get(field) {
        None => default,
        Some(Value::Bool(b)) => Some(*b),
        Some(other) => {
            errs.add_field(
                field,
                format!("Expected boolean, received {}", type_name(other)),
            );
            None
        }
    }
}

fn enum_field(
    obj: &Map<String, Value>,
    field: &str,
    options: &[&str],
    default: Option<&str>,
    errs: &mut ZodErrors,
) -> Option<String> {
    match obj.get(field) {
        None => default.map(|s| s.to_string()),
        Some(v) => match check_enum_value(v, options) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field(field, e);
                None
            }
        },
    }
}

fn parse_string_array(
    v: &Value,
    field: &str,
    min: usize,
    max: usize,
    errs: &mut ZodErrors,
) -> Option<Vec<String>> {
    let Value::Array(items) = v else {
        errs.add_field(
            field,
            format!("Expected array, received {}", type_name(v)),
        );
        return None;
    };
    let mut out = Vec::new();
    let mut bad = false;
    for item in items {
        match check_string(item, true, Some((min, None)), Some((max, None))) {
            Ok(s) => out.push(s),
            Err(e) => {
                bad = true;
                errs.add_field(field, e);
            }
        }
    }
    if bad {
        None
    } else {
        Some(out)
    }
}

// ---------------------------------------------------------------------------
// Audit log row mapping
// ---------------------------------------------------------------------------

fn audit_item_from_row(r: &PgRow) -> Result<Value, ApiError> {
    let id: Uuid = r.try_get("id").map_err(db_err)?;
    let actor_type: Option<String> = r.try_get("actor_type").ok().flatten();
    let actor_id: Option<String> = r.try_get("actor_id").ok().flatten();
    let actor_label: Option<String> = r.try_get("actor_label").ok().flatten();
    let action: String = r.try_get("action").unwrap_or_default();
    let resource_type: Option<String> = r.try_get("resource_type").ok().flatten();
    let resource_id: Option<String> = r.try_get("resource_id").ok().flatten();
    let summary: Option<String> = r.try_get("summary").ok().flatten();
    let meta_json: Option<Value> = r.try_get("meta_json").ok().flatten();
    let ip: Option<String> = r.try_get("ip").ok().flatten();
    let created_at: Option<DateTime<Utc>> = r.try_get("created_at").ok().flatten();

    let category = if action.starts_with("auth.") {
        "login"
    } else {
        "operation"
    };
    let meta = match meta_json {
        Some(v) if js_truthy(Some(&v)) => v,
        _ => json!({}),
    };
    Ok(json!({
        "id": id.to_string(),
        "actorType": actor_type,
        "actorId": actor_id,
        "actorLabel": actor_label,
        "action": action,
        "category": category,
        "resourceType": resource_type,
        "resourceId": resource_id,
        "summary": summary,
        "meta": meta,
        "ip": ip,
        "createdAt": iso_opt(created_at),
    }))
}

// ---------------------------------------------------------------------------
// GET /api/v1/audit
// ---------------------------------------------------------------------------

pub async fn audit_list(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let is_admin = actor.scopes.iter().any(|s| s == "auth:admin");

    let mut binds: Vec<String> = vec![actor.tenant_id.as_str().to_string()];
    let mut wheres: Vec<String> = vec!["tenant_id = $1::uuid".to_string()];

    if !is_admin && !actor.actor_id.is_empty() {
        binds.push(actor.actor_id.clone());
        wheres.push(format!("actor_id = ${}", binds.len()));
    } else if let Some(aid) = q.get("actorId") {
        if !aid.is_empty() && aid != "all" {
            binds.push(aid.clone());
            wheres.push(format!("actor_id = ${}", binds.len()));
        }
    }

    let category = q.get("category").map(|s| s.as_str()).unwrap_or("all");
    if category == "login" {
        wheres.push("action LIKE 'auth.%'".to_string());
    } else if category == "operation" {
        wheres.push("action NOT LIKE 'auth.%'".to_string());
    }

    if let Some(action) = q.get("action") {
        let t = action.trim();
        if !t.is_empty() {
            binds.push(format!("%{t}%"));
            wheres.push(format!("action ILIKE ${}", binds.len()));
        }
    }
    if let Some(rt) = q.get("resourceType") {
        let t = rt.trim();
        if !t.is_empty() {
            binds.push(t.to_string());
            wheres.push(format!("resource_type = ${}", binds.len()));
        }
    }
    if let Some(qraw) = q.get("q") {
        let t = qraw.trim();
        if !t.is_empty() {
            binds.push(format!("%{t}%"));
            let n = binds.len();
            wheres.push(format!(
                "(summary ILIKE ${n} OR action ILIKE ${n} OR actor_label ILIKE ${n} OR COALESCE(ip, '') ILIKE ${n})"
            ));
        }
    }

    let limit = clamp_limit_i64(query_number(&q, "limit", 80.0), 1.0, 200.0);
    let limit_ph = binds.len() + 1;
    let sql = format!(
        "SELECT id, actor_type, actor_id, actor_label, action, resource_type, resource_id, summary, meta_json, ip, created_at
         FROM audit_logs
         WHERE {}
         ORDER BY created_at DESC
         LIMIT ${limit_ph}",
        wheres.join(" AND ")
    );
    let mut query = sqlx::query(&sql);
    for b in &binds {
        query = query.bind(b);
    }
    query = query.bind(limit);
    let rows = query.fetch_all(&state.db).await.map_err(db_err)?;

    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        items.push(audit_item_from_row(r)?);
    }
    Ok(Json(json!({ "items": items })))
}

// ---------------------------------------------------------------------------
// Jobs helpers + routes
// ---------------------------------------------------------------------------

fn map_job_row(row: &PgRow) -> Result<Value, ApiError> {
    let id: Uuid = row.try_get("id").map_err(db_err)?;
    let job_type: String = row.try_get("type").unwrap_or_default();
    let status: String = row.try_get("status").unwrap_or_default();
    let progress_pct: Option<i32> = row.try_get("progress_pct").ok().flatten();
    let total_items: Option<i32> = row.try_get("total_items").ok().flatten();
    let processed_items: Option<i32> = row.try_get("processed_items").ok().flatten();
    let payload_json: Option<Value> = row.try_get("payload_json").ok().flatten();
    let result_json: Option<Value> = row.try_get("result_json").ok().flatten();
    let error_message: Option<String> = row.try_get("error_message").ok().flatten();
    let created_by: Option<String> = row.try_get("created_by").ok().flatten();
    let started_at: Option<DateTime<Utc>> = row.try_get("started_at").ok().flatten();
    let finished_at: Option<DateTime<Utc>> = row.try_get("finished_at").ok().flatten();
    let created_at: Option<DateTime<Utc>> = row.try_get("created_at").ok().flatten();

    let payload = match payload_json {
        Some(v) if js_truthy(Some(&v)) => v,
        _ => json!({}),
    };
    let result = match result_json {
        Some(v) if js_truthy(Some(&v)) => v,
        _ => json!({}),
    };
    let error_val = match error_message {
        Some(s) if !s.is_empty() => Value::String(s),
        _ => Value::Null,
    };
    let created_by_val = match created_by {
        Some(s) if !s.is_empty() => Value::String(s),
        _ => Value::Null,
    };
    let started_val = started_at
        .map(|d| Value::String(js_date_string(d)))
        .unwrap_or(Value::Null);
    let finished_val = finished_at
        .map(|d| Value::String(js_date_string(d)))
        .unwrap_or(Value::Null);
    let created_val = match created_at {
        Some(d) => Value::String(js_date_string(d)),
        None => Value::String("null".into()),
    };

    Ok(json!({
        "id": id.to_string(),
        "type": job_type,
        "status": status,
        "progressPct": progress_pct.unwrap_or(0),
        "totalItems": total_items.unwrap_or(0),
        "processedItems": processed_items.unwrap_or(0),
        "payload": payload,
        "result": result,
        "errorMessage": error_val,
        "createdBy": created_by_val,
        "startedAt": started_val,
        "finishedAt": finished_val,
        "createdAt": created_val,
    }))
}

/// GET /api/v1/jobs
pub async fn jobs_list(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let limit = clamp_limit_i64(query_number(&q, "limit", 30.0), 1.0, 100.0);
    let rows = sqlx::query(
        "SELECT * FROM async_jobs WHERE tenant_id = $1::uuid ORDER BY created_at DESC LIMIT $2",
    )
    .bind(_actor.tenant_id.as_str())
    .bind(limit)
    .fetch_all(&state.db)
    .await
    .map_err(db_err)?;
    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        items.push(map_job_row(r)?);
    }
    Ok(Json(json!({ "items": items })))
}

/// GET /api/v1/jobs/:id
pub async fn jobs_get(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let job_uuid = parse_uuid_internal(&id)?;
    let row = sqlx::query("SELECT * FROM async_jobs WHERE id = $1 AND tenant_id = $2::uuid")
        .bind(job_uuid)
        .bind(_actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Job not found".into()));
    };
    let item = map_job_row(&row)?;
    Ok(Json(json!({ "item": item })))
}

// ---------------------------------------------------------------------------
// Analytics
// ---------------------------------------------------------------------------

struct SummaryRow {
    total_evals: i32,
    avg_accuracy: f64,
    avg_tone: f64,
    avg_compliance: f64,
    resolved_count: i32,
    gap_count: i32,
}

fn parse_num_text(v: Option<String>, default: f64) -> f64 {
    match v {
        Some(s) => {
            let t = s.trim();
            if t.is_empty() {
                default
            } else {
                t.parse::<f64>().unwrap_or(default)
            }
        }
        None => default,
    }
}

fn parse_num_text_opt(v: Option<String>) -> Option<f64> {
    match v {
        Some(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok()
            }
        }
        None => None,
    }
}

/// GET /api/v1/analytics/qa
pub async fn analytics_qa(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let limit = clamp_limit_i64(query_number(&q, "limit", 40.0), 1.0, 100.0);
    let site_uuid = q
        .get("siteId")
        .filter(|s| !s.is_empty() && s.as_str() != "all" && is_uuid(s))
        .and_then(|s| Uuid::parse_str(s).ok());

    let site_cond = if site_uuid.is_some() {
        " AND c.site_id = $2"
    } else {
        ""
    };
    let limit_ph = if site_uuid.is_some() { "$3" } else { "$2" };

    let summary_sql = format!(
        "SELECT
           COUNT(*)::int AS total_evals,
           ROUND(COALESCE(AVG(q.accuracy_score), 0), 1)::text AS avg_accuracy,
           ROUND(COALESCE(AVG(q.tone_score), 0), 1)::text AS avg_tone,
           ROUND(COALESCE(AVG(COALESCE(q.compliance_score, 95)), 0), 1)::text AS avg_compliance,
           COUNT(*) FILTER (WHERE q.resolved = TRUE)::int AS resolved_count,
           COUNT(*) FILTER (WHERE q.knowledge_gap_topic IS NOT NULL AND q.knowledge_gap_topic <> '')::int AS gap_count
         FROM qa_evaluations q
         JOIN conversations c ON c.id = q.conversation_id
         WHERE q.tenant_id = $1::uuid{site_cond}"
    );
    let intents_sql = format!(
        "SELECT COALESCE(q.intent_category, '未分类') AS intent, COUNT(*)::int AS cnt
         FROM qa_evaluations q
         JOIN conversations c ON c.id = q.conversation_id
         WHERE q.tenant_id = $1::uuid{site_cond}
         GROUP BY COALESCE(q.intent_category, '未分类')
         ORDER BY cnt DESC
         LIMIT 10"
    );
    let list_sql = format!(
        "SELECT
           q.id, q.conversation_id, c.site_id, s.name AS site_name, v.name AS visitor_name,
           q.accuracy_score::text AS accuracy_score,
           q.tone_score::text AS tone_score,
           q.compliance_score::text AS compliance_score,
           q.resolved, q.intent_category, q.tags_json, q.summary,
           q.knowledge_gap_topic, q.suggested_faq_question, q.reasoning, q.analysis_mode, q.created_at
         FROM qa_evaluations q
         JOIN conversations c ON c.id = q.conversation_id
         JOIN sites s ON s.id = c.site_id
         JOIN visitors v ON v.id = c.visitor_id
         WHERE q.tenant_id = $1::uuid{site_cond}
         ORDER BY q.created_at DESC
         LIMIT {limit_ph}"
    );

    let mut sq = sqlx::query(&summary_sql).bind(_actor.tenant_id.as_str());
    let mut iq = sqlx::query(&intents_sql).bind(_actor.tenant_id.as_str());
    let mut lq = sqlx::query(&list_sql).bind(_actor.tenant_id.as_str());
    if let Some(su) = site_uuid {
        sq = sq.bind(su);
        iq = iq.bind(su);
        lq = lq.bind(su);
    }
    lq = lq.bind(limit);

    let (summary_res, intents_res, list_res) =
        tokio::join!(sq.fetch_all(&state.db), iq.fetch_all(&state.db), lq.fetch_all(&state.db));
    let summary_rows = summary_res.map_err(db_err)?;
    let intent_rows = intents_res.map_err(db_err)?;
    let list_rows = list_res.map_err(db_err)?;

    let summary = if let Some(r) = summary_rows.first() {
        let total_evals: i32 = r.try_get::<Option<i32>, _>("total_evals").ok().flatten().unwrap_or(0);
        let avg_accuracy = parse_num_text(
            r.try_get::<Option<String>, _>("avg_accuracy").ok().flatten(),
            0.0,
        );
        let avg_tone = parse_num_text(
            r.try_get::<Option<String>, _>("avg_tone").ok().flatten(),
            0.0,
        );
        let avg_compliance = parse_num_text(
            r.try_get::<Option<String>, _>("avg_compliance").ok().flatten(),
            0.0,
        );
        let resolved_count: i32 = r
            .try_get::<Option<i32>, _>("resolved_count")
            .ok()
            .flatten()
            .unwrap_or(0);
        let gap_count: i32 = r
            .try_get::<Option<i32>, _>("gap_count")
            .ok()
            .flatten()
            .unwrap_or(0);
        SummaryRow {
            total_evals,
            avg_accuracy,
            avg_tone,
            avg_compliance,
            resolved_count,
            gap_count,
        }
    } else {
        SummaryRow {
            total_evals: 0,
            avg_accuracy: 0.0,
            avg_tone: 0.0,
            avg_compliance: 0.0,
            resolved_count: 0,
            gap_count: 0,
        }
    };

    let total = summary.total_evals;
    let resolution_rate = if total > 0 {
        to_fixed_1((summary.resolved_count as f64 / total as f64) * 100.0)
    } else {
        0.0
    };

    let mut intents = Vec::with_capacity(intent_rows.len());
    for r in &intent_rows {
        let intent: Option<String> = r.try_get("intent").ok().flatten();
        let cnt: Option<i32> = r.try_get("cnt").ok().flatten();
        intents.push(json!({
            "intent": intent.unwrap_or_default(),
            "count": cnt.unwrap_or(0),
        }));
    }

    let mut items = Vec::with_capacity(list_rows.len());
    for r in &list_rows {
        let id: Uuid = r.try_get("id").map_err(db_err)?;
        let conversation_id: Option<Uuid> = r.try_get("conversation_id").ok().flatten();
        let site_id: Option<Uuid> = r.try_get("site_id").ok().flatten();
        let site_name: Option<String> = r.try_get("site_name").ok().flatten();
        let visitor_name: Option<String> = r.try_get("visitor_name").ok().flatten();
        let accuracy_score = parse_num_text(
            r.try_get::<Option<String>, _>("accuracy_score").ok().flatten(),
            0.0,
        );
        let tone_score = parse_num_text(
            r.try_get::<Option<String>, _>("tone_score").ok().flatten(),
            0.0,
        );
        let compliance_score = parse_num_text_opt(
            r.try_get::<Option<String>, _>("compliance_score").ok().flatten(),
        );
        let resolved: Option<bool> = r.try_get("resolved").ok().flatten();
        let intent_category: Option<String> = r.try_get("intent_category").ok().flatten();
        let tags_json: Option<Value> = r.try_get("tags_json").ok().flatten();
        let summary_text: Option<String> = r.try_get("summary").ok().flatten();
        let gap_topic: Option<String> = r.try_get("knowledge_gap_topic").ok().flatten();
        let suggested: Option<String> = r.try_get("suggested_faq_question").ok().flatten();
        let reasoning: Option<String> = r.try_get("reasoning").ok().flatten();
        let analysis_mode: Option<String> = r.try_get("analysis_mode").ok().flatten();
        let created_at: Option<DateTime<Utc>> = r.try_get("created_at").ok().flatten();

        let visitor_name_val = match visitor_name {
            Some(s) if !s.is_empty() => s,
            _ => "匿名访客".to_string(),
        };
        let compliance_val = match compliance_score {
            Some(f) => js_num_value(f),
            None => Value::Null,
        };
        let intent_val = match intent_category {
            Some(s) if !s.is_empty() => s,
            _ => "未分类".to_string(),
        };
        let tags_val = match tags_json {
            Some(Value::Array(a)) => Value::Array(a),
            _ => json!([]),
        };
        let summary_val = match summary_text {
            Some(s) if !s.is_empty() => s,
            _ => String::new(),
        };
        let gap_val = match gap_topic {
            Some(s) if !s.is_empty() => Value::String(s),
            _ => Value::Null,
        };
        let suggested_val = match suggested {
            Some(s) if !s.is_empty() => Value::String(s),
            _ => Value::Null,
        };
        let reasoning_val = match reasoning {
            Some(s) if !s.is_empty() => Value::String(s),
            _ => Value::Null,
        };
        let analysis_mode_val = match analysis_mode {
            Some(s) if !s.is_empty() => s,
            _ => "ai".to_string(),
        };

        items.push(json!({
            "id": id.to_string(),
            "conversationId": conversation_id.map(|u| Value::String(u.to_string())).unwrap_or(Value::Null),
            "siteId": site_id.map(|u| Value::String(u.to_string())).unwrap_or(Value::Null),
            "siteName": site_name,
            "visitorName": visitor_name_val,
            "accuracyScore": js_num_value(accuracy_score),
            "toneScore": js_num_value(tone_score),
            "complianceScore": compliance_val,
            "resolved": resolved.unwrap_or(false),
            "intentCategory": intent_val,
            "tags": tags_val,
            "summary": summary_val,
            "knowledgeGapTopic": gap_val,
            "suggestedFaqQuestion": suggested_val,
            "reasoning": reasoning_val,
            "analysisMode": analysis_mode_val,
            "createdAt": iso_opt(created_at),
        }));
    }

    Ok(Json(json!({
        "summary": {
            "totalEvaluations": total,
            "avgAccuracy": js_num_value(summary.avg_accuracy),
            "avgTone": js_num_value(summary.avg_tone),
            "avgCompliance": js_num_value(summary.avg_compliance),
            "resolutionRatePct": js_num_value(resolution_rate),
            "gapCount": summary.gap_count,
        },
        "intents": intents,
        "items": items,
    })))
}

/// GET /api/v1/analytics/gaps
pub async fn analytics_gaps(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let site_uuid = q
        .get("siteId")
        .filter(|s| !s.is_empty() && s.as_str() != "all" && is_uuid(s))
        .and_then(|s| Uuid::parse_str(s).ok());
    let site_cond = if site_uuid.is_some() {
        " AND c.site_id = $2"
    } else {
        ""
    };
    let sql = format!(
        "SELECT
           q.knowledge_gap_topic AS topic,
           COUNT(*)::int AS occurrences,
           MAX(q.suggested_faq_question) AS suggested_question,
           ARRAY_AGG(DISTINCT q.conversation_id::text) AS conversation_ids,
           ARRAY_AGG(DISTINCT c.site_id::text) AS site_ids,
           ARRAY_AGG(DISTINCT s.name) AS site_names,
           MAX(q.created_at) AS last_seen_at
         FROM qa_evaluations q
         JOIN conversations c ON c.id = q.conversation_id
         JOIN sites s ON s.id = c.site_id
         WHERE q.tenant_id = $1::uuid{site_cond}
           AND q.knowledge_gap_topic IS NOT NULL
           AND BTRIM(q.knowledge_gap_topic) <> ''
         GROUP BY q.knowledge_gap_topic
         ORDER BY occurrences DESC, last_seen_at DESC
         LIMIT 30"
    );
    let mut query = sqlx::query(&sql).bind(_actor.tenant_id.as_str());
    if let Some(su) = site_uuid {
        query = query.bind(su);
    }
    let rows = query.fetch_all(&state.db).await.map_err(db_err)?;
    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        let topic: Option<String> = r.try_get("topic").ok().flatten();
        let occurrences: Option<i32> = r.try_get("occurrences").ok().flatten();
        let suggested_question: Option<String> = r.try_get("suggested_question").ok().flatten();
        let conversation_ids: Option<Vec<String>> = r.try_get("conversation_ids").ok().flatten();
        let site_ids: Option<Vec<String>> = r.try_get("site_ids").ok().flatten();
        let site_names: Option<Vec<String>> = r.try_get("site_names").ok().flatten();
        let last_seen_at: Option<DateTime<Utc>> = r.try_get("last_seen_at").ok().flatten();
        let suggested_val = match suggested_question {
            Some(s) if !s.is_empty() => Value::String(s),
            _ => Value::Null,
        };
        items.push(json!({
            "topic": topic.unwrap_or_default(),
            "occurrences": occurrences.unwrap_or(0),
            "suggestedQuestion": suggested_val,
            "conversationIds": conversation_ids.unwrap_or_default(),
            "siteIds": site_ids.unwrap_or_default(),
            "siteNames": site_names.unwrap_or_default(),
            "lastSeenAt": iso_opt(last_seen_at),
        }));
    }
    Ok(Json(json!({ "items": items })))
}

fn numeric_text_opt(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(_) => {
            let f = js_number(v);
            if f.is_finite() {
                Some(js_number_to_string(f))
            } else {
                Some("NaN".to_string())
            }
        }
    }
}

async fn run_conversation_analysis(state: &AppState, tenant_id: &str, cid: &Uuid) -> Result<Value, ApiError> {
    let conv_row = sqlx::query(
        "SELECT c.id, c.site_id, s.name AS site_name
         FROM conversations c
         JOIN sites s ON s.id = c.site_id
         WHERE c.id = $1 AND c.tenant_id = $2::uuid",
    )
    .bind(*cid)
    .bind(tenant_id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(conv) = conv_row else {
        return Err(ApiError::NotFound("Conversation not found".into()));
    };
    let site_id: Uuid = conv.try_get("site_id").map_err(db_err)?;
    let site_name: String = conv.try_get("site_name").unwrap_or_default();

    let msg_rows = sqlx::query(
        "SELECT sender_type, content, confidence::text AS confidence, internal_note
         FROM messages
         WHERE conversation_id = $1
         ORDER BY created_at ASC",
    )
    .bind(*cid)
    .fetch_all(&state.db)
    .await
    .map_err(db_err)?;

    let mut messages = Vec::with_capacity(msg_rows.len());
    for m in &msg_rows {
        let sender_type: String = m.try_get("sender_type").unwrap_or_default();
        let content: String = m.try_get("content").unwrap_or_default();
        let confidence_txt: Option<String> = m.try_get("confidence").ok().flatten();
        let confidence = match confidence_txt {
            Some(s) => {
                let f = js_number(Some(&Value::String(s)));
                if f.is_finite() {
                    js_num_value(f)
                } else {
                    Value::Null
                }
            }
            None => Value::Null,
        };
        let internal_note: bool = m.try_get::<Option<bool>, _>("internal_note").ok().flatten().unwrap_or(false);
        messages.push(json!({
            "senderType": sender_type,
            "content": content,
            "confidence": confidence,
            "internalNote": internal_note,
        }));
    }

    let site_id_str = site_id.to_string();
    let analysis = crate::ai_tools::analyze_conversation(
        &state.ai,
        tenant_id,
        Some(&site_id_str),
        &site_name,
        &messages,
    )
    .await;

    let accuracy_txt = numeric_text_opt(analysis.get("accuracyScore"));
    let tone_txt = numeric_text_opt(analysis.get("toneScore"));
    let compliance_txt = numeric_text_opt(analysis.get("complianceScore"));
    let resolved_opt = match analysis.get("resolved") {
        None | Some(Value::Null) => None,
        Some(v) => Some(js_truthy(Some(v))),
    };
    let gap_opt = value_opt_string(analysis.get("knowledgeGapTopic"));
    let intent_opt = value_opt_string(analysis.get("intentCategory"));
    let tags_json = match analysis.get("tags") {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => json!([]),
    };
    let tags_str = serde_json::to_string(&tags_json).unwrap_or_else(|_| "[]".into());
    let summary_opt = value_opt_string(analysis.get("summary"));
    let reasoning_opt = value_opt_string(analysis.get("reasoning"));
    let suggested_opt = value_opt_string(analysis.get("suggestedFaqQuestion"));
    let mode_opt = value_opt_string(analysis.get("analysisMode"));
    let sentiment_opt = value_opt_string(analysis.get("sentiment"));

    sqlx::query(
        "INSERT INTO qa_evaluations (
           tenant_id, conversation_id, accuracy_score, tone_score, compliance_score,
           resolved, knowledge_gap_topic, intent_category, tags_json, summary,
           reasoning, suggested_faq_question, analysis_mode
         ) VALUES ($1::uuid, $2, $3::text::numeric, $4::text::numeric, $5::text::numeric, $6, $7, $8, $9::jsonb, $10, $11, $12, $13)
         RETURNING id",
    )
    .bind(tenant_id)
    .bind(*cid)
    .bind(accuracy_txt)
    .bind(tone_txt)
    .bind(compliance_txt)
    .bind(resolved_opt)
    .bind(gap_opt)
    .bind(intent_opt)
    .bind(tags_str)
    .bind(summary_opt.clone())
    .bind(reasoning_opt)
    .bind(suggested_opt)
    .bind(mode_opt)
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;

    sqlx::query("UPDATE conversations SET summary = $1, sentiment = $2 WHERE id = $3")
        .bind(summary_opt)
        .bind(sentiment_opt)
        .bind(*cid)
        .execute(&state.db)
        .await
        .map_err(db_err)?;

    Ok(analysis)
}

/// POST /api/v1/analytics/run-batch
pub async fn analytics_run_batch(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    crate::billing::assert_ai_features_available(&state.db, &actor.tenant_id).await?;
    let value = parse_json_body(&body)?;
    let obj = value.as_object();
    let limit_prop = obj.and_then(|o| o.get("limit"));
    let site_prop = obj.and_then(|o| o.get("siteId"));

    let limit_f = clamp_f64(js_number_or(limit_prop, 20.0), 1.0, 50.0);
    let site_id: Option<String> = match site_prop {
        Some(Value::String(s)) if !s.is_empty() && s != "all" && is_uuid(s) => Some(s.to_string()),
        _ => None,
    };

    let mut payload = json!({
        "limit": js_num_value(limit_f),
        "siteId": site_id.clone().unwrap_or_else(|| "all".to_string()),
    });
    if let Some(o) = payload.as_object_mut() {
        o.insert("tenantId".into(), json!(actor.tenant_id));
    }
    let payload_str = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
    let created_by = if actor.actor_label.is_empty() {
        "system".to_string()
    } else {
        actor.actor_label.clone()
    };

    let job_row = sqlx::query(
        "INSERT INTO async_jobs (tenant_id, type, status, progress_pct, payload_json, created_by)
         VALUES ($1::uuid, $2, 'queued', 0, $3::jsonb, $4)
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind("qa_batch")
    .bind(payload_str)
    .bind(&created_by)
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;
    let job = map_job_row(&job_row)?;

    let audit_actor = AuditActor::from_actor(&actor);
    let summary = format!(
        "触发批量 AI 质检与缺口分析（上限 {} 条会话{}）",
        js_number_to_string(limit_f),
        site_id
            .as_deref()
            .map(|s| format!("，站点 {s}"))
            .unwrap_or_default()
    );
    let resource_id = job
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    audit::log(
        &state.db,
        Some(&audit_actor),
        "analytics.qa_batch",
        "async_job",
        Some(&resource_id),
        &summary,
        None,
        None,
    )
    .await;

    Ok(Json(json!({ "job": job })))
}


/// Worker executor for `qa_batch` jobs (extracted from analytics run-batch).
pub(crate) async fn execute_qa_batch_job(
    state: &Arc<AppState>,
    job_id: Uuid,
    payload: &Value,
) -> Result<Value, String> {
    let tenant_id_owned = payload
        .get("tenantId")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| platform_tenant_id().to_string());
    let tenant_id = tenant_id_owned.as_str();
    if let Err(err) = crate::billing::assert_ai_features_available(&state.db, tenant_id).await {
        return Err(format!("{err}"));
    }
    let limit_i = payload
        .get("limit")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_f64().map(|f| f.trunc() as i64))
        })
        .unwrap_or(20)
        .clamp(1, 50);
    let site_uuid: Option<Uuid> = payload
        .get("siteId")
        .and_then(|v| v.as_str())
        .filter(|s| *s != "all" && !s.is_empty())
        .and_then(|s| Uuid::parse_str(s).ok());

    let mut targets_sql = String::from(
        "SELECT c.id
         FROM conversations c
         LEFT JOIN qa_evaluations q ON q.conversation_id = c.id AND q.intent_category IS NOT NULL
         WHERE c.tenant_id = $1::uuid",
    );
    if site_uuid.is_some() {
        targets_sql.push_str(" AND c.site_id = $2");
    }
    let limit_ph = if site_uuid.is_some() { "$3" } else { "$2" };
    targets_sql.push_str(&format!(
        " GROUP BY c.id, c.updated_at
          ORDER BY COUNT(q.id) ASC, c.updated_at DESC
          LIMIT {limit_ph}"
    ));
    let mut tq = sqlx::query(&targets_sql).bind(tenant_id);
    if let Some(su) = site_uuid {
        tq = tq.bind(su);
    }
    tq = tq.bind(limit_i);
    let target_rows = tq
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    let ids: Vec<Uuid> = target_rows
        .iter()
        .filter_map(|r| r.try_get::<Uuid, _>("id").ok())
        .collect();
    let total = ids.len();
    let mut done: i64 = 0;
    let mut gaps_found: i64 = 0;
    for cid in ids {
        let out = run_conversation_analysis(state, tenant_id, &cid)
            .await
            .map_err(|e| e.to_string())?;
        if out
            .get("knowledgeGapTopic")
            .map(|v| js_truthy(Some(v)))
            .unwrap_or(false)
        {
            gaps_found += 1;
        }
        done += 1;
        crate::jobs_queue::set_job_progress(&state.db, job_id, tenant_id, "qa_batch", done, total as i64)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(json!({
        "analyzed": done,
        "gapsFound": gaps_found,
    }))
}

// ---------------------------------------------------------------------------
// Keywords
// ---------------------------------------------------------------------------

fn keyword_row_to_json(r: &PgRow) -> Result<Value, ApiError> {
    let id: Uuid = r.try_get("id").map_err(db_err)?;
    let tenant_id: Uuid = r.try_get("tenant_id").map_err(db_err)?;
    let site_id: Option<Uuid> = r.try_get("site_id").ok().flatten();
    let keyword: String = r.try_get("keyword").unwrap_or_default();
    let category: String = r.try_get("category").unwrap_or_default();
    let synonyms: Option<Vec<String>> = r.try_get("synonyms").ok().flatten();
    let priority: String = r.try_get("priority").unwrap_or_default();
    let intent_hint: String = r.try_get("intent_hint").unwrap_or_default();
    let hit_count: i32 = r
        .try_get::<Option<i32>, _>("hit_count")
        .ok()
        .flatten()
        .unwrap_or(0);
    let enabled: bool = r
        .try_get::<Option<bool>, _>("enabled")
        .ok()
        .flatten()
        .unwrap_or(false);
    let created_at: Option<DateTime<Utc>> = r.try_get("created_at").ok().flatten();
    let updated_at: Option<DateTime<Utc>> = r.try_get("updated_at").ok().flatten();
    Ok(json!({
        "id": id.to_string(),
        "tenant_id": tenant_id.to_string(),
        "site_id": site_id.map(|u| u.to_string()),
        "keyword": keyword,
        "category": category,
        "synonyms": synonyms,
        "priority": priority,
        "intent_hint": intent_hint,
        "hit_count": hit_count,
        "enabled": enabled,
        "created_at": iso_opt(created_at),
        "updated_at": iso_opt(updated_at),
    }))
}

struct CreateKeyword {
    site_id: Option<String>,
    keyword: String,
    category: String,
    synonyms: Vec<String>,
    priority: String,
    intent_hint: String,
    enabled: bool,
}

fn parse_create_keyword(v: &Value) -> Result<CreateKeyword, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };

    let site_id = match obj.get("siteId") {
        None | Some(Value::Null) => None,
        Some(x) => match check_string(x, false, None, None) {
            Ok(s) => {
                if is_uuid(&s) {
                    Some(s)
                } else {
                    errs.add_field("siteId", "Invalid uuid");
                    None
                }
            }
            Err(e) => {
                errs.add_field("siteId", e);
                None
            }
        },
    };
    let keyword = string_field(
        obj,
        "keyword",
        true,
        true,
        Some((1, None)),
        Some((120, None)),
        &mut errs,
    );
    let category = string_with_default(
        obj,
        "category",
        "产品能力",
        true,
        Some((1, None)),
        Some((60, None)),
        &mut errs,
    );
    let synonyms = match obj.get("synonyms") {
        None => Some(Vec::new()),
        Some(x) => parse_string_array(x, "synonyms", 1, 80, &mut errs),
    };
    let priority = enum_field(
        obj,
        "priority",
        &["high", "medium", "low"],
        Some("medium"),
        &mut errs,
    );
    let intent_hint = string_with_default(
        obj,
        "intentHint",
        "",
        false,
        None,
        Some((1000, None)),
        &mut errs,
    );
    let enabled = bool_field(obj, "enabled", Some(true), &mut errs);

    if errs.ok() {
        Ok(CreateKeyword {
            site_id,
            keyword: keyword.unwrap_or_default(),
            category: category.unwrap_or_default(),
            synonyms: synonyms.unwrap_or_default(),
            priority: priority.unwrap_or_default(),
            intent_hint: intent_hint.unwrap_or_default(),
            enabled: enabled.unwrap_or(true),
        })
    } else {
        Err(errs)
    }
}

struct UpdateKeyword {
    site_id: Option<Option<String>>,
    keyword: Option<String>,
    category: Option<String>,
    synonyms: Option<Vec<String>>,
    priority: Option<String>,
    intent_hint: Option<String>,
    enabled: Option<bool>,
}

fn parse_update_keyword(v: &Value) -> Result<UpdateKeyword, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };

    let site_id = match obj.get("siteId") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => {
            if is_uuid(s) {
                Some(Some(s.to_string()))
            } else {
                errs.add_field("siteId", "Invalid uuid");
                None
            }
        }
        Some(other) => {
            errs.add_field(
                "siteId",
                format!("Expected string, received {}", type_name(other)),
            );
            None
        }
    };
    let keyword = string_field(
        obj,
        "keyword",
        false,
        true,
        Some((1, None)),
        Some((120, None)),
        &mut errs,
    );
    let category = string_field(
        obj,
        "category",
        false,
        true,
        Some((1, None)),
        Some((60, None)),
        &mut errs,
    );
    let synonyms = match obj.get("synonyms") {
        None => None,
        Some(x) => parse_string_array(x, "synonyms", 1, 80, &mut errs),
    };
    let priority = enum_field(obj, "priority", &["high", "medium", "low"], None, &mut errs);
    let intent_hint = string_field(
        obj,
        "intentHint",
        false,
        false,
        None,
        Some((1000, None)),
        &mut errs,
    );
    let enabled = bool_field(obj, "enabled", None, &mut errs);

    if errs.ok() {
        Ok(UpdateKeyword {
            site_id,
            keyword,
            category,
            synonyms,
            priority,
            intent_hint,
            enabled,
        })
    } else {
        Err(errs)
    }
}

struct BatchImport {
    site_id: Option<String>,
    category: String,
    priority: String,
    raw_lines: String,
}

fn parse_batch_import(v: &Value) -> Result<BatchImport, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };

    let site_id = match obj.get("siteId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if is_uuid(s) {
                Some(s.to_string())
            } else {
                errs.add_field("siteId", "Invalid uuid");
                None
            }
        }
        Some(other) => {
            errs.add_field(
                "siteId",
                format!("Expected string, received {}", type_name(other)),
            );
            None
        }
    };
    let category = string_with_default(
        obj,
        "category",
        "产品能力",
        true,
        Some((1, None)),
        Some((60, None)),
        &mut errs,
    );
    let priority = enum_field(
        obj,
        "priority",
        &["high", "medium", "low"],
        Some("medium"),
        &mut errs,
    );
    let raw_lines = string_field(
        obj,
        "rawLines",
        true,
        false,
        Some((1, None)),
        Some((20000, None)),
        &mut errs,
    );

    if errs.ok() {
        Ok(BatchImport {
            site_id,
            category: category.unwrap_or_default(),
            priority: priority.unwrap_or_default(),
            raw_lines: raw_lines.unwrap_or_default(),
        })
    } else {
        Err(errs)
    }
}

/// GET /api/v1/keywords
pub async fn keywords_list(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;

    let kw_fut = sqlx::query(
        "SELECT * FROM business_keywords
         WHERE tenant_id = $1::uuid
         ORDER BY CASE priority WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END, hit_count DESC, updated_at DESC",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db);

    let site_fut = sqlx::query(
        "SELECT id, name, theme_json FROM sites WHERE tenant_id = $1::uuid",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db);

    let faq_fut = sqlx::query(
        "SELECT id, slug, question, status, keywords, keyword_ids
         FROM faq_documents
         WHERE tenant_id = $1::uuid AND status != 'archived'",
    )
    .bind(_actor.tenant_id.as_str())
    .fetch_all(&state.db);

    let (kw_res, site_res, faq_res) = tokio::join!(kw_fut, site_fut, faq_fut);
    let kw_rows = kw_res.map_err(db_err)?;
    let site_rows = site_res.map_err(db_err)?;
    let faq_rows = faq_res.map_err(db_err)?;

    let mut site_map: HashMap<String, (String, String)> = HashMap::new();
    for s in &site_rows {
        let id: Uuid = s.try_get("id").map_err(db_err)?;
        let name: String = s.try_get("name").unwrap_or_default();
        let theme_json: Option<Value> = s.try_get("theme_json").ok().flatten();
        let short = match theme_json.as_ref() {
            Some(Value::Object(m)) => {
                let v = m.get("shortName");
                if js_truthy(v) {
                    js_string(v)
                } else {
                    name.clone()
                }
            }
            _ => name.clone(),
        };
        site_map.insert(id.to_string(), (name, short));
    }

    struct FaqRow {
        id: String,
        slug: String,
        question: String,
        status: String,
        keywords: Vec<String>,
        keyword_ids: Vec<String>,
    }
    let mut faqs: Vec<FaqRow> = Vec::with_capacity(faq_rows.len());
    for f in &faq_rows {
        let id: Uuid = f.try_get("id").map_err(db_err)?;
        let slug: String = f.try_get("slug").unwrap_or_default();
        let question: String = f.try_get("question").unwrap_or_default();
        let status: String = f.try_get("status").unwrap_or_default();
        let keywords: Option<Vec<String>> = f.try_get("keywords").ok().flatten();
        let keyword_ids: Option<Vec<Uuid>> = f.try_get("keyword_ids").ok().flatten();
        faqs.push(FaqRow {
            id: id.to_string(),
            slug,
            question,
            status,
            keywords: keywords.unwrap_or_default(),
            keyword_ids: keyword_ids
                .unwrap_or_default()
                .into_iter()
                .map(|u| u.to_string())
                .collect(),
        });
    }

    struct KeywordItem {
        id: String,
        site_id: Option<String>,
        site_name: String,
        site_full_name: String,
        keyword: String,
        category: String,
        synonyms: Vec<String>,
        priority: String,
        intent_hint: String,
        hit_count: i32,
        enabled: bool,
        covered_faq_count: usize,
        published_faq_count: usize,
        linked_faqs: Vec<Value>,
        updated_at: Value,
    }

    let mut all_items: Vec<KeywordItem> = Vec::with_capacity(kw_rows.len());
    for r in &kw_rows {
        let id: Uuid = r.try_get("id").map_err(db_err)?;
        let id_str = id.to_string();
        let site_id: Option<Uuid> = r.try_get("site_id").ok().flatten();
        let keyword: String = r.try_get("keyword").unwrap_or_default();
        let category: String = r.try_get("category").unwrap_or_default();
        let synonyms: Option<Vec<String>> = r.try_get("synonyms").ok().flatten();
        let synonyms = synonyms.unwrap_or_default();
        let priority: String = r.try_get("priority").unwrap_or_default();
        let intent_hint: Option<String> = r.try_get("intent_hint").ok().flatten();
        let hit_count: i32 = r
            .try_get::<Option<i32>, _>("hit_count")
            .ok()
            .flatten()
            .unwrap_or(0);
        let enabled: bool = r
            .try_get::<Option<bool>, _>("enabled")
            .ok()
            .flatten()
            .unwrap_or(false);
        let updated_at: Option<DateTime<Utc>> = r.try_get("updated_at").ok().flatten();

        let kw_lower = keyword.to_lowercase();
        let matched: Vec<&FaqRow> = faqs
            .iter()
            .filter(|f| {
                f.keyword_ids.iter().any(|kid| kid == &id_str)
                    || f.keywords.iter().any(|k| k.to_lowercase() == kw_lower)
            })
            .collect();
        let site_id_str = site_id.map(|u| u.to_string());
        let site_info = site_id_str
            .as_deref()
            .and_then(|sid| site_map.get(sid));
        let site_name = site_info
            .map(|(_, short)| short.clone())
            .unwrap_or_else(|| "全部站点通用".to_string());
        let site_full_name = site_info
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| "全部站点通用".to_string());
        let linked_faqs: Vec<Value> = matched
            .iter()
            .map(|f| {
                json!({
                    "id": f.id,
                    "slug": f.slug,
                    "question": f.question,
                    "status": f.status,
                })
            })
            .collect();
        let published_faq_count = matched.iter().filter(|f| f.status == "published").count();

        all_items.push(KeywordItem {
            id: id_str,
            site_id: site_id_str,
            site_name,
            site_full_name,
            keyword,
            category,
            synonyms,
            priority,
            intent_hint: intent_hint.unwrap_or_default(),
            hit_count,
            enabled,
            covered_faq_count: matched.len(),
            published_faq_count,
            linked_faqs,
            updated_at: iso_opt(updated_at),
        });
    }

    let site_id_filter = q.get("siteId").cloned();
    let scope_mode = q
        .get("scopeMode")
        .cloned()
        .unwrap_or_else(|| "effective".to_string());
    let site_scoped: Vec<KeywordItem> = all_items
        .into_iter()
        .filter(|item| match site_id_filter.as_deref() {
            None | Some("") | Some("all") => true,
            Some(sid) => {
                if sid == "global" || scope_mode == "global" {
                    item.site_id.is_none()
                } else if scope_mode == "exclusive" {
                    item.site_id.as_deref() == Some(sid)
                } else {
                    item.site_id.as_deref() == Some(sid) || item.site_id.is_none()
                }
            }
        })
        .collect();

    let total = site_scoped.len();
    let high_priority = site_scoped.iter().filter(|i| i.priority == "high").count();
    let covered = site_scoped
        .iter()
        .filter(|i| i.covered_faq_count > 0)
        .count();
    let uncovered = total.saturating_sub(covered);
    let coverage_rate = if total > 0 {
        to_fixed_1((covered as f64 / total as f64) * 100.0)
    } else {
        0.0
    };

    let category = q.get("category").cloned();
    let priority = q.get("priority").cloned();
    let coverage = q.get("coverage").cloned();
    let search = q.get("q").cloned();

    let filtered: Vec<&KeywordItem> = site_scoped
        .iter()
        .filter(|item| {
            if let Some(cat) = category.as_deref() {
                if !cat.is_empty() && cat != "all" && item.category != cat {
                    return false;
                }
            }
            if let Some(p) = priority.as_deref() {
                if !p.is_empty() && p != "all" && item.priority != p {
                    return false;
                }
            }
            if coverage.as_deref() == Some("covered") && item.covered_faq_count == 0 {
                return false;
            }
            if coverage.as_deref() == Some("gap") && item.covered_faq_count > 0 {
                return false;
            }
            if let Some(qraw) = search.as_deref() {
                let trimmed = qraw.trim();
                if !trimmed.is_empty() {
                    let needle = trimmed.to_lowercase();
                    let hay = format!(
                        "{} {} {} {}",
                        item.keyword,
                        item.synonyms.join(" "),
                        item.intent_hint,
                        item.category
                    )
                    .to_lowercase();
                    if !hay.contains(&needle) {
                        return false;
                    }
                }
            }
            true
        })
        .collect();

    let mut categories: Vec<String> = Vec::new();
    for item in &site_scoped {
        if !categories.contains(&item.category) {
            categories.push(item.category.clone());
        }
    }

    let items: Vec<Value> = filtered
        .into_iter()
        .map(|item| {
            json!({
                "id": item.id,
                "siteId": item.site_id,
                "siteName": item.site_name,
                "siteFullName": item.site_full_name,
                "keyword": item.keyword,
                "category": item.category,
                "synonyms": item.synonyms,
                "priority": item.priority,
                "intentHint": item.intent_hint,
                "hitCount": item.hit_count,
                "enabled": item.enabled,
                "coveredFaqCount": item.covered_faq_count,
                "publishedFaqCount": item.published_faq_count,
                "linkedFaqs": item.linked_faqs,
                "updatedAt": item.updated_at,
            })
        })
        .collect();

    Ok(Json(json!({
        "summary": {
            "total": total,
            "highPriority": high_priority,
            "covered": covered,
            "uncovered": uncovered,
            "coverageRate": js_num_value(coverage_rate),
        },
        "categories": categories,
        "items": items,
    })))
}

/// POST /api/v1/keywords
pub async fn keywords_create(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_create_keyword(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };

    let clean_synonyms = unique_strings(
        d.synonyms
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
    );
    let site_uuid = match d.site_id.as_deref() {
        Some(s) => Some(parse_uuid_internal(s)?),
        None => None,
    };

    let res = sqlx::query(
        "INSERT INTO business_keywords (tenant_id, site_id, keyword, category, synonyms, priority, intent_hint, enabled)
         VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, $8)
         RETURNING *",
    )
    .bind(actor.tenant_id.as_str())
    .bind(site_uuid)
    .bind(&d.keyword)
    .bind(&d.category)
    .bind(&clean_synonyms)
    .bind(&d.priority)
    .bind(&d.intent_hint)
    .bind(d.enabled)
    .fetch_one(&state.db)
    .await;

    let row = match res {
        Ok(r) => r,
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("uq_business_keywords") {
                return Err(ApiError::BadRequest(format!(
                    "关键词「{}」在当前站点范围下已存在",
                    d.keyword
                )));
            }
            return Err(ApiError::Internal(e.to_string()));
        }
    };
    let item = keyword_row_to_json(&row)?;
    let id_str: Uuid = row.try_get("id").map_err(db_err)?;

    let audit_actor = AuditActor::from_actor(&actor);
    audit::log(
        &state.db,
        Some(&audit_actor),
        "keywords.create",
        "business_keyword",
        Some(&id_str.to_string()),
        &format!("新增业务关键词「{}」", d.keyword),
        None,
        None,
    )
    .await;

    Ok(Json(json!({ "item": item })))
}

/// POST /api/v1/keywords/batch
pub async fn keywords_batch(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_batch_import(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };

    let site_uuid = match d.site_id.as_deref() {
        Some(s) => Some(parse_uuid_internal(s)?),
        None => None,
    };
    let lines: Vec<String> = d
        .raw_lines
        .split('\n')
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    let mut created = 0i64;
    let mut skipped = 0i64;
    for line in &lines {
        let parts: Vec<String> = line
            .split(|c| c == '|' || c == '｜')
            .map(|p| p.trim().to_string())
            .collect();
        let first = parts.first().map(|s| s.as_str()).unwrap_or("");
        let keyword = js_slice(first, 120);
        if keyword.is_empty() {
            continue;
        }
        let synonyms: Vec<String> = match parts.get(1) {
            Some(second) if !second.is_empty() => second
                .split(|c| matches!(c, ',' | '，' | '、' | ';' | '；'))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        let intent_hint = parts.get(2).cloned().unwrap_or_default();

        let res = sqlx::query(
            "INSERT INTO business_keywords (tenant_id, site_id, keyword, category, synonyms, priority, intent_hint, enabled)
             VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, TRUE)
             ON CONFLICT DO NOTHING
             RETURNING id",
        )
        .bind(actor.tenant_id.as_str())
        .bind(site_uuid)
        .bind(&keyword)
        .bind(&d.category)
        .bind(&synonyms)
        .bind(&d.priority)
        .bind(&intent_hint)
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
        if res.is_some() {
            created += 1;
        } else {
            skipped += 1;
        }
    }

    let audit_actor = AuditActor::from_actor(&actor);
    audit::log(
        &state.db,
        Some(&audit_actor),
        "keywords.batch_import",
        "business_keyword",
        None,
        &format!("批量导入业务关键词（新增 {created} 个，跳过 {skipped} 个）"),
        None,
        None,
    )
    .await;

    Ok(Json(json!({
        "created": created,
        "skipped": skipped,
        "totalParsed": lines.len(),
    })))
}

/// PATCH /api/v1/keywords/:id
pub async fn keywords_update(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_update_keyword(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };

    let keyword_uuid = parse_uuid_internal(&id)?;
    let existing = sqlx::query("SELECT * FROM business_keywords WHERE id = $1 AND tenant_id = $2::uuid")
        .bind(keyword_uuid)
        .bind(actor.tenant_id.as_str())
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    let Some(cur) = existing else {
        return Err(ApiError::NotFound("Keyword not found".into()));
    };

    let cur_site_id: Option<Uuid> = cur.try_get("site_id").ok().flatten();
    let cur_keyword: String = cur.try_get("keyword").unwrap_or_default();
    let cur_category: String = cur.try_get("category").unwrap_or_default();
    let cur_synonyms: Option<Vec<String>> = cur.try_get("synonyms").ok().flatten();
    let cur_priority: String = cur.try_get("priority").unwrap_or_default();
    let cur_intent_hint: String = cur.try_get("intent_hint").unwrap_or_default();
    let cur_enabled: bool = cur
        .try_get::<Option<bool>, _>("enabled")
        .ok()
        .flatten()
        .unwrap_or(false);

    let next_site_uuid: Option<Uuid> = match d.site_id {
        None => cur_site_id,
        Some(None) => None,
        Some(Some(ref s)) => Some(parse_uuid_internal(s)?),
    };
    let next_keyword = d.keyword.unwrap_or(cur_keyword);
    let next_category = d.category.unwrap_or(cur_category);
    let next_synonyms = match d.synonyms {
        Some(v) => unique_strings(v),
        None => cur_synonyms.unwrap_or_default(),
    };
    let next_priority = d.priority.unwrap_or(cur_priority);
    let next_intent_hint = d.intent_hint.unwrap_or(cur_intent_hint);
    let next_enabled = d.enabled.unwrap_or(cur_enabled);

    let res = sqlx::query(
        "UPDATE business_keywords
         SET site_id = $1, keyword = $2, category = $3, synonyms = $4, priority = $5,
             intent_hint = $6, enabled = $7, updated_at = NOW()
         WHERE id = $8 AND tenant_id = $9::uuid
         RETURNING *",
    )
    .bind(next_site_uuid)
    .bind(&next_keyword)
    .bind(&next_category)
    .bind(&next_synonyms)
    .bind(&next_priority)
    .bind(&next_intent_hint)
    .bind(next_enabled)
    .bind(keyword_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&state.db)
    .await;

    let row = match res {
        Ok(r) => r,
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("uq_business_keywords") {
                return Err(ApiError::BadRequest(format!(
                    "关键词「{}」在当前站点范围下已存在",
                    next_keyword
                )));
            }
            return Err(ApiError::Internal(e.to_string()));
        }
    };
    let item = keyword_row_to_json(&row)?;

    let audit_actor = AuditActor::from_actor(&actor);
    audit::log(
        &state.db,
        Some(&audit_actor),
        "keywords.update",
        "business_keyword",
        Some(&id),
        &format!("更新业务关键词「{next_keyword}」"),
        None,
        None,
    )
    .await;

    Ok(Json(json!({ "item": item })))
}

/// DELETE /api/v1/keywords/:id
pub async fn keywords_delete(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["ops:write"], &ip).await?;
    let keyword_uuid = parse_uuid_internal(&id)?;
    let row = sqlx::query(
        "DELETE FROM business_keywords WHERE id = $1 AND tenant_id = $2::uuid RETURNING id, keyword",
    )
    .bind(keyword_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("Keyword not found".into()));
    };
    let keyword: String = row.try_get("keyword").unwrap_or_default();

    let audit_actor = AuditActor::from_actor(&actor);
    audit::log(
        &state.db,
        Some(&audit_actor),
        "keywords.delete",
        "business_keyword",
        Some(&id),
        &format!("删除业务关键词「{keyword}」"),
        None,
        None,
    )
    .await;

    Ok(Json(json!({ "deleted": true, "id": id })))
}

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

struct CreateUser {
    username: String,
    name: String,
    password: String,
    role: String,
}

fn check_username(v: &Value) -> Result<String, String> {
    let s = check_string(
        v,
        true,
        Some((2, Some("用户名长度至少为 2 位"))),
        Some((60, Some("用户名最多 60 位"))),
    )?;
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("用户名仅支持字母、数字、点、下划线和短横线".into());
    }
    Ok(s)
}

fn parse_create_user(v: &Value) -> Result<CreateUser, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let username = match obj.get("username") {
        None => {
            errs.add_field("username", "Required");
            None
        }
        Some(x) => match check_username(x) {
            Ok(s) => Some(s),
            Err(e) => {
                errs.add_field("username", e);
                None
            }
        },
    };
    let name = string_field(
        obj,
        "name",
        true,
        true,
        Some((1, Some("请输入用户姓名"))),
        Some((80, None)),
        &mut errs,
    );
    let password = string_field(
        obj,
        "password",
        true,
        false,
        Some((8, Some("初始密码长度至少为 8 位"))),
        Some((128, None)),
        &mut errs,
    );
    let role = enum_field(
        obj,
        "role",
        &["super_admin", "ops", "agent", "tenant_owner", "tenant_agent"],
        Some("agent"),
        &mut errs,
    );
    if errs.ok() {
        Ok(CreateUser {
            username: username.unwrap_or_default(),
            name: name.unwrap_or_default(),
            password: password.unwrap_or_default(),
            role: role.unwrap_or_default(),
        })
    } else {
        Err(errs)
    }
}

struct UpdateUser {
    name: Option<String>,
    role: Option<String>,
    status: Option<String>,
}

fn parse_update_user(v: &Value) -> Result<UpdateUser, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let name = string_field(
        obj,
        "name",
        false,
        true,
        Some((1, None)),
        Some((80, None)),
        &mut errs,
    );
    let role = enum_field(
        obj,
        "role",
        &["super_admin", "ops", "agent", "tenant_owner", "tenant_agent"],
        None,
        &mut errs,
    );
    let status = enum_field(
        obj,
        "status",
        &["active", "disabled"],
        None,
        &mut errs,
    );
    if errs.ok() {
        Ok(UpdateUser {
            name,
            role,
            status,
        })
    } else {
        Err(errs)
    }
}

fn parse_reset_password(v: &Value) -> Result<String, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let new_password = string_field(
        obj,
        "newPassword",
        true,
        false,
        Some((8, Some("新密码长度至少为 8 位"))),
        Some((128, None)),
        &mut errs,
    );
    if errs.ok() {
        Ok(new_password.unwrap_or_default())
    } else {
        Err(errs)
    }
}

async fn count_active_role_admins(
    state: &AppState,
    tenant_id: &str,
    role: &str,
    exclude: Option<&str>,
) -> Result<i64, ApiError> {
    let sql = if exclude.is_some() {
        "SELECT COUNT(*)::int AS cnt FROM admin_users WHERE tenant_id = $1::uuid AND role = $3 AND status = 'active' AND id <> $2"
    } else {
        "SELECT COUNT(*)::int AS cnt FROM admin_users WHERE tenant_id = $1::uuid AND role = $3 AND status = 'active' AND $2::uuid IS NULL"
    };
    let mut q = sqlx::query(sql).bind(tenant_id);
    match exclude {
        Some(ex) => q = q.bind(parse_uuid_internal(ex)?),
        None => q = q.bind(None::<Uuid>),
    }
    q = q.bind(role);
    let row = q.fetch_one(&state.db).await.map_err(db_err)?;
    let cnt: Option<i32> = row.try_get("cnt").ok();
    Ok(cnt.unwrap_or(0) as i64)
}

/// GET /api/v1/users
pub async fn users_list(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let is_admin = actor.scopes.iter().any(|s| s == "auth:admin");

    let users_fut = sqlx::query(
        "SELECT id, username, name, role, status, last_login_at, created_at, updated_at
         FROM admin_users
         WHERE tenant_id = $1::uuid
         ORDER BY
           CASE role WHEN 'super_admin' THEN 0 WHEN 'ops' THEN 1 ELSE 2 END,
           created_at ASC",
    )
    .bind(actor.tenant_id.as_str())
    .fetch_all(&state.db);

    let stats_fut = sqlx::query(
        "SELECT
           actor_id,
           COUNT(*) FILTER (WHERE action = 'auth.login')::int AS login_count,
           COUNT(*) FILTER (WHERE action = 'auth.login_failed')::int AS failed_login_count,
           COUNT(*) FILTER (WHERE action NOT LIKE 'auth.%')::int AS operation_count,
           MAX(created_at) AS last_active_at,
           (ARRAY_AGG(ip ORDER BY created_at DESC) FILTER (WHERE action = 'auth.login' AND ip IS NOT NULL))[1] AS last_login_ip
         FROM audit_logs
         WHERE tenant_id = $1::uuid AND actor_id IS NOT NULL
         GROUP BY actor_id",
    )
    .bind(actor.tenant_id.as_str())
    .fetch_all(&state.db);

    let actor_for_logs = if actor.actor_id.is_empty() {
        "".to_string()
    } else {
        actor.actor_id.clone()
    };
    let log_fut = async {
        if is_admin {
            sqlx::query(
                "SELECT
                   COUNT(*)::int AS total_logs,
                   COUNT(*) FILTER (WHERE action LIKE 'auth.%')::int AS login_logs,
                   COUNT(*) FILTER (WHERE action NOT LIKE 'auth.%')::int AS op_logs
                 FROM audit_logs
                 WHERE tenant_id = $1::uuid",
            )
            .bind(actor.tenant_id.as_str())
            .fetch_all(&state.db)
            .await
        } else {
            sqlx::query(
                "SELECT
                   COUNT(*)::int AS total_logs,
                   COUNT(*) FILTER (WHERE action LIKE 'auth.%')::int AS login_logs,
                   COUNT(*) FILTER (WHERE action NOT LIKE 'auth.%')::int AS op_logs
                 FROM audit_logs
                 WHERE tenant_id = $1::uuid AND actor_id = $2",
            )
            .bind(actor.tenant_id.as_str())
            .bind(&actor_for_logs)
            .fetch_all(&state.db)
            .await
        }
    };

    let (users_res, stats_res, log_res) = tokio::join!(users_fut, stats_fut, log_fut);
    let user_rows = users_res.map_err(db_err)?;
    let stat_rows = stats_res.map_err(db_err)?;
    let log_rows = log_res.map_err(db_err)?;

    struct StatEntry {
        login_count: i32,
        failed_login_count: i32,
        operation_count: i32,
        last_active_at: Option<String>,
        last_login_ip: Option<String>,
    }
    let mut stat_map: HashMap<String, StatEntry> = HashMap::new();
    for r in &stat_rows {
        let actor_id: Option<String> = r.try_get("actor_id").ok().flatten();
        let actor_id = actor_id.unwrap_or_default();
        let login_count: i32 = r
            .try_get::<Option<i32>, _>("login_count")
            .ok()
            .flatten()
            .unwrap_or(0);
        let failed_login_count: i32 = r
            .try_get::<Option<i32>, _>("failed_login_count")
            .ok()
            .flatten()
            .unwrap_or(0);
        let operation_count: i32 = r
            .try_get::<Option<i32>, _>("operation_count")
            .ok()
            .flatten()
            .unwrap_or(0);
        let last_active_at: Option<DateTime<Utc>> = r.try_get("last_active_at").ok().flatten();
        let last_login_ip: Option<String> = r.try_get("last_login_ip").ok().flatten();
        stat_map.insert(
            actor_id,
            StatEntry {
                login_count,
                failed_login_count,
                operation_count,
                last_active_at: last_active_at.map(iso_utc),
                last_login_ip: last_login_ip.filter(|s| !s.is_empty()),
            },
        );
    }

    let mut all_items: Vec<Value> = Vec::with_capacity(user_rows.len());
    for u in &user_rows {
        let id: Uuid = u.try_get("id").map_err(db_err)?;
        let id_str = id.to_string();
        let username: Option<String> = u.try_get("username").ok().flatten();
        let name: Option<String> = u.try_get("name").ok().flatten();
        let role: Option<String> = u.try_get("role").ok().flatten();
        let role = role.unwrap_or_default();
        let status: Option<String> = u.try_get("status").ok().flatten();
        let status = status.unwrap_or_default();
        let last_login_at: Option<DateTime<Utc>> = u.try_get("last_login_at").ok().flatten();
        let created_at: Option<DateTime<Utc>> = u.try_get("created_at").ok().flatten();
        let updated_at: Option<DateTime<Utc>> = u.try_get("updated_at").ok().flatten();

        let st = stat_map.get(&id_str);
        let login_count = st.map(|s| s.login_count).unwrap_or(0);
        let failed_login_count = st.map(|s| s.failed_login_count).unwrap_or(0);
        let operation_count = st.map(|s| s.operation_count).unwrap_or(0);
        let last_login_ip = st
            .and_then(|s| s.last_login_ip.clone())
            .map(Value::String)
            .unwrap_or(Value::Null);
        let user_last_login_iso = last_login_at.map(iso_utc);
        let last_active = st
            .and_then(|s| s.last_active_at.clone())
            .or_else(|| user_last_login_iso.clone());

        let scopes = role_to_scopes(&role);
        all_items.push(json!({
            "id": id_str,
            "username": username.unwrap_or_default(),
            "name": name.unwrap_or_default(),
            "role": role,
            "roleLabel": role_label(&role),
            "status": status,
            "scopes": scopes,
            "isCurrentUser": actor.actor_id == id_str,
            "lastLoginAt": user_last_login_iso.map(Value::String).unwrap_or(Value::Null),
            "lastLoginIp": last_login_ip,
            "lastActiveAt": last_active.map(Value::String).unwrap_or(Value::Null),
            "loginCount": login_count,
            "failedLoginCount": failed_login_count,
            "operationCount": operation_count,
            "createdAt": iso_opt(created_at),
            "updatedAt": iso_opt(updated_at),
        }));
    }

    let visible_items: Vec<Value> = if is_admin {
        all_items
    } else {
        all_items
            .into_iter()
            .filter(|u| {
                u.get("id")
                    .and_then(|v| v.as_str())
                    .map(|id| id == actor.actor_id)
                    .unwrap_or(false)
            })
            .collect()
    };

    let (total_logs, login_logs, op_logs) = if let Some(r) = log_rows.first() {
        (
            r.try_get::<Option<i32>, _>("total_logs")
                .ok()
                .flatten()
                .unwrap_or(0),
            r.try_get::<Option<i32>, _>("login_logs")
                .ok()
                .flatten()
                .unwrap_or(0),
            r.try_get::<Option<i32>, _>("op_logs")
                .ok()
                .flatten()
                .unwrap_or(0),
        )
    } else {
        (0, 0, 0)
    };

    let total_users = visible_items.len();
    let active_users = visible_items
        .iter()
        .filter(|u| u.get("status").and_then(|v| v.as_str()) == Some("active"))
        .count();
    let admin_users = visible_items
        .iter()
        .filter(|u| {
            matches!(
                u.get("role").and_then(|v| v.as_str()),
                Some("super_admin") | Some("ops")
            )
        })
        .count();
    let regular_users = visible_items
        .iter()
        .filter(|u| u.get("role").and_then(|v| v.as_str()) == Some("agent"))
        .count();

    Ok(Json(json!({
        "canManageUsers": is_admin,
        "summary": {
            "totalUsers": total_users,
            "activeUsers": active_users,
            "adminUsers": admin_users,
            "regularUsers": regular_users,
            "totalLogs": total_logs,
            "loginLogs": login_logs,
            "operationLogs": op_logs,
        },
        "items": visible_items,
    })))
}

/// POST /api/v1/users
pub async fn users_create(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["auth:admin"], &ip).await?;
    let value = parse_json_body(&body)?;
    let d = match parse_create_user(&value) {
        Ok(v) => v,
        Err(errs) => {
            let first = errs
                .first_message()
                .unwrap_or_else(|| "用户信息格式不正确".to_string());
            return Err(ApiError::BadRequest(first));
        }
    };
    let username = d.username.to_lowercase();
    let allowed_roles: &[&str] = if crate::tenant::is_platform_tenant(&actor) {
        &["super_admin", "ops", "agent"]
    } else {
        &["tenant_owner", "tenant_agent"]
    };
    if !allowed_roles.contains(&d.role.as_str()) {
        return Err(ApiError::BadRequest("当前租户不允许创建该角色的用户".into()));
    }

    let dup = sqlx::query("SELECT id FROM admin_users WHERE LOWER(username) = $1")
        .bind(&username)
        .fetch_optional(&state.db)
        .await
        .map_err(db_err)?;
    if dup.is_some() {
        return Err(ApiError::BadRequest(
            "该用户名已被占用，请更换其他用户名".into(),
        ));
    }

    let password_hash = hash_password(&d.password);
    let row = sqlx::query(
        "INSERT INTO admin_users (tenant_id, username, email, name, password_hash, role, status)
         VALUES ($1::uuid, $2, NULL, $3, $4, $5, 'active')
         RETURNING id, username, name, role, status, last_login_at, created_at, updated_at",
    )
    .bind(actor.tenant_id.as_str())
    .bind(&username)
    .bind(&d.name)
    .bind(password_hash)
    .bind(&d.role)
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;

    let created_id: Uuid = row.try_get("id").map_err(db_err)?;
    let created_username: String = row.try_get("username").unwrap_or_default();
    let created_name: String = row.try_get("name").unwrap_or_default();
    let created_role: String = row.try_get("role").unwrap_or_default();
    let created_status: String = row.try_get("status").unwrap_or_default();
    let created_at: Option<DateTime<Utc>> = row.try_get("created_at").ok().flatten();

    let audit_actor = AuditActor::from_actor(&actor);
    let meta = json!({
        "username": created_username,
        "role": created_role,
    });
    let summary = format!(
        "新增用户「{}」({})，角色：{}",
        created_name,
        created_username,
        role_label(&created_role)
    );
    let id_str = created_id.to_string();
    audit::log(
        &state.db,
        Some(&audit_actor),
        "users.create",
        "admin_user",
        Some(&id_str),
        &summary,
        Some(&meta),
        None,
    )
    .await;

    Ok(Json(json!({
        "item": {
            "id": id_str,
            "username": created_username,
            "name": created_name,
            "role": created_role,
            "roleLabel": role_label(&created_role),
            "status": created_status,
            "createdAt": iso_opt(created_at),
        }
    })))
}

/// PATCH /api/v1/users/:id
pub async fn users_update(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["auth:admin"], &ip).await?;
    if !is_uuid(&id) {
        return Err(ApiError::BadRequest("无效的用户 ID".into()));
    }
    let value = parse_json_body(&body)?;
    let d = match parse_update_user(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let user_uuid = parse_uuid_internal(&id)?;

    let cur = sqlx::query(
        "SELECT id, username, name, role, status FROM admin_users WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(user_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(cur) = cur else {
        return Err(ApiError::NotFound("用户不存在".into()));
    };
    let cur_name: String = cur.try_get("name").unwrap_or_default();
    let cur_role: String = cur.try_get("role").unwrap_or_default();
    let cur_status: String = cur.try_get("status").unwrap_or_default();

    if id == actor.actor_id && d.status.as_deref() == Some("disabled") {
        return Err(ApiError::BadRequest(
            "不能停用当前正在登录的管理员账号".into(),
        ));
    }

    let next_role = d.role.clone().unwrap_or_else(|| cur_role.clone());
    let next_status = d.status.clone().unwrap_or_else(|| cur_status.clone());
    let allowed_roles: &[&str] = if crate::tenant::is_platform_tenant(&actor) {
        &["super_admin", "ops", "agent"]
    } else {
        &["tenant_owner", "tenant_agent"]
    };
    if !allowed_roles.contains(&next_role.as_str()) {
        return Err(ApiError::BadRequest("当前租户不允许设置该角色".into()));
    }
    if id == actor.actor_id && next_role != cur_role {
        return Err(ApiError::BadRequest("不能修改当前登录账号的角色".into()));
    }
    let last_admin_roles = ["super_admin", "tenant_owner"];
    if last_admin_roles.contains(&cur_role.as_str())
        && (next_role != cur_role || next_status != "active")
    {
        let remaining = count_active_role_admins(&state, &actor.tenant_id, &cur_role, Some(&id)).await?;
        if remaining == 0 {
            return Err(ApiError::BadRequest(
                if cur_role == "super_admin" {
                    "系统必须至少保留一名启用状态的超级管理员".into()
                } else {
                    "必须至少保留一名启用状态的客户管理员".to_string()
                },
            ));
        }
    }

    let next_name = d.name.unwrap_or(cur_name);
    let row = sqlx::query(
        "UPDATE admin_users
         SET name = $1, role = $2, status = $3, updated_at = NOW()
         WHERE id = $4 AND tenant_id = $5::uuid
         RETURNING id, username, name, role, status, last_login_at, created_at, updated_at",
    )
    .bind(&next_name)
    .bind(&next_role)
    .bind(&next_status)
    .bind(user_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_one(&state.db)
    .await
    .map_err(db_err)?;

    if next_status != "active" || next_role != cur_role {
        crate::realtime::disconnect_user(&id);
    }
    let updated_id: Uuid = row.try_get("id").map_err(db_err)?;
    let updated_username: String = row.try_get("username").unwrap_or_default();
    let updated_name: String = row.try_get("name").unwrap_or_default();
    let updated_role: String = row.try_get("role").unwrap_or_default();
    let updated_status: String = row.try_get("status").unwrap_or_default();
    let updated_last_login: Option<DateTime<Utc>> = row.try_get("last_login_at").ok().flatten();
    let updated_created_at: Option<DateTime<Utc>> = row.try_get("created_at").ok().flatten();
    let updated_updated_at: Option<DateTime<Utc>> = row.try_get("updated_at").ok().flatten();

    let audit_actor = AuditActor::from_actor(&actor);
    let meta = json!({
        "prevRole": cur_role,
        "nextRole": updated_role,
        "prevStatus": cur_status,
        "nextStatus": updated_status,
    });
    let summary = format!(
        "更新用户「{}」({})：角色={}，状态={}",
        updated_name,
        updated_username,
        role_label(&updated_role),
        if updated_status == "active" { "启用" } else { "停用" }
    );
    audit::log(
        &state.db,
        Some(&audit_actor),
        "users.update",
        "admin_user",
        Some(&id),
        &summary,
        Some(&meta),
        None,
    )
    .await;

    Ok(Json(json!({
        "item": {
            "id": updated_id.to_string(),
            "username": updated_username,
            "name": updated_name,
            "role": updated_role,
            "status": updated_status,
            "last_login_at": iso_opt(updated_last_login),
            "created_at": iso_opt(updated_created_at),
            "updated_at": iso_opt(updated_updated_at),
        }
    })))
}

/// POST /api/v1/users/:id/reset-password
pub async fn users_reset_password(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["auth:admin"], &ip).await?;
    if !is_uuid(&id) {
        return Err(ApiError::BadRequest("无效的用户 ID".into()));
    }
    let value = parse_json_body(&body)?;
    let new_password = match parse_reset_password(&value) {
        Ok(v) => v,
        Err(errs) => {
            let first = errs
                .first_message()
                .unwrap_or_else(|| "新密码格式不正确".to_string());
            return Err(ApiError::BadRequest(first));
        }
    };
    let user_uuid = parse_uuid_internal(&id)?;

    let cur = sqlx::query(
        "SELECT id, username, name FROM admin_users WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(user_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(cur) = cur else {
        return Err(ApiError::NotFound("用户不存在".into()));
    };
    let cur_username: String = cur.try_get("username").unwrap_or_default();
    let cur_name: String = cur.try_get("name").unwrap_or_default();

    let password_hash = hash_password(&new_password);
    sqlx::query(
        "UPDATE admin_users
         SET password_hash = $1, password_updated_at = NOW(), must_change_password = TRUE, updated_at = NOW()
         WHERE id = $2",
    )
    .bind(password_hash)
    .bind(user_uuid)
    .execute(&state.db)
    .await
    .map_err(db_err)?;

    let audit_actor = AuditActor::from_actor(&actor);
    crate::realtime::disconnect_user(&id);
    audit::log(
        &state.db,
        Some(&audit_actor),
        "users.reset_password",
        "admin_user",
        Some(&id),
        &format!(
            "管理员重置了用户「{}」({}) 的登录密码（已强制其旧会话下线）",
            cur_name, cur_username
        ),
        None,
        None,
    )
    .await;

    Ok(Json(json!({ "ok": true, "id": id })))
}

/// DELETE /api/v1/users/:id
pub async fn users_delete(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["auth:admin"], &ip).await?;
    if !is_uuid(&id) {
        return Err(ApiError::BadRequest("无效的用户 ID".into()));
    }
    if id == actor.actor_id {
        return Err(ApiError::BadRequest(
            "不能删除当前正在登录的账号".into(),
        ));
    }
    let user_uuid = parse_uuid_internal(&id)?;
    let cur = sqlx::query(
        "SELECT id, username, name, role FROM admin_users WHERE id = $1 AND tenant_id = $2::uuid",
    )
    .bind(user_uuid)
    .bind(actor.tenant_id.as_str())
    .fetch_optional(&state.db)
    .await
    .map_err(db_err)?;
    let Some(cur) = cur else {
        return Err(ApiError::NotFound("用户不存在".into()));
    };
    let cur_username: String = cur.try_get("username").unwrap_or_default();
    let cur_name: String = cur.try_get("name").unwrap_or_default();
    let cur_role: String = cur.try_get("role").unwrap_or_default();

    if cur_role == "super_admin" || cur_role == "tenant_owner" {
        let remaining = count_active_role_admins(&state, &actor.tenant_id, &cur_role, Some(&id)).await?;
        if remaining == 0 {
            return Err(ApiError::BadRequest(
                if cur_role == "super_admin" {
                    "不能删除系统最后一名超级管理员".into()
                } else {
                    "不能删除最后一名客户管理员".to_string()
                },
            ));
        }
    }

    sqlx::query("DELETE FROM admin_users WHERE id = $1 AND tenant_id = $2::uuid")
        .bind(user_uuid)
        .bind(actor.tenant_id.as_str())
        .execute(&state.db)
        .await
        .map_err(db_err)?;
    crate::realtime::disconnect_user(&id);

    let audit_actor = AuditActor::from_actor(&actor);
    audit::log(
        &state.db,
        Some(&audit_actor),
        "users.delete",
        "admin_user",
        Some(&id),
        &format!(
            "删除用户账号「{}」({})（历史登录与操作日志已保留）",
            cur_name, cur_username
        ),
        None,
        None,
    )
    .await;

    Ok(Json(json!({ "deleted": true, "id": id })))
}

/// GET /api/v1/users/:id/logs
pub async fn users_logs(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let is_admin = actor.scopes.iter().any(|s| s == "auth:admin");
    if !is_admin && actor.actor_id != id {
        return Err(ApiError::Forbidden(
            "仅超级管理员可查看其他用户的操作与登录日志".into(),
        ));
    }

    let limit = clamp_limit_i64(query_number(&q, "limit", 100.0), 1.0, 200.0);
    let mut binds: Vec<String> = vec![actor.tenant_id.as_str().to_string(), id.clone()];
    let mut wheres: Vec<String> = vec![
        "tenant_id = $1::uuid".to_string(),
        "actor_id = $2".to_string(),
    ];
    let category = q.get("category").map(|s| s.as_str()).unwrap_or("all");
    if category == "login" {
        wheres.push("action LIKE 'auth.%'".to_string());
    } else if category == "operation" {
        wheres.push("action NOT LIKE 'auth.%'".to_string());
    }
    if let Some(qraw) = q.get("q") {
        let t = qraw.trim();
        if !t.is_empty() {
            binds.push(format!("%{t}%"));
            let n = binds.len();
            wheres.push(format!(
                "(summary ILIKE ${n} OR action ILIKE ${n} OR COALESCE(ip, '') ILIKE ${n})"
            ));
        }
    }
    let limit_ph = binds.len() + 1;
    let sql = format!(
        "SELECT id, actor_type, actor_id, actor_label, action, resource_type, resource_id, summary, meta_json, ip, created_at
         FROM audit_logs
         WHERE {}
         ORDER BY created_at DESC
         LIMIT ${limit_ph}",
        wheres.join(" AND ")
    );
    let mut query = sqlx::query(&sql);
    for b in &binds {
        query = query.bind(b);
    }
    query = query.bind(limit);
    let rows = query.fetch_all(&state.db).await.map_err(db_err)?;

    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        items.push(audit_item_from_row(r)?);
    }
    Ok(Json(json!({ "items": items })))
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router() -> axum::Router<std::sync::Arc<crate::state::AppState>> {
    axum::Router::new()
        .route("/api/v1/audit", get(audit_list))
        .route("/api/v1/jobs", get(jobs_list))
        .route("/api/v1/jobs/{id}", get(jobs_get))
        .route("/api/v1/analytics/qa", get(analytics_qa))
        .route("/api/v1/analytics/gaps", get(analytics_gaps))
        .route("/api/v1/analytics/run-batch", post(analytics_run_batch))
        .route(
            "/api/v1/keywords",
            get(keywords_list).post(keywords_create),
        )
        .route("/api/v1/keywords/batch", post(keywords_batch))
        .route(
            "/api/v1/keywords/{id}",
            patch(keywords_update).delete(keywords_delete),
        )
        .route("/api/v1/users", get(users_list).post(users_create))
        .route(
            "/api/v1/users/{id}",
            patch(users_update).delete(users_delete),
        )
        .route(
            "/api/v1/users/{id}/reset-password",
            post(users_reset_password),
        )
        .route("/api/v1/users/{id}/logs", get(users_logs))
}
