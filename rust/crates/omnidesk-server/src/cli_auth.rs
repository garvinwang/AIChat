//! Port of CLI device pairing / device management in apps/api/src/modules/cli.controller.ts:
//! POST /api/v1/cli/pair/start, POST /api/v1/cli/pair/poll,
//! GET /api/v1/cli/pair/pending, GET /api/v1/cli/pair/:code,
//! POST /api/v1/cli/pair/:code/approve, POST /api/v1/cli/pair/:code/reject,
//! GET /api/v1/cli/devices, POST /api/v1/cli/devices/:id/revoke.

use crate::audit::{self, AuditActor};
use crate::auth::{check_rate_limit, client_ip, require_auth, state_crypto, Actor};
use crate::crypto::sha256_hex;
use crate::error::ApiError;
use crate::migrate::DEFAULT_TENANT_ID;
use crate::state::AppState;
use crate::util::{iso_utc, js_truthy};
use crate::validation::{enum_array_field, parse_object, string_field, ZodErrors};
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use serde_json::{json, Value};
use sqlx::Row;
use std::net::SocketAddr;
use std::sync::Arc;
use uuid::Uuid;

const ALL_ALLOWED_SCOPES: [&str; 4] = ["read", "ops:write", "web:deploy", "auth:admin"];

fn parse_json_body(body: &Bytes) -> Result<Value, ApiError> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| ApiError::BadRequest("请求体格式不正确".into()))
}

fn flatten_error(errs: ZodErrors) -> ApiError {
    ApiError::Raw {
        status: StatusCode::BAD_REQUEST,
        body: errs.flatten(),
    }
}

fn resolve_public_urls(headers: &HeaderMap) -> (String, String) {
    let header = |name: &str| -> Option<String> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
    };
    let proto = header("x-forwarded-proto").unwrap_or_else(|| "http".into());
    let host = header("x-forwarded-host")
        .or_else(|| header("host"))
        .unwrap_or_else(|| "127.0.0.1:8788".into());
    let inferred = format!("{proto}://{host}");
    let pick = |k: &str| -> String {
        std::env::var(k)
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| inferred.clone())
            .trim_end_matches('/')
            .to_string()
    };
    (pick("PUBLIC_API_URL"), pick("PUBLIC_WEB_URL"))
}

fn generate_pair_code() -> String {
    const CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut bytes = [0u8; 6];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut part = String::new();
    for b in bytes {
        part.push(CHARS[(b as usize) % CHARS.len()] as char);
    }
    format!("OMD-{}{}", &part[..3], &part[3..])
}

fn random_hex(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn opt_iso(v: Option<DateTime<Utc>>) -> Value {
    match v {
        Some(d) => Value::String(iso_utc(d)),
        None => Value::Null,
    }
}

fn opt_str(v: Option<String>) -> Value {
    match v {
        Some(s) => Value::String(s),
        None => Value::Null,
    }
}

struct PairStartInput {
    device_name: String,
    hostname: Option<String>,
    platform: Option<String>,
    requested_scopes: Vec<String>,
}

fn parse_pair_start(v: &Value) -> Result<PairStartInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let device_name = string_field(obj, "deviceName", true, false, Some((1, None)), Some((80, None)), &mut errs);
    let hostname = string_field(obj, "hostname", false, false, None, Some((120, None)), &mut errs);
    let platform = string_field(obj, "platform", false, false, None, Some((80, None)), &mut errs);
    let requested_scopes = match obj.get("requestedScopes") {
        None => Some(ALL_ALLOWED_SCOPES.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
        Some(_) => enum_array_field(obj, "requestedScopes", &mut errs),
    };
    if errs.ok() {
        Ok(PairStartInput {
            device_name: device_name.unwrap_or_default(),
            hostname,
            platform,
            requested_scopes: requested_scopes.unwrap_or_default(),
        })
    } else {
        Err(errs)
    }
}

struct PairPollInput {
    code: String,
    poll_secret: String,
}

fn parse_pair_poll(v: &Value) -> Result<PairPollInput, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let code = string_field(obj, "code", true, false, Some((4, None)), Some((20, None)), &mut errs);
    let poll_secret = string_field(obj, "pollSecret", true, false, Some((16, None)), Some((200, None)), &mut errs);
    if errs.ok() {
        Ok(PairPollInput {
            code: code.unwrap_or_default(),
            poll_secret: poll_secret.unwrap_or_default(),
        })
    } else {
        Err(errs)
    }
}

