//! Port of apps/api/src/common/audit.service.ts.

use crate::tenant::platform_tenant_id;
use serde_json::{json, Value};
use sqlx::PgPool;

#[derive(Debug, Clone, Default)]
pub struct AuditActor {
    pub actor_type: Option<String>,
    pub actor_id: Option<String>,
    pub actor_label: Option<String>,
    pub tenant_id: Option<String>,
    pub ip: Option<String>,
}

impl AuditActor {
    pub fn from_actor(a: &crate::auth::Actor) -> Self {
        Self {
            actor_type: Some(a.actor_type.clone()),
            actor_id: Some(a.actor_id.clone()),
            actor_label: Some(a.actor_label.clone()),
            tenant_id: Some(a.tenant_id.clone()),
            ip: Some(a.ip.clone()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn log(
    pool: &PgPool,
    actor: Option<&AuditActor>,
    action: &str,
    resource_type: &str,
    resource_id: Option<&str>,
    summary: &str,
    meta: Option<&Value>,
    ip: Option<&str>,
) {
    let tenant_id = actor
        .and_then(|a| a.tenant_id.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| platform_tenant_id());
    let actor_type = actor
        .and_then(|a| a.actor_type.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or("system");
    let actor_id = actor.and_then(|a| a.actor_id.as_deref());
    let actor_label = actor
        .and_then(|a| a.actor_label.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or("system");
    let ip_val = ip
        .map(|s| s.to_string())
        .or_else(|| actor.and_then(|a| a.ip.clone()));
    let meta_json = meta.cloned().unwrap_or_else(|| json!({})).to_string();
    let res = sqlx::query(
        "INSERT INTO audit_logs (
           tenant_id, actor_type, actor_id, actor_label, action, resource_type, resource_id, summary, meta_json, ip
         ) VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, $8, $9::jsonb, $10)",
    )
    .bind(tenant_id)
    .bind(actor_type)
    .bind(actor_id)
    .bind(actor_label)
    .bind(action)
    .bind(resource_type)
    .bind(resource_id)
    .bind(summary)
    .bind(meta_json)
    .bind(ip_val)
    .execute(pool)
    .await;
    if let Err(err) = res {
        eprintln!("[smart-audit] Failed to write audit log: {err}");
    }
}
