//! Port of apps/api/src/common/auth.guard.ts (JWT admin / CLI device token / dev bypass).
//! P1 only needs `@RequireScopes('read')`; full auth migration is task 4.1.

use crate::crypto::{sha256_hex, Crypto};
use crate::error::ApiError;
use crate::state::AppState;
use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use sqlx::Row;
use std::collections::HashMap;
use uuid::Uuid;

pub const DEFAULT_TENANT_ID: &str = "11111111-1111-4111-8111-111111111111";

#[derive(Debug, Clone)]
pub struct Actor {
    pub actor_type: String,
    pub actor_id: String,
    pub actor_label: String,
    pub role: String,
    pub scopes: Vec<String>,
    pub tenant_id: String,
    pub username: Option<String>,
    pub device_id: Option<String>,
    pub ip: String,
}

pub fn role_to_scopes(role: &str) -> Vec<String> {
    let list: &[&str] = match role {
        "super_admin" => &["read", "ops:write", "web:deploy", "auth:admin"],
        "ops" => &["read", "ops:write", "web:deploy"],
        _ => &["read", "ops:write"],
    };
    list.iter().map(|s| s.to_string()).collect()
}

fn parse_cookie_header(header: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(header) = header else {
        return map;
    };
    for part in header.split(';') {
        let Some(idx) = part.find('=') else { continue };
        if idx == 0 {
            continue;
        }
        let key = part[..idx].trim().to_string();
        let val = part[idx + 1..].trim().to_string();
        // decodeURIComponent best-effort (tokens contain only url-safe chars)
        let val = val.replace("%3D", "=").replace("%2B", "+").replace("%2F", "/");
        map.insert(key, val);
    }
    map
}

fn assert_scopes(granted: &[String], required: &[&str]) -> Result<(), ApiError> {
    for s in required {
        if !granted.iter().any(|g| g == s) {
            return Err(ApiError::Forbidden(format!("缺少必要权限域: {s}")));
        }
    }
    Ok(())
}