fn parse_approve(v: &Value) -> Result<Option<Vec<String>>, ZodErrors> {
    let mut errs = ZodErrors::default();
    let Some(obj) = parse_object(v, &mut errs) else {
        return Err(errs);
    };
    let scopes = match obj.get("scopes") {
        None => None,
        Some(_) => Some(enum_array_field(obj, "scopes", &mut errs).unwrap_or_default()),
    };
    if errs.ok() {
        Ok(scopes)
    } else {
        Err(errs)
    }
}

/// POST /api/v1/cli/pair/start (public)
pub async fn pair_start(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    if !check_rate_limit(&state, &format!("cli_pair_start:{ip}"), 10, 60).await? {
        return Err(ApiError::TooManyRequests(
            "配对请求过于频繁，请 1 分钟后再试".into(),
        ));
    }
    let value = parse_json_body(&body)?;
    let input = match parse_pair_start(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let code = generate_pair_code();
    let poll_secret = random_hex(24);
    let poll_secret_hash = sha256_hex(poll_secret.as_bytes());
    let expires_at = Utc::now() + Duration::minutes(10);
    sqlx::query(
        "INSERT INTO cli_pairing_codes (
           tenant_id, code, device_name, hostname, platform, requested_scopes,
           status, poll_secret_hash, client_ip, expires_at
         ) VALUES ($1::uuid, $2, $3, $4, $5, $6, 'pending', $7, $8, $9)",
    )
    .bind(DEFAULT_TENANT_ID)
    .bind(&code)
    .bind(input.device_name.trim())
    .bind(input.hostname.filter(|s| !s.is_empty()))
    .bind(input.platform.filter(|s| !s.is_empty()))
    .bind(&input.requested_scopes)
    .bind(&poll_secret_hash)
    .bind(&ip)
    .bind(expires_at)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let (_server_url, web_url) = resolve_public_urls(&headers);
    Ok(Json(json!({
        "code": code,
        "pollSecret": poll_secret,
        "approveUrl": format!("{web_url}/cli?code={}", crate::util::js_encode_uri_component(&code)),
        "expiresAt": iso_utc(expires_at),
        "pollIntervalMs": 2500,
    })))
}

