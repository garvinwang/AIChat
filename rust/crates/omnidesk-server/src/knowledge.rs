//! Port of POST /api/v1/knowledge/search
//! (apps/api/src/modules/knowledge.controller.ts lines 2014-2076).

use crate::ai_client;
use crate::auth::require_auth;
use crate::error::ApiError;
use crate::migrate::DEFAULT_TENANT_ID;
use crate::state::AppState;
use crate::util::{js_len, js_num_value, js_string, js_truthy};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::HeaderMap;
use axum::Json;
use serde_json::{json, Map, Value};
use sqlx::Row;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

struct SearchParams {
    query: String,
    site_id: Option<String>,
    audience: Option<String>,
    top_k: f64,
}

fn invalid_search() -> ApiError {
    ApiError::BadRequest("Invalid search payload".into())
}

fn parse_search_body(body: &Bytes) -> Result<SearchParams, ApiError> {
    let val: Value = serde_json::from_slice(body).map_err(|_| invalid_search())?;
    let obj = val.as_object().ok_or_else(invalid_search)?;

    let query = match obj.get("query") {
        Some(Value::String(s)) => s.clone(),
        _ => return Err(invalid_search()),
    };
    let query_len = js_len(&query);
    if query_len < 1 || query_len > 500 {
        return Err(invalid_search());
    }

    let site_id = match obj.get("siteId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(invalid_search()),
    };
    // Node: siteId && siteId !== 'all' ? siteId : undefined
    let site_filter = site_id.filter(|s| !s.is_empty() && s != "all");

    let audience = match obj.get("audience") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if ["public", "authenticated", "vip"].contains(&s.as_str()) => {
            Some(s.clone())
        }
        Some(_) => return Err(invalid_search()),
    };

    let top_k = match obj.get("topK") {
        None => 5.0,
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if (1.0..=20.0).contains(&f) => f,
            _ => return Err(invalid_search()),
        },
        Some(_) => return Err(invalid_search()),
    };

    Ok(SearchParams {
        query,
        site_id: site_filter,
        audience,
        top_k,
    })
}

/// POST /api/v1/knowledge/search
pub async fn knowledge_search_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = peer.ip().to_string();
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let p = parse_search_body(&body)?;

    // 1) Delegate to Python AI engine /v1/rag/search.
    let mut payload = Map::new();
    payload.insert("tenantId".into(), json!(DEFAULT_TENANT_ID));
    payload.insert("query".into(), json!(p.query));
    if let Some(sid) = &p.site_id {
        payload.insert("siteId".into(), json!(sid));
    }
    if let Some(aud) = &p.audience {
        payload.insert("audience".into(), json!(aud));
    }
    payload.insert("topK".into(), json!(p.top_k));

    if let Some(data) = ai_client::hybrid_search(
        &state.http,
        &state.cfg.ai_engine_url,
        &state.cfg.internal_api_token,
        &Value::Object(payload),
    )
    .await
    {
        if let Some(items) = data.get("items").and_then(|v| v.as_array()) {
            if !items.is_empty() {
                let engine = if js_truthy(data.get("engine")) {
                    js_string(data.get("engine"))
                } else {
                    "ai-engine-hybrid".to_string()
                };
                return Ok(Json(json!({
                    "query": p.query,
                    "engine": engine,
                    "items": items,
                })));
            }
        }
    }

    // 2) Fallback SQL search (mirrors knowledge.controller.ts lines 2029-2075).
    let aud_public = p.audience.as_deref() == Some("public");
    let top_k = p.top_k as i64;
    let rows = if let Some(site_id) = &p.site_id {
        let mut filters: Vec<&str> = vec![
            "kc.tenant_id = $1::uuid",
            "($3::uuid = ANY(kc.site_ids) OR cardinality(kc.site_ids) = 0)",
        ];
        if aud_public {
            filters.push("kc.audience = 'public'");
        }
        let sql = format!(
            "SELECT
               kc.id AS chunk_id,
               kc.source_id,
               ks.title AS source_title,
               kc.site_ids,
               kc.audience,
               kc.content,
               GREATEST(
                 ts_rank(kc.tsv, plainto_tsquery('simple', $2)),
                 similarity(kc.content, $2),
                 CASE WHEN kc.content ILIKE '%' || $2 || '%' THEN 0.85 ELSE 0 END
               )::float8 AS score
             FROM knowledge_chunks kc
             JOIN knowledge_sources ks ON ks.id = kc.source_id
             WHERE {}
             ORDER BY score DESC, kc.created_at DESC
             LIMIT $4",
            filters.join(" AND ")
        );
        sqlx::query(&sql)
            .bind(DEFAULT_TENANT_ID)
            .bind(&p.query)
            .bind(site_id)
            .bind(top_k)
            .fetch_all(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?
    } else {
        let mut filters: Vec<&str> = vec!["kc.tenant_id = $1::uuid"];
        if aud_public {
            filters.push("kc.audience = 'public'");
        }
        let sql = format!(
            "SELECT
               kc.id AS chunk_id,
               kc.source_id,
               ks.title AS source_title,
               kc.site_ids,
               kc.audience,
               kc.content,
               GREATEST(
                 ts_rank(kc.tsv, plainto_tsquery('simple', $2)),
                 similarity(kc.content, $2),
                 CASE WHEN kc.content ILIKE '%' || $2 || '%' THEN 0.85 ELSE 0 END
               )::float8 AS score
             FROM knowledge_chunks kc
             JOIN knowledge_sources ks ON ks.id = kc.source_id
             WHERE {}
             ORDER BY score DESC, kc.created_at DESC
             LIMIT $3",
            filters.join(" AND ")
        );
        sqlx::query(&sql)
            .bind(DEFAULT_TENANT_ID)
            .bind(&p.query)
            .bind(top_k)
            .fetch_all(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?
    };

    let mut items: Vec<Value> = Vec::new();
    for r in &rows {
        let chunk_id: Uuid = r.try_get("chunk_id").unwrap_or_default();
        let source_id: Uuid = r.try_get("source_id").unwrap_or_default();
        let source_title: String = r.try_get("source_title").unwrap_or_default();
        let site_ids: Vec<Uuid> = r.try_get("site_ids").unwrap_or_default();
        let audience: String = r.try_get("audience").unwrap_or_default();
        let content: String = r.try_get("content").unwrap_or_default();
        let score_raw: f64 = r.try_get("score").unwrap_or(0.0);
        let base = if score_raw == 0.0 { 0.55 } else { score_raw };
        let s = base.clamp(0.42, 0.99);
        let score = round2(s);
        let bm25 = round2((s * 0.96).min(0.98));
        let vector = round2((s * 0.98).min(0.98));
        items.push(json!({
            "chunkId": chunk_id.to_string(),
            "sourceId": source_id.to_string(),
            "sourceTitle": source_title,
            "siteIds": site_ids.iter().map(|u| u.to_string()).collect::<Vec<_>>(),
            "audience": audience,
            "content": content,
            "score": js_num_value(score),
            "bm25Score": js_num_value(bm25),
            "vectorScore": js_num_value(vector),
        }));
    }

    Ok(Json(json!({
        "query": p.query,
        "engine": "postgres-fallback",
        "items": items,
    })))
}

#[cfg(test)]
mod tests {
    use super::round2;

    #[test]
    fn rounds_to_two_decimals() {
        assert_eq!(round2(0.851), 0.85);
        assert_eq!(round2(0.996), 1.0);
        assert_eq!(round2(0.424), 0.42);
    }
}
