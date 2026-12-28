//! Port of apps/api/src/common/auth.guard.ts (JWT admin / CLI device token / dev bypass).
//! P1 only needs `@RequireScopes('read')`; full auth migration is task 4.1.

use crate::crypto::{sha256_hex, Crypto};
use crate::error::ApiError;
use crate::state::AppState;
use axum::extract::ConnectInfo;
use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use sqlx::Row;
use std::collections::HashMap;
use std::net::SocketAddr;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct Actor {
    pub actor_type: String,
    pub actor_id: String,
    pub actor_label: String,
    pub role: String,
    pub scopes: Vec<String>,
    pub tenant_id: String,
    /// Tenant kind: `platform` or `customer`.
    pub tenant_kind: String,
    pub must_change_password: bool,
    pub username: Option<String>,
    pub device_id: Option<String>,
    pub ip: String,
}

pub fn role_to_scopes(role: &str) -> Vec<String> {
    let list: &[&str] = match role {
        "super_admin" => &["read", "ops:write", "auth:admin"],
        "ops" => &["read", "ops:write"],
        "agent" => &["read", "ops:write"],
        "tenant_owner" => &["read", "ops:write", "auth:admin", "billing"],
        "tenant_agent" => &["read", "ops:write"],
        _ => &["read", "ops:write"],
    };
    list.iter().map(|s| s.to_string()).collect()
}

/// JS `decodeURIComponent` best-effort (invalid sequences stay as-is).
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub(crate) fn parse_cookie_header(header: Option<&str>) -> HashMap<String, String> {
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
        let val = percent_decode(&val);
        map.insert(key, val);
    }
    map
}

/// First matching `name=value` cookie (mirrors the logout regex `(?:^|;\s*)name=([^;]+)`).
pub fn raw_cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let header = headers.get("cookie").and_then(|v| v.to_str().ok())?;
    let prefix = format!("{name}=");
    for part in header.split(';') {
        let trimmed = part.trim_start();
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            if !rest.is_empty() {
                return Some(percent_decode(rest));
            }
        }
    }
    None
}

/// Port of auth.guard.ts `extractClientIp`: x-forwarded-for first hop, else socket IP.
pub fn client_ip(headers: &HeaderMap, peer: &SocketAddr) -> String {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if !xff.trim().is_empty() {
            return xff.split(',').next().unwrap_or("").trim().to_string();
        }
    }
    peer.ip().to_string()
}

pub fn state_crypto(state: &AppState) -> Crypto {
    let cfg = &state.cfg;
    Crypto::new(
        cfg.master_key,
        &cfg.jwt_secret,
        &Crypto::resolve_sync_secret(&cfg.jwt_secret),
    )
}

/// Redis fixed-window rate limit matching RedisService.checkRateLimit.
pub async fn check_rate_limit(
    state: &AppState,
    key: &str,
    limit: i64,
    window_sec: u64,
) -> Result<bool, ApiError> {
    let Some(mut conn) = state.redis.clone() else {
        return Err(ApiError::Internal("Redis connection unavailable".into()));
    };
    let bucket_key = format!("ratelimit:{key}");
    let count: i64 = redis::cmd("INCR")
        .arg(&bucket_key)
        .query_async(&mut conn)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if count == 1 {
        let _: Result<i64, _> = redis::cmd("EXPIRE")
            .arg(&bucket_key)
            .arg(window_sec)
            .query_async(&mut conn)
            .await;
    }
    Ok(count <= limit)
}

pub fn peer_of(info: &ConnectInfo<SocketAddr>) -> SocketAddr {
    info.0
}

fn assert_scopes(granted: &[String], required: &[&str]) -> Result<(), ApiError> {
    for s in required {
        if !granted.iter().any(|g| g == s) {
            return Err(ApiError::Forbidden(format!("缺少必要权限域: {s}")));
        }
    }
    Ok(())
}

/// Platform operations authorization: real admin account, active, password already
/// changed, platform tenant, role `super_admin` or `ops`.
pub async fn require_platform_ops(
    state: &AppState,
    headers: &HeaderMap,
    required_scopes: &[&str],
    ip: &str,
) -> Result<Actor, ApiError> {
    let actor = require_auth(state, headers, required_scopes, ip).await?;
    if !crate::tenant::is_platform_ops(&actor) {
        return Err(ApiError::Forbidden(
            "该操作仅平台运营管理员可执行".into(),
        ));
    }
    Ok(actor)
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

    // 1. CLI device tokens are retired: they no longer constitute any identity.
    if bearer.starts_with("omd_dev_") {
        return Err(ApiError::Unauthorized(
            "CLI 设备令牌已停用，请使用管理台账号登录".into(),
        ));
    }

    // 2. Admin JWT (Bearer or HttpOnly cookie smart_session)
    let cookies = parse_cookie_header(headers.get("cookie").and_then(|v| v.to_str().ok()));
    let jwt_token = if !bearer.is_empty() {
        bearer.clone()
    } else {
        cookies.get("smart_session").cloned().unwrap_or_default()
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
                "SELECT u.id, u.tenant_id, u.username, u.name, u.role, u.status,
                        u.password_updated_at, u.must_change_password,
                        t.kind AS tenant_kind
                 FROM admin_users u
                 JOIN tenants t ON t.id = u.tenant_id
                 WHERE u.id = $1::uuid",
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
                    let must_change: bool = user
                        .try_get::<Option<bool>, _>("must_change_password")
                        .ok()
                        .flatten()
                        .unwrap_or(false);
                    // Forced password change: only routes with no required scope
                    // (/auth/me, /auth/password) are allowed until the password is changed.
                    if must_change && !required_scopes.is_empty() {
                        return Err(ApiError::Coded {
                            status: axum::http::StatusCode::FORBIDDEN,
                            code: "PASSWORD_CHANGE_REQUIRED".into(),
                            message: "首次登录须先修改初始密码".into(),
                        });
                    }
                    assert_scopes(&scopes, required_scopes)?;
                    let id: Uuid = user
                        .try_get("id")
                        .map_err(|e| ApiError::Internal(e.to_string()))?;
                    let tenant_id: Uuid = user
                        .try_get("tenant_id")
                        .map_err(|e| ApiError::Internal(e.to_string()))?;
                    let tenant_kind: String = user
                        .try_get::<Option<String>, _>("tenant_kind")
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| "customer".to_string());
                    return Ok(Actor {
                        actor_type: "admin".into(),
                        actor_id: id.to_string(),
                        actor_label: user.try_get::<String, _>("name").unwrap_or_default(),
                        role,
                        scopes,
                        tenant_id: tenant_id.to_string(),
                        tenant_kind,
                        must_change_password: must_change,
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
            tenant_id: crate::tenant::platform_tenant_id().into(),
            tenant_kind: "platform".into(),
            must_change_password: false,
            username: Some(
                std::env::var("ADMIN_INIT_USERNAME").unwrap_or_else(|_| "admin".to_string()),
            ),
            device_id: None,
            ip: ip.to_string(),
        });
    }

    Err(ApiError::Unauthorized(
        "请先登录客服管理后台".into(),
    ))
}