/// POST /api/v1/cli/pair/poll (public)
pub async fn pair_poll(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    if !check_rate_limit(&state, &format!("cli_pair_poll:{ip}"), 60, 60).await? {
        return Err(ApiError::TooManyRequests("轮询过于频繁".into()));
    }
    let value = parse_json_body(&body)?;
    let input = match parse_pair_poll(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let code = input.code.trim().to_uppercase();
    let secret_hash = sha256_hex(input.poll_secret.as_bytes());
    let row = sqlx::query(
        "SELECT id, status, expires_at, issued_token_enc, approved_device_id, device_name, requested_scopes
         FROM cli_pairing_codes WHERE code = $1 AND poll_secret_hash = $2",
    )
    .bind(&code)
    .bind(&secret_hash)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("配对记录不存在或校验失败".into()));
    };
    let id: Uuid = row.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
    let status: String = row.try_get("status").unwrap_or_default();
    let expires_at: DateTime<Utc> = row
        .try_get("expires_at")
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let issued_token_enc: Option<String> = row.try_get("issued_token_enc").ok().flatten();
    let approved_device_id: Option<Uuid> = row.try_get("approved_device_id").ok().flatten();
    let device_name: String = row.try_get("device_name").unwrap_or_default();
    let requested_scopes: Vec<String> = row
        .try_get::<Option<Vec<String>>, _>("requested_scopes")
        .ok()
        .flatten()
        .unwrap_or_default();

    if status == "pending" && expires_at < Utc::now() {
        sqlx::query("UPDATE cli_pairing_codes SET status = 'expired', updated_at = NOW() WHERE id = $1")
            .bind(id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        return Ok(Json(json!({ "status": "expired" })));
    }

    if status == "approved" {
        if let Some(enc) = issued_token_enc.filter(|s| !s.is_empty()) {
            let crypto = state_crypto(&state);
            let plain_token = crypto.decrypt(&enc).map_err(ApiError::Internal)?;
            sqlx::query(
                "UPDATE cli_pairing_codes
                 SET status = 'consumed', issued_token_enc = NULL, updated_at = NOW()
                 WHERE id = $1",
            )
            .bind(id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
            let dev = if let Some(dev_id) = approved_device_id {
                sqlx::query("SELECT id, name, scopes FROM cli_devices WHERE id = $1")
                    .bind(dev_id)
                    .fetch_optional(&state.db)
                    .await
                    .map_err(|e| ApiError::Internal(e.to_string()))?
            } else {
                None
            };
            let (dev_id, dev_name, dev_scopes) = match dev {
                Some(d) => {
                    let did: Uuid = d.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
                    let name: String = d.try_get("name").unwrap_or_default();
                    let scopes: Vec<String> = d
                        .try_get::<Option<Vec<String>>, _>("scopes")
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    (Some(did), Some(name), Some(scopes))
                }
                None => (approved_device_id, None, None),
            };
            return Ok(Json(json!({
                "status": "approved",
                "token": plain_token,
                "deviceId": dev_id.map(|u| u.to_string()).unwrap_or_else(|| approved_device_id.map(|u| u.to_string()).unwrap_or_default()),
                "deviceName": dev_name.unwrap_or(device_name),
                "scopes": dev_scopes.unwrap_or(requested_scopes),
            })));
        }
    }
    Ok(Json(json!({ "status": status })))
}

/// GET /api/v1/cli/pair/pending (auth:admin)
pub async fn pair_pending(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["auth:admin"], &ip).await?;
    sqlx::query(
        "UPDATE cli_pairing_codes SET status = 'expired', updated_at = NOW()
         WHERE status = 'pending' AND expires_at < NOW()",
    )
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let rows = sqlx::query(
        "SELECT code, device_name, hostname, platform, requested_scopes, status, client_ip, expires_at, created_at
         FROM cli_pairing_codes
         WHERE tenant_id = $1::uuid AND status = 'pending'
         ORDER BY created_at DESC LIMIT 20",
    )
    .bind(DEFAULT_TENANT_ID)
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let mut items = Vec::new();
    for r in rows {
        items.push(json!({
            "code": r.try_get::<String, _>("code").unwrap_or_default(),
            "deviceName": r.try_get::<String, _>("device_name").unwrap_or_default(),
            "hostname": opt_str(r.try_get::<Option<String>, _>("hostname").ok().flatten()),
            "platform": opt_str(r.try_get::<Option<String>, _>("platform").ok().flatten()),
            "requestedScopes": r.try_get::<Option<Vec<String>>, _>("requested_scopes").ok().flatten().unwrap_or_default(),
            "status": r.try_get::<String, _>("status").unwrap_or_default(),
            "clientIp": opt_str(r.try_get::<Option<String>, _>("client_ip").ok().flatten()),
            "expiresAt": opt_iso(r.try_get::<Option<DateTime<Utc>>, _>("expires_at").ok().flatten()),
            "createdAt": opt_iso(r.try_get::<Option<DateTime<Utc>>, _>("created_at").ok().flatten()),
        }));
    }
    Ok(Json(json!({ "items": items })))
}

