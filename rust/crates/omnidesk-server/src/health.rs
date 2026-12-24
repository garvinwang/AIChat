use crate::state::AppState;
use crate::{ai_health, db, redis_client, storage};
use axum::{extract::State, Json};
use chrono::{SecondsFormat, Utc};
use serde::Serialize;
use std::sync::Arc;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Dependencies {
    pub postgres: &'static str,
    pub redis: &'static str,
    pub storage: &'static str,
    pub ai_engine: String,
    pub ai_engine_mode: String,
}

#[derive(Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub service: &'static str,
    pub timestamp: String,
    pub dependencies: Dependencies,
}

/// Mirrors `GET /api/health` from apps/api/src/modules/health.controller.ts.
pub async fn api_health(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    let storage_root = storage::resolve_root(&state.cfg.storage_dir);
    let pool = state.db.clone();
    let redis = state.redis.clone();
    let http = state.http.clone();
    let ai_url = state.cfg.ai_engine_url.clone();

    let (pg_ok, redis_ok, storage_ok, ai) = tokio::join!(
        db::ping(&pool),
        async {
            match redis {
                Some(mut conn) => redis_client::ping(&mut conn).await,
                None => false,
            }
        },
        storage::ping(&storage_root),
        ai_health::check(&http, &ai_url),
    );

    let ok = pg_ok && redis_ok && storage_ok;
    Json(HealthResponse {
        status: if ok { "ok" } else { "degraded" },
        service: "omnidesk-api",
        timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        dependencies: Dependencies {
            postgres: if pg_ok { "ok" } else { "error" },
            redis: if redis_ok { "ok" } else { "error" },
            storage: if storage_ok { "ok" } else { "error" },
            ai_engine: ai.status,
            ai_engine_mode: ai.mode.unwrap_or_else(|| "unknown".to_string()),
        },
    })
}