/// Mirrors AuthGuard.canActivate() for a route requiring `required_scopes`.
pub async fn require_auth(
    state: &AppState,
    headers: &HeaderMap,
    required_scopes: &[&str],
    ip: &str,
) -> Result<Actor, ApiError> {
    let auth_header = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let bearer = auth_header
        .strip_prefix("Bearer ")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    // 1. CLI Device Token (omd_dev_...)
    if bearer.starts_with("omd_dev_") {
        let token_hash = sha256_hex(bearer.as_bytes());
        if let Some(mut redis) = state.redis.clone() {
            let revoked: Option<String> = redis::cmd("GET")
                .arg(format!("cli:revoked:{token_hash}"))
                .query_async(&mut redis)
                .await
                .ok()
                .flatten();
            if revoked.is_some() {
                return Err(ApiError::Unauthorized(
                    "CLI 设备令牌已被吊销，请重新执行 omnidesk auth login".into(),
                ));
            }
        }
        let row = sqlx::query(
            "SELECT id, tenant_id, name, scopes, status FROM cli_devices WHERE token_hash = $1",
        )
        .bind(&token_hash)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
        let Some(row) = row else {
            return Err(ApiError::Unauthorized("CLI 设备令牌无效或已吊销".into()));
        };
        let status: Option<String> = row.try_get("status").ok();
        if status.as_deref() != Some("active") {
            return Err(ApiError::Unauthorized("CLI 设备令牌无效或已吊销".into()));
        }
        let scopes: Vec<String> = row
            .try_get::<Option<Vec<String>>, _>("scopes")
            .ok()
            .flatten()
            .unwrap_or_default();
        assert_scopes(&scopes, required_scopes)?;

        let id: Uuid = row.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
        let name: String = row.try_get("name").unwrap_or_default();
        let tenant_id: Uuid = row
            .try_get("tenant_id")
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        let actor = Actor {
            actor_type: "cli_device".into(),
            actor_id: id.to_string(),
            actor_label: format!("CLI:{name}"),
            role: "cli".into(),
            scopes,
            tenant_id: tenant_id.to_string(),
            username: None,
            device_id: Some(id.to_string()),
            ip: ip.to_string(),
        };
        // Non-blocking last_used update.
        let pool = state.db.clone();
        let ip_owned = ip.to_string();
        tokio::spawn(async move {
            let _ = sqlx::query(
                "UPDATE cli_devices SET last_used_at = NOW(), last_ip = $1 WHERE id = $2",
            )
            .bind(ip_owned)
            .bind(id)
            .execute(&pool)
            .await;
        });
        return Ok(actor);
    }

    // 2. Admin JWT (Bearer or HttpOnly cookie omnidesk_session)
    let cookies = parse_cookie_header(headers.get("cookie").and_then(|v| v.to_str().ok()));
    let jwt_token = if !bearer.is_empty() {
        bearer.clone()
    } else {
        cookies.get("omnidesk_session").cloned().unwrap_or_default()
    };
    if !jwt_token.is_empty() {
        let cfg = &state.cfg;
        let crypto = Crypto::new(
            cfg.master_key,
            &cfg.jwt_secret,
            &Crypto::resolve_sync_secret(&cfg.jwt_secret),
        );
        if let Some(payload) = crypto.verify_jwt(&jwt_token) {
            let row = sqlx::query(
                "SELECT id, tenant_id, username, name, role, status, password_updated_at FROM admin_users WHERE id = $1::uuid",
            )
            .bind(&payload.sub)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
            if let Some(user) = row {
                let status: Option<String> = user.try_get("status").ok();
                if status.as_deref() == Some("active") {
                    let pwd_changed: Option<DateTime<Utc>> = user
                        .try_get::<Option<DateTime<Utc>>, _>("password_updated_at")
                        .ok()
                        .flatten();
                    if let Some(p) = pwd_changed {
                        let pwd_changed_sec = p.timestamp();
                        if payload.iat < pwd_changed_sec {
                            return Err(ApiError::Unauthorized(
                                "密码已变更，请使用新密码重新登录".into(),
                            ));
                        }
                    }
                    let role: String = user.try_get("role").unwrap_or_default();
                    let scopes = role_to_scopes(&role);
                    assert_scopes(&scopes, required_scopes)?;
                    let id: Uuid = user
                        .try_get("id")
                        .map_err(|e| ApiError::Internal(e.to_string()))?;
                    let tenant_id: Uuid = user
                        .try_get("tenant_id")
                        .map_err(|e| ApiError::Internal(e.to_string()))?;
                    return Ok(Actor {
                        actor_type: "admin".into(),
                        actor_id: id.to_string(),
                        actor_label: user.try_get::<String, _>("name").unwrap_or_default(),
                        role,
                        scopes,
                        tenant_id: tenant_id.to_string(),
                        username: user.try_get::<Option<String>, _>("username").ok().flatten(),
                        device_id: None,
                        ip: ip.to_string(),
                    });
                }
            }
        }
        return Err(ApiError::Unauthorized(
            "登录状态已过期，请重新登录".into(),
        ));
    }

    // 3. Explicit local dev bypass (strictly forbidden in production)
    if std::env::var("AUTH_DEV_BYPASS").as_deref() == Ok("true")
        && state.cfg.node_env != "production"
    {
        return Ok(Actor {
            actor_type: "admin".into(),
            actor_id: "dev-bypass".into(),
            actor_label: "本地开发管理员".into(),
            role: "super_admin".into(),
            scopes: role_to_scopes("super_admin"),
            tenant_id: DEFAULT_TENANT_ID.into(),
            username: Some(
                std::env::var("ADMIN_INIT_USERNAME").unwrap_or_else(|_| "admin".to_string()),
            ),
            device_id: None,
            ip: ip.to_string(),
        });
    }

    Err(ApiError::Unauthorized(
        "请先登录客服系统（AIChat）管理后台或使用有效的 CLI 设备令牌".into(),
    ))
}