/// GET /api/v1/cli/pair/:code (auth:admin)
pub async fn pair_get(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(raw_code): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["auth:admin"], &ip).await?;
    let code = raw_code.trim().to_uppercase();
    let row = sqlx::query(
        "SELECT code, device_name, hostname, platform, requested_scopes, status, client_ip, expires_at, created_at
         FROM cli_pairing_codes WHERE code = $1 AND tenant_id = $2::uuid",
    )
    .bind(&code)
    .bind(DEFAULT_TENANT_ID)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(r) = row else {
        return Err(ApiError::NotFound("配对短码不存在".into()));
    };
    let status: String = r.try_get("status").unwrap_or_default();
    let expires_at: Option<DateTime<Utc>> = r.try_get("expires_at").ok().flatten();
    let is_expired = status == "pending"
        && expires_at.map(|e| e < Utc::now()).unwrap_or(false);
    Ok(Json(json!({
        "item": {
            "code": r.try_get::<String, _>("code").unwrap_or_default(),
            "deviceName": r.try_get::<String, _>("device_name").unwrap_or_default(),
            "hostname": opt_str(r.try_get::<Option<String>, _>("hostname").ok().flatten()),
            "platform": opt_str(r.try_get::<Option<String>, _>("platform").ok().flatten()),
            "requestedScopes": r.try_get::<Option<Vec<String>>, _>("requested_scopes").ok().flatten().unwrap_or_default(),
            "status": if is_expired { "expired".to_string() } else { status },
            "clientIp": opt_str(r.try_get::<Option<String>, _>("client_ip").ok().flatten()),
            "expiresAt": opt_iso(expires_at),
            "createdAt": opt_iso(r.try_get::<Option<DateTime<Utc>>, _>("created_at").ok().flatten()),
        }
    })))
}

