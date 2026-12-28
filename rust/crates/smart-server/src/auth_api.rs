//! Port of apps/api/src/modules/auth.controller.ts:
//! POST /api/v1/auth/login, POST /api/v1/auth/logout, GET /api/v1/auth/me,
//! PATCH /api/v1/auth/password.

use crate::audit::{self, AuditActor};
use crate::auth::{
    check_rate_limit, client_ip, raw_cookie_value, require_auth, state_crypto, Actor,
};
use crate::crypto::{hash_password, verify_password};
use crate::error::ApiError;
use crate::state::AppState;
use crate::util::{iso_utc, js_slice};
use crate::validation::{parse_object, string_field, ZodErrors};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::header::SET_COOKIE;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use sqlx::Row;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

const SESSION_COOKIE: &str = "smart_session";
const SESSION_MAX_AGE_SEC: i64 = 7 * 24 * 60 * 60;

fn parse_json_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

pub fn session_cookie(token: &str, is_prod: bool) -> String {
    let expires = (Utc::now() + Duration::seconds(SESSION_MAX_AGE_SEC))
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    let mut c = format!(
        "{SESSION_COOKIE}={token}; Max-Age={SESSION_MAX_AGE_SEC}; Path=/; Expires={expires}; HttpOnly"
    );
    if is_prod {
        c.push_str("; Secure");
    }
    c.push_str("; SameSite=Lax");
    c
}

pub fn clear_session_cookie() -> String {
    format!("{SESSION_COOKIE}=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT")
}

fn json_with_cookie(body: Value, cookie: Option<String>) -> Response {
    let mut resp = Json(body).into_response();
    if let Some(c) = cookie {
        if let Ok(v) = axum::http::HeaderValue::from_str(&c) {
            resp.headers_mut().insert(SET_COOKIE, v);
        }
    }
    resp
}

fn parse_login_body(v: &Value) -> Result<(String, String), ZodErrors> {
    let mut errs = ZodErrors::default();
    if let Some(obj) = parse_object(v, &mut errs) {
        let username = string_field(
            obj,
            "username",
            true,
            true,
            Some((1, Some("请输入登录用户名"))),
            Some((80, None)),
            &mut errs,
        );
        let password = string_field(
            obj,
            "password",
            true,
            false,
            Some((4, Some("密码长度至少为 4 位"))),
            Some((128, None)),
            &mut errs,
        );
        if errs.ok() {
            return Ok((username.unwrap_or_default(), password.unwrap_or_default()));
        }
    }
    Err(errs)
}

fn parse_change_password_body(v: &Value) -> Result<(String, String), ZodErrors> {
    // Compatibility shim: the bundled CLI (`smart auth password --current ... --new ...`)
    // sends `currentPassword`, while the legacy Nest contract uses `oldPassword`.
    let normalized;
    let v = match v {
        Value::Object(map)
            if !map.contains_key("oldPassword") && map.contains_key("currentPassword") =>
        {
            let mut m = map.clone();
            if let Some(cur) = m.remove("currentPassword") {
                m.insert("oldPassword".to_string(), cur);
            }
            normalized = Value::Object(m);
            &normalized
        }
        other => other,
    };
    let mut errs = ZodErrors::default();
    if let Some(obj) = parse_object(v, &mut errs) {
        let old_password = string_field(
            obj,
            "oldPassword",
            true,
            false,
            Some((4, Some("请输入当前密码"))),
            None,
            &mut errs,
        );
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
            return Ok((
                old_password.unwrap_or_default(),
                new_password.unwrap_or_default(),
            ));
        }
    }
    Err(errs)
}

fn actor_json(actor: &Actor) -> Value {
    json!({
        "actorType": actor.actor_type,
        "id": actor.actor_id,
        "username": actor
            .username
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
        "name": actor.actor_label,
        "role": actor.role,
        "scopes": actor.scopes,
    })
}

