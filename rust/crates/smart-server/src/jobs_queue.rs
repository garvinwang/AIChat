//! Durable async_jobs queue (task 4.4):
//! - endpoints enqueue rows (`status='queued'`)
//! - worker mode claims via `FOR UPDATE SKIP LOCKED`
//! - `setProgress` / heartbeat refresh `started_at` (reused as lease heartbeat, no schema change)
//! - sweeper requeues `running` rows whose heartbeat is older than the stale timeout

use crate::realtime;
use crate::state::AppState;
use crate::util::js_slice;
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct ClaimedJob {
    pub id: Uuid,
    pub tenant_id: String,
    pub job_type: String,
    pub payload: Value,
}

pub fn stale_timeout_secs() -> i64 {
    std::env::var("ASYNC_JOB_STALE_SEC")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(120)
}

pub fn heartbeat_secs() -> u64 {
    if let Some(v) = std::env::var("ASYNC_JOB_HEARTBEAT_SEC")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| *v >= 1)
    {
        return v;
    }
    let stale = stale_timeout_secs();
    ((stale / 3).max(1)) as u64
}

pub fn poll_interval_ms() -> u64 {
    std::env::var("ASYNC_JOB_POLL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| *v >= 10)
        .unwrap_or(250)
}

pub fn sweep_interval_secs() -> u64 {
    std::env::var("ASYNC_JOB_SWEEP_SEC")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(2)
}

/// Requeues stale `running` jobs (no heartbeat within `stale_secs`).
pub async fn requeue_stale_jobs(pool: &PgPool, stale_secs: i64) -> Result<u64, sqlx::Error> {
    let rows = sqlx::query(
        "UPDATE async_jobs
         SET status = 'queued',
             started_at = NULL,
             finished_at = NULL,
             progress_pct = 0,
             processed_items = 0,
             total_items = 0,
             error_message = NULL
         WHERE status = 'running'
           AND started_at IS NOT NULL
           AND started_at < NOW() - ($1::text || ' seconds')::interval
         RETURNING id, type, tenant_id",
    )
    .bind(stale_secs.to_string())
    .fetch_all(pool)
    .await?;
    for row in &rows {
        if let Ok(id) = row.try_get::<Uuid, _>("id") {
            let job_type: String = row.try_get("type").unwrap_or_default();
            let tenant_id: String = row
                .try_get::<Option<Uuid>, _>("tenant_id")
                .ok()
                .flatten()
                .map(|u| u.to_string())
                .unwrap_or_else(|| crate::tenant::platform_tenant_id().to_string());
            realtime::emit_job_updated(
                &id.to_string(),
                &tenant_id,
                json!({ "type": job_type, "status": "queued", "progressPct": 0 }),
            );
        }
    }
    Ok(rows.len() as u64)
}

/// Atomically claims one queued job using `FOR UPDATE SKIP LOCKED`.
pub async fn claim_next_job(pool: &PgPool) -> Result<Option<ClaimedJob>, sqlx::Error> {
    let row = sqlx::query(
        "UPDATE async_jobs
         SET status = 'running',
             started_at = NOW(),
             finished_at = NULL,
             progress_pct = 5,
             processed_items = 0,
             total_items = 0,
             error_message = NULL
         WHERE id = (
           SELECT id FROM async_jobs
           WHERE status = 'queued'
           ORDER BY created_at ASC, id ASC
           FOR UPDATE SKIP LOCKED
           LIMIT 1
         )
         RETURNING id, type, payload_json, tenant_id",
    )
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id: Uuid = row.try_get("id")?;
    let tenant_id: String = row
        .try_get::<Option<Uuid>, _>("tenant_id")
        .ok()
        .flatten()
        .map(|u| u.to_string())
        .unwrap_or_else(|| crate::tenant::platform_tenant_id().to_string());
    let job_type: String = row.try_get("type").unwrap_or_default();
    let payload: Value = row
        .try_get::<Option<Value>, _>("payload_json")
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}));
    realtime::emit_job_updated(
        &id.to_string(),
        &tenant_id,
        json!({ "type": job_type, "status": "running", "progressPct": 5 }),
    );
    Ok(Some(ClaimedJob {
        id,
        tenant_id,
        job_type,
        payload,
    }))
}

/// Progress reporter mirroring JobsService.setProgress; refreshes heartbeat (started_at).
pub async fn set_job_progress(
    pool: &PgPool,
    job_id: Uuid,
    tenant_id: &str,
    job_type: &str,
    processed: i64,
    total: i64,
) -> Result<(), sqlx::Error> {
    let pct = if total > 0 {
        (((processed as f64 / total as f64) * 100.0).round()).clamp(5.0, 99.0) as i32
    } else {
        50
    };
    let res = sqlx::query(
        "UPDATE async_jobs
         SET processed_items = $1, total_items = $2, progress_pct = $3, started_at = NOW()
         WHERE id = $4 AND status = 'running'",
    )
    .bind(processed as i32)
    .bind(total as i32)
    .bind(pct)
    .bind(job_id)
    .execute(pool)
    .await?;
    if res.rows_affected() > 0 {
        realtime::emit_job_updated(
            &job_id.to_string(),
            tenant_id,
            json!({
                "type": job_type,
                "status": "running",
                "progressPct": pct,
                "processedItems": processed,
                "totalItems": total,
            }),
        );
    }
    Ok(())
}