/// POST /api/v1/cli/pair/:code/approve (auth:admin)
pub async fn pair_approve(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(raw_code): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["auth:admin"], &ip).await?;
    let code = raw_code.trim().to_uppercase();
    let mut value = parse_json_body(&body)?;
    if !js_truthy(Some(&value)) {
        value = json!({});
    }
    let requested_scopes = match parse_approve(&value) {
        Ok(v) => v,
        Err(errs) => return Err(flatten_error(errs)),
    };
    let row = sqlx::query(
        "SELECT id, status, expires_at, device_name, hostname, platform, requested_scopes, client_ip
         FROM cli_pairing_codes WHERE code = $1 AND tenant_id = $2::uuid",
    )
    .bind(&code)
    .bind(DEFAULT_TENANT_ID)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("配对短码不存在".into()));
    };
    let row_id: Uuid = row.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
    let status: String = row.try_get("status").unwrap_or_default();
    if status != "pending" {
        return Err(ApiError::BadRequest(format!(
            "当前配对码状态为 {status}，无法重复审批"
        )));
    }
    let expires_at: DateTime<Utc> = row
        .try_get("expires_at")
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    if expires_at < Utc::now() {
        sqlx::query("UPDATE cli_pairing_codes SET status = 'expired' WHERE id = $1")
            .bind(row_id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        return Err(ApiError::BadRequest(
            "配对短码已过期，请在终端重新运行 omnidesk auth login".into(),
        ));
    }
    let device_name: String = row.try_get("device_name").unwrap_or_default();
    let hostname: Option<String> = row.try_get("hostname").ok().flatten();
    let platform: Option<String> = row.try_get("platform").ok().flatten();
    let row_scopes: Option<Vec<String>> = row.try_get("requested_scopes").ok().flatten();
    let client_ip: Option<String> = row.try_get("client_ip").ok().flatten();

    let base_scopes: Vec<String> = match requested_scopes {
        Some(sc) if !sc.is_empty() => sc,
        _ => match row_scopes {
            Some(sc) => sc,
            None => vec!["read".into(), "ops:write".into(), "web:deploy".into()],
        },
    };
    let granted_scopes: Vec<String> = base_scopes
        .into_iter()
        .filter(|s| ALL_ALLOWED_SCOPES.contains(&s.as_str()))
        .collect();

    let plain_token = format!("omd_dev_{}", random_hex(24));
    let token_prefix = plain_token[..14].to_string();
    let token_hash = sha256_hex(plain_token.as_bytes());
    let admin_id: Option<Uuid> = if actor.actor_type == "admin" && actor.actor_id != "dev-bypass" {
        actor.actor_id.parse::<Uuid>().ok()
    } else {
        None
    };

    let dev = sqlx::query(
        "INSERT INTO cli_devices (
           tenant_id, admin_user_id, name, hostname, platform, token_prefix, token_hash, scopes, status, last_ip
         ) VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, $8, 'active', $9)
         RETURNING id, name, hostname, platform, token_prefix, scopes, status, created_at",
    )
    .bind(DEFAULT_TENANT_ID)
    .bind(admin_id)
    .bind(&device_name)
    .bind(&hostname)
    .bind(&platform)
    .bind(&token_prefix)
    .bind(&token_hash)
    .bind(&granted_scopes)
    .bind(&client_ip)
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let device_id: Uuid = dev.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
    let dev_name: String = dev.try_get("name").unwrap_or_default();
    let dev_hostname: Option<String> = dev.try_get("hostname").ok().flatten();
    let dev_platform: Option<String> = dev.try_get("platform").ok().flatten();
    let dev_prefix: String = dev.try_get("token_prefix").unwrap_or_default();
    let dev_scopes: Vec<String> = dev
        .try_get::<Option<Vec<String>>, _>("scopes")
        .ok()
        .flatten()
        .unwrap_or_default();
    let dev_status: String = dev.try_get("status").unwrap_or_default();
    let dev_created: Option<DateTime<Utc>> = dev.try_get("created_at").ok().flatten();

    let crypto = state_crypto(&state);
    let enc_token = crypto.encrypt(&plain_token);
    sqlx::query(
        "UPDATE cli_pairing_codes
         SET status = 'approved', approved_device_id = $1, issued_token_enc = $2, updated_at = NOW()
         WHERE id = $3",
    )
    .bind(device_id)
    .bind(&enc_token)
    .bind(row_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;

    let audit_actor = AuditActor::from_actor(&actor);
    let meta = json!({
        "code": code,
        "scopes": granted_scopes,
        "clientIp": client_ip,
    });
    audit::log(
        &state.db,
        Some(&audit_actor),
        "cli.device.approve",
        "cli_device",
        Some(&device_id.to_string()),
        &format!(
            "批准 CLI 设备「{dev_name}」永久授权（权限域：{}）",
            granted_scopes.join(", ")
        ),
        Some(&meta),
        None,
    )
    .await;

    Ok(Json(json!({
        "ok": true,
        "device": {
            "id": device_id.to_string(),
            "name": dev_name,
            "hostname": opt_str(dev_hostname),
            "platform": opt_str(dev_platform),
            "token_prefix": dev_prefix,
            "scopes": dev_scopes,
            "status": dev_status,
            "created_at": opt_iso(dev_created),
        }
    })))
}

/// POST /api/v1/cli/pair/:code/reject (auth:admin)
pub async fn pair_reject(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(raw_code): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["auth:admin"], &ip).await?;
    let code = raw_code.trim().to_uppercase();
    let row = sqlx::query(
        "UPDATE cli_pairing_codes SET status = 'rejected', updated_at = NOW()
         WHERE code = $1 AND tenant_id = $2::uuid AND status = 'pending'
         RETURNING code, device_name",
    )
    .bind(&code)
    .bind(DEFAULT_TENANT_ID)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("待审批配对短码不存在".into()));
    };
    let device_name: String = row.try_get("device_name").unwrap_or_default();
    let audit_actor = AuditActor::from_actor(&actor);
    audit::log(
        &state.db,
        Some(&audit_actor),
        "cli.device.reject",
        "cli_pairing_code",
        Some(&code),
        &format!("拒绝 CLI 设备「{device_name}」授权申请"),
        None,
        None,
    )
    .await;
    Ok(Json(json!({ "ok": true, "code": code })))
}