/// POST /api/v1/auth/login
pub async fn login(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let value = parse_json_body(&body)?;
    let (username_raw, password) = match parse_login_body(&value) {
        Ok(v) => v,
        Err(errs) => {
            return Err(ApiError::BadRequest(
                errs.first_message()
                    .unwrap_or_else(|| "请输入有效的用户名和密码".into()),
            ))
        }
    };
    let username = username_raw.trim().to_lowercase();
    let ip = client_ip(&headers, &peer);

    if !check_rate_limit(&state, &format!("login:{ip}:{username}"), 12, 300).await? {
        return Err(ApiError::TooManyRequests(
            "登录尝试过于频繁，请 5 分钟后再试".into(),
        ));
    }

    let row = sqlx::query(
        "SELECT id, tenant_id, username, name, password_hash, role, status
         FROM admin_users
         WHERE LOWER(username) = $1
         LIMIT 1",
    )
    .bind(&username)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let user_agent: String = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(|s| js_slice(s, 180))
        .unwrap_or_default();

    let user = match row {
        None => None,
        Some(r) => {
            let id: Uuid = r.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
            let tenant_id: Uuid = r
                .try_get("tenant_id")
                .map_err(|e| ApiError::Internal(e.to_string()))?;
            let username_db: String = r.try_get("username").unwrap_or_default();
            let name: String = r.try_get("name").unwrap_or_default();
            let password_hash: String = r.try_get("password_hash").unwrap_or_default();
            let role: String = r.try_get("role").unwrap_or_default();
            let status: String = r.try_get("status").unwrap_or_default();
            Some((id, tenant_id, username_db, name, password_hash, role, status))
        }
    };

    let ok = match &user {
        Some((_, _, _, _, hash, _, status)) => {
            status == "active" && verify_password(&password, hash)
        }
        None => false,
    };
    if !ok {
        if let Some((id, tenant_id, username_db, name, _, _, status)) = &user {
            let reason = if status != "active" { "账号已停用" } else { "密码错误" };
            let actor = AuditActor {
                actor_type: Some("admin".into()),
                actor_id: Some(id.to_string()),
                actor_label: Some(name.clone()),
                tenant_id: Some(tenant_id.to_string()),
                ip: Some(ip.clone()),
            };
            let meta = json!({
                "result": "failed",
                "reason": reason,
                "username": username_db,
                "userAgent": user_agent,
            });
            audit::log(
                &state.db,
                Some(&actor),
                "auth.login_failed",
                "admin_user",
                Some(&id.to_string()),
                &format!("用户 {username_db} 登录失败（{reason}）"),
                Some(&meta),
                None,
            )
            .await;
        }
        let msg = if user.as_ref().map(|u| u.6.as_str()) == Some("disabled") {
            "该账号已被停用，请联系管理员"
        } else {
            "用户名或密码错误"
        };
        return Err(ApiError::Unauthorized(msg.into()));
    }

    let (id, tenant_id, username_db, name, _, role, _) = user.unwrap();
    let id_str = id.to_string();
    sqlx::query("UPDATE admin_users SET last_login_at = NOW() WHERE id = $1")
        .bind(id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    let crypto = state_crypto(&state);
    let token = crypto.sign_admin_jwt(
        &id_str,
        &username_db,
        &name,
        &role,
        &tenant_id.to_string(),
        SESSION_MAX_AGE_SEC,
    );
    let cookie = session_cookie(&token, state.cfg.node_env == "production");

    let actor = AuditActor {
        actor_type: Some("admin".into()),
        actor_id: Some(id_str.clone()),
        actor_label: Some(name.clone()),
        tenant_id: Some(tenant_id.to_string()),
        ip: Some(ip.clone()),
    };
    let meta = json!({
        "result": "success",
        "username": username_db,
        "role": role,
        "userAgent": user_agent,
    });
    audit::log(
        &state.db,
        Some(&actor),
        "auth.login",
        "admin_user",
        Some(&id_str),
        &format!("用户 {username_db} 成功登录管理后台"),
        Some(&meta),
        None,
    )
    .await;

    let scopes = crate::auth::role_to_scopes(&role);
    let body = json!({
        "token": token,
        "user": {
            "id": id_str,
            "username": username_db,
            "name": name,
            "role": role,
            "scopes": scopes,
        }
    });
    Ok(json_with_cookie(body, Some(cookie)))
}

/// POST /api/v1/auth/logout (public)
pub async fn logout(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let auth_header = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let bearer = auth_header
        .strip_prefix("Bearer ")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let jwt_token = if !bearer.is_empty() {
        bearer
    } else {
        raw_cookie_value(&headers, SESSION_COOKIE).unwrap_or_default()
    };
    if !jwt_token.is_empty() {
        let crypto = state_crypto(&state);
        if let Some(payload) = crypto.verify_jwt(&jwt_token) {
            let ip = client_ip(&headers, &peer);
            let actor = AuditActor {
                actor_type: Some("admin".into()),
                actor_id: Some(payload.sub.clone()),
                actor_label: Some(payload.name.clone()),
                tenant_id: Some(payload.tenant_id.clone()),
                ip: Some(ip),
            };
            let who = if !payload.username.is_empty() {
                payload.username.clone()
            } else {
                payload.name.clone()
            };
            audit::log(
                &state.db,
                Some(&actor),
                "auth.logout",
                "admin_user",
                Some(&payload.sub),
                &format!("用户 {who} 退出管理后台"),
                None,
                None,
            )
            .await;
        }
    }
    Ok(json_with_cookie(
        json!({ "ok": true }),
        Some(clear_session_cookie()),
    ))
}

/// GET /api/v1/auth/me
pub async fn me(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &[], &ip).await?;
    let mut out = actor_json(&actor);
    out["mustChangePassword"] = json!(actor.must_change_password);
    let tenant_row = sqlx::query("SELECT name, kind FROM tenants WHERE id = $1::uuid")
        .bind(&actor.tenant_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let (tenant_name, tenant_kind) = match tenant_row {
        Some(r) => (
            r.try_get::<Option<String>, _>("name").ok().flatten().unwrap_or_default(),
            r.try_get::<Option<String>, _>("kind").ok().flatten().unwrap_or_else(|| "customer".into()),
        ),
        None => (String::new(), "customer".to_string()),
    };
    out["tenant"] = json!({
        "id": actor.tenant_id,
        "kind": tenant_kind,
        "name": tenant_name,
    });
    if tenant_kind == "customer" {
        let billing = crate::billing::evaluate_service_status(&state.db, &actor.tenant_id).await;
        let warning: String = if billing != "ok" {
            "critical".to_string()
        } else if let Ok(summary) = crate::billing::billing_summary(&state.db, &actor.tenant_id).await {
            summary
                .get("warningLevel")
                .and_then(|v| v.as_str())
                .unwrap_or("none")
                .to_string()
        } else {
            "none".to_string()
        };
        out["billingStatus"] = json!(billing);
        out["billingWarning"] = json!(warning);
    }
    Ok(Json(json!({ "actor": out })))
}

/// PATCH /api/v1/auth/password
pub async fn change_password(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &[], &ip).await?;
    if actor.actor_type != "admin" || actor.actor_id == "dev-bypass" {
        return Err(ApiError::Unauthorized("仅已登录用户可修改密码".into()));
    }
    let value = parse_json_body(&body)?;
    let (old_password, new_password) = match parse_change_password_body(&value) {
        Ok(v) => v,
        Err(errs) => {
            return Err(ApiError::BadRequest(
                errs.first_message()
                    .unwrap_or_else(|| "密码格式不符合要求".into()),
            ))
        }
    };
    if new_password == old_password {
        return Err(ApiError::BadRequest("新密码不能与当前密码相同".into()));
    }

    let row = sqlx::query(
        "SELECT id, tenant_id, username, name, role, password_hash
         FROM admin_users WHERE id = $1::uuid",
    )
    .bind(&actor.actor_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = row else {
        return Err(ApiError::BadRequest("当前密码不正确".into()));
    };
    let password_hash: String = row.try_get("password_hash").unwrap_or_default();
    if !verify_password(&old_password, &password_hash) {
        return Err(ApiError::BadRequest("当前密码不正确".into()));
    }
    let id: Uuid = row.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
    let tenant_id: Uuid = row
        .try_get("tenant_id")
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let username: String = row.try_get("username").unwrap_or_default();
    let name: String = row.try_get("name").unwrap_or_default();
    let role: String = row.try_get("role").unwrap_or_default();

    let changed_at = Utc::now();
    let changed_at_iso = iso_utc(changed_at);
    sqlx::query(
        "UPDATE admin_users
         SET password_hash = $1, password_updated_at = $2, must_change_password = FALSE, updated_at = NOW()
         WHERE id = $3",
    )
    .bind(hash_password(&new_password))
    .bind(changed_at)
    .bind(id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let crypto = state_crypto(&state);
    let token = crypto.sign_admin_jwt(
        &id.to_string(),
        &username,
        &name,
        &role,
        &tenant_id.to_string(),
        SESSION_MAX_AGE_SEC,
    );
    let cookie = session_cookie(&token, state.cfg.node_env == "production");

    let audit_actor = AuditActor::from_actor(&actor);
    let meta = json!({ "passwordUpdatedAt": changed_at_iso });
    audit::log(
        &state.db,
        Some(&audit_actor),
        "auth.change_password",
        "admin_user",
        Some(&actor.actor_id),
        &format!("用户 {} 修改了个人登录密码（历史会话已失效）", actor.actor_label),
        Some(&meta),
        None,
    )
    .await;

    Ok(json_with_cookie(
        json!({ "ok": true, "token": token }),
        Some(cookie),
    ))
}