pub async fn finish_job_success(
    pool: &PgPool,
    job_id: Uuid,
    tenant_id: &str,
    job_type: &str,
    result: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE async_jobs
         SET status = 'succeeded', progress_pct = 100, result_json = $1::jsonb, finished_at = NOW()
         WHERE id = $2",
    )
    .bind(result.to_string())
    .bind(job_id)
    .execute(pool)
    .await?;
    realtime::emit_job_updated(
        &job_id.to_string(),
        tenant_id,
        json!({
            "type": job_type,
            "status": "succeeded",
            "progressPct": 100,
            "result": result,
        }),
    );
    Ok(())
}

pub async fn finish_job_failed(
    pool: &PgPool,
    job_id: Uuid,
    tenant_id: &str,
    job_type: &str,
    message: &str,
) -> Result<(), sqlx::Error> {
    let stored = js_slice(message, 1000);
    sqlx::query(
        "UPDATE async_jobs SET status = 'failed', error_message = $1, finished_at = NOW() WHERE id = $2",
    )
    .bind(&stored)
    .bind(job_id)
    .execute(pool)
    .await?;
    realtime::emit_job_updated(
        &job_id.to_string(),
        tenant_id,
        json!({
            "type": job_type,
            "status": "failed",
            "errorMessage": js_slice(message, 300),
        }),
    );
    Ok(())
}

fn spawn_heartbeat(pool: PgPool, job_id: Uuid) -> tokio::task::JoinHandle<()> {
    let secs = heartbeat_secs();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(secs));
        ticker.tick().await; // consume immediate tick
        loop {
            ticker.tick().await;
            let res = sqlx::query(
                "UPDATE async_jobs SET started_at = NOW() WHERE id = $1 AND status = 'running'",
            )
            .bind(job_id)
            .execute(&pool)
            .await;
            match res {
                Ok(done) => {
                    if done.rows_affected() == 0 {
                        break;
                    }
                }
                Err(_) => {}
            }
        }
    })
}

async fn dispatch_job(
    state: &Arc<AppState>,
    job_id: Uuid,
    job_type: &str,
    payload: &Value,
) -> Result<Value, String> {
    match job_type {
        "qa_batch" => crate::admin_core::execute_qa_batch_job(state, job_id, payload).await,
        "kb_reindex" => crate::admin_knowledge::execute_kb_reindex_job(state, job_id, payload).await,
        "faq_generate" => crate::admin_faq::execute_faq_generate_job(state, job_id, payload).await,
        "faq_mine" => crate::admin_faq::execute_faq_mine_job(state, job_id, payload).await,
        other => Err(format!("Unknown job type: {other}")),
    }
}

async fn execute_claimed_job(state: &Arc<AppState>, job: ClaimedJob) {
    let heartbeat = spawn_heartbeat(state.db.clone(), job.id);
    let st = state.clone();
    let jid = job.id;
    let typ = job.job_type.clone();
    let payload = job.payload.clone();
    let result = tokio::spawn(async move { dispatch_job(&st, jid, &typ, &payload).await })
        .await
        .unwrap_or_else(|err| Err(format!("job runner panicked: {err}")));
    heartbeat.abort();
    match result {
        Ok(value) => {
            if let Err(err) = finish_job_success(&state.db, job.id, &job.tenant_id, &job.job_type, value).await {
                tracing::error!(%err, job_id = %job.id, "finish job success update failed");
            }
        }
        Err(message) => {
            tracing::warn!(job_id = %job.id, job_type = %job.job_type, error = %message, "async job failed");
            if let Err(err) = finish_job_failed(&state.db, job.id, &job.tenant_id, &job.job_type, &message).await {
                tracing::error!(%err, job_id = %job.id, "finish job failed update failed");
            }
        }
    }
}

/// Worker main loop: sweep stale jobs + claim + execute.
pub async fn run_worker_loop(state: &Arc<AppState>) -> Result<(), sqlx::Error> {
    let stale = stale_timeout_secs();
    let hb = heartbeat_secs();
    let poll = poll_interval_ms();
    let sweep_every = Duration::from_secs(sweep_interval_secs());
    tracing::info!(
        stale_sec = stale,
        heartbeat_sec = hb,
        poll_ms = poll,
        sweep_sec = sweep_every.as_secs(),
        "async job worker loop started"
    );
    let mut last_sweep: Option<Instant> = None;
    loop {
        let should_sweep = match last_sweep {
            None => true,
            Some(t) => t.elapsed() >= sweep_every,
        };
        if should_sweep {
            match requeue_stale_jobs(&state.db, stale).await {
                Ok(n) if n > 0 => tracing::warn!(count = n, "requeued stale running async jobs"),
                Ok(_) => {}
                Err(err) => tracing::error!(%err, "sweep stale async jobs failed"),
            }
            last_sweep = Some(Instant::now());
        }
        match claim_next_job(&state.db).await {
            Ok(Some(job)) => {
                tracing::info!(job_id = %job.id, job_type = %job.job_type, "claimed async job");
                execute_claimed_job(state, job).await;
            }
            Ok(None) => {
                tokio::time::sleep(Duration::from_millis(poll)).await;
            }
            Err(err) => {
                tracing::error!(%err, "claim async job failed");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}