/// GET /api/v1/cli/devices (read)
pub async fn list_devices(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let _actor = require_auth(&state, &headers, &["read"], &ip).await?;
    let rows = sqlx::query(
        "SELECT id, name, hostname, platform, token_prefix, scopes, status, last_used_at, last_ip, revoked_at, created_at
         FROM cli_devices
         WHERE tenant_id = $1::uuid
         ORDER BY created_at DESC",
    )
    .bind(DEFAULT_TENANT_ID)
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let mut items = Vec::new();
    for r in rows {
        let id: Uuid = r.try_get("id").map_err(|e| ApiError::Internal(e.to_string()))?;
        items.push(json!({
            "id": id.to_string(),
            "name": r.try_get::<String, _>("name").unwrap_or_default(),
            "hostname": opt_str(r.try_get::<Option<String>, _>("hostname").ok().flatten()),
            "platform": opt_str(r.try_get::<Option<String>, _>("platform").ok().flatten()),
            "tokenPrefix": r.try_get::<String, _>("token_prefix").unwrap_or_default(),
            "scopes": r.try_get::<Option<Vec<String>>, _>("scopes").ok().flatten().unwrap_or_default(),
            "status": r.try_get::<String, _>("status").unwrap_or_default(),
            "lastUsedAt": opt_iso(r.try_get::<Option<DateTime<Utc>>, _>("last_used_at").ok().flatten()),
            "lastIp": opt_str(r.try_get::<Option<String>, _>("last_ip").ok().flatten()),
            "revokedAt": opt_iso(r.try_get::<Option<DateTime<Utc>>, _>("revoked_at").ok().flatten()),
            "createdAt": opt_iso(r.try_get::<Option<DateTime<Utc>>, _>("created_at").ok().flatten()),
        }));
    }
    Ok(Json(json!({ "items": items })))
}

/// POST /api/v1/cli/devices/:id/revoke (auth:admin)
pub async fn revoke_device(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let ip = client_ip(&headers, &peer);
    let actor = require_auth(&state, &headers, &["auth:admin"], &ip).await?;
    let device_id: Uuid = id
        .parse()
        .map_err(|_| ApiError::Internal("Internal server error".into()))?;
    let row = sqlx::query(
        "UPDATE cli_devices
         SET status = 'revoked', revoked_at = NOW()
         WHERE id = $1 AND tenant_id = $2::uuid
         RETURNING id, name, token_hash",
    )
    .bind(device_id)
    .bind(DEFAULT_TENANT_ID)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?;
    let Some(row) = row else {
        return Err(ApiError::NotFound("CLI 设备不存在".into()));
    };
    let name: String = row.try_get("name").unwrap_or_default();
    let token_hash: String = row.try_get("token_hash").unwrap_or_default();

    if let Some(mut redis) = state.redis.clone() {
        let _: Result<(), _> = redis::cmd("SET")
            .arg(format!("cli:revoked:{token_hash}"))
            .arg("1")
            .arg("EX")
            .arg(60 * 60 * 24 * 30)
            .query_async(&mut redis)
            .await;
    }

    let audit_actor = AuditActor::from_actor(&actor);
    audit::log(
        &state.db,
        Some(&audit_actor),
        "cli.device.revoke",
        "cli_device",
        Some(&id),
        &format!("吊销 CLI 设备「{name}」授权令牌"),
        None,
        None,
    )
    .await;
    Ok(Json(json!({
        "ok": true,
        "id": id,
        "status": "revoked",
    })))
}
